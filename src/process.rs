//! Child processes that are reaped on every exit path.
//!
//! Dropping a `std::process::Child` neither kills nor waits for it, so an
//! early return or `?` between `spawn` and `wait` leaves the child running
//! and, once it exits, a zombie for as long as this process lives.
//! [`ChildGuard`] closes that gap. `Command::spawn` is disallowed elsewhere
//! (see `clippy.toml`), so every child goes through here.
//!
//! Killing the child alone leaves its descendants running, so a shell
//! command abandoned on timeout can orphan the programs it started.
//! [`ChildGuard::spawn_group`] puts the child in a new process group and
//! kills the whole group on drop.

use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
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

/// A spawned child that is killed and reaped on drop unless it was
/// already waited for.
///
/// The inherent [`wait`](Self::wait) and [`try_wait`](Self::try_wait)
/// shadow the `Child` methods so the guard knows when the child's pid has
/// been released.
pub(crate) struct ChildGuard {
    child: Child,
    /// The child leads its own process group, and drop kills the group.
    group: bool,
    /// The guard reaped the child, so its pid may already be reused.
    reaped: bool,
}

impl ChildGuard {
    /// Spawn `command`.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Command::spawn`].
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        Self::start(command, false)
    }

    /// Spawn `command` as the leader of a new process group. Unless the
    /// child is reaped through the guard first, drop kills every process
    /// still in the group, including descendants the child started.
    ///
    /// Not for a child that calls `setsid` itself: it would then already be
    /// in a process group, and `setsid` fails for a group leader.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Command::spawn`].
    pub(crate) fn spawn_group(command: &mut Command) -> io::Result<Self> {
        Self::start(command.process_group(0), true)
    }

    fn start(command: &mut Command, group: bool) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let _guard = spawn_lock();
        #[expect(
            clippy::disallowed_methods,
            reason = "the one place a Child is created; the guard reaps it"
        )]
        let child = command.spawn()?;
        Ok(Self {
            child,
            group,
            reaped: false,
        })
    }

    /// [`Child::try_wait`], recording that the child was reaped.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Child::try_wait`].
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.reaped |= status.is_some();
        Ok(status)
    }

    /// [`Child::wait`], recording that the child was reaped.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Child::wait`].
    pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }
}

impl Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        // The unreaped child, running or a zombie, still holds its pid, so
        // the group id cannot name anyone else's processes.
        if self.group
            && let Ok(pid) = libc::pid_t::try_from(self.child.id())
        {
            // SAFETY: kill takes no pointers; -pid names the group this
            // guard created, which the unreaped leader keeps reserved.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        // Child::kill and wait return the recorded status without a system
        // call if the child was reaped through Deref.
        let _ = self.child.kill();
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

/// Direct argv execution for finite probes. Callers decide which statuses
/// and output encodings are meaningful. Each stream has its own byte limit.
pub(crate) fn output(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run(command, timeout, limit, &[])
}

/// Shell syntax is only for explicitly configured shell commands.
pub(crate) fn shell_output(
    command: &str,
    cwd: Option<&std::path::Path>,
    timeout: Duration,
    max_bytes: usize,
) -> Option<String> {
    let mut shell = Command::new("sh");
    shell
        .args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        shell.current_dir(dir);
    }
    let result = run(&mut shell, timeout, max_bytes, &[]).ok()?;
    if !result.status.success() {
        return None;
    }
    let text = String::from_utf8(result.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// A renderer needs the real terminal as stdout for capability detection.
#[cfg(feature = "banner")]
pub(crate) fn render(
    command: &mut Command,
    input: &[u8],
    timeout: Duration,
) -> io::Result<ExitStatus> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    run(command, timeout, 0, input).map(|result| result.status)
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
    command: &mut Command,
    timeout: Duration,
    limit: usize,
    mut input: &[u8],
) -> io::Result<Output> {
    let start = Instant::now();
    let mut child = ChildGuard::spawn_group(command)?;
    let mut stdin = child.stdin.take();
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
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
    while start.elapsed() < timeout {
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
        // Keep the leader unreaped until the last writer closes. Its PID
        // reserves the group ID for ChildGuard cleanup on every error.
        if stdin.is_none()
            && out.is_none()
            && err.is_none()
            && let Some(status) = child.try_wait()?
        {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        if !progressed {
            std::thread::sleep(
                Duration::from_millis(5).min(timeout.saturating_sub(start.elapsed())),
            );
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
    let result = output(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name),
        timeout,
        64 * 1024,
    )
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
    fn probe_drains_both_pipes_and_preserves_status() {
        let result = output(
            Command::new("sh").args([
                "-c",
                "head -c 100000 /dev/zero >&2; head -c 100000 /dev/zero; exit 8",
            ]),
            Duration::from_secs(30),
            100_000,
        )
        .unwrap();
        assert_eq!(result.status.code(), Some(8));
        assert_eq!(result.stdout.len(), 100_000);
        assert_eq!(result.stderr.len(), 100_000);
    }

    #[test]
    fn probe_limits_include_stderr_and_descendants() {
        let result = output(
            Command::new("sh").args(["-c", "printf oversize >&2"]),
            Duration::from_secs(30),
            3,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let result = output(
            Command::new("sh").args(["-c", "sleep 3 >/dev/null & exit 0"]),
            Duration::from_millis(100),
            128,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[cfg(feature = "banner")]
    #[test]
    fn renderer_cannot_block_on_an_unread_input_pipe() {
        let result = render(
            Command::new("sleep").arg("3"),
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

        let mut child = ChildGuard::spawn_group(
            Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped()),
        )
        .unwrap();
        let mut line = String::new();
        io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        assert!(exists(grandchild));
        drop(child);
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
