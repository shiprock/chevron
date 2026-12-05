# Daemon verification

## Git cache

`GitCache.tla` models the daemon actor's queue, worker completion, invalidation,
prompt replies, and shutdown. TLC checks these properties in the finite
configuration in `GitCache.cfg`.

| Invariant | What it checks |
|---|---|
| `RefreshBounds` | A worktree has at most one queued or running refresh. The worker pool and queue stay bounded. |
| `NoRegression` | A later completion cannot install a snapshot older than the last installed snapshot. |
| `NoInvalidatedInstall` | A scan begun before an observed invalidation cannot install a snapshot. |
| `NoObsoleteInstall` | A scan begun before an eviction cannot reinstall observations whose invalidation record was discarded. |
| `ReplySafety` | Counts belong to the requested worktree and branch. Fresh replies respect TTL and the observed invalidation. A cold full reply fits its deadline. |
| `WaitersHaveWork` | Each pending prompt is backed by a queued or active refresh, and shutdown releases all pending prompts. |

The normal model covers two worktrees, two shells, pools of one and two
background workers, one queued refresh, and one competing standalone scan.
The clock has three values. The eviction model adds one eviction and uses one
shell and two clock values to bound the search. Each worktree can receive one
invalidation with or without a branch change. These bounds let the checker
explore event order without modeling actual
milliseconds, Git, filesystem event delivery, socket scheduling, or thread
startup. The model checks safety. Refresh completion itself depends on the
worker and filesystem making progress.

### Correspondence with the cache actor

| Model action | Rust transition |
|---|---|
| `Ask` | `GetPromptStatus` compares the worktree, Git directory, and branch, then returns a cached snapshot or registers a cold waiter. |
| `Start`, `Finish` | `start_refreshes` takes the next queued worktree. `finish_refresh` installs an eligible completion and releases its waiters. |
| `StartStandalone`, `FinishStandalone` | A synchronous `STATUS` handler computes on its own thread and submits `StateMsg::Insert` to the same cache actor. |
| `Invalidate` | `invalidate_for_event_paths` advances the observed invalidation timestamp for a watched worktree. The model records that ordering as an epoch. |
| `Evict` | `evict_lru` removes an entry and advances the cutoff for old completions. The model abstracts away how the victim is chosen. |
| `Tick`, `Expire` | The listener uses a monotonic clock and returns the branch when its cold request reaches the deadline. |
| `Shutdown` | The actor stops accepting work and drops pending refresh senders. |

The mapping is a manual review of the [state actor](../../src/daemon/state.rs)
and the [socket listener](../../src/daemon/listener.rs). The model assumes
that a scan captures branch identity when it starts and that watcher events
affect freshness when the actor observes them. The Rust test checks a separate
reference implementation of those snapshot rules. Git's filesystem reads,
the watcher, and the socket and thread scheduling remain integration-test
responsibilities.

## Daemon ownership

`DaemonOwnership.tla` explores two daemon processes competing for the same
paths, one lock unlink, one socket unlink by a cleaner, a crash or orderly
exit per process, and one stop command. `FileReferences` checks that the lock
and published paths refer to daemons that reached the corresponding startup
stage. `StableLockOwnership` checks exclusivity while the original lock path
stays in place.

| Model action | Rust transition |
|---|---|
| `Acquire`, `PublishSocket`, `PublishPid` | `serve` acquires the flock, replaces the stale socket path, and writes its PID. |
| `RemoveLock`, `RemoveSocket`, `Renew` | External cleanup can unlink either path. The watchdog calls `Claim::renew` to check the socket identity and reacquire a missing lock. |
| `CheckRelease`, `UnlinkSocket`, `Exit` | `Claim::release` checks the socket’s file identity before unlinking it and clears its own pidfile. Process exit releases its flock. |
| `ReadStopPid`, `CheckStopLock`, `SignalStop` | `stop` reads the PID, probes the lock, then sends SIGTERM if that PID is alive. |

The [lifecycle code](../../src/daemon/lifecycle.rs) supplies these transition
boundaries. The model gives each daemon a distinct PID and socket identity.
It combines startup socket replacement and binding into one action. It
also combines the watchdog's renewal steps, the pidfile check and removal
on exit, and the stop command's cleanup while holding a free lock. It omits
PID and inode reuse, I/O failures, and requests on existing connections.

Two stronger properties have counterexamples:

- `ReleasePreservesSuccessor`. The old daemon checks its socket identity.
  The cleaner unlinks the lock. A replacement acquires a new lock and binds
  its socket before the old daemon resumes and unlinks that path.
- `StopTargetsLockOwner`. The stop command reads the old PID. A replacement
  acquires the lock on a new inode while the old PID is still alive. The
  stop command can signal the old process because the lock probe returns
  only whether someone holds the lock.

## Command history

`CommandHistory.tla` explores one command ID, two possible start and end
payloads, a two-entry queue and spool, duplicate submits and replay, and one
crash with restart. `EndRequiresStart` checks that an end cannot create a
row. `ReplayPreservesFirstStart` checks that a replay leaves the first
inserted start intact. `DrainAttemptsAllAdmitted` checks that graceful
shutdown attempts to persist every event admitted in that daemon run.

| Model action | Rust transition |
|---|---|
| `Accept`, `Spool` | `publish_event_or_spool_with_timeout` tries the socket or writes a spool file. An end whose start is still spooled uses the spool. `lifecycle_ack` reports queue admission. |
| `EnqueueSpool`, `UnlinkSpool` | `ingest_from` sends the event to the actor and removes the spool file after the send. |
| `Persist` | `record_cmd_start` uses `INSERT OR IGNORE`. `record_cmd_end` updates the row for the ID if one already exists. |
| `CloseIntake`, `FinishDrain` | The listener closes intake before requesting shutdown and the actor drains queued lifecycle events before exiting. |
| `Crash`, `Restart` | Abrupt process exit discards the queue. A restart retains committed rows and spool files that are still present. |

The model combines the client’s spool check and live submission, and
represents spool iteration as a single FIFO. It assumes successful writes
and models process crashes. It omits power loss, filesystem and SQLite
errors, optional end fields, and ordering across the current and legacy
spool directories. See the [client](../../src/daemon/client.rs),
[spool](../../src/daemon/spool.rs), and [actor](../../src/daemon/state.rs).

TLC finds a crash between queue admission and database persistence
(`AcknowledgedStartsSurvive`) and between spool unlink and database
persistence (`UnlinkedStartsSurvive`). In both traces the start is gone
after the crash, so a later end for that ID cannot complete the row.

## Running the checks

Run the checker with Java and the official
[TLA+ tools jar](https://github.com/tlaplus/tlaplus/releases/tag/v1.8.0).
CI runs the four passing configurations with TLC on Linux. The optional
counterexample run prints the four failing traces and checks that TLC
reports the named invariant violations.

```bash
bash scripts/check-cache-model.sh /path/to/tla2tools.jar
bash scripts/check-cache-model.sh /path/to/tla2tools.jar --counterexamples
cargo test --locked --lib git_cache_matches_reference_over_message_orderings
```

The Rust property test exercises the production actor's cache transitions
against an independent reference model. It uses a virtual clock and generates
overlapping scan starts and completions, observed invalidations, branch
changes before their watcher events, Git directory moves, lockfile churn,
and reads across TTL boundaries.
Proptest can shrink a failure to the message sequence that reproduces it.
The deterministic eviction regression reproduces a completion arriving after
the actor has discarded that worktree's invalidation record.
The daemon socket and shell PTY suites cover the real integration paths.
