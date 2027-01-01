# TLA+ verification

This directory contains Chevron's daemon, history, and shell models. Each
section describes the modeled behavior, the implementation it corresponds
to, and the assumptions that bound the checks.

## Wire protocol

[WireProtocol.tla](WireProtocol.tla) checks a single negotiation with a
two-tick budget and up to two V2 exchanges. Normal work requires compatible
clients and servers. Only version queries and shutdown may reconnect over V1
after an explicit version rejection. A missing capability ends negotiation.
The stats operation requires a compatible V2 peer advertising `stats`.
Disabling `CheckStatsCapability` admits a stats request without this grant.
A successful subscription ends control traffic on that stream. The second
socket shares the deadline. Two V2 replies have distinct request IDs and
the corresponding service records carry the same IDs. The seven mutations
in `counterexamples.txt` remove one guard each.

The model represents successful logging with abstract IDs. It does not model
ULID randomness, log delivery, socket framing or parser behavior. The
[CLI tests](../cli.rs) exercise a real daemon and scripted peers. The
[codec tests](../../src/daemon/proto/v2.rs) cover encoded limits, duplicate
fields, numeric ranges, paths and ACK correlation.

## Git cache

`GitCache.tla` models the daemon actor's queue, worker completion, invalidation,
prompt replies, and shutdown. TLC checks these properties in the finite
configuration in `GitCache.cfg`.

| Invariant | What it checks |
|---|---|
| `RefreshBounds` | A worktree has at most one queued or running refresh. The worker pool stays within its limit. |
| `NoRegression` | A later completion cannot install a snapshot older than the last installed snapshot. |
| `NoInvalidatedInstall` | A scan begun before an observed invalidation cannot install a snapshot. |
| `NoObsoleteInstall` | A standalone scan begun before an eviction cannot reinstall observations whose invalidation record was discarded. |
| `ReplySafety` | Counts belong to the requested worktree and branch. Fresh replies respect TTL and the observed invalidation. A full reply after waiting fits its deadline and comes from a scan begun after the request. A cached reply is valid at reply time, even when a checkout occurs during the wait. |
| `WaitersHaveWork` | Each pending prompt is backed by a queued or active refresh, and shutdown releases all pending prompts. |

The `Prewarm` action starts a speculative scan only when the foreground
queue and worker pool are empty. It permits any uncached worktree, including
repeat attempts after a failure. The implementation uses a bounded startup
list. The `Background` action admits a refresh after an invalidation only
with an empty prompt queue and a spare worker after dispatch. It abstracts
away pacing, allowing an immediate start. All scans use the same install
and invalidation rules. Rust tests check the cooldown, eviction order, and
refresh after edits to two inactive worktrees without a subscriber.

The normal model covers two worktrees, two shells, pools of one and two
background workers, one queued refresh per worktree, and one competing standalone scan.
The clock has three values. The eviction model adds one eviction and uses one
shell and two clock values to bound the search. The branch-cycle configuration
allows two invalidations per worktree, including a switch away from and back
to the original branch while a scan is in flight. The models explore event
order using virtual time. Integration tests exercise Git, filesystem event
delivery, sockets, and startup timing.

### Correspondence with the cache actor

| Model action | Rust transition |
|---|---|
| `Ask` | `GetPromptStatus` compares the worktree, Git directory, and branch, then returns a cached snapshot or registers a cold waiter. |
| `Start`, `Finish` | `start_refreshes` takes the next queued worktree. `finish_refresh` installs an eligible completion and releases its waiters. |
| `StartStandalone`, `FinishStandalone` | A synchronous `STATUS` handler computes on its own thread and submits `StateMsg::Insert` to the same cache actor. |
| `Invalidate` | `invalidate_for_event_paths` advances the observed invalidation timestamp for a watched worktree. The model records that ordering as an epoch. |
| `Evict` | `evict_lru` excludes active background scans from eviction and advances the cutoff for untracked standalone completions. The model abstracts away how it chooses among eligible victims. |
| `Tick`, `Expire` | The listener uses a monotonic clock and returns the branch when its cold request reaches the deadline. |
| `Shutdown` | The actor stops accepting work and drops pending refresh senders. |

A waiting listener holds a weak reference to the worktree's current watch
generation. A command, metadata invalidation, watch replacement or eviction
revokes the fallback. Disabling `RecheckFallback` lets the listener return an
old snapshot after an observed branch switch. The Rust regression pauses
a scan, switches HEAD, records the change through another lookup and then
releases the first listener.

The mapping is a manual review of the [state actor](../../src/daemon/state.rs)
and the [socket listener](../../src/daemon/listener.rs). The model assumes
that a scan captures branch identity when it starts and that watcher events
affect freshness when the actor observes them. The Rust test checks a separate
reference implementation of those snapshot rules. Git's filesystem reads,
the watcher, and the socket and thread scheduling remain integration-test
responsibilities.

## Custom command cache

`CommandCache.tla` models two misses for one key and a cleanup triggered
by a shorter-lived command. Replacing the empty reservation file under the
directory lock advances `owner`. The command runs outside the lock. Only
the writer whose open file still matches the path can publish. Disabling
`CheckOwner` lets an older command replace the newer result. Disabling
`EntryLifetime` removes a valid entry using the other command's lifetime.
The Rust tests coordinate two real commands with a marker and trigger
cleanup of an aged entry with a second, shorter lifetime. The model assumes successful filesystem
operations and abstracts a miss that skips caching on lock contention.

## Cache progress

`CacheProgress.tla` models a FIFO queue, one worker, and three busy repos
that can submit refreshes indefinitely. The first request for a quiet
repo gets a FIFO position, even with every worker busy. TLC checks that
it eventually finishes if dispatch and worker completion make progress.
Later requests join behind it or share an existing refresh.

In Rust, each queued worktree uses a path record and can keep up to 16
cold waiters. The four-worker cap stays in place. A worker reopens a
queued repo when its turn comes, so the daemon holds no open repository
handle for that queued work. Memory for pending work grows with the
number of distinct worktrees waiting. The first-prompt deadline still
applies and a usable snapshot requires a successful scan that survives
invalidation.

The counterexample run restores the old capacity rejection in the
model. Even with workers finishing and the quiet repo retrying, the
busy repos can claim every slot. The Rust regression queues 40 repos
ahead of a linked worktree and resubmits each busy repo as it finishes.
The linked worktree finishes before any of those retries.

`EvictionProgress.tla` lets unrelated evictions continue indefinitely
while a tracked scan runs. With worker and dispatch progress, its result
eventually installs. With the old global cutoff applied to background
scans, TLC can repeat an eviction between every start and finish. The
Rust regression uses three unrelated evictions and checks that the
tracked scan still installs. Standalone scans retain the conservative
cutoff because they can outlive their worktree's watch.

`ColdWaiters.tla` fills a scaled-down waiter list with two callers. Once
an older caller times out, the next caller reclaims its slot and receives
the result if the scan finishes before the new deadline. The Rust
regression fills all 16 slots and verifies delivery to the new caller.

`StalledRefresh.tla` runs with one and four deliberately stalled worker
slots. With one or more healthy slots, fair dispatch and completion let a
quiet repo make progress even while busy repos keep requesting work.
With all four slots stalled, caller deadlines still produce branch
replies and retries share a single queue entry. Releasing a slot resumes
FIFO dispatch. The Rust tests pause completion after reading a snapshot
and release it through channels while callers use the listener handlers.

`RefreshRecovery.tla` starts with four workers blocked before or after
process creation. Zero through four can stay blocked indefinitely. `StuckSlotsRetained` checks
that these slots stay occupied. `CallerReturns` checks that a scheduled
caller receives a reply even with all four stuck. `HealthyRepoRecovers`
requires eventual caching only when at least one slot can make progress,
even with a repeatedly hung repo rejoining the queue. An expired scan
cannot publish or free its slot before reap.

| Model action | Rust transition |
|---|---|
| `Prepare`, `Retire` | On macOS, one manager fills a shared standby slot after successful scans and reaps an unused child on idle expiry. The model allows a refill at any time to cover delayed signals from earlier scans. |
| `Dispatch` | The state actor takes the next FIFO request and starts a supervisor. It claims the standby if available or launches a child. Only then does a scanner receive the repo paths. |
| `ExpireLaunch`, `ResumeLaunch` | The deadline can expire before the spawn lock becomes available. `NoExpiredLaunch` requires a budget check before starting a child. |
| `Expire`, `Reap` | The supervisor terminates the child at its five-second deadline, discards any output and reaps it before reporting failure. |
| `Unwind` | After child cleanup, the refresh guard reports a failed scan even if the worker panics. Disabling `ReportUnwind` loses a slot. |
| `FinishQuiet` | The child emits its snapshot and exits successfully. The actor installs the result if it still passes the cache validity checks. |
| `Tick` | The cold wait expires and the caller uses an available branch or omits Git. The saturation regression covers zero, legacy and default wait limits. |

`BoundedScans` limits background refreshes to four. `BoundedChildren`
includes the one additional idle scanner. Discovery, standalone requests
and finite probes have separate admission limits outside this model. Disabling `SingleStandby` lets two refills
create separate children while all four slots are busy. The macOS CLI
regression dispatches a standby to a repo created after launch and checks
that shutdown reaps its replacement.

The model assumes the listener can run its timer and already has a safe
fallback. It does not bound filesystem access, process creation or
shutdown joins. The [supervisor](../../src/daemon/git_scan.rs) waits for
reap before returning a slot. See [shared process supervision](../../docs/cache-design.md#shared-process-supervision).
The Rust regression stops all four child processes
after they emit valid data, then checks that they are reaped, their data
is discarded, and a fifth repo gets full status without a daemon restart.

`LateRefresh.tla` models a queued repo losing its metadata watch to LRU
eviction and an older worker returning after a standalone scan has already
installed a newer result. The actor restores the watch before dispatch,
then checks both observed invalidations and scan order on completion.
Rust regressions check rejected pre-invalidation results, a relocated Git
directory that survives another eviction before dispatch, and a late
clean result arriving after the standalone path cached an untracked
file.

The same model distinguishes a delayed notification from a change
during the scan. `BeginCheck` clears the worker's pending flag before
it rereads the metadata. `EndCheck` sets the flag on a mismatch and
preserves any notification that raced the read. `Finish` rejects a
pending flag or an independent invalidation. `DelayedScanRetained`
requires the worker to keep an unchanged result after a delayed event.
The negative controls disable the recheck, the comparison, and the
preservation of racing events in turn. The model assumes a covered
change is reflected in the stamp. The worker regressions pause after
reading counts, inject notifications, and check the first and replacement
results. Kani checks that the dispatch cutoff revokes older cached
results and preserves earlier invalidations.

## Daemon ownership

`DaemonOwnership.tla` explores two competing daemons, one runtime lock
unlink, one socket unlink, and one stop request. The runtime flock
deduplicates daemons. A separate flock in the persistent state directory
serializes startup, renewal, and cleanup across runtime lock inode changes.
The stop request is sent on an already connected socket. Its recipient is
the daemon that accepted the connection, even if the path is rebound.

| Model action | Rust transition |
|---|---|
| `Acquire`, `PublishSocket`, `PublishPid` | `serve` holds the state-directory lock while acquiring the runtime flock, replacing the previous socket path, and publishing the PID. |
| `RemoveLock`, `RemoveSocket`, `CheckRenew`, `Renew` | Runtime cleanup can unlink either path. The watchdog checks socket identity and repairs the runtime files under the state-directory lock. |
| `CheckRelease`, `UnlinkSocket`, `Exit` | `Claim::drop` keeps the startup guard if publishing the PID fails. On later failures and shutdown it reacquires the guard before checking socket identity and removing owned files. |
| `ConnectStop`, `LegacyReconnect`, `DeliverStop` | Stop uses the original connection. A V1 reconnect must find the same socket under the ownership lock. Disabling `PinRetry` allows a replacement daemon to receive shutdown. |

The model assumes upgraded daemons use the same state directory and its
lock file survives runtime cleanup. It abstracts syscall failures and PID
or inode reuse. The [lifecycle integration tests](../cli.rs) exercise a
shutdown message crossing an actual socket replacement and a stale PID
pointing to a live bystander. They also replace the socket before a V1
retry and check that the replacement sees no connection.

### Worker shutdown

`WorkerShutdown.tla` checks ordinary daemon shutdown and an embedded
restart. The daemon stops accepting connections, interrupts client sockets,
and unsubscribes relays to wake their mailboxes before joining the handlers.
It joins the watchdog while the actor can still acknowledge spool writes,
then drains the initial lookup and stops the actor. Both the metadata
and live worktree watchers receive a stop request and join before the
actor exits. During an embedded
restart the fixture joins the actor first and keeps the old listener bound
until its replacement is ready. A private pipe wakes the old listener even
after the socket path changes.

The model represents a paused watcher with space for one distinct path
and two possible paths. `OneWake` limits notifications waiting ahead of
the stop message. `Covered` requires the batch to cover every edit or
request a rescan. Disabling `CoalesceEvents` or `RescanOverflow` produces
the corresponding counterexample. The model abstracts batch handoff as
atomic. Rust tests separately exercise arrivals during a drain, a burst
of 100,000 events before shutdown and commit acknowledgment under load.

Run `cargo test --test cli --locked daemon_restarts_release_resources`
on Linux or macOS for the process-level regression. In an isolated host
it starts a listener, actor, scanners and two live subscriptions, writes
600 files and joins the workers with the clients connected. After three
warmup cycles, ten restarts must each leave no children and return to
the initial descriptor count or below. Linux must return to the initial
thread count. macOS allows one thread above the warm count for system
dispatch workers. The test allows 8 MiB of resident growth above the
warm baseline for allocator retention. These thresholds detect sustained
growth and cannot exclude smaller leaks.

`AbandonReply` covers a listener that times out while the actor sends
a registration. Dropping the queued reply causes the actor to remove the
subscriber and its worktree watch. Disabling `OwnReply` strands the
subscription. The Rust regression checks that reattaching the same
worktree creates a fresh watch without waiting for a matching broadcast.

TLC checks that the owner waits for its workers before releasing resources.
An ordinary scan can finish at any time. For a blocked scan the model
disables the timeout so shutdown must interrupt the scanner socket and reap
the child before the supervisor exits. The model assumes fair scheduling
and eventual completion of filesystem operations and child reaping.
Negative controls omit the listener or watcher wakeup, leave an idle client
or subscriber blocked, leave a scan running, or release resources early.

Kani checks the shared stop-and-join operation on both explicit join and
drop. The isolated `embedded_daemon_releases_workers` test counts threads
created through the daemon spawn helper and checks for idle client and subscriber EOF
after socket removal. It excludes library-internal and unrelated process
threads. `actor_shutdown_does_not_wait_for_a_pending_refresh` holds a
refresh at completion while the actor joins. `shutdown_reaps_a_blocked_scanner_before_returning`
checks the child PID immediately after shutdown.

## Command history

`CommandHistory.tla` explores one command ID, duplicate starts, a current
and a legacy spool, a two-entry actor queue, write failure, a lost ACK, and
one crash followed by restart. It checks that an acknowledged or unlinked
event has already been persisted, that an end alone cannot create a history
row, and that replay preserves the original start. An early end is staged
durably and applied in the transaction that inserts its start.

| Model action | Rust transition |
|---|---|
| `Admit`, `Spool` | The client attempts live publication and writes the event to a spool on failure. |
| `Commit`, `FailedWrite` | The actor commits the start, end, or pending end in SQLite and returns a success or failure receipt. |
| `Ack`, `LoseAck`, `Unlink` | The listener sends ACK only after success, and replay keeps its file until success. A lost reply can cause duplicate replay. |
| `Close`, `Stop`, `Crash`, `Restart` | Orderly shutdown drains the actor. A process crash discards its queue and outstanding receipts. The next daemon reads persisted rows and spool files. |

The model represents spool contents as unordered sets so either directory
can deliver the end first. It abstracts optional end fields, file capacity
errors, multiple command IDs, and power loss. The Rust regressions cover
a failed commit, an end replaying before its start, and preserved output
metadata on a duplicate end. See the [client](../../src/daemon/client.rs),
[spool](../../src/daemon/spool.rs), and [actor](../../src/daemon/state.rs).

`SpoolProgress.tla` checks two command IDs, two restarts, duplicate
completion without capture metadata, and a permanently rejected first
entry. The two writable commands complete and retain their own capture
metadata. Replay keeps a rejected file and continues through that pass.
An unavailable database ends the pass, and the watcher checks the shutdown
gate per admission. The Rust regressions exercise a rejected first entry
and two commands with different capture metadata across restarts.

### Bash history hooks

`BashHistory.tla` explores up to three accepted lines with PS0 or legacy
arming. It distinguishes Bash before 4.4, which ignores PS0, from newer
Bash with `promptvars` disabled, which prints the expression literally.
Disabling `CheckPromptvars` violates `NoLiteralArm` even when history
events match. With `promptvars` off, Bash 3.2 also passes raw PS1 width
markers through its prompt decoder. Disabling `DecodeWidthMarkers` leaks
a closing control byte and violates `NoWidthBytes`. The shell tests check
both the bytes emitted by Readline and the rendered command output.
It includes multiple DEBUG callbacks, an empty Enter, an existing
`PROMPT_COMMAND` hook, and a subshell line with no DEBUG callback in the
parent. It checks for one start per eligible line and one matching end
with the command's exit status by the next prompt. The legacy path can
miss a subshell-only line. The model covers successful publication and
commands that return to a prompt.

| Model transition | Bash transition |
|---|---|
| `Accept`, `Debug` | PS0 or the legacy tail arms `_chevron_preexec`. The first DEBUG callback consumes the arm and `_chevron_publish_start` reads the latest history entry. |
| `Precmd` | `_chevron_precmd` publishes the end and clears its ID. With PS0, the DEBUG callback at `_chevron_precmd` can first publish the start for a subshell-only line. |
| `OtherPromptHook`, `LateArm` | An existing prompt hook runs before `_chevron_late_arm`, so it cannot consume the next line's legacy arm. |

Under `HISTCONTROL=ignoreboth`, a leading-space repeat and a visible
duplicate can both leave the previous Bash history entry in place and
expose the same first command in `BASH_COMMAND`. Chevron skips both in
this case. It still records saved lines and repeats when Bash only
applies `ignoredups` or `erasedups`. A nonempty `HISTIGNORE` or an active `ignorespace`
also prevents reuse of an old entry. Setting
`RejectAmbiguousRepeats = FALSE` reproduces the old decision and violates
`HiddenLinesStayOut`. With `promptvars` disabled, the legacy hook samples
the history number after earlier prompt hooks have finished. Disabling
`SampleAfterHooks` lets a hidden line publish an imported history entry.
Interactive regressions exercise both arming paths and the timing of
history additions by another prompt hook.

### Legacy database migration

`HistoryMigration.tla` checks that daemon startup retries legacy database
import after a transient failure. It models a crash before
or after publication, a preexisting state database, and an event spooled
while the daemon is unavailable. Once the copy can succeed and startup
progresses, the legacy history becomes available and the spooled event
can replay. The model also checks that startup preserves a preexisting
target and only publishes a verified copy.

Disabling `RetryFailedImport` reproduces the previous behavior. An import
failure created an empty state database, which caused later startups to skip
the import. The daemon now exits startup before opening the state database on
import failure. Clients spool events until a later startup succeeds. The CLI
regression blocks `commands.db.import` with a directory, verifies startup
leaves the target absent, and checks that a restart after removing the
directory restores legacy rows and replays an offline command and its end.
The model assumes the legacy source remains available and abstracts
filesystem power loss and the details of spool commit and unlink.

### Power loss

[`HistoryPowerLoss.tla`](HistoryPowerLoss.tla) follows a command start and
end through live delivery, offline spooling, and replay. SQLite commits
can be visible before they reach stable storage. Spool payloads and their
published filenames can reach stable storage independently. A power cut
discards volatile state and evaluates what the next process can recover.
The model counts a staged early end as part of the committed database state.

| Model action | Rust correspondence |
|---|---|
| `Commit`, `Ack` | The actor commits in SQLite and the listener ACKs after receiving the result. The modeled candidate syncs the WAL before returning a successful commit. |
| `Rename`, `ReportSpool` | The publisher renames a staging file and returns success. The candidate syncs the payload before rename and persists the destination directory entry before returning. |
| `Unlink` | Replay removes the file after commit. A power cut can preserve the unlink while rolling back a commit whose WAL was unsynced. |
| `FlushDatabase`, `FlushPayload`, `FlushDirectory` | A checkpoint or filesystem writeback can persist pending data before the cut. |

TLC checks that acknowledged live events stay in the database and that
an event reported as spooled or unlinked by replay remains recoverable
from either the database or the spool. Turning off WAL sync exposes loss
of an ACK and loss after an unlink, including loss after replay of a
previously synchronized spool file. Turning off either spool sync exposes
loss after a successful spool return.

The candidate assumes synchronization reaches stable storage, including
directory entries for any newly created ancestors, and that a checkpoint
preserves SQLite transaction atomicity. The model abstracts reservation
capacity and expiry, which are covered by `SpoolReservations.tla`.
The shipped writer uses
[SQLite WAL with `synchronous=NORMAL`](https://www.sqlite.org/pragma.html#pragma_synchronous)
and publishes spool files with unsynced rename. On macOS,
[SQLite's `fullfsync` option](https://www.sqlite.org/pragma.html#pragma_fullfsync)
requests `F_FULLFSYNC` when supported by the filesystem.

#### Write latency

An isolated release build on Apple Silicon macOS compared three settings
over three rounds, rotating their order. Each setting used 1,200 live
events with a single writer, 4,608 live events across twelve writers, and
144 offline start/end pairs. Live timings cover the Unix-socket handshake
and ACK. Offline timings include launching `chevron event`. The benchmark
checked the live rows and replayed each offline spool to verify all pairs.

| Setting | Live, single writer p95 | Live, twelve writers p95 | Offline start p95 | Offline end p95 |
|---|---:|---:|---:|---:|
| Shipped settings | 0.14 ms | 1.32 ms | 6.12 ms | 6.07 ms |
| SQLite `FULL` and spool file and directory sync | 0.19 ms | 1.15 ms | 27.13 ms | 17.85 ms |
| Both paths additionally request a device flush | 6.07 ms | 62.84 ms | 40.94 ms | 28.19 ms |

The spool prototype synced each staging file before rename and both the
destination directory and its parent afterward. The device-flush variant
also used SQLite `fullfsync=ON` and called `F_FULLFSYNC` on the spool file
after the directory syncs. A start publishes both a reservation and a
request, while a matching end replaces the reservation with one request.
On macOS, ordinary `fsync` can leave the device's write cache volatile.
See [Apple's `fsync` documentation](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/fsync.2.html).

With twelve writers, 4,592 of 4,608 ACK waits exceeded the client’s 25 ms
socket read timeout in the device-flush variant. The benchmark waited for
each ACK to measure its latency. Production clients that hit the timeout
also attempt a spool write, so this measures the pressure on the live ACK
path while offline publication costs are measured separately.

### Batching history commits

[`HistoryBatch.tla`](HistoryBatch.tla) models a bounded batch of live and
replayed events. The first admission sets a deadline. A full batch or
the deadline starts the transaction, and a successful storage flush
releases its completion receipts. A failed transaction leaves replay
files eligible to retry. Power loss clears the pending batch and its
receipts while preserving confirmed storage and synced spool files.

| Model action | Prototype behavior |
|---|---|
| `Admit`, `Tick`, `OtherTraffic` | The actor collects history events while handling other messages. It checks the fixed deadline before every receive, including during sustained traffic. |
| `Begin`, `Commit`, `Abort` | The actor applies the batch in one SQLite transaction and releases successful receipts only after commit. Each event uses a savepoint so a rejected row can roll back locally. |
| `Ack`, `Unlink`, `PowerCut` | Live ACKs and replay unlinks require receipts. The power cut discards a transaction that has yet to flush, leaving its replay files available after restart. |

TLC checks that collection ends with a write or outage, that writes
resolve given a responsive storage layer, and that receipts cannot
expose an ACK or unlink before stable commit. A batch can contain a
permanently rejected replay entry alongside a valid event. A successful
outer commit stores and reports the valid event while leaving the rejected
entry in the spool. An outer abort issues no success receipts. The
counterexample runs discard the valid event, report success for the rejected
entry, report success after an abort, or starve a partial batch by renewing
its deadline on unrelated traffic.
The spool durability assumptions are the same as in
[`HistoryPowerLoss.tla`](HistoryPowerLoss.tla).

#### Real client benchmark

An isolated release build on Apple Silicon macOS used the real
`chevron event cmd-start` and `cmd-end` subprocesses, including launch,
the 25 ms socket read timeout, and any fallback writes. The experiment
compared three collection windows with a cap of sixteen events per batch.
Durability variants used SQLite WAL `synchronous=FULL` and `fullfsync=ON`.
Their fallback spools synced the file and directories and requested a
device flush after publication, as in the power-loss benchmark.

Across three runs per setting, the measured workload was 480 serial
events and 2,304 events with twelve concurrent writers. The client
reported each invocation of the actual fallback path. All writes reported
success, every command pair was present after restart and replay, and
replay cleared the spool.

| Live write setting | Serial client p95 | Twelve writers client p95 | Fallbacks with twelve writers | Mean events per batch commit |
|---|---:|---:|---:|---:|
| Shipped settings | 5.21 ms | 21.07 ms | 0 / 2,304 | |
| Device flush per event | 9.96 ms | 310.00 ms | 516 / 2,304 | |
| Device flush per batch, 1 ms window | 11.91 ms | 17.88 ms | 0 / 2,304 | 2.61 |
| Device flush per batch, 4 ms window | 17.11 ms | 20.31 ms | 0 / 2,304 | 3.05 |
| Device flush per batch, 8 ms window | 23.15 ms | 27.95 ms | 0 / 2,304 | 3.36 |

The 1 ms window had the lowest client p95 among the batch settings at
both concurrency levels. Per-event device flushes caused 516 fallback
writes under load, where both the ACK wait and spool publication
contributed to client latency. The measurements cover steady-state live
publishing. The prototype used the existing serial spool replay at
startup, where each replayed event waits for its own commit receipt.

## Live prompt reconnect

`LivePrompt.tla` explores two directories, a bounded event mailbox that can
fall behind, debounce, overlapping renders, and two observed reconnects.
Only the latest render for the current shell cycle and connection may
paint. A daemon event is a hint to sample current state. The subscriber
notifies the shell after reestablishing its connection, and Zsh immediately
starts a new render whose request ID supersedes older work. On a directory
change, Zsh tears down the old subscription and cancels its queued redraw.

The model treats the reconnect marker reaching Zsh as the point at which
it can distinguish old work. It abstracts ZLE and PTY behavior and the
time needed to detect the disconnect. The Rust shell regression delivers
the old completion after the marker and before the new result to verify
that it leaves the prompt alone.

A current render can finish after accept-line collapses the prompt and before
the next precmd advances the cycle. The model checks that the completion
leaves the collapsed prompt intact. During a PS2 continuation, a current
completion can update the stored prompt for the next natural repaint. The
model checks that it skips `reset-prompt`. Each guard has a separate
counterexample. The PTY suite exercises a live event burst during PS2.

`RedrawDelivery.tla` models a full one-slot mailbox, coalesced hints, a
debounced render, and an outage that can outlast the old retry budget.
An older queued hint can redraw the final state because the render
samples current status. After a daemon recovery, the shell helper keeps
retrying and the reconnect marker triggers a redraw even with an empty
mailbox. TLC checks eventual painting after the final change, assuming
recovery and progress for event reads, retries, and renders. The PTY
regression changes branches while the daemon is down and waits for a redraw
with no post-restart event or keystroke.

## Foreground Git prompt startup

`ForegroundPrompt.tla` starts before a daemon socket is available. It
explores connecting immediately or waiting for startup, the HELLO handshake,
and `PROMPT_STATUS_WAIT`, falling back to `PROMPT_STATUS` and then the older
`STATUS` request on the same connection. It models fragmented replies and checks that a foreground
prompt in a worktree eventually returns, that daemon replies fit the
original transport budget, and that expiration leaves the local branch
available. `PromptDeadline.tla` covers the daemon's separate wait after a
request reaches the actor.

Disabling `ShareHelloBudget` allows silence during HELLO to time out before
the transport deadline. An explicit rejection may still return immediately.
A buffered greeting may wait for the client to run. Disabling `CheckHelloDeadline`
lets the client start the request after its deadline.
Disabling `KeepFragmentDeadline` lets partial replies extend the budget.
Disabling `KeepLegacyDeadline` starts a new budget after the old daemon
rejects a newer request. The [client](../../src/daemon/client.rs) reapplies
the remaining timeout on each socket read or write and retains the same
deadline for the compatibility request. CLI regressions exercise fragmented
HELLO and status replies, a greeting slower than the standalone query timeout,
and timely and late legacy status replies.
The model assumes local Git branch discovery and individual socket connects
return promptly. It abstracts process startup and rendering. Ticks can elapse while either peer waits to run.

## Idle Git changes, scan identity, and overload

| Model | What it checks | Rust correspondence |
|---|---|---|
| `LiveCache.tla` | After the final edit, expiration, repeated sampling, and successful refresh eventually paint the new version. An edit can occur without a watcher hint and a render can sample before a scan completes. Watch callbacks for working-tree edits leave the snapshot servable. Disabling `UseCachedCounts` reproduces a zero-wait prompt that discards every cached answer and never repaints with counts. With the heartbeat disabled, `IdleSettles` also requires redraws to stop once edits cease. A render that samples a snapshot a Git metadata change invalidated paints no counts, and `LiveCache.countless.cfg` checks that it is repainted without the idle heartbeat; disabling `OwedRedraw` leaves it countless. A prompt that waited reports the miss after painting, possibly after its scan installed; disabling `ReportSeesInstall`, which hints at once in that case, also leaves it countless. | The live subscriber forwards the daemon's idle heartbeat to Zsh. A prompt sample beyond the TTL queues a refresh. A completion broadcasts a second hint when its counts changed or a prompt was answered without counts since the last install. A prompt answered by the scan it waited for owes no hint. The PTY regression uses the production heartbeat and creates an untracked file with the watcher disabled. |
| `RepositoryIdentity.tla` | A visible identity change during a scan causes rejection, and a cache lookup rejects a mismatched identity. `NoFalseClean` forbids installing an unreadable scan as clean. It also checks readable scans for filtered deletions and type changes, edits without a configured filter driver, and empty and nonempty intent-to-add entries. Disabling `CountStructural`, `CheckDriver` or `CountIntent` loses a real change. For configured filters the model distinguishes a recorded smudged checkout from an edit or a mode change. The model accepts a timestamp change with matching checkout evidence. Disabling the byte comparison, worktree check or mode check hides a real edit. The model checks classification for these inputs. Git porcelain tests check the inputs and results against real repositories. | Daemon scans compare symbolic HEAD and its resolved target before and after computing. The split-index CLI regression checks daemon and inline rendering when libgit2 fails. Standalone `STATUS` cache hits check the discovered Git directory and branch. The regressions change HEAD between samples and change the expected Git directory at the same worktree path. |
| `WarmPrompt.tla` | After a Git metadata change such as `git push`, a prompt whose cached counts predate it never shows those counts, even if the watcher reports the change late. A prompt after a command and the next empty Enter never show pre-command counts. `JoinedScanReplaced` requires a newer scan when the command joined an older one, even without a waiter. `ShareEligibleScan` requires a waiting command prompt to accept a matching, current scan begun between the command and the request. Disabling `ReuseShared` discards that result. Disabling `CheckSharedStamp` accepts mismatched metadata. `WarmPrompt.slow.cfg` covers `Hopeless` worktrees, whose scan history rules out waiting, so they answer at once. Disabling `CheckStamp`, `DropInvalidated`, `RequireRequestOrder`, `WaitForScan`, or `BranchAfterCommand` shows outdated counts. | A fresh snapshot can answer immediately, so the metadata check must cover even a hit inside the TTL. An in-place rewrite of the local or upstream ref preserves directory metadata. Disabling `StampHeadOid` or `StampUpstreamOid` misses the new target. The model distinguishes an included config changing the upstream or effective file mode from changes to explicit and default Git ignore files. Disabling `StampUpstream`, `StampFileMode`, `StampExcludes` or `ResolveDefaultExcludes` leaves old counts eligible even with `CheckStamp` enabled. Each prompt and standalone query sends a stamp of the Git metadata files and ref directories its counts derive from. The actor records a mismatch with the cached scan's stamp as one invalidation, treats an invalidated snapshot as a cold miss, and waits for an eligible scan whenever the worktree's scan history expects one within the prompt's limit. The actor rejects pre-command snapshots across requests, including results from a worker already running. The model abstracts dispatch of its replacement as an immediate start. It rescans when a completion predates the command, has mismatched metadata on a shared scan, or loses to an invalidation. The socket regression controls worker dispatch, metadata, and watcher timing. The model assumes reliable ordering of command completion and dispatch. Kani checks the timing comparisons separately. The regressions push a ref with and without the watcher, in fast and slow worktrees, and edit files before prompts that follow a command. |
| `PromptDeadline.tla` | A caller still in the actor queue or waiting for a worker can fall back at its deadline. Full replies fit the caller's budget. Without safe cached counts, a scan expected to fit keeps its entire budget. `ScanAdmission` compares the wait decision with an independent prediction that the scan fits. Disabling `AdmitFittingScan` skips every scan. Disabling `KeepScanDeadline` shortens a positive wait and disabling `CapBudget` allows a late reply. | The listener caps scan completion at the requested deadline. With a zero scan wait it allows just the cache lookup within the transport timeout. Regressions cover a queued request that outlasts the deadline, a command, and a branch switch from another shell. |
| `SpoolCapacity.tla` | Two writers near a two-entry cap can publish at most the remaining capacity, with replay freeing slots concurrently. | Writers hold a filesystem lock from the count through rename. Replay removes entries independently. The Rust regression races eight writers for one slot at the full-size cap. |

The idle fallback uses the existing one-minute heartbeat. Freshness still
depends on successful Git reads, actor and shell scheduling, and the shell
processing its subscription. The identity model uses distinct sampled
identities. Two transitions away from and back to the same HEAD between
samples still depend on the watcher, and same-branch changes can remain
cached until invalidation or TTL expiration. The deadline model abstracts
wall-clock discovery and scheduling costs.

## Zsh cursor reports and transient prompts

`ZshTerminal.tla` follows one command from the preexec cursor query through
the next prompt. It models a printable burst arriving at the input probe
or during the read, including a typed `R` that ends the read before the
terminal's answer. TLC checks that the burst reaches the next prompt in
order and that an interrupt restores terminal mode. Separate mutations
remove the preexec sweep and the precmd linger to expose late reports.

| Model action | Shell transition |
|---|---|
| `Fragment` | A partial cursor report can finish in the original read or resume in the drain. Disabling `ResumeFragment` exposes the printable tail to the editor. |
| `Probe`, `ReceiveReport`, `MissedReport` | `_chevron_query_row` probes pending input in raw mode, reads a cursor report, and reinjects printable input including a consumed delimiter and its tail. |
| `FinishDrain`, `Interrupt` | A partial preexec reply drains before echo resumes. The sweep and linger consume delayed responses in their respective raw windows. The Zsh `always` blocks restore terminal settings and close the descriptor. |
| `FinishCommand`, `Resize`, `FinishRewrite` | `_chevron_precmd` checks saved geometry before its second query and again immediately before rewriting the transient row. |

With `RecheckGeometry` disabled, TLC finds a resize after the second query
starts and before the rewrite. Previously, shrinking from 120 to 60
columns during the delayed second query made the rewrite erase the
preceding command's line. The PTY regression checks width and height
changes during the query, and verifies recoloring with stable dimensions.

The model abstracts terminal bytes, wrap arithmetic, and descriptor ownership.
It tests one resize after the initial row is saved. Late reports in the
drain scenarios arrive within the modeled drain window, with silence also
allowed. The typeahead cases cover a successful report and a delimiter
truncation. The [shell PTY suite](../shell_pty.rs) exercises real Zsh,
including late replies, typed input and Ctrl-C.

`ZshCursorCycles.tla` covers a report from one command outlasting its
read timeout and drain, then arriving during the next command's preexec
read. The report carries a valid earlier row. A fresh reply to the next
precmd query can let both rows pass the range checks.

Chevron stops sending cursor queries for the rest of the Zsh session
when a report remains outstanding after the bounded drain. Transient
prompts still collapse and retain their neutral color. If the drain
receives the outstanding reply, later commands can recolor. With
`StopAfterUnresolvedReport = FALSE`, TLC shows an erase outside the
active command's rows. PTY tests exercise an unresolved preexec or
precmd reply across three commands and verify that recoloring resumes
when the late report arrives within the drain window.

## Zsh accept-line and command history

`ZshAcceptLine.tla` models up to four init or plugin loads followed by
one Enter. `SourceChevron` preserves the saved target on a repeated init,
and `CallChevron` uses the built-in widget on reentry. TLC checks that
the wrapper chain terminates, collapses at most once, and accepts the
line once. It models one plugin that delegates to its saved widget. The
PTY suite exercises a plugin loaded before Chevron, repeated init, and
a plugin reloaded after Chevron that creates a wrapper cycle.

`ZshHistory.tla` models up to three prompt cycles. A start that fails or
is skipped leaves no ID. `Precmd` sends the end for the current ID using
the command's exit status and clears the ID before the next prompt.
TLC checks the pairing across ordinary completion, Ctrl-C, and empty
Enter. The interactive PTY regression uses a stub publisher to verify
the actual hook arguments for a foreground Ctrl-C, a leading-space
line, a failed start, and a subsequent command exiting with status 1.
The model covers commands that return to precmd and assumes that an
attempted end with a valid ID reaches the publisher.

## Spool reservations

`SpoolReservations.tla` explores competing starts, a full three-slot
spool, a publisher crash between reserving and publishing a start,
and a daemon restart before the matching end. A new start must have
room for its request and a disk-backed reservation. A matching spooled
end replaces that marker at the same path, preserving capacity. A live
end can commit before its start is replayed. Its durable receipt releases
the marker, while a previously materialized end remains available for
replay. The model checks capacity, preservation of accepted ends, and
eventual expiry of abandoned reservations when time and cleanup progress.

Rust uses the same filesystem writer lock for publication and cleanup.
Replay unlinks a request after commit and rechecks expired markers under
the writer lock before unlinking. Reservations become reclaimable after
seven days from creation. A command that runs longer can still use its
slot until cleanup reclaims it. If the daemon stays down, writers can
reclaim expired markers when they need space. Existing `.req` files
still replay. The new `.slot` files survive an older daemon, which
ignores them until an updated daemon can read them. The model covers
process restarts with the same state directory and reservation-aware writers.

## Watch coverage

`WatchCoverage.tla` explores two worktrees sharing Git metadata, one
live-worktree watch slot, a newly created directory, and a directory budget
overflow. TLC checks that shared refs and edits to `info/exclude` reach both registered worktrees,
private changes reach only their owner, and evicting one worktree preserves
the shared watch for the other. A new directory is eventually enrolled
if the root remains active and within budget. Listing the directories and
starting the watch are separate steps. A directory created between them
raises no event, so the daemon lists again once the watch is running and
queues a rescan if the result differs. The counterexample run independently
disables fan-out, shared-watch retention, the watch cap, topology
reconciliation, and that second listing.

A subscription can arrive before a repository exists. The first prompt that
discovers it must allow enrollment while a slot stays available. The main
tree's child is ignored but contains a tracked file. The linked tree has an
ordinary child. Both require coverage within budget. Edits to an explicit
`core.excludesFile` or the default Git ignore file must reach live trees
with a running watch and room for the parent. The counterexamples disable
`RetryDiscovery`, `IncludeTracked`, `WatchExcludes` and `ResolveDefaultExcludes`
independently.

A linked-worktree regression also changes `info/exclude` with the watcher
disabled to check the metadata stamp, then injects a watcher event with
an unchanged stamp to check routing separately.

In Rust the cache actor retains shared Git metadata roots until the last
owner is evicted. Live subscriptions take priority over cached worktrees
for native watches. macOS uses recursive FSEvents roots. Linux enumerates
directories under a shared inotify budget and replans when a watched path
gains or loses a subdirectory. `Cap` abstracts the available instances.
`GrowOverBudget` and `RegainCapacity` model a worktree losing and regaining
directory coverage as its share changes. A root-only watch relies on the
idle heartbeat for deeper edits in live shells.
The model assumes a running watch reports new directories and that a watch
can be installed. The PTY regression creates a nested directory and verifies
redraw after another write inside it. Rust also checks a directory created
while the watch starts, native shared-watch retention, and the
directory-budget fallback. The existing branch-cycle model checks rejection
when the filesystem event from an A → B → A checkout has reached the cache
actor. `WatchReplacement.tla` and the Rust
reference test cover moving or replacing the Git directory. A late scan
cannot restore the previous watch or install after two observed
replacements have restored the original pathname. Replacing the watch
also discards the cached snapshot. Disabling `DropSnapshot` retains counts
that could be served as a fallback when the original pathname returns.

`AgedFallbackSafe` checks the additional eligibility rule for snapshots at
least 30 seconds old. `Grant` models a successful local registration by
one of the two native workers. Disabling `MatchEnrollment` lets a delayed
grant apply to a replacement. Disabling `RequirePriorCoverage` lets a scan
that began before registration qualify. Disabling `RevokeWait` leaves a
listener holding counts across a coverage gap. The model assumes that
watch losses reach the worker. It cannot prove that the kernel delivers
every event. Rust tests exercise real registrations, partial directory
and ignore-file plans, and worker teardown. Kani checks the strict time
comparisons, invalidation barriers and the fallback decision. The
`GitCache` age bound describes the ordinary, uncovered case.

`WatchReplacement` also models a missing Git ignore directory, its creation,
and replacement at the same path. `PlanIgnore` records the directory identity
before registration. Disabling `CheckIgnorePlan` lets a stale registration
grant coverage. Disabling `RevokeIgnoreChange` keeps a fallback across a
directory change. Both violate `AgedFallbackSafe`. The CLI regression checks
that coverage follows creation and removal. The Zsh PTY regression checks
that creating the first rules updates an idle prompt.

`LiveCache.tla` also covers replacement of a live worktree's watch set.
An edit between dropping the old watch and installing the replacement
cannot queue a callback. TLC checks that the replacement is installed and
the final edit eventually paints, with the topology hint and idle heartbeat
available. The heartbeat-free configuration also checks that covered edits
eventually paint even when a scan was already running. An invalidation
during the scan causes rejection and a retry hint. Disabling `SignalCovered`
allows the last callback to be lost. A callback queued under the old watch generation must be ignored
after registration. Disabling the generation check produces a counterexample.

## Capture PTY shutdown

The Kani harness `resize_write_precedes_pipe_close` models the sequentially
consistent ordering between one resize handler and guard teardown. A
handler must enter the active count before loading the pipe descriptor.
Teardown disarms the route before checking for a zero count. This model
assumes the OS delivers the signal and the nonblocking write returns.
The isolated PTY test exercises actual signal delivery, overlapping
registrations, and restoration after both return and unwind.

`CaptureShutdown.tla` models a bounded burst of terminal input and child
output. A partial input write can leave a queue while the child emits
output and exits. Capture may observe the exit in a later poll iteration.
The peer can stay open or signal hangup, including a HUP-only notification
with data still available.

| Model action | Capture behavior |
|---|---|
| `QueueInput`, `WriteInput` | The [input queue](../../src/pty.rs) holds bytes that the nonblocking master could not accept and flushes them in order. |
| `ChildExits`, `ObserveExit` | The [capture loop](../../src/capture.rs) checks direct child exit before each poll and stops reading terminal input once it observes exit. |
| `PeerHangsUp`, `ReadOutput` | The loop reads on `POLLIN` or `POLLHUP`. It copies every output chunk to the terminal and saves only the prefix permitted by the file cap. |
| `Finish` | After child exit, a poll with no buffered output lets the loop return even if a descendant still holds the slave open. |

The master can accept any prefix of the pending input, including zero
bytes. `InputInOrder` checks that the bytes sent followed by the bytes
still queued reconstruct the entire original input. Disabling
`KeepBlockedInput` loses the suffix when a write makes no progress.
The model assumes a live input channel until shutdown. The Rust proof
also checks how the queue handles a broken pipe.

On each read the model uses the file's remaining budget and marks truncation
if the chunk loses bytes. `CaptureKeepsPrefix` checks the result against
the entire stream displayed so far. The model also checks input order,
complete draining before exit, and eventual return after the direct
child exits. The progress check assumes output stops arriving after exit
and that terminal and file writes can complete. The socketpair regression
stages 20,000 bytes of output after the input direction fills, then reports
child exit while retaining the peer. It checks the full terminal output,
the capped file, and that the loop returns without retrying the queued input.

## Running the checks

Run the checker with Java and the official
[TLA+ tools jar](https://github.com/tlaplus/tlaplus/releases/tag/v1.7.4).
The runner discovers every checked-in `.cfg` in this directory. Name a
configuration `Module.cfg` or `Module.variant.cfg` to select `Module.tla`.
Pass configuration names without `.cfg` to check a subset. CI runs all
passing configurations and the cases in [counterexamples.txt](counterexamples.txt)
on Linux. Each counterexample disables a guard and must fail the named
property with TLC's expected exit status.

```bash
bash scripts/check-tla.sh /path/to/tla2tools.jar
bash scripts/check-tla.sh /path/to/tla2tools.jar GitCache.eviction ZshCursorCycles
bash scripts/check-tla.sh /path/to/tla2tools.jar --counterexamples
cargo test --locked --lib git_cache_matches_reference_over_message_orderings
```

### Model coverage

```bash
bash scripts/check-tla.sh /path/to/tla2tools.jar --coverage BashHistory ZshCursorCycles
```

TLC reports how often actions and expressions contribute to state
generation. For example, the `FinishSweep` row shows whether the
`ZshCursorCycles` configuration exercised the drain transition. A zero
action count calls for checking the constants and guards that make the
action reachable. Counts describe the state space of that particular
configuration, so use them alongside the model's assumptions and the
properties it checks. [TLC coverage documentation](https://lamport.azurewebsites.net/tla/book-01-08-21.pdf#page=268)

For a specific scenario, use a configuration that reaches it and an
expected counterexample that fails when its guard is disabled. This
checks that the relevant invariant or liveness property can detect the
regression. Use a Rust or PTY regression to check the corresponding
implementation. CI keeps the ordinary runs free of coverage instrumentation
because collecting counts adds overhead.

### Implementation checks

The Rust property test exercises the production actor's cache transitions
against an independent reference model. It uses a virtual clock and generates
overlapping scan starts and completions, observed invalidations, branch
changes before their watcher events, Git directory moves, lockfile churn,
and reads across TTL boundaries.
Proptest can shrink a failure to the message sequence that reproduces it.
The deterministic eviction regression reproduces a completion arriving after
the actor has discarded that worktree's invalidation record.
The daemon socket and shell PTY suites cover the real integration paths.
