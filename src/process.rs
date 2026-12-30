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
#[cfg(any(test, feature = "daemon", not(target_os = "macos")))]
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
pub(crate) fn spawn_daemon(
    _cli: &crate::daemon::DaemonCli,
    cwd: Option<&std::path::Path>,
    deadline: Deadline,
) -> io::Result<()> {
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

#[cfg(any(not(target_os = "macos"), all(feature = "daemon", not(test))))]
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

#[cfg(not(target_os = "macos"))]
const PROBE: &str = "--internal-probe-v1";
#[cfg(not(target_os = "macos"))]
static CLI: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// macOS uses the system sandbox launcher for all hosts, including
/// embedded ones. Kept for callers that initialize on all platforms.
#[cfg(target_os = "macos")]
pub fn init_probe_launcher() {}

/// Opt into the same finite-probe launch handshake as the Chevron CLI.
///
/// Call at the start of main, before argument parsing or other initialization.
/// This reserves the internal probe subcommand and lets the current executable
/// run arbitrary commands supplied by its caller. Only opt in for unprivileged
/// command-line hosts where callers already have that ability. A helper
/// invocation replaces the process or exits without returning to the host.
#[cfg(not(target_os = "macos"))]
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

#[cfg(any(test, feature = "daemon", not(target_os = "macos")))]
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

// The parent withholds the profile until the new group is registered.
// An empty pipe is an invalid profile, so parent exit also denies exec.
// Darwin can set a new process group or session inside posix_spawn.
// Ordinary fork + exec and shell pipelines remain available.
#[cfg(target_os = "macos")]
const PROFILE: &[u8] = b"(version 1)(allow default)(deny syscall-unix (with no-report) (syscall-number SYS_setpgid SYS_setsid SYS_posix_spawn))";

#[cfg(target_os = "macos")]
type LaunchGate = std::io::PipeWriter;
#[cfg(not(target_os = "macos"))]
type LaunchGate = UnixStream;

#[cfg(target_os = "macos")]
fn prepare_probe(command: &mut Command, needs_stdin: bool) -> io::Result<Option<LaunchGate>> {
    // sandbox-exec reports missing executables as its own exit code. Preserve
    // NotFound for callers such as the banner renderer before wrapping argv.
    let program = std::path::Path::new(command.get_program());
    let cwd = command
        .get_current_dir()
        .unwrap_or_else(|| std::path::Path::new("."));
    if program.components().count() == 1
        && let Some(path) = std::env::var_os("PATH")
        && !std::env::split_paths(&path).any(|dir| cwd.join(dir).join(program).is_file())
    {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let (peer, parent) = {
        let _guard = spawn_lock();
        std::io::pipe()?
    };
    let mut helper = Command::new("/usr/bin/sandbox-exec");
    helper.arg("-f");
    if needs_stdin {
        // The renderer reads image data on stdin. Its separate profile
        // descriptor is read-only and already at EOF when the target runs.
        helper.arg(format!("/dev/fd/{}", peer.as_raw_fd()));
        inherit_gate(&mut helper, peer);
    } else {
        // Captured probes need only EOF on stdin. Reuse it for the profile
        // so the target inherits no additional descriptors.
        helper.arg("/dev/stdin").stdin(peer);
    }
    wrap_probe(command, helper);
    Ok(Some(parent))
}

#[cfg(target_os = "macos")]
fn release_probe(mut pipe: LaunchGate, deadline: Deadline) -> io::Result<()> {
    deadline.remaining().ok_or(io::ErrorKind::TimedOut)?;
    // One atomic write into an empty pipe. Closing it completes the profile.
    pipe.write_all(PROFILE)
}

// A seccomp filter follows fork and exec. Install it only in the new
// leader, after Command has assigned the group and before any probe code.
#[cfg(target_os = "linux")]
fn restrict_detach(command: &mut Command) {
    use libc::{BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, sock_filter};

    const fn instruction(code: u32, jt: u8, jf: u8, k: u32) -> sock_filter {
        // BPF opcodes are an 8-bit field, declared as u32 by libc.
        #[allow(clippy::cast_possible_truncation)]
        sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        }
    }
    const LOAD: u32 = BPF_LD | BPF_W | BPF_ABS;
    const EQ: u32 = BPF_JMP | BPF_JEQ | BPF_K;
    const DENY: sock_filter = instruction(
        BPF_RET | BPF_K,
        0,
        0,
        libc::SECCOMP_RET_ERRNO | libc::EPERM.cast_unsigned(),
    );
    // Syscall IDs are nonnegative 32-bit numbers declared as c_long.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    const SET_GROUP: u32 = libc::SYS_setpgid as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    const SET_SESSION: u32 = libc::SYS_setsid as u32;
    // Linux audit architecture = ELF machine plus ABI width and byte order.
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_0000 | libc::EM_X86_64 as u32;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_0000 | libc::EM_AARCH64 as u32;
    let mut filter = [
        // Reject alternate syscall tables on the supported 64-bit targets.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        instruction(LOAD, 0, 0, 4), // seccomp_data.arch
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        instruction(EQ, 1, 0, ARCH),
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        DENY,
        instruction(LOAD, 0, 0, 0), // seccomp_data.nr
        #[cfg(target_arch = "x86_64")]
        instruction(libc::BPF_ALU | libc::BPF_AND | BPF_K, 0, 0, !0x4000_0000), // x32
        instruction(EQ, 1, 0, SET_GROUP),
        instruction(EQ, 0, 1, SET_SESSION),
        DENY,
        instruction(BPF_RET | BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: only prctl calls with stack data in the child after fork.
    // The kernel copies the filter before returning. Fail closed on error.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog {
                // The fixed program above has at most nine instructions.
                #[allow(clippy::cast_possible_truncation)]
                len: filter.len() as u16,
                filter: filter.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    &raw const program,
                    0,
                    0,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

// A copy of Chevron waits for authorization before replacing itself.
#[cfg(not(target_os = "macos"))]
fn prepare_probe(command: &mut Command, needs_stdin: bool) -> io::Result<Option<LaunchGate>> {
    let gate = if CLI.get().is_some() {
        let (parent, peer) = socket_pair()?;
        let mut helper = Command::new(helper_executable()?);
        helper.arg(PROBE).arg(peer.as_raw_fd().to_string());
        inherit_gate(&mut helper, peer);
        wrap_probe(command, helper);
        Some(parent)
    } else {
        None
    };
    if !needs_stdin {
        command.stdin(Stdio::null());
    }
    #[cfg(target_os = "linux")]
    restrict_detach(command);
    Ok(gate)
}

fn wrap_probe(command: &mut Command, mut helper: Command) {
    helper.arg(command.get_program()).args(command.get_args());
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
    *command = helper;
}

fn inherit_gate(helper: &mut Command, peer: impl AsRawFd + Send + Sync + 'static) {
    // SAFETY: the closure owns peer through fork. Only fcntl runs in the
    // child, so the descriptor stays private across concurrent launches.
    unsafe {
        helper.pre_exec(move || {
            if libc::fcntl(peer.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "macos"))]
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
    run(command, timeout, limit, ProbeIo::Capture)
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
    let result = run(shell, timeout, max_bytes, ProbeIo::Shell).ok()?;
    if !result.status.success() {
        return None;
    }
    let text = String::from_utf8(result.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// A renderer needs the real terminal as stdout for capability detection.
#[cfg(feature = "banner")]
pub(crate) fn render(command: Command, input: &[u8], timeout: Duration) -> io::Result<ExitStatus> {
    run(command, timeout, 0, ProbeIo::Render(input.to_vec())).map(|result| result.status)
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

enum ProbeIo {
    Capture,
    Shell,
    #[cfg(feature = "banner")]
    Render(Vec<u8>),
    #[cfg(test)]
    ControlSocket(fn(&mut Command)),
    #[cfg(all(test, any(feature = "daemon", feature = "host", target_os = "macos")))]
    TestHost,
}

impl ProbeIo {
    fn configure(&self, command: &mut Command) -> io::Result<Option<LaunchGate>> {
        match self {
            Self::Capture | Self::Shell => {
                let gate = prepare_probe(command, false)?;
                let stderr = if matches!(self, Self::Capture) {
                    Stdio::piped()
                } else {
                    Stdio::null()
                };
                command.stdout(Stdio::piped()).stderr(stderr);
                Ok(gate)
            }
            #[cfg(feature = "banner")]
            Self::Render(_) => {
                let gate = prepare_probe(command, true)?;
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());
                Ok(gate)
            }
            #[cfg(test)]
            Self::ControlSocket(setup) => {
                let gate = prepare_probe(command, true)?;
                setup(command);
                Ok(gate)
            }
            // Only isolated test hosts create their own independent groups.
            #[cfg(all(test, any(feature = "daemon", feature = "host", target_os = "macos")))]
            Self::TestHost => Ok(None),
        }
    }
}

fn run(
    mut command: Command,
    timeout: Duration,
    limit: usize,
    streams: ProbeIo,
) -> io::Result<Output> {
    static PROBES: Supervisor = Supervisor::new("chevron-probe", 16);
    let deadline = Deadline::after(timeout);
    let group = Group::default();
    let signal = Arc::clone(&group);
    let result = PROBES.run(deadline, move || {
        let gate = streams.configure(&mut command)?;
        let guard = ChildGuard::spawn_group(&mut command, group, deadline)?;
        drop(command);
        if let Some(permit) = gate {
            release_probe(permit, deadline)?;
        }
        #[cfg(feature = "banner")]
        if let ProbeIo::Render(input) = streams {
            return communicate(guard, deadline, limit, &input);
        }
        communicate(guard, deadline, limit, &[])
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
#[cfg(all(test, any(feature = "daemon", feature = "host", target_os = "macos")))]
pub(crate) fn run_isolated_test(name: &str, timeout: Duration) -> bool {
    const CHILD: &str = "CHEVRON_ISOLATED_TEST";
    if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new(name)) {
        return false;
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let result = run(command, timeout, 64 * 1024, ProbeIo::TestHost)
        .unwrap_or_else(|err| panic!("{name}: {err}"));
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn probe_grandchild_cannot_leave_the_group() {
        const CHILD: &str = "CHEVRON_TEST_CHANGE_GROUP";
        if std::env::var_os(CHILD).is_some() {
            // A group leader already cannot call setsid. Exercise a real
            // grandchild, after both a fork and an exec of the test binary.
            assert_ne!(unsafe { libc::getpgrp() }, std::process::id().cast_signed());
            assert_eq!(unsafe { libc::setsid() }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            assert_eq!(unsafe { libc::setpgid(0, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
            #[cfg(target_os = "macos")]
            {
                let error = Command::new("/usr/bin/true")
                    .process_group(0)
                    .status()
                    .unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::EPERM));
            }
            return;
        }

        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", r#""$BIN" --exact "$CASE" & wait $!"#])
            .env("BIN", std::env::current_exe().unwrap())
            .env(
                "CASE",
                "process::tests::probe_grandchild_cannot_leave_the_group",
            )
            .env(CHILD, "1");
        let result = capture(shell, Duration::from_secs(10), 65536).unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_probe_requires_permission_even_after_parent_check() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran");
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(tmp.path())
            .args(["-c", "echo ran > ran"]);
        let gate = prepare_probe(&mut command, false).unwrap().unwrap();
        command.stderr(Stdio::null());
        let deadline = Deadline::after(Duration::from_secs(5));
        let mut helper = ChildGuard::spawn_group(&mut command, Group::default(), deadline).unwrap();
        drop(command);
        // The helper is past getppid and exec. Losing the parent here
        // closes the still-empty gate, including in a non-CLI host.
        drop(gate);
        assert!(
            !helper
                .wait_until(deadline, Duration::from_millis(5), || false)
                .unwrap()
                .success()
        );
        assert!(!marker.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_probe_leader_dies_with_its_host() {
        const HOST: &str = "CHEVRON_TEST_EXIT_AFTER_EXEC";
        if std::env::var_os(HOST).is_some() {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf R >&0; read -r line"]);
            let _ = run(
                command,
                Duration::from_secs(30),
                0,
                ProbeIo::ControlSocket(|_| {}),
            );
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
            let result = run(
                command,
                Duration::from_millis(500),
                0,
                ProbeIo::ControlSocket(|command| {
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
                }),
            );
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
