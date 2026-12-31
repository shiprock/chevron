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

type Stop = Box<dyn FnOnce() + Send + Sync>;

/// A long-lived thread whose owner requests shutdown before joining it.
/// The stop action must wake the worker even if it is idle or already exiting.
#[must_use = "dropping a worker stops and joins it"]
pub struct Worker {
    owned: Option<(Stop, std::thread::JoinHandle<()>)>,
}

impl Worker {
    pub(super) fn spawn(
        name: &'static str,
        stop: impl FnOnce() + Send + Sync + 'static,
        run: impl FnOnce() + Send + 'static,
    ) -> io::Result<Self> {
        Ok(Self {
            owned: Some((Box::new(stop), spawn_named(name, run)?)),
        })
    }

    /// Request shutdown and wait for the worker to finish.
    ///
    /// # Errors
    ///
    /// Returns the panic payload if the worker panicked.
    pub fn join(mut self) -> std::thread::Result<()> {
        finish(&mut self.owned, std::thread::JoinHandle::join).unwrap_or(Ok(()))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Never resume a worker panic while its owner may already be unwinding.
        let _ = finish(&mut self.owned, std::thread::JoinHandle::join);
    }
}

fn finish<S: FnOnce(), H, R>(owned: &mut Option<(S, H)>, join: impl FnOnce(H) -> R) -> Option<R> {
    let (stop, handle) = owned.take()?;
    stop();
    Some(join(handle))
}

#[cfg(kani)]
mod proofs {
    #[kani::proof]
    fn stop_precedes_join_exactly_once() {
        let phase = std::cell::Cell::new(0_u8);
        let stop = || {
            assert_eq!(phase.get(), 0);
            phase.set(1);
        };
        let join = |result| {
            assert_eq!(phase.get(), 1);
            phase.set(2);
            result
        };
        let result: bool = kani::any();
        let mut owned = Some((stop, result));
        if kani::any() {
            assert_eq!(super::finish(&mut owned, join), Some(result));
        }
        // Drop runs on both paths, including after an explicit join.
        super::finish(&mut owned, join);
        assert_eq!(phase.get(), 2);
        assert!(owned.is_none());
    }
}

/// Register wakeups as a job acquires its socket or subscription. Taking
/// the list and registering a wakeup are serialized so neither can miss
/// the other. Run callbacks outside the lock.
pub(super) struct Cancellation(Mutex<Option<Vec<Stop>>>);

impl Default for Cancellation {
    fn default() -> Self {
        Self(Mutex::new(Some(Vec::new())))
    }
}

impl Cancellation {
    pub(super) fn on_cancel(&self, wake: impl FnOnce() + Send + Sync + 'static) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(actions) = state.as_mut() {
            actions.push(Box::new(wake));
        } else {
            drop(state);
            wake();
        }
    }

    pub(super) fn attach(&self, stream: UnixStream) -> Arc<UnixStream> {
        let stream = Arc::new(stream);
        // A completed job must close its socket even before its handle is reaped.
        let socket = Arc::downgrade(&stream);
        self.on_cancel(move || {
            if let Some(socket) = socket.upgrade() {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        });
        stream
    }

    pub(super) fn cancelled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    pub(super) fn cancel(&self) {
        let actions = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(actions) = actions {
            for wake in actions {
                wake();
            }
        }
    }
}

/// A listener or actor owns its concurrent jobs. Reap completed handles on
/// admission and interrupt every outstanding socket before joining any job.
#[derive(Default)]
pub(super) struct Jobs(Vec<(Arc<Cancellation>, std::thread::JoinHandle<()>)>);

impl Jobs {
    pub(super) fn spawn(
        &mut self,
        name: &'static str,
        run: impl FnOnce(&Cancellation) + Send + 'static,
    ) -> io::Result<()> {
        self.spawn_bounded(name, usize::MAX, run)
    }

    // Each retained handle is its own permit. Even a cancelled job
    // occupies capacity until the thread has finished.
    pub(super) fn spawn_bounded(
        &mut self,
        name: &'static str,
        capacity: usize,
        run: impl FnOnce(&Cancellation) + Send + 'static,
    ) -> io::Result<()> {
        crate::process::reap_finished(&mut self.0);
        if self.0.len() >= capacity {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let cancel = Arc::new(Cancellation::default());
        let token = Arc::clone(&cancel);
        let handle = spawn_named(name, move || run(&token))?;
        self.0.push((cancel, handle));
        Ok(())
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        for (cancel, _) in &self.0 {
            cancel.cancel();
        }
        for (_, handle) in self.0.drain(..) {
            let _ = handle.join();
        }
    }
}

/// A process-lifetime service. Document the exit condition at
/// each call site so a new long-lived worker cannot silently lose its owner.
pub(super) fn spawn_detached(
    name: &'static str,
    _exit_condition: &'static str,
    run: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    spawn_named(name, run).map(drop)
}

fn spawn_named(
    name: &'static str,
    run: impl FnOnce() + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    // Register before spawn so a slow start cannot look like a clean shutdown.
    #[cfg(test)]
    let active = registry::Registration::new(name);
    crate::process::spawn_thread(name, move || {
        #[cfg(test)]
        let _active = active;
        run();
    })
}

#[cfg(test)]
pub(super) mod registry {
    use super::{Mutex, PoisonError};

    static LIVE: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    pub(super) struct Registration(&'static str);

    impl Registration {
        pub(super) fn new(name: &'static str) -> Self {
            LIVE.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(name);
            Self(name)
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
            let index = live.iter().position(|name| *name == self.0).unwrap();
            live.swap_remove(index);
        }
    }

    pub(in crate::daemon) fn names() -> Vec<&'static str> {
        LIVE.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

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
#[expect(
    clippy::disallowed_methods,
    reason = "the dedicated daemon owns SIGTERM and SIGINT until process exit"
)]
fn install_signal_handlers() -> io::Result<OwnedFd> {
    // CLOEXEC keeps the pipe out of spawned children (set atomically on
    // Linux, so no concurrent spawn can inherit it); O_NONBLOCK on the write end
    // keeps a signal storm from blocking inside the handler. The accept
    // loop only polls the read end, so its O_NONBLOCK is immaterial.
    let (read, write) = crate::pty::pipe_cloexec_nonblocking()?;
    // The handler and the watchdog write here until the process exits,
    // so the static holds the write end for the process lifetime.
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
    startup: Option<File>,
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
            if let Ok(f) = crate::file_io::open_owned(&pid_path) {
                let _ = f.set_modified(now);
            }
        } else {
            let _ = write_pidfile(&pid_path);
        }
        true
    }
}

impl Drop for Claim {
    /// Remove socket and pidfile on the way out — unless a successor
    /// has taken the paths over, whose files they then are.
    fn drop(&mut self) {
        // A pidfile failure still holds the ownership flock. Reopening it
        // here would block on our own lock.
        let Some(_ownership) = self.startup.take().or_else(|| lock_ownership().ok()) else {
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

/// CLI-only daemon entry. Embedders use [`listener::spawn_embedded`].
/// Returns `Ok(())` on clean exit or an error if startup fails.
///
/// Steps:
///   1. After CLI detachment, create the runtime and state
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
    super::require_cli()?;
    let dir = paths::socket_dir();
    private_dir(&dir)?;
    let state_dir = paths::state_dir();
    private_dir(&state_dir)?;

    let ownership = lock_ownership()?;
    #[cfg(target_os = "macos")]
    super::watch_limits::raise_daemon_limit();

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
    let mut claim = Claim {
        lock: Mutex::new(lock),
        sock,
        sock_id,
        startup: Some(ownership),
    };
    write_pidfile(&paths::pid_path())?;
    drop(claim.startup.take());
    let claim = Arc::new(claim);

    let mut hooks = listener::ServeHooks::detached();
    hooks.wake = Some(install_signal_handlers()?);

    // Leave the target absent if import fails so the next startup can
    // retry. Opening an empty database here would suppress later imports.
    if let Err(e) = state::import_legacy_db(&dir, &state_dir) {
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
    #[cfg(not(test))]
    super::git_scan::enable_helpers()?;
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

    let watchdog = spawn_watchdog(
        &hooks,
        state_tx.clone(),
        Arc::clone(&claim),
        outputs,
        retention,
    )?;

    let mut startup = Jobs::default();
    if let Some(cwd) = std::env::var_os(super::INITIAL_CWD_ENV)
        .map(std::path::PathBuf::from)
        .filter(|cwd| cwd.is_absolute())
    {
        let tx = state_tx.clone();
        let _ = startup.spawn("chevrond-initial-git", move |_| {
            listener::warm_worktree(&cwd, &tx);
        });
    }

    let tx = state_tx.clone();
    let db_path = state_dir.join(paths::DB_FILE);
    let _ = startup.spawn("chevrond-prewarm", move |cancel| {
        if let Some(repos) = super::git_scan::startup_candidates(&db_path, cancel)
            && !repos.is_empty()
            && !cancel.cancelled()
        {
            let _ = tx.send(state::StateMsg::Prewarm(repos));
        }
    });

    listener::serve_loop(&unix_listener, &state_tx, &hooks);

    // Orderly drain: no further event is accepted (handlers answer ERR
    // and the client spools), the actor processes everything already
    // queued (lifecycle commits included) and drops its subscriber
    // senders so relay connections close, then we release the files.
    // The flock releases when the process exits.
    hooks.shutting_down.store(true, Ordering::SeqCst);
    hooks.intake.close();
    // Spool ingestion can still need the actor to acknowledge a write.
    drop(watchdog);
    drop(startup);
    let _ = state_join.join();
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
) -> io::Result<Worker> {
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
    let (stop, wake) = std::sync::mpsc::channel::<()>();
    Worker::spawn(
        "chevrond-watchdog",
        move || drop(stop),
        move || {
            let mut last_prune = Instant::now();
            loop {
                if wake.recv_timeout(tick) != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    || shutting_down.load(Ordering::SeqCst)
                {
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
        },
    )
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
    let s = crate::file_io::read_owned(path, 128)?;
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
    // A legacy daemon closes after rejecting HELLO 2. Never reconnect
    // to a successor that took over the path during negotiation.
    let reconnect = || {
        let _ownership = try_lock_exclusive(&paths::ownership_lock_path())?;
        if id.is_none() || file_id(&sock) != id {
            return Err(io::Error::other("daemon socket replaced"));
        }
        let legacy = UnixStream::connect(&sock)?;
        if file_id(&sock) != id {
            return Err(io::Error::other("daemon socket replaced"));
        }
        Ok(legacy)
    };
    if !client::request_shutdown(conn, deadline, reconnect) {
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
            crate::cli_print!("chevrond: not running\n");
            return 1;
        }
        Err(refusal) => {
            crate::cli_print!("chevrond: not running (unsafe runtime directory: {refusal})\n");
            return 1;
        }
    }
    let pid_path = paths::pid_path();
    let Ok(pid) = read_pidfile(&pid_path) else {
        crate::cli_print!("chevrond: not running\n");
        return 1;
    };
    if pid_alive(pid) {
        crate::cli_print!("chevrond: running (pid {pid})\n");
        0
    } else {
        crate::cli_print!("chevrond: not running (stale pidfile, pid {pid})\n");
        1
    }
}

fn write_pidfile(path: &Path) -> io::Result<()> {
    let pid = std::process::id();
    crate::file_io::publish(path, pid.to_string().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn cancellation_wakes_early_and_late_registrations_once() {
        let cancel = Cancellation::default();
        let (send, received) = std::sync::mpsc::channel();
        let early = send.clone();
        cancel.on_cancel(move || early.send(1).unwrap());
        cancel.cancel();
        cancel.on_cancel(move || send.send(2).unwrap());
        cancel.cancel();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), [1, 2]);
    }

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
