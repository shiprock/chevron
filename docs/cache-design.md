# Cache contracts and design review

This proposal was reviewed against `master` at commit 55a2f4f on 2026-09-14.
The kill switch shipped in #26. As of 8a5c755, file-backed probes share
[bounded storage](../src/cache.rs). See the [probe cache rollout plan](cache-rollout.md)
for the remaining correctness work and the proposed transition to daemon ownership.
Beads epic `beads_plx-rzh` tracks implementation and release status.

## Purpose and scope

A cache may reduce work or supply explicitly permitted stale data. It must not
change whose data is displayed, execute data as shell code, revive an invalidated
result, corrupt another file, or prevent the terminal from accepting input.

The scope includes shell rendering, startup hints, custom-command output, daemon
Git status, weather/location data, and health probes. Command history, captured
command output, and other durable records are not caches: they need separate
retention, durability and migration rules and must not be deleted by cache GC.
Probe caches themselves are owned by the daemon in memory. The filesystem holds a
runtime root for the socket and lock, a state root for durable records, and nothing
that a prompt process reads as data. Broader architectural decisions this review
raised are recorded in [architecture.md](architecture.md); the daemon protocol and
its upgrade policy are specified in [protocol.md](protocol.md).

Relevant current code: [shell integration](../src/shell.rs),
[prompt writer](../src/main.rs), [command cache](../src/segments/custom_command.rs),
[daemon state](../src/daemon/state.rs), [daemon compute](../src/daemon/listener.rs),
[daemon client](../src/daemon/client.rs), [daemon protocol](../src/daemon/proto.rs),
[daemon lifecycle](../src/daemon/lifecycle.rs), [daemon paths](../src/daemon/paths.rs),
[weather](../src/weather/mod.rs), and [health](../src/health/cache.rs).

## Design decisions and rationale

| Decision | Rationale |
|---|---|
| Compose current cheap segments synchronously; refresh slow probes asynchronously | Avoid routine placeholder flicker without reusing the previous cycle's exit status, jobs, environment or config; measure the probe-free path before implementation |
| Use a neutral placeholder only when composition exceeds its budget | Preserve responsiveness on slow paths without making every prompt pay the visual cost |
| Retire the shared rendered startup cache; initially emit a no-op snippet | Startup cannot validate final config/environment; close the poisoning path without introducing new startup presentation machinery |
| Separate publication ownership from atomic writes | A complete write can still contain an obsolete result |
| Own every probe cache in the daemon; keep nothing a prompt reads on shared disk | One coordination model replaces cross-process locks, temp files, GC and symlink rules; domain policies stay separate because freshness, privacy and offline requirements differ |
| Treat command TTL as explicit permission for bounded staleness | Cwd alone cannot capture environment, files, network, credentials or side effects |
| Include repository incarnation and generation in daemon tokens | Eviction/recreation must not validate an old completion |
| Add versioned cache-only and compute daemon requests | The existing status request computes on miss and the client computes inline on timeout; neither can serve a probe-free foreground |
| Treat actor death as a daemon fault that exits for respawn | Without the inline fallbacks a dead actor would silently remove the Git segment until a manual restart |
| Verify peer credentials on every socket connection, in both directions | Directory permissions can be defeated by precreation; peer UIDs cannot |
| Stop and status go over the verified socket; the lock holder is the only PID source | A pidfile in a shared directory is attacker-writable |
| Broadcast computed changes with a generation, not filesystem events | Many panes must not spawn many workers for a no-op |
| Bound recompute by measured cost and degrade detail first | A slow repository under churn must not pin a core or lose its segment |
| Mint the session identity at init without a fork and share it with history | One identity, one fewer startup fork, no inherited authority |
| Print one stderr line at init for security findings | Nobody runs doctor unprompted |
| Run one resident client per shell instead of per-prompt processes (decided 2026-09-17) | Removes every spawn from the prompt cycle and absorbs the shell-side logic this design would otherwise add; the measurement slice confirms the spawn cost first |

Evidence status of the findings, as recorded in this repository: literal prompt
expansion and cross-directory command-output reuse have red/green regression tests
in PR #23. The two-open prompt read race, custom-cache symlink write-through and
weather display-option mismatch are confirmed by inspection of the referenced code
but have no committed reproduction; the slice that fixes each must first land a
failing test that demonstrates it. The daemon late-insert race and multi-writer
publication schedules are code-level findings; controlled interleaving tests must
establish their behavior before implementation. Existing fixes in PRs #15 and #23
are useful foundations, not proof of these contracts.

## Threat model and assumptions

Protect against accidental concurrent writers, crashes, malformed/oversized local
entries, untrusted project-derived text, and another OS user precreating objects
in shared temporary locations. An attacker already executing as the same UID can
usually modify shell startup/configuration too; cache permissions are not isolation
from a compromised account. Credentials and project paths can still be sensitive
and must not leak through filenames, world-readable files or routine diagnostics.

The shared-location exposure is concrete today. The prompt cache directory falls
back to `/tmp` when `XDG_RUNTIME_DIR` is unset, which is the normal state on macOS
and on Linux sessions that did not pass through a systemd login, such as containers
and non-systemd distributions. The instant-prompt spool file uses `TMPDIR`, falling
back to `/tmp`; macOS sets a private per-user `TMPDIR` by
default and most Linux sessions do not. Wherever one of these resolves to a shared
directory, another local user can precreate the per-UID directory or the PID-named
file. The kill switch and secure storage slices must be verified on both
configurations, not only on a single-user development machine.

The daemon shares that boundary. Its socket, lock and pidfile resolve to a per-UID
directory under `/tmp` when `XDG_RUNTIME_DIR` is unset, and so does the state root
when `HOME` is unset. Releases before the runtime-directory check created that
directory with a call that followed existing paths and only then tightened
permissions, and the client connected to whatever socket was there with no peer
check and sent every command line and working directory as history events: another
local user who precreated the directory received the victim's command history. As
implemented now, `src/private_dir.rs` validates the runtime and state roots (no
symlink, owned by the effective UID, mode 0700) before any connect, lock, bind,
pidfile read or spool write; clients also require the socket's peer UID to match,
the daemon refuses to serve from a directory that fails, and doctor reports it.

Do not treat an arbitrary override directory as safe because the user supplied it.
Conversely, paths such as macOS `/tmp` have legitimate platform-owned aliases: the
implementation must distinguish those from untrusted cache-child symlinks.
Filesystem access can stall below userspace even after validation. A deadline around
an ordinary blocking read is not a guarantee that the read will return; the transport
and render coordinator must preserve shell responsiveness independently of workers.

## Invariants and consistency model

1. Only the owning shell may install its rendered prompt or tmux-title result.
   Every response belongs to a shell session, prompt cycle and request.
2. A response is a complete validated snapshot. Metadata and payload cannot come
   from different file opens or different writes.
3. A known invalidation wins over any computation started before it. A rejected
   completion cannot publish to disk, update a title, or become fresh by receiving
   a new completion timestamp.
4. A hit requires the correct namespace, schema, semantic key and freshness
   policy. A parse failure, future timestamp, incompatible schema or unsafe file
   is a miss, never executable instructions or an automatically trusted fallback.
5. Shell expansion, ANSI styling, terminal controls and tmux formatting are
   separate output languages. Cached data remains data until its final renderer.
6. All reads, values, concurrent work, queues and metadata maps have finite
   bounds. Cache failure cannot introduce an unbounded UI wait.
7. File publication is atomic on supported local filesystems. Power-loss
   durability is not promised: lost/corrupt cache entries may be recomputed.
8. Staleness is domain-specific and explicit. A Git snapshot is not an atomic
   filesystem transaction, and a weather observation is not current merely
   because its file was just read.
9. No process trusts a directory, socket, lock or PID it has not verified belongs to
   its own UID. Peer credentials are checked before any byte is sent or served.
10. Subscribers learn about changes in computed state, never about raw filesystem
    events, and every notification carries the generation it describes.

Correctness is relative to captured inputs and observed invalidations. Chevron
cannot detect every filesystem change instantaneously or infer arbitrary command
dependencies. The design must expose these limits rather than imply stronger guarantees.

## Shell presentation and transport

The shell owns `session`, `cycle`, `latest_request`, and the last accepted response.
The binary generates the init script once per interactive shell start and embeds a
fresh random session identity in it as a literal, so no fork is needed to mint one.
PID alone is insufficient. A forked subshell inherits the variable but not the
authority: publication requires `ZSH_SUBSHELL` or `BASH_SUBSHELL` to be zero, and
fish uses its equivalent. The same identity replaces the separate history session
request, removing that startup fork as well.

The transport is a resident client per shell, decided on 2026-09-17 and recorded in
[architecture.md](architecture.md). Init starts one client process for the shell; it
manages control and relay connections, performs `HELLO` once per connection, and
exchanges frames with the shell over a persistent pipe. Where this section says
worker, read the client's handling of one cycle request: superseding is a message
carrying the new cycle token, not a process to reap, and the client abandons the old
cycle's work. The bounded nonblocking reader, the frame format and the acceptance
rules below apply unchanged to the pipe. If the client is not ready within the
foreground budget, the cycle uses the over-budget fallback and installs the frame when
it arrives. A closed pipe is restarted a bounded number of times per session, after
which the shell falls back to bounded synchronous rendering.

At each `precmd`, capture exit status, duration and job count before other hooks
alter them. Advance the cycle and launch/render using that immutable context.
The client loads config once and reloads it when the file changes; it collects each
cycle's inputs once and does not write a shared final-prompt cache. Explicit `CHEVRON_CACHE_FILE` writes are removed
from the generated v2 path. Shell, config and protocol compatibility are negotiated
rather than guessed from the presence of `%{`.

With a resident client, the v2 async design composes current cheap segments synchronously in the Rust
renderer, using a cache-only snapshot of typed probe data, then refreshes only slow
probes asynchronously. The foreground phase must not start Git walks, commands,
network requests or health probes on a miss. Missing/invalidated probe data is omitted
or shown as unknown; it is never borrowed from a previous complete prompt. Updated
probe data is composed with the captured current-cycle context and accepted token.
Do not duplicate the Rust renderer in shell code.

Separate [Git requests](protocol.md#git-requests) from the optional
[probe exchange](protocol.md#probe-cache-exchange). Today's prompt uses
`PROMPT_STATUS_WAIT` with a scan budget and a command boundary. The v2
`PROMPT` preserves those semantics. A resident client that cannot afford a
foreground Git lookup omits counts and requests bounded validation in the
background. A zero wait still permits worktree discovery and metadata reads.
Never substitute an unvalidated pre-command result.

For eligible non-Git probes the proposed `SNAPSHOT` reads cached values in
one round trip. It never schedules work. Separate requests admit refreshes.
Follow [protocol negotiation](protocol.md#compatibility-and-connection-state)
on mixed installations. Use only supported operations, leave a running daemon
alone and follow the [execution matrix](cache-rollout.md#who-executes-a-command)
when a feature is unavailable. A resident client never falls back to an inline
foreground Git scan.

The [foreground measurements](#foreground-measurements) set a 16 ms target
for the resident path. Use a neutral placeholder only on failure or deadline
expiry. The supervisor must enforce the deadline even if config or cache I/O
stalls. Validate the complete resident path in a PTY before enabling it.
The synchronous integration keeps its current behavior until then.

Within the same cycle, the last accepted prompt can remain visible during refresh.
An event that arrives while work is running records one pending refresh. Subsequent
events coalesce; the final event cannot disappear. Allow at most one in-flight cycle
request and one pending refresh per shell. Superseding sends the client the new cycle
token; the client cancels the old cycle's outstanding probes and command runs, and any
child process it must terminate is addressed by its own process group, never PID zero
or a recycled group.

On `cd`, a new prompt cycle, live-disable or exit, invalidate pending work and
cancel timers as appropriate. Reconnect requests a fresh snapshot; an event is a
resynchronization hint, not a complete journal. Overflow cannot be represented as
"nothing changed." Continuous traffic is rate-limited without starving the final
refresh when the stream becomes quiet. A notification whose generation matches the
last installed frame is dropped without spawning a worker.

Accept a response only if session/cycle/request still match. Preserve the existing
accept-line, transient-collapse and PS2 guards: record a valid response if useful,
but repaint only when it cannot rewrite continuation input or completed commands.
Resize forces re-render/reflow from current terminal geometry. Tmux title updates
also require the accepted token and current pane target; they must respect a user's
priority title. Probe data itself must not be keyed by terminal width or theme.

The internal v2 response is separate from the public `chevron prompt` text output.
Use a fixed-count UTF-8 line frame: versioned ASCII header with validated IDs and
status, one sanitized prompt line, one sanitized title line (possibly empty), and
an end marker. Reject extra records, NUL, oversized fields and incomplete frames.
Do not parse arbitrary TOML/JSON or evaluate escaped content in the shell.

For asynchronous Zsh, accumulate available bytes with a bounded nonblocking reader
(e.g. `zsh/system`'s `sysread`), with a separate response deadline. Readability is
not evidence of EOF: the callback must not call an unbounded `cat`/line read while
a worker or descendant can still hold the pipe. If the required module is absent,
fall back to the bounded synchronous path. Validate this on both supported OSes.
Bash/fish retain their synchronous integrations until they have equivalent tested
async lifecycle support. Encoding and byte limits must survive UTF-8 chunk boundaries.

## Startup behavior and compatibility

A startup hint cannot validate the environment that has not been loaded yet.
The first migration makes the emitted instant snippet a no-op, with no persisted
branch/status/identity and no provider, daemon or config I/O. Any future builtin
startup feedback needs separate UX evidence; it is not part of the kill switch.

The safe default does not redirect stdin/stdout/stderr into the existing predictable
spool file. If startup emits output, preserve it and put the real prompt on a new
line; never erase an assumed startup span after arbitrary `.zshrc` output. This
trades the old seamless startup repaint for simpler correctness. Clean takeover,
startup input/password prompts, errors and Ctrl-C must be demonstrated in PTY tests.
Reintroducing captured startup output would require a separate bounded-buffer design;
a regular file cannot enforce a hard bound on arbitrary redirected shell writes.

Existing pasted v1 snippets do not update when the binary updates. Stop generating
new legacy cache content, use a new snippet marker, and have doctor identify the
old marker with replacement instructions. Do not deserialize or execute legacy
rendered cache entries as a migration step. On first execution of the new binary,
unlink the one known legacy `last-prompt` entry so pasted v1 snippets do not paint a
permanently frozen prompt. Use a validated, owned parent directory and a
directory-relative unlink: never open the payload, follow the final symlink,
recursively remove a directory, or delete arbitrary `CHEVRON_CACHE_FILE` override
targets. Missing is success. Permission errors are reported by doctor with
remediation. An unsafe parent, one not owned by the user or not mode 0700, is
deliberately left alone and reported by doctor as a security finding rather than a
cleanup failure: the pasted v1 snippet keeps reading whatever that directory
contains until the user replaces the snippet.
Retry the idempotent cleanup on later executions if it could not complete. This narrow
migration helper does not depend on the shared root primitive. Test regular files,
symlinks (target survives), missing files, unsafe parents and repeated execution.

A pasted snippet may run before the new binary's first execution; that first startup
cannot be retroactively protected. Old running binaries may also recreate the file.
Doctor must explain reinitializing shells/replacing snippets and retiring old binaries;
packaging must not claim that deletion alone repairs all existing shell processes.
New init must detect an old binary/protocol and fall back to supported synchronous
rendering. Old shells/new binaries retain the public CLI format for a documented
transition period. Never silently re-enable the old shared cache as fallback.

## Domain policies

| Domain | Identity | Freshness and failure | Owner |
|---|---|---|---|
| Shell presentation | session, cycle, request, captured context | fresh synchronous composition; slow probes refresh asynchronously; placeholder only over budget | shell |
| Git status | canonical worktree plus actual gitdir/common-dir identity; daemon incarnation | current 100 ms TTL baseline plus watcher invalidation; invalidated data is not fresh | daemon actor |
| Custom command | command definition, scope path (cwd by default, worktree, global or session), cache schema, digest of declared context values with `PATH` included by default | explicit TTL; never serve expired output after command failure | daemon actor stores, caller computes |
| Weather observations | provider, provider account identity if semantically relevant, location resolution and units | configured fresh TTL; bounded stale-on-error, proposed maximum 6 hours | daemon actor |
| Location lookup | lookup source and declared context | bounded TTL for IP geolocation; explicit coordinates need no lookup | daemon actor |
| Health probe | host and actual target identity, probe/parser revision | existing probe TTL; expired results become unknown rather than falsely healthy | daemon actor |

Cache weather observations, not the rendered line. Render city/icon/font choices
on every invocation. Store resolved location labels separately from provider data;
location overrides must take effect even when an observation is reused. Coordinate
rounding must be an explicit provider-tolerance policy; it cannot silently merge
location-label identity or imply exact-coordinate equivalence. Cache
lookup must not first incur an unconditional IP-geolocation network request.
Account/API-key changes that alter response identity need an opaque account context
or a miss; secret credential values must not be written into keys or diagnostic logs.

For arbitrary commands, file dependencies cannot be inferred safely. Retain the
explicit TTL model, document it as permission to reuse potentially stale output,
and provide an uncached mode. Preserve the implicit 30-second TTL for existing
unversioned configs with a command but no TTL. Doctor warns that this legacy default
is deprecated and recommends writing an explicit TTL (including zero to disable).
Normal prompts remain silent. Neither shorten nor lengthen the effective TTL silently.
Require explicit opt-in only under a new, explicitly selected config schema; generated
configs state their TTL. Test omitted TTL, explicit zero and explicit nonzero values
across migration.

The key has a scope and a declared context. Scope is `cwd` by default for
compatibility, `worktree` for commands whose output is the same anywhere in a
repository, `global` for commands independent of location, and `session` for
commands whose environment cannot be declared, which the daemon can offer because it
is a resident owner keyed by the session identity. The declared context is a list of
nonsecret environment variable names whose values are digested into the key; `PATH`
is included by default so different toolchain environments never share output.
Undeclared environment dependence is the user's responsibility and is documented as
such. The shell sends the cycle's working directory and the current values of the
declared context variables with each request; the resident client overlays them on
its base environment and runs the command after a `LEASE`, under its deadline, output
cap and process-group cleanup, then stores the result with `PUT`; the resident foreground only
reads. A synchronous caller without a resident client can acquire the same
lease and compute within the remaining budget. Commands requiring fresh side effects
should not be cached. TTL zero neither reads nor writes entries. Failure backoff is
separate from cached success: a short bounded retry delay may prevent repeated failed
runs, but must not make expired output valid or survive a relevant key change. Do not
cache stderr, authentication failures as successful data, or incomplete output.

Health checks must identify the inspected disk/device or tool context, not just a
fixed label such as `disk_health`. If identity cannot be established, bypass caching.
Likewise, cwd canonicalization failure is a miss; don't collapse unrelated paths
onto an empty key. Symlinked shell PWD may be displayed logically while cache identity
uses the physical worktree. Linked worktrees share some Git metadata but not status:
changes to common refs can invalidate several worktrees without merging their keys.

## Filesystem roots and on-disk state

Chevron uses two filesystem roots and no probe-cache root. The runtime root holds
the daemon socket and lock. The state root holds durable records: the command-history
database, the event spool and the daemon log. Prompt processes never read a file from
either root as data; they talk to the daemon over the socket.

Resolution order for the runtime root: an explicit `CHEVRON_SOCKET_DIR` override,
then `$XDG_RUNTIME_DIR/chevron`, then on macOS the per-user temporary directory the
system provides through `confstr(_CS_DARWIN_USER_TEMP_DIR)`, which the platform creates
and owns, then elsewhere a per-UID directory under `/tmp` that must be created
exclusively or validated. The state root resolves from `CHEVRON_STATE_DIR`, then
`$XDG_STATE_HOME/chevron`, then `$HOME/.local/state/chevron`, then on macOS the
per-user directory from `confstr(_CS_DARWIN_USER_DIR)`. Neither root ever falls back
to the working directory or to a relative path; this includes the daemon log, which
currently falls back to `./chevrond.log`. Socket paths must stay under the platform
limit of roughly one hundred bytes, so leaf names stay short. If a root cannot be
obtained or validated, the component that needs it fails closed and doctor names the
path.

The command-history database, captured output and the event spool live in the state
root. They used to live in the runtime directory: systemd removes `/run/user/<uid>`
at the last logout and macOS deletes files in `/tmp` that went untouched for three
days, so history was lost on exactly the systems where the fallback applied. The
daemon copies a database it finds in the old location once (`VACUUM INTO`, an
integrity check, then a rename into place), drains a spool left there, and leaves the
originals for the user to remove. As implemented, the state root resolves from
`CHEVRON_STATE_DIR`, then an explicit `CHEVRON_SOCKET_DIR` (one self-contained tree
for tests and side-by-side instances), then `$XDG_STATE_HOME/chevron`, then
`$HOME/.local/state/chevron`, then the runtime root; only absolute values count. The
`confstr` fallbacks are not built yet. The validation primitive below is built in
`src/private_dir.rs` with two differences: files inside are still opened by path
(the client's peer-UID check covers the socket), and a directory owned by the user
that only grants group or other read or search is tightened to 0700 rather than
refused.

Captured output (`outputs/<ULID>.log`) is pruned by the daemon at startup and then
hourly from its watchdog. Logs older than `CHEVRON_CAPTURE_RETENTION_DAYS` (default 30)
go first; then, while the remaining logs exceed `CHEVRON_CAPTURE_MAX_TOTAL_MB` (default
1024), the oldest go. `0` disables either limit. A log modified within the last hour
is never removed, which protects a capture in progress and makes the size budget soft.
Only regular files directly in `outputs/` whose names parse as a ULID with `.log` are
candidates. History rows are kept; `--show-output` reports a removed log as missing.

Validation is one primitive shared by both roots. Create the leaf directory with an
exclusive `mkdir` at mode 0700. If it already exists, open it with `O_DIRECTORY` and
`O_NOFOLLOW`, `fstat` the descriptor, and require owner equal to the effective UID,
no group or other permission bits, and a real directory. Every file inside is opened
relative to that descriptor with no-follow semantics. A `canonicalize` or metadata
check followed by an ordinary path open is still racy and is not acceptable. Trusted
platform aliases such as macOS `/tmp` are resolved as path prefixes, never as
child symlinks. Never chmod a path owned by someone else to repair it. Explicit
overrides obey the same rules. A process whose effective UID differs from the
directory owner, such as `sudo` with a preserved HOME or runtime directory, bypasses
writes and never creates entries there.

Automatic maintenance never removes a file it does not own. Foreign-owned entries
inside a validated owned directory are listed by doctor, which offers an explicit
directory-relative unlink; that operation is safe because unlink does not follow the
final component and the directory is ours. The same explicit path removes the legacy
on-disk caches once nothing reads them: the command files under the cache
root, the weather map and the health directory. They are never read again after
their replacement ships, and never deleted implicitly.

Durable writes in the state root use an exclusive unpredictable temporary file in the
destination directory, complete writes, close, then rename. Failure preserves the old
entry. The event spool on `unstable` already follows this pattern. History durability
is SQLite's responsibility; spool entries are a best-effort net and are not fsynced,
and nothing else on disk needs fsync.

## Daemon-owned probe caches

The [rollout plan](cache-rollout.md) defines the transition from disk
to a single actor per probe namespace. A durable ownership record selects a
backend and epoch. Only the actor owns migrated values. Never choose disk
because a socket is unreachable. A restart starts cold. A rollback uses a
fresh epoch so a cleared record cannot reappear.

Use the [v2 probe exchange](protocol.md#probe-cache-exchange) for reads,
admission, completion and invalidation. A snapshot never computes. Daemon
workers run fixed probes with validated inputs. The caller runs configured
commands, location commands and credential-dependent requests under a
connection-bound lease. A successful empty command value hides its segment.
A size refusal is distinct from temporary contention. A lease prevents
competing publication but cannot guarantee exactly-once execution.

Age begins at worker dispatch or lease grant on the daemon's injected,
suspend-aware clock. Reject future observation timestamps. A slow fetch
never receives a new lifetime at completion. Clear revokes outstanding
work and retry metadata and advances the affected generation even on a miss.

After cutover, an unavailable daemon means no probe reuse. Keep the
[execution matrix](cache-rollout.md#who-executes-a-command) for synchronous
callers and resident shells. A status bar receives empty weather without
a network call. The planned dependency of `weather` on `daemon` requires
a separate packaging cutover. Keep standalone builds working until then.

The 32 MiB aggregate budget takes precedence over per-namespace ceilings.
The [rollout limits](cache-rollout.md#actor-rules) cover reservations,
queues and metadata as well as values. The proposed 4 KiB inline wire
allowance is separate from the 256 KiB command capture limit, 64 KiB
typed storage bound and 128 KiB internal prompt frame. Preserve the
existing watched-repository cap. Measure before changing any user limit.

## Daemon invalidation and work ownership

The actor remains the single owner of Git cache state. Move miss coordination there
without performing libgit2 work on the actor thread. A miss leases a token containing
`daemon_incarnation`, `repo_incarnation`, and `generation` to one bounded worker.
Other requests join a bounded waiter set or receive an explicit busy result; they cannot
spawn unbounded duplicate computations. Limit total workers and queued repositories.

Every connection is authenticated by peer credentials before any byte is sent or
served: the client checks the daemon's UID with `getpeereid` on macOS and `SO_PEERCRED`
on Linux, and the daemon checks each accepted peer the same way. A mismatch closes the
connection, yields `Unsafe`, and is never retried with inline compute. This is the
backstop that holds even if a directory check is bypassed. The daemon creates its
runtime directory with the shared root primitive and refuses to start in a directory
it cannot validate; the client refuses to connect through one.

The daemon holds its lock as a POSIX record lock on one descriptor kept open for its
lifetime and never reopens the lock file, so an unrelated close cannot release it.
`chevron daemon stop` and `status` are `SHUTDOWN` and `VERSION` requests over the
verified socket. Only when the socket is unresponsive does `stop` fall back to a
signal, and then the PID comes from `F_GETLK` on the lock inside the validated
directory, which the kernel reports and only our UID can hold. The pidfile is removed;
no code path reads a PID from a file.

The shipped prompt path already falls back to branch-only output when a
daemon reply misses its deadline. Keep that boundary. A v2 prompt may
schedule a bounded actor refresh. A missed deadline cannot start a second
Git walk. Standalone status can still compute on a miss. In the later actor
ownership stage, coordinate those scans through actor-issued tokens too.
Bound discovery and scanning outside the actor thread. Explicit daemon-disabled
mode remains separate from a timeout.

Removing the fallbacks makes actor liveness a daemon-level requirement. Today the
lifecycle spawns the state actor and discards its join handle, so a panicked actor
leaves a daemon that accepts connections but can never answer. Under this design that
would silently remove the Git segment until someone restarts the daemon. Actor send
failure or a dead actor thread is therefore a daemon fault: the serve loop must detect
it, stop accepting, remove its socket, release its lock, and exit nonzero so the client's
existing auto-spawn path starts a fresh daemon on the next miss. Restarting the actor
in place is acceptable only if every outstanding lease, waiter and subscriber is
failed explicitly first. Add a regression test that kills the actor and proves the
next client request leads to a respawn rather than an indefinite unavailable stream.

Inject elapsed and wall clocks with manually advanced test implementations.
Use [suspend-aware age checks](cache-rollout.md#age-and-deadlines) for probes.
Route get/insert freshness, lease start, LRU and debounce decisions through it. Pair it
with explicit timer/tick delivery and a controllable compute executor so tests advance
time and complete jobs in chosen orders without real sleeps. Transport integration
may retain real timeout tests; actor correctness must not depend on wall-clock timing.

Invalidation increments generation even if the cached entry is absent. Completion
is accepted only for a matching live token. The actor owns the start time.
Rejected work releases its slot; one dirty/pending flag schedules a bounded retry
when subscribers or requests still need the result. Never wait for an obsolete
computation as though it were a fresh hit. Idle subscribers need a completion/resync
notification; TTL expiry on future reads alone is not an eventual-refresh guarantee.

Subscribers receive change notifications, not filesystem events. When a repository
with subscribers is invalidated, the actor schedules a recompute under the backoff
below, compares the summarized result with the last one broadcast, and notifies only
when it differs. The notification carries the repository incarnation and generation;
a shell that already displays that generation drops it without spawning a worker, so
file churn that leaves the summary unchanged costs zero prompt refreshes and a real
change costs one broadcast and one coalesced refresh per pane. A per-subscriber jitter
of up to 50 ms is an optional spreading measure, to be measured.

Recompute cost is bounded per repository. The actor records the last compute duration
and enforces a minimum interval of the larger of the TTL and three times that
duration, coalescing further invalidations into one pending recompute. When a compute
exceeds its per-repository budget, the next compute runs in a reduced-detail mode that
skips the untracked-file scan and the result is marked as reduced, so detail degrades
before the segment disappears. Doctor lists repositories that hit the budget and points
at Git's filesystem monitor and untracked cache as remedies. The factor and budget are
initial values for measurement.

Eviction must retire the repository incarnation, cancel/reject its in-flight work,
and remove its cache, watcher, LRU, debounce, waiter and pending-broadcast metadata.
Re-registering the same path allocates a new incarnation, preventing the ABA problem.
Watcher overflow/errors invalidate affected scopes (all if scope is unknown), request
resync, and fall back to TTL checks. Daemon restart invalidates old response tokens;
client reconnect does not require a new filesystem change to refresh the prompt.

## Shared process supervision

### Current launch paths

[`src/process.rs`](../src/process.rs) owns the single production call to
`Command::spawn`. On macOS, `launch` serializes it with descriptor creation
that needs a separate close-on-exec step. Clippy flags direct uses of
`spawn`, `status` and `output` on `Command`. Callers choose the command,
arguments, environment, working directory and interpretation of the result.

| Caller | Entry point | Lifetime and I/O |
|---|---|---|
| System health and repository probes | `process::output` | Separate arguments, bounded stdout and stderr, process group |
| Custom commands and weather location | `process::shell_output` | Explicitly configured shell text, bounded stdout, process group |
| Banner renderer | `process::render` | Pipe input, inherit terminal output, process group |
| Discovery, cold and standby Git scans, standalone status | `ChildGuard::socket` | One child, duplex socket, Git owns framing, cancellation and size limits |
| Capture and host | `ChildGuard::terminal` | New session with a controlling PTY. Capture can inherit piped or file input. Each caller owns its terminal loop. |
| Daemon bootstrap | `process::spawn_daemon` | New session, null streams. Only this child deliberately outlives the launching CLI. |

`ChildGuard` keeps the raw child private and records every reap. Finite
probes and scanners spend one monotonic `Deadline` on launch or handoff,
I/O and exit. They drain output before waiting. EOF alone cannot establish
success. Keeping a group leader unreaped also prevents its PID from being
reused while cleanup may still signal the group.

### Admission, deadlines and cleanup

`Supervisor::submit` reserves a worker slot before starting a job and
returns a ticket. The ticket owns a private one-result channel and a
deadline. `Supervisor::run` submits and waits in one call. Each supervisor
rejects overflow immediately. Its handle list retains a slot until the
worker finishes, including any synchronous kill and reap in `ChildGuard`.
A caller can time out or drop its receiver independently. A late result
cannot reach a subsequent caller.

| Work in one process | Capacity | Behavior when occupied |
|---|---:|---|
| Daemon connections | 128 per listener, including live subscriptions | Close excess sockets before spawning a handler. Each incoming and outgoing frame has its own five-second budget. Idle subscribers may wait between frames. |
| Daemon refresh | 4 active, 64 queued worktrees | Coalesce by worktree, dispatch FIFO, decline new keys at capacity. On macOS one additional standby can wait for dispatch. |
| Daemon discovery | 16 | A busy lookup lets the prompt use its reserved branch if available. |
| Standalone daemon status | 4 | Return the discovered branch on a missed scan. |
| Finite probes including renderers | 16 | Return an error to the probe's existing fallback policy. |
| CLI Git lookup and repo-relative path discovery | 16 each | Omit unavailable Git data or render the ordinary path. |
| Prompt RPC and branch lookup | 4 each | Use an available branch or omit Git. Explicit daemon start has one separate slot. |
| Doctor daemon checks | 4 | Warn that local probes are busy. The caller and socket I/O share a 500 ms deadline. A blocked connect keeps its slot until it returns. |
| Command event path resolution | 4 | Broadcast the recorded path if admission fails. Commit acknowledgements are independent. |

The prompt starts local branch resolution alongside the daemon request.
Both share the configured wait and transport allowance. A fallback consumes
an available result without starting another filesystem lookup. A prompt
that stops waiting leaves any admitted refresh running for later callers.
The state actor still checks repository identity, generation, timing and
invalidation before using a completed scan.

Only the one-shot Chevron CLI enables detached daemon startup. Library
lookups can query an existing daemon and fall back locally. Initializing
the finite probe launcher grants no daemon startup rights. Embedded actors
can use native Git scans or supply the scanner executable explicitly.

Callers constructing `StateMsg::Subscribe` pass a clone of the actor sender
in `tx` and keep the returned `Subscription` alive for the relay lifetime.
Dropping the reply or leaving the relay removes the mailbox and watch.
Refresh workers report completion on drop after child cleanup, including
a failed result on panic.

Capture and host with terminal input share an exclusive resize guard. It
owns the self-pipe and restores the previous SIGWINCH handler on exit. A
second interactive session in the same process fails while this guard is
held. Piped and file input need no resize registration.

The daemon sends typed Git work to its own executable through the scanner
socket. Discovery returns raw path bytes, a metadata stamp and branch data.
A refresh spends one five-second budget on its stamp, scan and any final
recheck, running one child at a time. A zero-wait request has only the
10 ms transport allowance. Lookups with that little time left use the
same bounded worker directly, avoiding a cold exec. Embedded listeners
also use native lookup because the host executable can have a different CLI.
A stuck native lookup retains its slot.

The actor records logical metadata watches immediately. A separate owned
worker reconciles the latest desired root set with one pending wakeup.
It reports new registrations for invalidation to cover changes during setup.
Linked worktrees retain their shared root across eviction and redispatch.
The live worktree watcher remains independently owned.

Filesystem callbacks merge repeated paths while a consumer is busy. Each
live worktree registration, the metadata watcher and the set of edited
roots waiting for the actor each retain up to 256 distinct paths. The
worktree worker shares one pending wake across registrations. The actor
can have one wake for metadata and one for edited roots. Replacing a
registration drops its pending paths. A late callback from the old watch
can wake the worker but cannot change the new registration's batch.

On overflow, the metadata watcher invalidates all watched snapshots.
A live watch instead reports an edit and recomputes its directory list.
If the edited roots overflow, the actor treats every cached worktree as
edited. These edits preserve the usual snapshot fallback policy. Only
filesystem notifications are batched. Subscription removal, history
commit receipts and shutdown keep their FIFO delivery.

### Probe registration and descendant cleanup

The CLI and embedded library share the same macOS launch path. After
checking the budget under the spawn lock, the worker starts
`/usr/bin/sandbox-exec` as the group leader. The worker sends a fixed
profile through a private pipe only after registering the group's PID and
checking the deadline. If the host exits first, the empty pipe cannot
supply a valid profile. The target never runs. No private subcommand or
initialization is required in a macOS host.

Captured probes read the profile through standard input and then see EOF.
The renderer keeps standard input for its PNG stream and gets the profile
on a separate read-only descriptor that reaches EOF before rendering.
The profile denies `setsid`, `setpgid` and `posix_spawn`. The last syscall
can change groups and sessions through spawn attributes, so this also
affects ordinary uses of `posix_spawn`. Fork and exec remain available.
A missing launcher or a host sandbox that prevents applying another profile
can make probes unavailable. There is no unrestricted retry.

On Linux, the CLI re-executes Chevron with a private socket. The worker
authorizes exec only after group registration. Close-on-exec delivers EOF
on success, and the helper returns the original errno on failure.
An unprivileged CLI embedding the library can opt into this protocol by
calling `chevron::init_probe_launcher()` first in `main`. Other Linux
hosts launch directly. In both cases the child arms a
[parent-death signal](https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html)
and checks the original parent. The signal covers the leader, and is
cleared on fork and by some credential changes.

Linux installs an inherited [seccomp filter](https://man7.org/linux/man-pages/man2/seccomp.2.html)
in the child after group assignment. It returns `EPERM` for `setsid` and
`setpgid`. On the supported 64-bit architectures it checks the syscall ABI.
The required [no-new-privileges flag](https://man7.org/linux/man-pages/man2/PR_SET_NO_NEW_PRIVS.2const.html)
also prevents privilege gain on exec. Filter setup failure aborts the launch.

Cancellation before registration is remembered. Once registered, the
waiting caller can signal the group on timeout without waiting for reap.
After draining the streams the worker observes exit with `waitid(WNOWAIT)`,
signals any remaining group members, then reaps the leader and returns its
original status. The caller and worker share a single right to signal the
group, consumed under a mutex before reap can release the PID.

This policy governs the lifetime of trusted finite probes. It leaves
file and network access under the host's existing permissions. Work handed
off to an independent service is outside the group. PTY sessions, scanners
and daemon startup retain their own lifetimes.

These bounds apply to a running process. A hung system call can consume
capacity indefinitely. Shutdown still joins owned daemon workers and
depends on OS progress. A machine-wide limit across CLI processes or
daemon restarts would require an owner that survives those processes.
Configuration, cache files, SQLite and unrelated segments also perform
I/O outside these budgets. There is no whole-render time guarantee.

[RefreshRecovery](../tests/tla/README.md) covers stuck launches, stuck
reaps and FIFO recovery. Rust tests hold the spawn lock, delay cleanup
past a caller deadline and saturate the worktree queue.

## Foreground measurements

**Keep the resident client plan and try a 16 ms foreground deadline.**
Start the clock when the shell requests the current frame and stop it when
the shell installs that frame. The budget is roughly one frame at 60 Hz
and leaves room for scheduling and transport. Across these
runs the p99 for the four measured composition stages combined peaked at
3.64 ms. A connected control exchange reached 2.03 ms at p99 in the loaded
Linux run and 9.08 ms in a preliminary run. These are separate samples.
The proposed pipe and daemon `SNAPSHOT` call still need end-to-end validation.

Applying that deadline to the current one-process-per-render design would
risk frequent placeholders on macOS. Even without probes, 57 of 800 warm
foreground calls reached 16 ms without added load and 312 of 800 under
load. On the Linux VM the corresponding counts were 0 and 1. Keep today's
synchronous path unchanged. Measure the resident client against the same
fixtures before enabling deadline fallback. Include first paint, missed
deadlines and visible placeholder frequency.

### Setup

[Reproduce with the release PTY harness](../README.md#prompt-benchmarks).
Measured 2027-01-01 on the same 18-core ARM64 Mac, using macOS 27.3.1
(Zsh 5.9.3, Rust 1.95.0) and a Docker Desktop Debian 13 ARM64 VM
(Zsh 5.9, Rust 1.98.1, 18 virtual CPUs). Each platform ran separately
with zero or 18 busy CPU workers. The tables show **p50 / p95 / p99 in
milliseconds**, nearest rank over 200 samples per cell. The harness skips
eight warm-up rounds for repeated calls. Host activity varies between
scenarios, so small differences between hits and misses may reflect scheduling.

The default profile has no config file. The custom TOML explicitly orders
eleven segments and sets up virtualenv, Nix and AWS context. Both profiles
disable repo-relative discovery, history, transient prompts, live redraw
and tmux. A hit reads a fresh, owner-checked local JSON fixture into
`RepoStatus`. A miss finds no file and omits counts. The benchmark binary
uses the Git formatter directly, never runs a command segment and verifies
neither eligibility nor freshness of real Git data. The harness checks
the rendered path, profile, branch and modified count on every sample.

### Process and socket costs

The subprocess columns time launch through output collection and exit
from Python, with a PTY for `stty`. The daemon column times a V2 `VERSION`
exchange after the handshake on a reused local socket. It includes JSON
decoding. The harness stops that daemon before timing composition.

| Host | stty -g | chevron version | Connected VERSION |
| --- | --- | --- | --- |
| macOS | 9.090 / 12.792 / 23.416 | 11.629 / 18.902 / 25.352 | 0.019 / 0.038 / 0.090 |
| macOS + load | 11.395 / 27.453 / 46.419 | 12.430 / 31.984 / 48.644 | 0.014 / 0.020 / 0.025 |
| Linux VM | 0.196 / 1.427 / 1.505 | 0.325 / 0.429 / 0.620 | 0.023 / 0.027 / 0.036 |
| Linux VM + load | 2.003 / 4.084 / 4.425 | 2.545 / 6.138 / 7.401 | 0.008 / 1.993 / 2.032 |

### Prompt latency

First prompt runs from PTY and Zsh startup through the prompt-ready marker
after sourcing pre-generated init. Cold means a new shell with normal OS
file caches. Warm prompt runs from Enter on `false` through that same marker
in an existing shell. Both start a new Chevron process. Warm foreground
times only the command substitution through `PROMPT` assignment in Zsh.
The last column counts warm foreground calls reaching the proposed deadline.

| Host | Profile | First prompt | Warm prompt | Warm foreground | ≥16 ms / 200 |
| --- | --- | --- | --- | --- | --- |
| macOS | default miss | 36.080 / 44.423 / 53.602 | 13.167 / 16.743 / 18.610 | 12.682 / 16.191 / 18.005 | 11 |
| macOS | default hit | 36.628 / 43.248 / 47.718 | 12.528 / 16.930 / 21.397 | 11.556 / 15.767 / 20.224 | 9 |
| macOS | custom miss | 35.769 / 41.464 / 45.690 | 14.109 / 18.667 / 31.499 | 13.305 / 17.826 / 30.515 | 27 |
| macOS | custom hit | 37.988 / 44.244 / 46.992 | 14.178 / 17.369 / 19.991 | 12.876 / 15.962 / 18.390 | 10 |
| macOS + load | default miss | 42.172 / 84.696 / 125.885 | 15.291 / 56.692 / 75.052 | 14.710 / 47.574 / 60.873 | 60 |
| macOS + load | default hit | 42.833 / 65.430 / 98.209 | 16.684 / 34.032 / 62.435 | 15.585 / 29.121 / 51.202 | 73 |
| macOS + load | custom miss | 44.122 / 71.252 / 130.446 | 16.476 / 55.585 / 74.538 | 15.649 / 46.652 / 62.931 | 87 |
| macOS + load | custom hit | 45.714 / 66.303 / 98.527 | 17.343 / 64.097 / 77.684 | 15.769 / 51.074 / 66.596 | 92 |
| Linux VM | default miss | 3.588 / 4.548 / 4.990 | 1.165 / 1.447 / 1.849 | 0.565 / 0.710 / 0.932 | 0 |
| Linux VM | default hit | 4.474 / 5.134 / 5.364 | 2.208 / 2.905 / 3.176 | 0.623 / 1.017 / 1.123 | 0 |
| Linux VM | custom miss | 3.968 / 4.534 / 4.692 | 1.664 / 1.937 / 2.369 | 0.615 / 0.771 / 1.244 | 0 |
| Linux VM | custom hit | 5.152 / 5.904 / 6.879 | 3.151 / 3.708 / 4.376 | 0.757 / 1.091 / 1.284 | 0 |
| Linux VM + load | default miss | 5.965 / 11.010 / 16.003 | 5.973 / 9.992 / 11.986 | 1.954 / 5.301 / 7.273 | 0 |
| Linux VM + load | default hit | 6.603 / 12.574 / 17.979 | 3.992 / 7.981 / 10.967 | 0.823 / 1.999 / 3.993 | 0 |
| Linux VM + load | custom miss | 7.674 / 15.949 / 19.001 | 4.247 / 11.012 / 13.987 | 0.950 / 5.930 / 6.995 | 0 |
| Linux VM + load | custom hit | 8.214 / 19.994 / 23.040 | 4.975 / 10.979 / 15.889 | 0.904 / 4.988 / 6.984 | 1 |

### Composition stages on a custom cache hit

Rust times context gathering including config loading, the cache read and
decode, then rendering including shell escaping. Zsh times prompt wrapping
and assignment with `EPOCHREALTIME`. Combined sums those four durations
per sample before computing percentiles. It excludes process startup,
transport and final terminal output. The JSON includes the same breakdown
for all profiles and both cache states.

| Host | Cycle | Context + config | Cache | Format | Install | Combined |
| --- | --- | --- | --- | --- | --- | --- |
| macOS | cold | 0.145 / 0.194 / 0.272 | 0.034 / 0.043 / 0.053 | 0.061 / 0.074 / 0.092 | 0.066 / 0.078 / 0.101 | 0.309 / 0.376 / 0.495 |
| macOS | warm | 0.129 / 0.198 / 0.240 | 0.029 / 0.041 / 0.063 | 0.058 / 0.072 / 0.111 | 0.058 / 0.090 / 0.151 | 0.275 / 0.403 / 0.508 |
| macOS + load | cold | 0.185 / 0.246 / 0.305 | 0.041 / 0.055 / 0.118 | 0.077 / 0.099 / 0.120 | 0.087 / 0.120 / 0.176 | 0.395 / 0.503 / 0.920 |
| macOS + load | warm | 0.177 / 0.238 / 0.503 | 0.039 / 0.052 / 0.078 | 0.075 / 0.090 / 0.129 | 0.084 / 0.096 / 0.110 | 0.377 / 0.496 / 1.412 |
| Linux VM | cold | 0.055 / 0.071 / 0.083 | 0.009 / 0.012 / 0.014 | 0.033 / 0.041 / 0.051 | 0.041 / 0.057 / 0.068 | 0.140 / 0.183 / 0.230 |
| Linux VM | warm | 0.056 / 0.072 / 0.090 | 0.009 / 0.012 / 0.019 | 0.033 / 0.040 / 0.043 | 0.044 / 0.076 / 0.116 | 0.142 / 0.204 / 0.221 |
| Linux VM + load | cold | 0.070 / 0.104 / 1.769 | 0.012 / 0.017 / 0.029 | 0.041 / 0.047 / 0.052 | 0.047 / 0.070 / 0.078 | 0.174 / 0.248 / 3.639 |
| Linux VM + load | warm | 0.067 / 0.091 / 0.124 | 0.012 / 0.016 / 0.026 | 0.040 / 0.048 / 0.054 | 0.050 / 0.071 / 0.128 | 0.171 / 0.220 / 0.353 |

## Deadlines, observability and rollout gates

Use one end-to-end render deadline and pass remaining budget to each probe. A set
of individually bounded segments can otherwise exceed the total budget. The
initial resident foreground target is 16 ms and the async target is 250 ms,
with no I/O wait inside a ZLE callback. The existing custom-command default is 100 ms
and weather's provider fetch limit is 3 seconds; namespace work must fit its caller's
budget. A subprocess deadline includes stdout draining, output limits, process-group
cleanup attempts. The coordinator must not wait indefinitely to reap a worker in
uninterruptible kernel I/O: return the safe fallback, retain a bounded quarantine
slot, and suppress further launches until it is reaped. This limits damage but cannot
promise to terminate a kernel-stuck process. The render coordinator must remain able
to enforce its deadline while workers perform filesystem/probe I/O. A worker cannot
inherit a response fd into unrelated descendants.

Doctor should report cache schema/namespace, safe-root status, counts/bytes, age and
miss reasons, plus pending/rejected work counts when available. Default diagnostics
must not print commands, full paths containing secrets, cached payloads or credentials.
Normal prompts remain silent on cache failures. Do not log on every hit/event.

Security findings are the exception to silence. `chevron init` performs a stateless
safety check that costs well under a millisecond: it validates the runtime root and,
if a daemon is listening, its peer UID. On a failure it prints one line to stderr
naming the finding and pointing at doctor, once per shell start; `CHEVRON_NOTICE=0`
silences the line and doctor keeps the detail. Per-prompt behavior stays silent: an
unsafe result renders the affected segment as unknown.

The [PTY benchmark](../README.md#prompt-benchmarks) exports JSON distributions
for the probe-free render. Keep the Criterion benches for in-process costs
and `scripts/bench.sh` for whole subcommands. Property tests with the existing
`proptest` dependency cover the frame decoder, the protocol decoder and key
canonicalization.

Implementation ships in independently gated Beads slices:

| Slice | Scope and gate |
|---|---|
| Immediate kill switch — ships first and alone (implemented in #26, merged 2026-09-21) | Stop precmd cache-file reads and binary writes; emit a no-op instant snippet; safely unlink the known legacy entry on first execution. Prove poisoned bytes are not rendered/executed, deletion is narrow/idempotent, and existing Zsh regressions pass. No storage framework or v2 presentation work in this change. User-visible consequence for release notes: `CHEVRON_ASYNC=1` renders synchronously on every cycle until the composition slice lands; live-event refreshes keep working because they never used the cache file. |
| Socket trust boundary — ships second, also alone | Peer-credential checks in client and daemon; the dual-version handshake with explicit fallback from [protocol.md](protocol.md); runtime root created and validated with the shared primitive; POSIX record lock on a lifetime descriptor; `SHUTDOWN` and `VERSION` replace the pidfile, with `F_GETLK` as the hung-daemon fallback; history database, spool and log move to the state root with a one-time verified copy. Gate: negative peer tests through an injected credential source plus a two-user manual check on macOS and Linux; a hostile pidfile and a precreated directory are both proven inert; history survives a simulated logout. |
| Measurement prerequisite | [Measured on macOS and Linux](#foreground-measurements) in `beads_plx-fv7`. Keep the resident-client plan. Retest with the real transport and snapshot before rollout. |
| Shell harness prerequisite | Add Bash and Fish PTY fixtures with hermetic startup, screen assertions, input/interrupt/resize support and Linux/macOS CI execution. Bash must exercise promptvars on/off; Fish must exercise startup and Enter/cancel behavior. This gates corresponding shell behavior changes and cross-shell acceptance claims. |
| Session ownership and sync composition | Depends on measurements, relevant PTY harnesses and the `SNAPSHOT` request; implement the resident client with its pipe transport, lifecycle and bounded restart, the init-minted session identity, current-context foreground composition, slow-probe refresh, bounded framing, generation-aware event handling and over-budget fallback. Moving the terminal query dance into the client is a separate slice gated on the PTY harness. Preserve lifecycle and literal-rendering regressions. |
| Daemon-owned probe caches and legacy retirement | Add `SNAPSHOT`, `LEASE` and `PUT`; move weather, location, health and command caches into daemon namespaces with their policies, caps and no-daemon behavior; make `weather` depend on `daemon`; stop reading the legacy disk caches and add doctor cleanup; command TTL and scope compatibility tests. |
| Daemon ownership | First inject clock/timer/executor controls; then implement leases/incarnations, change-diff broadcasts with generations and jitter, cost backoff and reduced-detail mode, remove the listener and client inline fallbacks, make actor death a daemon exit, and prove controlled invalidation/eviction/deadline interleavings and resource limits. |

Before retirement, the command, weather and health caches remain file-backed.
The [command cache](../src/segments/custom_command.rs) now uses private directories
under the user's cache root. The [rollout plan](cache-rollout.md) describes which
changes can ship while these files are still in use.

The current PTY harness covers Zsh only, as recorded in [CLAUDE.md](../CLAUDE.md).
The Bash subprocess unit tests in PR #23 are valuable but are not PTY evidence.
Until the harness slice passes, Bash/Fish end-to-end requirements below are pending,
not satisfied by the current test suite. CI must install the shells and fail the
required gate if coverage is skipped. This prerequisite must not delay the narrow
Zsh legacy-cache kill switch.

Preserve existing red/green regressions. Disabling a new cache must leave bounded
rendering functional; rollback must not restore unsafe legacy reads.

| Scenario | Required evidence |
|---|---|
| Probe-free foreground composition, cold/warm and loaded host | measured latency distributions; normal cycles avoid placeholder flicker; over-budget fallback remains responsive |
| Legacy cache deletion and omitted command TTL migration | narrow idempotent unlink; pasted snippet sees no frozen payload after cleanup; unsafe parent reported as a security finding; legacy 30-second TTL preserved and doctor warns |
| Actor timeout/send failure while compute is running | explicit unavailable/busy response, no handler or client duplicate compute |
| Old daemon with new client; actor thread dies | foreground renders unknown without inline compute; daemon exits and is respawned on the next miss; no indefinite unavailable stream |
| Precreated runtime directory, foreign socket, or peer UID mismatch | daemon refuses to start there; client sends nothing and renders unknown; init prints one notice; doctor names the path |
| Hostile or stale pidfile; hung daemon | stop never signals a PID it did not derive from the held lock inside a validated directory |
| Many panes in one repository; churn that leaves the summary unchanged | one recompute, no broadcast when unchanged, one broadcast and one coalesced refresh per pane when changed |
| Slow repository under sustained churn | recompute interval scales with measured cost; detail degrades before the segment disappears; CPU stays bounded |
| `sudo` with preserved HOME or runtime directory | effective UID mismatch bypasses writes; foreign-owned entries are removed only by explicit doctor cleanup |
| Logout on systemd; `/tmp` purge on macOS | history database and spool survive in the state root |
| Daemon absent or disabled after cutover | Verify the [execution matrix](cache-rollout.md#who-executes-a-command) and no per-second network calls from tmux. |
| Custom command with `session`, `worktree` or `global` scope and declared context | no sharing across differing declared values; expected sharing within scope |
| Two shells in different directories/environments/configs | neither can install the other's result or overwrite its presentation state |
| Re-sourced init or nested interactive shell | no duplicate hooks, inherited publication authority or orphaned client processes |
| Resident client crashes or its pipe closes; shell exits | bounded restart, then synchronous fallback; the client exits on end-of-file and leaves no orphan |
| Same cwd, new exit status/jobs/config/env | new cycle cannot present previous-cycle facts as current |
| Old completion after new cycle, cd, resize, disable or exit | response and title rejected; workers/fds/timers bounded and cleaned |
| Burst while render is in flight; then silence | coalesced work eventually displays the final valid state |
| Split response, truncated frame, missing EOF, oversized/invalid UTF-8 | bounded parser/deadline; no blocked editor or partial display |
| `%`, `$()`, backticks, newlines, ESC, OSC, tmux `#{...}` in data | literal display appropriate to each output language, no execution/control injection |
| Startup output, input, password prompt, error, Ctrl-C | no lost output, stolen stdin, wrong erasure or broken terminal descriptors |
| Reader overlaps rename in the state root | old or new complete entry; never header A/body B |
| Two writers or writer crashes at every publication step | old or new valid entry; no shared-temp corruption or unbounded orphan growth |
| Symlink/FIFO/device, wrong owner/mode, relative/missing roots | rejected without traversal, overwrite, blocking or fallback into cwd |
| Expiry, future clock, schema/config/provider/account change | miss or explicitly permitted bounded stale value |
| Weather changes city/icon/font options, offline lookup | fresh formatting of typed data; bounded stale/error policy and no mandatory network hit |
| Command cwd/env changes, failed command, large output, held-open pipe | correct key/policy, deadline and output cap, child cleanup |
| Invalidate during compute; evict/recreate; shared Git refs | obsolete token cannot republish, and all affected worktrees eventually refresh |
| Watcher loss, queue overflow, daemon restart | resync without an unrelated user command or lost-final-event dependency |
| Busy lease, failed probe, stuck filesystem worker | no duplicate-fetch fallback, retry storm or UI wait for uninterruptible reaping |
| Memory caps reached; state root full, read-only or exhausted | eviction within bounds; durable writes fail closed and doctor reports; silent normal rendering |
| Mixed old/new CLI, daemon and pasted snippets | explicit compatibility fallback, no heuristic execution of old cache bytes |

Concurrency tests use barriers/fake clocks and controlled completion order, not lucky
sleep schedules. Unit tests establish storage/actor invariants; executable shell and
PTY tests establish terminal behavior on Linux/macOS, Bash with promptvars on/off,
and Zsh with PROMPT_SUBST on/off. Fish needs display and startup coverage too.

Release decisions still needing measurement are the resident client's observed
deadline miss rate, over-budget fallback UX, whole-render deadline, in-memory caps, the recompute backoff
factor and budget, broadcast jitter, and whether a typed exit snapshot of weather and
health entries is needed. Measurement precedes v2 presentation implementation.
Security, key identity, nonblocking UI behavior, and rejection of obsolete results
are requirements; measurements may tune budgets but cannot waive those invariants.
