//! Per-connection handler logic for the chevrond daemon.
//!
//! Each accepted `UnixStream` is handed to [`handle_connection`] on a
//! freshly-spawned thread. The handler reads a `HELLO` exchange, then loops
//! reading requests until the client disconnects.
//!
//! Synchronous `STATUS` handlers compute on a cache miss. `PROMPT_STATUS`
//! asks the state actor for a snapshot and leaves the scan to a background
//! worker, coalescing concurrent requests for the same worktree.

#[cfg(test)]
use std::io::BufRead;
use std::io::{BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::client::RequestSocket;
use super::git_scan::{self, Discovery};
use crate::process::Deadline;

use super::proto::{self, EventPayload, Request, Response, v2::Notification};
use super::state::{
    HistoryWrite, Intake, LifecycleEvent, SUBSCRIBER_CHANNEL_CAP, StateMsg, Subscriber,
};
use crate::segments::git::RepoStatus;

/// Includes live subscriber relays and incomplete handshakes. Reject
/// excess sockets before spawning a thread or allocating a mailbox.
const MAX_CONNECTIONS: usize = 128;

/// Per-message timeout on each connection. Generous because clients are
/// usually local and fast — this is just a guard against a hung peer.
const CONN_TIMEOUT: Duration = Duration::from_secs(5);

/// Heartbeat cadence for subscriber-relay connections. The daemon
/// writes a `PING` line every `HEARTBEAT_INTERVAL` of idle time; the
/// write failure is what surfaces a dead subscriber to the daemon so
/// it can prune. 60s caps dead-subscriber cleanup latency without
/// generating significant wire traffic — one line per minute per
/// active subscriber.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_mins(1);

/// What the accept loop shares with the lifecycle layer: the wake
/// descriptor ends the loop, activity stamps feed the idle watchdog, and
/// the live relay count keeps the daemon up while shells hold subscriber
/// connections.
pub struct ServeHooks {
    pub shutting_down: Arc<AtomicBool>,
    /// Milliseconds since `started` at the last accepted connection.
    pub last_activity_ms: Arc<AtomicU64>,
    pub started: Instant,
    /// Live subscriber-relay connections (see [`RelayGuard`]).
    pub relay_count: Arc<AtomicUsize>,
    /// Read end of the lifecycle layer's shutdown pipe: [`serve_loop`]
    /// returns once it is readable. `None` for a loop nothing stops.
    pub wake: Option<OwnedFd>,
    /// Closed by the lifecycle layer before it stops the actor.
    pub intake: Arc<Intake>,
}

impl ServeHooks {
    /// Hooks wired to fresh state — for tests and embedders that don't
    /// use the lifecycle layer (the PTY suite's in-process fixture).
    #[must_use]
    pub fn detached() -> Self {
        Self {
            shutting_down: Arc::new(AtomicBool::new(false)),
            last_activity_ms: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            relay_count: Arc::new(AtomicUsize::new(0)),
            wake: None,
            intake: Arc::default(),
        }
    }
}

/// Counts a live relay connection for the idle watchdog; Drop-based so
/// a panicking handler can't leak a phantom subscriber that pins the
/// daemon alive forever.
struct RelayGuard<'a>(Arc<AtomicUsize>, &'a super::lifecycle::Cancellation);

impl<'a> RelayGuard<'a> {
    fn new(count: Arc<AtomicUsize>, cancel: &'a super::lifecycle::Cancellation) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count, cancel)
    }
}

impl Drop for RelayGuard<'_> {
    fn drop(&mut self) {
        self.1.cancel();
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Handle a single connection. Reads `HELLO`, then loops on `STATUS`/`QUIT`.
/// Returns silently on any error — the client will see the connection close
/// and fall back to inline compute.
///
/// Takes `conn` by value so the socket closes on return.
#[allow(clippy::needless_pass_by_value)] // The caller hands off socket ownership.
pub fn handle_connection(
    conn: UnixStream,
    state_tx: &Sender<StateMsg>,
    relay_count: &Arc<AtomicUsize>,
    intake: &Intake,
    can_shutdown: bool,
) {
    serve_connection(
        &conn,
        state_tx,
        relay_count,
        intake,
        can_shutdown,
        &super::lifecycle::Cancellation::default(),
    );
}

#[allow(clippy::too_many_lines)] // One arm per opcode keeps the protocol linear.
fn serve_connection(
    conn: &UnixStream,
    state_tx: &Sender<StateMsg>,
    relay_count: &Arc<AtomicUsize>,
    intake: &Intake,
    can_shutdown: bool,
    cancel: &super::lifecycle::Cancellation,
) {
    if super::client::peer_uid(conn).ok() != Some(crate::private_dir::effective_uid()) {
        return;
    }
    let mut reader = super::client::request_reader(conn, CONN_TIMEOUT, None);
    let mut line = String::new();

    // HELLO handshake.
    if read_request(&mut reader, &mut line, proto::REQUEST_LIMIT, CONN_TIMEOUT).is_err() {
        return;
    }
    match proto::decode_request(&line) {
        Ok(Request::Hello(v)) if v == proto::PROTO_VERSION => {
            if send_resp(conn, &Response::Hello(v)).is_err() {
                return;
            }
        }
        Ok(Request::Hello(proto::v2::VERSION)) => {
            return serve_json(
                conn,
                reader,
                state_tx,
                intake,
                can_shutdown,
                relay_count,
                cancel,
            );
        }
        Ok(Request::Hello(_)) => {
            let _ = send_resp(conn, &Response::Err(proto::UNSUPPORTED_VERSION.into()));
            return;
        }
        Ok(_) => {
            let _ = send_resp(conn, &Response::Err("expected HELLO".into()));
            return;
        }
        Err(_) => {
            let _ = send_resp(conn, &Response::Err("malformed HELLO".into()));
            return;
        }
    }

    // Request loop.
    loop {
        if read_request(&mut reader, &mut line, proto::REQUEST_LIMIT, CONN_TIMEOUT).is_err() {
            return;
        }
        let Ok(req) = proto::decode_request(&line) else {
            if send_resp(conn, &Response::Err("malformed request".into())).is_err() {
                return;
            }
            continue;
        };
        match req {
            Request::Quit => return,
            Request::Shutdown => {
                if can_shutdown {
                    let _ = send_resp(conn, &Response::Ack);
                    super::lifecycle::request_shutdown();
                } else {
                    let _ = send_resp(conn, &Response::Err("shutdown unavailable".into()));
                }
                return;
            }
            Request::Hello(_) => {
                if send_resp(conn, &Response::Err("HELLO already exchanged".into())).is_err() {
                    return;
                }
            }
            Request::Status(path) => {
                let resp = handle_status(&path, state_tx);
                if send_resp(conn, &resp).is_err() {
                    return;
                }
            }
            Request::PromptStatus(path) => {
                // Older clients give up shortly after the legacy wait.
                let resp = handle_prompt_status(&path, state_tx, super::LEGACY_PROMPT_WAIT, false);
                if send_resp(conn, &resp).is_err() {
                    return;
                }
            }
            Request::PromptStatusWait {
                path,
                wait,
                after_command,
            } => {
                let wait = wait.min(super::MAX_PROMPT_WAIT);
                let resp = handle_prompt_status(&path, state_tx, wait, after_command);
                if send_resp(conn, &resp).is_err() {
                    return;
                }
            }
            Request::CmdStart(event) => {
                let resp = lifecycle_ack(state_tx, intake, LifecycleEvent::Start(event));
                if send_resp(conn, &resp).is_err() {
                    return;
                }
            }
            Request::CmdEnd(event) => {
                let resp = lifecycle_ack(state_tx, intake, LifecycleEvent::End(event));
                if send_resp(conn, &resp).is_err() {
                    return;
                }
            }
            Request::Version => {
                let resp = Response::Version(proto::DaemonVersion {
                    binary: env!("CARGO_PKG_VERSION").to_string(),
                    proto: proto::PROTO_VERSION,
                    schema: crate::daemon::state::CURRENT_SCHEMA_VERSION.to_string(),
                    build: env!("CHEVRON_BUILD_ID").to_string(),
                });
                if send_resp(conn, &resp).is_err() {
                    return;
                }
            }
            Request::Subscribe(spec) => {
                match Registered::open(state_tx, spec) {
                    Ok(registered) => {
                        if send_resp(conn, &Response::Ack).is_ok() {
                            registered.relay(conn, relay_count, cancel, relay_loop);
                        }
                    }
                    Err(reason) => {
                        let _ = send_resp(conn, &Response::Err(reason.into()));
                    }
                }
                return;
            }
        }
    }
}

// Register before acknowledging, and own the mailbox until the reply is
// delivered. A failed write drops the registration just like a disconnect.
struct Registered {
    events: Receiver<EventPayload>,
    subscription: super::state::Subscription,
}

impl Registered {
    fn open(tx: &Sender<StateMsg>, spec: proto::SubscribeSpec) -> Result<Self, &'static str> {
        let (sender, events) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        let (reply, registered) = mpsc::channel();
        tx.send(StateMsg::Subscribe {
            subscriber: Subscriber {
                sender,
                cwd_filter: spec.cwd,
                shell_cwd: spec.shell_cwd,
            },
            watch_cwd: spec.watch_cwd,
            tx: tx.clone(),
            reply,
        })
        .map_err(|_| "state thread gone")?;
        let subscription = registered
            .recv_timeout(Duration::from_secs(1))
            .map_err(|_| "subscribe timed out")?;
        Ok(Self {
            events,
            subscription,
        })
    }

    fn relay(
        self,
        conn: &UnixStream,
        count: &Arc<AtomicUsize>,
        cancel: &super::lifecycle::Cancellation,
        run: fn(&Receiver<EventPayload>, &UnixStream, Duration),
    ) {
        let _ = conn.set_read_timeout(None);
        let _relay = RelayGuard::new(Arc::clone(count), cancel);
        // Closing the socket alone cannot wake a relay waiting on its mailbox.
        cancel.on_cancel(move || drop(self.subscription));
        run(&self.events, conn, HEARTBEAT_INTERVAL);
    }
}

// Keep the same reader across frames, including a pipelined v2 upgrade.
fn read_request(
    reader: &mut BufReader<RequestSocket<&UnixStream>>,
    line: &mut String,
    limit: u64,
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    reader.get_mut().set_deadline(deadline);
    proto::read_frame(reader, line, limit)?;
    if Instant::now() >= deadline {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

fn write_frame(conn: &UnixStream, bytes: &[u8]) -> std::io::Result<()> {
    RequestSocket::new(conn, CONN_TIMEOUT, Some(Instant::now() + CONN_TIMEOUT)).write_all(bytes)
}

fn serve_json(
    conn: &UnixStream,
    mut reader: BufReader<RequestSocket<&UnixStream>>,
    state_tx: &Sender<StateMsg>,
    intake: &Intake,
    can_shutdown: bool,
    relay_count: &Arc<AtomicUsize>,
    cancel: &super::lifecycle::Cancellation,
) {
    use proto::v2::{self, Answer, Call, Greeting, Reply};
    use std::os::unix::ffi::OsStrExt;
    let mut line = String::new();
    let mut hello = true;
    loop {
        if !hello && read_request(&mut reader, &mut line, v2::LIMIT, CONN_TIMEOUT).is_err() {
            return;
        }
        let start = Instant::now();
        let request_id = v2::new_id();
        let mut close = false;
        let mut shutdown = false;
        let mut registered = None;
        let commit = |id: String, event| {
            if lifecycle_ack(state_tx, intake, event) == Response::Ack {
                Answer::Ack { id: Some(id) }
            } else {
                Answer::error("unavailable")
            }
        };
        let (op, body) = if hello {
            hello = false;
            ("HELLO", Answer::Hello(Greeting::new(can_shutdown)))
        } else {
            match Call::parse(&line) {
                None => ("INVALID", Answer::error("malformed")),
                Some(Call::Unknown) => ("UNKNOWN", Answer::error("unsupported")),
                Some(Call::Version) => ("VERSION", Answer::Version(Greeting::new(can_shutdown))),
                Some(Call::Status { path }) => (
                    "STATUS",
                    Answer::status(handle_status(
                        Path::new(std::ffi::OsStr::from_bytes(&path)),
                        state_tx,
                    )),
                ),
                Some(Call::Prompt {
                    path,
                    wait_ms,
                    after_cmd,
                    end_us,
                }) => (
                    "PROMPT",
                    Answer::status(prompt_status_since(
                        Path::new(std::ffi::OsStr::from_bytes(&path)),
                        state_tx,
                        Duration::from_millis(wait_ms).min(super::MAX_PROMPT_WAIT),
                        after_cmd.then_some(end_us.unwrap_or_default()),
                    )),
                ),
                Some(Call::CmdStart(e)) => {
                    ("CMD_START", commit(e.id.clone(), LifecycleEvent::Start(e)))
                }
                Some(Call::CmdEnd(e)) => ("CMD_END", commit(e.id.clone(), LifecycleEvent::End(e))),
                Some(Call::Subscribe(spec)) => {
                    registered = Registered::open(state_tx, spec).ok();
                    close = true;
                    (
                        "SUBSCRIBE",
                        if registered.is_some() {
                            Answer::Subscribed
                        } else {
                            Answer::error("unavailable")
                        },
                    )
                }
                Some(Call::Quit) => {
                    close = true;
                    ("QUIT", Answer::Ack { id: None })
                }
                Some(Call::Shutdown) if can_shutdown => {
                    shutdown = true;
                    ("SHUTDOWN", Answer::Ack { id: None })
                }
                Some(Call::Shutdown) => ("SHUTDOWN", Answer::error("unsupported")),
            }
        };
        let sent = send_json_reply(conn, Reply { request_id, body }, op, start);
        if shutdown {
            super::lifecycle::request_shutdown();
        }
        if sent && let Some(registered) = registered {
            registered.relay(conn, relay_count, cancel, relay_json);
        }
        if !sent || shutdown || close {
            return;
        }
    }
}

fn send_json_reply(
    conn: &UnixStream,
    mut reply: proto::v2::Reply,
    op: &'static str,
    start: Instant,
) -> bool {
    use proto::v2::{self, Answer};
    let Some(mut encoded) = v2::encode(&reply).or_else(|| {
        reply.body = Answer::error("too_large");
        v2::encode(&reply)
    }) else {
        return false;
    };
    encoded.push('\n');
    let sent = write_frame(conn, encoded.as_bytes()).is_ok();
    let outcome = match &reply.body {
        _ if !sent => "write_failed",
        Answer::Err { code } => code,
        _ => "ok",
    };
    super::service_log::record(reply.request_id, op, outcome, start.elapsed());
    sent
}

/// Subscriber-relay loop. Owns the receiver end of a bounded mailbox
/// fed by the state actor's `broadcast`. Drains it to the socket as
/// `EVENT` lines; emits `PING` heartbeats every `heartbeat` of idle
/// time so a wedged peer surfaces via write failure. Returns on socket
/// write failure, peer EOF, or sender-disconnect (actor shutdown).
///
/// The loop wakes at least once a second (bounded by `heartbeat` for
/// tests that shrink it) to peek for peer EOF: a subscriber never
/// writes after SUBSCRIBE, so a closed shell is otherwise invisible
/// until the next heartbeat write fails — and the idle watchdog must
/// not count a dead shell as an attached subscriber for the rest of a
/// 60 s window.
pub fn relay_loop(rx: &Receiver<EventPayload>, conn: &UnixStream, heartbeat: Duration) {
    relay_frames(rx, conn, heartbeat, |frame| {
        send_resp(conn, &frame.into_response()).is_ok()
    });
}

fn relay_json(rx: &Receiver<EventPayload>, conn: &UnixStream, heartbeat: Duration) {
    relay_frames(rx, conn, heartbeat, |frame| {
        let Some(mut encoded) = proto::v2::encode(&frame) else {
            return false;
        };
        encoded.push('\n');
        write_frame(conn, encoded.as_bytes()).is_ok()
    });
}

fn relay_frames(
    rx: &Receiver<EventPayload>,
    conn: &UnixStream,
    heartbeat: Duration,
    send: impl Fn(Notification) -> bool,
) {
    let poll = heartbeat.min(Duration::from_secs(1));
    let mut last_ping = Instant::now();
    loop {
        match rx.recv_timeout(poll) {
            Ok(event) => {
                if !send(Notification::Event(event)) {
                    return;
                }
                last_ping = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {
                if peer_closed(conn) {
                    return;
                }
                if last_ping.elapsed() >= heartbeat {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
                    if !send(Notification::Ping { timestamp_ms: ts }) {
                        return;
                    }
                    last_ping = Instant::now();
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                // State actor pruned us (slow peer + Disconnected
                // detected on a prior broadcast attempt) or daemon is
                // shutting down. Either way: drain done, close.
                return;
            }
        }
    }
}

/// True when the peer end of `conn` is closed. A nonblocking `MSG_PEEK`
/// reads nothing destructively: 0 means EOF, -1/EAGAIN means alive with
/// no data.
fn peer_closed(conn: &UnixStream) -> bool {
    let mut byte = 0u8;
    // SAFETY: the fd is live for the lifetime of `conn`; a one-byte
    // buffer is a valid recv target; MSG_DONTWAIT guarantees no block.
    let n = unsafe {
        libc::recv(
            conn.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0
}

fn send_resp(conn: &UnixStream, resp: &Response) -> std::io::Result<()> {
    // Build the full line (including trailing newline) and write in one
    // syscall so a reader using `read_line` always sees a complete line.
    // Two separate `write_all` calls would leave the door open for a reader
    // to observe the response without the newline.
    let mut line = proto::encode_response(resp);
    line.push('\n');
    write_frame(conn, line.as_bytes())
}

/// Answer a prompt within `wait`. With `after_command`, a missed scan falls
/// back to the branch without counts instead of the cached counts.
pub(super) fn handle_prompt_status(
    cwd: &Path,
    state_tx: &Sender<StateMsg>,
    wait: Duration,
    after_command: bool,
) -> Response {
    prompt_status_since(cwd, state_tx, wait, after_command.then_some(0))
}

fn prompt_status_since(
    cwd: &Path,
    state_tx: &Sender<StateMsg>,
    wait: Duration,
    command_end_us: Option<u64>,
) -> Response {
    let asked = Instant::now();
    let deadline = asked + wait;
    // A zero scan wait still permits the cache lookup within the client's
    // transport allowance. The actor gets the original (expired) deadline
    // so it cannot register a scan waiter.
    let lookup_deadline = if wait.is_zero() {
        asked + super::client::QUERY_TIMEOUT
    } else {
        deadline
    };
    let budget = Deadline::until(lookup_deadline);
    let Discovery {
        workdir,
        git_dir,
        branch,
        stamp,
    } = match git_scan::discover(cwd, budget) {
        Ok(Some(found)) => found,
        Ok(None) => return Response::Status(None),
        // The client may already have a branch. A busy supervisor
        // cannot establish that the directory is outside a repository.
        Err(_) => return Response::Refreshing(None),
    };
    // Report a countless answer after a wait so the next install repaints
    // it. Without a wait the actor already counted it.
    let fell_back = |workdir: PathBuf, branch: RepoStatus, asked| {
        let _ = state_tx.send(StateMsg::PromptFellBack { workdir, asked });
        Response::Branch(branch)
    };
    let (reply, response) = mpsc::channel();
    let (snapshot_ready, snapshot) = mpsc::channel();
    if state_tx
        .send(StateMsg::GetPromptStatus {
            workdir: workdir.clone(),
            git_dir,
            branch: branch.branch.clone(),
            detached: branch.detached,
            stamp,
            command_end_us,
            reply,
            snapshot_ready,
            deadline,
            tx: state_tx.clone(),
        })
        .is_ok()
        && let Ok((status, wait_until)) =
            response.recv_timeout(lookup_deadline.saturating_duration_since(Instant::now()))
        && Instant::now() < lookup_deadline
    {
        // Wait for a scan covering this prompt, as long as the
        // worktree's scan history allows. An expired snapshot is only the
        // fallback if that scan misses.
        let cached = match status {
            Response::Refreshing(None) => None,
            Response::Recent(snapshot) => Some(snapshot),
            status => return status,
        };
        let Some(wait) = wait_until else {
            return cached.map_or(Response::Branch(branch), Response::Recent);
        };
        let until = wait.deadline.min(deadline);
        if let Ok(status) = snapshot.recv_timeout(until.saturating_duration_since(Instant::now()))
            && Instant::now() < until
            && status.branch == branch.branch
            && status.detached == branch.detached
        {
            return Response::Status(Some(status));
        }
        // A revoked branch is unsafe. Only retry with time still left.
        if wait.generation.strong_count() == 0 {
            let fresh = git_scan::discover(cwd, budget).ok().flatten();
            let _ = state_tx.send(StateMsg::PromptFellBack {
                workdir,
                asked: wait.cutoff,
            });
            return fresh.map_or(Response::Status(None), |repo| Response::Branch(repo.branch));
        }
        return cached.map_or_else(|| fell_back(workdir, branch, wait.cutoff), Response::Recent);
    }
    fell_back(workdir, branch, asked)
}

/// Schedule the initial worktree scan without holding up daemon startup.
pub(super) fn warm_worktree(cwd: &Path, state_tx: &Sender<StateMsg>) {
    let _ = handle_prompt_status(cwd, state_tx, Duration::ZERO, false);
}

/// Discover the repo at `cwd`, consult the cache, and compute on miss.
/// Returns the response to send back to the client.
#[must_use]
pub fn handle_status(cwd: &Path, state_tx: &Sender<StateMsg>) -> Response {
    let deadline = Deadline::after(git_scan::SCAN_TIMEOUT);
    let Some(Discovery {
        workdir,
        git_dir,
        branch,
        stamp,
    }) = git_scan::discover(cwd, deadline).ok().flatten()
    else {
        return Response::Status(None);
    };

    // Cache lookup.
    let (reply_tx, reply_rx) = mpsc::channel();
    let hit = state_tx
        .send(StateMsg::Get {
            workdir: workdir.clone(),
            git_dir: git_dir.clone(),
            stamp: stamp.clone(),
            reply: reply_tx,
        })
        .ok()
        .and_then(|()| {
            reply_rx
                .recv_timeout(deadline.remaining()?.min(Duration::from_millis(100)))
                .ok()
        })
        .flatten();
    if let Some(status) = hit
        && status.branch == branch.branch
        && status.detached == branch.detached
    {
        return Response::Status(Some(status));
    }

    // Miss: compute, store, return. Stamp the result with the compute's
    // START: a change landing mid-compute may not be reflected in it,
    // and the actor compares this against its invalidation times.
    let computed_at = Instant::now();
    let Some(status) = git_scan::standalone(&workdir, &git_dir, deadline) else {
        return Response::Branch(branch);
    };
    let _ = state_tx.send(StateMsg::Insert {
        workdir,
        git_dir,
        status: status.clone(),
        computed_at,
        stamp,
    });
    Response::Status(Some(status))
}

fn lifecycle_ack(state_tx: &Sender<StateMsg>, intake: &Intake, event: LifecycleEvent) -> Response {
    let (committed, result) = mpsc::channel();
    if !intake.send(
        state_tx,
        StateMsg::Lifecycle {
            event,
            committed: Some(committed),
        },
    ) {
        return Response::Err("shutting down".into());
    }
    if result.recv_timeout(CONN_TIMEOUT) == Ok(HistoryWrite::Committed) {
        Response::Ack
    } else {
        Response::Err("history commit failed or timed out".into())
    }
}

/// Accept loop. Blocks for the lifetime of the daemon, spawning a fresh
/// thread per connection. Returns when `hooks.wake` becomes readable or
/// polling fails.
///
/// The wake is a descriptor, not a connection to the socket: the path
/// may by then be unlinked, or name ANOTHER daemon's socket. Waking by
/// connecting to it reached that other daemon instead — and this one
/// stayed parked in `accept` for good, deaf to SIGTERM, its idle
/// watchdog already gone.
pub fn serve_loop(listener: &UnixListener, state_tx: &Sender<StateMsg>, hooks: &ServeHooks) {
    serve(
        listener,
        state_tx,
        hooks,
        hooks.wake.is_some(),
        MAX_CONNECTIONS,
    );
}

/// Run an embedded listener without installing process-wide signal handlers.
/// Closing its private pipe wakes poll even after the socket path is replaced.
///
/// # Errors
///
/// Returns an error if pipe creation or thread startup fails.
#[doc(hidden)]
pub fn spawn_embedded(
    listener: UnixListener,
    state_tx: Sender<StateMsg>,
) -> std::io::Result<super::lifecycle::Worker> {
    let (read, write) = {
        #[cfg(target_os = "macos")]
        let _guard = crate::process::spawn_lock();
        std::io::pipe()?
    };
    let mut hooks = ServeHooks::detached();
    hooks.wake = Some(read.into());
    super::lifecycle::Worker::spawn(
        "chevrond-listener",
        move || drop(write),
        move || serve(&listener, &state_tx, &hooks, false, MAX_CONNECTIONS),
    )
}

fn serve(
    listener: &UnixListener,
    state_tx: &Sender<StateMsg>,
    hooks: &ServeHooks,
    can_shutdown: bool,
    capacity: usize,
) {
    // Nonblocking, so a connection that went away between `poll` and
    // `accept` cannot park the loop out of the wake descriptor's reach.
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("chevrond: listener: {e}");
        return;
    }
    let mut connections = super::lifecycle::Jobs::default();
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        // A negative descriptor is skipped by poll(2).
        libc::pollfd {
            fd: hooks.wake.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `fds` is a live array of two pollfd for the duration
        // of the call; both descriptors outlive the loop.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("chevrond: poll: {e}");
            return;
        }
        if fds[1].revents != 0 || hooks.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept() {
            Ok((conn, _)) => {
                hooks.last_activity_ms.store(
                    u64::try_from(hooks.started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    Ordering::SeqCst,
                );
                // BSDs hand the listener's O_NONBLOCK to the accepted
                // socket; the handlers rely on blocking reads.
                if let Err(e) = conn.set_nonblocking(false) {
                    eprintln!("chevrond: accepted socket: {e}");
                    continue;
                }
                let tx = state_tx.clone();
                let relay_count = Arc::clone(&hooks.relay_count);
                let intake = Arc::clone(&hooks.intake);
                let spawn_result =
                    connections.spawn_bounded("chevrond-conn", capacity, move |cancel| {
                        let conn = cancel.attach(conn);
                        serve_connection(&conn, &tx, &relay_count, &intake, can_shutdown, cancel);
                    });
                if let Err(e) = spawn_result
                    && e.kind() != std::io::ErrorKind::WouldBlock
                {
                    eprintln!("chevrond: failed to spawn handler thread: {e}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                // Not fatal — but an error that persists (descriptor
                // exhaustion) leaves the listener readable, and the
                // loop would otherwise spin on it.
                eprintln!("chevrond: accept error: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::state;
    use std::time::Duration;

    /// Drive a `UnixStream` pair: spawn [`handle_connection`] on one end,
    /// return a `Client` view of the other for the test to talk to.
    fn spawn_handler() -> (Client, std::thread::JoinHandle<()>) {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let db = state::open_memory_db().unwrap();
        let (state_tx, state_join) = state::spawn(state::TTL, db).unwrap();
        let relay_count = Arc::new(AtomicUsize::new(0));
        let join = std::thread::spawn(move || {
            handle_connection(b, &state_tx, &relay_count, &Intake::default(), false);
            state_join.join().unwrap();
        });
        (Client::new(a), join)
    }

    /// Per-test client that owns the stream plus a persistent `BufReader`.
    /// Holding the reader across calls prevents the second response from
    /// being read as part of the first (`BufReader` pre-fills its buffer).
    struct Client {
        stream: UnixStream,
        reader: BufReader<UnixStream>,
    }

    impl Client {
        fn new(stream: UnixStream) -> Self {
            let reader = BufReader::new(stream.try_clone().unwrap());
            Self { stream, reader }
        }

        fn send(&self, line: &str) {
            let mut w = &self.stream;
            w.write_all(line.as_bytes()).unwrap();
            w.write_all(b"\n").unwrap();
        }

        fn recv(&mut self) -> String {
            let mut line = String::new();
            self.reader.read_line(&mut line).unwrap();
            line
        }

        fn close(self) {
            drop(self.reader);
            drop(self.stream);
        }
    }

    #[test]
    fn history_reply_waits_for_commit_and_reports_write_failure() {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let (tx, rx) = mpsc::channel();
        let join = std::thread::spawn(move || {
            handle_connection(
                b,
                &tx,
                &Arc::new(AtomicUsize::new(0)),
                &Intake::default(),
                false,
            );
        });
        let mut client = Client::new(a);
        client.send("HELLO 1");
        assert_eq!(client.recv(), "HELLO 1\n");
        let line = "CMD_START_DURABLE id=test session=s host=h cwd=/tmp started_at=1 cmd=ls";
        for outcome in [HistoryWrite::Rejected, HistoryWrite::Committed] {
            client.send(line);
            let msg = rx.recv_timeout(Duration::from_secs(1)).unwrap();
            let StateMsg::Lifecycle {
                committed: Some(reply),
                ..
            } = msg
            else {
                panic!("history event has no commit receipt");
            };
            client.stream.set_nonblocking(true).unwrap();
            let mut premature = String::new();
            let failed = client.reader.read_line(&mut premature).unwrap_err();
            assert_eq!(failed.kind(), std::io::ErrorKind::WouldBlock);
            client.stream.set_nonblocking(false).unwrap();
            reply.send(outcome).unwrap();
            let response = client.recv();
            assert_eq!(
                response.starts_with("ACK"),
                outcome == HistoryWrite::Committed,
                "{response}"
            );
        }
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn saturated_listener_refuses_then_recovers_and_joins() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, _rx) = mpsc::channel();
        let (read, write) = UnixStream::pair().unwrap();
        let mut hooks = ServeHooks::detached();
        hooks.wake = Some(read.into());
        let worker = super::super::lifecycle::Worker::spawn(
            "test-listener",
            move || drop(write),
            move || serve(&listener, &tx, &hooks, false, 1),
        )
        .unwrap();
        let connect = || {
            let stream = UnixStream::connect(&path).unwrap();
            // A saturated listener can close before setsockopt on macOS.
            super::super::bound_next_read(&stream, Duration::from_secs(2)).unwrap();
            stream
        };
        let mut held = Client::new(connect());
        held.send("HELLO 1");
        assert_eq!(held.recv(), "HELLO 1\n");
        for _ in 0..8 {
            assert_eq!(connect().read(&mut [0]).unwrap(), 0);
        }
        held.close();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut recovered = loop {
            let mut conn = connect();
            if conn.write_all(b"HELLO 1\n").is_ok() {
                let mut hello = [0; 8];
                if conn.read_exact(&mut hello).is_ok() {
                    assert_eq!(&hello, b"HELLO 1\n");
                    break conn;
                }
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        worker.join().unwrap();
        assert_eq!(recovered.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn slow_partial_request_cannot_renew_its_frame_deadline() {
        for limit in [proto::REQUEST_LIMIT, proto::v2::LIMIT] {
            let (conn, mut peer) = UnixStream::pair().unwrap();
            let timeout = Duration::from_millis(150);
            let mut reader = super::super::client::request_reader(&conn, timeout, None);
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    for _ in 0..60 {
                        if peer.write_all(b"x").is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let _ = peer.write_all(b"\n");
                });
                let error =
                    read_request(&mut reader, &mut String::new(), limit, timeout).unwrap_err();
                assert!(matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ));
                conn.shutdown(std::net::Shutdown::Both).unwrap();
            });
        }
    }

    #[test]
    fn handshake_round_trips() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO 1");
        let resp = client.recv();
        assert!(resp.starts_with("HELLO 1"), "got: {resp:?}");
        client.send("QUIT");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn unsupported_version_returns_err_and_closes() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO 999");
        let resp = client.recv();
        assert!(resp.starts_with("ERR "), "got: {resp:?}");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn missing_hello_first_returns_err_and_closes() {
        let (mut client, join) = spawn_handler();
        client.send("STATUS /tmp");
        let resp = client.recv();
        assert!(resp.starts_with("ERR "), "got: {resp:?}");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn malformed_hello_returns_err_and_closes() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO abc");
        let resp = client.recv();
        assert!(resp.starts_with("ERR "), "got: {resp:?}");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn status_on_non_repo_returns_none() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO 1");
        let _ = client.recv();
        let tmp = tempfile::TempDir::new().unwrap();
        client.send(&format!("STATUS {}", tmp.path().display()));
        let resp = client.recv();
        assert!(resp.starts_with("NONE"), "got: {resp:?}");
        client.send("QUIT");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn status_on_repo_returns_ok() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO 1");
        let _ = client.recv();
        let tmp = tempfile::TempDir::new().unwrap();
        crate::segments::testutil::init_repo(tmp.path());
        client.send(&format!("STATUS {}", tmp.path().display()));
        let resp = client.recv();
        assert!(resp.starts_with("OK "), "got: {resp:?}");
        // Parsing the response back should yield a valid RepoStatus.
        let parsed = proto::decode_response(&resp).unwrap();
        match parsed {
            Response::Status(Some(s)) => {
                assert!(!s.repo_name.is_empty());
                assert!(!s.branch.is_empty());
            }
            other => panic!("unexpected response: {other:?}"),
        }
        client.send("QUIT");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn prompt_status_uses_background_snapshot_when_ready() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO 1");
        assert_eq!(client.recv().trim(), "HELLO 1");
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let branch = RepoStatus::branch_only(&repo);
        std::fs::write(tmp.path().join("untracked"), "test").unwrap();
        let request = proto::encode_request(&Request::PromptStatus(tmp.path().to_path_buf()));

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            client.send(&request);
            match proto::decode_response(&client.recv()).unwrap() {
                Response::Status(Some(status)) | Response::Recent(status) => {
                    assert_eq!(status.branch, branch.branch);
                    assert_eq!(status.untracked, 1);
                    break;
                }
                Response::Branch(status) if status == branch => {
                    assert!(Instant::now() < deadline, "Git refresh did not finish");
                    std::thread::sleep(Duration::from_millis(5));
                }
                response => panic!("unexpected response: {response:?}"),
            }
        }
        client.send("QUIT");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn cold_prompt_uses_first_scan_or_falls_back_to_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let branch = RepoStatus::branch_only(&repo);
        let full = RepoStatus {
            untracked: 1,
            ..branch.clone()
        };

        for scan_ready in [true, false] {
            let (tx, rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let completed = full.clone();
            let actor = std::thread::spawn(move || {
                let StateMsg::GetPromptStatus {
                    reply,
                    snapshot_ready,
                    deadline,
                    ..
                } = rx.recv().unwrap()
                else {
                    panic!("expected a prompt request");
                };
                let generation = Arc::new(());
                let wait = state::PromptWait {
                    cutoff: Instant::now(),
                    deadline,
                    generation: Arc::downgrade(&generation),
                };
                let _ = reply.send((Response::Refreshing(None), Some(wait)));
                if scan_ready {
                    let _ = snapshot_ready.send(completed);
                }
                release_rx.recv().unwrap();
                drop(snapshot_ready);
                rx
            });
            let wait = if scan_ready {
                Duration::from_secs(1)
            } else {
                super::super::LEGACY_PROMPT_WAIT
            };
            let requested_at = Instant::now();
            let result = handle_prompt_status(tmp.path(), &tx, wait, false);
            release_tx.send(()).unwrap();
            let rx = actor.join().unwrap();
            // Only a prompt shown without counts after its wait owes a repaint.
            let reports: Vec<_> = rx.try_iter().collect();
            if scan_ready {
                assert_eq!(result, Response::Status(Some(full.clone())));
                assert!(reports.is_empty());
            } else {
                assert_eq!(result, Response::Branch(branch.clone()));
                assert!(requested_at.elapsed() >= wait);
                assert!(matches!(
                    reports.as_slice(),
                    [StateMsg::PromptFellBack { asked, .. }] if *asked <= requested_at + Duration::from_millis(50)
                ));
            }
        }
    }

    #[test]
    fn aged_prompt_waits_for_a_new_scan_or_falls_back_to_its_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let old = RepoStatus {
            ahead: 1,
            ..RepoStatus::branch_only(&repo)
        };
        let new = RepoStatus::branch_only(&repo);

        for scan_ready in [true, false] {
            let (tx, rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let (served, completed) = (old.clone(), new.clone());
            let actor = std::thread::spawn(move || {
                let StateMsg::GetPromptStatus {
                    reply,
                    snapshot_ready,
                    deadline,
                    ..
                } = rx.recv().unwrap()
                else {
                    panic!("expected a prompt request");
                };
                let generation = Arc::new(());
                let wait = state::PromptWait {
                    cutoff: Instant::now(),
                    deadline,
                    generation: Arc::downgrade(&generation),
                };
                let _ = reply.send((Response::Recent(served), Some(wait)));
                if scan_ready {
                    let _ = snapshot_ready.send(completed);
                }
                release_rx.recv().unwrap();
                drop(snapshot_ready);
                rx
            });
            let wait = if scan_ready {
                Duration::from_secs(1)
            } else {
                super::super::LEGACY_PROMPT_WAIT
            };
            let requested_at = Instant::now();
            let result = handle_prompt_status(tmp.path(), &tx, wait, false);
            release_tx.send(()).unwrap();
            let rx = actor.join().unwrap();
            // A fallback with counts owes no repaint.
            assert_eq!(rx.try_iter().count(), 0);
            if scan_ready {
                assert_eq!(result, Response::Status(Some(new.clone())));
            } else {
                assert_eq!(result, Response::Recent(old.clone()));
                assert!(requested_at.elapsed() >= wait);
            }
        }
    }

    /// After `git push`, the next prompt must not show the pushed commits as
    /// still ahead. The cached counts predate the push, whether or not the
    /// metadata watcher has reported the ref update yet. This worktree scans
    /// quickly, so the prompt waits for the new counts.
    #[test]
    fn prompt_after_push_does_not_show_pushed_commits_as_ahead() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let base = repo.head().unwrap().target().unwrap();
        let (upstream, pushed) = crate::segments::testutil::one_ahead_of_upstream(&repo);

        for watch in [false, true] {
            crate::segments::testutil::push_to(&repo, &upstream, base);
            let db = state::open_memory_db().unwrap();
            let (tx, join) = if watch {
                state::spawn(state::TTL, db).unwrap()
            } else {
                state::spawn_no_watcher(state::TTL, db).unwrap()
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match handle_prompt_status(tmp.path(), &tx, Duration::from_secs(1), false) {
                    Response::Status(Some(status)) | Response::Recent(status)
                        if status.ahead == 1 =>
                    {
                        break;
                    }
                    response => {
                        assert!(Instant::now() < deadline, "no warm snapshot: {response:?}");
                    }
                }
            }
            // The snapshot outlives the cache TTL, as between two prompts,
            // and the next prompt follows the push before the watcher can
            // report it.
            std::thread::sleep(state::TTL + Duration::from_millis(50));
            crate::segments::testutil::push_to(&repo, &upstream, pushed);
            match handle_prompt_status(tmp.path(), &tx, Duration::from_secs(1), false) {
                Response::Status(Some(status)) => {
                    assert_eq!(
                        status.ahead, 0,
                        "watch={watch}: pushed commit shown as ahead"
                    );
                }
                response => panic!("watch={watch}: expected a current status: {response:?}"),
            }
            join.join().unwrap();
        }
    }

    #[test]
    fn queued_prompt_can_return_branch_before_the_actor_reads_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let (tx, rx) = mpsc::channel();
        let wait = Duration::from_millis(20);
        let start = Instant::now();
        assert_eq!(
            handle_prompt_status(tmp.path(), &tx, wait, false),
            Response::Branch(RepoStatus::branch_only(&repo))
        );
        assert!(start.elapsed() >= wait);
        let StateMsg::GetPromptStatus {
            reply, deadline, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected the request to remain queued for background warming");
        };
        assert!(Instant::now() >= deadline);
        assert!(reply.send((Response::Refreshing(None), None)).is_err());
    }

    #[test]
    fn startup_queues_the_git_worktree_without_waiting() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let (tx, rx) = mpsc::channel();
        warm_worktree(tmp.path(), &tx);
        let StateMsg::GetPromptStatus {
            workdir, branch, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("expected a queued worktree scan");
        };
        assert_eq!(workdir, tmp.path().canonicalize().unwrap());
        assert_eq!(branch, RepoStatus::branch_only(&repo).branch);
    }

    #[test]
    fn second_status_hits_cache() {
        // After the first STATUS computes and caches, the second STATUS for
        // the same workdir should be served from cache. We can't easily
        // observe "did we touch libgit2" from outside, but we can verify the
        // response is identical byte-for-byte.
        let (mut client, join) = spawn_handler();
        client.send("HELLO 1");
        let _ = client.recv();
        let tmp = tempfile::TempDir::new().unwrap();
        crate::segments::testutil::init_repo(tmp.path());
        let path_arg = format!("STATUS {}", tmp.path().display());
        client.send(&path_arg);
        let first = client.recv();
        client.send(&path_arg);
        let second = client.recv();
        assert_eq!(first, second);
        client.send("QUIT");
        client.close();
        join.join().unwrap();
    }

    #[test]
    fn malformed_request_after_hello_returns_err_and_continues() {
        let (mut client, join) = spawn_handler();
        client.send("HELLO 1");
        let _ = client.recv();
        client.send("FOOBAR garbage");
        let err = client.recv();
        assert!(err.starts_with("ERR "), "got: {err:?}");
        // Connection should still be usable for a follow-up request.
        let tmp = tempfile::TempDir::new().unwrap();
        client.send(&format!("STATUS {}", tmp.path().display()));
        let resp = client.recv();
        assert!(resp.starts_with("NONE"), "got: {resp:?}");
        client.send("QUIT");
        client.close();
        join.join().unwrap();
    }
}
