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
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use super::{listener, paths, spool, state};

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
fn request_shutdown() {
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
fn install_signal_handlers() -> io::Result<File> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-element out-array for pipe(2).
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both fds were just returned by pipe(2). CLOEXEC keeps the
    // pipe out of any spawned children; O_NONBLOCK on the write end
    // keeps a signal storm from blocking inside the handler.
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    SHUTDOWN_PIPE_W.store(fds[1], Ordering::Relaxed);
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
    // SAFETY: fds[0] is the pipe read end, owned by no one else.
    Ok(unsafe { File::from_raw_fd(fds[0]) })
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

/// Create `dir` (and parents) and make it owner-only.
fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut perms = fs::metadata(dir)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(dir, perms)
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
///   1. Detach from the spawner; ensure the runtime and state
///      directories exist with mode 0700.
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
/// directories, binding the socket, writing the pidfile, or spawning
/// threads.
pub fn serve() -> io::Result<()> {
    detach_from_spawner();
    let dir = paths::socket_dir();
    private_dir(&dir)?;
    let state_dir = paths::state_dir();
    private_dir(&state_dir)?;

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

    let mut hooks = listener::ServeHooks::detached();
    hooks.wake = Some(install_signal_handlers()?.into());

    // History recorded while the database still lived in the runtime
    // directory comes along once; a failure leaves it where it is.
    if let Err(e) = state::import_legacy_db(&dir, &state_dir) {
        eprintln!("chevrond: importing history from {}: {e}", dir.display());
    }
    // Schema is applied here once at startup; the state actor owns the
    // connection for its lifetime. Schema failures are fatal because
    // the lifecycle subcommand has no way to surface them later.
    let db = state::open_db(&state_dir)
        .map_err(|e| io::Error::other(format!("open commands.db: {e}")))?;
    let (state_tx, state_join) = state::spawn(state::TTL, db)?;

    // Events queued while no daemon was running — also by a chevron
    // from before the spool moved out of the runtime directory.
    let _ = spool::ingest(&state_tx);
    if dir != state_dir {
        let _ = spool::ingest_from(&dir.join(paths::SPOOL_DIR), &state_tx);
    }

    spawn_watchdog(&hooks, state_tx.clone(), Arc::clone(&claim))?;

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

/// Watchdog thread. Every tick it renews the claim on the runtime
/// directory — stepping down once another daemon holds it — and drains
/// the event spool; when idle exit is enabled it also retires the
/// daemon once there has been no client connection for the timeout AND
/// no subscriber relay is attached (a relay means a shell is alive and
/// waiting for live-prompt events). FS-watcher traffic deliberately
/// does not count as activity: churn in a watched repo with no shell
/// attached is work nobody consumes.
fn spawn_watchdog(
    hooks: &listener::ServeHooks,
    state_tx: std::sync::mpsc::Sender<state::StateMsg>,
    claim: Arc<Claim>,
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
            loop {
                std::thread::sleep(tick);
                if shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                if !claim.renew() {
                    request_shutdown();
                    return;
                }
                // Entries are unlinked once queued: never behind a
                // shutdown, where nothing reads the queue any more.
                let _ = intake.while_open(|| spool::ingest(&state_tx));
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
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    // SAFETY: `file` owns a valid fd for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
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

/// Remove the pidfile and socket, but only while holding the daemon
/// flock: a daemon that (re)spawned in the meantime owns those paths,
/// and unlinking them from under it leaves it running but unreachable.
fn remove_files_if_no_daemon() -> bool {
    let Ok(_lock) = try_lock_exclusive(&paths::lock_path()) else {
        return false;
    };
    let _ = fs::remove_file(paths::pid_path());
    let _ = fs::remove_file(paths::socket_path());
    true
}

/// `chevron daemon stop` — read pidfile, send SIGTERM, wait briefly.
/// Returns a process exit code (0 success, non-zero failure).
#[must_use]
pub fn stop() -> i32 {
    let pid_path = paths::pid_path();
    let Ok(pid) = read_pidfile(&pid_path) else {
        eprintln!(
            "chevrond: not running (no pidfile at {})",
            pid_path.display()
        );
        return 1;
    };
    let Ok(signed) = libc::pid_t::try_from(pid) else {
        eprintln!("chevrond: pidfile contains out-of-range pid {pid}");
        return 1;
    };
    // The flock, not the pidfile, says whether a daemon is running. A
    // free lock means the pidfile is stale — and its pid may since have
    // been reused by an unrelated process that must not be signalled.
    if remove_files_if_no_daemon() {
        eprintln!("chevrond: not running; removed stale pidfile (pid {pid})");
        return 1;
    }
    if !pid_alive(pid) {
        eprintln!("chevrond: pid {pid} is not alive, but the daemon lock is held");
        return 1;
    }
    // SAFETY: signed is in valid pid_t range; SIGTERM is a defined signal.
    unsafe {
        libc::kill(signed, libc::SIGTERM);
    }

    // Wait up to 2 seconds for the process to exit. Poll tightly — the
    // graceful path drains in single-digit milliseconds.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            // A graceful exit already removed its files; this only
            // sweeps up after a daemon that died without cleaning.
            remove_files_if_no_daemon();
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    eprintln!("chevrond: timed out waiting for pid {pid} to exit");
    1
}

/// `chevron daemon status` — print running state to stdout.
/// Returns 0 if a live daemon is found, 1 otherwise.
#[must_use]
pub fn status() -> i32 {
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
