//! `chevron capture` — PTY-interposing command wrapper for opt-in
//! output capture (chevron-1yn.4 Phase 4).
//!
//! Allocates a pseudoterminal pair, forks, execs the user's command
//! in the child with the slave PTY as its `stdin`/`stdout`/`stderr`,
//! and in the parent loops bytes from the master between (a) the
//! user's terminal (so they see output in real time) and (b) a
//! capture file under `$socket_dir/outputs/<id>.log`. Bidirectional:
//! keypress bytes from the real `stdin` pass through the master into
//! the child's PTY, so interactive programs (`less`, `vim`, `ssh`)
//! work.
//!
//! ## Why PTY instead of pipe-tee
//!
//! The user's command can't tell whether its `stdout` is a real TTY
//! or a pipe (`isatty(STDOUT_FILENO)`). Nearly every modern CLI
//! changes its behavior based on this: ANSI colors, progress bars,
//! pagers, interactive prompts. A naive `cmd | tee >(…)` makes every
//! command think it's running non-interactively. PTY interposition
//! gives the child a real TTY, preserving behavior.
//!
//! ## Concurrency shape
//!
//! Single-threaded parent: a `poll()` loop monitors three fds — the
//! PTY master, real `stdin`, and a self-pipe used to wake on
//! SIGWINCH. On master readable: copy to terminal + capture file.
//! On `stdin` readable: copy to master. On SIGWINCH, query terminal
//! size and propagate to master via `TIOCSWINSZ`. When the child exits,
//! the loop drains queued output before releasing the parent's slave
//! reference. The parent's own exit code mirrors the child's.
//!
//! ## Capture file
//!
//! Bytes are appended to `outputs/<id>.log` as they arrive, capped
//! at [`DEFAULT_MAX_CAPTURE_MB`] (configurable via
//! `CHEVRON_CAPTURE_MAX_MB`, default 10 MB). After the cap, the
//! terminal continues seeing bytes but the file stops growing —
//! `output_truncated=true` is reported in `CMD_END` so subsequent
//! `chevron history --show-output` displays a "(truncated)" marker.
//!
//! ## Retention
//!
//! The daemon prunes `outputs/` with [`prune_outputs`] at startup and
//! hourly: logs older than `CHEVRON_CAPTURE_RETENTION_DAYS` (default
//! 30), then the oldest logs while the rest exceed
//! `CHEVRON_CAPTURE_MAX_TOTAL_MB` (default 1024). `0` disables either
//! limit. A log modified within the last hour is never removed, so a
//! capture still being written survives and the size budget is soft.
//! History rows outlive their logs.
//!
//! ## What can go wrong
//!
//! - Panic between raw-mode-enter and termios-restore: handled via
//!   [`TermiosGuard`] Drop impl, which restores cooked mode even on
//!   unwind.
//! - Child exits but master stays open (slave was inherited by a
//!   grandchild that's still running): we wait the immediate child
//!   via `waitpid`, then break the loop. Grandchildren keep running
//!   detached — same behavior as `script(1)`.
//! - SIGWINCH races: handler writes a byte to the self-pipe; the
//!   poll loop drains the byte and queries terminal size in normal
//!   context. Async-signal-safe.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::daemon::{client, paths, proto};
use crate::process::ChildGuard;
use crate::pty::{
    PendingInput, STDIN, STDOUT, TermiosGuard, WinchRegistration, get_winsize, is_tty,
    openpty_pair, pipe_cloexec_nonblocking, set_nonblocking, set_winsize, write_all,
};

/// Default per-file capture cap. Overridable via `CHEVRON_CAPTURE_MAX_MB`.
/// 10 MB covers ~95% of realistic build/test outputs; larger captures
/// truncate the tail and mark `output_truncated=true` on the row.
pub const DEFAULT_MAX_CAPTURE_MB: u64 = 10;

/// Default age limit for captured output, in days. Overridable via
/// `CHEVRON_CAPTURE_RETENTION_DAYS`; `0` disables it.
pub const DEFAULT_RETENTION_DAYS: u64 = 30;

/// Default total size budget for captured output, in MB. Overridable via
/// `CHEVRON_CAPTURE_MAX_TOTAL_MB`; `0` disables it.
pub const DEFAULT_MAX_TOTAL_MB: u64 = 1024;

/// A log modified this recently is never pruned: it may belong to a
/// capture still in progress.
const PRUNE_GRACE: Duration = Duration::from_hours(1);

/// Dispatch a `chevron capture …` invocation. Returns the child's
/// exit code (or a non-zero error if we couldn't even start). The
/// shell user typically aliases this as `chcap` for brevity.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    if args.is_empty() || args.first().map(String::as_str) == Some("--help") {
        eprintln!("Usage: chevron capture <cmd> [args...]");
        eprintln!();
        eprintln!("Wraps <cmd> in a PTY-interposing capture wrapper. The terminal");
        eprintln!("sees output in real time; bytes are also written to");
        eprintln!("<state dir>/outputs/<id>.log capped at");
        eprintln!("{DEFAULT_MAX_CAPTURE_MB} MB (override via CHEVRON_CAPTURE_MAX_MB).");
        eprintln!();
        eprintln!("The daemon removes logs older than {DEFAULT_RETENTION_DAYS} days");
        eprintln!("(CHEVRON_CAPTURE_RETENTION_DAYS), then the oldest logs while the");
        eprintln!("rest exceed {DEFAULT_MAX_TOTAL_MB} MB (CHEVRON_CAPTURE_MAX_TOTAL_MB).");
        eprintln!("0 disables either limit. Logs written in the last hour are kept.");
        eprintln!();
        eprintln!("Recommended alias: `alias chcap='chevron capture'`");
        return i32::from(args.is_empty());
    }

    // Compute config up front (env-var reads can fail in tight code paths).
    let max_bytes = std::env::var("CHEVRON_CAPTURE_MAX_MB")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_CAPTURE_MB)
        .saturating_mul(1024 * 1024);

    // Mint command id + record CMD_START. We use chcap's idea of the
    // cmd text (joined args) rather than reading $_chevron_cmd_id from
    // the env: the latter would record `chcap cargo build` from the
    // outer shell's preexec but we want `cargo build` to be searchable
    // via `chevron history cargo`. Living with the duplicate row (one
    // from the outer shell, one from chcap) is acceptable for v1.
    let id = ulid::Ulid::generate().to_string();
    let session_id =
        std::env::var("CHEVRON_SESSION_ID").unwrap_or_else(|_| "capture-standalone".to_string());
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let cmd_text = args.join(" ");
    publish_cmd_start(&id, &session_id, &cwd, &cmd_text);

    // Set up the output file path and ensure the directory exists.
    // Both directories owner-only, 0600 on files (umask plus explicit
    // mode). The state directory falls back to the runtime directory,
    // which another user may have created; output must not land there.
    let outputs_dir = paths::outputs_dir();
    for dir in [paths::state_dir(), outputs_dir.clone()] {
        if let Err(e) = crate::private_dir::ensure(&dir) {
            eprintln!("chevron capture: {e}");
            return 1;
        }
    }
    let output_path = outputs_dir.join(format!("{id}.log"));

    let started_at_ms = now_unix_ms();
    let (exit_code, output_bytes, truncated) = match run_pty(&output_path, args, max_bytes) {
        Ok(result) => result,
        Err(e) => {
            eprintln!("chevron capture: {e}");
            // Still report CMD_END so the row's lifecycle is consistent.
            publish_cmd_end(&id, started_at_ms, 1, 0, false);
            return 1;
        }
    };

    publish_cmd_end(&id, started_at_ms, exit_code, output_bytes, truncated);
    exit_code
}

/// Drive the PTY wrapping. Returns `(exit_code, bytes_captured, truncated)`.
fn run_pty(
    output_path: &Path,
    cmd_args: &[String],
    max_bytes: u64,
) -> std::io::Result<(i32, i64, bool)> {
    // 1. Allocate a PTY pair.
    let (master, slave) = openpty_pair()?;

    // 2. Set the slave's initial window size to match the parent's
    //    stdin terminal, if stdin is a TTY. Non-TTY stdin (running
    //    chcap under redirection) leaves the slave at its default
    //    24x80 — fine.
    if let Some(winsz) = get_winsize(STDIN) {
        set_winsize(slave.as_fd(), winsz);
    }

    // 3. Set up the SIGWINCH self-pipe and route the handler into it
    //    until this function returns, on any path.
    let (winch_r, winch_w) = pipe_cloexec_nonblocking()?;
    let _winch = WinchRegistration::install(winch_w.as_fd());

    // 4. Save current termios; put real stdin into raw mode so the
    //    child sees keystrokes byte-by-byte. The guard restores on
    //    drop, including on panic/unwind.
    let stdin_is_tty = is_tty(STDIN);
    let _termios_guard = if stdin_is_tty {
        Some(TermiosGuard::install_raw_mode(STDIN)?)
    } else {
        None
    };

    // 5. Keep one slave reference until the child's output is drained.
    // macOS can discard unread PTY output at the last slave close. The IO
    // loop observes child exit directly rather than waiting for HUP (which
    // this reference prevents), so keeping it cannot strand the Linux loop.
    let slave_guard = slave.try_clone()?;
    let mut child = {
        let mut cmd = std::process::Command::new(&cmd_args[0]);
        cmd.args(&cmd_args[1..]);
        // Only a terminal's input goes through the PTY. A pipe or file
        // is the child's to read directly: pumped through the slave's
        // line discipline its bytes were echoed into the output, acted
        // as control characters (a 0x03 killed the child), stalled
        // behind the ~1 KB input queue — and its end could only be
        // passed on as a typed ^D, which the discipline echoed into the
        // capture and which ends nothing after an unfinished line.
        cmd.stdin(if stdin_is_tty {
            Stdio::from(slave.try_clone()?)
        } else {
            Stdio::inherit()
        });
        cmd.stdout(Stdio::from(slave.try_clone()?));
        cmd.stderr(Stdio::from(slave));

        // SAFETY: pre_exec runs in the child between fork and exec. The
        // operations are async-signal-safe: setsid() and ioctl(TIOCSCTTY).
        // No allocator or Rust-side state is touched. After exec, the
        // child's process image is replaced so any Rust state from the
        // parent is irrelevant.
        unsafe {
            cmd.pre_exec(|| {
                // New session, detach from controlling terminal.
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Make stdout (the slave PTY post-Stdio dup2, whatever
                // stdin is) our controlling terminal. TIOCSCTTY is u32 on
                // macOS (widened to ioctl's c_ulong request) but already
                // c_ulong on Linux, where the `.into()` is a no-op — keep
                // it for the macOS build and allow
                // clippy::useless_conversion, which fires only on Linux.
                #[allow(clippy::useless_conversion)]
                let request: libc::c_ulong = libc::TIOCSCTTY.into();
                if libc::ioctl(libc::STDOUT_FILENO, request, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        // Killed and reaped if anything below fails before `wait`.
        ChildGuard::spawn(&mut cmd)?
    };

    // 6. Open the capture file. We hold an OwnedFd via the File so
    //    write() calls amortize via stdlib buffering on drop.
    let output_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(output_path)?;

    // 7. Run the poll loop.
    let (bytes_written, truncated) = pty_io_loop(
        master.as_fd(),
        stdin_is_tty.then_some(STDIN),
        winch_r.as_fd(),
        STDOUT,
        output_file,
        max_bytes,
        || child.try_wait().map(|status| status.is_some()),
    )?;
    drop(slave_guard);

    // 8. Reap the child.
    let status = child.wait()?;

    // 9. Compute exit code. The Unix convention: status.code() if it
    //     exited normally, 128+signal if it was killed by a signal.
    let exit_code = if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    };

    Ok((
        exit_code,
        i64::try_from(bytes_written).unwrap_or(i64::MAX),
        truncated,
    ))
}

#[derive(Default)]
struct CaptureProgress {
    written: u64,
    truncated: bool,
}

impl CaptureProgress {
    /// Account for one read and return the prefix to save. If the remaining
    /// budget exceeds `usize::MAX`, the entire chunk fits, even on 32-bit hosts.
    fn record(&mut self, len: usize, max_bytes: u64) -> usize {
        let remaining = max_bytes - self.written;
        let keep = len.min(usize::try_from(remaining).unwrap_or(usize::MAX));
        self.written += keep as u64;
        self.truncated |= keep < len;
        keep
    }
}

/// `poll()` loop that:
///   - `master_fd` readable → read bytes, write to `stdout` AND
///     `output_file` (capped at `max_bytes`)
///   - `stdin_fd` readable → read bytes, write to `master_fd`
///     (`None`: no terminal to forward from)
///   - `winch_fd` readable → drain it and propagate window size from
///     real `stdin` to `master_fd`
///   - child exited and output drained (or master EOF) → break
///
/// Returns `(bytes_written_to_file, truncated)`.
// A poll-dispatch loop reads clearest in one place (cf. `host_io_loop`).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]
fn pty_io_loop(
    master: BorrowedFd<'_>,
    stdin: Option<BorrowedFd<'_>>,
    winch: BorrowedFd<'_>,
    terminal: BorrowedFd<'_>,
    mut output_file: File,
    max_bytes: u64,
    mut child_exited: impl FnMut() -> std::io::Result<bool>,
) -> std::io::Result<(u64, bool)> {
    let mut capture = CaptureProgress::default();
    let mut buf = [0u8; 8192];
    // Never a blocking write towards the child: see `PendingInput`.
    set_nonblocking(master)?;
    let mut input = PendingInput::default();
    let mut stdin = stdin;
    let master_fd = master.as_raw_fd();

    // Three fds: master, the terminal on stdin, winch self-pipe.
    let mut fds = [
        libc::pollfd {
            fd: master_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stdin.map_or(-1, |fd| fd.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: winch.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        let exited = child_exited()?;
        // Poll periodically while running so child exit wakes us even with
        // a slave reference held. After exit, drain only buffered output;
        // a grandchild inheriting the terminal must not keep capture alive.
        let timeout = if exited { 0 } else { 100 };
        // Input waiting for room in the PTY: ask when there is some, and
        // leave the rest in the terminal's own queue until then. Once
        // the child is gone, what is typed belongs to the shell again.
        let waiting = !input.is_empty() && !exited;
        fds[0].events = libc::POLLIN | if waiting { libc::POLLOUT } else { 0 };
        fds[1].fd = match stdin {
            Some(fd) if !waiting && !exited => fd.as_raw_fd(),
            _ => -1,
        };
        // SAFETY: fds contains three initialized pollfds and lives for the call.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                // SIGWINCH (or anything else) interrupted poll —
                // the self-pipe will be readable next iteration.
                continue;
            }
            return Err(err);
        }

        if exited && fds[0].revents & (libc::POLLIN | libc::POLLHUP) == 0 {
            break;
        }

        // Drain the SIGWINCH self-pipe and propagate the new size.
        if fds[2].revents & libc::POLLIN != 0 {
            let mut drain = [0u8; 16];
            // SAFETY: drain is a stack buffer of length 16; reading
            // up to 16 bytes from a valid fd is well-defined.
            unsafe {
                libc::read(winch.as_raw_fd(), drain.as_mut_ptr().cast(), drain.len());
            }
            if let Some(winsz) = get_winsize(STDIN) {
                set_winsize(master, winsz);
            }
        }

        // Forward the terminal → child PTY. POLLHUP counts as readable:
        // a hung-up terminal can report HUP alone, and the read is what
        // observes its EOF.
        if let Some(stdin_fd) = stdin
            && fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        {
            // SAFETY: read into our local buf; buf.len() is well-defined.
            let n = unsafe { libc::read(stdin_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                #[allow(clippy::cast_sign_loss)]
                input.push(master, &buf[..n as usize]);
            } else if n == 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                // The terminal is gone. Stop polling it but keep going
                // on master (child may keep producing). A negative fd
                // is what makes poll ignore the slot — clearing
                // `events` does not silence POLLHUP, and the loop would
                // spin at 100% CPU.
                stdin = None;
            }
        }
        if fds[0].revents & libc::POLLOUT != 0 {
            input.flush(master);
        }

        // Drain master → terminal + capture file.
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            // SAFETY: same shape as the stdin read above.
            let n = unsafe { libc::read(master_fd, buf.as_mut_ptr().cast(), buf.len()) };
            match n {
                1.. => {
                    let bytes = &buf[..n as usize];
                    // Always to terminal (use direct syscall to avoid any
                    // stdlib buffering between us and the user).
                    let _ = write_all(terminal, bytes);
                    let keep = capture.record(bytes.len(), max_bytes);
                    output_file.write_all(&bytes[..keep])?;
                    // HUP can accompany readable data. Keep reading until
                    // EOF/EIO so an exiting child cannot truncate its output
                    // at one buffer (or lose it on a HUP-only notification).
                }
                0 => break,
                _ => {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EIO) {
                        break; // Linux PTY EOF.
                    }
                    if !matches!(
                        err.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) {
                        return Err(err);
                    }
                }
            }
        }
    }

    output_file.flush()?;
    Ok((capture.written, capture.truncated))
}

// ── retention ───────────────────────────────────────────────────────────────

/// Limits [`prune_outputs`] enforces. `None` disables a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub max_age: Option<Duration>,
    pub max_total_bytes: Option<u64>,
}

impl RetentionPolicy {
    /// The policy from `CHEVRON_CAPTURE_RETENTION_DAYS` and
    /// `CHEVRON_CAPTURE_MAX_TOTAL_MB`. An unparsable value falls back to
    /// the default; `0` disables the limit.
    #[must_use]
    pub fn from_env() -> Self {
        let knob = |var: &str, default: u64| {
            Some(
                std::env::var(var)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(default),
            )
            .filter(|&n| n != 0)
        };
        Self {
            max_age: knob("CHEVRON_CAPTURE_RETENTION_DAYS", DEFAULT_RETENTION_DAYS)
                .map(|days| Duration::from_secs(days.saturating_mul(24 * 60 * 60))),
            max_total_bytes: knob("CHEVRON_CAPTURE_MAX_TOTAL_MB", DEFAULT_MAX_TOTAL_MB)
                .map(|mb| mb.saturating_mul(1024 * 1024)),
        }
    }
}

/// Whether `name` is a capture log, `<ULID>.log`.
fn is_capture_log(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_suffix(".log"))
        .is_some_and(|id| ulid::Ulid::from_string(id).is_ok())
}

/// Remove capture logs in `dir` that `policy` no longer keeps, as of
/// `now`: first every log older than the age limit, then the oldest logs
/// while the remainder exceeds the size budget. Logs within
/// [`PRUNE_GRACE`] of `now` are kept regardless. Only regular files named
/// `<ULID>.log` directly in `dir` are considered. Returns how many files
/// this call removed; a missing directory removes nothing.
#[must_use]
pub fn prune_outputs(dir: &Path, now: SystemTime, policy: &RetentionPolicy) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    // `DirEntry::metadata` does not follow symlinks, so a link is not a file.
    let mut logs: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| is_capture_log(&entry.file_name()))
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            // A modification time in the future reads as age zero.
            let age = now
                .duration_since(meta.modified().ok()?)
                .unwrap_or_default();
            Some((age, meta.len(), entry.path()))
        })
        .collect();
    prune_logs(&mut logs, policy, |path| {
        std::fs::remove_file(path).map_err(|e| e.kind())
    })
}

fn prune_logs<T>(
    logs: &mut [(Duration, u64, T)],
    policy: &RetentionPolicy,
    mut remove: impl FnMut(&T) -> Result<(), std::io::ErrorKind>,
) -> usize {
    logs.sort_by_key(|&(age, ..)| std::cmp::Reverse(age));
    // At most usize::MAX lengths of at most u64::MAX fit in u128.
    // Saturation would lose bytes we still need to count after eviction.
    let mut total: u128 = logs.iter().map(|&(_, len, _)| u128::from(len)).sum();
    let mut removed = 0;
    // Oldest first: once a log is too young to expire and the budget is
    // met, every later log is too.
    for &(age, len, ref path) in logs.iter() {
        let expired = policy.max_age.is_some_and(|max| age > max);
        let over_budget = policy
            .max_total_bytes
            .is_some_and(|max| total > u128::from(max));
        if age < PRUNE_GRACE || !(expired || over_budget) {
            break;
        }
        match remove(path) {
            Ok(()) => removed += 1,
            Err(std::io::ErrorKind::NotFound) => {}
            Err(_) => continue,
        }
        total -= u128::from(len);
    }
    removed
}

// ── chevrond integration ────────────────────────────────────────────────────

fn publish_cmd_start(id: &str, session_id: &str, cwd: &Path, cmd: &str) {
    let req = proto::Request::CmdStart(proto::CmdStartEvent {
        id: id.to_string(),
        session_id: session_id.to_string(),
        hostname: hostname_or_unknown(),
        cwd: cwd.to_path_buf(),
        cmd: cmd.to_string(),
        started_at_ms: now_unix_ms(),
    });
    let _ = client::publish_event_or_spool_with_timeout(&req, Duration::from_secs(1));
}

fn publish_cmd_end(
    id: &str,
    started_at_ms: i64,
    exit_status: i32,
    output_bytes: i64,
    truncated: bool,
) {
    let now = now_unix_ms();
    let req = proto::Request::CmdEnd(proto::CmdEndEvent {
        id: id.to_string(),
        finished_at_ms: now,
        // We don't have an accurate duration_ms because we didn't
        // record started_at as an Instant. Recomputing from
        // started_at_ms is close enough for history filtering
        // purposes; if the user really needs sub-ms precision they
        // can read finished_at - started_at from the DB directly.
        duration_ms: u64::try_from(now.saturating_sub(started_at_ms).max(0)).unwrap_or(0),
        exit_status,
        output_bytes: Some(output_bytes),
        output_truncated: Some(truncated),
    });
    let _ = client::publish_event_or_spool_with_timeout(&req, Duration::from_secs(1));
}

fn hostname_or_unknown() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes; valid usage.
    let rc = unsafe {
        libc::gethostname(
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len() as libc::size_t,
        )
    };
    if rc != 0 {
        return "unknown".to_string();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).map_or_else(|_| "unknown".to_string(), str::to_string)
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(kani)]
mod proofs {
    use super::{CaptureProgress, Duration, RetentionPolicy, prune_logs};
    use std::io::ErrorKind;

    fn duration() -> Duration {
        let nanos: u32 = kani::any();
        kani::assume(nanos < 1_000_000_000);
        Duration::new(kani::any(), nanos)
    }

    fn outcome() -> Result<(), ErrorKind> {
        if kani::any() {
            Ok(())
        } else if kani::any() {
            Err(ErrorKind::NotFound)
        } else {
            Err(ErrorKind::PermissionDenied)
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn retention_evicts_oldest_until_limits_are_met() {
        let policy = RetentionPolicy {
            max_age: if kani::any() { Some(duration()) } else { None },
            max_total_bytes: kani::any(),
        };
        let ages = [duration(), duration()];
        let sizes: [u64; 2] = kani::any();
        let results = [outcome(), outcome()];
        let mut logs = [(ages[0], sizes[0], 0), (ages[1], sizes[1], 1)];
        let mut attempts = [None; 2];
        let mut count = 0;
        let removed = prune_logs(&mut logs, &policy, |&id| {
            attempts[count] = Some(id);
            count += 1;
            results[id]
        });

        // Check both candidates independently, even when the loop stopped.
        // Recompute the size from the files still present after each attempt.
        let order = if ages[0] >= ages[1] { [0, 1] } else { [1, 0] };
        let mut remaining = sizes;
        let mut successes = 0;
        for (i, id) in order.into_iter().enumerate() {
            let total = u128::from(remaining[0]) + u128::from(remaining[1]);
            let within_age = policy.max_age.is_none_or(|max| ages[id] <= max);
            let fits = total <= policy.max_total_bytes.map_or(u128::MAX, u128::from);
            if ages[id].as_secs() < 3600 || (within_age && fits) {
                assert_eq!(attempts[i], None);
            } else {
                assert_eq!(attempts[i], Some(id));
                if results[id] != Err(ErrorKind::PermissionDenied) {
                    remaining[id] = 0;
                }
                successes += usize::from(results[id].is_ok());
            }
        }
        assert_eq!(removed, successes);
    }

    #[kani::proof]
    fn capture_keeps_exact_prefix() {
        let cap: u64 = kani::any();
        let written: u64 = kani::any();
        let truncated: bool = kani::any();
        let len: usize = kani::any();
        // Every reachable state, including the empty initial state.
        kani::assume(written <= cap);
        kani::assume(!truncated || written == cap);
        let mut capture = CaptureProgress { written, truncated };
        let keep = capture.record(len, cap);

        // Once truncated, one extra byte represents any amount of discarded
        // output. Widen the stream length before adding the next chunk.
        let seen = u128::from(written) + u128::from(truncated) + len as u128;
        let expected = seen.min(u128::from(cap));
        assert!(keep <= len);
        assert_eq!(keep as u128, expected - u128::from(written));
        assert_eq!(u128::from(capture.written), expected);
        assert_eq!(capture.truncated, seen > u128::from(cap));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const HOUR: Duration = Duration::from_hours(1);
    const DAY: Duration = Duration::from_hours(24);

    fn policy(max_age: Option<Duration>, max_total_bytes: Option<u64>) -> RetentionPolicy {
        RetentionPolicy {
            max_age,
            max_total_bytes,
        }
    }

    /// Write a `<ULID>.log` of `len` bytes last modified `age` before `now`.
    fn log(dir: &Path, now: SystemTime, age: Duration, len: usize) -> PathBuf {
        let path = dir.join(format!("{}.log", ulid::Ulid::generate()));
        std::fs::write(&path, vec![b'x'; len]).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(now - age)
            .unwrap();
        path
    }

    #[test]
    fn prune_counts_logical_bytes_beyond_u64() {
        let len = 1_u64 << 62;
        let mut logs = [
            (4 * HOUR, len, 0),
            (3 * HOUR, len, 1),
            (2 * HOUR, len, 2),
            (HOUR, len, 3),
        ];
        let mut attempts = Vec::new();
        let removed = prune_logs(&mut logs, &policy(None, Some(len)), |&id| {
            attempts.push(id);
            Ok(())
        });
        assert_eq!(attempts, [0, 1, 2]);
        assert_eq!(removed, 3);
    }

    #[test]
    fn prune_respects_exact_age_grace_and_size_boundaries() {
        let tmp = TempDir::new().unwrap();
        let now = UNIX_EPOCH + 20_000 * DAY;
        let at_limit = log(tmp.path(), now, DAY, 10);
        let at_grace = log(tmp.path(), now, HOUR, 10);
        let recent = log(tmp.path(), now, Duration::from_secs(3599), 10);
        assert_eq!(
            prune_outputs(tmp.path(), now, &policy(Some(DAY), Some(30))),
            0
        );
        assert_eq!(prune_outputs(tmp.path(), now, &policy(None, Some(10))), 2);
        assert!(!at_limit.exists());
        assert!(!at_grace.exists());
        assert!(recent.exists());
    }

    #[test]
    fn prune_removes_logs_past_the_age_limit_and_keeps_newer_ones() {
        let tmp = TempDir::new().unwrap();
        let now = SystemTime::now();
        let old = log(tmp.path(), now, 31 * DAY, 10);
        let older = log(tmp.path(), now, 90 * DAY, 10);
        let young = log(tmp.path(), now, 29 * DAY, 10);
        let removed = prune_outputs(tmp.path(), now, &policy(Some(30 * DAY), None));
        assert_eq!(removed, 2);
        assert!(!old.exists());
        assert!(!older.exists());
        assert!(young.exists());
    }

    #[test]
    fn prune_removes_oldest_first_until_within_budget() {
        let tmp = TempDir::new().unwrap();
        let now = SystemTime::now();
        let oldest = log(tmp.path(), now, 5 * HOUR, 100);
        let older = log(tmp.path(), now, 4 * HOUR, 100);
        let newer = log(tmp.path(), now, 3 * HOUR, 100);
        let newest = log(tmp.path(), now, 2 * HOUR, 100);
        let removed = prune_outputs(tmp.path(), now, &policy(None, Some(250)));
        assert_eq!(removed, 2);
        assert!(!oldest.exists());
        assert!(!older.exists());
        assert!(newer.exists());
        assert!(newest.exists());
    }

    #[test]
    fn prune_keeps_logs_within_the_grace_period_even_over_budget_or_expired() {
        let tmp = TempDir::new().unwrap();
        let now = SystemTime::now();
        let stale = log(tmp.path(), now, 2 * HOUR, 100);
        let recent = log(tmp.path(), now, Duration::from_mins(59), 100);
        let future = log(tmp.path(), now, Duration::ZERO, 100);
        File::options()
            .write(true)
            .open(&future)
            .unwrap()
            .set_modified(now + DAY)
            .unwrap();
        // Any age expires and the budget can never be met.
        let removed = prune_outputs(
            tmp.path(),
            now,
            &policy(Some(Duration::from_secs(1)), Some(1)),
        );
        assert_eq!(removed, 1);
        assert!(!stale.exists());
        assert!(recent.exists());
        assert!(future.exists());
    }

    #[test]
    fn prune_with_both_limits_disabled_removes_nothing() {
        let tmp = TempDir::new().unwrap();
        let now = SystemTime::now();
        let old = log(tmp.path(), now, 365 * DAY, 1000);
        assert_eq!(prune_outputs(tmp.path(), now, &policy(None, None)), 0);
        assert!(old.exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_zero_knob_disables_its_limit() {
        unsafe {
            std::env::set_var("CHEVRON_CAPTURE_RETENTION_DAYS", "0");
            std::env::set_var("CHEVRON_CAPTURE_MAX_TOTAL_MB", "0");
        }
        let disabled = RetentionPolicy::from_env();
        unsafe {
            std::env::set_var("CHEVRON_CAPTURE_RETENTION_DAYS", "2");
            std::env::set_var("CHEVRON_CAPTURE_MAX_TOTAL_MB", "not a number");
        }
        let set = RetentionPolicy::from_env();
        unsafe {
            std::env::remove_var("CHEVRON_CAPTURE_RETENTION_DAYS");
            std::env::remove_var("CHEVRON_CAPTURE_MAX_TOTAL_MB");
        }
        let defaults = RetentionPolicy::from_env();
        assert_eq!(disabled, policy(None, None));
        assert_eq!(set, policy(Some(2 * DAY), Some(DEFAULT_MAX_TOTAL_MB << 20)));
        assert_eq!(
            defaults,
            policy(
                Some(DAY * u32::try_from(DEFAULT_RETENTION_DAYS).unwrap()),
                Some(DEFAULT_MAX_TOTAL_MB << 20)
            )
        );
    }

    #[test]
    fn prune_ignores_everything_but_ulid_logs_directly_in_the_directory() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("outputs");
        std::fs::create_dir(&dir).unwrap();
        let now = SystemTime::now();
        let age = 365 * DAY;
        let set_old = |path: &Path| {
            File::open(path).unwrap().set_modified(now - age).unwrap();
        };
        let other = dir.join("notes.log");
        let short = dir.join("01ARZ3NDEKTSV4RRFFQ69G5FA.log");
        let no_ext = dir.join(ulid::Ulid::generate().to_string());
        for path in [&other, &short, &no_ext] {
            std::fs::write(path, b"keep").unwrap();
            set_old(path);
        }
        let subdir = dir.join(format!("{}.log", ulid::Ulid::generate()));
        std::fs::create_dir(&subdir).unwrap();
        let nested = log(&subdir, now, age, 10);
        let target = log(tmp.path(), now, age, 10);
        let link = dir.join(format!("{}.log", ulid::Ulid::generate()));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let all = policy(Some(Duration::from_secs(1)), Some(1));
        assert_eq!(prune_outputs(&dir, now, &all), 0);
        for path in [&other, &short, &no_ext, &subdir, &nested, &target] {
            assert!(path.exists(), "{} was removed", path.display());
        }
        assert!(link.symlink_metadata().is_ok(), "the symlink was removed");
        assert_eq!(prune_outputs(&tmp.path().join("missing"), now, &all), 0);
    }

    #[test]
    fn run_with_no_args_prints_usage_and_exits_one() {
        // No args is treated as a usage error so the shell user can
        // see the help. Important: this must not contact the daemon
        // or touch any FS state.
        assert_eq!(run(&[]), 1);
    }

    #[test]
    fn run_with_help_flag_exits_zero() {
        assert_eq!(run(&["--help".to_string()]), 0);
    }

    #[test]
    fn fast_child_output_survives_a_delayed_capture_reader() {
        // Opening a FIFO for writing blocks until its reader arrives. Since
        // run_pty opens the capture file after spawn, this deliberately lets
        // echo exit before the parent starts draining the PTY.
        let dir = tempfile::TempDir::new().unwrap();
        let fifo = dir.path().join("capture.fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo_c is a valid NUL-terminated path; mode is valid.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let reader_path = fifo.clone();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            std::fs::read(reader_path).unwrap()
        });
        let result = run_pty(&fifo, &["echo".into(), "delayed-reader".into()], 1024).unwrap();
        let output = reader.join().unwrap();
        assert_eq!(result.0, 0);
        assert_eq!(output, b"delayed-reader\r\n");
        assert_eq!(result.1, i64::try_from(output.len()).unwrap());
    }

    /// A PTY queues only so much unread input (about 1 KiB on macOS,
    /// 640 KiB on Linux). A paste larger than that, while the command
    /// was busy, parked the loop inside a blocking write: it never
    /// looked at the child again — not at its output, which filled up
    /// behind the echo and blocked the child too, not at its exit — and
    /// the user's terminal stayed raw under a wrapper that could not end.
    #[test]
    fn input_the_child_does_not_read_cannot_stall_the_loop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        if crate::process::run_isolated_test(
            "capture::tests::input_the_child_does_not_read_cannot_stall_the_loop",
            Duration::from_secs(10),
        ) {
            return;
        }

        let (master, slave) = crate::pty::openpty_pair().unwrap();
        // The "terminal": two megabytes of pasted lines, fed as fast as
        // taken. Lines, because input without a line end is something
        // the line discipline drops when its queue is full; complete
        // lines it keeps, and makes the writer wait.
        let (paste_r, mut paste_w) = std::io::pipe().unwrap();
        let output = tempfile::NamedTempFile::new().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = paste_w.write_all(&b"a line of a pasted block\r".repeat(80_000));
            });
            // The "command": busy for a while, never reading; then it says
            // so and exits.
            let exited = Arc::new(AtomicBool::new(false));
            let command_exited = Arc::clone(&exited);
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let _ = File::from(slave).write_all(b"done\n");
                command_exited.store(true, Ordering::SeqCst);
            });

            let (winch_r, _winch_w) = crate::pty::pipe_cloexec_nonblocking().unwrap();
            let file = output.reopen().unwrap();
            let terminal = File::options().write(true).open("/dev/null").unwrap();
            scope.spawn(move || {
                pty_io_loop(
                    master.as_fd(),
                    Some(paste_r.as_fd()),
                    winch_r.as_fd(),
                    terminal.as_fd(),
                    file,
                    u64::MAX,
                    || Ok(exited.load(Ordering::SeqCst)),
                )
                .expect("PTY loop failed during the paste");
            });
        });
        let captured = std::fs::read(output.path()).unwrap();
        assert!(
            captured.windows(4).any(|w| w == b"done"),
            "the command's output was lost ({} bytes captured)",
            captured.len()
        );
    }

    #[test]
    fn capture_drains_buffered_output_after_hangup() {
        // A socket pair deterministically queues more than one read buffer
        // before HUP. A live PTY child could exit before or after the read,
        // hiding the POLLIN + POLLHUP case depending on scheduling.
        let expected: Vec<u8> = (0..=255).cycle().take(20_000).collect();
        for cap in [0, 8192, 19_999, 20_000, 30_000, 1 << 32, u64::MAX] {
            let (master, mut peer) = buffered_capture_socket_pair();
            peer.write_all(&expected).unwrap();
            drop(peer);
            let (winch_r, _winch_w) = crate::pty::pipe_cloexec_nonblocking().unwrap();
            let output = tempfile::NamedTempFile::new().unwrap();
            let terminal = tempfile::NamedTempFile::new().unwrap();
            let (written, truncated) = pty_io_loop(
                master.as_fd(),
                None,
                winch_r.as_fd(),
                terminal.as_file().as_fd(),
                output.reopen().unwrap(),
                cap,
                || Ok(false),
            )
            .unwrap();
            assert_eq!(written, cap.min(20_000), "cap {cap}");
            assert_eq!(truncated, cap < 20_000, "cap {cap}");
            let kept = usize::try_from(written).unwrap();
            assert_eq!(std::fs::read(output.path()).unwrap(), expected[..kept]);
            assert_eq!(std::fs::read(terminal.path()).unwrap(), expected);
        }
    }

    #[test]
    fn capture_drains_on_child_exit_with_unread_input_and_open_peer() {
        use std::io::{ErrorKind, Read as _};
        use std::sync::mpsc;

        let (mut master, mut peer) = buffered_capture_socket_pair();
        set_nonblocking(master.as_fd()).unwrap();
        // Fill the input direction so the next batch must wait in PendingInput.
        let mut prefilled = 0;
        let padding = [0; 64];
        loop {
            match master.write(&padding) {
                Ok(n @ 1..) => prefilled += n,
                Ok(0) => panic!("prefill write made no progress"),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => panic!("prefill failed: {err}"),
            }
        }
        let (paste_r, mut paste_w) = std::io::pipe().unwrap();
        paste_w.write_all(&[1; 64]).unwrap();
        drop(paste_w);

        let (winch_r, _winch_w) = crate::pty::pipe_cloexec_nonblocking().unwrap();
        let output = tempfile::NamedTempFile::new().unwrap();
        let file = output.reopen().unwrap();
        let terminal = tempfile::NamedTempFile::new().unwrap();
        let screen = terminal.reopen().unwrap();
        let cap = 12_000_usize;
        let cap_bytes = u64::try_from(cap).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut first_poll = true;
            let mut exit = Some((ready_tx, exit_rx));
            let result = pty_io_loop(
                master.as_fd(),
                Some(paste_r.as_fd()),
                winch_r.as_fd(),
                screen.as_fd(),
                file,
                cap_bytes,
                || {
                    if std::mem::take(&mut first_poll) {
                        return Ok(false);
                    }
                    if let Some((ready, exited)) = exit.take() {
                        ready.send(()).unwrap();
                        exited.recv().unwrap();
                    }
                    Ok(true)
                },
            );
            finished_tx.send(result).unwrap();
        });

        // Stage more than two reads before reporting exit. Keep the peer
        // open until capture returns, like a descendant holding the slave.
        let wait = Duration::from_secs(10);
        ready_rx
            .recv_timeout(wait)
            .expect("input poll did not finish");
        let expected = [vec![b'a'; 8192], vec![b'b'; 8192], vec![b'c'; 3616]].concat();
        peer.write_all(&expected).unwrap();
        exit_tx.send(()).unwrap();
        let (written, truncated) = finished_rx
            .recv_timeout(wait)
            .expect("capture waited for the open peer after child exit")
            .unwrap();
        worker.join().unwrap();

        assert_eq!(written, cap_bytes);
        assert!(truncated);
        assert_eq!(std::fs::read(terminal.path()).unwrap(), expected);
        assert_eq!(std::fs::read(output.path()).unwrap(), expected[..cap]);
        let mut unread_input = Vec::new();
        peer.read_to_end(&mut unread_input).unwrap();
        assert_eq!(unread_input, vec![0; prefilled]);
    }

    fn buffered_capture_socket_pair() -> (
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    ) {
        let (master, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let buffer_size: libc::c_int = 65_536;
        // SAFETY: peer is a valid socket and buffer_size has the exact
        // type and size required by SO_SNDBUF.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    peer.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    std::ptr::addr_of!(buffer_size).cast(),
                    std::mem::size_of_val(&buffer_size).try_into().unwrap(),
                )
            },
            0
        );
        (master, peer)
    }

    #[test]
    fn hostname_helper_returns_non_empty() {
        assert!(!hostname_or_unknown().is_empty());
    }

    #[test]
    fn now_unix_ms_is_recent() {
        let t = now_unix_ms();
        assert!(t > 1_600_000_000_000);
    }
}
