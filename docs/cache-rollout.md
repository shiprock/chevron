# Probe cache rollout

Revised proposal `beads_plx-7q6` builds on `beads_plx-h2h`.
Implementation is tracked in `beads_plx-y8h` under `beads_plx-rzh`.
Fix reuse decisions first. Move ownership to the daemon once both backends
pass the same policy tests. See [cache design](cache-design.md) and
[architecture](architecture.md) for longer-term plans.

## Shipped at `8a5c755`

[TextCache](../src/cache.rs) bounds each read and write, verifies the opened
file and publishes by rename. Two shells can still refresh the same key.
Two writers can each load `weather.json`, add different cities and replace
the file, losing one update. The [Git actor](../src/daemon/state.rs) already
coordinates worktree scans. Leave Git scheduling, history, capture, spool and
shell presentation outside this change. Cache cleanup must never touch them.

| Probe | Current reuse | First change and regression |
|---|---|---|
| [Custom command](../src/segments/custom_command.rs) | Command text and canonical cwd, with a raw path fallback. Omitted TTL means 30 seconds. | Run the same command in one directory with two different `PATH` values. Each shell must see its own tool. |
| [Location](../src/weather/location.rs) | Explicit coordinates bypass lookup. A failed configured command falls through to IP lookup, whose result can be saved under the command key. | Record the actual source. A recovered command must supersede the IP fallback on its next eligible attempt. |
| [Weather](../src/weather/cache.rs) | Rendered lines keyed by provider, rounded coordinates, units, display flags and visible fallback labels. | Change the icon and city settings on a warm hit. The output should change without fetching again. |
| [macOS health](../src/health/macos.rs) | Fixed labels for disk health (one hour) and software updates (24 hours). | Reassign `disk0` to a different device within the hour. The previous drive's status must disappear. |

## First change to ship

Fix location fallback in `beads_plx-svd` without changing the daemon, shell
scripts or packaging. Keep the existing 15-minute default weather TTL.
Record the source that actually answered. Version the command-location key
so old IP results saved under command keys cannot hide a recovery.

1. Explicit coordinates bypass both resolvers. Otherwise prefer a fresh
   configured-command location. On a miss or expiry retry the command when
   eligible, even if the IP location is fresh.
2. On command failure, preserve the last success and record a separate retry
   time for this command context. Start at 5 seconds, double to 60 seconds
   and reset on success, context change or clear. Persist the retry time
   across one-shot invocations. An IP success leaves that timer alone.
3. During command backoff or after failure, use a fresh IP entry or try IP
   lookup under its own key and retry timer. Save an IP success only there.
   When both fail, prefer the last valid command location, then the last
   eligible IP location. If neither exists, print nothing and exit zero.
   A stale answer never renews a timestamp.
4. A zero weather TTL requests a refresh on every invocation, retains
   offline fallback and opts out of retry suppression. Document the cost.
   A zero command-segment TTL disables that segment's cache entirely.

For positive TTLs keep separate counters for location commands, IP lookup
and provider fetches. Use the same 5–60 second schedule for each, counting
from failure completion. Persist retry metadata even on a cold miss. Clear
removes both value and retry state. Reuse eligible stale data during backoff.

Use injected time and instantaneous fake providers. With a TTL over one
minute, poll once a second from second 0 through 59. A persistently failing
command runs at 0, 5, 15 and 35. A successful IP provider runs once. If the
command recovers at second 5, select it immediately and perform no lookup at
second 6. Repeat with both failing, with and without a prior location, and
with a legacy misclassified entry. These counts assume sequential calls.
Cross-process coalescing arrives with daemon ownership.

## 1. Make each reuse decision explicit

Use a versioned record with namespace, schema, opaque identity, start time
and a typed result. Compute identities locally using a keyed digest
(HMAC-SHA-256) over length-prefixed fields with presence bits. Distinguish
unset, empty and non-UTF-8 values. Create the per-install random key once
with exclusive creation and owner-only permissions in private state.
Rotation invalidates old identities. Disable reuse when initialization or
verification fails.
Never use a public, unkeyed hash as a substitute.

Keep command source, cwd, environment values and credentials out of cache
headers, filenames, logs and daemon requests. Store only the digest and
necessary result fields. Command output can itself contain secrets. Keep it
private, exclude it from diagnostics and recommend TTL zero for sensitive
commands. Preserve literal escaping at the final renderer.

| Domain | Identity and policy |
|---|---|
| Custom commands | Capture command, canonical cwd, `PATH` and sorted, declared nonsecret context once for lookup and execution. Run uncached on canonicalization failure. File edits and undeclared inputs remain subject to TTL. Preserve the omitted 30-second TTL, explicit TTLs and 100 ms default timeout. A successful empty output is a cacheable hidden segment. The current [runner](../src/process.rs) collapses empty output and failure, so separate those outcomes first. Never reuse stderr, partial output or failed results. Retry failures after 1, 2, 4 and then 5 seconds. Reset on success, identity change or clear. |
| Location | Validate finite latitude in [-90, 90] and longitude in [-180, 180]. Use command context for command sources. Scope IP by host and service. Until a portable network-change signal exists, expire IP freshness at the shorter of caller TTL and 5 minutes, and support explicit clear. Do not claim immediate network-change detection. |
| Weather | Cache [observations](../src/weather/providers.rs) by provider, account context, units and versioned coordinate policy. Use the existing two-decimal grid only for providers whose tolerance is verified. Otherwise use exact validated coordinates. Normalize negative zero. Keep exact location and display labels separate and merge them at render time. Icon, font and user-label changes require no fetch. |
| Account-specific weather | Derive a domain-separated local HMAC tag over provider and credential to partition accounts and detect rotation. Send credentials only to the intended provider. The cache receives only the final opaque identity and observation. Never store the credential or intermediate tag. If secure partitioning or retry storage is unavailable, return empty weather silently. Never start an uncached network loop from tmux. Announce this change to today's fallback. |
| Health | Include host, parser revision, OS/tool identity and stable target ID. Recheck the target before publishing. If reliable identification costs as much as the probe, run uncached. On failure or expiry without a new result report unknown. |

### Age and deadlines

A fresh hit requires matching identity and `0 <= age < caller TTL`. Disk
records use checked wall time. Reject future starts and implausible retry
timestamps. The actor timestamps worker dispatch or lease grant itself.
Client timestamps cannot restart a TTL. Use an injected suspend-inclusive
elapsed clock. Where unavailable, compare monotonic and wall-clock deltas
and expire affected entries, retries and leases on divergence beyond clock
tolerance. Test an overnight suspend with a frozen monotonic clock, wall
clock reversal and a late completion. A slow success may answer the current
caller within budget without becoming fresh for another lifetime.

Only weather and location allow offline reuse. Initially retain existing
same-identity fallback. Gate a proposed six-hour maximum age for stale
observations and locations on compatibility review. Never serve malformed,
future-dated, cleared or mismatched data. Failure backoff cannot extend age.

## 2. Keep the file transition small

Keep [TextCache](../src/cache.rs), absolute roots, private schema directories
and standalone weather builds. Use one atomically published file per
observation or location identity. This prevents unrelated updates from
replacing one another. Ignore legacy entries without proven identity.
Preserve the 256 KiB command output bound and cap typed weather, location
and health results at 64 KiB each. Bound metadata separately.

Skip fixed slots and temporary lease machinery. Two simultaneous misses
may still compute twice. Do not promise cross-process ordering or atomic
namespace clear during this stage. Budget cleanup work per invocation and
limit it to verified, owned entries in the active schema. Before splitting
the weather map, test a bounded directory scan, an entry count ceiling and
refusal of new admissions at capacity. If those limits require a second
coordinator, defer the split to the actor and ship the identity fixes alone.

## 3. Transfer ownership independently of daemon availability

Choose the backend using a durable, versioned per-namespace record in
private state. It contains the backend and a unique epoch. Socket reachability
never selects a backend. An invalid record disables reuse. Initialize a new
installation explicitly. Losing a record must never reactivate a prior epoch.

1. Start with health, then switch weather and location together, then
   commands. Verify peer identity, negotiated capabilities, rollback support
   and the acceptance tests below before each switch.
2. Serialize ownership changes. Block new admissions, drain or cancel old
   writers and atomically publish the new owner with a fresh epoch.
   Change the weather and location pair in one atomic record.
   Bind every request, result and file path to its epoch. Reject work from
   an earlier epoch even after a crash. Old clients that ignore epochs must
   be upgraded or isolated before cutover.
3. After cutover, clear invalidates values, retries and pending work in
   the active owner. If the actor is unreachable, report clear as unavailable.
   Retired files stay unreachable. An actor restart starts empty. Rollback
   publishes a fresh disk epoch and imports nothing. Test clear, daemon
   death, offline render, restart and rollback with poisoned old files.

### Who executes a command?

| Mode | On a miss |
|---|---|
| Disk owner | Preserve bounded inline execution on every supported shell. |
| Actor owner with a resident client | The foreground reads a snapshot only. The resident client obtains a lease and refreshes asynchronously with the captured shell context. |
| Actor owner without a resident client | Default Zsh, Bash, fish and one-shot callers can request a lease and run inline within the remaining synchronous budget. A busy lease never triggers a duplicate run. Gate command cutover on this path working without live redraw. |
| Actor unavailable after cutover | Never open retired files. Synchronous callers run commands uncached under their budget. A resident foreground stays snapshot-only and schedules bounded uncached refresh outside the foreground. Weather returns empty without network access. Direct health checks run bounded and uncached. |

Live redraw and resident-client availability are independent. TTL zero
bypasses leases and retry state. Preserve the execution phase for that mode.
Test each shell with the daemon reachable, disabled, stopped and restarted.

### Actor rules

Use the proposed [v2 probe exchange](protocol.md#probe-cache-exchange).
The actor owns state and delegates I/O. Daemon workers run fixed probes.
Callers execute user commands, configured location commands and requests
that require credentials. A lease controls publication, never exactly-once
external effects.

- Recheck freshness before reserving one job per identity. Bound queueing,
  execution and publication by one deadline. Reap cancelled workers before
  releasing capacity. Keep Git and history admission independent.
- Accept one completion matching connection, incarnation, epoch, namespace,
  schema, identity, generation, token and deadline. Invalidate pending work
  on clear, eviction, disconnect or expiry. Drop late failures as well as
  successes. Notify subscribers only on visible changes and resync on gaps.
- Start with a **32 MiB total budget** including keys, payloads, queues,
  reservations, retries and metadata. It takes precedence over independent
  ceilings of 1,024 commands, 64 observations, 64 locations and 32 health
  results. Evict inactive least-recently-used entries first. Start with four
  daemon workers, 32 pending jobs and four leases per connection. Reject
  admission when full. Measure these proposed limits under load.

## Release gates

- **Protocol.** Keep v1 unchanged. Start v2 with small, bounded values and
  distinguish permanent oversize from temporary contention. Defer chunking.
  Measure encoded payload sizes and final rendered sizes before migrating
  commands. Preserve the existing 256 KiB runner limit. A 4 KiB transport
  allowance must never silently become the command limit. Keep affected
  namespaces on disk until a compatible transport or an explicitly versioned
  size policy is approved. Test escaping and the 128 KiB prompt budget.
- **Operations.** Confirm standalone weather packaging, offline behavior,
  the stale-age limit and failure policy before cutover. Doctor reports
  counts, age, owner and rejection reasons. Test redaction with sentinel
  secrets. Measure cold and warm latency and actual probe counts.
- **Evidence.** Run deterministic two-client tests for contention, late
  results, expiry, eviction, clear and restart. Add actor model and
  integration regressions under [tests/tla](../tests/tla/README.md).
  Run cross-version tests, Linux and macOS fixtures, shell PTYs and the
  release stress harness before changing ownership.
