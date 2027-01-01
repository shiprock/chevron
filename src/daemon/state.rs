//! State actor — owns the per-workdir `RepoStatus` cache and
//! filesystem watchers for Git metadata and cached worktrees.
//!
//! Single thread, message-driven via `std::sync::mpsc`. The state thread
//! never scans Git. Synchronous status handlers fill their own cache misses.
//! Interactive requests can use the previous snapshot while disposable
//! subprocesses refresh it. Supervisors report a result only after reaping
//! their child, so a timed-out subprocess cannot publish into a reused slot.
//!
//! ## Phase 2: FS-watch invalidation
//!
//! Git directory watches route private metadata to one worktree and shared
//! refs to every cached linked worktree. A separate thread manages bounded,
//! worktree watches. Native path and instance limits determine the cache
//! capacity. LRU eviction reclaims slots for new repositories.

use crate::process::{Deadline, Supervisor};
use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use notify::{RecursiveMode, Watcher};
use rusqlite::{Connection, OpenFlags};

use super::lifecycle::{Cancellation, Jobs, Worker};
use super::proto::{CmdEndEvent, CmdStartEvent, EventPayload, Response};
use super::watch_limits::{
    Coverage, Enrollment, Lease, Limits, Side, local_filesystem, metadata_plan,
};
use super::worktree_watch::WorktreeWatches;
use super::{git_scan, paths};
use crate::segments::git::RepoStatus;

/// Cache freshness window for changes that arrive without watcher events.
pub const TTL: Duration = Duration::from_millis(100);

// Bound the number of concurrent Git scans and cold callers per worktree.
const MAX_REFRESHES: usize = 4;
const MAX_COLD_WAITERS: usize = 16;
const MAX_STALE_AGE: Duration = Duration::from_secs(30);
/// Least time a prompt waits for a scan that its worktree's history says
/// will land within the caller's limit.
const PROMPT_WAIT_FLOOR: Duration = Duration::from_millis(100);
/// Scans remembered per worktree to estimate the next one.
const SCAN_HISTORY_LEN: usize = 8;

/// Bound pending foreground requests independently of kernel capacity.
/// Also used for the logical cache when native watches are disabled.
pub const MAX_WATCHES: usize = 64;

/// Minimum interval between `git` broadcasts for the same workdir.
///
/// A broadcast wakes every subscribed shell, and each wake-up costs a
/// `zle -F` callback plus (for shells in that repo) a re-render. Without
/// a floor, one churning gitdir pins every live shell on the machine at
/// 100% CPU; see [`is_transient_gitdir_path`] for how that churn arises.
/// Invalidation stays immediate; only the notification is paced, and a
/// suppressed event is remembered and flushed (see `pending_broadcasts`)
/// rather than dropped, so no state change goes unannounced.
pub const BROADCAST_MIN_INTERVAL: Duration = Duration::from_millis(100);

/// Paths relative to a gitdir whose churn describes no prompt-visible state
/// change, and which therefore must neither invalidate the cache nor
/// wake subscribers.
///
/// - `fsmonitor--daemon/`: in a repo with `core.fsmonitor` set, EVERY
///   `git` invocation creates and deletes a cookie file here to
///   handshake with `git fsmonitor--daemon`. It never settles: a repo
///   with the setting churns on every `git status` forever, whereas a
///   repo without it goes quiet after the first. Because the gitdir is
///   watched recursively, that handshake landed inside the watched set
///   and turned any external `git status` poller (an editor's git
///   integration, say) into an unbounded prompt-refresh storm.
/// - `*.lock`: index/ref lockfiles are created and renamed away by
///   every write. The rename onto the real path fires its own event, so
///   the lock itself carries no information.
fn is_transient_gitdir_path(path: &Path) -> bool {
    if path
        .components()
        .any(|c| c.as_os_str() == "fsmonitor--daemon")
    {
        return true;
    }
    path.extension().is_some_and(|e| e == "lock")
}

struct CacheEntry {
    git_dir: PathBuf,
    status: RepoStatus,
    computed_at: Instant,
    /// Git metadata as of the start of the scan.
    stamp: MetadataStamp,
}

/// Durations of a worktree's recent scans, installed or not, for one Git
/// directory. A scan that failed or timed out counts with its elapsed time.
#[derive(Debug, Default)]
struct ScanHistory {
    git_dir: PathBuf,
    samples: [Duration; SCAN_HISTORY_LEN],
    len: usize,
    next: usize,
}

impl ScanHistory {
    fn record(&mut self, git_dir: &Path, elapsed: Duration) {
        if self.git_dir != git_dir {
            *self = Self {
                git_dir: git_dir.to_path_buf(),
                ..Self::default()
            };
        }
        self.samples[self.next] = elapsed;
        self.next = (self.next + 1) % SCAN_HISTORY_LEN;
        self.len = (self.len + 1).min(SCAN_HISTORY_LEN);
    }

    /// The expected duration of the next scan: the second slowest of the
    /// recent scans, so one cold or loaded scan does not decide, or the
    /// slowest while there are too few to discount one.
    fn estimate(&self, git_dir: &Path) -> Option<Duration> {
        if self.len == 0 || self.git_dir != git_dir {
            return None;
        }
        let mut samples = self.samples;
        let samples = &mut samples[..self.len];
        samples.sort_unstable();
        let rank = if samples.len() >= 4 { 2 } else { 1 };
        Some(samples[samples.len() - rank])
    }
}

/// A tie cannot establish that a scan began after an invalidation or eviction.
fn scan_after<T: Copy + Ord>(started: T, cutoff: Option<T>) -> bool {
    cutoff.is_none_or(|at| started > at)
}

/// Completions may arrive out of order. Equal scan start times can replace
/// each other, but a completion must never move the actor's watch.
fn can_install_scan<T: Copy + Ord>(
    started: T,
    invalidated: Option<T>,
    cached: Option<T>,
    git_dir_changed: bool,
) -> bool {
    !git_dir_changed && scan_after(started, invalidated) && cached.is_none_or(|at| started >= at)
}

// The dispatch cutoff must still revoke every cached result and
// preserve any independent invalidation, including a working-tree edit.
fn can_recheck<T: Copy + Ord>(dispatch: T, invalidated: Option<T>, cached: Option<T>) -> bool {
    invalidated.max(cached).is_none_or(|at| at <= dispatch)
}

fn unix_us() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
}

/// Bracket the wall sample so scheduling delays can only make reuse harder.
struct ScanStart {
    // Set by the actor for each potentially delayed Git notification.
    // Only the worker can clear it, before checking the metadata again.
    recheck: Arc<AtomicBool>,
    before: Instant,
    wall_us: u128,
    dispatched: Instant,
}

impl ScanStart {
    fn now() -> Self {
        Self {
            recheck: Arc::default(),
            before: Instant::now(),
            wall_us: unix_us(),
            dispatched: Instant::now(),
        }
    }

    fn follows(&self, end_us: u64) -> bool {
        let now_us = unix_us();
        command_before_dispatch(
            end_us.into(),
            self.wall_us,
            now_us,
            self.before.elapsed().as_micros(),
        )
    }
}

/// Both wall samples must place the command before dispatch. Allow 1 ms
/// for clock precision and skew. A backwards step across the command can
/// fool the first comparison, but then the monotonic interval is too long.
fn command_before_dispatch(end: u128, dispatch: u128, now: u128, elapsed: u128) -> bool {
    let age = now.saturating_sub(end);
    dispatch.saturating_sub(end) > 1_000
        && age <= TTL.as_micros()
        && age.saturating_sub(elapsed) > 1_000
}

/// Delayed prompts must never roll back a newer command or watcher event.
fn advance_barrier<T: Ord + Copy>(previous: Option<T>, at: T) -> T {
    previous.map_or(at, |last| last.max(at))
}

/// An installed scan already passed the worktree's invalidation barrier.
/// For an earlier start, require the command caller's metadata as well.
fn covers_prompt<T: Ord + Copy, S: Eq>(
    started: T,
    requested: T,
    stamp: &S,
    join_stamp: Option<&S>,
) -> bool {
    started >= requested || join_stamp == Some(stamp)
}

/// A usable running scan only costs its remaining time. Otherwise budget
/// for a complete scan after the current one.
/// Without history, give the first scan the entire remaining budget.
fn scan_wait_budget(
    limit: Duration,
    estimate: Option<Duration>,
    running: Option<(Duration, bool)>,
    needs_counts: bool,
) -> Option<Duration> {
    if limit.is_zero() {
        return None;
    }
    let Some(estimate) = estimate else {
        return Some(limit);
    };
    let expected = running.map_or(estimate, |(elapsed, reusable)| {
        let remaining = estimate.saturating_sub(elapsed);
        if reusable {
            remaining
        } else {
            estimate + remaining
        }
    });
    if expected > limit {
        return None;
    }
    // Only shorten the wait when there are counts to fall back to.
    if needs_counts {
        return Some(limit);
    }
    Some((expected * 3 / 2).clamp(PROMPT_WAIT_FLOOR.min(limit), limit))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileStamp {
    modified: (i64, i64),
    inode: u64,
    changed: (i64, i64),
}

/// Modification times, change times and inodes of the Git metadata that prompt counts
/// derive from: HEAD, the index, operation markers, config, packed-refs, the
/// stash, and the directories holding the branch ref and its upstream ref.
/// Git replaces each by renaming a lock file into place, which changes the
/// inode and the directory's mtime. A request compares its stamp with the
/// cached scan's to catch a change, such as the remote ref a push updates,
/// before the watcher reports it. Lock files that are created and deleted
/// without an update, such as by another tool's `git status`, are not stamped.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MetadataStamp {
    // Raw Unix paths preserve non-UTF-8 worktrees on the private scanner socket.
    common: Vec<u8>,
    files: Vec<Option<FileStamp>>,
    // In-place ref writes preserve the ref directory's mtime and inode.
    head_oid: Option<Vec<u8>>,
    upstream_oid: Option<Vec<u8>>,
    // Included config can change these without touching .git/config.
    upstream: Option<Vec<u8>>,
    file_mode: bool,
    excludes: Option<Vec<u8>>,
}

pub(super) fn excludes_file(repo: &git2::Repository) -> Option<PathBuf> {
    match repo.config().ok()?.get_path("core.excludesFile") {
        Ok(path) => Some(repo.workdir()?.join(path)),
        // Keep the path even before creation so the first rules invalidate
        // the snapshot and the live watcher can follow atomic replacements.
        Err(e) if e.code() == git2::ErrorCode::NotFound => {
            Some(crate::config::config_home()?.join("git/ignore"))
        }
        Err(_) => None,
    }
}

/// Files in a worktree's own Git directory that `RepoStatus` reads.
const PRIVATE_METADATA: [&str; 9] = [
    "HEAD",
    "index",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];
/// Files in the shared Git directory that `RepoStatus` reads.
const SHARED_METADATA: [&str; 5] = [
    "config",
    "packed-refs",
    "refs/stash",
    "logs/refs/stash",
    "info/exclude",
];

impl MetadataStamp {
    fn common_dir<'a>(&'a self, git_dir: &'a Path) -> &'a Path {
        use std::os::unix::ffi::OsStrExt;
        if self.common.is_empty() {
            git_dir
        } else {
            Path::new(std::ffi::OsStr::from_bytes(&self.common))
        }
    }

    pub(super) fn of(repo: &git2::Repository) -> Self {
        use std::os::unix::fs::MetadataExt;
        let (private, common) = (repo.path(), repo.commondir());
        // A fixed order, so stamps of one repository compare however its
        // paths are spelled.
        let mut paths: Vec<PathBuf> = PRIVATE_METADATA
            .iter()
            .map(|name| private.join(name))
            .chain(SHARED_METADATA.iter().map(|name| common.join(name)))
            .collect();
        let mut upstream = None;
        if let Ok(head) = repo.find_reference("HEAD")
            && let Ok(Some(branch)) = head.symbolic_target()
        {
            use std::os::unix::ffi::OsStrExt;
            upstream = repo
                .branch_upstream_name(branch)
                .ok()
                .map(|buf| PathBuf::from(std::ffi::OsStr::from_bytes(&buf)));
            for name in std::iter::once(Path::new(branch)).chain(upstream.as_deref()) {
                paths.extend(name.parent().map(|dir| common.join(dir)));
                // An in-place write and reversal can restore the OID
                // without touching the parent directory.
                paths.push(common.join(name));
            }
        }
        // libgit2 tracks executable bits by default.
        let file_mode = repo
            .config()
            .and_then(|c| c.get_bool("core.filemode"))
            .unwrap_or(true);
        let excludes = excludes_file(repo);
        let files = paths
            .iter()
            .chain(&excludes)
            .map(|path| {
                let meta = std::fs::metadata(path).ok()?;
                Some(FileStamp {
                    modified: (meta.mtime(), meta.mtime_nsec()),
                    inode: meta.ino(),
                    changed: (meta.ctime(), meta.ctime_nsec()),
                })
            })
            .collect();
        Self {
            common: common
                .canonicalize()
                .as_deref()
                .unwrap_or(common)
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
            files,
            head_oid: repo
                .refname_to_id("HEAD")
                .ok()
                .map(|id| id.as_bytes().to_vec()),
            upstream_oid: upstream
                .as_deref()
                .and_then(Path::to_str)
                .and_then(|name| repo.refname_to_id(name).ok())
                .map(|id| id.as_bytes().to_vec()),
            upstream: upstream.map(|path| path.into_os_string().into_encoded_bytes()),
            file_mode,
            excludes: excludes.map(|path| path.into_os_string().into_encoded_bytes()),
        }
    }

    /// The stamp of the repository at `workdir`, or an empty stamp that
    /// matches no request when the repository cannot be opened.
    pub(super) fn at(workdir: &Path, git_dir: &Path) -> Self {
        git2::Repository::open(workdir)
            .ok()
            .filter(|repo| repo.path() == git_dir)
            .map(|repo| Self::of(&repo))
            .unwrap_or_default()
    }
}

/// Discovery hints from the startup helper. The normal scanner validates
/// the current repository identity again before installing any counts.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct WarmRepo {
    pub(super) workdir: PathBuf,
    pub(super) git_dir: PathBuf,
    pub(super) common_dir: PathBuf,
}

struct GitRefresh {
    common_dir: PathBuf,
    workdir: PathBuf,
    git_dir: PathBuf,
    tx: Sender<StateMsg>,
}

// Created inside the admitted job, before any child or scan. Unwinding
// drops those resources first, then reports failure to release the slot.
struct RefreshCompletion {
    workdir: PathBuf,
    git_dir: PathBuf,
    computed_at: Instant,
    tx: Sender<StateMsg>,
    result: Option<(MetadataStamp, Option<RepoStatus>)>,
}

impl Drop for RefreshCompletion {
    fn drop(&mut self) {
        let (stamp, status) = self.result.take().unwrap_or_default();
        let _ = self.tx.send(StateMsg::PromptRefreshDone {
            workdir: std::mem::take(&mut self.workdir),
            git_dir: std::mem::take(&mut self.git_dir),
            computed_at: self.computed_at,
            stamp,
            status,
            tx: self.tx.clone(),
        });
    }
}

#[cfg(test)]
type AfterScan = Arc<dyn Fn(&Path, &Cancellation) + Send + Sync>;

type GitScan =
    Arc<dyn Fn(&Path, &Path, &Cancellation, Deadline) -> Option<RepoStatus> + Send + Sync>;

/// A running scan may cover the command but predate metadata observed by
/// the caller. Only a matching stamp permits that caller to join it.
struct ColdWaiter {
    deadline: Instant,
    requested: Instant,
    join_stamp: Option<MetadataStamp>,
    reply: Sender<RepoStatus>,
}

fn cache_is_fresh(age: Duration, ttl: Duration, invalidated: bool) -> bool {
    age < ttl && !invalidated
}

fn snapshot_revoked<T: Copy + Ord>(started: T, metadata: Option<T>, command: Option<T>) -> bool {
    !scan_after(started, metadata) || !scan_after(started, command)
}

/// A working-tree edit forces a refresh but permits a bounded fallback.
/// Only look up metadata and command barriers when a fallback is possible.
fn cached_prompt(
    status: &RepoStatus,
    age: Duration,
    ttl: Duration,
    invalidated: bool,
    covered: bool,
    revoked: impl FnOnce() -> bool,
) -> Response {
    if cache_is_fresh(age, ttl, invalidated) {
        Response::Status(Some(status.clone()))
    } else if (age < MAX_STALE_AGE || (covered && !invalidated)) && !revoked() {
        Response::Recent(status.clone())
    } else {
        Response::Refreshing(None)
    }
}

/// Per-subscriber bounded mailbox depth. Slow subscribers (their
/// relay thread blocked on socket write because the peer's read end
/// is wedged) shed events past this cap rather than growing daemon
/// memory unboundedly. 32 is generous for the prompt-refresh use
/// case — bursts of FS events from `git rebase` etc. coalesce in
/// the broadcaster's mind anyway, and a single redraw catches up.
pub const SUBSCRIBER_CHANNEL_CAP: usize = 32;

/// Per-subscriber registration. `sender` is the actor's end of a
/// bounded channel; the listener-side relay thread owns the receiver
/// and writes each message to the socket. `cwd_filter` narrows
/// broadcasts to an exact cwd; `shell_cwd` instead uses ancestor matching.
/// With neither filter, all events match. The id is opaque, just for
/// debugging logs and the actor's bookkeeping.
pub struct Subscriber {
    pub sender: SyncSender<EventPayload>,
    pub cwd_filter: Option<PathBuf>,
    pub shell_cwd: Option<PathBuf>,
}

/// Owns an actor registration even while the reply is still in the
/// channel. A listener can time out just before a successful send.
#[must_use = "dropping the subscription removes the mailbox and worktree watch"]
pub struct Subscription {
    id: u64,
    tx: Sender<StateMsg>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.tx.send(StateMsg::Unsubscribe(self.id));
    }
}

/// The watch owns the only strong reference. A waiting listener can
/// detect an invalidation without a second trip through the actor queue.
pub struct PromptWait {
    pub cutoff: Instant,
    pub deadline: Instant,
    pub generation: std::sync::Weak<()>,
}

/// Aggregate counts only. No repository names or history leave the actor.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CacheStats {
    pub cached_worktrees: usize,
    pub covered_worktrees: usize,
    pub missing_ignore_parents: usize,
    pub cache_capacity: usize,
    pub worktree_watch_capacity: usize,
    pub aged_offered: u64,
    pub aged_uncovered: u64,
    pub aged_late: u64,
    pub branch_uncovered: u64,
    pub branch_late: u64,
}

#[derive(Default)]
struct CoverageMiss {
    lookups: u64,
    // Only the listener knows whether a scan beat its deadline.
    branches: Arc<AtomicU64>,
}

pub struct PromptReply {
    pub status: Response,
    pub wait: Option<PromptWait>,
    pub branch_counter: Option<Arc<AtomicU64>>,
}

pub enum StateMsg {
    Stats(Sender<CacheStats>),
    /// A single ranked startup batch. It has no place in the prompt FIFO.
    Prewarm(Vec<WarmRepo>),
    /// Look up a fresh entry. `reply` receives `Some(status)` only when the
    /// entry exists and is within `ttl`; `None` for miss or stale.
    Get {
        workdir: PathBuf,
        git_dir: PathBuf,
        stamp: MetadataStamp,
        reply: Sender<Option<RepoStatus>>,
    },
    /// A prompt that waited for a scan was shown without counts.
    PromptFellBack {
        workdir: PathBuf,
        /// The caller’s cutoff. A scan started since then has the counts
        /// the prompt lacked.
        asked: Instant,
    },
    GetPromptStatus {
        workdir: PathBuf,
        git_dir: PathBuf,
        branch: String,
        detached: bool,
        stamp: MetadataStamp,
        /// None for an empty Enter, zero for a command without a timestamp.
        command_end_us: Option<u64>,
        /// The answer, and until when the caller may wait on
        /// `snapshot_ready` for an eligible scan.
        reply: Sender<PromptReply>,
        snapshot_ready: Sender<RepoStatus>,
        /// The latest the caller accepts an answer.
        deadline: Instant,
        tx: Sender<StateMsg>,
    },
    PromptRefreshDone {
        workdir: PathBuf,
        git_dir: PathBuf,
        computed_at: Instant,
        stamp: MetadataStamp,
        status: Option<RepoStatus>,
        tx: Sender<StateMsg>,
    },
    /// Store a freshly-computed status and (idempotently) register a
    /// filesystem watch on the repo's gitdir. `computed_at` is when the
    /// compute STARTED: the status reflects the repo no later than
    /// that, and the actor drops it if an invalidation came after.
    Insert {
        workdir: PathBuf,
        git_dir: PathBuf,
        status: RepoStatus,
        computed_at: Instant,
        stamp: MetadataStamp,
    },
    /// Paths changed inside watched Git metadata. The actor routes shared
    /// changes to each worktree that uses them.
    FsEvent(Vec<PathBuf>),
    /// The backend reported omitted paths, so all metadata may be stale.
    FsRescan,
    WorktreeChanged(PathBuf),
    /// Drain the native Git metadata batch.
    MetadataReady,
    /// Drain the worktree roots with edits.
    WorktreesReady,
    /// Resolution can finish after a new subscriber has joined.
    CommandReady {
        payload: EventPayload,
        before: u64,
    },
    /// Persist a lifecycle event and optionally notify its producer after commit.
    Lifecycle {
        event: LifecycleEvent,
        committed: Option<Sender<HistoryWrite>>,
    },
    /// Register a Phase 3 subscriber. The actor adds it to the
    /// broadcast list and transfers its registration on `reply` so
    /// the listener can ACK back to the client only after the
    /// registration is durable (no events lost between ACK and
    /// register).
    Subscribe {
        subscriber: Subscriber,
        watch_cwd: Option<PathBuf>,
        reply: Sender<Subscription>,
        tx: Sender<StateMsg>,
    },
    /// Remove a subscription when its relay exits, even if no matching
    /// event ever arrives again to trigger lazy pruning.
    Unsubscribe(u64),
    /// Stop the actor. Mainly for tests; production exits via signal.
    Shutdown,
}

pub enum LifecycleEvent {
    Start(CmdStartEvent),
    End(CmdEndEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryWrite {
    Committed,
    Rejected,
    Unavailable,
}

impl From<LifecycleEvent> for StateMsg {
    fn from(event: LifecycleEvent) -> Self {
        Self::Lifecycle {
            event,
            committed: None,
        }
    }
}

/// Internal state owned by the actor loop.
struct State {
    aged_offered: u64,
    uncovered: CoverageMiss,
    late: CoverageMiss,
    cache: HashMap<PathBuf, CacheEntry>,
    refreshing: HashSet<PathBuf>,
    refresh_queue: VecDeque<GitRefresh>,
    startup: VecDeque<WarmRepo>,
    /// One entry for each queued or running worktree, including warm refreshes
    /// without a cold caller. This also deduplicates requests in constant time.
    refresh_waiters: HashMap<PathBuf, Vec<ColdWaiter>>,
    scan: GitScan,
    #[cfg(test)]
    after_scan: Option<AfterScan>,
    /// Git metadata watch registration, keyed by worktree.
    watch_limit: usize,
    watches: HashMap<PathBuf, GitWatch>,
    worktree_watches: Option<WorktreeWatches>,
    /// `workdir → last query time`. Drives LRU eviction.
    last_query: HashMap<PathBuf, Instant>,
    /// `workdir → last FS-event invalidation`. A status whose compute
    /// started before this is already outdated when it arrives.
    last_invalidated: HashMap<PathBuf, Instant>,
    /// A metadata change rules out fallback counts even before the
    /// watcher fires. Working-tree watch events alone permit a fallback.
    last_metadata_change: HashMap<PathBuf, Instant>,
    // Standalone scans are untracked. An eviction forgets the victim's
    // invalidation history, so conservatively reject older standalone
    // scans. The LRU excludes tracked refreshes from eviction.
    last_eviction: Option<Instant>,
    watcher: Option<MetadataWatches>,
    /// `SQLite` handle for the commands log (chevron-1yn Phase 1).
    /// Owned by the state thread so writes serialise naturally and we
    /// don't need a Mutex. Single-writer `SQLite` has no contention;
    /// queries against this file (Phase 2's `chevron history`) will
    /// open separate read-only connections under WAL.
    db: Connection,
    /// Phase 3 (chevron-1yn.3): live-prompt subscribers. Each entry
    /// is one connected `chevron subscribe` helper; the actor pushes
    /// `EventPayload`s into the channel when state changes, and the
    /// per-connection relay thread on the listener side drains them
    /// to its socket. Disconnected channels are pruned lazily on the
    /// next broadcast attempt.
    subscribers: HashMap<u64, Subscriber>,
    events: Option<Sender<StateMsg>>,
    next_subscriber_id: u64,
    /// `workdir → last git broadcast`. Enforces [`BROADCAST_MIN_INTERVAL`].
    last_broadcast: HashMap<PathBuf, Instant>,
    /// Workdirs whose change was suppressed by the rate limiter and
    /// still owes subscribers a notification. Flushed by the actor loop
    /// once the interval elapses, so pacing delays a redraw but never
    /// loses one.
    pending_broadcasts: Vec<PathBuf>,
    /// Worktrees whose prompt was answered without counts since their last
    /// installed scan. The next install must repaint live prompts even when
    /// its counts match the cached ones.
    owed_redraws: HashSet<PathBuf>,
    /// `workdir → recent scan durations`. Sets how long a prompt waits.
    scan_history: HashMap<PathBuf, ScanHistory>,
    /// `workdir → start of its running scan`.
    scan_started: HashMap<PathBuf, ScanStart>,
    // Drop subscribers and their senders before draining scan supervisors.
    refresh_jobs: Jobs,
}

impl State {
    #[cfg(test)]
    fn new(watcher: Option<MetadataWatches>, db: Connection) -> Self {
        Self::with_scan(
            watcher,
            db,
            Arc::new(|workdir, git_dir, _, _| git_scan::compute(workdir, git_dir)),
        )
    }

    fn with_scan(watcher: Option<MetadataWatches>, db: Connection, scan: GitScan) -> Self {
        Self {
            aged_offered: 0,
            uncovered: CoverageMiss::default(),
            late: CoverageMiss::default(),
            cache: HashMap::new(),
            refreshing: HashSet::new(),
            refresh_queue: VecDeque::new(),
            startup: VecDeque::new(),
            refresh_waiters: HashMap::new(),
            scan,
            #[cfg(test)]
            after_scan: None,
            watch_limit: watcher
                .as_ref()
                .map_or(MAX_WATCHES, |w| w.limits.repositories),
            watches: HashMap::new(),
            worktree_watches: None,
            last_query: HashMap::new(),
            last_invalidated: HashMap::new(),
            last_metadata_change: HashMap::new(),
            last_eviction: None,
            watcher,
            db,
            subscribers: HashMap::new(),
            events: None,
            next_subscriber_id: 1,
            last_broadcast: HashMap::new(),
            pending_broadcasts: Vec::new(),
            owed_redraws: HashSet::new(),
            scan_history: HashMap::new(),
            scan_started: HashMap::new(),
            refresh_jobs: Jobs::default(),
        }
    }

    fn stats(&self) -> CacheStats {
        let mut stats = CacheStats {
            cached_worktrees: self.cache.len(),
            cache_capacity: self.watch_limit,
            worktree_watch_capacity: self
                .worktree_watches
                .as_ref()
                .map_or(0, |worker| worker.capacity),
            aged_offered: self.aged_offered,
            aged_uncovered: self.uncovered.lookups,
            aged_late: self.late.lookups,
            branch_uncovered: self.uncovered.branches.load(Ordering::Relaxed),
            branch_late: self.late.branches.load(Ordering::Relaxed),
            ..CacheStats::default()
        };
        for root in self.cache.keys() {
            let coverage = self.watches[root].coverage();
            stats.covered_worktrees += usize::from(coverage.complete());
            stats.missing_ignore_parents += usize::from(coverage.missing_ignore_parent);
        }
        stats
    }

    fn get(&mut self, workdir: &Path, git_dir: &Path, ttl: Duration) -> Option<RepoStatus> {
        let now = Instant::now();
        self.last_query.insert(workdir.to_path_buf(), now);
        self.cache
            .get(workdir)
            .filter(|e| {
                e.git_dir == git_dir
                    && cache_is_fresh(
                        now.duration_since(e.computed_at),
                        ttl,
                        self.was_invalidated(workdir, e),
                    )
            })
            .map(|e| e.status.clone())
    }

    fn query_status(
        &mut self,
        common_dir: &Path,
        workdir: &Path,
        git_dir: &Path,
        ttl: Duration,
        reply: &Sender<Option<RepoStatus>>,
    ) {
        let observed = Instant::now();
        let hit = self.get(workdir, git_dir, ttl);
        let _ = reply.send(hit);
        self.observe_git_dir(git_dir, workdir, observed, common_dir);
    }

    fn was_invalidated(&self, workdir: &Path, entry: &CacheEntry) -> bool {
        !scan_after(
            entry.computed_at,
            self.last_invalidated.get(workdir).copied(),
        )
    }

    fn snapshot_invalidated(&self, workdir: &Path, entry: &CacheEntry) -> bool {
        snapshot_revoked(
            entry.computed_at,
            self.last_metadata_change.get(workdir).copied(),
            self.watches
                .get(workdir)
                .and_then(|watch| watch.last_command),
        )
    }

    #[cfg(test)]
    fn prompt_status(
        &mut self,
        workdir: &Path,
        git_dir: &Path,
        head: (&str, bool),
        ttl: Duration,
    ) -> Response {
        self.prompt_status_at(workdir, git_dir, head, ttl, Instant::now())
    }

    #[cfg(test)]
    fn prompt_status_at(
        &mut self,
        workdir: &Path,
        git_dir: &Path,
        head: (&str, bool),
        ttl: Duration,
        now: Instant,
    ) -> Response {
        self.prompt_reply_at(workdir, git_dir, head, ttl, now)
            .0
            .status
    }

    fn prompt_reply_at(
        &mut self,
        workdir: &Path,
        git_dir: &Path,
        head: (&str, bool),
        ttl: Duration,
        now: Instant,
    ) -> (PromptReply, Option<std::sync::Weak<()>>) {
        let Some(entry) = self.cache.get(workdir).filter(|entry| {
            entry.git_dir == git_dir
                && (entry.status.branch.as_str(), entry.status.detached) == head
        }) else {
            return (
                PromptReply {
                    status: Response::Refreshing(None),
                    wait: None,
                    branch_counter: None,
                },
                None,
            );
        };
        self.last_query.insert(workdir.to_path_buf(), now);
        let age = now.duration_since(entry.computed_at);
        let invalidated = self.was_invalidated(workdir, entry);
        // Younger fallbacks survive worktree edits. Older ones must keep
        // both native registrations through the listener's entire wait.
        let mut coverage = None;
        let mut branch_counter = None;
        if age >= MAX_STALE_AGE
            && age >= ttl
            && !invalidated
            && !self.snapshot_invalidated(workdir, entry)
        {
            let mut watches = self.watches[workdir].coverage();
            coverage = watches.before(entry.computed_at);
            if coverage.is_some() {
                self.aged_offered += 1;
            } else {
                let miss = if watches.complete() {
                    &mut self.late
                } else {
                    &mut self.uncovered
                };
                miss.lookups += 1;
                branch_counter = Some(Arc::clone(&miss.branches));
            }
        }
        let reply = cached_prompt(
            &entry.status,
            age,
            ttl,
            invalidated,
            coverage.is_some(),
            || self.snapshot_invalidated(workdir, entry),
        );
        (
            PromptReply {
                status: reply,
                wait: None,
                branch_counter,
            },
            coverage,
        )
    }

    /// Answer a prompt from the cache and queue a refresh when the answer is
    /// not current. The caller waits for that refresh as long as the
    /// worktree's scan history says it can land before the deadline. After
    /// a command, a snapshot may predate the command's effects, so the
    /// fallback is the branch without counts.
    fn request_prompt_status(&mut self, msg: StateMsg, ttl: Duration) {
        let StateMsg::GetPromptStatus {
            workdir,
            git_dir,
            branch,
            detached,
            stamp,
            command_end_us,
            reply,
            snapshot_ready,
            deadline,
            tx,
        } = msg
        else {
            return;
        };
        let requested = Instant::now();
        if let Some(watches) = &self.worktree_watches {
            // A subscription may predate git init. Revisit the directory
            // plan too if Git changed the index or the ignore configuration.
            let replan = self
                .cache
                .get(&workdir)
                .is_some_and(|entry| entry.stamp != stamp);
            watches.observe(workdir.clone(), replan);
        }
        self.observe_stamp(&workdir, &stamp, requested);
        let common_dir = stamp.common_dir(&git_dir).to_owned();
        // Only relax the barrier to the dispatch of a known running
        // worker. No cached scan predating that dispatch can answer.
        let joined = command_end_us.and_then(|end| {
            self.scan_started
                .get(&workdir)
                .filter(|start| start.follows(end))
                .map(|start| start.dispatched)
        });
        let cutoff = joined.unwrap_or(requested);
        if command_end_us.is_some() {
            self.observe_git_dir(&git_dir, &workdir, requested, &common_dir);
            if let Some(watch) = self.watches.get_mut(&workdir) {
                watch.last_command = Some(advance_barrier(watch.last_command, cutoff));
                watch.generation = Arc::new(());
                watch.coverage().invalidate();
            }
            let last = advance_barrier(self.last_invalidated.get(&workdir).copied(), cutoff);
            self.last_invalidated.insert(workdir.clone(), last);
        }
        let (mut answer, coverage) =
            self.prompt_reply_at(&workdir, &git_dir, (&branch, detached), ttl, requested);
        if command_end_us.is_some() && matches!(answer.status, Response::Recent(_)) {
            answer.status = Response::Refreshing(None);
        }
        let needs_counts = answer.status == Response::Refreshing(None);
        let refresh = needs_counts || matches!(answer.status, Response::Recent(_));
        if refresh && !self.can_queue(&workdir) {
            // No work was admitted, so retain neither a waiter nor a redraw.
            let _ = reply.send(answer);
            return;
        }
        // Skip history lookups for callers whose scan budget has expired.
        let wait_until = if refresh && requested < deadline {
            self.wait_budget(
                &workdir,
                &git_dir,
                deadline - requested,
                requested,
                needs_counts,
                joined.is_some(),
            )
            .map(|budget| requested + budget)
        } else {
            None
        };
        // A prompt shown without counts is repainted by the next install.
        // One that waits reports a miss itself (`PromptFellBack`), so a scan
        // that answers it in time does not repaint every live shell.
        if needs_counts && wait_until.is_none() {
            self.owed_redraws.insert(workdir.clone());
        }
        // Dropping `snapshot_ready` releases the listener at once.
        let snapshot_ready = wait_until.map(|deadline| ColdWaiter {
            deadline,
            requested,
            join_stamp: joined.map(|_| stamp),
            reply: snapshot_ready,
        });
        answer.wait = wait_until.map(|deadline| {
            self.observe_git_dir(&git_dir, &workdir, requested, &common_dir);
            PromptWait {
                cutoff,
                deadline,
                generation: coverage
                    .unwrap_or_else(|| Arc::downgrade(&self.watches[&workdir].generation)),
            }
        });
        let _ = reply.send(answer);
        if refresh {
            self.queue_refresh(
                GitRefresh {
                    common_dir,
                    workdir,
                    git_dir,
                    tx,
                },
                snapshot_ready,
            );
        }
    }

    /// Repaint a prompt that fell back to the branch without counts: now if a
    /// scan covering its cutoff already installed, otherwise with the
    /// next install.
    fn prompt_fell_back(&mut self, workdir: PathBuf, asked: Instant) {
        if !self.watches.contains_key(&workdir) {
            return;
        }
        let installed = self.cache.get(&workdir).is_some_and(|entry| {
            entry.computed_at >= asked && !self.was_invalidated(&workdir, entry)
        });
        if installed {
            self.broadcast_git_paced(workdir, Instant::now());
        } else {
            self.owed_redraws.insert(workdir);
        }
    }

    /// How long a prompt may wait for an eligible scan,
    /// or `None` when that scan is not expected within `limit`.
    fn wait_budget(
        &self,
        workdir: &Path,
        git_dir: &Path,
        limit: Duration,
        now: Instant,
        needs_counts: bool,
        joined: bool,
    ) -> Option<Duration> {
        let estimate = self
            .scan_history
            .get(workdir)
            .and_then(|history| history.estimate(git_dir));
        let running = self.scan_started.get(workdir).map(|started| {
            let reusable = joined
                && self
                    .last_invalidated
                    .get(workdir)
                    .is_none_or(|at| *at <= started.dispatched);
            (now.saturating_duration_since(started.dispatched), reusable)
        });
        scan_wait_budget(limit, estimate, running, needs_counts)
    }

    /// Treat a cached scan whose metadata stamp differs from the request's as
    /// invalidated: Git changed metadata that the watcher has not reported.
    /// Recording it once per scan lets a later scan install instead of being
    /// rejected by every request that arrives before it finishes.
    fn observe_stamp(&mut self, workdir: &Path, stamp: &MetadataStamp, now: Instant) {
        if let Some(watch) = self.watches.get_mut(workdir) {
            watch.unvisited = false;
            self.last_query.insert(workdir.to_owned(), now);
        }
        if let Some(entry) = self.cache.get(workdir)
            && entry.stamp != *stamp
            && !self.snapshot_invalidated(workdir, entry)
        {
            self.invalidate_worktree(workdir.to_path_buf(), now);
        }
    }

    fn can_queue(&self, workdir: &Path) -> bool {
        self.refresh_queue.len() < MAX_WATCHES || self.refresh_waiters.contains_key(workdir)
    }

    fn queue_refresh(&mut self, refresh: GitRefresh, snapshot_ready: Option<ColdWaiter>) {
        // Bound pending work even when every running supervisor is stuck.
        if !self.can_queue(&refresh.workdir) {
            return;
        }
        self.observe_git_dir(
            &refresh.git_dir,
            &refresh.workdir,
            Instant::now(),
            &refresh.common_dir,
        );
        let (waiters, already_scheduled) = match self.refresh_waiters.entry(refresh.workdir.clone())
        {
            Entry::Occupied(entry) => (entry.into_mut(), true),
            Entry::Vacant(entry) => (entry.insert(Vec::new()), false),
        };
        if let Some(waiter) = snapshot_ready {
            let now = Instant::now();
            waiters.retain(|existing| existing.deadline > now);
            if waiter.deadline > now && waiters.len() < MAX_COLD_WAITERS {
                waiters.push(waiter);
            }
        }
        if !already_scheduled {
            // Reserve a FIFO position even while every worker is busy.
            self.refresh_queue.push_back(refresh);
            self.start_refreshes();
        }
    }

    fn prewarm(&mut self, repos: Vec<WarmRepo>) {
        self.startup = repos.into_iter().take(super::prewarm::MAX_REPOS).collect();
        self.start_refreshes();
    }

    // Coalesce bursts without letting continuous edits postpone a scan forever.
    fn schedule_edit(&mut self, root: &Path, now: Instant) {
        if (self.watcher.is_some() || self.worktree_watches.is_some())
            && (self.cache.contains_key(root) || self.refreshing.contains(root))
            && let Some(watch) = self.watches.get_mut(root)
        {
            watch.due.get_or_insert(now + BROADCAST_MIN_INTERVAL);
        }
    }

    fn next_background(&self) -> Option<(&PathBuf, Instant)> {
        if self.events.is_none()
            || !self.refresh_queue.is_empty()
            || self.refreshing.len() >= MAX_REFRESHES - 1
        {
            return None;
        }
        self.watches
            .iter()
            .filter_map(|(root, watch)| {
                let due = watch.due?;
                (!self.refresh_waiters.contains_key(root))
                    .then_some((root, due.max(watch.cooldown.unwrap_or(due))))
            })
            .min_by_key(|(_, due)| *due)
    }

    /// Foreground FIFO first, edits with a reserved prompt slot next,
    /// then one startup scan only in an otherwise idle pool.
    fn next_refresh(&mut self) -> Option<GitRefresh> {
        if let Some(prompt) = self.refresh_queue.pop_front() {
            return Some(prompt);
        }
        if let Some((root, due)) = self.next_background()
            && due <= Instant::now()
        {
            let root = root.clone();
            let watch = self.watches.get_mut(&root)?;
            watch.due = None;
            self.refresh_waiters.insert(root.clone(), Vec::new());
            return Some(GitRefresh {
                workdir: root,
                git_dir: watch.git_dir.clone(),
                common_dir: watch.common_dir.clone(),
                tx: self.events.clone()?,
            });
        }
        if !self.refreshing.is_empty() {
            return None;
        }
        if self.watches.len() >= self.watch_limit / 2 {
            self.startup.clear();
            return None;
        }
        while let Some(repo) = self.startup.pop_front() {
            if self.watches.contains_key(&repo.workdir) {
                continue;
            }
            let tx = self.events.clone()?;
            self.ensure_watch(
                &repo.git_dir,
                &repo.workdir,
                Instant::now(),
                &repo.common_dir,
            );
            self.watches.get_mut(&repo.workdir)?.unvisited = true;
            self.refresh_waiters
                .insert(repo.workdir.clone(), Vec::new());
            return Some(GitRefresh {
                workdir: repo.workdir,
                git_dir: repo.git_dir,
                common_dir: repo.common_dir,
                tx,
            });
        }
        None
    }

    fn start_refreshes(&mut self) {
        while self.refreshing.len() < MAX_REFRESHES {
            let Some(GitRefresh {
                common_dir,
                workdir,
                git_dir,
                tx,
            }) = self.next_refresh()
            else {
                break;
            };
            // Queued work may have lost its watch to LRU eviction. Protect
            // its invalidation history again before handing it to a worker.
            self.ensure_watch(&git_dir, &workdir, Instant::now(), &common_dir);
            let refresh_key = workdir.clone();
            let scan = Arc::clone(&self.scan);
            #[cfg(test)]
            let after_scan = self.after_scan.clone();
            // A lower bound for estimating reuse. Admission at completion
            // uses the actual worker start, recorded before reading metadata.
            let dispatched = ScanStart::now();
            let recheck = Arc::clone(&dispatched.recheck);
            let budget = Deadline::after(git_scan::SCAN_TIMEOUT);
            let worker = self
                .refresh_jobs
                .spawn("chevrond-git-refresh", move |cancel| {
                    let mut completion = RefreshCompletion {
                        workdir,
                        git_dir,
                        computed_at: Instant::now(),
                        tx,
                        result: None,
                    };
                    let workdir = &completion.workdir;
                    let git_dir = &completion.git_dir;
                    let read_stamp = || git_scan::refresh_stamp(workdir, git_dir, budget, cancel);
                    let stamp = read_stamp();
                    let status = stamp
                        .as_ref()
                        .and_then(|_| scan(workdir, git_dir, cancel, budget));
                    let stamp = stamp.unwrap_or_default();
                    #[cfg(test)]
                    if let Some(after_scan) = after_scan {
                        after_scan(workdir, cancel);
                    }
                    // Clear *before* reading. A notification racing this
                    // check leaves the flag set and forces rejection.
                    if recheck.swap(false, Ordering::AcqRel)
                        && (stamp.files.is_empty() || read_stamp().as_ref() != Some(&stamp))
                    {
                        recheck.store(true, Ordering::Release);
                    }
                    let status =
                        status.filter(|_| budget.remaining().is_some() && !cancel.cancelled());
                    completion.result = Some((stamp, status));
                });
            if worker.is_ok() {
                self.scan_started.insert(refresh_key.clone(), dispatched);
                self.refreshing.insert(refresh_key);
            } else {
                self.refresh_waiters.remove(&refresh_key);
            }
        }
    }

    /// Install a finished scan and answer the callers it satisfies. Returns
    /// the callers that still need a newer scan before their deadline: the
    /// scan missed their cutoff, metadata changed or an invalidation won.
    fn finish_refresh(
        &mut self,
        workdir: PathBuf,
        git_dir: &Path,
        computed_at: Instant,
        stamp: MetadataStamp,
        status: Option<RepoStatus>,
    ) -> Vec<ColdWaiter> {
        if !self.refreshing.remove(&workdir) {
            return Vec::new();
        }
        if let Some(scan) = self.scan_started.remove(&workdir)
            && scan.recheck.load(Ordering::Acquire)
            && let Some(event) = self
                .watches
                .get(&workdir)
                .and_then(|watch| watch.last_event)
        {
            // The metadata changed, or the notification reached the
            // actor after the worker's final check.
            // Also reject a mismatch when dispatch preceded the
            // notification but the worker started reading just after it.
            let cutoff = event.max(computed_at);
            for barriers in [&mut self.last_invalidated, &mut self.last_metadata_change] {
                barriers
                    .entry(workdir.clone())
                    .and_modify(|at| *at = (*at).max(cutoff));
            }
        }
        let finished = Instant::now();
        let elapsed = finished.saturating_duration_since(computed_at);
        self.scan_history
            .entry(workdir.clone())
            .or_default()
            .record(git_dir, elapsed);
        if let Some(watch) = self.watches.get_mut(&workdir) {
            // A slow repository under continuous churn sleeps for at least
            // ten scan durations between background attempts.
            watch.cooldown = Some(finished + BROADCAST_MIN_INTERVAL.max(elapsed * 10));
        }
        let waiters = self.refresh_waiters.remove(&workdir).unwrap_or_default();
        // A failed scan has nothing to offer; its callers fall back.
        let Some(status) = status else {
            return Vec::new();
        };
        let now = Instant::now();
        let redraw = self
            .cache
            .get(&workdir)
            .is_none_or(|entry| entry.git_dir != git_dir || entry.status != status);
        // A tracked worktree retained its invalidation history for
        // the entire scan. Evictions in other worktrees are irrelevant.
        let installed = self.install_at(&workdir, git_dir, status, computed_at, stamp, now);
        let current = self
            .cache
            .get(&workdir)
            .filter(|entry| entry.git_dir == git_dir && !self.was_invalidated(&workdir, entry));
        let mut pending = Vec::new();
        for waiter in waiters.into_iter().filter(|waiter| waiter.deadline > now) {
            match current {
                Some(entry)
                    if covers_prompt(
                        entry.computed_at,
                        waiter.requested,
                        &entry.stamp,
                        waiter.join_stamp.as_ref(),
                    ) =>
                {
                    let _ = waiter.reply.send(entry.status.clone());
                }
                _ => pending.push(waiter),
            }
        }
        // Rescanning for a different Git directory would move the watch.
        if self
            .watches
            .get(&workdir)
            .is_some_and(|watch| watch.git_dir != git_dir)
        {
            pending.clear();
        }
        // Announce new or changed results, and installs that follow a prompt
        // shown without counts. Otherwise an identical refresh would repaint
        // the same prompt. If an invalidation beat the scan, let live prompts
        // request a retry.
        let owed = installed && self.owed_redraws.remove(&workdir);
        if redraw || owed || !installed {
            self.broadcast_git_paced(workdir, now);
        }
        pending
    }

    /// Retry for callers still within their deadlines and commands that
    /// joined a running scan before it finished.
    fn complete_refresh(
        &mut self,
        workdir: PathBuf,
        git_dir: PathBuf,
        computed_at: Instant,
        stamp: MetadataStamp,
        status: Option<RepoStatus>,
        tx: Sender<StateMsg>,
    ) {
        let waiters = self.finish_refresh(workdir.clone(), &git_dir, computed_at, stamp, status);
        // A zero-wait command can join a scan that predates it. No
        // waiter survives to request the replacement in that case.
        let predates_command = self.watches.get(&workdir).is_some_and(|watch| {
            watch.git_dir == git_dir && watch.last_command.is_some_and(|at| at >= computed_at)
        });
        if !waiters.is_empty() || predates_command {
            let refresh = GitRefresh {
                common_dir: self
                    .watches
                    .get(&workdir)
                    .map_or_else(|| git_dir.clone(), |watch| watch.common_dir.clone()),
                workdir: workdir.clone(),
                git_dir,
                tx,
            };
            self.queue_refresh(refresh, None);
            if let Entry::Occupied(entry) = self.refresh_waiters.entry(workdir) {
                let queued = entry.into_mut();
                queued.extend(waiters);
                queued.truncate(MAX_COLD_WAITERS);
            }
        }
        self.start_refreshes();
    }

    #[cfg(test)]
    fn insert(
        &mut self,
        workdir: &Path,
        git_dir: &Path,
        status: RepoStatus,
        computed_at: Instant,
    ) -> bool {
        self.insert_at(
            workdir,
            git_dir,
            status,
            computed_at,
            MetadataStamp::at(workdir, git_dir),
            Instant::now(),
        )
    }

    fn insert_at(
        &mut self,
        workdir: &Path,
        git_dir: &Path,
        status: RepoStatus,
        computed_at: Instant,
        stamp: MetadataStamp,
        now: Instant,
    ) -> bool {
        // A standalone scan never participated in the worker's recheck.
        let event = self.watches.get(workdir).and_then(|watch| watch.last_event);
        if !scan_after(computed_at, self.last_eviction.max(event)) {
            return false;
        }
        self.install_at(workdir, git_dir, status, computed_at, stamp, now)
    }

    fn install_at(
        &mut self,
        workdir: &Path,
        git_dir: &Path,
        status: RepoStatus,
        computed_at: Instant,
        stamp: MetadataStamp,
        now: Instant,
    ) -> bool {
        let accepted = can_install_scan(
            computed_at,
            self.last_invalidated.get(workdir).copied(),
            self.cache.get(workdir).map(|entry| entry.computed_at),
            self.watches
                .get(workdir)
                .is_some_and(|watch| watch.git_dir != git_dir),
        );
        if accepted {
            self.ensure_watch(git_dir, workdir, now, stamp.common_dir(git_dir));
            if let Some(watch) = self.watches.get_mut(workdir) {
                watch.due = None;
            }
            if let Some(watches) = &self.worktree_watches
                && self
                    .cache
                    .get(workdir)
                    .is_some_and(|old| old.stamp != stamp)
            {
                watches.observe(workdir.to_owned(), true);
            }
            self.cache.insert(
                workdir.to_path_buf(),
                CacheEntry {
                    git_dir: git_dir.to_path_buf(),
                    status,
                    computed_at,
                    stamp,
                },
            );
        }
        accepted
    }

    fn ensure_watch(&mut self, git_dir: &Path, workdir: &Path, now: Instant, common_dir: &Path) {
        if self
            .watches
            .get(workdir)
            .is_some_and(|watch| watch.git_dir == git_dir && watch.common_dir == common_dir)
        {
            return;
        }
        self.last_query.insert(workdir.to_path_buf(), now);
        if !self.watches.contains_key(workdir) && self.watches.len() >= self.watch_limit {
            self.evict_lru();
        }
        self.register_watch(git_dir, workdir, now, common_dir);
    }

    fn observe_git_dir(&mut self, git_dir: &Path, workdir: &Path, now: Instant, common_dir: &Path) {
        if self
            .watches
            .get(workdir)
            .is_none_or(|watch| watch.git_dir != git_dir || watch.common_dir != common_dir)
            && self.refresh_waiters.contains_key(workdir)
            && !self.refreshing.contains(workdir)
            && let Some(job) = self
                .refresh_queue
                .iter_mut()
                .find(|job| job.workdir == workdir)
            && (job.git_dir != git_dir || job.common_dir != common_dir)
        {
            // Keep the FIFO position while replacing the discovery data.
            // This also survives another eviction before dispatch.
            job.git_dir = git_dir.to_path_buf();
            job.common_dir = common_dir.to_path_buf();
        }
        self.ensure_watch(git_dir, workdir, now, common_dir);
    }

    fn invalidate_for_event_paths(&mut self, paths: &[PathBuf]) {
        self.invalidate_at(paths, Instant::now());
    }

    fn invalidate_at(&mut self, paths: &[PathBuf], now: Instant) {
        let affected: Vec<_> = self
            .watches
            .iter()
            .filter_map(|(workdir, watch)| {
                let mut matching = paths.iter().filter(|path| watch.matches(path)).peekable();
                matching.peek()?;
                let mut cutoff = now;
                if let Some(scan) = self.scan_started.get(workdir)
                    && can_recheck(
                        scan.dispatched,
                        self.last_invalidated.get(workdir).copied(),
                        self.cache.get(workdir).map(|entry| entry.computed_at),
                    )
                    && matching.all(|path| watch.stamped_path(path))
                {
                    scan.recheck.store(true, Ordering::Release);
                    cutoff = scan.dispatched;
                }
                Some((workdir.clone(), cutoff))
            })
            .collect();
        for (workdir, cutoff) in affected {
            self.invalidate_metadata(workdir, cutoff, now);
        }
    }

    fn invalidate_watches(&mut self) {
        let now = Instant::now();
        let workdirs: Vec<_> = self.watches.keys().cloned().collect();
        for workdir in workdirs {
            self.invalidate_worktree(workdir, now);
        }
    }

    /// Record a Git metadata change: older scans cannot install and older
    /// snapshots are no longer served.
    fn invalidate_worktree(&mut self, workdir: PathBuf, now: Instant) {
        self.invalidate_metadata(workdir, now, now);
    }

    // Always revoke cached fallbacks and wake subscribers immediately.
    // Only a tracked scan that rechecks this event can use the earlier cutoff.
    fn invalidate_metadata(&mut self, workdir: PathBuf, cutoff: Instant, now: Instant) {
        if let Some(watch) = self.watches.get_mut(&workdir) {
            watch.generation = Arc::new(());
            watch.coverage().invalidate();
            watch.last_event = Some(now);
            self.last_metadata_change.insert(workdir.clone(), cutoff);
            self.last_invalidated.insert(workdir.clone(), cutoff);
            self.schedule_edit(&workdir, now);
            self.broadcast_git_paced(workdir, now);
        }
    }

    /// Record a working-tree edit: older scans cannot install, but the
    /// snapshot stays servable while the refresh runs.
    fn worktree_edited(&mut self, workdir: PathBuf, now: Instant) {
        if let Some(watch) = self.watches.get(&workdir) {
            watch.coverage().invalidate();
            self.last_invalidated.insert(workdir.clone(), now);
            self.schedule_edit(&workdir, now);
            self.broadcast_git_paced(workdir, now);
        }
    }

    /// Broadcast a `git` event for `workdir` unless one went out within
    /// [`BROADCAST_MIN_INTERVAL`]; in that case queue it for the actor
    /// loop to flush when the interval expires.
    fn broadcast_git_paced(&mut self, workdir: PathBuf, now: Instant) {
        if let Some(last) = self.last_broadcast.get(&workdir)
            && now.duration_since(*last) < BROADCAST_MIN_INTERVAL
        {
            if !self.pending_broadcasts.contains(&workdir) {
                self.pending_broadcasts.push(workdir);
            }
            return;
        }
        self.last_broadcast.insert(workdir.clone(), now);
        self.pending_broadcasts.retain(|p| *p != workdir);
        self.broadcast(&EventPayload {
            topic: "git".to_string(),
            cwd: Some(workdir),
            id: None,
        });
    }

    /// Emit any broadcast the rate limiter deferred whose interval has
    /// now elapsed. Called between messages and on the actor's idle tick.
    fn flush_pending_broadcasts(&mut self) {
        let now = Instant::now();
        let ready: Vec<PathBuf> = self
            .pending_broadcasts
            .iter()
            .filter(|w| {
                self.last_broadcast
                    .get(*w)
                    .is_none_or(|last| now.duration_since(*last) >= BROADCAST_MIN_INTERVAL)
            })
            .cloned()
            .collect();
        for workdir in ready {
            self.broadcast_git_paced(workdir, now);
        }
    }

    /// Whether the actor loop needs an idle tick to flush deferred
    /// broadcasts. Lets the loop block indefinitely when nothing is
    /// pending instead of waking on a timer forever.
    fn has_pending_broadcasts(&self) -> bool {
        !self.pending_broadcasts.is_empty()
    }

    fn register_watch(&mut self, git_dir: &Path, workdir: &Path, now: Instant, common_dir: &Path) {
        let new = GitWatch::new(git_dir, common_dir);
        if let Some(old) = self.watches.insert(workdir.to_owned(), new)
            && (old.git_dir != git_dir || old.common_dir != common_dir)
        {
            self.cache.remove(workdir);
            self.last_invalidated.insert(workdir.to_owned(), now);
        }
        self.sync_watches();
    }

    fn sync_watches(&self) {
        if let Some(watches) = &self.worktree_watches {
            let mut roots: Vec<_> = self.watches.keys().cloned().collect();
            roots.sort_by_key(|root| std::cmp::Reverse(self.last_query.get(root).copied()));
            watches.sync(
                roots
                    .into_iter()
                    .map(|root| {
                        let token = Arc::downgrade(&self.watches[&root].coverage);
                        (root, token)
                    })
                    .collect(),
            );
        }
        if let Some(watcher) = &self.watcher {
            let roots = self
                .watches
                .iter()
                .map(|(root, watch)| {
                    (
                        root.clone(),
                        MetadataRequest {
                            roots: watch.roots().map(Path::to_owned).collect(),
                            enrollment: Arc::downgrade(&watch.coverage),
                        },
                    )
                })
                .collect();
            *watcher
                .desired
                .write()
                .unwrap_or_else(PoisonError::into_inner) = roots;
            let _ = watcher.wake.try_send(());
        }
    }

    fn evict_lru(&mut self) {
        let Some(stale_workdir) = self
            .last_query
            .iter()
            .filter(|(path, _)| {
                !self.refreshing.contains(*path) && self.watches.contains_key(*path)
            })
            .min_by_key(|(path, t)| (!self.watches[*path].unvisited, **t))
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        if self.watches.remove(&stale_workdir).is_some() {
            self.sync_watches();
        }
        self.cache.remove(&stale_workdir);
        self.last_eviction = Some(Instant::now());
        self.last_query.remove(&stale_workdir);
        self.last_invalidated.remove(&stale_workdir);
        self.last_metadata_change.remove(&stale_workdir);
        self.last_broadcast.remove(&stale_workdir);
        self.owed_redraws.remove(&stale_workdir);
        self.scan_history.remove(&stale_workdir);
        self.scan_started.remove(&stale_workdir);
        self.pending_broadcasts
            .retain(|path| path != &stale_workdir);
    }

    fn record_cmd_start(&self, e: &CmdStartEvent) -> rusqlite::Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO commands
             (id, session_id, hostname, cwd, cmd, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                e.id,
                e.session_id,
                e.hostname,
                e.cwd.to_string_lossy(),
                e.cmd,
                e.started_at_ms,
            ],
        )?;
        let completed = tx.execute(
            "UPDATE commands AS c SET
                 finished_at = p.finished_at,
                 duration_ms = p.duration_ms,
                 exit_status = p.exit_status,
                 output_bytes = COALESCE(p.output_bytes, c.output_bytes),
                 output_truncated = COALESCE(p.output_truncated, c.output_truncated)
             FROM pending_command_ends AS p WHERE c.id = ?1 AND p.id = c.id",
            [&e.id],
        )?;
        tx.execute("DELETE FROM pending_command_ends WHERE id = ?1", [&e.id])?;
        tx.commit()?;
        Ok(completed != 0)
    }

    fn record_cmd_end(&self, e: &CmdEndEvent) -> rusqlite::Result<()> {
        let params = rusqlite::params![
            e.id,
            e.finished_at_ms,
            e.duration_ms,
            e.exit_status,
            e.output_bytes,
            e.output_truncated.map(i64::from),
        ];
        let tx = self.db.unchecked_transaction()?;
        let updated = tx.execute(
            "UPDATE commands SET
                finished_at = ?2,
                duration_ms = ?3,
                exit_status = ?4,
                output_bytes = COALESCE(?5, output_bytes),
                output_truncated = COALESCE(?6, output_truncated)
             WHERE id = ?1",
            params,
        )?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO pending_command_ends
                     (id, finished_at, duration_ms, exit_status, output_bytes, output_truncated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                     finished_at = excluded.finished_at,
                     duration_ms = excluded.duration_ms,
                     exit_status = excluded.exit_status,
                     output_bytes = COALESCE(excluded.output_bytes, output_bytes),
                     output_truncated = COALESCE(excluded.output_truncated, output_truncated)",
                params,
            )?;
        }
        tx.commit()
    }

    fn persist_lifecycle(
        &mut self,
        event: &LifecycleEvent,
        committed: Option<Sender<HistoryWrite>>,
    ) {
        let (id, result) = match event {
            LifecycleEvent::Start(e) => (&e.id, self.record_cmd_start(e)),
            LifecycleEvent::End(e) => (&e.id, self.record_cmd_end(e).map(|()| true)),
        };
        if let Some(reply) = committed {
            let outcome = match &result {
                Ok(_) => HistoryWrite::Committed,
                Err(rusqlite::Error::ToSqlConversionFailure(_)) => HistoryWrite::Rejected,
                Err(error)
                    if error.sqlite_error_code()
                        == Some(rusqlite::ErrorCode::ConstraintViolation) =>
                {
                    HistoryWrite::Rejected
                }
                Err(_) => HistoryWrite::Unavailable,
            };
            let _ = reply.send(outcome);
        }
        if let Ok(true) = result
            && !self.subscribers.is_empty()
        {
            self.command_event(id);
        }
    }

    fn command_event(&mut self, id: &str) {
        static PATHS: Supervisor = Supervisor::new("chevrond-command-path", 4);
        // Canonicalizing the shell's cwd may block on a remote mount.
        // Keep that work independent of commits and subsequent requests.
        let payload = EventPayload {
            topic: "cmd".to_owned(),
            cwd: self.cmd_cwd(id),
            id: Some(id.to_owned()),
        };
        if let (Some(tx), Some(path)) = (self.events.clone(), payload.cwd.clone()) {
            let before = self.next_subscriber_id;
            let mut resolved = payload.clone();
            let deadline = Deadline::after(Duration::from_millis(100));
            if PATHS
                .submit(deadline, move || {
                    resolved.cwd = Some(path.canonicalize().unwrap_or(path));
                    if deadline.remaining().is_some() {
                        let _ = tx.send(StateMsg::CommandReady {
                            payload: resolved,
                            before,
                        });
                    }
                })
                .is_ok()
            {
                return;
            }
        }
        self.broadcast(&payload);
    }

    /// Look up the cwd of a recorded command. Used when broadcasting
    /// `cmd` events because `CmdEndEvent` doesn't carry cwd (it's
    /// small on purpose — completions are matched to starts by id).
    /// Returns `None` if the row isn't present, which happens if
    /// Phase 1's `CmdStart` never landed for this id.
    fn cmd_cwd(&self, id: &str) -> Option<PathBuf> {
        self.db
            .query_row("SELECT cwd FROM commands WHERE id = ?1", [id], |row| {
                row.get::<_, String>(0)
            })
            .ok()
            .map(PathBuf::from)
    }

    /// Persist any lifecycle messages queued before the actor stopped.
    fn persist_queued_lifecycle(&mut self, rx: &Receiver<StateMsg>) {
        while let Ok(msg) = rx.try_recv() {
            if let StateMsg::Lifecycle { event, committed } = msg {
                self.persist_lifecycle(&event, committed);
            }
        }
    }

    fn add_subscriber(&mut self, subscriber: Subscriber) -> u64 {
        let id = self.next_subscriber_id;
        self.next_subscriber_id = self.next_subscriber_id.wrapping_add(1);
        self.subscribers.insert(id, subscriber);
        id
    }

    fn remove_subscriber(&mut self, id: u64) {
        self.subscribers.remove(&id);
        if let Some(watches) = &self.worktree_watches {
            watches.remove(id);
        }
    }

    fn subscribe(
        &mut self,
        subscriber: Subscriber,
        watch_cwd: Option<PathBuf>,
        reply: &Sender<Subscription>,
        tx: Sender<StateMsg>,
    ) {
        let id = self.add_subscriber(subscriber);
        // An undelivered reply also drops its registration.
        if reply.send(Subscription { id, tx }).is_ok()
            && let (Some(watches), Some(cwd)) = (&self.worktree_watches, watch_cwd)
        {
            watches.add(id, cwd);
        }
    }

    /// Broadcast `payload` to subscribers whose directory scope matches.
    /// Lazy-prunes subscribers whose receiver has been
    /// dropped (relay thread exited because the socket closed). Full
    /// mailboxes drop the event for that subscriber but keep them
    /// registered — slow consumers shed events rather than growing
    /// daemon memory.
    fn broadcast(&mut self, payload: &EventPayload) {
        self.broadcast_before(payload, self.next_subscriber_id);
    }

    fn broadcast_before(&mut self, payload: &EventPayload, before: u64) {
        let mut dead: Vec<u64> = Vec::new();
        for (id, sub) in &self.subscribers {
            if *id >= before || !subscriber_matches(sub, payload) {
                continue;
            }
            // Full mailbox: slow subscriber; drop this event. Their
            // next successful delivery still triggers a redraw which
            // pulls the current state from the cache. So `Ok(())`
            // and `Err(Full)` are intentionally identical-bodied
            // here — both mean "this subscriber stays registered".
            #[allow(clippy::match_same_arms)]
            match sub.sender.try_send(payload.clone()) {
                Ok(()) => {}
                Err(TrySendError::Disconnected(_)) => dead.push(*id),
                Err(TrySendError::Full(_)) => {}
            }
        }
        for id in dead {
            self.remove_subscriber(id);
        }
    }
}

fn subscriber_matches(sub: &Subscriber, payload: &EventPayload) -> bool {
    if let Some(shell_cwd) = &sub.shell_cwd {
        return payload
            .cwd
            .as_ref()
            .is_some_and(|cwd| shell_cwd.starts_with(cwd));
    }
    match (&sub.cwd_filter, &payload.cwd) {
        (None, _) => true,
        (Some(filter), Some(cwd)) => filter == cwd,
        // Subscriber asked for a specific cwd but this event has no
        // cwd (rare — cmd events for ids we don't have rows for).
        (Some(_), None) => false,
    }
}

/// A linked worktree has private HEAD/index paths and shared refs. Keep
/// recursive watch roots separate from the paths that affect each worktree.
struct GitWatch {
    /// Speculative entries leave before any worktree a shell requested.
    unvisited: bool,
    due: Option<Instant>,
    cooldown: Option<Instant>,
    last_event: Option<Instant>,
    git_dir: PathBuf,
    common_dir: PathBuf,
    generation: Arc<()>,
    coverage: Arc<Mutex<Coverage>>,
    last_command: Option<Instant>,
}

impl GitWatch {
    fn new(git_dir: &Path, common_dir: &Path) -> Self {
        Self {
            unvisited: false,
            due: None,
            cooldown: None,
            git_dir: git_dir.to_owned(),
            common_dir: common_dir.to_owned(),
            last_event: None,
            generation: Arc::new(()),
            coverage: Arc::default(),
            last_command: None,
        }
    }

    fn coverage(&self) -> std::sync::MutexGuard<'_, Coverage> {
        self.coverage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.common_dir.as_path()).chain(
            (self.git_dir != self.common_dir
                && (!cfg!(target_os = "macos") || !self.git_dir.starts_with(&self.common_dir)))
            .then_some(self.git_dir.as_path()),
        )
    }

    // Limit rechecks to files represented in MetadataStamp. Branch
    // reflogs themselves are not read for status, only the current refs.
    fn stamped_path(&self, path: &Path) -> bool {
        if let Ok(relative) = path.strip_prefix(&self.git_dir)
            && matches!(relative.to_str(), Some("HEAD" | "index" | "logs/HEAD"))
        {
            return true;
        }
        path.strip_prefix(&self.common_dir).is_ok_and(|relative| {
            let name = relative.strip_prefix("logs").unwrap_or(relative);
            name.starts_with("refs/heads")
                || name.starts_with("refs/remotes")
                || matches!(
                    relative.to_str(),
                    Some("packed-refs" | "refs/stash" | "logs/refs/stash")
                )
        })
    }

    fn matches(&self, path: &Path) -> bool {
        if let Ok(relative) = path.strip_prefix(&self.git_dir) {
            return !is_transient_gitdir_path(relative)
                && (self.git_dir != self.common_dir || !relative.starts_with("worktrees"));
        }
        path.strip_prefix(&self.common_dir).is_ok_and(|relative| {
            !is_transient_gitdir_path(relative)
                && (relative.as_os_str().is_empty()
                    || relative.starts_with("refs")
                    || relative.starts_with("info/grafts")
                    || matches!(
                        relative.to_str(),
                        Some("packed-refs" | "config" | "shallow" | "info/exclude")
                    ))
        })
    }
}

/// Enumerate non-ignored directories and tracked ancestors without following symlinks. Include the
/// root, and signal that the worktree exceeds the budget with `None`.
#[must_use]
pub fn worktree_watch_dirs(workdir: &Path, limit: usize) -> Option<Vec<PathBuf>> {
    let repo = git2::Repository::open(workdir).ok()?;
    worktree_watch_dirs_for_repo(&repo, workdir, limit)
}

pub(super) fn worktree_watch_dirs_for_repo(
    repo: &git2::Repository,
    workdir: &Path,
    limit: usize,
) -> Option<Vec<PathBuf>> {
    if limit == 0 {
        return None;
    }
    let dotgit = std::ffi::OsStr::new(".git");
    let mut dirs = vec![workdir.to_path_buf()];
    let mut stack = vec![workdir.to_path_buf()];
    let index = repo.index().ok();
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).ok()?;
        for entry in entries {
            let entry = entry.ok()?;
            // `file_type` does not follow symlinks, so a symlinked directory
            // reads as a non-dir and is skipped — no watch, no walk cycles.
            if !entry.file_type().ok()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if path.file_name() == Some(dotgit) {
                continue;
            }
            // is_path_ignored wants a workdir-relative path. A path that
            // can't be made relative isn't under the worktree — skip it.
            let Ok(rel) = path.strip_prefix(workdir) else {
                continue;
            };
            if repo.is_path_ignored(rel).ok()? && !has_tracked_descendant(index.as_ref()?, rel) {
                continue;
            }
            dirs.push(path.clone());
            stack.push(path);
            if dirs.len() > limit {
                return None;
            }
        }
    }
    Some(dirs)
}

// A force-added file still needs its ignored ancestors watched.
pub(super) fn has_tracked_descendant(index: &git2::Index, relative: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut prefix = relative.as_os_str().as_bytes().to_vec();
    prefix.push(b'/');
    index.find_prefix(prefix).is_ok()
}

fn next_message(state: &mut State, rx: &Receiver<StateMsg>) -> Option<StateMsg> {
    loop {
        // Check both deadlines even under continuous traffic, and stay
        // asleep indefinitely when no broadcast or edit is pending.
        state.flush_pending_broadcasts();
        let background = state
            .next_background()
            .map(|(_, due)| due.saturating_duration_since(Instant::now()));
        if background == Some(Duration::ZERO) {
            state.start_refreshes();
            continue;
        }
        let broadcast = state
            .has_pending_broadcasts()
            .then_some(BROADCAST_MIN_INTERVAL);
        let Some(delay) = background.into_iter().chain(broadcast).min() else {
            return rx.recv().ok();
        };
        match rx.recv_timeout(delay) {
            Ok(msg) => return Some(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "the actor owns and closes the receiver on shutdown"
)]
fn run_inner(rx: Receiver<StateMsg>, ttl: Duration, mut state: State) {
    while let Some(msg) = next_message(&mut state, &rx) {
        match msg {
            StateMsg::Get {
                workdir,
                git_dir,
                stamp,
                reply,
            } => {
                state.observe_stamp(&workdir, &stamp, Instant::now());
                state.query_status(stamp.common_dir(&git_dir), &workdir, &git_dir, ttl, &reply);
            }
            StateMsg::Stats(reply) => {
                let _ = reply.send(state.stats());
            }
            StateMsg::Prewarm(repos) => state.prewarm(repos),
            msg @ StateMsg::GetPromptStatus { .. } => state.request_prompt_status(msg, ttl),
            StateMsg::PromptFellBack { workdir, asked } => state.prompt_fell_back(workdir, asked),
            StateMsg::PromptRefreshDone {
                workdir,
                git_dir,
                computed_at,
                stamp,
                status,
                tx,
            } => state.complete_refresh(workdir, git_dir, computed_at, stamp, status, tx),
            StateMsg::Insert {
                workdir,
                git_dir,
                status,
                computed_at,
                stamp,
            } => {
                state.insert_at(
                    &workdir,
                    &git_dir,
                    status,
                    computed_at,
                    stamp,
                    Instant::now(),
                );
            }
            StateMsg::FsEvent(paths) => {
                state.invalidate_for_event_paths(&paths);
            }
            StateMsg::FsRescan => state.invalidate_watches(),
            StateMsg::MetadataReady => {
                if let Some(watcher) = &state.watcher {
                    match watcher.changes.take() {
                        Some(paths) => state.invalidate_for_event_paths(&paths),
                        None => state.invalidate_watches(),
                    }
                }
            }
            StateMsg::WorktreesReady => {
                if let Some(watches) = &state.worktree_watches {
                    let roots = watches
                        .changes
                        .take()
                        .unwrap_or_else(|| state.watches.keys().cloned().collect());
                    let now = Instant::now();
                    for root in roots {
                        state.worktree_edited(root, now);
                    }
                }
            }
            StateMsg::WorktreeChanged(workdir) => {
                state.worktree_edited(workdir, Instant::now());
            }
            StateMsg::Lifecycle { event, committed } => {
                state.persist_lifecycle(&event, committed);
            }
            StateMsg::CommandReady { payload, before } => state.broadcast_before(&payload, before),
            StateMsg::Subscribe {
                subscriber,
                watch_cwd,
                reply,
                tx,
            } => state.subscribe(subscriber, watch_cwd, &reply, tx),
            StateMsg::Unsubscribe(id) => {
                state.remove_subscriber(id);
            }
            StateMsg::Shutdown => {
                state.persist_queued_lifecycle(&rx);
                break;
            }
        }
    }
}

fn is_fs_change(event: &notify::Event) -> bool {
    use notify::event::{AccessKind, AccessMode};
    // Linux reports opens while libgit2 reads the index and refs. Treating
    // those reads as changes makes every prompt render schedule another one.
    // Opening for write is not itself a change either; keep the subsequent
    // modify/close-write events so actual writes still invalidate promptly.
    !matches!(
        event.kind,
        notify::EventKind::Access(
            AccessKind::Open(_) | AccessKind::Read | AccessKind::Close(AccessMode::Read)
        )
    )
}

// One wake per nonempty batch. None means the backend or our own limit
// lost detail, so the consumer must invalidate the whole watched scope.
// Take the batch before doing any filesystem work so concurrent writes
// start a fresh batch and cannot lose their wake.
const MAX_PENDING_PATHS: usize = 256;

pub(super) struct PendingPaths(Mutex<Option<HashSet<PathBuf>>>);

impl Default for PendingPaths {
    fn default() -> Self {
        Self(Mutex::new(Some(HashSet::new())))
    }
}

impl PendingPaths {
    pub(super) fn record(&self, paths: impl IntoIterator<Item = PathBuf>) -> bool {
        let mut batch = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = batch.as_mut() else {
            return false;
        };
        let empty = pending.is_empty();
        for path in paths {
            pending.insert(path);
            if pending.len() > MAX_PENDING_PATHS {
                *batch = None;
                return empty;
            }
        }
        empty && !pending.is_empty()
    }

    pub(super) fn event(&self, event: notify::Event) -> bool {
        if event.need_rescan() {
            let mut batch = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            batch.take().is_some_and(|paths| paths.is_empty())
        } else {
            is_fs_change(&event) && self.record(event.paths)
        }
    }

    pub(super) fn take(&self) -> Option<Vec<PathBuf>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(HashSet::new())
            .map(|paths| paths.into_iter().collect())
    }
}

fn forward_fs_event(tx: &Sender<StateMsg>, changes: &PendingPaths, event: notify::Event) {
    if changes.event(event) {
        let _ = tx.send(StateMsg::MetadataReady);
    }
}

#[derive(Clone)]
struct MetadataRequest {
    roots: Vec<PathBuf>,
    enrollment: Enrollment,
}

#[derive(Default)]
struct MetadataBackend {
    active: HashSet<PathBuf>,
    leases: HashMap<PathBuf, Lease>,
}

impl MetadataBackend {
    fn reconcile(
        &mut self,
        watcher: &mut impl Watcher,
        desired: &HashMap<PathBuf, MetadataRequest>,
        limit: usize,
        reset: bool,
        mut registered: impl FnMut(&Path),
    ) -> bool {
        let roots = desired
            .values()
            .flat_map(|request| request.roots.iter().cloned())
            .collect();
        let recursive = cfg!(target_os = "macos");
        let mut plan = metadata_plan(&roots, limit, recursive);
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        // Retain continuous coverage only for unchanged, complete plans.
        let changed: Vec<_> = self.active.symmetric_difference(&plan.paths).collect();
        self.leases.retain(|root, lease| {
            !reset
                && desired.get(root).is_some_and(|request| {
                    request.enrollment.ptr_eq(&lease.enrollment)
                        && request.roots.iter().all(|dir| {
                            plan.complete.contains(dir)
                                && !changed.iter().any(|path| path.starts_with(dir))
                        })
                })
        });
        self.active.retain(|dir| {
            if !reset && plan.paths.contains(dir) {
                return true;
            }
            let _ = watcher.unwatch(dir);
            false
        });
        let mut added = false;
        for path in plan.paths {
            if self.active.contains(&path) {
                continue;
            }
            if watcher.watch(&path, mode).is_ok() {
                registered(&path);
                self.active.insert(path);
                added = true;
            } else {
                plan.complete.retain(|root| !path.starts_with(root));
            }
        }
        // A directory can appear between enumeration and registration.
        // Verify the listing under live watches before granting coverage.
        if !recursive && added {
            return true;
        }
        for (root, request) in desired {
            if !self.leases.contains_key(root)
                && request
                    .roots
                    .iter()
                    .all(|dir| plan.complete.contains(dir) && local_filesystem(dir))
                && let Some(lease) = Lease::start(&request.enrollment, Side::Metadata)
            {
                self.leases.insert(root.clone(), lease);
            }
        }
        false
    }
}

// The worker reconciles the latest desired set. No filesystem call
// runs with the shared lock held, and at most one wakeup can be pending.
struct MetadataWatches {
    limits: Limits,
    changes: Arc<PendingPaths>,
    desired: Arc<RwLock<HashMap<PathBuf, MetadataRequest>>>,
    wake: SyncSender<()>,
    _worker: Worker,
    #[cfg(test)]
    installed: Arc<RwLock<HashSet<PathBuf>>>,
}

fn make_watcher(tx: &Sender<StateMsg>) -> Option<MetadataWatches> {
    let limits = Limits::current();
    let desired = Arc::new(RwLock::new(HashMap::new()));
    let pending = Arc::clone(&desired);
    let (wake, rx) = mpsc::sync_channel(1);
    let state = tx.clone();
    let changes = Arc::new(PendingPaths::default());
    let registered = changes.clone();
    let incoming = changes.clone();
    let events = tx.clone();
    let replan = wake.clone();
    let verify = wake.clone();
    let reset = Arc::new(AtomicBool::new(false));
    let lost = reset.clone();
    #[cfg(test)]
    let installed = Arc::new(RwLock::new(HashSet::new()));
    #[cfg(test)]
    let applied = Arc::clone(&installed);
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&stopping);
    let interrupt = wake.clone();
    let worker = Worker::spawn(
        "chevrond-metadata-watches",
        move || {
            stop.store(true, Ordering::Release);
            let _ = interrupt.try_send(());
        },
        move || {
            let Ok(mut watcher) =
                notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    use notify::EventKind;
                    use notify::event::{CreateKind, Flag, ModifyKind, RemoveKind};
                    let event = res.unwrap_or_else(|_| {
                        notify::Event::new(EventKind::Other).set_flag(Flag::Rescan)
                    });
                    if event.need_rescan() {
                        lost.store(true, Ordering::Release);
                        let _ = replan.try_send(());
                    } else if !cfg!(target_os = "macos")
                        && matches!(
                            event.kind,
                            EventKind::Create(CreateKind::Folder)
                                | EventKind::Remove(RemoveKind::Folder)
                                | EventKind::Modify(ModifyKind::Name(_))
                        )
                    {
                        let _ = replan.try_send(());
                    }
                    forward_fs_event(&events, &incoming, event);
                })
            else {
                return;
            };
            let mut backend = MetadataBackend::default();
            while rx.recv().is_ok() && !stopping.load(Ordering::Acquire) {
                let requests = pending
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if backend.reconcile(
                    &mut watcher,
                    &requests,
                    limits.metadata,
                    reset.swap(false, Ordering::AcqRel),
                    |path| {
                        if registered.record([path.to_owned()]) {
                            let _ = state.send(StateMsg::MetadataReady);
                        }
                    },
                ) {
                    let _ = verify.try_send(());
                }
                #[cfg(test)]
                {
                    *applied.write().unwrap() = requests
                        .values()
                        .flat_map(|request| request.roots.iter())
                        .filter(|path| backend.active.contains(*path))
                        .cloned()
                        .collect();
                }
            }
        },
    )
    .ok()?;
    Some(MetadataWatches {
        limits,
        changes,
        desired,
        wake,
        _worker: worker,
        #[cfg(test)]
        installed,
    })
}

/// Spawn the state actor on a named thread. Returns the channel sender plus a
/// worker that drains and joins the actor on drop. The actor owns `db`.
/// Embedded callers use native scans unless they supply a Chevron binary
/// through [`spawn_with_scanner`].
///
/// # Errors
///
/// Returns an error if the scanner executable cannot be located or the
/// actor thread cannot be started.
pub fn spawn(ttl: Duration, db: Connection) -> std::io::Result<(Sender<StateMsg>, Worker)> {
    #[cfg(not(test))]
    if super::require_cli().is_ok() {
        return spawn_with_scanner(ttl, db, true, crate::process::helper_executable()?);
    }
    // A library host need not implement the scanner subcommand.
    spawn_inner(
        ttl,
        db,
        true,
        Arc::new(|workdir, git_dir, _, _| git_scan::compute(workdir, git_dir)),
    )
}

/// Start an embedded actor with an explicit Chevron executable for scanning.
#[doc(hidden)]
pub fn spawn_with_scanner(
    ttl: Duration,
    db: Connection,
    watch: bool,
    executable: PathBuf,
) -> std::io::Result<(Sender<StateMsg>, Worker)> {
    let scan = Arc::new(git_scan::scanner(executable));
    spawn_inner(ttl, db, watch, scan)
}

fn spawn_actor(
    stop: Sender<StateMsg>,
    run: impl FnOnce() + Send + 'static,
) -> std::io::Result<Worker> {
    Worker::spawn(
        "chevrond-state",
        move || {
            // Watchers retain senders, so dropping the caller's sender is insufficient.
            let _ = stop.send(StateMsg::Shutdown);
        },
        run,
    )
}

fn spawn_inner(
    ttl: Duration,
    db: Connection,
    watch: bool,
    scan: GitScan,
) -> std::io::Result<(Sender<StateMsg>, Worker)> {
    let (tx, rx) = mpsc::channel();
    let tx_for_run = tx.clone();
    let handle = spawn_actor(tx.clone(), move || {
        let watcher = if watch {
            make_watcher(&tx_for_run)
        } else {
            None
        };
        let mut state = State::with_scan(watcher, db, scan);
        state.events = Some(tx_for_run.clone());
        if watch {
            state.worktree_watches = WorktreeWatches::spawn(tx_for_run);
        }
        run_inner(rx, ttl, state);
    })?;
    Ok((tx, handle))
}

/// Serializes lifecycle admission with graceful shutdown. Closing the
/// gate waits for active senders, then the lifecycle layer enqueues the
/// shutdown message. Live replies and spool deletion depend on a commit
/// receipt from the actor.
#[derive(Default)]
pub struct Intake {
    closed: RwLock<bool>,
}

impl Intake {
    /// Queue `msg`. `false`: the actor will not see it.
    pub fn send(&self, tx: &Sender<StateMsg>, msg: StateMsg) -> bool {
        let closed = self.closed.read().unwrap_or_else(PoisonError::into_inner);
        !*closed && tx.send(msg).is_ok()
    }

    /// Close for good. Returns once no accepted message is still on
    /// its way into the queue.
    pub fn close(&self) {
        *self.closed.write().unwrap_or_else(PoisonError::into_inner) = true;
    }
}

/// Open the commands database at `dir/commands.db`, apply the schema,
/// and return a write-mode connection. WAL + `synchronous=NORMAL`
/// keeps per-event writes well under a millisecond on SSD while still
/// letting concurrent readers (Phase 2's `chevron history`) see
/// committed rows.
///
/// # Errors
///
/// Returns the underlying [`rusqlite::Error`] if the directory isn't
/// writable, the file is corrupt, or the schema-application fails.
pub fn open_db(dir: &Path) -> rusqlite::Result<Connection> {
    let path = dir.join(paths::DB_FILE);
    let conn = Connection::open(&path)?;
    apply_schema(&conn)?;
    Ok(conn)
}

/// Bring the history recorded under `legacy_dir` — the runtime
/// directory, where the database lived before the state directory
/// existed — into `dir`, once: only while `dir` has no database yet.
/// The copy is a `VACUUM INTO` (so rows still in the write-ahead log
/// come along), verified before it is renamed into place; the original
/// stays where it is.
///
/// # Errors
///
/// Returns the error that stopped the copy. The target remains absent
/// so daemon startup can retry the import.
pub fn import_legacy_db(legacy_dir: &Path, dir: &Path) -> std::io::Result<()> {
    let source = legacy_dir.join(paths::DB_FILE);
    let target = dir.join(paths::DB_FILE);
    if legacy_dir == dir || target.exists() || !source.exists() {
        return Ok(());
    }
    let staging = dir.join(format!("{}.import", paths::DB_FILE));
    let Some(staging_sql) = staging.to_str() else {
        return Err(std::io::Error::other("state directory is not valid UTF-8"));
    };
    let _ = std::fs::remove_file(&staging);
    let copy = || -> rusqlite::Result<String> {
        // Never with the CREATE flag: where only the write-ahead log is
        // left of a database, SQLite would create an empty main file
        // and then delete the log as stale — the last copy of its rows.
        let src = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        src.execute("VACUUM INTO ?1", [staging_sql])?;
        drop(src);
        Connection::open_with_flags(&staging, OpenFlags::SQLITE_OPEN_READ_ONLY)?.query_row(
            "PRAGMA integrity_check",
            [],
            |r| r.get(0),
        )
    };
    match copy() {
        Ok(verdict) if verdict == "ok" => std::fs::rename(&staging, &target),
        outcome => {
            let _ = std::fs::remove_file(&staging);
            Err(std::io::Error::other(match outcome {
                Ok(verdict) => format!("the copy failed its integrity check: {verdict}"),
                Err(e) => e.to_string(),
            }))
        }
    }
}

/// Test-only counterpart to [`open_db`] that opens an in-memory DB. The
/// resulting connection is only usable from the thread that holds it,
/// which matches the state actor's ownership model.
///
/// # Errors
///
/// Returns the underlying [`rusqlite::Error`] if the in-memory DB
/// can't be initialised — should be impossible in practice but the
/// signature matches [`open_db`] for symmetry.
#[cfg(test)]
pub fn open_memory_db() -> rusqlite::Result<Connection> {
    let conn = Connection::open_in_memory()?;
    apply_schema(&conn)?;
    Ok(conn)
}

/// Current commands-db schema version. Bumped whenever the on-disk
/// shape changes incompatibly enough that older history-CLI builds
/// might misinterpret rows. v1 → v2 added Phase 4 output-capture
/// columns; the migration is metadata-only (ALTER TABLE ADD COLUMN
/// with defaults) so existing rows preserve their original meaning.
pub const CURRENT_SCHEMA_VERSION: &str = "2";

fn apply_schema(conn: &Connection) -> rusqlite::Result<()> {
    // WAL gives concurrent readers + one writer with no journal-file
    // contention. synchronous=NORMAL can lose recent commits on power
    // loss, even though committed events survive a daemon process crash.
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', '1');

        CREATE TABLE IF NOT EXISTS commands (
            id           TEXT PRIMARY KEY,
            session_id   TEXT NOT NULL,
            hostname     TEXT NOT NULL,
            cwd          TEXT NOT NULL,
            cmd          TEXT NOT NULL,
            started_at   INTEGER NOT NULL,
            finished_at  INTEGER,
            duration_ms  INTEGER,
            exit_status  INTEGER
        );

        CREATE TABLE IF NOT EXISTS pending_command_ends (
            id TEXT PRIMARY KEY,
            finished_at INTEGER NOT NULL,
            duration_ms INTEGER NOT NULL,
            exit_status INTEGER NOT NULL,
            output_bytes INTEGER,
            output_truncated INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_commands_cwd          ON commands(cwd);
        CREATE INDEX IF NOT EXISTS idx_commands_started_at   ON commands(started_at);
        CREATE INDEX IF NOT EXISTS idx_commands_exit_status  ON commands(exit_status);",
    )?;
    migrate_v1_to_v2(conn)?;
    Ok(())
}

/// Add the Phase 4 output-capture columns and bump `schema_version`
/// to `'2'`. Idempotent — re-running on a v2 DB is a no-op because
/// we detect the stored version FIRST rather than try/catch the
/// `ALTER TABLE` statements (older `rusqlite` versions surface
/// column-already-exists as a `SqliteFailure` that's awkward to
/// filter cleanly).
fn migrate_v1_to_v2(conn: &Connection) -> rusqlite::Result<()> {
    let version: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "1".to_string());
    if version == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }
    // SQLite ALTER TABLE ADD COLUMN is metadata-only (no table
    // rewrite) so this is fast even on large commands tables.
    // `output_bytes` is NULL for rows captured pre-Phase-4 or
    // commands run without `chcap` — meaning "no output captured".
    // `output_truncated` defaults to 0 (i.e. "not truncated") so
    // existing rows have well-defined values for the new column.
    conn.execute_batch(
        "ALTER TABLE commands ADD COLUMN output_bytes INTEGER;
         ALTER TABLE commands ADD COLUMN output_truncated INTEGER NOT NULL DEFAULT 0;
         UPDATE meta SET value = '2' WHERE key = 'schema_version';",
    )?;
    Ok(())
}

/// Spawn the state actor WITHOUT a real `notify` watcher. Logical watch
/// tracking still happens (so LRU eviction and [`StateMsg::FsEvent`]
/// invalidation work), but no `notify` resources are created — the caller
/// drives invalidation by sending `FsEvent` itself. Used by unit tests and
/// by the daemon-backed e2e harness, where injecting every event keeps the
/// event → redraw timing deterministic instead of racing real FS events.
///
/// # Errors
///
/// Returns an error if the state-actor thread fails to spawn.
#[cfg(test)]
pub(super) fn spawn_no_watcher(
    ttl: Duration,
    db: Connection,
) -> std::io::Result<(Sender<StateMsg>, Worker)> {
    spawn_inner(
        ttl,
        db,
        false,
        Arc::new(|workdir, git_dir, _, _| git_scan::compute(workdir, git_dir)),
    )
}

#[cfg(kani)]
mod proofs {
    use super::{
        Duration, RepoStatus, Response, ScanHistory, TTL, advance_barrier, cache_is_fresh,
        cached_prompt, can_install_scan, can_recheck, command_before_dispatch, covers_prompt,
        scan_after, scan_wait_budget, snapshot_revoked,
    };
    use crate::daemon::MAX_PROMPT_WAIT;
    use std::path::Path;

    #[kani::proof]
    #[kani::unwind(10)]
    fn scan_history_keeps_the_last_eight() {
        // Before the ring fills, next is the first free slot. Once full,
        // next is the oldest sample and can be at any position.
        let len: usize = kani::any();
        let next: usize = kani::any();
        kani::assume(len <= 8 && next < 8 && (len == 8 || next == len));
        let duration = || {
            let nanos: u32 = kani::any();
            kani::assume(nanos < 1_000_000_000);
            Duration::new(kani::any(), nanos)
        };
        let samples = std::array::from_fn(|_| duration());
        let mut history = ScanHistory {
            git_dir: "a".into(),
            samples,
            len,
            next,
        };
        let elapsed = duration();
        if kani::any() {
            history.record(Path::new("b"), elapsed);
            assert_eq!(history.git_dir.as_os_str(), "b");
            assert_eq!(history.len, 1);
            assert_eq!(history.next, 1);
            assert_eq!(history.samples[0], elapsed);
        } else {
            history.record(Path::new("a"), elapsed);
            assert_eq!(history.git_dir.as_os_str(), "a");
            assert_eq!(history.len, if len == 8 { 8 } else { len + 1 });
            assert_eq!(history.next, if next == 7 { 0 } else { next + 1 });
            assert_eq!(history.samples[next], elapsed);
            for i in 0..len {
                if i != next {
                    assert_eq!(history.samples[i], samples[i]);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn scan_history_ranks_recent_samples() {
        // Give the verifier a concrete slice length for each sort.
        for len in 0..=8 {
            // Eight ranks represent every ordering of eight durations, including
            // ties. Unused slots are arbitrary so reading them can change the result.
            let ranks: [u8; 8] = kani::any();
            let history = ScanHistory {
                git_dir: "a".into(),
                samples: ranks.map(|r| Duration::from_secs(u64::from(r & 7))),
                len,
                next: if len == 8 {
                    kani::any::<usize>() % 8
                } else {
                    len
                },
            };
            assert_eq!(history.estimate(Path::new("b")), None);
            let estimate = history.estimate(Path::new("a"));
            if len == 0 {
                assert_eq!(estimate, None);
                continue;
            }
            // Characterize the rank by counting, independently of selection.
            let value = estimate.unwrap();
            let mut slower = 0;
            let mut at_least = 0;
            for &sample in &history.samples[..len] {
                slower += usize::from(sample > value);
                at_least += usize::from(sample >= value);
            }
            let rank = if len < 4 { 1 } else { 2 };
            assert!(slower < rank && rank <= at_least);
        }
    }

    #[kani::proof]
    fn git_cache_admission() {
        // Only ordering matters. Symbolic ticks cover all orderings of
        // Instant values, including ties, without reading a system clock.
        let started: u64 = kani::any();
        let invalidated: Option<u64> = kani::any();
        let cached: Option<u64> = kani::any();
        let evicted: Option<u64> = kani::any();
        let notification: Option<u64> = kani::any();
        let git_dir_changed = kani::any();
        let tracked = can_install_scan(started, invalidated, cached, git_dir_changed);
        let standalone = scan_after(started, evicted.max(notification)) && tracked;

        // Compute the earliest admissible tick independently. Widen before
        // adding one so even a cutoff at u64::MAX has a successor.
        let after = |cutoff: Option<u64>| cutoff.map_or(0, |at| u128::from(at) + 1);
        let earliest = after(invalidated).max(u128::from(cached.unwrap_or(0)));
        let start = u128::from(started);
        assert_eq!(tracked, !git_dir_changed && start >= earliest);
        assert_eq!(
            standalone,
            !git_dir_changed && start >= earliest.max(after(evicted)).max(after(notification))
        );
    }

    #[kani::proof]
    fn delayed_event_preserves_barriers() {
        let dispatch: u64 = kani::any();
        let previous: Option<u64> = kani::any();
        let cached: Option<u64> = kani::any();
        let event: u64 = kani::any();
        let start: u64 = kani::any();
        let verified: bool = kani::any();
        kani::assume(dispatch <= event && dispatch <= start);
        let eligible = can_recheck(dispatch, previous, cached);
        let cutoff = if !eligible {
            event
        } else if verified {
            dispatch
        } else {
            event.max(start)
        };
        assert_eq!(
            eligible,
            previous.is_none_or(|at| at <= dispatch) && cached.is_none_or(|at| at <= dispatch)
        );
        if eligible {
            assert!(previous.is_none_or(|at| at <= cutoff));
            assert!(cached.is_none_or(|at| !scan_after(at, Some(cutoff))));
        }
        if can_install_scan(start, Some(cutoff), cached, false) && start <= event {
            assert!(verified && eligible && start > dispatch);
        }
    }

    #[kani::proof]
    fn cache_freshness_and_fallback() {
        let seconds: u64 = kani::any();
        let nanos: u32 = kani::any();
        kani::assume(nanos < 1_000_000_000);
        let age = Duration::new(seconds, nanos);
        let started: u64 = kani::any();
        let edit: Option<u64> = kani::any();
        let metadata: Option<u64> = kani::any();
        let command: Option<u64> = kani::any();

        // The actor records all three events in last_invalidated. Metadata
        // and commands also have individual barriers against fallback.
        let last = edit.max(metadata).max(command);
        let invalidated = !scan_after(started, last);
        let metadata_since: Option<u64> = kani::any();
        let worktree_since: Option<u64> = kani::any();
        let covered =
            super::super::watch_limits::covered_before(metadata_since, worktree_since, started);
        let response = cached_prompt(
            &RepoStatus::default(),
            age,
            TTL,
            invalidated,
            covered,
            || snapshot_revoked(started, metadata, command),
        );

        // Check the production windows in integer nanoseconds and classify
        // each event independently, including events tied with scan start.
        let elapsed = u128::from(seconds) * 1_000_000_000 + u128::from(nanos);
        let since_scan = |event: Option<u64>| event.is_some_and(|at| at >= started);
        let safe = !since_scan(metadata) && !since_scan(command);
        let fresh = safe && !since_scan(edit) && elapsed < 100_000_000;
        let continuous =
            matches!((metadata_since, worktree_since), (Some(a), Some(b)) if a.max(b) < started);
        let usable = safe && (elapsed < 30_000_000_000 || (continuous && !since_scan(edit)));
        assert_eq!(cache_is_fresh(age, TTL, invalidated), fresh);
        assert_eq!(matches!(response, Response::Status(Some(_))), fresh);
        assert_eq!(matches!(response, Response::Recent(_)), usable && !fresh);
        assert_eq!(matches!(response, Response::Refreshing(None)), !usable);
    }

    #[kani::proof]
    fn command_clock_rejects_pre_command_dispatch() {
        // The command ended at or after the wall sample at dispatch.
        // Model one clock step of either sign, before or after the command.
        // In the first case the command-to-request interval is reliable;
        // in the second, the dispatch-to-command interval is reliable.
        let sample = || u128::from(kani::any::<u64>());
        let end = sample();
        let dispatch = sample();
        let now = sample();
        let elapsed = sample();
        let joins = command_before_dispatch(end, dispatch, now, elapsed);
        let before_step = dispatch <= end + 1_000;
        let after_step = now <= end + elapsed + 1_000;
        if before_step || after_step {
            assert!(!joins);
        }
        assert_eq!(
            joins,
            dispatch > end + 1_000 && now > end + elapsed + 1_000 && now <= end + 100_000
        );
    }

    #[kani::proof]
    fn shared_scan_respects_command_and_metadata() {
        // A later arrival may describe an earlier command. The actor has
        // also seen zero or more independent watcher events.
        let command: u64 = kani::any();
        let previous: Option<u64> = kani::any();
        let event: Option<u64> = kani::any();
        let started: u64 = kani::any();
        let requested: u64 = kani::any();
        kani::assume(command <= requested);
        let stamp: u8 = kani::any();
        let observed: u8 = kani::any();
        let last = advance_barrier(previous.max(event), command);
        let accepted = can_install_scan(started, Some(last), None, false)
            && covers_prompt(started, requested, &stamp, Some(&observed));
        let after_commands = started > command && previous.is_none_or(|t| started > t);
        let valid = after_commands && event.is_none_or(|t| started > t);
        assert_eq!(
            accepted,
            valid && (started >= requested || stamp == observed)
        );
        assert_eq!(
            scan_after(started, Some(advance_barrier(previous, command))),
            after_commands
        );
        // A caller without a command marker still needs request ordering.
        assert_eq!(
            covers_prompt(started, requested, &stamp, None),
            started >= requested
        );
    }

    #[kani::proof]
    fn shared_prompt_scan_admission_and_wait() {
        let limit_ns: u64 = kani::any();
        kani::assume(u128::from(limit_ns) <= MAX_PROMPT_WAIT.as_nanos());
        let limit = Duration::from_nanos(limit_ns);
        let duration = || {
            let nanos: u32 = kani::any();
            kani::assume(nanos < 1_000_000_000);
            Duration::new(kani::any(), nanos)
        };
        let estimate = kani::any::<bool>().then(duration);
        let elapsed = duration();
        // Only command prompts can join. They have no fallback counts,
        // so a worker that fits gets the full remaining budget. Compare
        // the subtraction in production with addition, including overflow.
        let wait = scan_wait_budget(limit, estimate, Some((elapsed, true)), true);
        let fits = estimate.is_none_or(|scan| scan <= elapsed.saturating_add(limit));
        assert_eq!(wait, (limit_ns > 0 && fits).then_some(limit));
    }

    #[kani::proof]
    fn prompt_scan_admission_and_wait() {
        let limit_ns: u64 = kani::any();
        kani::assume(u128::from(limit_ns) <= MAX_PROMPT_WAIT.as_nanos());
        let estimate: Option<u64> = kani::any();
        let elapsed: Option<u64> = kani::any();
        let needs_counts = kani::any();
        let wait = scan_wait_budget(
            Duration::from_nanos(limit_ns),
            estimate.map(Duration::from_nanos),
            elapsed.map(|ns| (Duration::from_nanos(ns), false)),
            needs_counts,
        );

        // Compare Duration arithmetic with integer nanoseconds. An absent
        // running scan is equivalent to one that has already finished.
        let limit = u128::from(limit_ns);
        let scan = u128::from(estimate.unwrap_or(0));
        let spent = u128::from(elapsed.unwrap_or(u64::MAX));
        let required = 2 * scan - spent.min(scan);
        assert_eq!(wait.is_some(), limit > 0 && required <= limit);
        if let Some(wait) = wait {
            let wait = wait.as_nanos();
            assert!(wait > 0 && wait <= limit);
            if needs_counts || estimate.is_none() {
                assert_eq!(wait, limit);
            } else {
                let padded = required + required / 2;
                assert_eq!(wait, padded.max(100_000_000).min(limit));
            }
        }
    }
}

#[cfg(test)]
mod model_tests;

#[cfg(test)]
mod stalled_worker_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segments::git::RepoStatus;

    fn fixture(branch: &str) -> RepoStatus {
        RepoStatus {
            repo_name: "chevron".to_string(),
            branch: branch.to_string(),
            detached: false,
            state: None,
            staged: 0,
            modified: 0,
            untracked: 0,
            conflicted: 0,
            ahead: 0,
            behind: 0,
            stashed: 0,
        }
    }

    #[test]
    fn status_cache_misses_when_the_worktree_points_to_a_different_gitdir() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = Path::new("/repo");
        let old_git_dir = workdir.join("old.git");
        state.insert(workdir, &old_git_dir, fixture("main"), Instant::now());
        assert!(state.get(workdir, &old_git_dir, test_ttl()).is_some());
        assert!(
            state
                .get(workdir, &workdir.join("new.git"), test_ttl())
                .is_none()
        );
    }

    #[test]
    fn restoring_a_git_directory_does_not_revive_fallback_counts() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = Path::new("/repo");
        let original = workdir.join("old.git");
        let started = Instant::now();
        assert!(state.insert(workdir, &original, fixture("main"), started));
        // The two discoveries can have identical metadata stamps. No
        // filesystem notification or new scan has arrived in between.
        let switched = started + Duration::from_millis(1);
        state.observe_git_dir(
            &workdir.join("new.git"),
            workdir,
            switched,
            &workdir.join("new.git"),
        );
        let restored = switched + Duration::from_millis(1);
        state.observe_git_dir(&original, workdir, restored, &original);
        assert_eq!(
            state.prompt_status_at(workdir, &original, ("main", false), TTL, restored),
            Response::Refreshing(None)
        );
    }

    #[test]
    fn old_completion_cannot_take_back_the_metadata_watch() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = Path::new("/repo");
        let original = workdir.join("old.git");
        let replacement = workdir.join("new.git");
        let started = Instant::now();
        state.register_watch(&original, workdir, started, &original);
        let switched = started + Duration::from_millis(1);
        state.register_watch(&replacement, workdir, switched, &replacement);
        assert!(!state.insert_at(
            workdir,
            &original,
            fixture("main"),
            started,
            MetadataStamp::default(),
            switched
        ));
        assert_eq!(state.watches[workdir].git_dir, replacement);
        let scanned = switched + Duration::from_millis(1);
        state.invalidate_at(
            &[replacement.join("HEAD")],
            scanned + Duration::from_millis(1),
        );
        assert!(!state.insert_at(
            workdir,
            &replacement,
            fixture("main"),
            scanned,
            MetadataStamp::default(),
            scanned + Duration::from_millis(2)
        ));
        let restored = scanned + Duration::from_millis(3);
        state.register_watch(&original, workdir, restored, &original);
        assert!(!state.insert_at(
            workdir,
            &original,
            fixture("main"),
            started,
            MetadataStamp::default(),
            restored
        ));
    }

    #[test]
    fn prompt_only_reuses_snapshots_for_the_same_gitdir_and_head() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let status = fixture("main");
        let started = Instant::now();
        assert!(state.insert(&workdir, &git_dir, status.clone(), started));
        assert_eq!(
            state.prompt_status(&workdir, &git_dir, ("main", false), Duration::ZERO),
            Response::Recent(status.clone())
        );
        assert_eq!(
            state.prompt_status(&workdir, &git_dir, ("other", false), test_ttl()),
            Response::Refreshing(None)
        );
        assert_eq!(
            state.prompt_status(&workdir, &git_dir, ("main", true), Duration::ZERO),
            Response::Refreshing(None)
        );
        assert_eq!(
            state.prompt_status(
                &workdir,
                &workdir.join("other.git"),
                ("main", false),
                Duration::ZERO
            ),
            Response::Refreshing(None)
        );
        state.invalidate_for_event_paths(&[git_dir.join("HEAD")]);
        assert!(state.get(&workdir, &git_dir, test_ttl()).is_none());
        assert_eq!(
            state.prompt_status(&workdir, &git_dir, ("main", false), test_ttl()),
            Response::Refreshing(None)
        );
        assert!(!state.insert(&workdir, &git_dir, fixture("outdated"), started));
    }

    #[test]
    fn native_watches_allow_an_aged_fallback_only_until_coverage_is_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = crate::segments::testutil::init_repo(&root);
        let git = repo.path();
        repo.config()
            .unwrap()
            .set_str("core.excludesFile", ".ignore-local")
            .unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut state = State::new(make_watcher(&tx), open_memory_db().unwrap());
        state.worktree_watches = WorktreeWatches::spawn(tx);
        let status = fixture("main");
        let deadline = Instant::now() + Duration::from_secs(5);
        // Registration happens off-thread. Only a scan started after both
        // native workers finish can survive the synthetic clock advance.
        let later = loop {
            let start = Instant::now();
            assert!(state.insert(&root, git, status.clone(), start));
            let later = start + MAX_STALE_AGE + Duration::from_secs(1);
            if state.prompt_status_at(&root, git, ("main", false), TTL, later)
                == Response::Recent(status.clone())
            {
                break later;
            }
            assert!(
                Instant::now() < deadline,
                "native watches never permitted an aged fallback"
            );
            std::thread::yield_now();
        };
        assert!(state.get(&root, git, Duration::ZERO).is_none());
        state.worktree_watches = None;
        assert_eq!(
            state.prompt_status_at(&root, git, ("main", false), TTL, later),
            Response::Refreshing(None)
        );
    }

    #[test]
    fn aged_fallback_requires_uninterrupted_coverage_for_the_current_enrollment() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let root = PathBuf::from("/example");
        let git = root.join(".git");
        let status = fixture("main");
        let before = Instant::now();
        state.ensure_watch(&git, &root, before, &git);
        let enrollment = Arc::downgrade(&state.watches[&root].coverage);
        let _metadata = Lease::start(&enrollment, Side::Metadata).unwrap();
        let reply = |state: &mut State, start| {
            state.prompt_reply_at(&root, &git, ("main", false), TTL, start + MAX_STALE_AGE)
        };
        let install = |state: &mut State, start| {
            assert!(state.install_at(
                &root,
                &git,
                status.clone(),
                start,
                MetadataStamp::default(),
                start
            ));
        };
        install(&mut state, before);
        assert_eq!(
            reply(&mut state, before).0.status,
            Response::Refreshing(None)
        );
        let tree = Lease::start(&enrollment, Side::Worktree).unwrap();
        assert_eq!(
            reply(&mut state, before).0.status,
            Response::Refreshing(None)
        );
        let scan = Instant::now();
        install(&mut state, scan);
        let (response, waiting) = reply(&mut state, scan);
        assert_eq!(response.status, Response::Recent(status.clone()));
        let waiting = waiting.unwrap();
        assert!(waiting.upgrade().is_some());
        drop(tree);
        assert!(waiting.upgrade().is_none());
        let _again = Lease::start(&enrollment, Side::Worktree).unwrap();
        assert_eq!(reply(&mut state, scan).0.status, Response::Refreshing(None));
        let updated = Instant::now();
        install(&mut state, updated);
        let waiting = reply(&mut state, updated).1.unwrap();
        state.worktree_edited(root.clone(), updated);
        assert!(waiting.upgrade().is_none());
        assert_eq!(
            reply(&mut state, updated).0.status,
            Response::Refreshing(None)
        );
        assert_eq!(
            state.prompt_status_at(&root, &git, ("main", false), TTL, updated + TTL),
            Response::Recent(status.clone())
        );
        state.evict_lru();
        let after = Instant::now();
        install(&mut state, after);
        assert!(Lease::start(&enrollment, Side::Worktree).is_none());
        assert_eq!(
            reply(&mut state, after).0.status,
            Response::Refreshing(None)
        );
    }

    #[test]
    fn stats_distinguish_missing_and_late_watches_without_counting_invalidations() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let root = Path::new("/stats");
        let git = root.join(".git");
        let start = Instant::now();
        assert!(state.insert(root, &git, fixture("main"), start));
        let token = Arc::downgrade(&state.watches[root].coverage);
        let _metadata = Lease::start(&token, Side::Metadata).unwrap();
        let ask = |state: &mut State, at, head| {
            state.prompt_reply_at(root, &git, (head, false), TTL, at).0
        };
        let aged = start + MAX_STALE_AGE;
        assert!(
            ask(&mut state, start + TTL, "main")
                .branch_counter
                .is_none()
        );
        assert!(ask(&mut state, aged, "other").branch_counter.is_none());
        let uncovered = ask(&mut state, aged, "main").branch_counter.unwrap();
        let _tree = Lease::start(&token, Side::Worktree).unwrap();
        let late = ask(&mut state, aged, "main").branch_counter.unwrap();
        assert_eq!(state.stats().covered_worktrees, 1);
        assert_eq!(state.stats().branch_uncovered, 0);
        uncovered.fetch_add(1, Ordering::Relaxed);
        assert_eq!(state.stats().branch_uncovered, 1);
        assert_eq!(state.stats().branch_late, 0);
        late.fetch_add(1, Ordering::Relaxed);
        let next = Instant::now();
        assert!(state.insert(root, &git, fixture("main"), next));
        let later = next + MAX_STALE_AGE;
        assert!(matches!(
            ask(&mut state, later, "main").status,
            Response::Recent(_)
        ));
        state.worktree_edited(root.to_owned(), next);
        assert!(ask(&mut state, later, "main").branch_counter.is_none());
        state.invalidate_worktree(root.to_owned(), next);
        assert!(ask(&mut state, later, "main").branch_counter.is_none());
        let snapshot = state.stats();
        assert_eq!(snapshot.aged_offered, 1);
        assert_eq!(snapshot.aged_uncovered, 1);
        assert_eq!(snapshot.aged_late, 1);
        assert_eq!(snapshot.branch_late, 1);
        assert_eq!(state.stats(), snapshot);
        state.evict_lru();
        assert_eq!(state.stats().cached_worktrees, 0);
        assert_eq!(state.stats().covered_worktrees, 0);
        assert_eq!(state.stats().aged_offered, 1);
    }

    #[test]
    fn prompt_freshness_and_fallback_end_at_their_exact_cutoffs() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let status = fixture("main");
        let stored = Instant::now();
        assert!(state.insert_at(
            &workdir,
            &git_dir,
            status.clone(),
            stored,
            MetadataStamp::default(),
            stored
        ));
        let tick = Duration::from_nanos(1);
        for (age, expected) in [
            (
                TTL.checked_sub(tick).unwrap(),
                Response::Status(Some(status.clone())),
            ),
            (TTL, Response::Recent(status.clone())),
            (
                MAX_STALE_AGE.checked_sub(tick).unwrap(),
                Response::Recent(status),
            ),
            (MAX_STALE_AGE, Response::Refreshing(None)),
        ] {
            assert_eq!(
                state.prompt_status_at(&workdir, &git_dir, ("main", false), TTL, stored + age),
                expected,
                "age {age:?}"
            );
        }
    }

    /// A refresh that reproduces the served counts must not wake live
    /// shells: the repaint would redraw an identical prompt.
    #[test]
    fn identical_refresh_after_invalidation_does_not_broadcast() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let status = fixture("main");
        let (sender, events) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        state.add_subscriber(Subscriber {
            sender,
            cwd_filter: None,
            shell_cwd: None,
        });
        state.observe_git_dir(&git_dir, &workdir, Instant::now(), &git_dir);
        assert!(state.insert(&workdir, &git_dir, status.clone(), Instant::now()));
        state.invalidate_worktree(workdir.clone(), Instant::now());
        while events.try_recv().is_ok() {}
        state.pending_broadcasts.clear();

        state.refreshing.insert(workdir.clone());
        state.finish_refresh(
            workdir,
            &git_dir,
            Instant::now(),
            MetadataStamp::default(),
            Some(status),
        );
        assert!(events.try_recv().is_err(), "identical refresh broadcast");
        assert!(
            state.pending_broadcasts.is_empty(),
            "identical refresh queued a broadcast"
        );
    }

    /// A working-tree edit refreshes the snapshot behind the prompt and keeps
    /// serving it; a Git metadata change stops serving it at once.
    #[test]
    fn worktree_edits_keep_the_snapshot_but_metadata_changes_drop_it() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let status = fixture("main");
        let stored = Instant::now();
        state.observe_git_dir(&git_dir, &workdir, stored, &git_dir);
        assert!(state.insert_at(
            &workdir,
            &git_dir,
            status.clone(),
            stored,
            MetadataStamp::default(),
            stored
        ));
        state.worktree_edited(workdir.clone(), stored);
        assert!(state.get(&workdir, &git_dir, test_ttl()).is_none());
        let aged = stored + TTL + Duration::from_millis(1);
        for now in [stored, aged] {
            assert_eq!(
                state.prompt_status_at(&workdir, &git_dir, ("main", false), TTL, now),
                Response::Recent(status.clone())
            );
        }
        state.invalidate_worktree(workdir.clone(), stored);
        for now in [stored, aged] {
            assert_eq!(
                state.prompt_status_at(&workdir, &git_dir, ("main", false), TTL, now),
                Response::Refreshing(None)
            );
        }
    }

    /// A prompt that asked while the snapshot was invalidated showed the
    /// branch without counts. An identical refresh must still repaint it.
    #[test]
    fn identical_refresh_repaints_a_prompt_shown_without_counts() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let status = fixture("main");
        let (sender, events) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        state.add_subscriber(Subscriber {
            sender,
            cwd_filter: None,
            shell_cwd: None,
        });
        state.observe_git_dir(&git_dir, &workdir, Instant::now(), &git_dir);
        assert!(state.insert(&workdir, &git_dir, status.clone(), Instant::now()));
        state.invalidate_worktree(workdir.clone(), Instant::now());
        let (reply, response) = mpsc::channel();
        let (tx, _rx) = mpsc::channel();
        state.request_prompt_status(
            StateMsg::GetPromptStatus {
                workdir: workdir.clone(),
                git_dir: git_dir.clone(),
                branch: "main".into(),
                detached: false,
                stamp: MetadataStamp::default(),
                command_end_us: None,
                reply,
                snapshot_ready: mpsc::channel().0,
                deadline: Instant::now(),
                tx,
            },
            TTL,
        );
        assert_eq!(
            response.try_recv().unwrap().status,
            Response::Refreshing(None)
        );
        while events.try_recv().is_ok() {}
        state.pending_broadcasts.clear();
        state.last_broadcast.clear();

        // The queued refresh is the one that finishes.
        state.refresh_queue.clear();
        state.refreshing.insert(workdir.clone());
        let pending = state.finish_refresh(
            workdir.clone(),
            &git_dir,
            Instant::now(),
            MetadataStamp::default(),
            Some(status.clone()),
        );
        assert!(pending.is_empty());
        assert!(
            events.try_recv().is_ok(),
            "the countless prompt was not repainted"
        );

        // The debt is paid: the next identical refresh stays quiet.
        state.last_broadcast.clear();
        state.refreshing.insert(workdir.clone());
        let _ = state.finish_refresh(
            workdir,
            &git_dir,
            Instant::now(),
            MetadataStamp::default(),
            Some(status),
        );
        assert!(
            events.try_recv().is_err(),
            "identical refresh broadcast twice"
        );
    }

    #[test]
    fn duplicate_prompt_refreshes_share_a_queue_entry() {
        let mut state = State::new(None, open_memory_db().unwrap());
        // Saturate the workers so the actor's queue stays observable.
        state
            .refreshing
            .extend((0..MAX_REFRESHES).map(|id| PathBuf::from(id.to_string())));
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let (tx, _rx) = mpsc::channel();
        let mut receivers = Vec::new();
        for _ in 0..3 {
            let (reply, receiver) = mpsc::channel();
            receivers.push(receiver);
            state.queue_refresh(
                GitRefresh {
                    workdir: tmp.path().to_path_buf(),
                    common_dir: repo.path().to_path_buf(),
                    git_dir: repo.path().to_path_buf(),
                    tx: tx.clone(),
                },
                Some(ColdWaiter {
                    join_stamp: None,
                    deadline: Instant::now() + Duration::from_secs(5),
                    requested: Instant::now(),
                    reply,
                }),
            );
        }
        assert_eq!(state.refresh_queue.len(), 1);
        let refresh = state.refresh_queue.pop_front().unwrap();
        state.refreshing.insert(refresh.workdir.clone());
        let status = fixture("main");
        state.finish_refresh(
            refresh.workdir,
            &refresh.git_dir,
            Instant::now(),
            MetadataStamp::default(),
            Some(status.clone()),
        );
        for receiver in receivers {
            assert_eq!(receiver.try_recv().unwrap(), status);
        }
    }

    #[test]
    fn scan_history_discounts_one_slow_scan_and_resets_with_its_git_dir() {
        let ms = Duration::from_millis;
        let (git, other) = (Path::new("/repo/.git"), Path::new("/other/.git"));
        let mut history = ScanHistory::default();
        assert_eq!(history.estimate(git), None);
        // Too few samples to discount one: the slowest decides.
        for elapsed in [ms(20), ms(400), ms(30)] {
            history.record(git, elapsed);
        }
        assert_eq!(history.estimate(git), Some(ms(400)));
        // From four samples on, one outlier is ignored.
        history.record(git, ms(25));
        assert_eq!(history.estimate(git), Some(ms(30)));
        assert_eq!(history.estimate(other), None);
        // Eight later scans push the outlier out of the window.
        for _ in 0..SCAN_HISTORY_LEN {
            history.record(git, ms(10));
        }
        assert_eq!(history.estimate(git), Some(ms(10)));
        // Two slow scans in the window raise the estimate.
        history.record(git, ms(200));
        history.record(git, ms(300));
        assert_eq!(history.estimate(git), Some(ms(200)));
        history.record(other, ms(5));
        assert_eq!(history.estimate(git), None);
        assert_eq!(history.estimate(other), Some(ms(5)));
    }

    #[test]
    fn scan_history_wraps_independently_for_each_worktree() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let now = Instant::now();
        let ms = Duration::from_millis;
        let a = Path::new("/a");
        let b = Path::new("/b");
        let record = |state: &mut State, root: &Path, elapsed| {
            state
                .scan_history
                .entry(root.into())
                .or_default()
                .record(&root.join(".git"), elapsed);
        };
        let budget = |state: &State, root: &Path| {
            state.wait_budget(root, &root.join(".git"), ms(300), now, false, false)
        };
        for elapsed in [600, 600, 20, 20, 20, 20, 20, 20] {
            record(&mut state, a, ms(elapsed));
            record(&mut state, b, ms(120));
        }
        // Both tied slow samples count until the ninth scan displaces one.
        assert_eq!(budget(&state, a), None);
        assert_eq!(budget(&state, b), Some(ms(180)));
        record(&mut state, a, ms(20));
        assert_eq!(budget(&state, a), Some(PROMPT_WAIT_FLOOR));
        assert_eq!(budget(&state, b), Some(ms(180)));
    }

    #[test]
    fn wait_budget_follows_the_scan_history_within_the_limit() {
        let ms = Duration::from_millis;
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let now = Instant::now();
        let budget =
            |state: &State, limit| state.wait_budget(&workdir, &git_dir, limit, now, false, false);
        // No history: wait the whole limit once. No limit: never wait.
        assert_eq!(budget(&state, ms(300)), Some(ms(300)));
        assert_eq!(budget(&state, Duration::ZERO), None);
        let record = |state: &mut State, elapsed| {
            state
                .scan_history
                .entry(workdir.clone())
                .or_default()
                .record(&git_dir, elapsed);
        };
        // Fast scans wait at least the floor, but never past the limit.
        record(&mut state, ms(20));
        assert_eq!(budget(&state, ms(300)), Some(PROMPT_WAIT_FLOOR));
        assert_eq!(budget(&state, ms(50)), Some(ms(50)));
        // Scans that fit get half again as long.
        record(&mut state, ms(120));
        assert_eq!(budget(&state, ms(300)), Some(ms(180)));
        assert_eq!(budget(&state, ms(150)), Some(ms(150)));
        // A scan that cannot land within the limit is not waited for.
        assert_eq!(budget(&state, ms(100)), None);
        // A running scan started too early to answer: its remainder counts.
        state.scan_started.insert(
            workdir.clone(),
            ScanStart {
                dispatched: now.checked_sub(ms(20)).unwrap(),
                ..ScanStart::now()
            },
        );
        assert_eq!(budget(&state, ms(300)), Some(ms(300)));
        // A command with a cutoff before dispatch needs only the remainder.
        state
            .last_invalidated
            .insert(workdir.clone(), now.checked_sub(ms(21)).unwrap());
        assert_eq!(
            state.wait_budget(&workdir, &git_dir, ms(100), now, true, true),
            Some(ms(100))
        );
        state
            .last_invalidated
            .insert(workdir.clone(), now.checked_sub(ms(19)).unwrap());
        assert_eq!(
            state.wait_budget(&workdir, &git_dir, ms(100), now, true, true),
            None
        );
        // The running scan has 100 ms left before the new 120 ms scan.
        assert_eq!(budget(&state, ms(220)), Some(ms(220)));
        assert_eq!(budget(&state, Duration::from_nanos(219_999_999)), None);
        state.scan_started.insert(
            workdir.clone(),
            ScanStart {
                dispatched: now.checked_sub(ms(500)).unwrap(),
                ..ScanStart::now()
            },
        );
        assert_eq!(budget(&state, ms(300)), Some(ms(180)));
    }

    /// Every finished scan counts toward the estimate, including one an
    /// invalidation outdated and one that failed.
    #[test]
    fn rejected_and_failed_scans_join_the_history() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        state.observe_git_dir(&git_dir, &workdir, Instant::now(), &git_dir);
        let started = Instant::now()
            .checked_sub(Duration::from_millis(40))
            .unwrap();
        state.refreshing.insert(workdir.clone());
        state.invalidate_worktree(workdir.clone(), Instant::now());
        let stamp = MetadataStamp::default();
        state.finish_refresh(
            workdir.clone(),
            &git_dir,
            started,
            stamp.clone(),
            Some(fixture("main")),
        );
        assert!(
            !state.cache.contains_key(&workdir),
            "the outdated scan installed"
        );
        state.refreshing.insert(workdir.clone());
        state.finish_refresh(workdir.clone(), &git_dir, started, stamp, None);
        let history = &state.scan_history[&workdir];
        assert_eq!(history.len, 2);
        assert!(history.estimate(&git_dir).unwrap() >= Duration::from_millis(40));
    }

    /// After a command, a cached snapshot may predate the command's effects:
    /// even one within the TTL is rescanned, and a missed scan falls back to
    /// the branch without counts. A prompt that waits owes no repaint until
    /// it reports the miss; one that cannot wait owes it at once.
    #[test]
    fn a_prompt_without_safe_cached_counts_keeps_the_scan_deadline() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        state.observe_git_dir(&git_dir, &workdir, Instant::now(), &git_dir);
        assert!(state.insert(&workdir, &git_dir, fixture("main"), Instant::now()));
        // A fast history permits a short wait when cached counts are safe.
        state
            .scan_history
            .entry(workdir.clone())
            .or_default()
            .record(&git_dir, Duration::from_millis(20));
        let deadline = Instant::now() + Duration::from_millis(300);
        let ask = |state: &mut State, branch: &str, after_command: bool| {
            let (reply, response) = mpsc::channel();
            let (tx, _rx) = mpsc::channel();
            state.request_prompt_status(
                StateMsg::GetPromptStatus {
                    workdir: workdir.clone(),
                    git_dir: git_dir.clone(),
                    branch: branch.into(),
                    detached: false,
                    stamp: MetadataStamp::default(),
                    command_end_us: after_command.then_some(0),
                    reply,
                    snapshot_ready: mpsc::channel().0,
                    deadline,
                    tx,
                },
                Duration::from_mins(1),
            );
            let PromptReply { status, wait, .. } = response.try_recv().unwrap();
            (status, wait.map(|wait| wait.deadline))
        };
        let (fresh, wait) = ask(&mut state, "main", false);
        assert_eq!(fresh, Response::Status(Some(fixture("main"))));
        assert_eq!(wait, None);
        assert!(!state.owed_redraws.contains(&workdir));
        let (switched, wait) = ask(&mut state, "other", false);
        assert_eq!(switched, Response::Refreshing(None));
        assert_eq!(wait, Some(deadline), "another shell changed branches");
        let (after, wait) = ask(&mut state, "main", true);
        assert_eq!(after, Response::Refreshing(None));
        assert_eq!(wait, Some(deadline), "a command needs fresh counts");
        assert!(!state.owed_redraws.contains(&workdir));
        // History that rules out waiting leaves the prompt countless at once.
        for _ in 0..SCAN_HISTORY_LEN {
            state
                .scan_history
                .entry(workdir.clone())
                .or_default()
                .record(&git_dir, Duration::from_secs(1));
        }
        let (hopeless, wait) = ask(&mut state, "main", true);
        assert_eq!(hopeless, Response::Refreshing(None));
        assert_eq!(wait, None);
        assert!(state.owed_redraws.contains(&workdir));
    }

    /// A prompt that waited and fell back is repainted by the next install,
    /// or at once when a scan started after its request already installed.
    #[test]
    fn a_fallback_reported_after_its_scan_installed_repaints_at_once() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        let (sender, sub_rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        state.add_subscriber(Subscriber {
            sender,
            cwd_filter: None,
            shell_cwd: None,
        });
        let asked = Instant::now();
        state.observe_git_dir(&git_dir, &workdir, asked, &git_dir);
        state.prompt_fell_back(workdir.clone(), asked);
        assert!(state.owed_redraws.remove(&workdir));
        assert!(sub_rx.try_recv().is_err());

        assert!(state.insert(&workdir, &git_dir, fixture("main"), Instant::now()));
        while sub_rx.try_recv().is_ok() {}
        state.last_broadcast.clear();
        state.pending_broadcasts.clear();
        state.prompt_fell_back(workdir.clone(), asked);
        assert!(!state.owed_redraws.contains(&workdir));
        assert!(
            sub_rx.try_recv().is_ok(),
            "the countless prompt was not repainted"
        );

        // An unwatched worktree owes nothing.
        state.prompt_fell_back(PathBuf::from("/gone"), asked);
        assert!(state.owed_redraws.is_empty());
    }

    /// The prompt after a command that edited files shows the new counts, or
    /// the branch without counts if the scan misses its deadline, but never
    /// the counts from before the edit. No watcher runs, so only the prompt
    /// request can notice the edits.
    #[test]
    fn prompt_after_an_editing_command_never_shows_the_old_counts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = crate::segments::testutil::init_repo(tmp.path());
        let before = RepoStatus::compute(&mut repo).untracked;
        let state = State::with_scan(
            None,
            open_memory_db().unwrap(),
            Arc::new(|workdir, git_dir, _, _| git_scan::compute(workdir, git_dir)),
        );
        let (tx, rx) = mpsc::channel();
        let actor = spawn_actor(tx.clone(), move || run_inner(rx, TTL, state)).unwrap();
        let prompt = |after_command| {
            super::super::listener::handle_prompt_status(
                tmp.path(),
                &tx,
                super::super::DEFAULT_PROMPT_WAIT,
                after_command,
            )
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(prompt(false), Response::Status(Some(_))) {
            assert!(Instant::now() < deadline, "the first scan never finished");
        }
        let mut current = 0;
        for edit in 1..=20 {
            std::fs::write(tmp.path().join(format!("edit-{edit}")), "new").unwrap();
            match prompt(true) {
                Response::Status(Some(status)) => {
                    assert_eq!(status.untracked, before + edit, "edit {edit}");
                    current += 1;
                }
                Response::Branch(status) => assert_eq!(status.untracked, 0),
                response => panic!("edit {edit} showed cached counts: {response:?}"),
            }
        }
        assert!(current > 0, "no prompt waited for its scan");
        actor.join().unwrap();
    }

    /// A worktree whose scans take longer than the prompt's limit keeps the
    /// instant snapshot when no command ran: waiting could not succeed.
    #[test]
    fn slow_worktree_serves_its_aged_snapshot_without_waiting() {
        let tmp = tempfile::TempDir::new().unwrap();
        crate::segments::testutil::init_repo(tmp.path());
        let scan_delay = Duration::from_millis(300);
        let scan: GitScan = Arc::new(move |workdir: &Path, git_dir: &Path, _, _| {
            std::thread::sleep(scan_delay);
            git_scan::compute(workdir, git_dir)
        });
        let state = State::with_scan(None, open_memory_db().unwrap(), scan);
        let (tx, rx) = mpsc::channel();
        let actor = spawn_actor(tx.clone(), move || run_inner(rx, TTL, state)).unwrap();
        let prompt =
            |wait| super::super::listener::handle_prompt_status(tmp.path(), &tx, wait, false);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(prompt(Duration::from_secs(1)), Response::Status(Some(_))) {
            assert!(Instant::now() < deadline, "the first scan never finished");
        }
        std::thread::sleep(TTL + Duration::from_millis(50));
        let asked = Instant::now();
        let response = prompt(Duration::from_millis(250));
        assert!(matches!(response, Response::Recent(_)), "{response:?}");
        assert!(
            asked.elapsed() < scan_delay,
            "the prompt waited for the scan"
        );

        actor.join().unwrap();
    }

    /// A worktree slower than the prompt's limit serves aged snapshots
    /// without waiting, but never one whose Git metadata changed since its
    /// scan, even before the watcher reports the change. Here no watcher
    /// runs at all.
    #[test]
    fn slow_worktree_never_serves_counts_from_before_a_push() {
        use crate::segments::testutil::{init_repo, one_ahead_of_upstream, push_to};
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = init_repo(tmp.path());
        let (upstream, pushed) = one_ahead_of_upstream(&repo);
        let scan: GitScan = Arc::new(|workdir: &Path, git_dir: &Path, _, _| {
            std::thread::sleep(Duration::from_millis(300));
            git_scan::compute(workdir, git_dir)
        });
        let state = State::with_scan(None, open_memory_db().unwrap(), scan);
        let (tx, rx) = mpsc::channel();
        let actor = spawn_actor(tx.clone(), move || run_inner(rx, TTL, state)).unwrap();
        let prompt =
            |wait| super::super::listener::handle_prompt_status(tmp.path(), &tx, wait, false);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(prompt(Duration::from_secs(1)), Response::Status(Some(s)) if s.ahead == 1) {
            assert!(Instant::now() < deadline, "the first scan never finished");
        }
        std::thread::sleep(TTL + Duration::from_millis(50));
        assert!(matches!(prompt(Duration::from_millis(250)), Response::Recent(s) if s.ahead == 1));

        push_to(&repo, &upstream, pushed);
        match prompt(super::super::LEGACY_PROMPT_WAIT) {
            Response::Branch(status) => assert_eq!(status.ahead, 0),
            response => panic!("expected the branch without counts: {response:?}"),
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match prompt(Duration::from_secs(1)) {
                Response::Status(Some(status)) => {
                    assert_eq!(status.ahead, 0);
                    break;
                }
                Response::Branch(_) => assert!(Instant::now() < deadline, "no rescan"),
                response => panic!("pushed counts served: {response:?}"),
            }
        }

        actor.join().unwrap();
    }

    fn check_in_place_ref_change(move_upstream: bool) {
        use super::super::listener::handle_status;
        use crate::process::Deadline;
        use crate::segments::testutil::{init_repo, one_ahead_of_upstream};
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = init_repo(tmp.path());
        let (upstream, local) = one_ahead_of_upstream(&repo);
        let (name, target) = if move_upstream {
            (upstream, local)
        } else {
            (
                repo.head().unwrap().name().unwrap().to_owned(),
                repo.refname_to_id(&upstream).unwrap(),
            )
        };
        let (tx, actor) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        let status = handle_status(tmp.path(), &tx);
        assert!(matches!(status, Response::Status(Some(s)) if s.ahead == 1));

        // Give discovery and the actor time to reply, but no time to wait
        // for a scan. A listener timeout could mask a stale cache hit.
        let prompt = || {
            let found = git_scan::discover(tmp.path(), Deadline::after(git_scan::SCAN_TIMEOUT))
                .unwrap()
                .unwrap();
            let (reply, response) = mpsc::channel();
            tx.send(StateMsg::GetPromptStatus {
                workdir: found.workdir,
                git_dir: found.git_dir,
                branch: found.branch.branch,
                detached: found.branch.detached,
                stamp: found.stamp,
                command_end_us: None,
                reply,
                snapshot_ready: mpsc::channel().0,
                deadline: Instant::now(),
                tx: tx.clone(),
            })
            .unwrap();
            let PromptReply { status, wait, .. } =
                response.recv_timeout(git_scan::SCAN_TIMEOUT).unwrap();
            assert!(wait.is_none());
            status
        };
        assert!(matches!(prompt(), Response::Status(Some(s)) if s.ahead == 1));

        // No rename or watcher event. Neither ref name changes.
        std::fs::write(repo.commondir().join(name), format!("{target}\n")).unwrap();
        let first = prompt();
        let full = handle_status(tmp.path(), &tx);
        actor.join().unwrap();
        assert_eq!(first, Response::Refreshing(None));
        assert!(
            matches!(&full, Response::Status(Some(s)) if s.ahead == 0),
            "{full:?}"
        );
    }

    #[test]
    fn warm_prompt_rejects_in_place_head_ref_change() {
        check_in_place_ref_change(false);
    }

    #[test]
    fn warm_prompt_rejects_in_place_upstream_ref_change() {
        check_in_place_ref_change(true);
    }

    /// The stamp changes when Git renames a new ref, index or HEAD into
    /// place and stays equal otherwise, including across lock churn and when
    /// the same repository is reached through a symlink.
    #[test]
    fn metadata_stamp_follows_git_updates() {
        use crate::segments::testutil::{init_repo, one_ahead_of_upstream, push_to};
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = init_repo(tmp.path());
        let (upstream, pushed) = one_ahead_of_upstream(&repo);
        let link = tempfile::TempDir::new().unwrap();
        let alias = link.path().join("alias");
        std::os::unix::fs::symlink(tmp.path(), &alias).unwrap();
        let via_link = git2::Repository::open(&alias).unwrap();
        let stamp = MetadataStamp::of(&repo);
        assert_eq!(stamp, MetadataStamp::of(&repo));
        assert_eq!(stamp, MetadataStamp::of(&via_link));

        // Directory mtimes only need to differ; give coarse clocks a tick.
        let changed = |before: &MetadataStamp| {
            std::thread::sleep(Duration::from_millis(10));
            let after = MetadataStamp::of(&repo);
            assert_ne!(*before, after);
            after
        };
        push_to(&repo, &upstream, pushed);
        let stamp = changed(&stamp);
        // A scan could have seen the intermediate value. Restoring the
        // original OID and mtime in place must not validate that scan.
        let path = repo.commondir().join(&upstream);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let base = repo.find_commit(pushed).unwrap().parent_id(0).unwrap();
        std::fs::write(&path, format!("{base}\n")).unwrap();
        std::fs::write(&path, format!("{pushed}\n")).unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let stamp = changed(&stamp);
        std::fs::write(tmp.path().join("staged"), "x").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("staged")).unwrap();
        index.write().unwrap();
        let stamp = changed(&stamp);
        // Another tool's `git status` takes the index lock and drops it.
        let lock = repo.path().join("index.lock");
        std::fs::write(&lock, "").unwrap();
        std::fs::remove_file(&lock).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(stamp, MetadataStamp::of(&repo));
        repo.set_head_detached(pushed).unwrap();
        changed(&stamp);
    }

    /// Drive a real v2 connection and control the worker timeline relative
    /// to the handler's deadline. No sleeps or racing shell processes.
    #[test]
    fn shared_prompt_reuses_only_a_matching_post_command_scan() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::AtomicUsize;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = crate::segments::testutil::init_repo(&root);
        let git_dir = repo.path();
        let (mut client, server) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let handler = std::thread::spawn(move || {
            crate::daemon::listener::handle_connection(
                server,
                &tx,
                &Arc::new(AtomicUsize::new(0)),
                &Intake::default(),
                false,
            );
        });
        let mut lines = BufReader::new(client.try_clone().unwrap()).lines();
        writeln!(client, "HELLO 2").unwrap();
        assert!(lines.next().unwrap().unwrap().contains("HELLO"));
        for (age_ms, changed, edited, timed, reuse) in [
            (5, false, false, true, true),
            (10, false, false, true, false), // tied with the cutoff
            (15, false, false, true, false),
            (5, true, false, true, false),
            (5, false, true, true, false),
            (5, false, false, false, false), // older v2 client
        ] {
            let mut request = serde_json::json!({
                "client": {"binary": env!("CARGO_PKG_VERSION"), "schema": CURRENT_SCHEMA_VERSION},
                "op": "PROMPT", "path": root, "wait_ms": 1000, "after_cmd": true
            });
            let wall = unix_us();
            if timed {
                request["end_us"] = u64::try_from(wall - 10_000).unwrap().into();
            }
            writeln!(client, "{request}").unwrap();
            let msg = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let StateMsg::GetPromptStatus {
                deadline,
                ref branch,
                ref stamp,
                ..
            } = msg
            else {
                panic!("expected a prompt");
            };
            let asked = deadline.checked_sub(Duration::from_secs(1)).unwrap();
            let started = asked.checked_sub(Duration::from_millis(age_ms)).unwrap();
            let mut scan_stamp = stamp.clone();
            if changed {
                scan_stamp.file_mode = !scan_stamp.file_mode;
            }
            let status = fixture(branch);
            let mut state = State::new(None, open_memory_db().unwrap());
            state.ensure_watch(git_dir, &root, started, git_dir);
            state.refreshing.insert(root.clone());
            state.refresh_waiters.insert(root.clone(), Vec::new());
            state.scan_started.insert(
                root.clone(),
                ScanStart {
                    recheck: Arc::default(),
                    before: started.checked_sub(Duration::from_micros(2)).unwrap(),
                    wall_us: wall - u128::from(age_ms) * 1000,
                    dispatched: started.checked_sub(Duration::from_micros(1)).unwrap(),
                },
            );
            if edited {
                state.worktree_edited(root.clone(), asked);
            }
            state.request_prompt_status(msg, TTL);
            let pending =
                state.finish_refresh(root.clone(), git_dir, started, scan_stamp, Some(status));
            assert_eq!(
                pending.is_empty(),
                reuse,
                "{request}, age={age_ms}, changed={changed}, edited={edited}"
            );
            // Without a replacement the listener must show only the branch.
            drop(pending);
            let response: serde_json::Value =
                serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(response["state"], if reuse { "fresh" } else { "branch" });
            if !reuse {
                assert!(matches!(
                    rx.recv().unwrap(),
                    StateMsg::PromptFellBack { .. }
                ));
            }
        }
        drop(lines);
        drop(client);
        handler.join().unwrap();
    }

    /// A scan that began before a prompt's request can predate the command
    /// the user just ran, such as a push. It must not answer that prompt.
    #[test]
    fn scan_started_before_a_request_does_not_answer_it() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let workdir = tmp.path().to_path_buf();
        let git_dir = repo.path().to_path_buf();
        let began = Instant::now();
        let requested = began + Duration::from_millis(1);
        let (reply, result) = mpsc::channel();
        state.refreshing.insert(workdir.clone());
        state.refresh_waiters.insert(
            workdir.clone(),
            vec![ColdWaiter {
                join_stamp: None,
                deadline: Instant::now() + Duration::from_secs(5),
                requested,
                reply,
            }],
        );

        let pending = state.finish_refresh(
            workdir.clone(),
            &git_dir,
            began,
            MetadataStamp::default(),
            Some(fixture("old")),
        );
        assert!(result.try_recv().is_err(), "an earlier scan answered");
        assert_eq!(pending.len(), 1);

        state.refreshing.insert(workdir.clone());
        state.refresh_waiters.insert(workdir.clone(), pending);
        let later = requested + Duration::from_millis(1);
        let pending = state.finish_refresh(
            workdir,
            &git_dir,
            later,
            MetadataStamp::default(),
            Some(fixture("new")),
        );
        assert!(pending.is_empty());
        assert_eq!(result.try_recv().unwrap(), fixture("new"));
    }

    /// A completion that an invalidation outdated keeps its caller waiting
    /// for another scan instead of dropping it.
    #[test]
    fn invalidated_completion_keeps_its_caller_for_a_rescan() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let workdir = tmp.path().canonicalize().unwrap();
        let git_dir = repo.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let (reply, result) = mpsc::channel();
        let requested = Instant::now();
        state.refreshing.insert(workdir.clone());
        state.refresh_waiters.insert(
            workdir.clone(),
            vec![ColdWaiter {
                join_stamp: None,
                deadline: requested + Duration::from_secs(5),
                requested,
                reply,
            }],
        );
        state.register_watch(&git_dir, &workdir, requested, &git_dir);
        let computed_at = Instant::now();
        state.invalidate_for_event_paths(&[git_dir.join("refs/remotes/origin/main")]);

        state.complete_refresh(
            workdir.clone(),
            git_dir.clone(),
            computed_at,
            MetadataStamp::default(),
            Some(fixture("old")),
            tx,
        );
        assert!(result.try_recv().is_err(), "an outdated scan answered");
        assert_eq!(state.refresh_waiters[&workdir].len(), 1);
        assert!(state.refreshing.contains(&workdir), "no rescan started");
        let Ok(StateMsg::PromptRefreshDone {
            computed_at,
            status,
            tx,
            ..
        }) = rx.recv_timeout(Duration::from_secs(5))
        else {
            panic!("expected the rescan to finish");
        };
        let status = status.unwrap();
        state.complete_refresh(
            workdir,
            git_dir,
            computed_at,
            MetadataStamp::default(),
            Some(status.clone()),
            tx,
        );
        assert_eq!(result.try_recv().unwrap(), status);
    }

    #[test]
    fn expired_cold_waiters_make_room_for_an_active_caller() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = crate::segments::testutil::init_repo(tmp.path());
        let workdir = tmp.path().to_path_buf();
        let git_dir = repo.path().to_path_buf();
        let expired = Instant::now();
        let (tx, _rx) = mpsc::channel();
        state.refreshing.insert(workdir.clone());
        state.refresh_waiters.insert(
            workdir.clone(),
            (0..MAX_COLD_WAITERS)
                .map(|_| ColdWaiter {
                    join_stamp: None,
                    deadline: expired,
                    requested: Instant::now(),
                    reply: mpsc::channel().0,
                })
                .collect(),
        );
        let (reply, result) = mpsc::channel();
        state.queue_refresh(
            GitRefresh {
                workdir: workdir.clone(),
                common_dir: git_dir.clone(),
                git_dir: git_dir.clone(),
                tx,
            },
            Some(ColdWaiter {
                join_stamp: None,
                deadline: expired + Duration::from_secs(5),
                requested: Instant::now(),
                reply,
            }),
        );
        assert_eq!(state.refresh_waiters[&workdir].len(), 1);
        let status = fixture("main");
        state.finish_refresh(
            workdir,
            &git_dir,
            Instant::now(),
            MetadataStamp::default(),
            Some(status.clone()),
        );
        assert_eq!(result.try_recv().unwrap(), status);
    }

    #[test]
    fn saturated_refresh_workers_preserve_fifo_for_a_new_worktree() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let occupied: Vec<_> = (0..MAX_REFRESHES)
            .map(|id| PathBuf::from(format!("running-{id}")))
            .collect();
        state.refreshing.extend(occupied.iter().cloned());

        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (tx, rx) = mpsc::channel();
        let busy: Vec<_> = (0..40)
            .map(|id| {
                let path = root.join(format!("busy-{id}"));
                git2::Repository::init(&path).unwrap();
                path
            })
            .collect();
        let offer = |state: &mut State, workdir: &Path, waiter| {
            let repo = git2::Repository::open(workdir).unwrap();
            state.queue_refresh(
                GitRefresh {
                    workdir: workdir.to_path_buf(),
                    common_dir: repo.path().to_path_buf(),
                    git_dir: repo.path().to_path_buf(),
                    tx: tx.clone(),
                },
                waiter,
            );
        };

        for path in &busy {
            offer(&mut state, path, None);
        }
        let main = root.join("main");
        std::fs::create_dir(&main).unwrap();
        let repo = crate::segments::testutil::init_repo(&main);
        let quiet = root.join("quiet");
        repo.worktree("quiet", &quiet, None).unwrap();
        let (waiter, result) = mpsc::channel();
        offer(
            &mut state,
            &quiet,
            Some(ColdWaiter {
                join_stamp: None,
                deadline: Instant::now() + Duration::from_secs(10),
                requested: Instant::now(),
                reply: waiter,
            }),
        );
        assert_eq!(state.refresh_queue.len(), busy.len() + 1);

        // Free one worker. After each busy scan, offer that repo again
        // while all workers are occupied. Retries must join behind quiet.
        state.refreshing.remove(&occupied[0]);
        state.start_refreshes();
        for expected in busy.iter().chain(std::iter::once(&quiet)) {
            let msg = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let StateMsg::PromptRefreshDone {
                workdir,
                git_dir,
                computed_at,
                status,
                ..
            } = msg
            else {
                panic!("expected a refresh completion");
            };
            assert_eq!(&workdir, expected);
            state.finish_refresh(
                workdir,
                &git_dir,
                computed_at,
                MetadataStamp::default(),
                status,
            );
            state.start_refreshes();
            if expected != &quiet {
                offer(&mut state, expected, None);
            }
        }
        let status = result
            .try_recv()
            .expect("quiet worktree never got its scan");
        assert_eq!(status.branch, "quiet");
        assert_eq!(state.refreshing.len(), MAX_REFRESHES);
    }

    /// Test-only TTL. Production [`TTL`] is 100 ms, but unit tests incur
    /// message round-trips and (on macOS) `FSEventStream` setup that can
    /// approach that bound — we'd see false negatives on slow runners.
    /// Tests that specifically exercise TTL semantics override this.
    fn test_ttl() -> Duration {
        Duration::from_mins(1)
    }

    fn make_past(elapsed: Duration) -> Instant {
        // Process is always old enough on test machines, but fall back if
        // checked_sub somehow returns None.
        Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(Instant::now)
    }

    fn query(tx: &Sender<StateMsg>, workdir: PathBuf) -> Option<RepoStatus> {
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(StateMsg::Get {
            stamp: MetadataStamp::default(),
            git_dir: workdir.join(".git"),
            workdir,
            reply: reply_tx,
        })
        .unwrap();
        reply_rx.recv_timeout(Duration::from_secs(1)).unwrap()
    }

    fn insert(tx: &Sender<StateMsg>, workdir: &Path, git_dir: &Path, branch: &str) {
        tx.send(StateMsg::Insert {
            stamp: MetadataStamp::default(),
            workdir: workdir.to_path_buf(),
            git_dir: git_dir.to_path_buf(),
            status: fixture(branch),
            computed_at: Instant::now(),
        })
        .unwrap();
    }

    #[test]
    fn inactive_repositories_refresh_nested_edits_without_subscribers() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = ["one", "two"].map(|name| tmp.path().canonicalize().unwrap().join(name));
        for root in &roots {
            crate::segments::testutil::init_repo(root);
            for i in 0..130 {
                std::fs::create_dir(root.join(format!("src-{i}"))).unwrap();
            }
        }
        let (scans, results) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let mut state = State::new(None, open_memory_db().unwrap());
        state.events = Some(tx.clone());
        // Isolate worktree events. No metadata watcher, subscription,
        // heartbeat, Get, or foreground refresh can cause these scans.
        state.worktree_watches = WorktreeWatches::spawn(tx.clone());
        state.scan = Arc::new(move |root, git_dir, _, _| {
            let status = git_scan::compute(root, git_dir)?;
            let _ = scans.send((root.to_owned(), status.untracked));
            Some(status)
        });
        let actor = spawn_actor(tx.clone(), move || run_inner(rx, test_ttl(), state)).unwrap();
        for root in &roots {
            insert(&tx, root, &root.join(".git"), "main");
        }
        let wait = |count| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut pending = HashSet::from(roots.clone());
            while !pending.is_empty() {
                let (root, observed) = results
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|_| {
                        panic!("missing scan with {count} untracked for {pending:?}")
                    });
                if observed == count {
                    pending.remove(&root);
                }
            }
        };
        wait(0);
        for root in &roots {
            std::fs::write(root.join("src-129/new"), "edit").unwrap();
        }
        wait(1);
        actor.join().unwrap();
    }

    #[test]
    fn background_reserves_a_worker_and_yields_to_the_foreground_fifo() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let (tx, _rx) = mpsc::channel();
        state.events = Some(tx.clone());
        let now = Instant::now();
        for i in 0..MAX_REFRESHES {
            let root = PathBuf::from(format!("repo-{i}"));
            state.ensure_watch(&root.join(".git"), &root, now, &root.join(".git"));
            state.watches.get_mut(&root).unwrap().due = Some(now);
        }
        let foreground = PathBuf::from("foreground");
        state.refresh_queue.push_back(GitRefresh {
            workdir: foreground.clone(),
            common_dir: foreground.join(".git"),
            git_dir: foreground.join(".git"),
            tx,
        });
        assert!(state.next_background().is_none());
        assert_eq!(state.next_refresh().unwrap().workdir, foreground);
        for _ in 1..MAX_REFRESHES {
            let job = state.next_refresh().unwrap();
            assert!(state.refreshing.insert(job.workdir));
        }
        assert!(state.next_background().is_none());
        assert!(state.next_refresh().is_none());
        state.refreshing.clear();
        assert!(state.next_refresh().is_some());
    }

    #[test]
    fn edits_during_refresh_are_paced_without_promoting_the_cache_entry() {
        let (tx, _rx) = mpsc::channel();
        let mut state = State::new(make_watcher(&tx), open_memory_db().unwrap());
        state.events = Some(tx);
        let root = PathBuf::from("idle");
        let git = root.join(".git");
        let start = make_past(Duration::from_millis(250));
        state.ensure_watch(&git, &root, start, &git);
        state.refreshing.insert(root.clone());
        let edit = Instant::now();
        state.worktree_edited(root.clone(), edit);
        state.worktree_edited(root.clone(), edit + Duration::from_millis(1));
        assert_eq!(
            state.watches[&root].due,
            Some(edit + BROADCAST_MIN_INTERVAL)
        );
        state.finish_refresh(
            root.clone(),
            &git,
            start,
            MetadataStamp::default(),
            Some(fixture("old")),
        );
        assert!(state.cache.is_empty());
        let (_, due) = state.next_background().unwrap();
        assert!(due >= edit + Duration::from_millis(2500));
        let later = due + Duration::from_millis(1);
        assert!(state.install_at(
            &root,
            &git,
            fixture("new"),
            later,
            MetadataStamp::default(),
            later
        ));
        assert_eq!(state.last_query[&root], start);
        assert!(state.next_background().is_none());
        state.invalidate_worktree(root.clone(), later);
        assert!(state.next_background().is_some());
        state.evict_lru();
        assert!(state.next_background().is_none());
    }

    #[test]
    fn get_miss_returns_none() {
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        assert!(query(&tx, PathBuf::from("/nonexistent")).is_none());
        handle.join().unwrap();
    }

    #[test]
    fn insert_then_get_returns_fresh() {
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        insert(&tx, &workdir, &git_dir, "master");
        let got = query(&tx, workdir).expect("expected fresh hit");
        assert_eq!(got.branch, "master");
        handle.join().unwrap();
    }

    #[test]
    fn stale_entry_returns_none() {
        // TTL = 50 ms, entry timestamped 500 ms ago → expired.
        let (tx, handle) = spawn(Duration::from_millis(50), open_memory_db().unwrap()).unwrap();
        let workdir = PathBuf::from("/repo");
        tx.send(StateMsg::Insert {
            stamp: MetadataStamp::default(),
            workdir: workdir.clone(),
            git_dir: workdir.join(".git"),
            status: fixture("master"),
            computed_at: make_past(Duration::from_millis(500)),
        })
        .unwrap();
        assert!(query(&tx, workdir).is_none());
        handle.join().unwrap();
    }

    #[test]
    fn insert_overwrites_previous_entry() {
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        insert(&tx, &workdir, &git_dir, "old");
        insert(&tx, &workdir, &git_dir, "new");
        let got = query(&tx, workdir).unwrap();
        assert_eq!(got.branch, "new");
        handle.join().unwrap();
    }

    #[test]
    fn multiple_workdirs_independent() {
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        let a = PathBuf::from("/a");
        let b = PathBuf::from("/b");
        insert(&tx, &a, &a.join(".git"), "branch-a");
        insert(&tx, &b, &b.join(".git"), "branch-b");
        assert_eq!(query(&tx, a).unwrap().branch, "branch-a");
        assert_eq!(query(&tx, b).unwrap().branch, "branch-b");
        handle.join().unwrap();
    }

    #[test]
    fn shutdown_drains_pending_messages() {
        // Messages queued before Shutdown should still be processed in
        // FIFO order. We rely on this for deterministic test cleanup.
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        let workdir = PathBuf::from("/repo");
        let git_dir = workdir.join(".git");
        insert(&tx, &workdir, &git_dir, "master");
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(StateMsg::Get {
            stamp: MetadataStamp::default(),
            git_dir: workdir.join(".git"),
            workdir,
            reply: reply_tx,
        })
        .unwrap();
        tx.send(StateMsg::Shutdown).unwrap();
        let got = reply_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(got.is_some());
        handle.join().unwrap();
    }

    #[test]
    fn dropped_reply_does_not_crash_actor() {
        // If the handler thread gives up before the reply lands, the state
        // thread's `reply.send(...)` returns Err — but the actor must keep
        // processing subsequent messages.
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        let (reply_tx, reply_rx) = mpsc::channel();
        drop(reply_rx);
        tx.send(StateMsg::Get {
            stamp: MetadataStamp::default(),
            git_dir: PathBuf::from("/x/.git"),
            workdir: PathBuf::from("/x"),
            reply: reply_tx,
        })
        .unwrap();
        let workdir = PathBuf::from("/y");
        let git_dir = workdir.join(".git");
        insert(&tx, &workdir, &git_dir, "alive");
        assert_eq!(query(&tx, workdir).unwrap().branch, "alive");
        handle.join().unwrap();
    }

    // ── Phase 2: FS-event invalidation ──────────────────────────────────

    #[test]
    fn fs_event_invalidates_matching_workdir() {
        // We synthesise FsEvents via tx.send() rather than relying on
        // the real notify watcher, so spawn_no_watcher is sufficient
        // — and avoids the FSEventStream init latency on macOS that
        // can push the test past its recv_timeout budget under
        // parallel test stress.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        assert!(query(&tx, workdir.clone()).is_some());

        // Simulate the watcher seeing a change to .git/HEAD.
        tx.send(StateMsg::FsEvent(vec![git_dir.join("HEAD")]))
            .unwrap();
        assert!(
            query(&tx, workdir).is_none(),
            "cache should be dropped after FS event on watched gitdir"
        );

        handle.join().unwrap();
    }

    #[test]
    fn fs_event_for_unrelated_path_is_ignored() {
        // FS event for a path nowhere near a registered gitdir must not
        // disturb existing cache entries. spawn_no_watcher avoids
        // FSEventStream init latency (see fs_event_invalidates_matching_workdir).
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");

        tx.send(StateMsg::FsEvent(vec![PathBuf::from("/var/log/something")]))
            .unwrap();
        assert!(query(&tx, workdir).is_some());

        handle.join().unwrap();
    }

    #[test]
    fn git_watch_matches_metadata_paths() {
        let watch = GitWatch::new(Path::new("/r/.git"), Path::new("/r/.git"));
        assert!(watch.matches(Path::new("/r/.git")));
        assert!(watch.matches(Path::new("/r/.git/HEAD")));
        assert!(watch.matches(Path::new("/r/.git/refs/heads/master")));
        assert!(!watch.matches(Path::new("/other/.git/HEAD")));
        assert!(!watch.matches(Path::new("/r/src/main.rs")));
    }

    #[test]
    fn linked_worktrees_share_ref_invalidation_and_keep_private_heads() {
        let tmp = tempfile::TempDir::new().unwrap();
        let main = tmp.path().join("main");
        let linked = tmp.path().join("linked");
        let repo = crate::segments::testutil::init_repo(&main);
        repo.worktree("linked", &linked, None).unwrap();
        let worktree_repo = git2::Repository::open(&linked).unwrap();
        let git_dir = repo.path().canonicalize().unwrap();
        let linked_git = worktree_repo.path().canonicalize().unwrap();
        let (tx, _events) = mpsc::channel();
        let mut state = State::new(make_watcher(&tx), open_memory_db().unwrap());
        let start = Instant::now();
        assert!(state.insert(&main, &git_dir, fixture("main"), start));
        assert!(state.insert(&linked, &linked_git, fixture("linked"), start));

        state.invalidate_for_event_paths(&[linked_git.join("HEAD")]);
        assert!(state.get(&main, &git_dir, test_ttl()).is_some());
        assert!(state.get(&linked, &linked_git, test_ttl()).is_none());
        let refreshed = Instant::now();
        assert!(state.insert(&linked, &linked_git, fixture("linked"), refreshed));
        state.invalidate_for_event_paths(&[git_dir.join("refs/remotes/origin/main")]);
        assert!(state.get(&main, &git_dir, test_ttl()).is_none());
        assert!(state.get(&linked, &linked_git, test_ttl()).is_none());
        assert_eq!(
            state.watches[&linked].roots().collect::<Vec<_>>(),
            if cfg!(target_os = "macos") {
                vec![git_dir.as_path()]
            } else {
                vec![git_dir.as_path(), linked_git.as_path()]
            }
        );
        // Evict the main worktree while the linked worktree still uses
        // the same native recursive watch.
        state
            .last_query
            .insert(main.clone(), make_past(Duration::from_secs(1)));
        state.evict_lru();
        assert!(!state.watches.contains_key(&main));
        let installed = &state.watcher.as_ref().unwrap().installed;
        let until = Instant::now() + Duration::from_secs(5);
        let expected = state.watches[&linked]
            .roots()
            .map(Path::to_owned)
            .collect::<HashSet<_>>();
        while *installed.read().unwrap() != expected {
            assert!(Instant::now() < until, "shared watch never installed");
            std::thread::yield_now();
        }
    }

    // ── Phase 1 (chevron-1yn.1): command lifecycle persistence ───────────

    fn fixture_cmd_start(id: &str) -> CmdStartEvent {
        CmdStartEvent {
            id: id.to_string(),
            session_id: "sess-abc".to_string(),
            hostname: "matt-mbp".to_string(),
            cwd: PathBuf::from("/Users/mim/src/chevron"),
            cmd: "cargo test".to_string(),
            started_at_ms: 1_000,
        }
    }

    fn fixture_cmd_end(id: &str) -> CmdEndEvent {
        CmdEndEvent {
            id: id.to_string(),
            finished_at_ms: 2_500,
            duration_ms: 1_500,
            exit_status: 0,
            output_bytes: None,
            output_truncated: None,
        }
    }

    #[test]
    fn cmd_start_inserts_row_with_pending_completion() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = open_db(tmp.path()).unwrap();
        let (tx, handle) = spawn(test_ttl(), db).unwrap();
        tx.send(StateMsg::from(LifecycleEvent::Start(fixture_cmd_start(
            "id-1",
        ))))
        .unwrap();
        handle.join().unwrap();

        let conn = Connection::open(tmp.path().join("commands.db")).unwrap();
        let (cmd, started_at, finished_at, exit_status): (String, i64, Option<i64>, Option<i64>) =
            conn.query_row(
                "SELECT cmd, started_at, finished_at, exit_status FROM commands WHERE id = ?1",
                ["id-1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(cmd, "cargo test");
        assert_eq!(started_at, 1_000);
        // Completion columns must be NULL until CmdEnd lands.
        assert!(finished_at.is_none());
        assert!(exit_status.is_none());
    }

    #[test]
    fn cmd_end_fills_completion_columns() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = open_db(tmp.path()).unwrap();
        let (tx, handle) = spawn(test_ttl(), db).unwrap();
        tx.send(StateMsg::from(LifecycleEvent::Start(fixture_cmd_start(
            "id-2",
        ))))
        .unwrap();
        tx.send(StateMsg::from(LifecycleEvent::End(fixture_cmd_end("id-2"))))
            .unwrap();
        handle.join().unwrap();

        let conn = Connection::open(tmp.path().join("commands.db")).unwrap();
        let (finished_at, duration_ms, exit_status): (i64, i64, i64) = conn
            .query_row(
                "SELECT finished_at, duration_ms, exit_status FROM commands WHERE id = ?1",
                ["id-2"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(finished_at, 2_500);
        assert_eq!(duration_ms, 1_500);
        assert_eq!(exit_status, 0);
    }

    #[test]
    fn early_cmd_end_survives_restart_and_completes_the_later_start() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = open_db(tmp.path()).unwrap();
        let (tx, handle) = spawn(test_ttl(), db).unwrap();
        let mut end = fixture_cmd_end("out-of-order");
        end.output_bytes = Some(42);
        tx.send(LifecycleEvent::End(end.clone()).into()).unwrap();
        // A retry without capture metadata preserves the earlier capture.
        end.output_bytes = None;
        tx.send(LifecycleEvent::End(end.clone()).into()).unwrap();
        handle.join().unwrap();

        let db = open_db(tmp.path()).unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "an end alone cannot create a history row");
        let (tx, handle) = spawn(test_ttl(), db).unwrap();
        tx.send(LifecycleEvent::Start(fixture_cmd_start("other")).into())
            .unwrap();
        let mut other = fixture_cmd_end("other");
        other.output_bytes = Some(17);
        tx.send(LifecycleEvent::End(other.clone()).into()).unwrap();
        tx.send(LifecycleEvent::Start(fixture_cmd_start(&end.id)).into())
            .unwrap();
        handle.join().unwrap();

        let db = open_db(tmp.path()).unwrap();
        let (tx, handle) = spawn(test_ttl(), db).unwrap();
        tx.send(LifecycleEvent::End(end.clone()).into()).unwrap();
        handle.join().unwrap();

        let db = open_db(tmp.path()).unwrap();
        for (event, bytes) in [(&end, 42), (&other, 17)] {
            let row = db
                .query_row(
                    "SELECT finished_at, output_bytes FROM commands WHERE id = ?1",
                    [&event.id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
                .unwrap();
            assert_eq!(row, (event.finished_at_ms, bytes));
        }
        let pending: i64 = db
            .query_row("SELECT COUNT(*) FROM pending_command_ends", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pending, 0);
    }

    #[test]
    fn duplicate_cmd_start_ignores_second_insert() {
        // Client-side ULIDs shouldn't repeat, but if they do (e.g. test
        // fixture replay), the second insert must be a no-op rather
        // than blowing up the actor with a UNIQUE constraint error.
        let tmp = tempfile::TempDir::new().unwrap();
        let db = open_db(tmp.path()).unwrap();
        let (tx, handle) = spawn(test_ttl(), db).unwrap();
        tx.send(StateMsg::from(LifecycleEvent::Start(fixture_cmd_start(
            "dup",
        ))))
        .unwrap();
        let mut second = fixture_cmd_start("dup");
        second.cmd = "second insert wins? (no)".to_string();
        tx.send(StateMsg::from(LifecycleEvent::Start(second)))
            .unwrap();
        handle.join().unwrap();

        let conn = Connection::open(tmp.path().join("commands.db")).unwrap();
        let cmd: String = conn
            .query_row("SELECT cmd FROM commands WHERE id = ?1", ["dup"], |row| {
                row.get(0)
            })
            .unwrap();
        // INSERT OR IGNORE keeps the first one.
        assert_eq!(cmd, "cargo test");
    }

    #[test]
    fn open_db_seeds_schema_version_and_is_idempotent() {
        // Opening twice on the same dir must succeed (CREATE TABLE IF
        // NOT EXISTS + INSERT OR IGNORE keep things deterministic) and
        // the schema_version row must read back as the current version.
        let tmp = tempfile::TempDir::new().unwrap();
        let _ = open_db(tmp.path()).unwrap();
        let conn = open_db(tmp.path()).unwrap();
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn migrate_v1_to_v2_adds_output_columns_and_preserves_rows() {
        // Hand-craft a v1-shaped DB with one row, then call open_db.
        // After migration: schema_version bumps to '2', the row still
        // exists, and the new columns are queryable with sensible
        // defaults (NULL for output_bytes, 0 for output_truncated).
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("commands.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta(key, value) VALUES('schema_version', '1');
                 CREATE TABLE commands (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                     hostname TEXT NOT NULL, cwd TEXT NOT NULL, cmd TEXT NOT NULL,
                     started_at INTEGER NOT NULL, finished_at INTEGER,
                     duration_ms INTEGER, exit_status INTEGER);
                 INSERT INTO commands(id, session_id, hostname, cwd, cmd, started_at)
                     VALUES('legacy-1', 's', 'h', '/', 'echo hi', 100);",
            )
            .unwrap();
        }

        // Open via the production path — triggers the migration.
        let conn = open_db(tmp.path()).unwrap();
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "2");

        let (cmd, output_bytes, output_truncated): (String, Option<i64>, i64) = conn
            .query_row(
                "SELECT cmd, output_bytes, output_truncated FROM commands WHERE id = ?1",
                ["legacy-1"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(cmd, "echo hi");
        assert!(
            output_bytes.is_none(),
            "legacy row should have NULL output_bytes"
        );
        assert_eq!(output_truncated, 0);
    }

    #[test]
    fn migrate_idempotent_on_v2_db() {
        // Opening a v2 DB twice should be a no-op the second time.
        let tmp = tempfile::TempDir::new().unwrap();
        let _ = open_db(tmp.path()).unwrap();
        // Second open should not fail (the ALTER TABLE would error on
        // a re-add but we short-circuit on version match).
        let conn = open_db(tmp.path()).unwrap();
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "2");
    }

    // ── Phase 3 (chevron-1yn.3): subscriber broadcast ───────────────────

    fn subscribe(tx: &Sender<StateMsg>) -> (Receiver<EventPayload>, Subscription) {
        let (event_tx, event_rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        subscribe_with(
            tx,
            Subscriber {
                sender: event_tx,
                cwd_filter: None,
                shell_cwd: None,
            },
        )
        .map(|id| (event_rx, id))
        .unwrap()
    }

    fn subscribe_with(
        tx: &Sender<StateMsg>,
        subscriber: Subscriber,
    ) -> Result<Subscription, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(StateMsg::Subscribe {
            subscriber,
            watch_cwd: None,
            tx: tx.clone(),
            reply: reply_tx,
        })
        .map_err(|e| e.to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(|e| e.to_string())
    }

    #[test]
    fn subscribe_returns_distinct_ids() {
        let (tx, handle) = spawn(test_ttl(), open_memory_db().unwrap()).unwrap();
        let (_rx1, id1) = subscribe(&tx);
        let (_rx2, id2) = subscribe(&tx);
        assert_ne!(id1.id, id2.id);
        handle.join().unwrap();
    }

    #[test]
    fn fs_event_broadcasts_to_subscribers() {
        // Drive an Insert to register the workdir in the watches
        // map; spawn_no_watcher's logical-watch tracking is enough
        // since we synthesise the FsEvent ourselves.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        let (event_rx, _id) = subscribe(&tx);

        tx.send(StateMsg::FsEvent(vec![git_dir.join("HEAD")]))
            .unwrap();

        let event = event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("expected a broadcast event");
        assert_eq!(event.topic, "git");
        assert_eq!(event.cwd, Some(workdir));

        handle.join().unwrap();
    }

    #[test]
    fn fs_event_coalesces_multiple_paths_per_workdir() {
        // A real git operation fires N events per logical change
        // (HEAD, refs, index, …). The broadcaster should emit ONE
        // event per affected workdir, not N. We synthesise the
        // events via tx.send() so spawn_no_watcher is sufficient.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        let (event_rx, _id) = subscribe(&tx);

        tx.send(StateMsg::FsEvent(vec![
            git_dir.join("HEAD"),
            git_dir.join("index"),
            git_dir.join("refs/heads/master"),
        ]))
        .unwrap();

        // Exactly one event.
        let first = event_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(first.topic, "git");
        let second = event_rx.recv_timeout(Duration::from_millis(100));
        assert!(second.is_err(), "expected coalescing but got: {second:?}");

        handle.join().unwrap();
    }

    #[test]
    fn filesystem_burst_behind_slow_actor() {
        // Deliberately leave the actor stopped until a burst, a history
        // write and shutdown have all entered the same FIFO.
        let (tx, rx) = mpsc::channel();
        let watcher = make_watcher(&tx).unwrap();
        for i in 0..100_000 {
            let path = PathBuf::from(format!("/repo-{}/.git/objects/{i}", i % 8));
            forward_fs_event(
                &tx,
                &watcher.changes,
                notify::Event::new(notify::EventKind::Any).add_path(path),
            );
        }
        let ready = rx.try_recv().unwrap();
        assert!(matches!(ready, StateMsg::MetadataReady));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));

        // The paths that overflowed don't even mention this repo. Omitted
        // details must revoke every watched metadata snapshot.
        let mut state = State::new(Some(watcher), open_memory_db().unwrap());
        let root = PathBuf::from("/other");
        let git_dir = root.join(".git");
        assert!(state.insert(&root, &git_dir, fixture("main"), Instant::now()));
        assert!(state.get(&root, &git_dir, test_ttl()).is_some());
        let (reply, result) = mpsc::channel();
        tx.send(ready).unwrap();
        tx.send(StateMsg::Get {
            workdir: root,
            git_dir,
            stamp: MetadataStamp::default(),
            reply,
        })
        .unwrap();
        let (committed, receipt) = mpsc::channel();
        tx.send(StateMsg::Lifecycle {
            event: LifecycleEvent::Start(fixture_cmd_start("burst")),
            committed: Some(committed),
        })
        .unwrap();
        tx.send(StateMsg::Shutdown).unwrap();
        run_inner(rx, test_ttl(), state);
        assert_eq!(receipt.try_recv().unwrap(), HistoryWrite::Committed);
        assert!(result.try_recv().unwrap().is_none());
    }

    #[test]
    fn batch_deduplicates_rearms_and_preserves_rescan() {
        use notify::{Event, EventKind, event::Flag};
        let changes = PendingPaths::default();
        let path = PathBuf::from("/repo/.git/HEAD");
        assert!(changes.record(std::iter::repeat_n(path.clone(), MAX_PENDING_PATHS + 1)));
        assert_eq!(changes.take(), Some(vec![path.clone()]));
        assert!(changes.record((0..MAX_PENDING_PATHS).map(|i| PathBuf::from(i.to_string()))));
        assert!(!changes.event(Event::new(EventKind::Other).set_flag(Flag::Rescan)));
        assert!(!changes.record([path.clone()]));
        assert_eq!(changes.take(), None);
        assert!(changes.record([path.clone()]));
        assert_eq!(changes.take(), Some(vec![path]));
    }

    #[test]
    fn watcher_reads_do_not_invalidate_but_writes_still_do() {
        use notify::event::{AccessKind, AccessMode, DataChange, ModifyKind};
        use notify::{Event, EventKind};
        let (tx, rx) = mpsc::channel();
        let path = PathBuf::from("/repo/.git/HEAD");
        let changes = PendingPaths::default();
        for kind in [
            AccessKind::Open(AccessMode::Any),
            AccessKind::Open(AccessMode::Read),
            AccessKind::Open(AccessMode::Write),
            AccessKind::Read,
            AccessKind::Close(AccessMode::Read),
        ] {
            forward_fs_event(
                &tx,
                &changes,
                Event::new(EventKind::Access(kind)).add_path(path.clone()),
            );
            assert!(
                matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
                "read/open event triggered invalidation: {kind:?}"
            );
        }
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Create(notify::event::CreateKind::Any),
            EventKind::Remove(notify::event::RemoveKind::Any),
        ] {
            forward_fs_event(&tx, &changes, Event::new(kind).add_path(path.clone()));
            assert!(
                matches!(rx.try_recv(), Ok(StateMsg::MetadataReady))
                    && changes.take() == Some(vec![path.clone()])
            );
        }
    }

    #[test]
    fn fsmonitor_cookie_churn_does_not_invalidate_or_broadcast() {
        // Regression: in a repo with `core.fsmonitor` set, EVERY git
        // invocation creates and deletes a cookie under
        // .git/fsmonitor--daemon/cookies/. The gitdir is watched
        // recursively, so before this fix each cookie invalidated the
        // cache and woke every subscribed shell, so an external `git
        // status` poller drove an unbounded prompt-refresh storm.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        let (event_rx, _id) = subscribe(&tx);

        tx.send(StateMsg::FsEvent(vec![
            git_dir.join("fsmonitor--daemon/cookies/1072610-166"),
            git_dir.join("index.lock"),
        ]))
        .unwrap();

        let got = event_rx.recv_timeout(Duration::from_millis(300));
        assert!(got.is_err(), "transient churn must not broadcast: {got:?}");
        // ...and the cached status must survive it.
        assert!(
            query(&tx, workdir).is_some(),
            "transient churn must not invalidate the cache"
        );

        handle.join().unwrap();
    }

    #[test]
    fn real_change_alongside_transient_churn_still_broadcasts() {
        // The filter must not swallow a genuine change that arrives in
        // the same batch as cookie/lock noise.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        let (event_rx, _id) = subscribe(&tx);

        tx.send(StateMsg::FsEvent(vec![
            git_dir.join("fsmonitor--daemon/cookies/1-2"),
            git_dir.join("refs/heads/master"),
        ]))
        .unwrap();

        let event = event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("a real ref change must still broadcast");
        assert_eq!(event.cwd, Some(workdir));

        handle.join().unwrap();
    }

    #[test]
    fn rapid_events_are_rate_limited_then_flushed() {
        // Defense in depth for any churn the path filter doesn't know
        // about: bursts must not wake subscribers once per event. The
        // suppressed change is still owed a notification, so the actor
        // flushes it after BROADCAST_MIN_INTERVAL rather than dropping
        // it: pacing delays a redraw, never loses one.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        let (event_rx, _id) = subscribe(&tx);

        // 50 separate batches, each a genuine change to the same repo.
        for _ in 0..50 {
            tx.send(StateMsg::FsEvent(vec![git_dir.join("HEAD")]))
                .unwrap();
        }

        // Leading edge fires immediately.
        event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("first change should broadcast immediately");

        // The remaining 49 collapse into at most a couple of paced
        // follow-ups rather than 49 wake-ups.
        let mut extra = 0;
        while event_rx.recv_timeout(BROADCAST_MIN_INTERVAL * 3).is_ok() {
            extra += 1;
            assert!(extra < 10, "rate limiter failed: {extra} follow-up events");
        }
        assert!(
            extra >= 1,
            "the suppressed change must still be flushed, not dropped"
        );

        handle.join().unwrap();
    }

    #[test]
    fn fsmonitor_named_ancestor_does_not_hide_real_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().join("fsmonitor--daemon/repo");
        let git_dir = workdir.join(".git");
        let mut state = State::new(None, open_memory_db().unwrap());
        state.insert(&workdir, &git_dir, fixture("master"), Instant::now());
        state.invalidate_for_event_paths(&[git_dir.join("HEAD")]);
        assert!(
            state.get(&workdir, &git_dir, test_ttl()).is_none(),
            "real HEAD change must invalidate"
        );
        assert!(
            state.last_broadcast.contains_key(&workdir),
            "real HEAD change must broadcast"
        );
    }

    /// A status computed off-thread can reach the actor after the FS
    /// event that outdated it. Caching it served the pre-change status
    /// for a full TTL after subscribers had been told of the change.
    #[test]
    fn insert_computed_before_an_invalidation_is_not_cached() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().join("repo");
        let git_dir = workdir.join(".git");
        let mut state = State::new(None, open_memory_db().unwrap());
        state.insert(&workdir, &git_dir, fixture("master"), Instant::now());

        let compute_started = Instant::now();
        let invalidated = compute_started + Duration::from_nanos(1);
        state.invalidate_at(&[git_dir.join("index")], invalidated);
        assert!(!state.insert(&workdir, &git_dir, fixture("stale"), compute_started));
        assert!(
            state.get(&workdir, &git_dir, test_ttl()).is_none(),
            "a result computed before the invalidation must not be cached"
        );

        assert!(!state.insert(&workdir, &git_dir, fixture("tied"), invalidated));
        let after = invalidated + Duration::from_nanos(1);
        assert!(state.insert(&workdir, &git_dir, fixture("fresh"), after));
        assert_eq!(
            state.get(&workdir, &git_dir, test_ttl()).unwrap().branch,
            "fresh"
        );
    }

    #[test]
    fn tracked_scan_can_replace_a_tied_entry_unless_invalidated() {
        let workdir = PathBuf::from("/r");
        let git_dir = workdir.join(".git");
        for invalidate in [false, true] {
            let mut state = State::new(None, open_memory_db().unwrap());
            let started = Instant::now();
            state.refreshing.insert(workdir.clone());
            assert!(state.insert(&workdir, &git_dir, fixture("standalone"), started));
            if invalidate {
                state.invalidate_at(&[git_dir.join("HEAD")], started);
            }
            state.finish_refresh(
                workdir.clone(),
                &git_dir,
                started,
                MetadataStamp::default(),
                Some(fixture("tracked")),
            );
            let expected = if invalidate { "standalone" } else { "tracked" };
            assert_eq!(state.cache[&workdir].status, fixture(expected));
        }
    }

    /// Two concurrent handlers: the slower one started first and must
    /// not overwrite the newer result that already landed.
    #[test]
    fn insert_does_not_replace_a_newer_entry() {
        let workdir = PathBuf::from("/r");
        let git_dir = PathBuf::from("/r/.git");
        let mut state = State::new(None, open_memory_db().unwrap());
        let older = Instant::now();
        let newer = older + Duration::from_millis(5);
        state.insert(&workdir, &git_dir, fixture("newer"), newer);
        state.insert(&workdir, &git_dir, fixture("older"), older);
        assert_eq!(
            state.get(&workdir, &git_dir, test_ttl()).unwrap().branch,
            "newer"
        );
    }

    #[test]
    fn deferred_broadcast_survives_continuous_queries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");
        let (events, _id) = subscribe(&tx);
        // Queue both events together so the second falls within the pacing window.
        for _ in 0..2 {
            tx.send(StateMsg::FsEvent(vec![git_dir.join("HEAD")]))
                .unwrap();
        }
        events.recv_timeout(Duration::from_secs(1)).unwrap();
        // Keep the actor busy with synchronous round trips, without allowing
        // an idle timeout. A pending notification must still reach subscribers.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut received = false;
        while Instant::now() < deadline {
            query(&tx, workdir.clone());
            if events.try_recv().is_ok() {
                received = true;
                break;
            }
        }
        handle.join().unwrap();
        assert!(
            received,
            "queries must not starve the deferred git notification"
        );
    }

    #[test]
    fn transient_gitdir_paths_are_classified() {
        assert!(is_transient_gitdir_path(Path::new(
            "/r/.git/fsmonitor--daemon/cookies/123-4"
        )));
        assert!(is_transient_gitdir_path(Path::new("/r/.git/index.lock")));
        assert!(is_transient_gitdir_path(Path::new(
            "/r/.git/refs/heads/main.lock"
        )));
        // Real state changes must not be classified as transient.
        assert!(!is_transient_gitdir_path(Path::new("/r/.git/HEAD")));
        assert!(!is_transient_gitdir_path(Path::new("/r/.git/index")));
        assert!(!is_transient_gitdir_path(Path::new(
            "/r/.git/refs/heads/main"
        )));
        assert!(!is_transient_gitdir_path(Path::new("/r/.git/packed-refs")));
    }

    #[test]
    fn abandoned_subscription_reply_releases_mailbox_and_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        crate::segments::testutil::init_repo(&root);
        let (tx, rx) = mpsc::channel();
        let mut state = State::new(None, open_memory_db().unwrap());
        let (changes, notices) = mpsc::channel();
        state.worktree_watches = WorktreeWatches::spawn(changes);
        let (sender, events) = mpsc::sync_channel(1);
        let (reply, listener) = mpsc::channel();
        // The listener timed out but is still sending its ERR frame.
        assert!(matches!(
            listener.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        state.subscribe(
            Subscriber {
                sender,
                cwd_filter: Some(root.clone()),
                shell_cwd: None,
            },
            Some(root.clone()),
            &reply,
            tx,
        );
        let attached = |state: &State| {
            matches!(
                notices.recv_timeout(Duration::from_secs(5)),
                Ok(StateMsg::WorktreesReady)
            ) && state.worktree_watches.as_ref().unwrap().changes.take() == Some(vec![root.clone()])
        };
        assert!(attached(&state));
        drop(listener);
        let StateMsg::Unsubscribe(id) = rx.recv_timeout(Duration::from_secs(1)).unwrap() else {
            panic!("expected release")
        };
        state.remove_subscriber(id);
        assert!(state.subscribers.is_empty());
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        // Only a new native watch emits this second initial notification.
        state
            .worktree_watches
            .as_ref()
            .unwrap()
            .add(id + 1, root.clone());
        assert!(attached(&state));
    }

    #[test]
    fn unsubscribe_drops_mailbox_without_waiting_for_matching_events() {
        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        let (events, registration) = subscribe(&tx);
        drop(registration);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        handle.join().unwrap();
    }

    #[test]
    fn cmd_event_cwd_is_canonical_for_symlinked_shell_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().canonicalize().unwrap().join("real");
        let link = tmp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        let (events, _id) = subscribe(&tx);
        tx.send(StateMsg::from(LifecycleEvent::Start(CmdStartEvent {
            cwd: link,
            ..fixture_cmd_start("sym-1")
        })))
        .unwrap();
        tx.send(StateMsg::from(LifecycleEvent::End(fixture_cmd_end(
            "sym-1",
        ))))
        .unwrap();
        let event = events.recv_timeout(Duration::from_secs(1)).unwrap();
        handle.join().unwrap();
        assert_eq!(event.cwd, Some(real));
    }

    #[test]
    fn lifecycle_events_queued_behind_shutdown_are_still_persisted() {
        let mut state = State::new(None, open_memory_db().unwrap());
        let (tx, rx) = mpsc::channel();
        tx.send(StateMsg::from(LifecycleEvent::Start(fixture_cmd_start(
            "late-1",
        ))))
        .unwrap();
        tx.send(StateMsg::Unsubscribe(7)).unwrap();
        tx.send(StateMsg::from(LifecycleEvent::End(fixture_cmd_end(
            "late-1",
        ))))
        .unwrap();
        state.persist_queued_lifecycle(&rx);
        let finished: Option<i64> = state
            .db
            .query_row(
                "SELECT finished_at FROM commands WHERE id = 'late-1'",
                [],
                |r| r.get(0),
            )
            .expect("cmd-start queued behind Shutdown was dropped");
        assert!(
            finished.is_some(),
            "cmd-end queued behind Shutdown was dropped"
        );
    }

    #[test]
    fn shell_subscription_matches_ancestors_without_prefix_collisions() {
        let (sender, _rx) = mpsc::sync_channel(1);
        let mut subscriber = Subscriber {
            sender,
            cwd_filter: None,
            shell_cwd: Some(PathBuf::from("/repo/sub dir")),
        };
        for (cwd, expected) in [
            (Some("/repo"), true),
            (Some("/repo/sub dir"), true),
            (Some("/rep"), false),
            (Some("/repo2"), false),
            (Some("/other"), false),
            (Some("/repo/sub dir/child"), false),
            (None, false),
        ] {
            let event = EventPayload {
                topic: "git".into(),
                cwd: cwd.map(PathBuf::from),
                id: None,
            };
            assert_eq!(
                subscriber_matches(&subscriber, &event),
                expected,
                "cwd={cwd:?}"
            );
        }
        // Existing CLI consumers retain exact --cwd filtering.
        subscriber.shell_cwd = None;
        subscriber.cwd_filter = Some(PathBuf::from("/repo/sub dir"));
        let event = EventPayload {
            topic: "cmd".into(),
            cwd: Some(PathBuf::from("/repo")),
            id: None,
        };
        assert!(!subscriber_matches(&subscriber, &event));
    }

    #[test]
    fn subscriber_cwd_filter_skips_other_workdirs() {
        // spawn_no_watcher to avoid FSEventStream init latency
        // (synthetic FsEvents drive this test).
        let tmp_a = tempfile::TempDir::new().unwrap();
        let tmp_b = tempfile::TempDir::new().unwrap();
        let workdir_a = tmp_a.path().to_path_buf();
        let workdir_b = tmp_b.path().to_path_buf();
        let git_a = workdir_a.join(".git");
        let git_b = workdir_b.join(".git");
        std::fs::create_dir_all(&git_a).unwrap();
        std::fs::create_dir_all(&git_b).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir_a, &git_a, "master");
        insert(&tx, &workdir_b, &git_b, "master");

        let (event_tx, event_rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        let _id = subscribe_with(
            &tx,
            Subscriber {
                sender: event_tx,
                cwd_filter: Some(workdir_a.clone()),
                shell_cwd: None,
            },
        )
        .unwrap();

        // Event for B should be filtered out.
        tx.send(StateMsg::FsEvent(vec![git_b.join("HEAD")]))
            .unwrap();
        let no_event = event_rx.recv_timeout(Duration::from_millis(200));
        assert!(no_event.is_err(), "got unexpected: {no_event:?}");

        // Event for A should reach the subscriber.
        tx.send(StateMsg::FsEvent(vec![git_a.join("HEAD")]))
            .unwrap();
        let event = event_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(event.cwd, Some(workdir_a));

        handle.join().unwrap();
    }

    #[test]
    fn disconnected_subscriber_pruned_on_next_broadcast() {
        // spawn_no_watcher: synthetic FsEvent.
        let tmp = tempfile::TempDir::new().unwrap();
        let workdir = tmp.path().to_path_buf();
        let git_dir = workdir.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        insert(&tx, &workdir, &git_dir, "master");

        let (event_tx, event_rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAP);
        let _id = subscribe_with(
            &tx,
            Subscriber {
                sender: event_tx,
                cwd_filter: None,
                shell_cwd: None,
            },
        )
        .unwrap();
        // Drop the receiver — actor's next try_send fails with Disconnected.
        drop(event_rx);

        // First broadcast surfaces Disconnected and prunes. Second
        // would no longer reach this subscriber. We can't easily
        // observe pruning from outside the actor, but we can verify
        // a fresh subscription works after the dead one churned.
        tx.send(StateMsg::FsEvent(vec![git_dir.join("HEAD")]))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));

        let (event_rx2, _registration) = subscribe(&tx);
        tx.send(StateMsg::FsEvent(vec![git_dir.join("HEAD")]))
            .unwrap();
        let event = event_rx2.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(event.topic, "git");

        handle.join().unwrap();
    }

    #[test]
    fn cmd_end_broadcasts_cmd_event_with_cwd() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = open_db(tmp.path()).unwrap();
        let (tx, handle) = spawn(test_ttl(), db).unwrap();

        let (event_rx, _registration) = subscribe(&tx);

        // Start then end a command; verify a cmd event lands with the
        // cwd we recorded at start.
        tx.send(StateMsg::from(LifecycleEvent::Start(fixture_cmd_start(
            "cmd-evt-1",
        ))))
        .unwrap();
        tx.send(StateMsg::from(LifecycleEvent::End(fixture_cmd_end(
            "cmd-evt-1",
        ))))
        .unwrap();

        // Drain: the CmdStart triggers no broadcast; the CmdEnd does.
        let event = event_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(event.topic, "cmd");
        assert_eq!(event.id.as_deref(), Some("cmd-evt-1"));
        assert!(event.cwd.is_some());

        handle.join().unwrap();
    }

    #[test]
    fn lru_eviction_at_cap() {
        // Use `spawn_no_watcher` to avoid creating 65 real `notify`
        // watches — that hits FSEventStream init latency on macOS and
        // makes the test multi-second. Logical watch tracking still
        // happens via the unconditional `watches` insert, so LRU is
        // exercised. Use throwaway PathBufs (no real dirs needed).
        let (tx, handle) = spawn_no_watcher(test_ttl(), open_memory_db().unwrap()).unwrap();
        let workdirs: Vec<PathBuf> = (0..=MAX_WATCHES)
            .map(|i| PathBuf::from(format!("/tmp/lru-test-{i}")))
            .collect();
        for (i, w) in workdirs.iter().enumerate() {
            insert(&tx, w, &w.join(".git"), &format!("b{i}"));
            // Tiny spacing so last_query timestamps are strictly ordered.
            std::thread::sleep(Duration::from_millis(1));
        }
        // The first one inserted has the oldest last_query → evicted.
        assert!(query(&tx, workdirs[0].clone()).is_none());
        // The most recent one is still present.
        assert!(query(&tx, workdirs[MAX_WATCHES].clone()).is_some());

        handle.join().unwrap();
    }

    // ── chevron-95q: gitignore-filtered worktree enumerator ──────────────

    #[test]
    fn worktree_watch_dirs_skips_dotgit_and_gitignored() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        crate::segments::testutil::init_repo(root);
        std::fs::write(root.join(".gitignore"), "node_modules/\ntarget/\n").unwrap();
        std::fs::create_dir_all(root.join("src").join("inner")).unwrap();
        std::fs::create_dir_all(root.join("node_modules").join("pkg")).unwrap();
        std::fs::create_dir_all(root.join("target").join("debug")).unwrap();

        let dirs = worktree_watch_dirs(root, 1000).unwrap();
        let names: Vec<String> = dirs
            .iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect();
        assert!(
            dirs.contains(&root.to_path_buf()),
            "must include the worktree root: {names:?}"
        );
        assert!(
            dirs.iter().any(|d| d.ends_with("src")),
            "must include src: {names:?}"
        );
        assert!(
            dirs.iter().any(|d| d.ends_with("src/inner")),
            "must descend into src/inner: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("node_modules")),
            "gitignored node_modules must be skipped: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("target")),
            "gitignored target must be skipped: {names:?}"
        );
        assert!(
            !dirs.iter().any(|d| d.ends_with(".git")),
            ".git must be skipped: {names:?}"
        );
    }

    #[test]
    fn regression_ignored_parents_of_tracked_files_are_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repo = crate::segments::testutil::init_repo(root);
        std::fs::create_dir_all(root.join("build/source")).unwrap();
        std::fs::create_dir_all(root.join("build/generated")).unwrap();
        std::fs::write(root.join("build/source/keep"), "x").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("build/source/keep")).unwrap();
        index.write().unwrap();
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        let dirs = worktree_watch_dirs(root, 3).unwrap();
        assert!(dirs.contains(&root.join("build/source")));
        assert!(!dirs.contains(&root.join("build/generated")));
        assert!(worktree_watch_dirs(root, 2).is_none());
    }

    #[test]
    fn regression_prompt_enrolls_a_subscription_that_predates_git_init() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let root = parent.join("new");
        std::fs::create_dir(&root).unwrap();
        let control = parent.join("control");
        crate::segments::testutil::init_repo(&control);
        let (tx, rx) = mpsc::channel();
        let watches = WorktreeWatches::spawn(tx).unwrap();
        watches.add(1, root.clone());
        // A second registration is a FIFO barrier for the first discovery.
        watches.add(2, control.clone());
        let wait = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(wait(), StateMsg::WorktreesReady));
        assert_eq!(watches.changes.take(), Some(vec![control]));
        let repo = crate::segments::testutil::init_repo(&root);
        let mut state = State::new(None, open_memory_db().unwrap());
        state.worktree_watches = Some(watches);
        state.request_prompt_status(
            StateMsg::GetPromptStatus {
                workdir: root.clone(),
                git_dir: repo.path().to_path_buf(),
                branch: repo.head().unwrap().shorthand().unwrap().into(),
                detached: false,
                stamp: MetadataStamp::of(&repo),
                command_end_us: Some(0),
                reply: mpsc::channel().0,
                snapshot_ready: mpsc::channel().0,
                deadline: Instant::now(),
                tx: mpsc::channel().0,
            },
            TTL,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("worktree registration after git init");
            if matches!(event, StateMsg::WorktreesReady)
                && state
                    .worktree_watches
                    .as_ref()
                    .unwrap()
                    .changes
                    .take()
                    .unwrap()
                    .contains(&root)
            {
                break;
            }
        }
    }

    #[test]
    fn worktree_watch_dirs_bails_over_limit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        crate::segments::testutil::init_repo(root);
        for i in 0..10 {
            std::fs::create_dir_all(root.join(format!("d{i}"))).unwrap();
        }
        // 10 dirs + root exceeds the limit → bail (gitdir-only fallback).
        assert!(worktree_watch_dirs(root, 5).is_none());
    }

    fn assert_within_watched_workdirs(state: &State, step: &str) {
        let watched: HashSet<&PathBuf> = state.watches.keys().collect();
        assert!(state.watches.len() <= MAX_WATCHES, "{step}: watches");
        assert!(
            state.last_query.keys().all(|k| watched.contains(k)),
            "{step}: last_query"
        );
        assert!(
            state.last_invalidated.keys().all(|k| watched.contains(k)),
            "{step}: last_invalidated"
        );
        assert!(
            state.last_broadcast.keys().all(|k| watched.contains(k)),
            "{step}: last_broadcast"
        );
        assert!(
            state.pending_broadcasts.iter().all(|k| watched.contains(k)),
            "{step}: pending_broadcasts"
        );
        assert!(
            state.cache.keys().all(|k| watched.contains(k)),
            "{step}: cache"
        );
        assert!(
            state
                .last_metadata_change
                .keys()
                .all(|k| watched.contains(k)),
            "{step}: last_metadata_change"
        );
        assert!(
            state.owed_redraws.iter().all(|k| watched.contains(k)),
            "{step}: owed_redraws"
        );
        assert!(
            state.scan_history.keys().all(|k| watched.contains(k)),
            "{step}: scan_history"
        );
        assert!(
            state
                .scan_started
                .keys()
                .all(|k| state.refreshing.contains(k)),
            "{step}: scan_started"
        );
    }

    #[test]
    fn worktree_watch_dirs_none_when_not_a_repo() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(worktree_watch_dirs(tmp.path(), 1000).is_none());
    }

    /// Per-worktree bookkeeping must stay bounded by the watch set for
    /// workdirs whose scans fail, whose repositories are gone, or whose
    /// completions are rejected. Every key of `last_query`,
    /// `last_invalidated`, `last_metadata_change`, `last_broadcast`,
    /// `pending_broadcasts`, `owed_redraws`, `scan_history`, and `cache` is a
    /// watched workdir, every running scan is in `refreshing`, `watches` never exceeds
    /// [`MAX_WATCHES`], and the refresh queue and waiters drain.
    #[test]
    fn per_worktree_state_stays_within_watched_workdirs() {
        let mut state =
            State::with_scan(None, open_memory_db().unwrap(), Arc::new(|_, _, _, _| None));
        let (tx, rx) = mpsc::channel();
        let check = assert_within_watched_workdirs;
        let missing = PathBuf::from("/nonexistent/chevron-bounded-state");
        for i in 0..2 * MAX_WATCHES {
            // A query for a repository that no longer exists.
            let queried = missing.join(format!("query-{i}"));
            let (reply, _hit) = mpsc::channel();
            state.query_status(
                &queried.join(".git"),
                &queried,
                &queried.join(".git"),
                test_ttl(),
                &reply,
            );
            check(&state, "query");

            // A cold prompt whose refresh scan always fails.
            let cold = missing.join(format!("cold-{i}"));
            let response =
                state.prompt_status(&cold, &cold.join(".git"), ("main", false), test_ttl());
            assert!(matches!(response, Response::Refreshing(None)));
            let (snapshot, _snapshot_rx) = mpsc::channel();
            state.queue_refresh(
                GitRefresh {
                    workdir: cold.clone(),
                    common_dir: cold.join(".git"),
                    git_dir: cold.join(".git"),
                    tx: tx.clone(),
                },
                Some(ColdWaiter {
                    join_stamp: None,
                    deadline: Instant::now() + Duration::from_secs(5),
                    requested: Instant::now(),
                    reply: snapshot,
                }),
            );
            check(&state, "queue");

            // A completion that loses to a later invalidation.
            let rejected = missing.join(format!("rejected-{i}"));
            state.observe_git_dir(
                &rejected.join(".git"),
                &rejected,
                Instant::now(),
                &rejected.join(".git"),
            );
            let computed_at = Instant::now();
            state.invalidate_worktree(rejected.clone(), Instant::now());
            assert!(!state.insert(
                &rejected,
                &rejected.join(".git"),
                fixture("main"),
                computed_at
            ));
            check(&state, "rejected insert");

            // A standalone result computed before any eviction.
            let standalone = missing.join(format!("standalone-{i}"));
            let old = make_past(Duration::from_hours(1));
            state.insert(&standalone, &standalone.join(".git"), fixture("main"), old);
            check(&state, "standalone insert");

            while !state.refreshing.is_empty() || !state.refresh_queue.is_empty() {
                let Ok(StateMsg::PromptRefreshDone {
                    workdir,
                    git_dir,
                    computed_at,
                    status,
                    ..
                }) = rx.recv_timeout(Duration::from_secs(5))
                else {
                    panic!("expected a refresh completion");
                };
                state.finish_refresh(
                    workdir,
                    &git_dir,
                    computed_at,
                    MetadataStamp::default(),
                    status,
                );
                state.start_refreshes();
                check(&state, "finish");
            }
        }
        assert!(state.last_eviction.is_some(), "eviction never ran");
        assert_eq!(state.last_query.len(), MAX_WATCHES);
        assert!(state.refresh_waiters.is_empty());
    }
}
