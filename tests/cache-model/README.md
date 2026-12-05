# Git cache verification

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

## Correspondence with the daemon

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

Run the checker with Java and the official
[TLA+ tools jar](https://github.com/tlaplus/tlaplus/releases/tag/v1.8.0).
CI checks the same model with TLC on Linux.

```bash
bash scripts/check-cache-model.sh /path/to/tla2tools.jar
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
