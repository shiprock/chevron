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

use std::io;
use std::ops::{Deref, DerefMut};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};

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

/// Collect nonempty, trimmed UTF-8 from a successful shell command.
/// The deadline covers both the shell and all writers to its stdout.
pub(crate) fn shell_output(
    command: &str,
    cwd: Option<&std::path::Path>,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Option<String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let start = Instant::now();
    // The shell leads a new process group. Until the shell is reaped, its
    // pid reserves the group id, so dropping the guard on any incomplete
    // path kills the shell and every descendant, including a background
    // writer that would otherwise outlive a failed command.
    let mut shell = Command::new("sh");
    shell
        .args(["-c", command])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        shell.current_dir(dir);
    }
    let mut child = ChildGuard::spawn_group(&mut shell).ok()?;
    let mut stdout = child.stdout.take()?;
    let fd = stdout.as_raw_fd();
    // SAFETY: fd is owned by the live ChildStdout; fcntl does not retain it.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: the same owned descriptor remains open throughout this call.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return None;
    }
    let mut output = Vec::new();
    let mut eof = false;
    loop {
        // Check even while a producer continuously writes to the pipe.
        if start.elapsed() >= timeout {
            return None;
        }
        let mut chunk = [0_u8; 8192];
        match stdout.read(&mut chunk) {
            Ok(0) => eof = true,
            Ok(n) => {
                if output.len() + n > max_bytes {
                    return None;
                }
                output.extend_from_slice(&chunk[..n]);
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        // Reap only once no descendant holds the pipe open, so an
        // incomplete command still finds the shell's group to kill.
        if eof && let Some(status) = child.try_wait().ok()? {
            if !status.success() {
                return None;
            }
            let text = String::from_utf8(output).ok()?.trim().to_owned();
            return (!text.is_empty()).then_some(text);
        }
        std::thread::sleep(Duration::from_millis(5).min(timeout.saturating_sub(start.elapsed())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let deadline = Instant::now() + Duration::from_secs(5);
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
