//! Daemon client — try to query a running chevrond, and self-bootstrap
//! the daemon on miss so subsequent prompts hit a warm cache.
//!
//! Foreground prompts can fall back to the local branch when the daemon
//! cannot answer in time. Standalone status queries can compute inline.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{lifecycle, paths, proto};
use crate::segments::git::RepoStatus;

/// Per-syscall timeout on the daemon's socket. The local daemon's actual
/// reply latency is well under 1 ms; this is just a guard against a hung
/// peer. Standalone queries fall back to inline compute on timeout.
/// Interactive prompts can still show the branch on a delayed reply.
pub(super) const QUERY_TIMEOUT: Duration = Duration::from_millis(10);

/// Per-syscall timeout for fire-and-forget lifecycle events (`CMD_START`,
/// `CMD_END`). Longer than `QUERY_TIMEOUT` because losing a history
/// event silently is worse than a 25 ms blip on the keystroke hot path
/// — but still bounded so a hung daemon can't pin preexec indefinitely.
const PUBLISH_TIMEOUT: Duration = Duration::from_millis(25);

/// `CHEVRON_DAEMON_TIMEOUT_MS` overrides both socket budgets. The
/// defaults above are prompt-latency-first and deliberately DROP daemon
/// work rather than stall a keystroke; that lossiness is load-dependent,
/// so a test runner asserting on delivery (the daemon e2e suite runs
/// under a 48-thread process storm) — or a user who values reliable
/// history capture over microseconds — can widen the budgets. Parsed
/// once per process.
fn timeout_override_ms() -> Option<u64> {
    static OVERRIDE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("CHEVRON_DAEMON_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            // A zero socket timeout is an error to the OS, and every
            // caller here reads an error as "no daemon".
            .filter(|ms| *ms > 0)
    })
}

fn query_timeout() -> Duration {
    timeout_override_ms().map_or(QUERY_TIMEOUT, Duration::from_millis)
}

/// Exchange budget for `chevron daemon version`. A diagnostic someone
/// runs by hand is not on the keystroke path: with the prompt's 10 ms
/// budget, a daemon that was merely slow to be scheduled on a busy
/// machine was reported as "not running".
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(1);

fn diagnostic_timeout() -> Duration {
    timeout_override_ms().map_or(DIAGNOSTIC_TIMEOUT, Duration::from_millis)
}

/// What asking the daemon for a status came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Query {
    /// The daemon's answer.
    Status(RepoStatus),
    /// A daemon is listening but gave nothing to use: no repository at
    /// the path, or a reply that was late or malformed. The caller
    /// computes inline and reaches the same conclusion.
    Miss,
    /// Nothing accepted the connection — the one outcome that calls for
    /// starting a daemon.
    NoDaemon,
}

/// Connect to the daemon socket, after checking that the runtime directory
/// holding it is this user's alone. A directory another user created or can
/// write could hold their listener, which would receive every command line
/// the shell hooks publish; callers treat the refusal as "no daemon".
///
/// # Errors
///
/// [`io::ErrorKind::PermissionDenied`] for a directory that fails the check
/// (see [`crate::private_dir::open`]), otherwise the connect error.
pub fn connect() -> io::Result<UnixStream> {
    crate::private_dir::open(&paths::socket_dir())?;
    let conn = UnixStream::connect(paths::socket_path())?;
    // The check above and the connect resolve the path separately. A
    // directory replaced in between — under a parent without the sticky
    // bit, or after a cleaner removed it from /tmp — could still hand the
    // connection to another user's listener; its owner settles that.
    // SAFETY: geteuid() has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let peer = peer_uid(&conn)?;
    if peer != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("daemon socket is served by uid {peer}, not by you"),
        ));
    }
    Ok(conn)
}

/// The effective uid of the process on the other end of `conn`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn peer_uid(conn: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len =
        libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()).map_err(io::Error::other)?;
    // SAFETY: `conn` owns a valid socket descriptor, and `cred` and `len`
    // describe a writable buffer of exactly `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// The effective uid of the process on the other end of `conn`.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn peer_uid(conn: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: `conn` owns a valid socket descriptor; both out-pointers are
    // valid for writes.
    if unsafe { libc::getpeereid(conn.as_raw_fd(), &raw mut uid, &raw mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

/// Ask the running daemon for `cwd`'s status.
#[must_use]
pub fn try_query(cwd: &Path) -> Query {
    let Ok(conn) = connect() else {
        return Query::NoDaemon;
    };
    query(&conn, cwd, query_timeout()).map_or(Query::Miss, Query::Status)
}

fn query(conn: &UnixStream, cwd: &Path, timeout: Duration) -> Option<RepoStatus> {
    let request = proto::Request::Status(cwd.to_path_buf());
    match request_response(conn, &request, timeout, None)? {
        proto::Response::Status(status) => status,
        _ => None,
    }
}

#[cfg(not(test))]
pub(super) fn prompt_status(
    cwd: &Path,
    wait: Duration,
    after_command: bool,
) -> (Option<RepoStatus>, crate::segments::git::PromptFreshness) {
    use crate::segments::git::PromptFreshness;

    // Startup, HELLO and the reply share one deadline. A delayed greeting
    // can still leave time for a full answer within the prompt's budget.
    let timeout = (wait + QUERY_TIMEOUT)
        .max(timeout_override_ms().map_or(Duration::ZERO, Duration::from_millis));
    let deadline = Instant::now().checked_add(timeout);
    let mut first_branch = None;
    let conn = if let Ok(conn) = connect() {
        conn
    } else {
        first_branch = branch_only(cwd);
        let starting = try_spawn_for_cwd(Some(cwd));
        let Some(conn) = first_branch
            .as_ref()
            .filter(|_| starting)
            .and_then(|_| deadline.and_then(wait_for_socket))
        else {
            return (first_branch, PromptFreshness::BranchOnly);
        };
        conn
    };
    let request = proto::Request::PromptStatusWait {
        path: cwd.to_path_buf(),
        wait,
        after_command,
    };
    match request_response(&conn, &request, timeout, deadline) {
        Some(proto::Response::Status(status)) => (status, PromptFreshness::Current),
        // Older daemons still answer STALE; cached counts render as-is.
        Some(proto::Response::Recent(status) | proto::Response::Refreshing(Some(status))) => {
            (Some(status), PromptFreshness::Current)
        }
        Some(proto::Response::Branch(status)) => (Some(status), PromptFreshness::BranchOnly),
        _ => (
            first_branch.or_else(|| branch_only(cwd)),
            PromptFreshness::BranchOnly,
        ),
    }
}

#[cfg(not(test))]
fn wait_for_socket(deadline: Instant) -> Option<UnixStream> {
    loop {
        let remaining = time_left(Duration::from_millis(5), Some(deadline))?;
        if let Ok(conn) = connect() {
            return Some(conn);
        }
        std::thread::sleep(remaining);
    }
}

#[cfg(not(test))]
fn branch_only(cwd: &Path) -> Option<RepoStatus> {
    let repo = git2::Repository::discover(cwd).ok()?;
    repo.workdir()?;
    Some(RepoStatus::branch_only(&repo))
}

/// Zsh and Bash expose EPOCHREALTIME with a locale-dependent separator.
/// Keep integer microseconds and reject coarse or malformed samples.
fn command_end_us(value: &str) -> Option<u64> {
    let (secs, fraction) = value.split_once(['.', ','])?;
    if fraction.len() < 6 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    secs.parse::<u64>()
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(fraction[..6].parse().ok()?)
}

fn request_response(
    conn: &UnixStream,
    request: &proto::Request,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Option<proto::Response> {
    use proto::v2::{self, Answer, Call};
    let deadline = deadline.or_else(|| Instant::now().checked_add(timeout));
    let mut reader = BufReader::new(RequestSocket {
        conn,
        deadline,
        read_timeout: Some(timeout),
        write_timeout: timeout,
    });
    let mut call = Call::from_request(request)?;
    if let Call::Prompt {
        after_cmd: true,
        end_us,
        ..
    } = &mut call
    {
        *end_us = std::env::var("CHEVRON_CMD_END")
            .ok()
            .and_then(|s| command_end_us(&s));
    }
    let hello = exchange_frame(&mut reader, "HELLO 2", v2::LIMIT)?;
    if hello == "ERR unsupported%20version\n" {
        // Only an explicit rejection before any application bytes allows a
        // fresh v1 connection. V1 would lossy-convert a non-UTF-8 path.
        match request {
            proto::Request::Status(path) | proto::Request::PromptStatusWait { path, .. } => {
                path.to_str()?;
            }
            proto::Request::CmdStart(e) => {
                e.cwd.to_str()?;
            }
            _ => {}
        }
        time_left(timeout, deadline)?;
        return request_response_v1(&connect().ok()?, request, timeout, deadline);
    }
    let Answer::Hello(greeting) = Answer::parse(&hello)? else {
        return None;
    };
    if !greeting.supports(&call) {
        return None;
    }
    let line = exchange_frame(&mut reader, &v2::encode(&call)?, v2::LIMIT)?;
    Answer::parse(&line)?.response(&call)
}

fn request_response_v1(
    conn: &UnixStream,
    request: &proto::Request,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Option<proto::Response> {
    let mut reader = handshake(conn, timeout, deadline)?;
    // Use new wire opcodes so earlier daemons cannot acknowledge a history
    // event before commit. Spool files keep the original interoperable format.
    let mut encoded = proto::encode_request(request);
    if let Some(opcode) = match request {
        proto::Request::CmdStart(_) => Some("CMD_START"),
        proto::Request::CmdEnd(_) => Some("CMD_END"),
        _ => None,
    } {
        encoded.insert_str(opcode.len(), "_DURABLE");
    }
    let mut response = exchange(&mut reader, &encoded)?;
    let rejected = |response: &proto::Response| matches!(response, proto::Response::Err(reason) if reason == "malformed request");
    if let proto::Request::PromptStatusWait { path, .. } = request
        && rejected(&response)
    {
        // Daemons before PROMPT_STATUS_WAIT accept PROMPT_STATUS on the
        // established connection, with their own wait.
        let legacy = proto::encode_request(&proto::Request::PromptStatus(path.clone()));
        response = exchange(&mut reader, &legacy)?;
    }
    if let proto::Request::PromptStatus(cwd) | proto::Request::PromptStatusWait { path: cwd, .. } =
        request
        && rejected(&response)
    {
        // Older daemons accept STATUS on the established connection.
        // Keep the time already spent on startup and the first exchange.
        let legacy = proto::encode_request(&proto::Request::Status(cwd.clone()));
        return match exchange(&mut reader, &legacy)? {
            status @ proto::Response::Status(Some(_)) => Some(status),
            _ => None,
        };
    }
    Some(response)
}

fn handshake(
    conn: &UnixStream,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Option<BufReader<RequestSocket<'_>>> {
    let mut reader = BufReader::new(RequestSocket {
        conn,
        deadline,
        read_timeout: Some(timeout),
        write_timeout: timeout,
    });
    let hello = proto::encode_request(&proto::Request::Hello(proto::PROTO_VERSION));
    match exchange(&mut reader, &hello)? {
        proto::Response::Hello(v) if v == proto::PROTO_VERSION => (),
        _ => return None,
    }

    Some(reader)
}

/// Preserve any events buffered alongside the ACK. Only the handshake
/// has a deadline; the live stream can be idle between heartbeats.
pub(crate) fn subscribe(
    conn: &UnixStream,
    spec: proto::SubscribeSpec,
    timeout: Duration,
) -> Option<impl BufRead + '_> {
    let mut reader = handshake(conn, timeout, Some(Instant::now().checked_add(timeout)?))?;
    let request = proto::encode_request(&proto::Request::Subscribe(spec));
    if !matches!(exchange(&mut reader, &request)?, proto::Response::Ack) {
        return None;
    }
    conn.set_read_timeout(None).ok()?;
    reader.get_mut().read_timeout = None;
    Some(reader)
}

fn exchange(reader: &mut BufReader<RequestSocket<'_>>, request: &str) -> Option<proto::Response> {
    proto::decode_response(&exchange_frame(reader, request, proto::RESPONSE_LIMIT)?).ok()
}

fn exchange_frame(
    reader: &mut BufReader<RequestSocket<'_>>,
    request: &str,
    limit: u64,
) -> Option<String> {
    let mut line = String::new();
    write_line(reader.get_mut(), request).ok()?;
    proto::read_frame(reader, &mut line, limit).ok()?;
    if reader
        .get_ref()
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return None;
    }
    Some(line)
}

/// Apply the remaining request deadline on each syscall. A socket timeout
/// set once before `read_line` or `write_all` applies separately to every syscall.
struct RequestSocket<'a> {
    conn: &'a UnixStream,
    deadline: Option<Instant>,
    read_timeout: Option<Duration>,
    write_timeout: Duration,
}

impl Read for RequestSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(timeout) = self.read_timeout {
            let remaining = time_left(timeout, self.deadline).ok_or(io::ErrorKind::TimedOut)?;
            super::bound_next_read(self.conn, remaining)?;
        }
        self.conn.read(buf)
    }
}

impl Write for RequestSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let remaining =
            time_left(self.write_timeout, self.deadline).ok_or(io::ErrorKind::TimedOut)?;
        self.conn.set_write_timeout(Some(remaining))?;
        self.conn.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.conn.flush()
    }
}

pub(super) fn request_shutdown(conn: &UnixStream, deadline: Instant) -> bool {
    let timeout = Duration::from_secs(2);
    matches!(
        request_response_v1(conn, &proto::Request::Shutdown, timeout, Some(deadline)),
        Some(proto::Response::Ack)
    )
}

fn time_left(limit: Duration, deadline: Option<Instant>) -> Option<Duration> {
    let remaining = deadline.map_or(limit, |end| {
        limit.min(end.saturating_duration_since(Instant::now()))
    });
    (!remaining.is_zero()).then_some(remaining)
}

fn write_line(mut writer: impl Write, line: &str) -> io::Result<()> {
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    writer.write_all(buf.as_bytes())
}

/// Ask the running daemon for its binary / proto / schema versions.
/// Returns `None` if the daemon isn't reachable or replies with an
/// unexpected response — callers should treat that as "no daemon"
/// rather than an error.
#[must_use]
pub fn try_version() -> Option<proto::DaemonVersion> {
    let conn = connect().ok()?;
    let timeout = diagnostic_timeout();
    match request_response(
        &conn,
        &proto::Request::Version,
        timeout,
        Some(Instant::now().checked_add(timeout)?),
    )? {
        proto::Response::Version(v) => Some(v),
        _ => None,
    }
}

pub(crate) fn restart_advice(binary: &str) -> &'static str {
    // The 0.7 daemon predates the shutdown request used by 0.8.
    if binary.starts_with("0.7.") {
        "Run `chevron daemon stop` with the 0.7 binary, then `chevron daemon start` with the new binary."
    } else {
        "Run `chevron daemon stop`, then `chevron daemon start` to use the installed binary."
    }
}

/// `chevron daemon version`: print the running daemon's versions and
/// compare against the CLI's own `CARGO_PKG_VERSION`. Returns 0 if
/// everything matches or if no daemon is running (informational
/// — not a failure mode); 1 on a version mismatch the user should
/// resolve by restarting the daemon.
#[must_use]
pub fn print_version() -> i32 {
    let cli_binary = env!("CARGO_PKG_VERSION");
    let cli_build = env!("CHEVRON_BUILD_ID");
    let cli_proto = proto::v2::VERSION;

    crate::cli_print!("chevron cli:    {cli_binary} ({cli_build}, proto={cli_proto})\n");

    let Some(v) = try_version() else {
        crate::cli_print!("chevron daemon: not running\n");
        return 0;
    };
    crate::cli_print!(
        "chevron daemon: {} ({}, proto={}, schema={})\n",
        v.binary,
        v.build,
        v.proto,
        v.schema
    );

    let mut mismatch = false;
    if v.build != cli_build {
        eprintln!();
        eprintln!(
            "WARNING: daemon build ({}) differs from CLI ({}): the running daemon is a different binary.",
            v.build, cli_build
        );
        mismatch = true;
    }
    if v.binary != cli_binary {
        eprintln!();
        eprintln!(
            "WARNING: daemon binary ({}) differs from CLI ({}).",
            v.binary, cli_binary
        );
        mismatch = true;
    }
    if v.proto != cli_proto && v.proto != proto::PROTO_VERSION {
        eprintln!();
        eprintln!(
            "WARNING: daemon proto ({}) differs from CLI ({}) — protocol drift.",
            v.proto, cli_proto
        );
        mismatch = true;
    }
    if mismatch {
        eprintln!("{}", restart_advice(&v.binary));
    }
    // Schema mismatch isn't necessarily a problem (forward-compat),
    // but it's worth flagging since most schema bumps come with
    // CLI-side reader changes too.
    i32::from(mismatch)
}

/// Publish a lifecycle event (`CMD_START` or `CMD_END`) to the running
/// daemon. Returns `true` if the daemon ack'd within [`PUBLISH_TIMEOUT`],
/// `false` on any failure. The shell hooks treat both as success — a
/// lost event just means one missing history row.
///
/// Why HELLO + read response + send + read ACK rather than write-and-close:
/// without reading the daemon's HELLO response, a client closing the
/// socket immediately can trip the daemon's `send_resp` into `EPIPE` and
/// short-circuit the per-connection loop before it processes our actual
/// event. The two round-trips are ~100 µs on local UDS — well under the
/// [`PUBLISH_TIMEOUT`] budget.
#[must_use]
pub fn try_publish_event(req: &proto::Request) -> bool {
    try_publish_event_with_timeout(req, PUBLISH_TIMEOUT)
}

/// Publish with a caller-selected per-syscall budget. Explicit capture can
/// tolerate a delayed daemon without imposing that latency on shell hooks.
pub(crate) fn try_publish_event_with_timeout(req: &proto::Request, timeout: Duration) -> bool {
    let timeout = timeout_override_ms().map_or(timeout, Duration::from_millis);
    debug_assert!(
        matches!(req, proto::Request::CmdStart(_) | proto::Request::CmdEnd(_)),
        "try_publish_event is for lifecycle events only"
    );
    let Ok(conn) = connect() else {
        return false;
    };
    matches!(
        request_response(&conn, req, timeout, None),
        Some(proto::Response::Ack)
    )
}

/// Publish with the spool as a durability net: try the wire first (the
/// daemon is normally up and answers in well under the budget), and on
/// any failure hand the event to the spool for the daemon to drain at
/// startup or on its next watchdog tick. The daemon can persist an end
/// before its start arrives, so an acknowledged end can release
/// the disk slot reserved for it.
///
/// Returns `true` if the daemon acknowledged the commit or the event was
/// written to the spool. Both paths cover process restarts. With
/// `CHEVRON_NO_DAEMON` set the spool is skipped too — nothing would
/// ever drain it.
#[must_use]
pub fn publish_event_or_spool(req: &proto::Request) -> bool {
    publish_event_or_spool_with_timeout(req, PUBLISH_TIMEOUT)
}

/// [`publish_event_or_spool`] with a caller-selected wire budget. Explicit
/// capture is not on the prompt hot path, so it can wait for a slow daemon
/// handshake before falling back to the spool; the shell hooks keep the
/// tight default.
#[must_use]
pub fn publish_event_or_spool_with_timeout(req: &proto::Request, timeout: Duration) -> bool {
    if std::env::var_os("CHEVRON_NO_DAEMON").is_some() {
        return false;
    }
    if try_publish_event_with_timeout(req, timeout) {
        if let proto::Request::CmdEnd(end) = req {
            super::spool::release_reservation(&end.id);
        }
        return true;
    }
    super::spool::spool_event(req)
}

/// Attempt to spawn a detached daemon. Best-effort: any failure here just
/// means the *next* prompt also goes through the inline path. Multiple
/// concurrent callers are deduped via [`lifecycle::try_lock_exclusive`]
/// on `chevrond.lock` — only the first one in this critical section forks.
///
/// The lost-race daemons (multiple shells starting in parallel before any
/// have spawned) still race for the same lock once they run
/// [`lifecycle::serve`], so at most one daemon ends up bound to the socket.
///
/// # Errors
///
/// The runtime directory could not be created or is not this user's alone
/// (see [`crate::private_dir::ensure`]); nothing was spawned.
pub fn try_spawn_async() -> io::Result<()> {
    crate::private_dir::ensure(&paths::socket_dir())?;
    try_spawn_for_cwd(std::env::current_dir().ok().as_deref());
    Ok(())
}

/// Spawn a daemon unless one is already being spawned. `false` when the
/// runtime directory cannot be created or fails the ownership check: no
/// daemon will come, so the caller should not wait for one.
pub(super) fn try_spawn_for_cwd(cwd: Option<&Path>) -> bool {
    if crate::private_dir::ensure(&paths::socket_dir()).is_err() {
        return false;
    }
    // Briefly hold the spawn lock to keep N concurrent prompts from each
    // forking. Dropped after spawn returns — the daemon will re-acquire
    // it once it reaches lifecycle::serve.
    let Ok(_lock) = lifecycle::try_lock_exclusive(&paths::lock_path()) else {
        return true;
    };
    let _ = spawn_detached(cwd);
    true
}

fn spawn_detached(cwd: Option<&Path>) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cwd) = cwd.filter(|cwd| cwd.is_absolute()) {
        cmd.env(super::INITIAL_CWD_ENV, cwd);
    } else {
        cmd.env_remove(super::INITIAL_CWD_ENV);
    }
    // SAFETY: setsid() is async-signal-safe and the only effect we want in
    // the forked child — it detaches us from the controlling terminal so
    // the daemon survives the spawning shell's exit.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // The daemon outlives this process, which exits right after the
    // prompt it serves; init adopts and reaps the daemon then. Callers
    // are the one-shot prompt, `git`, `tmux-title`, and `daemon start`
    // commands — never a long-lived process.
    #[expect(
        clippy::disallowed_methods,
        reason = "a detached daemon is deliberately not waited for"
    )]
    cmd.spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{lifecycle::Worker, listener, state};
    use serial_test::serial;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    /// Test timeout — generous enough for sandbox builds where hundreds
    /// of parallel tests compete for CPU. The production `QUERY_TIMEOUT`
    /// (10 ms) is deliberately tight; tests must not depend on it.
    const TEST_TIMEOUT: Duration = Duration::from_millis(500);

    #[test]
    fn command_clock_accepts_shell_fractions_without_float_rounding() {
        assert_eq!(
            command_end_us("1798572039.0494248867"),
            Some(1_798_572_039_049_424)
        );
        assert_eq!(
            command_end_us("1798572039,000012"),
            Some(1_798_572_039_000_012)
        );
        for invalid in [
            "",
            "12",
            "12.345",
            "12.123456x",
            "12.12345é",
            "-1.000000",
            "18446744073710.000000",
        ] {
            assert_eq!(command_end_us(invalid), None);
        }
    }

    #[test]
    fn subscribe_preserves_first_buffered_event() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        writeln!(daemon, "HELLO {}\nACK\nPING 123", proto::PROTO_VERSION).unwrap();
        let mut reader = subscribe(&client, proto::SubscribeSpec::default(), TEST_TIMEOUT).unwrap();
        daemon.shutdown(std::net::Shutdown::Write).unwrap();
        let mut line = String::new();
        proto::read_frame(&mut reader, &mut line, proto::RESPONSE_LIMIT).unwrap();
        assert_eq!(line, "PING 123\n");
        assert_eq!(client.read_timeout().unwrap(), None);
    }

    /// After `SHUTDOWN` the daemon answers and closes at once. macOS
    /// refuses to set a timeout on a socket whose peer has closed, and
    /// that error lost the answer.
    #[test]
    fn reply_survives_the_daemon_closing_first() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        daemon.write_all(b"ACK\n").unwrap();
        drop(daemon);
        let mut reader = BufReader::new(RequestSocket {
            conn: &client,
            deadline: Some(Instant::now() + TEST_TIMEOUT),
            read_timeout: Some(TEST_TIMEOUT),
            write_timeout: TEST_TIMEOUT,
        });
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "ACK\n");
    }

    /// Like [`try_version`] but with [`TEST_TIMEOUT`].
    fn try_version_patient() -> Option<proto::DaemonVersion> {
        let conn = UnixStream::connect(paths::socket_path()).ok()?;
        conn.set_read_timeout(Some(TEST_TIMEOUT)).ok()?;
        conn.set_write_timeout(Some(TEST_TIMEOUT)).ok()?;
        let mut reader = BufReader::new(&conn);
        let mut line = String::new();
        write_line(
            &conn,
            &proto::encode_request(&proto::Request::Hello(proto::PROTO_VERSION)),
        )
        .ok()?;
        reader.read_line(&mut line).ok()?;
        match proto::decode_response(&line).ok()? {
            proto::Response::Hello(v) if v == proto::PROTO_VERSION => {}
            _ => return None,
        }
        line.clear();
        write_line(&conn, &proto::encode_request(&proto::Request::Version)).ok()?;
        reader.read_line(&mut line).ok()?;
        match proto::decode_response(&line).ok()? {
            proto::Response::Version(v) => Some(v),
            _ => None,
        }
    }

    /// Like [`try_query`] but with [`TEST_TIMEOUT`].
    fn try_query_patient(cwd: &Path) -> Option<RepoStatus> {
        let conn = UnixStream::connect(paths::socket_path()).ok()?;
        query(&conn, cwd, TEST_TIMEOUT)
    }

    /// Like [`try_publish_event`] but with [`TEST_TIMEOUT`].
    fn try_publish_event_patient(req: &proto::Request) -> bool {
        let Ok(conn) = UnixStream::connect(paths::socket_path()) else {
            return false;
        };
        if conn.set_read_timeout(Some(TEST_TIMEOUT)).is_err()
            || conn.set_write_timeout(Some(TEST_TIMEOUT)).is_err()
        {
            return false;
        }
        let mut reader = BufReader::new(&conn);
        let mut line = String::new();
        if write_line(
            &conn,
            &proto::encode_request(&proto::Request::Hello(proto::PROTO_VERSION)),
        )
        .is_err()
        {
            return false;
        }
        if reader.read_line(&mut line).is_err() {
            return false;
        }
        match proto::decode_response(&line) {
            Ok(proto::Response::Hello(v)) if v == proto::PROTO_VERSION => {}
            _ => return false,
        }
        line.clear();
        if write_line(&conn, &proto::encode_request(req)).is_err() {
            return false;
        }
        if reader.read_line(&mut line).is_err() {
            return false;
        }
        matches!(proto::decode_response(&line), Ok(proto::Response::Ack))
    }

    struct TestDaemon {
        // Stop accepting connections before the actor closes its subscribers.
        _listener: Worker,
        _actor: Worker,
        dir: TempDir,
    }

    #[deny(clippy::disallowed_methods)]
    fn spawn_daemon() -> TestDaemon {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        // Clients connect only through an owner-only runtime directory.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", dir.path()) };
        let sock = dir.path().join("chevrond.sock");
        let listener_sock = UnixListener::bind(&sock).unwrap();
        let db = state::open_db(dir.path()).unwrap();
        let (state_tx, actor) = state::spawn(state::TTL, db).unwrap();
        let listener = listener::spawn_embedded(listener_sock, state_tx).unwrap();
        // Block until the daemon is ready to serve requests.
        for _ in 0..10 {
            if try_version_patient().is_some() {
                return TestDaemon {
                    _listener: listener,
                    _actor: actor,
                    dir,
                };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("spawn_daemon: daemon did not become ready");
    }

    #[test]
    fn embedded_daemon_releases_workers() {
        use crate::daemon::lifecycle::registry::names;
        // An isolated test process keeps parallel tests out of the registry
        // and bounds the whole exercise even if a join never returns.
        const CHILD: &str = "CHEVRON_WORKER_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "daemon::client::tests::embedded_daemon_releases_workers",
                    "--nocapture",
                ])
                .env(CHILD, "1");
            let result =
                crate::process::output(&mut command, Duration::from_secs(20), 64 * 1024).unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        assert!(names().is_empty());
        for _ in 0..4 {
            let daemon = spawn_daemon();
            let mut client = UnixStream::connect(paths::socket_path()).unwrap();
            drop(subscribe(&client, proto::SubscribeSpec::default(), TEST_TIMEOUT).unwrap());
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let active = names();
            for worker in [
                "chevrond-listener",
                "chevrond-state",
                "chevrond-conn",
                "chevrond-worktree-watches",
            ] {
                assert!(active.contains(&worker), "missing {worker} in {active:?}");
            }
            // A replaced socket path cannot be used to wake the old listener.
            std::fs::remove_file(daemon.dir.path().join("chevrond.sock")).unwrap();
            drop(daemon);
            assert_eq!(std::io::Read::read(&mut client, &mut [0]).unwrap(), 0);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !names().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "surviving workers: {:?}",
                    names()
                );
                std::thread::yield_now();
            }
        }
    }

    /// The peer check reads the uid of the listening process; another
    /// user's listener cannot be created unprivileged, so this pins the
    /// value compared against.
    #[test]
    fn peer_uid_names_the_listening_process_owner() {
        let (a, _b) = UnixStream::pair().unwrap();
        // SAFETY: geteuid() has no preconditions and cannot fail.
        assert_eq!(peer_uid(&a).unwrap(), unsafe { libc::geteuid() });
    }

    #[test]
    #[serial]
    fn try_query_reports_no_daemon_when_nothing_listens() {
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", dir.path()) };
        assert_eq!(try_query(dir.path()), Query::NoDaemon);
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn try_query_against_live_daemon_returns_repo_status() {
        let _daemon = spawn_daemon();
        let repo_tmp = TempDir::new().unwrap();
        crate::segments::testutil::init_repo(repo_tmp.path());
        let cwd = repo_tmp.path().canonicalize().unwrap();
        let status = try_query_patient(&cwd).expect("expected daemon to return status");
        assert!(!status.branch.is_empty());
        assert!(!status.repo_name.is_empty());
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn try_query_for_a_non_repo_path_is_a_miss_not_a_missing_daemon() {
        // The daemon answered: it is there, and must not be taken for
        // absent — that used to trigger a spawn attempt on every prompt
        // outside a repository.
        let _daemon = spawn_daemon();
        let other = TempDir::new().unwrap();
        let conn = UnixStream::connect(paths::socket_path()).unwrap();
        assert_eq!(query(&conn, other.path(), TEST_TIMEOUT), None);
        assert_ne!(try_query(other.path()), Query::NoDaemon);
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn try_version_returns_none_when_no_daemon() {
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", dir.path()) };
        assert!(try_version().is_none());
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn try_version_reports_daemon_versions() {
        // Against a live daemon, the VERSION query should report this
        // crate's CARGO_PKG_VERSION, the current proto, and the
        // current schema version. The CLI's print_version() uses the
        // same source of truth, so a clean upgrade-restart always
        // shows matching binaries.
        let _daemon = spawn_daemon();
        let v = try_version_patient().expect("expected a VERSION response");
        assert_eq!(v.binary, env!("CARGO_PKG_VERSION"));
        assert_eq!(v.build, env!("CHEVRON_BUILD_ID"));
        assert_eq!(v.proto, proto::PROTO_VERSION);
        // Schema is a string; just assert it parses as a positive
        // integer rather than hardcoding "2" (which would have to
        // be updated on every schema bump).
        let schema_n: u32 = v.schema.parse().expect("schema should be numeric");
        assert!(schema_n >= 1);
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn try_publish_event_returns_false_when_no_daemon() {
        let dir = TempDir::new().unwrap();
        unsafe { std::env::set_var("CHEVRON_SOCKET_DIR", dir.path()) };
        let req = proto::Request::CmdStart(proto::CmdStartEvent {
            id: "id-1".into(),
            session_id: "s".into(),
            hostname: "h".into(),
            cwd: dir.path().to_path_buf(),
            cmd: "ls".into(),
            started_at_ms: 1,
        });
        assert!(!try_publish_event(&req));
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    #[test]
    #[serial]
    fn try_publish_event_persists_cmd_start_and_end() {
        // End-to-end: publish a CmdStart + CmdEnd via the public client,
        // then open the on-disk DB and verify the row landed with the
        // correct completion fields. This is the integration that proves
        // the wire layer, the actor's SQLite path, and the lifecycle
        // helpers compose correctly.
        let daemon = spawn_daemon();

        let start = proto::CmdStartEvent {
            id: "test-cmd-1".to_string(),
            session_id: "test-sess".to_string(),
            hostname: "test-host".to_string(),
            cwd: std::path::PathBuf::from("/tmp/test"),
            cmd: "echo 'hi  there'".to_string(),
            started_at_ms: 100,
        };
        assert!(try_publish_event_patient(&proto::Request::CmdStart(
            start.clone()
        )));

        let end = proto::CmdEndEvent {
            id: "test-cmd-1".to_string(),
            finished_at_ms: 250,
            duration_ms: 150,
            exit_status: 0,
            output_bytes: None,
            output_truncated: None,
        };
        assert!(try_publish_event_patient(&proto::Request::CmdEnd(end)));

        // The listener ACKs lifecycle events as soon as they're queued
        // for the state actor — actual SQLite commit happens
        // asynchronously on the state thread. The earlier "flush by
        // STATUS request" barrier here was illusory: for a non-repo
        // path (the socket tempdir) handle_status short-circuits in the
        // LISTENER and never traverses the actor queue, so under a
        // loaded parallel run the row could still be in flight when we
        // read the DB directly (chevron-8q7). Poll with a deadline
        // instead of trusting a barrier; each query_row is its own WAL
        // read transaction, so a fresh snapshot is taken every retry.
        // finished_at IS NOT NULL also waits out the intermediate
        // CmdStart-only state (finished_at would read as NULL).
        let conn = rusqlite::Connection::open(daemon.dir.path().join("commands.db")).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let (cmd, finished_at, exit_status): (String, i64, i64) = loop {
            match conn.query_row(
                "SELECT cmd, finished_at, exit_status FROM commands \
                 WHERE id = ?1 AND finished_at IS NOT NULL",
                ["test-cmd-1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ) {
                Ok(row) => break row,
                Err(rusqlite::Error::QueryReturnedNoRows)
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("command row never landed: {e}"),
            }
        };
        assert_eq!(cmd, "echo 'hi  there'");
        assert_eq!(finished_at, 250);
        assert_eq!(exit_status, 0);

        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }

    /// **Load-bearing invariant**: the daemon must produce a `RepoStatus`
    /// byte-equal to what inline compute would produce for the same repo
    /// state. If this test ever fails, the daemon-fast-path and
    /// inline-fallback path have diverged — a user could see different
    /// prompts depending on whether the daemon happens to be running.
    #[test]
    #[serial]
    fn invariant_daemon_matches_inline() {
        let _daemon = spawn_daemon();

        // Build a repo with at least one of every signal we render:
        // an untracked file, a staged file, a modified-since-staged change.
        let repo_tmp = TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(repo_tmp.path());
        std::fs::write(repo_tmp.path().join("untracked.txt"), "x").unwrap();
        let staged_path = repo_tmp.path().join("staged.txt");
        std::fs::write(&staged_path, "v1").unwrap();
        {
            let mut idx = repo.index().unwrap();
            idx.add_path(std::path::Path::new("staged.txt")).unwrap();
            idx.write().unwrap();
        }

        let cwd = repo_tmp.path().canonicalize().unwrap();

        let daemon = try_query_patient(&cwd).expect("daemon should return a status");
        let mut inline_repo = git2::Repository::discover(&cwd).unwrap();
        let inline = RepoStatus::compute(&mut inline_repo);

        assert_eq!(
            daemon, inline,
            "daemon-served RepoStatus must equal inline-computed value"
        );
        unsafe { std::env::remove_var("CHEVRON_SOCKET_DIR") };
    }
}
