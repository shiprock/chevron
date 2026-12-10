//! Child processes that are reaped on every exit path.
//!
//! Dropping a `std::process::Child` neither kills nor waits for it, so an
//! early return or `?` between `spawn` and `wait` leaves the child running
//! and, once it exits, a zombie for as long as this process lives.
//! [`ChildGuard`] closes that gap. `Command::spawn` is disallowed elsewhere
//! (see `clippy.toml`), so every child goes through here.

use std::ops::{Deref, DerefMut};
use std::process::{Child, Command};

/// A spawned child that is killed and reaped on drop unless it was
/// already waited for.
pub(crate) struct ChildGuard(Child);

impl ChildGuard {
    /// Spawn `command`.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Command::spawn`].
    pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the one place a Child is created; the guard reaps it"
        )]
        command.spawn().map(Self)
    }
}

impl Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // A child already waited for reports its recorded status here
        // without a system call, so the normal path costs nothing.
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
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
}
