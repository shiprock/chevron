//! Shared pseudoterminal plumbing for `chevron capture` (output capture)
//! and `chevron host` (the screen-ownership host, chevron-dw5).
//!
//! Both subcommands allocate a PTY, run a child against the slave,
//! propagate window-size changes through a SIGWINCH self-pipe, put the
//! real terminal into raw mode (restored on Drop), and pump bytes with a
//! `poll()` loop. The reusable primitives live here; each caller keeps
//! its own loop because the policies differ — `capture` tees the
//! child's output to a file, `host` is a transparent 1:1 wire.
//!
//! Gated on `any(feature = "daemon", feature = "host")`: `capture` is a
//! `daemon`-feature subcommand and `host` is its own feature, so at
//! least one must be enabled for this module to be needed.

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

/// Write end of the self-pipe used to wake the poll loop out of the
/// kernel when SIGWINCH fires. Signal handlers can't run arbitrary Rust,
/// but writing a single byte to a pipe is async-signal-safe. `-1` while
/// no [`WinchRegistration`] is alive.
static WINCH_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
static WINCH_HANDLERS: AtomicUsize = AtomicUsize::new(0);
static WINCH_OWNER: Mutex<()> = Mutex::new(());

// ── Standard streams ────────────────────────────────────────────────────────

/// The process's standard input, for the life of the process.
#[expect(
    clippy::disallowed_methods,
    reason = "stdio descriptors are owned by the process, not by a Rust value"
)]
pub(crate) const STDIN: BorrowedFd<'static> =
    // SAFETY: the Rust runtime opens /dev/null onto any of descriptors
    // 0-2 that is closed at startup, and nothing in this crate closes
    // them, so they stay open for the process lifetime. `std` implements
    // `AsFd for Stdin` the same way.
    unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) };

/// The process's standard output, for the life of the process.
#[expect(
    clippy::disallowed_methods,
    reason = "stdio descriptors are owned by the process, not by a Rust value"
)]
pub(crate) const STDOUT: BorrowedFd<'static> =
    // SAFETY: as for `STDIN`.
    unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };

// ── PTY allocation ──────────────────────────────────────────────────────────

#[expect(
    clippy::disallowed_methods,
    reason = "the one place a PTY is allocated; both ends leave as OwnedFd"
)]
pub(crate) fn openpty_pair() -> std::io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "macos")]
    let _guard = crate::process::spawn_lock();
    let mut master: libc::c_int = 0;
    let mut slave: libc::c_int = 0;
    // SAFETY: openpty writes the two fds and returns 0 on success.
    // Both args are valid `c_int*` locations on our stack.
    let rc = unsafe {
        libc::openpty(
            std::ptr::addr_of_mut!(master),
            std::ptr::addr_of_mut!(slave),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openpty returned 0 → both fds are valid.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: same.
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    // openpty hands out inheritable descriptors. The wrapped command
    // gets the slave as its stdio (a dup, which is inheritable again);
    // these two originals must not follow it across exec. A child that
    // holds the master of its own terminal keeps that terminal alive:
    // when the wrapper died with its window, the shell inside it never
    // saw a hangup and ran on, orphaned, indefinitely.
    for fd in [&master, &slave] {
        // SAFETY: `fd` is a live descriptor we own.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((master, slave))
}

// ── Terminal helpers ────────────────────────────────────────────────────────

pub(crate) fn is_tty(fd: BorrowedFd<'_>) -> bool {
    // SAFETY: isatty is safe on any int; returns 0/1.
    unsafe { libc::isatty(fd.as_raw_fd()) == 1 }
}

pub(crate) fn get_winsize(fd: BorrowedFd<'_>) -> Option<libc::winsize> {
    // SAFETY: ioctl writes a libc::winsize into a stack-local; OK as
    // long as the fd is valid. If not, ioctl returns -1 and we
    // return None.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: ioctl writes a winsize into the &mut local; valid fd or
    // returns -1 (handled below).
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, std::ptr::addr_of_mut!(ws)) };
    if rc == -1 { None } else { Some(ws) }
}

pub(crate) fn set_winsize(fd: BorrowedFd<'_>, ws: libc::winsize) {
    // SAFETY: ioctl reads from `ws` which is a valid stack value.
    unsafe {
        libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, std::ptr::addr_of!(ws));
    }
}

/// Save the current termios for `fd` on construction, and restore it
/// on Drop. Puts the fd into raw mode on construction; either way the
/// cooked-mode state from before is restored. Borrowing the descriptor
/// keeps the guard from outliving it.
pub(crate) struct TermiosGuard<'fd> {
    fd: BorrowedFd<'fd>,
    saved: libc::termios,
}

impl<'fd> TermiosGuard<'fd> {
    pub(crate) fn install_raw_mode(fd: BorrowedFd<'fd>) -> std::io::Result<Self> {
        // SAFETY: termios is a plain C struct; zeroed initialisation
        // is a valid bit pattern that tcgetattr will fully overwrite.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr writes a libc::termios via the out
        // parameter; the stack-local is well-aligned.
        if unsafe { libc::tcgetattr(fd.as_raw_fd(), std::ptr::addr_of_mut!(saved)) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut raw = saved;
        // SAFETY: cfmakeraw mutates termios in place; valid usage.
        unsafe { libc::cfmakeraw(std::ptr::addr_of_mut!(raw)) };
        // SAFETY: tcsetattr reads from a valid stack-local termios.
        if unsafe { libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, std::ptr::addr_of!(raw)) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { fd, saved })
    }
}

impl Drop for TermiosGuard<'_> {
    fn drop(&mut self) {
        // Best-effort restoration: ignore errors. If this fails the
        // user's shell is in raw mode, which is bad — but there's
        // nothing actionable we can do from Drop.
        // SAFETY: self.saved was populated from a valid tcgetattr.
        unsafe {
            libc::tcsetattr(
                self.fd.as_raw_fd(),
                libc::TCSANOW,
                std::ptr::addr_of!(self.saved),
            );
        }
    }
}

// ── SIGWINCH self-pipe ──────────────────────────────────────────────────────

#[expect(
    clippy::disallowed_methods,
    reason = "the one place this pipe is created; both ends leave as OwnedFd"
)]
pub(crate) fn pipe_cloexec_nonblocking() -> std::io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "macos")]
    let _guard = crate::process::spawn_lock();
    let mut fds: [libc::c_int; 2] = [0, 0];
    // pipe2 with O_CLOEXEC + O_NONBLOCK in one syscall avoids a TOCTOU
    // window where a fork could leak the fd. Available on Linux; on
    // macOS we fall back to pipe + fcntl.
    #[cfg(target_os = "linux")]
    // SAFETY: pipe2 writes two fds into `fds` (length-2 array) and
    // returns 0 on success / -1 with errno.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: pipe writes two descriptors into the array.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe creation succeeded → both fds are valid open file descriptors.
    let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: same.
    let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    #[cfg(not(target_os = "linux"))]
    for fd in [&r, &w] {
        // SAFETY: the descriptors are owned and still open.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        set_nonblocking(std::os::fd::AsFd::as_fd(fd))?;
    }
    Ok((r, w))
}

extern "C" fn sigwinch_handler(_signum: libc::c_int) {
    // With sequential consistency a handler that saw the old fd must
    // already be counted when Drop disarms the route. Never take a lock
    // here, even if the signal interrupted registration or teardown.
    WINCH_HANDLERS.fetch_add(1, Ordering::SeqCst);
    let fd = WINCH_PIPE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: Drop keeps the nonblocking pipe live through this
        // async-signal-safe write.
        unsafe { libc::write(fd, b"!".as_ptr().cast(), 1) };
    }
    WINCH_HANDLERS.fetch_sub(1, Ordering::SeqCst);
}

/// A process has one SIGWINCH disposition. Reserve it for one PTY
/// session and own both ends until all pending writes finish.
pub(crate) struct WinchRegistration {
    read: OwnedFd,
    _write: OwnedFd,
    previous: libc::sigaction,
    _owner: MutexGuard<'static, ()>,
}

impl std::os::fd::AsFd for WinchRegistration {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.read.as_fd()
    }
}

impl WinchRegistration {
    #[expect(
        clippy::disallowed_methods,
        reason = "the exclusive PTY guard saves SIGWINCH and restores it on drop"
    )]
    pub(crate) fn install() -> std::io::Result<Self> {
        let owner = match WINCH_OWNER.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "another PTY session owns SIGWINCH",
                ));
            }
        };
        let (read, write) = pipe_cloexec_nonblocking()?;
        // SAFETY: sigaction is a plain C struct. The kernel initializes
        // previous on success and the new handler only uses atomics and write.
        let previous = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            action.sa_sigaction = sigwinch_handler as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut action.sa_mask);
            if libc::sigaction(libc::SIGWINCH, &raw const action, &raw mut previous) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            previous
        };
        WINCH_PIPE_WRITE.store(write.as_raw_fd(), Ordering::SeqCst);
        Ok(Self {
            _owner: owner,
            read,
            _write: write,
            previous,
        })
    }
}

impl Drop for WinchRegistration {
    #[expect(
        clippy::disallowed_methods,
        reason = "return SIGWINCH to the previous owner before closing the pipe"
    )]
    fn drop(&mut self) {
        WINCH_PIPE_WRITE.store(-1, Ordering::SeqCst);
        // SAFETY: this is the exact disposition saved on installation.
        unsafe {
            libc::sigaction(
                libc::SIGWINCH,
                &raw const self.previous,
                std::ptr::null_mut(),
            )
        };
        while WINCH_HANDLERS.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
    }
}

// ── IO write helper ─────────────────────────────────────────────────────────

/// Terminal input on its way into the child's PTY.
///
/// A PTY queues only so much unread input. A blocking write of more — a
/// paste while the child is busy — parks the wrapper inside `write`,
/// where it no longer drains the child's output; the child then blocks
/// on that output (the echo of the paste is enough to fill it) and the
/// two wait on each other for good, the user's terminal left raw. So
/// the master is non-blocking and what does not fit waits here. While
/// anything waits, the caller's poll loop asks the master for `POLLOUT`
/// and leaves further input in the terminal's own queue.
#[derive(Default)]
pub(crate) struct PendingInput(Vec<u8>);

impl PendingInput {
    /// For a master that [`set_nonblocking`] was applied to.
    pub(crate) fn push(&mut self, master: BorrowedFd<'_>, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
        self.flush(master);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Hand the PTY as much as it takes now.
    pub(crate) fn flush(&mut self, master: BorrowedFd<'_>) {
        self.flush_with(|bytes| {
            // SAFETY: write from a live slice for its length.
            let n = unsafe { libc::write(master.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
            usize::try_from(n).map_err(|_| std::io::Error::last_os_error().kind())
        });
    }

    fn flush_with(&mut self, mut write: impl FnMut(&[u8]) -> Result<usize, std::io::ErrorKind>) {
        use std::io::ErrorKind;

        while !self.0.is_empty() {
            match write(&self.0) {
                Ok(0) | Err(ErrorKind::WouldBlock) => return,
                Ok(n) => {
                    self.0.drain(..n);
                }
                Err(ErrorKind::Interrupted) => {}
                // The child's side is gone: nobody is left to read it.
                Err(_) => self.0.clear(),
            }
        }
    }
}

pub(crate) use crate::process::set_nonblocking;

/// Write all of `buf` to `fd`, retrying on EINTR and short writes.
pub(crate) fn write_all(fd: BorrowedFd<'_>, mut buf: &[u8]) -> std::io::Result<()> {
    let fd = fd.as_raw_fd();
    while !buf.is_empty() {
        // SAFETY: write to a valid fd with a slice we own.
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        #[allow(clippy::cast_sign_loss)]
        let n = n as usize;
        if n == 0 {
            return Err(std::io::Error::other("write returned 0"));
        }
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(kani)]
mod proofs {
    use super::PendingInput;
    use std::io::ErrorKind;

    // Model the SeqCst operations in sigwinch_handler and Drop. Pick
    // one handler that could write a stale fd. Other handlers can only
    // delay the final observation of a zero count.
    #[kani::proof]
    #[kani::unwind(7)]
    fn resize_write_precedes_pipe_close() {
        let mut handler = 0;
        let mut writing = false;
        let mut armed = true;
        let mut observed_fd = false;
        let mut closed = false;
        // Four handler steps interleaved with disarm and final drain.
        for _ in 0..6 {
            if kani::any::<bool>() {
                match handler {
                    0 => writing = true,
                    1 => observed_fd = armed,
                    2 => assert!(!observed_fd || !closed),
                    3 => writing = false,
                    _ => kani::assume(false),
                }
                handler += 1;
            } else if armed {
                armed = false;
            } else {
                kani::assume(!writing && !closed);
                closed = true;
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn pending_input_keeps_unsent_suffix() {
        let input: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= input.len());
        // Keep the allocation concrete while varying the logical length.
        let mut pending = PendingInput(input.to_vec());
        pending.0.truncate(len);
        let n: usize = kani::any();
        kani::assume(n <= len);
        let result = match kani::any::<u8>() {
            0 => Err(ErrorKind::Interrupted),
            1 => Err(ErrorKind::WouldBlock),
            2 => Err(ErrorKind::BrokenPipe),
            _ => Ok(n),
        };
        let accepted = result.unwrap_or(0);
        let suffix = &input[accepted..len];
        let mut calls = 0;
        // Check one arbitrary write from any queue in the bound. Block
        // the next attempt to inspect the exact bytes offered on retry.
        pending.flush_with(|bytes| {
            calls += 1;
            if calls == 1 {
                assert!(bytes == &input[..len]);
                result
            } else {
                assert!(bytes == suffix);
                Err(ErrorKind::WouldBlock)
            }
        });
        let retry = !suffix.is_empty() && (accepted > 0 || result == Err(ErrorKind::Interrupted));
        assert_eq!(calls, usize::from(len > 0) + usize::from(retry));
        if result == Err(ErrorKind::BrokenPipe) {
            assert!(pending.is_empty());
        } else {
            assert!(pending.0 == suffix);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn partial_writes_retry_only_the_unsent_suffix() {
        use std::io::ErrorKind::{Interrupted, WouldBlock};

        let mut input = PendingInput(b"abcdef".to_vec());
        let mut writes = [Ok(2), Err(Interrupted), Ok(1), Err(WouldBlock)].into_iter();
        let mut received = Vec::new();
        input.flush_with(|bytes| {
            let n = writes.next().unwrap()?;
            received.extend_from_slice(&bytes[..n]);
            Ok(n)
        });
        assert_eq!(received, b"abc");
        assert_eq!(input.0, b"def");

        let mut zero = Some(0);
        input.flush_with(|_| Ok(zero.take().unwrap()));
        assert_eq!(input.0, b"def");
        input.flush_with(|bytes| {
            received.push(bytes[0]);
            Ok(1)
        });
        assert!(input.is_empty());
        assert_eq!(received, b"abcdef");
    }

    #[test]
    fn terminal_reply_follows_typed_input_after_backpressure() {
        use std::fs::File;
        use std::io::{ErrorKind, Read, Write};
        use std::os::fd::AsFd;

        let (read, write) = pipe_cloexec_nonblocking().unwrap();
        let mut reader = File::from(read);
        let mut writer = File::from(write);
        // Fill the pipe without depending on the platform's pipe capacity.
        let mut filled = 0;
        loop {
            match writer.write(&[0; 4096]) {
                Ok(0) => panic!("pipe made no progress"),
                Ok(n) => filled += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => panic!("{e}"),
            }
        }
        let mut input = PendingInput::default();
        let typed = [b'x'; 4096];
        let reply = b"\x1b[2;5R";
        input.push(writer.as_fd(), &typed);
        assert!(!input.is_empty());
        input.push(writer.as_fd(), reply);

        let mut received = Vec::new();
        // Keep our writer open through the final drain. A concurrent fork
        // can hold another copy until exec, so immediate EOF is unreliable.
        loop {
            let err = reader.read_to_end(&mut received).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::WouldBlock);
            if input.is_empty() {
                break;
            }
            let before = input.0.len();
            input.flush(writer.as_fd());
            assert!(input.0.len() < before);
        }
        assert_eq!(&received[filled..], [typed.as_slice(), reply].concat());
    }

    #[test]
    fn openpty_returns_a_master_slave_pair_of_distinct_fds() {
        let (m, s) = openpty_pair().unwrap();
        assert!(m.as_raw_fd() >= 0);
        assert!(s.as_raw_fd() >= 0);
        assert_ne!(m.as_raw_fd(), s.as_raw_fd());
    }

    #[test]
    fn winch_registration_disarms_the_handler_on_drop() {
        static HOST: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn host_handler(_: libc::c_int) {
            HOST.fetch_add(1, Ordering::SeqCst);
        }
        // This bounds the whole subprocess. A cold macOS launch alone
        // took 3.7 s under load. Delivery below is still synchronous.
        if crate::process::run_isolated_test(
            "pty::tests::winch_registration_disarms_the_handler_on_drop",
            std::time::Duration::from_secs(15),
        ) {
            return;
        }
        // SAFETY: isolated test process with an atomic-only handler.
        unsafe { libc::signal(libc::SIGWINCH, host_handler as *const () as usize) };
        let pending = |r: &OwnedFd| {
            let mut buf = [0u8; 16];
            // SAFETY: read into a stack buffer from a live non-blocking pipe.
            unsafe { libc::read(r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) > 0 }
        };
        let r;
        {
            let registration = WinchRegistration::install().unwrap();
            r = registration.read.try_clone().unwrap();
            assert!(
                matches!(WinchRegistration::install(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            );
            // SAFETY: raise delivers SIGWINCH to this thread synchronously.
            unsafe { libc::raise(libc::SIGWINCH) };
            assert!(pending(&r), "registered handler should wake the pipe");
        }
        assert_eq!(WINCH_PIPE_WRITE.load(Ordering::SeqCst), -1);
        // SAFETY: the prior host handler must be restored.
        unsafe { libc::raise(libc::SIGWINCH) };
        assert!(!pending(&r), "dropped registration must not write");
        assert_eq!(HOST.load(Ordering::SeqCst), 1);
        let _ = std::panic::catch_unwind(|| {
            let _registration = WinchRegistration::install().unwrap();
            panic!("injected session failure");
        });
        // SAFETY: the same host handler must run after unwinding.
        unsafe { libc::raise(libc::SIGWINCH) };
        assert_eq!(HOST.load(Ordering::SeqCst), 2);
        drop(WinchRegistration::install().unwrap());
    }

    #[test]
    fn termios_guard_restores_mode_on_drop() {
        // Use a freshly-allocated PTY slave as the test target so we
        // don't race with sibling tests or affect the process's real
        // STDIN termios (cargo's parallel test runner caught the
        // latter as a pre-push flake). We verify the PROPERTY that
        // matters — raw mode clears ICANON, restored cooked mode
        // sets it — rather than byte-exact c_lflag equality. macOS
        // sets bits like PENDIN transiently around tcsetattr which
        // makes literal equality flaky on PTY slaves.
        let (_master, slave) = openpty_pair().unwrap();
        let fd = slave.as_raw_fd();
        let borrowed = std::os::fd::AsFd::as_fd(&slave);

        let read_lflag = |fd: i32| -> libc::tcflag_t {
            // SAFETY: tcgetattr writes a libc::termios via the out
            // parameter on a valid PTY fd.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            unsafe { libc::tcgetattr(fd, std::ptr::addr_of_mut!(t)) };
            t.c_lflag
        };

        // Cooked-mode PTY slave should have ICANON set.
        assert!(
            read_lflag(fd) & libc::ICANON != 0,
            "fresh PTY slave should be in cooked mode"
        );
        {
            let _guard = TermiosGuard::install_raw_mode(borrowed).unwrap();
            // In raw mode now: ICANON must be clear.
            assert!(
                read_lflag(fd) & libc::ICANON == 0,
                "raw mode should clear ICANON"
            );
        }
        // After drop the guard restored cooked mode.
        assert!(
            read_lflag(fd) & libc::ICANON != 0,
            "guard's Drop should restore ICANON"
        );
    }
}
