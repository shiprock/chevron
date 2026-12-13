# Probe cache rollout

Proposal `beads_plx-h2h` for `beads_plx-y8h` under `beads_plx-rzh`.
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

Fix location fallback independently in `beads_plx-svd`. Return the actual
source from the resolver and version the command-location key so a previously
misclassified IP result cannot mask the fix. Test with a fake IP provider and
a command that fails once and then recovers. On the third invocation, a fresh
command hit should call neither the command nor the provider. This change
needs no protocol or packaging changes.

## 1. Define identity and validity before changing ownership

Version records by namespace and schema. Store a key digest, computation
start and typed value. Digest length-prefixed bytes with explicit presence
bits so unset, empty and non-UTF-8 inputs stay distinct. Exclude secrets
even from digests. Keep commands, environment values and paths out of
filenames and logs. Escape data at final rendering.

- **Commands.** Capture the physical cwd, command, `PATH` and sorted, explicitly
  declared nonsecret variable names and values once for both lookup and
  execution. Bypass caching if canonicalization fails. File edits and
  undeclared environment changes remain subject to TTL. Preserve positive
  TTLs and run uncached at zero without retry suppression. Keep the 100 ms
  default timeout despite the 500 ms config comment. Defer alternate
  scopes and mandatory opt-in to a versioned configuration migration.
- **Location.** Validate finite coordinates and geographic ranges. A configured
  command uses the command context rules. Cache IP results separately by host
  and lookup service, with a short TTL and explicit invalidation for network
  changes. Keep lookup priority and skip resolution on a fresh hit.
- **Weather.** Store [WeatherData](../src/weather/providers.rs) by canonical
  provider, opaque account identity when relevant, exact validated coordinates
  and units. Normalize negative zero. Bypass shared reuse when account identity
  cannot be established safely. Merge provider and current location labels at
  render time. Preserve silent success on failure. Keep the existing offline
  fallback initially for valid same-key data. Never fall back to malformed,
  future-dated, cleared or wrong-account data.
- **Health.** Key parsed results by host, probe and parser revision, OS/tool
  identity and stable target identifier. Recheck the target before publication.
  If obtaining a reliable ID costs as much as the probe, run uncached. Timeout,
  parse failure or expiry without a successful refresh yields unknown.

Require matching identity and `0 <= age < caller TTL`. Measure from compute
start using checked wall time on disk and the actor's monotonic clock in
memory. A slow result can answer its caller without gaining a new lifetime.
Exclude stderr, partial values and failures from successful results. Preserve
weather's zero TTL behavior of refreshing with offline fallback.

## 2. Bound the disk transition

Keep `TextCache`, absolute roots and standalone weather builds. Use private
schema directories. Ignore legacy entries lacking proof of identity. Store
observations and locations separately instead of rewriting one weather map.

If the disk phase spans releases, propose fixed slots indexed by digest.
Compare the full digest on read. Collisions cause eviction or a miss.
Start with 1,024 command slots (256 KiB output each), 64 weather, 64
location and 32 health slots (64 KiB per typed value). Bound metadata
separately and store command text after a header to avoid escaping overhead.

1. Read without locking. On a miss try the slot's stable, nonblocking writer
   lock, then re-read. Never unlink a live lock. The owner alone runs the
   bounded probe and publishes. Release locks before resolving another key.
2. A contender may re-read within the caller's remaining budget. At the
   deadline omit the command, use eligible offline weather or return unknown
   health. Never wait for an unbounded lock or start duplicate work on timeout.
3. Clear a slot under that same lock after checking the digest. Report busy
   if occupied. Namespace-wide atomic clear waits for the actor stage.
   Use one exclusively created staging file per slot and atomic rename.
   Require reliable local locks. Clean abandoned staging under the same lock.

Measure contention and collision misses. Skip slots if daemon migration is
immediate. When storage is unsafe, propose empty weather to avoid per-second
network calls from tmux. Announce this change to today's uncached fallback.

## 3. Transfer ownership one namespace at a time

Require verified peers, capability negotiation and cross-version tests.
Add read-only `SNAPSHOT` before resident clients. Request refresh separately.
Migrate health, then weather and location together, then commands once the
resident client captures current shell context. Each namespace has one
owner. Never read old files on a daemon miss.

| Event | Actor decision |
|---|---|
| Fresh lookup | Return the typed value, age and generation without starting work. |
| Eligible miss | Reserve a bounded worker slot or grant a connection-bound lease. Recheck freshness before granting. |
| In flight, backed off or saturated | Return busy with retry delay. Preserve a distinct stale candidate only for eligible weather. |
| Completion | Accept once if owner, namespace, schema, key, daemon incarnation, generation, unique lease and deadline still match. Validate payload and size before installation. |
| Clear, eviction, disconnect, expiry or restart | Revoke affected leases. Never reuse tokens after recreation. Discard late success and failure. A restart is cold. |

Use daemon workers for fixed, trusted probes. The caller executes custom
commands, configured location commands and credential-dependent requests
under lease when they need caller context. Never send shell programs or API
keys to the actor. Reuse [bounded execution](../src/process.rs). Leases protect
publication. External effects can still repeat.
Cancel expired work and count workers against capacity until reaped. Keep
Git and history admission independent. Notify subscribers only of changed
visible state, with resync after a sequence gap.

Use the proposed slot counts and a 32 MiB actor budget. Charge values, keys, queues, reservations and failure metadata. Evict
inactive least-recently-used entries first. Reject new work when full. Limit
clients to four outstanding leases and begin with four concurrent daemon probe
workers and 32 pending jobs. For failed cacheable probes propose jittered retry
delays doubling from one second to one minute. Clear retry state on success,
identity change or invalidation. A retry timer never extends freshness.

## Wire decision before enabling leases

Current v1 accepts 8 KiB requests and 64 KiB replies. The proposed v2 line
limit is 16 KiB. A 256 KiB command cannot fit one `PUT` or `PROBE` line.
Amend [protocol.md](protocol.md) before implementing these changes.

- Negotiate `probe.chunks` and use distinct `PUT_CHUNKS` requests and
  `SNAPSHOT_CHUNKS` replies. Keep standard v2 messages for small
  values. Without negotiation report oversized data as unavailable.
- Reuse the v2 header with `n` counting all body lines and a final `END`.
  Each `PROBE` declares its decoded size and chunk count. Follow it with
  ordered `DATA` lines carrying probe index, chunk index and percent-encoded
  bytes. A put carries one probe and its lease token. Cap chunks at 4 KiB
  decoded, leaving room for fields after worst-case threefold expansion.
  Require full chunks except for a final remainder per probe. Reject more
  than 96 body lines before allocating buffers. This accommodates 16 probe
  headers, 64 full chunks and up to 16 partial chunks.
- Bound an exchange to 16 probes, 256 KiB decoded payload in total, 1 MiB
  encoded and one absolute deadline. Apply per-domain caps too. Mark excess
  probes busy and omit any segment exceeding the separate 128 KiB internal
  prompt budget. Validate counts, sequence, limits and terminator before
  exposing any data. Reject incomplete frames and close the connection.
- Specify a lease failure message carrying a token and reason code. For daemon
  work, accept typed, allowlisted probe inputs and derive the key server-side.
  An opaque key alone cannot tell a worker what to fetch.

## Release gates and open decisions

- **Compatibility choices.** Until explicit cutover keep file-backed behavior
  with no daemon. The target design runs commands uncached, keeps Git bounded,
  returns empty weather without network calls and makes weather depend on
  daemon support. Confirm that packaging change, offline behavior on cold
  restart, a proposed six-hour maximum stale weather age and uncached direct
  health checks before retiring disk storage. Keep a coordinated rollback
  switch per namespace. Roll back into a new empty generation.
- **Evidence.** Use injected clocks, fake providers and synchronized clients
  to test TTL boundaries, fallback identity, simultaneous refresh, unrelated
  writes, clear during compute, crash, duplicate completion, restart, eviction,
  saturation and backoff. Verify redacted doctor counts, ages and rejection
  reasons with sentinel secrets. Add actor model and integration regressions
  under [tests/tla](../tests/tla/README.md). Run Linux and macOS fixtures,
  cross-version clients, shell PTYs and the release stress harness. Compare
  cold and warm latency distributions and probe counts with the current build.
  Set foreground budgets from measurements before changing shell behavior.
