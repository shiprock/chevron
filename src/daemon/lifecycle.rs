//! Daemon entry point — set up socket, lock, state actor, and run until
//! told to stop.
//!
//! Shutdown is orderly and has four triggers, all funnelled through one
//! self-pipe: SIGTERM, SIGINT, the idle watchdog (no client activity
//! and no attached subscribers for `CHEVRON_DAEMON_IDLE_TIMEOUT_MS`,
//! default 30 minutes, `0` disables), and losing the runtime directory
//! to another daemon. The accept loop polls the pipe next to the
//! listener, the state actor drains its queue and commits, and the
//! socket and pidfile are removed before exit — when they are still
//! this daemon's. Stale files from a hard kill are tolerated and
//! cleaned up by the next startup.
//!
//! The runtime directory is not a safe place: macOS deletes regular
//! files in `/tmp` once they sat untouched for three days, lock file
//! included. With the lock gone the next spawn attempt started a second
//! daemon, which re-bound the socket path; the first one could then
//! never be woken or stopped and lived on, holding the unlinked history
//! database. So every watchdog tick renews the claim (see [`Claim`]),
//! and nothing durable is kept there (see `paths`).
//!
//! The watchdog doubles as the spool drain: each tick ingests lifecycle
//! events that clients queued while the daemon was down or too busy to
//! ack within the publish budget (see `daemon::spool`).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::{client, listener, paths, spool, state};
use crate::capture;

/// Idle timeout default; override with `CHEVRON_DAEMON_IDLE_TIMEOUT_MS`.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(30);

/// Write end of the shutdown self-pipe. Signal handlers may only call
/// async-signal-safe functions; `write(2)` to a pre-opened pipe is the
/// canonical one. Anything that wants the daemon down — SIGTERM,
/// SIGINT, the watchdog — writes a byte here; the accept loop polls the
/// read end and returns.
static SHUTDOWN_PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_shutdown_signal(_: libc::c_int) {
    request_shutdown();
}

/// Async-signal-safe shutdown request; also callable from ordinary
/// threads (the idle watchdog).
pub(super) fn request_shutdown() {
    let fd = SHUTDOWN_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the fd is a live pipe
        // write end (O_NONBLOCK, so a full pipe can't block a handler).
        unsafe {
            let _ = libc::write(fd, b"x".as_ptr().cast(), 1);
        }
    }
}

/// Create the self-pipe and install SIGTERM/SIGINT handlers. Returns
/// the read end for the accept loop.
fn install_signal_handlers() -> io::Result<OwnedFd> {
    // CLOEXEC keeps the pipe out of spawned children (set atomically on
    // Linux, so no concurrent spawn can inherit it); O_NONBLOCK on the write end
    // keeps a signal storm from blocking inside the handler. The accept
    // loop only polls the read end, so its O_NONBLOCK is immaterial.
    let (read, write) = crate::pty::pipe_cloexec_nonblocking()?;
    // The handler and the watchdog write here until the process exits,
    // so the static holds the write end for the process lifetime.
    #[expect(
        clippy::disallowed_methods,
        reason = "ownership passes to the process-lifetime static the signal handler reads"
    )]
    let write = write.into_raw_fd();
    SHUTDOWN_PIPE_W.store(write, Ordering::Relaxed);
    // SAFETY: installing a handler that only calls write(2) — async-
    // signal-safe per POSIX. SA_RESTART keeps unrelated syscalls from
    // spuriously failing with EINTR.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_shutdown_signal as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&raw mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
    }
    Ok(read)
}

/// Idle timeout from the environment; `0` disables idle exit.
fn idle_timeout() -> Duration {
    std::env::var("CHEVRON_DAEMON_IDLE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(DEFAULT_IDLE_TIMEOUT, Duration::from_millis)
}

/// `(device, inode)`: which file a path names right now.
type FileId = (u64, u64);

fn file_id(path: &Path) -> Option<FileId> {
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// This daemon's claim on the runtime directory: the flock it holds and
/// the socket it bound. Both are path names anyone can unlink or
/// replace, so the claim is re-checked rather than assumed.
struct Claim {
    lock: Mutex<File>,
    sock: PathBuf,
    sock_id: FileId,
}

impl Claim {
    /// Whether the socket path still names the socket this daemon
    /// bound. Once it does not, clients reach another daemon (or
    /// nothing) and the files at these paths are no longer ours.
    fn holds_socket(&self) -> bool {
        file_id(&self.sock) == Some(self.sock_id)
    }

    /// Re-assert the claim. `false` means another daemon owns the
    /// directory now and this one has to step down.
    ///
    /// A lock file that vanished is locked again at its path: the flock
    /// on the deleted inode excludes nobody. Lock and pidfile also get
    /// a fresh timestamp, so a cleaner that purges by age leaves them.
    fn renew(&self) -> bool {
        let Ok(_ownership) = lock_ownership() else {
            return false;
        };
        if !self.holds_socket() {
            return false;
        }
        let mut lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let lock_path = paths::lock_path();
        let held = lock.metadata().ok().map(|m| (m.dev(), m.ino()));
        if held.is_none() || file_id(&lock_path) != held {
            match try_lock_exclusive(&lock_path) {
                Ok(fresh) => *lock = fresh,
                Err(_) => return false,
            }
        }
        let now = SystemTime::now();
        let _ = lock.set_modified(now);
        let pid_path = paths::pid_path();
        if read_pidfile(&pid_path).ok() == Some(std::process::id()) {
            if let Ok(f) = OpenOptions::new().write(true).open(&pid_path) {
                let _ = f.set_modified(now);
            }
        } else {
            let _ = write_pidfile(&pid_path);
        }
        true
    }

    /// Remove socket and pidfile on the way out — unless a successor
    /// has taken the paths over, whose files they then are.
    fn release(&self) {
        let Ok(_ownership) = lock_ownership() else {
            return;
        };
        if !self.holds_socket() {
            return;
        }
        let _ = fs::remove_file(&self.sock);
        let pid_path = paths::pid_path();
        if read_pidfile(&pid_path).ok() == Some(std::process::id()) {
            let _ = fs::remove_file(pid_path);
        }
    }
}

/// Create `dir` owner-only, or check that the existing one is this user's
/// alone. The runtime directory's default, `/tmp/chevrond-<uid>`, is a name
/// any local user can create first; serving from it would hand that user
/// the socket path the shell hooks publish command lines to.
fn private_dir(dir: &Path) -> io::Result<()> {
    use crate::private_dir::Refusal;
    match crate::private_dir::ensure(dir) {
        Ok(_) => Ok(()),
        Err(refusal @ Refusal::Unsafe(_)) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to use an unsafe directory: {refusal}"),
        )),
        Err(refusal) => Err(refusal.into()),
    }
}

/// Let go of what the spawning process handed down. A daemon started
/// from a prompt inherits that shell's working directory and every
/// descriptor the shell left inheritable — among them the read end of
/// its live-prompt pipe, which then never reports the shell's death to
/// the helper writing into it, while the directory pins its volume
/// against unmounting for as long as the daemon lives.
fn detach_from_spawner() {
    let _ = std::env::set_current_dir("/");
    let Ok(entries) = fs::read_dir("/dev/fd") else {
        return;
    };
    // Collect first: the listing itself holds a descriptor.
    let inherited: Vec<libc::c_int> = entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in inherited {
        #[expect(
            clippy::disallowed_methods,
            reason = "inherited descriptors have no Rust owner to drop"
        )]
        // SAFETY: nothing in this process has opened a descriptor yet —
        // this runs first in `serve` — so every one above stdio came
        // from the parent and closing it invalidates no Rust handle.
        unsafe {
            libc::close(fd);
        }
    }
}

/// Main daemon entry. Returns `Ok(())` on clean exit, or `Err` for any
/// unrecoverable startup error.
///
/// Steps:
///   1. Detach from the spawner; create the runtime and state
///      directories with mode 0700, or refuse to serve when an existing
///      one is a symlink, another user's, or reachable by others.
///   2. Acquire exclusive flock on `chevrond.lock`. Lock failure (another
///      daemon is running) is reported as a benign `Ok(())` — there's
///      nothing for us to do.
///   3. Unlink any stale socket file and bind the new one.
///   4. Write pidfile.
///   5. Install SIGTERM/SIGINT handlers.
///   6. Spawn the state actor; drain the event spool.
///   7. Spawn the watchdog.
///   8. Run the accept loop until a shutdown trigger, then drain the
///      actor (final DB commits) and remove socket + pidfile.
///
/// # Errors
///
/// Returns the first I/O error encountered while creating the
/// directories, binding the socket, writing the pidfile, importing
/// history, or spawning threads.
pub fn serve() -> io::Result<()> {
    detach_from_spawner();
    let dir = paths::socket_dir();
    private_dir(&dir)?;
    let state_dir = paths::state_dir();
    private_dir(&state_dir)?;

    let ownership = lock_ownership()?;

    // Exclusive lock. Held for the daemon's lifetime (released when the
    // process exits). Another concurrent daemon attempt would see
    // ErrorKind::WouldBlock here.
    let lock = match try_lock_exclusive(&paths::lock_path()) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            eprintln!("chevrond: another instance already holds the lock; exiting");
            return Ok(());
        }
        Err(e) => return Err(e),
    };

    // Drop any stale socket file from a prior crashed daemon. `UnixListener::bind`
    // refuses to overwrite an existing file.
    let sock = paths::socket_path();
    if sock.exists() {
        let _ = fs::remove_file(&sock);
    }
    let unix_listener = UnixListener::bind(&sock)?;
    let sock_id = file_id(&sock).ok_or_else(|| io::Error::other("bound socket vanished"))?;
    let claim = Arc::new(Claim {
        lock: Mutex::new(lock),
        sock,
        sock_id,
    });

    write_pidfile(&paths::pid_path())?;
    drop(ownership);

    let mut hooks = listener::ServeHooks::detached();
    hooks.wake = Some(install_signal_handlers()?);

    // Leave the target absent if import fails so the next startup can
    // retry. Opening an empty database here would suppress later imports.
    if let Err(e) = state::import_legacy_db(&dir, &state_dir) {
        claim.release();
        return Err(io::Error::new(
            e.kind(),
            format!("importing history from {}: {e}", dir.display()),
        ));
    }
    // Schema is applied here once at startup; the state actor owns the
    // connection for its lifetime. Schema failures are fatal because
    // the lifecycle subcommand has no way to surface them later.
    let db = state::open_db(&state_dir)
        .map_err(|e| io::Error::other(format!("open commands.db: {e}")))?;
    let (state_tx, state_join) = state::spawn(state::TTL, db)?;

    // Events queued while no daemon was running — also by a chevron
    // from before the spool moved out of the runtime directory.
    let _ = spool::ingest(&state_tx, &hooks.intake);
    if dir != state_dir {
        let _ = spool::ingest_from(&dir.join(paths::SPOOL_DIR), &state_tx, &hooks.intake);
    }

    let outputs = state_dir.join(paths::OUTPUTS_DIR);
    let retention = capture::RetentionPolicy::from_env();
    let _ = capture::prune_outputs(&outputs, SystemTime::now(), &retention);

    spawn_watchdog(
        &hooks,
        state_tx.clone(),
        Arc::clone(&claim),
        outputs,
        retention,
    )?;

    if let Some(cwd) = std::env::var_os(super::INITIAL_CWD_ENV)
        .map(std::path::PathBuf::from)
        .filter(|cwd| cwd.is_absolute())
    {
        let tx = state_tx.clone();
        let _ = std::thread::Builder::new()
            .name("chevrond-initial-git".into())
            .spawn(move || listener::warm_worktree(&cwd, &tx));
    }

    listener::serve_loop(&unix_listener, &state_tx, &hooks);

    // Orderly drain: no further event is accepted (handlers answer ERR
    // and the client spools), the actor processes everything already
    // queued (lifecycle commits included) and drops its subscriber
    // senders so relay connections close, then we release the files.
    // The flock releases when the process exits.
    hooks.shutting_down.store(true, Ordering::SeqCst);
    hooks.intake.close();
    let _ = state_tx.send(state::StateMsg::Shutdown);
    let _ = state_join.join();
    claim.release();
    Ok(())
}

/// How often the watchdog prunes captured output.
const PRUNE_INTERVAL: Duration = Duration::from_hours(1);

/// Watchdog thread. Every tick it renews the claim on the runtime
/// directory — stepping down once another daemon holds it — and drains
/// the event spool; every [`PRUNE_INTERVAL`] it prunes captured output;
/// when idle exit is enabled it also retires the
/// daemon once there has been no client connection for the timeout AND
/// no subscriber relay is attached (a relay means a shell is alive and
/// waiting for live-prompt events). FS-watcher traffic deliberately
/// does not count as activity: churn in a watched repo with no shell
/// attached is work nobody consumes.
fn spawn_watchdog(
    hooks: &listener::ServeHooks,
    state_tx: std::sync::mpsc::Sender<state::StateMsg>,
    claim: Arc<Claim>,
    outputs: PathBuf,
    retention: capture::RetentionPolicy,
) -> io::Result<()> {
    let timeout = idle_timeout();
    let tick = if timeout.is_zero() {
        Duration::from_mins(1)
    } else {
        (timeout / 4).clamp(Duration::from_millis(50), Duration::from_mins(1))
    };
    let shutting_down = Arc::clone(&hooks.shutting_down);
    let last_activity_ms = Arc::clone(&hooks.last_activity_ms);
    let relay_count = Arc::clone(&hooks.relay_count);
    let intake = Arc::clone(&hooks.intake);
    let started = hooks.started;
    std::thread::Builder::new()
        .name("chevrond-watchdog".into())
        .spawn(move || {
            let mut last_prune = Instant::now();
            loop {
                std::thread::sleep(tick);
                if shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                if !claim.renew() {
                    request_shutdown();
                    return;
                }
                let _ = spool::ingest(&state_tx, &intake);
                if last_prune.elapsed() >= PRUNE_INTERVAL {
                    let _ = capture::prune_outputs(&outputs, SystemTime::now(), &retention);
                    last_prune = Instant::now();
                }
                if timeout.is_zero() {
                    continue;
                }
                let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let idle_ms = now_ms.saturating_sub(last_activity_ms.load(Ordering::SeqCst));
                let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
                if relay_count.load(Ordering::SeqCst) == 0 && idle_ms > timeout_ms {
                    request_shutdown();
                    return;
                }
            }
        })?;
    Ok(())
}

/// Try to acquire an exclusive non-blocking flock on `path`. The file is
/// created if missing. The returned [`File`] must be held for the lifetime
/// of the lock — drop it to release.
///
/// # Errors
///
/// Returns the underlying file-open error, or [`io::ErrorKind::WouldBlock`]
/// if another process already holds the lock.
pub fn try_lock_exclusive(path: &Path) -> io::Result<File> {
    lock_exclusive(path, libc::LOCK_EX | libc::LOCK_NB)
}

fn lock_ownership() -> io::Result<File> {
    lock_exclusive(&paths::ownership_lock_path(), libc::LOCK_EX)
}

pub(super) fn lock_exclusive(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    loop {
        // SAFETY: `file` owns a valid fd for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Read the contents of a pidfile as a `u32`.
///
/// # Errors
///
/// I/O error opening or reading the file, or `InvalidData` if the file
/// content isn't a valid `u32`.
pub fn read_pidfile(path: &Path) -> io::Result<u32> {
    let s = fs::read_to_string(path)?;
    s.trim()
        .parse()
        .map_err(|e: std::num::ParseIntError| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Send signal 0 to `pid` to test for process existence without affecting it.
/// Returns `true` if the process exists and we have permission to signal it.
#[must_use]
pub fn pid_alive(pid: u32) -> bool {
    // pid_t is i32; PIDs above i32::MAX are nonsense. Reject those rather
    // than passing -1 to kill (which would target the process group).
    let Ok(signed) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill() with sig=0 only checks existence and is always safe.
    unsafe { libc::kill(signed, 0) == 0 }
}

/// How long `daemon stop` waits for an acknowledged shutdown to finish.
/// The daemon removes its socket only after the orderly drain in `serve`
/// has committed every queued history event, which nothing bounds but
/// I/O and scheduling: 2 s was exceeded on a loaded machine and reported
/// failure while the daemon went on to exit cleanly. The bound only
/// guards against a wedged daemon.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Request orderly shutdown over a connection pinned to the accepting daemon.
#[must_use]
pub fn stop() -> i32 {
    // Stopping locks and removes files in the runtime directory, so it is
    // held to the daemon's own standard rather than merely read.
    let runtime = paths::socket_dir();
    if fs::symlink_metadata(&runtime).is_err() {
        eprintln!("chevrond: not running");
        return 1;
    }
    if let Err(error) = private_dir(&runtime) {
        eprintln!("chevrond: {error}");
        return 1;
    }
    let sock = paths::socket_path();
    let pid_path = paths::pid_path();
    if !sock.exists() && !pid_path.exists() {
        eprintln!("chevrond: not running");
        return 1;
    }
    if let Err(error) = private_dir(&paths::state_dir()) {
        eprintln!("chevrond: cannot open state directory: {error}");
        return 1;
    }
    let Ok(ownership) = lock_ownership() else {
        eprintln!("chevrond: cannot lock daemon ownership");
        return 1;
    };
    let id = file_id(&sock);
    let Ok(conn) = UnixStream::connect(&sock) else {
        if let Ok(_runtime) = try_lock_exclusive(&paths::lock_path()) {
            let _ = fs::remove_file(pid_path);
            let _ = fs::remove_file(sock);
        }
        eprintln!("chevrond: no reachable daemon");
        return 1;
    };
    drop(ownership);

    let deadline = Instant::now() + STOP_TIMEOUT;
    if !client::request_shutdown(&conn, deadline) {
        eprintln!("chevrond: shutdown request failed (the daemon may need an upgrade)");
        return 1;
    }
    while Instant::now() < deadline {
        if file_id(&sock) != id {
            return 0;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "chevrond: shutdown accepted, but the daemon had not finished after {}s",
        STOP_TIMEOUT.as_secs()
    );
    1
}

/// `chevron daemon status` — print running state to stdout.
/// Returns 0 if a live daemon is found, 1 otherwise.
#[must_use]
pub fn status() -> i32 {
    match crate::private_dir::open(&paths::socket_dir()) {
        Ok(_) => {}
        Err(crate::private_dir::Refusal::Absent) => {
            println!("chevrond: not running");
            return 1;
        }
        Err(refusal) => {
            println!("chevrond: not running (unsafe runtime directory: {refusal})");
            return 1;
        }
    }
    let pid_path = paths::pid_path();
    let Ok(pid) = read_pidfile(&pid_path) else {
        println!("chevrond: not running");
        return 1;
    };
    if pid_alive(pid) {
        println!("chevrond: running (pid {pid})");
        0
    } else {
        println!("chevrond: not running (stale pidfile, pid {pid})");
        1
    }
}

fn write_pidfile(path: &Path) -> io::Result<()> {
    let pid = std::process::id();
    let tmp = path.with_extension("pid.tmp");
    fs::write(&tmp, pid.to_string())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn flock_excludes_second_locker() {
        let tmp = TempDir::new().unwrap();
        let lock = tmp.path().join("test.lock");
        let _first = try_lock_exclusive(&lock).expect("first lock should succeed");
        let second = try_lock_exclusive(&lock);
        assert!(
            matches!(&second, Err(e) if e.kind() == io::ErrorKind::WouldBlock),
            "second lock should report WouldBlock, got {second:?}"
        );
    }

    #[test]
    fn flock_releases_on_drop() {
        let tmp = TempDir::new().unwrap();
        let lock = tmp.path().join("test.lock");
        drop(try_lock_exclusive(&lock).expect("first lock"));
        try_lock_exclusive(&lock).expect("second lock after drop");
    }

    #[test]
    fn pidfile_round_trip() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.pid");
        write_pidfile(&path).unwrap();
        let pid = read_pidfile(&path).unwrap();
        assert_eq!(pid, std::process::id());
    }

    #[test]
    fn pid_alive_returns_true_for_self() {
        assert!(pid_alive(std::process::id()));
    }

    #[test]
    fn pid_alive_returns_false_for_impossible_pid() {
        // Linux default pid_max is 4_194_304; macOS caps at 99_998. Anything
        // above both is guaranteed ESRCH. Avoid u32::MAX — it casts to -1
        // as pid_t, and kill(-1, _) targets the whole process group instead
        // of returning an error.
        assert!(!pid_alive(1_000_000_000));
    }

    #[test]
    fn read_pidfile_rejects_garbage() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("test.pid");
        fs::write(&path, "not a number").unwrap();
        assert!(read_pidfile(&path).is_err());
    }
}
