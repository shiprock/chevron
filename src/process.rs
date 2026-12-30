//! One production launch site for all Chevron subprocesses.
//!
//! Finite probes own a process group. Socket workers and PTY children
//! own a single child. Only daemon startup deliberately transfers lifetime
//! beyond the launching CLI. Keep the raw Child private so a wait cannot
//! bypass PID accounting. See docs/cache-design.md for supervision policy.

use std::io::{self, Read, Write};
#[cfg(any(feature = "daemon", feature = "host"))]
use std::os::fd::OwnedFd;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// macOS sets close-on-exec after creating a pipe. Serialize that window
/// with every Chevron spawn, including the pipes created inside Command.
/// Never hold the guard while waiting for a child or performing I/O.
#[cfg(target_os = "macos")]
pub(crate) fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn launch(command: &mut Command, deadline: Option<Deadline>) -> io::Result<Child> {
    #[cfg(target_os = "macos")]
    let _guard = spawn_lock();
    // The spawn lock itself can consume the entire budget. Never start
    // an expired command after an earlier launch finally unblocks.
    if deadline.is_some_and(|limit| limit.remaining().is_none()) {
        return Err(io::ErrorKind::TimedOut.into());
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "sole production spawn site, including detached daemon startup"
    )]
    command.spawn()
}

#[cfg(any(feature = "daemon", feature = "host"))]
fn new_session(command: &mut Command, controlling_fd: Option<libc::c_int>) {
    // SAFETY: after fork, use only the captured descriptor number, setsid
    // and TIOCSCTTY. Command has already installed the child stdio.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = controlling_fd {
                // macOS needs widening, Linux already supplies c_ulong.
                #[allow(clippy::useless_conversion)]
                let request: libc::c_ulong = libc::TIOCSCTTY.into();
                if libc::ioctl(fd, request, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

/// Only a one-shot CLI may start the daemon. The new session outlives
/// that CLI, and the system adopts the child when the launcher exits.
#[cfg(feature = "daemon")]
pub(crate) fn spawn_daemon(cwd: Option<&std::path::Path>, deadline: Deadline) -> io::Result<()> {
    use crate::daemon::INITIAL_CWD_ENV;

    let mut command = Command::new(std::env::current_exe()?);
    if let Some(cwd) = cwd.filter(|cwd| cwd.is_absolute()) {
        command.env(INITIAL_CWD_ENV, cwd);
    } else {
        command.env_remove(INITIAL_CWD_ENV);
    }
    command
        .args(["daemon", "serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    new_session(&mut command, None);
    launch(&mut command, Some(deadline)).map(drop)
}

#[cfg(any(feature = "daemon", feature = "host"))]
#[derive(Clone, Copy)]
pub(crate) enum TerminalInput {
    Slave,
    #[cfg(feature = "daemon")]
    Inherit,
}

/// A single monotonic budget, including startup, protocol I/O and exit.
/// A relative duration avoids overflow for very large configured timeouts.
#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    start: Instant,
    budget: Duration,
}

impl Deadline {
    pub(crate) fn after(budget: Duration) -> Self {
        Self {
            start: Instant::now(),
            budget,
        }
    }

    #[cfg(feature = "daemon")]
    pub(crate) fn until(end: Instant) -> Self {
        let start = Instant::now();
        Self {
            start,
            budget: end.saturating_duration_since(start),
        }
    }

    pub(crate) fn remaining(self) -> Option<Duration> {
        self.budget
            .checked_sub(self.start.elapsed())
            .filter(|left| !left.is_zero())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "shared launch point for supervised work and daemon lifecycle owners"
)]
pub(crate) fn spawn_thread(
    name: &'static str,
    run: impl FnOnce() + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(name.into()).spawn(run)
}

/// The owner may retain a cancellation token alongside each handle.
/// Never join a running job to make room for the next one.
pub(crate) fn reap_finished<T>(slots: &mut Vec<(T, std::thread::JoinHandle<()>)>) {
    let mut index = 0;
    while index < slots.len() {
        if slots[index].1.is_finished() {
            let (_, handle) = slots.swap_remove(index);
            let _ = handle.join();
        } else {
            index += 1;
        }
    }
}

/// Process-lifetime admission for blocking work. There is no overflow
/// queue. The daemon actor owns the FIFO for coalesced refreshes.
/// A caller can abandon its ticket without freeing a running slot.
pub(crate) struct Supervisor {
    name: &'static str,
    capacity: usize,
    slots: Mutex<Vec<((), std::thread::JoinHandle<()>)>>,
}

pub(crate) struct Ticket<T> {
    deadline: Deadline,
    result: mpsc::Receiver<T>,
}

impl<T> Ticket<T> {
    pub(crate) fn wait(self) -> io::Result<T> {
        let left = self.deadline.remaining().ok_or(io::ErrorKind::TimedOut)?;
        let result = self.result.recv_timeout(left).map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
            mpsc::RecvTimeoutError::Disconnected if self.deadline.remaining().is_none() => {
                io::ErrorKind::TimedOut
            }
            mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
        })?;
        self.deadline.remaining().ok_or(io::ErrorKind::TimedOut)?;
        Ok(result)
    }

    #[cfg(all(feature = "daemon", not(test)))]
    pub(crate) fn ready(&self) -> Option<T> {
        self.result.try_recv().ok()
    }
}

impl Supervisor {
    pub(crate) const fn new(name: &'static str, capacity: usize) -> Self {
        Self {
            name,
            capacity,
            slots: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn submit<T: Send + 'static>(
        &self,
        deadline: Deadline,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<Ticket<T>> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        reap_finished(&mut slots);
        if slots.len() >= self.capacity {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        deadline.remaining().ok_or(io::ErrorKind::TimedOut)?;
        let (tx, result) = mpsc::sync_channel(1);
        let worker = spawn_thread(self.name, move || {
            if deadline.remaining().is_some() {
                let value = job();
                if deadline.remaining().is_some() {
                    let _ = tx.send(value);
                }
            }
        })?;
        slots.push(((), worker));
        Ok(Ticket { deadline, result })
    }

    pub(crate) fn run<T: Send + 'static>(
        &self,
        deadline: Deadline,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        self.submit(deadline, job)?.wait()
    }
}

// Share only the right to signal a live group. A one-shot CLI may exit as
// soon as its ticket expires. Request the kill before returning in that case.
// Cancellation before registration must also stop a late launch.
#[derive(Default)]
enum GroupState {
    #[default]
    Starting,
    Live(libc::pid_t),
    Closed,
}

type Group = Arc<Mutex<GroupState>>;

fn terminate(group: &Group) {
    let mut live = group.lock().unwrap_or_else(PoisonError::into_inner);
    if let GroupState::Live(pid) = std::mem::replace(&mut *live, GroupState::Closed) {
        // SAFETY: the leader still reserves this group ID until try_wait.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

// Observe without reaping. Even a successful leader may leave descendants
// that redirected all their streams. Its zombie pins the group ID until
// the worker or the timing-out caller has finished signaling the group.
fn exited(child: &Child) -> io::Result<bool> {
    // SAFETY: siginfo_t is plain C data. Initialize si_pid for WNOHANG.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: waitid writes to our initialized siginfo_t for this child.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if result == 0 {
            // SAFETY: waitid reports child information or leaves si_pid zero.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// A spawned child that is killed and reaped on drop unless it was
/// already waited for.
///
/// All waits go through the guard so group cleanup never signals a
/// released PID.
pub(crate) struct ChildGuard {
    child: Child,
    /// The child leads its own process group, and drop kills the group.
    group: Option<Group>,
    /// The guard reaped the child, so its pid may already be reused.
    reaped: bool,
}

impl ChildGuard {
    /// Spawn `command`.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Command::spawn`].
    #[cfg(any(test, feature = "daemon", feature = "host"))]
    fn spawn(command: &mut Command) -> io::Result<Self> {
        Self::start(command, None, None)
    }

    /// Spawn `command` as the leader of a new process group. Both
    /// normal exit and early drop kill any remaining group members.
    ///
    /// Not for a child that calls `setsid` itself: it would then already be
    /// in a process group, and `setsid` fails for a group leader.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Command::spawn`].
    fn spawn_group(command: &mut Command, group: Group, deadline: Deadline) -> io::Result<Self> {
        guard_probe_parent(command);
        Self::start(command.process_group(0), Some(group), Some(deadline))
    }

    fn start(
        command: &mut Command,
        group: Option<Group>,
        deadline: Option<Deadline>,
    ) -> io::Result<Self> {
        let guard = Self {
            child: launch(command, deadline)?,
            group,
            reaped: false,
        };
        if let Some(signal) = &guard.group {
            let mut state = signal.lock().unwrap_or_else(PoisonError::into_inner);
            let cancelled = matches!(*state, GroupState::Closed);
            // A Unix child ID is a positive pid_t.
            *state = GroupState::Live(guard.child.id().cast_signed());
            if cancelled || deadline.is_some_and(|d| d.remaining().is_none()) {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(guard)
    }

    /// Consume the command so parent copies of the slave close before
    /// the caller pumps the master. Capture retains its own drain guard.
    #[cfg(any(feature = "daemon", feature = "host"))]
    pub(crate) fn terminal(
        mut command: Command,
        slave: OwnedFd,
        input: TerminalInput,
    ) -> io::Result<Self> {
        command.stdin(match input {
            TerminalInput::Slave => Stdio::from(slave.try_clone()?),
            #[cfg(feature = "daemon")]
            TerminalInput::Inherit => Stdio::inherit(),
        });
        command.stdout(slave.try_clone()?).stderr(slave);
        // stdout is the slave even when capture inherits a pipe as stdin.
        new_session(&mut command, Some(libc::STDOUT_FILENO));
        Self::spawn(&mut command)
    }

    /// The worker speaks its own protocol over stdin/stdout. Dropping
    /// the builder here is necessary for the parent to observe EOF.
    #[cfg(feature = "daemon")]
    pub(crate) fn socket(
        mut command: Command,
        deadline: Deadline,
    ) -> io::Result<(Self, UnixStream)> {
        let (parent, peer) = socket_pair()?;
        command
            .stdin(OwnedFd::from(peer.try_clone()?))
            .stdout(OwnedFd::from(peer))
            .stderr(Stdio::null());
        Ok((Self::start(&mut command, None, Some(deadline))?, parent))
    }

    #[cfg(test)]
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    /// Call after draining the transport. Until then, a group leader's
    /// unreaped PID protects its group from reuse on a timeout.
    pub(crate) fn wait_until(
        &mut self,
        deadline: Deadline,
        interval: Duration,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<ExitStatus> {
        while let Some(left) = deadline.remaining() {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(left.min(interval));
        }
        Err(io::ErrorKind::TimedOut.into())
    }

    /// [`Child::try_wait`], recording that the child was reaped.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Child::try_wait`].
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if !self.reaped
            && let Some(group) = &self.group
        {
            match exited(&self.child) {
                Ok(false) => return Ok(None),
                Ok(true) => terminate(group),
                Err(error) => {
                    if error.raw_os_error() == Some(libc::ECHILD) {
                        // An external reaper has already released the PID.
                        *group.lock().unwrap_or_else(PoisonError::into_inner) = GroupState::Closed;
                        self.reaped = true;
                    }
                    return Err(error);
                }
            }
        }
        let status = self.child.try_wait()?;
        self.reaped |= status.is_some();
        Ok(status)
    }

    /// [`Child::wait`], recording that the child was reaped.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Child::wait`].
    #[cfg(any(test, feature = "daemon", feature = "host"))]
    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        // Only single-child terminal sessions use blocking wait.
        debug_assert!(self.group.is_none());
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        // The unreaped child, running or a zombie, still holds its pid, so
        // the group id cannot name anyone else's processes.
        if let Some(group) = &self.group {
            terminate(group);
        } else {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

pub(crate) fn set_nonblocking(fd: BorrowedFd<'_>) -> std::io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: fcntl on a descriptor the caller owns.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn helper_executable() -> io::Result<std::path::PathBuf> {
    // On Linux, keep using the running image even after an upgrade
    // replaces or removes the installed executable.
    let proc_exe = std::path::Path::new("/proc/self/exe");
    if cfg!(target_os = "linux") && proc_exe.exists() {
        Ok(proc_exe.to_path_buf())
    } else {
        std::env::current_exe()
    }
}

const PROBE: &str = "--internal-probe-v1";
static CLI: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Opt into the same finite-probe launch handshake as the Chevron CLI.
///
/// Call at the start of main, before argument parsing or other initialization.
/// This reserves the internal probe subcommand and lets the current executable
/// run arbitrary commands supplied by its caller. Only opt in for unprivileged
/// command-line hosts where callers already have that ability. A helper
/// invocation replaces the process or exits without returning to the host.
pub fn init_probe_launcher() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(PROBE)) {
        let _ = CLI.set(());
        return;
    }
    let Some(fd) = args
        .next()
        .and_then(|arg| arg.to_str()?.parse::<i32>().ok())
    else {
        std::process::exit(1);
    };
    let Some(program) = args.next() else {
        std::process::exit(1);
    };
    // A CLI exiting during spawn closes the socket without authorizing exec.
    let mut go = [0_u8];
    // SAFETY: recv writes at most one byte into go and rejects invalid fds.
    let received = unsafe { libc::recv(fd, go.as_mut_ptr().cast(), 1, 0) };
    if received != 1 || go != [1] {
        std::process::exit(1);
    }
    // SAFETY: mark the inherited socket close-on-exec again. Success
    // delivers EOF to the worker. Failure returns the original errno.
    let error = if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        io::Error::last_os_error()
    } else {
        Command::new(program).args(args).exec()
    };
    let bytes = error.raw_os_error().unwrap_or(libc::EIO).to_ne_bytes();
    // SAFETY: bytes is valid for the duration of send.
    unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), 0) };
    std::process::exit(1);
}

fn socket_pair() -> io::Result<(UnixStream, UnixStream)> {
    #[cfg(target_os = "macos")]
    let _guard = spawn_lock();
    UnixStream::pair()
}

// If the host exits while its worker is stuck in spawn, reject the orphan
// before exec. This also covers hosts without the CLI launch handshake.
fn guard_probe_parent(command: &mut Command) {
    let host = std::process::id().cast_signed();
    // SAFETY: after fork only query the parent, and on Linux arm the
    // parent-death signal via the kernel. No allocation or locks.
    unsafe {
        command.pre_exec(move || {
            // Arm first. The signal covers subsequent worker exit, and
            // getppid catches a host already gone when the signal was armed.
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != host {
                libc::_exit(1);
            }
            Ok(())
        });
    }
}

// Command::spawn can block until after exec. Start a copy of Chevron that
// cannot exec the target until the worker has published the group's PID.
fn prepare_probe(command: &mut Command) -> io::Result<Option<UnixStream>> {
    if CLI.get().is_none() {
        return Ok(None);
    }
    let (parent, peer) = socket_pair()?;
    let mut helper = Command::new(helper_executable()?);
    helper
        .arg(PROBE)
        .arg(peer.as_raw_fd().to_string())
        .arg(command.get_program())
        .args(command.get_args());
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            helper.env(name, value);
        } else {
            helper.env_remove(name);
        }
    }
    if let Some(dir) = command.get_current_dir() {
        helper.current_dir(dir);
    }
    // SAFETY: the closure owns peer through fork. Only fcntl runs in the
    // child, so the socket remains private across concurrent launches.
    unsafe {
        helper.pre_exec(move || {
            if libc::fcntl(peer.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    *command = helper;
    Ok(Some(parent))
}

fn release_probe(mut socket: UnixStream, deadline: Deadline) -> io::Result<()> {
    let left = deadline.remaining().ok_or(io::ErrorKind::TimedOut)?;
    socket.set_read_timeout(Some(left))?;
    socket.write_all(&[1])?;
    let mut errno = [0; 4];
    if socket.read(&mut errno[..1])? == 0 {
        return Ok(());
    }
    socket.read_exact(&mut errno[1..])?;
    Err(io::Error::from_raw_os_error(i32::from_ne_bytes(errno)))
}

/// Direct argv execution for finite probes. Callers decide which statuses
/// and output encodings are meaningful. Each stream has its own byte limit.
pub(crate) fn output(
    program: &str,
    args: &[&str],
    timeout: Duration,
    limit: usize,
) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args);
    capture(command, timeout, limit)
}

fn capture(command: Command, timeout: Duration, limit: usize) -> io::Result<Output> {
    run(command, timeout, limit, &[], |command| {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    })
}

/// Shell syntax is only for explicitly configured shell commands.
pub(crate) fn shell_output(
    command: &str,
    cwd: Option<&std::path::Path>,
    timeout: Duration,
    max_bytes: usize,
) -> Option<String> {
    let mut shell = Command::new("sh");
    shell.args(["-c", command]);
    if let Some(dir) = cwd {
        shell.current_dir(dir);
    }
    let result = run(shell, timeout, max_bytes, &[], |command| {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
    })
    .ok()?;
    if !result.status.success() {
        return None;
    }
    let text = String::from_utf8(result.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// A renderer needs the real terminal as stdout for capability detection.
#[cfg(feature = "banner")]
pub(crate) fn render(command: Command, input: &[u8], timeout: Duration) -> io::Result<ExitStatus> {
    run(command, timeout, 0, input, |command| {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    })
    .map(|result| result.status)
}

// Take one chunk at a time so a continuously writable pipe cannot
// starve the other descriptors or prevent the deadline check.
fn drain(pipe: &mut Option<impl Read>, buf: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
    let Some(reader) = pipe else { return Ok(false) };
    let mut chunk = [0; 8192];
    match reader.read(&mut chunk) {
        Ok(0) => *pipe = None,
        Ok(n) => {
            if n > limit.saturating_sub(buf.len()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "command output exceeds limit",
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Err(e) if retryable(&e) => return Ok(false),
        Err(e) => return Err(e),
    }
    Ok(true)
}

fn retryable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn run(
    mut command: Command,
    timeout: Duration,
    limit: usize,
    input: &[u8],
    configure: fn(&mut Command),
) -> io::Result<Output> {
    static PROBES: Supervisor = Supervisor::new("chevron-probe", 16);
    let deadline = Deadline::after(timeout);
    let input = input.to_vec();
    let group = Group::default();
    let signal = Arc::clone(&group);
    let result = PROBES.run(deadline, move || {
        let gate = prepare_probe(&mut command)?;
        configure(&mut command);
        let guard = ChildGuard::spawn_group(&mut command, group, deadline)?;
        drop(command);
        if let Some(socket) = gate {
            release_probe(socket, deadline)?;
        }
        communicate(guard, deadline, limit, &input)
    });
    if result.is_err() {
        terminate(&signal);
    }
    result?
}

fn communicate(
    mut guard: ChildGuard,
    deadline: Deadline,
    limit: usize,
    mut input: &[u8],
) -> io::Result<Output> {
    let mut stdin = guard.child.stdin.take();
    let mut out = guard.child.stdout.take();
    let mut err = guard.child.stderr.take();
    for fd in [
        stdin.as_ref().map(AsFd::as_fd),
        out.as_ref().map(AsFd::as_fd),
        err.as_ref().map(AsFd::as_fd),
    ]
    .into_iter()
    .flatten()
    {
        set_nonblocking(fd)?;
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    while let Some(left) = deadline.remaining() {
        let mut progressed = drain(&mut out, &mut stdout, limit)?;
        progressed |= drain(&mut err, &mut stderr, limit)?;
        if let Some(writer) = stdin.as_mut() {
            if !input.is_empty() {
                match writer.write(input) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        input = &input[n..];
                        progressed = true;
                    }
                    Err(e) if retryable(&e) => {}
                    Err(e) => return Err(e),
                }
            }
            if input.is_empty() {
                stdin = None;
            }
        }
        if stdin.is_none() && out.is_none() && err.is_none() {
            let status = guard.wait_until(deadline, Duration::from_millis(5), || false)?;
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(5).min(left));
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

/// Bound the whole test, including joins on failure. Also isolates the
/// worker registry and deliberately inheritable descriptors from parallel tests.
/// Returns true in the parent once the child has completed the test.
#[cfg(all(test, any(feature = "daemon", target_os = "macos")))]
pub(crate) fn run_isolated_test(name: &str, timeout: Duration) -> bool {
    const CHILD: &str = "CHEVRON_ISOLATED_TEST";
    if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new(name)) {
        return false;
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name);
    let result = capture(command, timeout, 64 * 1024).unwrap_or_else(|err| panic!("{name}: {err}"));
    assert!(
        result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
        "{name}: {} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn concurrent_spawn_cannot_pin_another_pipe() {
        // Expose an inheritable descriptor only in an isolated test process.
        if run_isolated_test(
            "process::tests::concurrent_spawn_cannot_pin_another_pipe",
            Duration::from_secs(15),
        ) {
            return;
        }

        let guard = spawn_lock();
        let (mut read, write) = std::io::pipe().unwrap();
        set_nonblocking(read.as_fd()).unwrap();
        // Recreate the window between pipe(2) and fcntl(2).
        // SAFETY: write owns this descriptor throughout both fcntl calls.
        assert_eq!(
            unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        std::thread::scope(|s| {
            let (started, starting) = std::sync::mpsc::channel();
            let (send, spawned) = std::sync::mpsc::channel();
            s.spawn(move || {
                started.send(()).unwrap();
                let child = ChildGuard::spawn(Command::new("/bin/sleep").arg("30")).unwrap();
                send.send(child).unwrap();
            });
            starting.recv().unwrap();
            let early = spawned.recv_timeout(Duration::from_millis(150));
            // SAFETY: restore close-on-exec before allowing the spawn to proceed.
            assert_eq!(
                unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
            drop(guard);
            let mut child = early.unwrap_or_else(|_| spawned.recv().unwrap());
            drop(write);
            assert!(child.try_wait().unwrap().is_none());
            assert_eq!(
                read.read(&mut [0]).unwrap(),
                0,
                "child inherited the pipe writer"
            );
        });
    }

    #[test]
    fn expired_ticket_retains_capacity_through_cleanup_and_discards_late_output() {
        let workers = Supervisor::new("test-blocked-cleanup", 1);
        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let budget = Deadline::after(Duration::from_millis(500));
        let ticket = workers
            .submit(budget, move || {
                let child = ChildGuard::spawn(Command::new("sleep").arg("30")).unwrap();
                entered.send(child.id()).unwrap();
                let _ = blocked.recv();
                drop(child);
                "obsolete"
            })
            .unwrap();
        let pid = started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(exists(pid));
        let next = Deadline::after(Duration::from_secs(5));
        for _ in 0..100 {
            assert_eq!(
                workers.run(next, || ()).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
        release.send(()).unwrap();
        loop {
            match workers.run(next, || "fresh") {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && next.remaining().is_some() => {
                    std::thread::yield_now();
                }
                result => {
                    assert_eq!(result.unwrap(), "fresh");
                    break;
                }
            }
        }
        assert!(!exists(pid));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn expired_launch_never_runs_after_spawn_lock_is_released() {
        if run_isolated_test(
            "process::tests::expired_launch_never_runs_after_spawn_lock_is_released",
            Duration::from_secs(10),
        ) {
            return;
        }
        let workers = Supervisor::new("test-blocked-launch", 1);
        let (start, entered) = mpsc::channel();
        let (done, outcome) = mpsc::channel();
        let lock = spawn_lock();
        let budget = Deadline::after(Duration::from_millis(500));
        let ticket = workers
            .submit(budget, move || {
                start.send(()).unwrap();
                let result =
                    ChildGuard::spawn_group(&mut Command::new("true"), Group::default(), budget);
                done.send(result.err().map(|e| e.kind())).unwrap();
            })
            .unwrap();
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(outcome.try_recv().is_err());
        drop(lock);
        assert_eq!(
            outcome.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(io::ErrorKind::TimedOut)
        );
    }

    #[test]
    fn probe_drains_both_pipes_and_preserves_status() {
        let result = output(
            "sh",
            &[
                "-c",
                "head -c 100000 /dev/zero >&2; head -c 100000 /dev/zero; exit 8",
            ],
            Duration::from_secs(30),
            100_000,
        )
        .unwrap();
        assert_eq!(result.status.code(), Some(8));
        assert_eq!(result.stdout.len(), 100_000);
        assert_eq!(result.stderr.len(), 100_000);
    }

    fn test_socket(timeout: Duration) -> (UnixStream, Stdio) {
        let (control, peer) = socket_pair().unwrap();
        for socket in [&control, &peer] {
            socket.set_read_timeout(Some(timeout)).unwrap();
        }
        (control, Stdio::from(std::os::fd::OwnedFd::from(peer)))
    }

    #[test]
    fn cleanup_is_scoped_to_the_original_process_group() {
        const MODE: &str = "CHEVRON_TEST_CHANGE_GROUP";
        if let Ok(mode) = std::env::var(MODE) {
            let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
            // SAFETY: only change this isolated grandchild's own group.
            let changed = unsafe {
                if mode == "session" {
                    libc::setsid()
                } else {
                    libc::setpgid(0, 0)
                }
            };
            assert_ne!(changed, -1, "{}", io::Error::last_os_error());
            control.write_all(b"R").unwrap();
            let mut byte = [0];
            control.read_exact(&mut byte).unwrap();
            control.write_all(&byte).unwrap();
            return;
        }

        for mode in ["group", "session"] {
            let timeout = Duration::from_secs(10);
            let (mut control, peer) = test_socket(timeout);
            // Save the control socket before sh redirects background stdin.
            let shell = ChildGuard::spawn_group(
                Command::new("/bin/sh")
                    .args(["-c", r#"exec 3<&0; "$BIN" --exact "$CASE" <&3 3<&- & wait"#])
                    .env("BIN", std::env::current_exe().unwrap())
                    .env(
                        "CASE",
                        "process::tests::cleanup_is_scoped_to_the_original_process_group",
                    )
                    .env(MODE, mode)
                    .stdin(peer)
                    .stdout(Stdio::null()),
                Group::default(),
                Deadline::after(timeout),
            )
            .unwrap();
            let mut ready = [0];
            control.read_exact(&mut ready).unwrap();
            assert_eq!(ready, [b'R']);
            drop(shell);
            // The escaped child replies and exits. EOF or timeout also
            // releases it on test failure, without signaling a saved PID.
            control.write_all(b"G").unwrap();
            let mut reply = Vec::new();
            control.read_to_end(&mut reply).unwrap();
            assert_eq!(reply, b"G");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_probe_leader_dies_with_its_host() {
        const HOST: &str = "CHEVRON_TEST_EXIT_AFTER_EXEC";
        if std::env::var_os(HOST).is_some() {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf R >&0; read -r line"]);
            let _ = run(command, Duration::from_secs(30), 0, &[], |_| {});
            panic!("probe returned before the host exited");
        }

        let (mut control, peer) = test_socket(Duration::from_secs(30));
        control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let host = ChildGuard::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::running_probe_leader_dies_with_its_host",
                ])
                .env(HOST, "1")
                .stdin(peer)
                .stdout(Stdio::null()),
        )
        .unwrap();
        let mut byte = [0];
        control.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'R']);
        // The shell is waiting for input. Only the parent-death signal
        // should close its end of the socket before the read timeout.
        drop(host);
        assert_eq!(control.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn embedded_probe_does_not_exec_after_host_exits_during_spawn() {
        const HOST: &str = "CHEVRON_TEST_EXIT_DURING_SPAWN";
        if std::env::var_os(HOST).is_some() {
            // The test binary is a library host with no Chevron CLI dispatch.
            // Keep the probe in spawn until this process has timed out and exited.
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf ran >&0"]);
            // SAFETY: one-byte operations on the inherited test socket only.
            unsafe {
                command.pre_exec(|| {
                    let mut go = 0_u8;
                    if libc::write(0, b"R".as_ptr().cast(), 1) != 1
                        || libc::read(0, (&raw mut go).cast(), 1) != 1
                        || go != b'G'
                    {
                        libc::_exit(2);
                    }
                    Ok(())
                });
            }
            let result = run(command, Duration::from_millis(500), 0, &[], |_| {});
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            std::process::exit(0);
        }

        let timeout = Duration::from_secs(10);
        let (mut control, peer) = test_socket(timeout);
        let mut host = ChildGuard::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::tests::embedded_probe_does_not_exec_after_host_exits_during_spawn",
                ])
                .env(HOST, "1")
                .stdin(peer)
                .stdout(Stdio::null()),
        )
        .unwrap();
        let mut ready = [0];
        control.read_exact(&mut ready).unwrap();
        assert_eq!(ready, [b'R']);
        let status = host
            .wait_until(Deadline::after(timeout), Duration::from_millis(5), || false)
            .unwrap();
        assert!(status.success());
        control.write_all(b"G").unwrap();
        let mut ran = Vec::new();
        control.read_to_end(&mut ran).unwrap();
        assert!(ran.is_empty(), "probe ran after its host exited: {ran:?}");
    }

    #[test]
    fn cancellation_before_registration_reaps_a_late_launch() {
        let group = Group::default();
        terminate(&group);
        let result = ChildGuard::spawn_group(
            Command::new("sleep").arg("30"),
            Arc::clone(&group),
            Deadline::after(Duration::from_secs(5)),
        );
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
        assert!(matches!(*group.lock().unwrap(), GroupState::Closed));
    }

    #[test]
    fn probe_exit_cleans_redirected_descendants_and_preserves_status() {
        for code in [0, 8] {
            let script = format!("sleep 5 </dev/null >/dev/null 2>&1 & echo $!; exit {code}");
            let result = output("sh", &["-c", &script], Duration::from_secs(10), 128).unwrap();
            assert_eq!(result.status.code(), Some(code));
            let pid = std::str::from_utf8(&result.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while exists(pid) {
                assert!(
                    Instant::now() < deadline,
                    "descendant {pid} survived exit {code}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn probe_limits_include_stderr_and_descendants() {
        let result = output(
            "sh",
            &["-c", "printf oversize >&2"],
            Duration::from_secs(30),
            3,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let result = output(
            "sh",
            &["-c", "sleep 3 >/dev/null & exit 0"],
            Duration::from_millis(100),
            128,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[cfg(feature = "banner")]
    #[test]
    fn renderer_cannot_block_on_an_unread_input_pipe() {
        let result = render(
            {
                let mut cmd = Command::new("sleep");
                cmd.arg("3");
                cmd
            },
            &vec![1; 1024 * 1024],
            Duration::from_millis(100),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    /// Whether `pid` still names a process (running or a zombie).
    fn exists(pid: u32) -> bool {
        let pid = libc::pid_t::try_from(pid).unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn timeout_and_cancellation_keep_the_child_owned_until_cleanup() {
        for (budget, cancel, expected) in [
            (Duration::ZERO, false, io::ErrorKind::TimedOut),
            (Duration::from_secs(5), true, io::ErrorKind::Interrupted),
        ] {
            let mut child = ChildGuard::spawn(Command::new("sleep").arg("30")).unwrap();
            let pid = child.id();
            let err = child
                .wait_until(Deadline::after(budget), Duration::from_millis(1), || cancel)
                .unwrap_err();
            assert_eq!(err.kind(), expected);
            assert!(exists(pid));
            drop(child);
            assert!(!exists(pid));
        }
    }

    #[cfg(feature = "daemon")]
    #[test]
    fn socket_worker_closes_parent_copies_so_eof_precedes_reap() {
        let budget = Duration::from_secs(5);
        let deadline = Deadline::after(budget);
        let (mut child, mut socket) = ChildGuard::socket(Command::new("cat"), deadline).unwrap();
        socket.set_read_timeout(Some(budget)).unwrap();
        socket.write_all(b"hello").unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        socket.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"hello");
        assert!(
            child
                .wait_until(deadline, Duration::from_millis(1), || false)
                .unwrap()
                .success()
        );
    }

    #[test]
    fn dropping_a_running_child_kills_and_reaps_it() {
        let child = ChildGuard::spawn(Command::new("sleep").arg("30")).unwrap();
        let pid = child.id();
        assert!(exists(pid));
        drop(child);
        // Reaped, not merely killed: a zombie would still answer signal 0.
        assert!(!exists(pid), "child {pid} was left running or unreaped");
    }

    #[test]
    fn dropping_a_waited_child_keeps_its_status() {
        let mut child = ChildGuard::spawn(&mut Command::new("true")).unwrap();
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        drop(child);
        assert!(!exists(pid));
    }

    /// Spawn `script` in a group, read the pid of the background process
    /// it prints, drop the guard, and check that the process is gone.
    fn assert_drop_kills_descendant(script: &str) {
        use std::io::BufRead as _;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let mut guard = ChildGuard::spawn_group(
            Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped()),
            Group::default(),
            Deadline::after(Duration::from_secs(5)),
        )
        .unwrap();
        let mut line = String::new();
        io::BufReader::new(guard.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        assert!(exists(grandchild));
        drop(guard);
        // The grandchild is not ours to reap; wait for its new parent to
        // reap it after the kill.
        let deadline = Instant::now() + Duration::from_secs(30);
        while exists(grandchild) {
            assert!(
                Instant::now() < deadline,
                "grandchild {grandchild} outlived the guard for {script:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn dropping_a_group_kills_descendants_of_a_running_child() {
        assert_drop_kills_descendant("sleep 30 & echo $!; wait");
    }

    #[test]
    fn dropping_a_group_kills_descendants_of_an_unreaped_child() {
        // The shell exits at once and stays a zombie until the guard drops.
        assert_drop_kills_descendant("sleep 30 & echo $!");
    }
}
