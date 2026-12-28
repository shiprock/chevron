# chevrond wire protocol

**Design proposal.** Chevron 0.11.0 ships [v1](../src/daemon/proto.rs).
This document proposes v2. It changes neither the installed daemon nor the
[history spool](../src/daemon/spool.rs). Track implementation under
`beads_plx-rzh`. Keep live redraw opt-in during rollout.

## Scope and rationale

Keep Unix stream sockets, bounded text frames and ordered exchanges. The first
v2 implementation should let different installations coexist, preserve Git
freshness and recover from a missed notification. It must work with today's
short-lived CLI. A resident client can reuse the same connection later.

| Decision | Failure it prevents |
|---|---|
| Select the protocol before sending work. Leave daemon replacement to an explicit operator action. | Two shells can use different packages indefinitely. Even the same commit can have a seven-character Nix build ID and a twelve-character Cargo ID. Replacing the daemon on a mismatch can loop. |
| Keep a bounded Git prompt request separate from optional probe reads. | A pure cache read cannot discover a worktree, validate a ref changed in place, or know that a command just ran. |
| Treat notifications as hints. Subscribe before reading and recover without waiting for another event. | The last event in a burst can be the one a full mailbox loses. |
| Preserve complete history events and the existing replay format. | Truncating an acknowledged command can permanently replace its full text even if replay later supplies the original. |

A binary codec, process model change, database migration, shell startup
migration and generic probe cache are independent decisions. None is required
to roll out the base protocol. Measure CLI launch, socket setup, repository
validation and scan latency separately before optimizing the wire.

## JSON Lines experiment

**Recommendation for review.** Prefer compact JSON Lines for v2 application
frames if the same tradeoff holds on Linux. Keep the numeric greeting, v1
connections and spool as they are. The keyed examples below remain the
comparison design. No v2 codec has shipped. A listener must select one
encoding for a version before dispatch, without guessing from the payload.

The [test-only spike](../src/daemon/proto/wire_spike.rs) uses the same
owned Rust messages with a handwritten keyed codec and Serde's internally
tagged JSON enum. Adding a field to that enum gives JSON both directions
of the mapping. Keyed text requires separate encoder and parser changes.
Here are equivalent requests, each terminated by LF.

```text
PROMPT path=/Users/dev/src/chevron wait_ms=300 after_cmd=false
{"op":"PROMPT","path":"/Users/dev/src/chevron","wait_ms":300,"after_cmd":false}
```

### Results on Apple M5 Max

Medians of 25 release runs on macOS 27.2.1, Rust 1.95.0 and serde_json
1.0.157. Sizes include LF. Timing columns show elapsed nanoseconds per
operation, with encode and decode measured separately. Each run alternates
codec order and takes the median of 30 warmed batches.

| Fixture | Keyed bytes | JSON bytes | Keyed encode / decode (ns) | JSON encode / decode (ns) |
|---|---:|---:|---:|---:|
| Prompt | 63 | 80 | 49 / 104 | 56 / 144 |
| Full Git reply | 168 | 211 | 149 / 354 | 165 / 488 |
| Git event | 60 | 83 | 68 / 140 | 60 / 189 |
| Prompt with non-UTF-8 path | 66 | 91 | 94 / 102 | 127 / 268 |
| Quoted multiline command | 252 | 238 | 300 / 371 | 143 / 448 |
| 3,328 plain ASCII command bytes | 3,472 | 3,503 | 1,121 / 3,155 | 1,023 / 1,700 |
| 3,328 command bytes with quotes, spaces, newlines and Japanese text | 7,568 | 3,887 | 9,325 / 6,592 | 2,223 / 5,215 |

The socket test sends the prompt and returns the full Git record over a
connected Unix stream between threads. Both directions encode, write, read
through the bounded frame reader and decode. Each run alternates 20 blocks
per codec with 50 warmups and 500 measured exchanges per block. This isolates
the wire cost. It excludes connecting, handshake, CLI startup, Git, cache
work and rendering.

| Round trip | Keyed | JSON Lines | Median paired difference (JSON minus keyed) |
|---|---:|---:|---:|
| p50 | 8.375 µs | 8.750 µs | +0.374 µs |
| p95 | 11.958 µs | 12.666 µs | +0.667 µs |
| p99 | 27.917 µs | 24.583 µs | +0.292 µs |

The first two columns summarize each codec separately. The last takes
the difference within each run first. Keyed text won p50 in all 25 pairs.
Its p99 won only 15 pairs. Across runs p99 ranged from about 14 to 175 µs.
Treat the tail as inconclusive. The small median cost buys typed decoding
and readable Unicode. These synthetic samples cannot predict prompt latency.

### Adoption requirements

- Keep the 16 KiB encoded frame limit. JSON encodes an ESC byte as
  `\u001b`. A 4 KiB command of ESC bytes fits keyed text and exceeds
  the JSON limit. A 6 KiB command of repeated `界` does the opposite.
  Check final sizes, spool complete oversized history and re-evaluate
  [probe size bounds](#size-and-compatibility-gates) before adoption.
- Use a JSON string for UTF-8 paths and a tagged object such as
  `{"pct":"/work/%FF"}` for other bytes. A literal `"/work/%FF"` is a
  different path. Keep the codec inside Rust so shell callbacks need no
  JSON parser.
- Both prototypes reject the tested malformed fields and duplicate known keys.
  Before adoption enforce the full field and nesting limits, reject duplicate
  unknown keys, check numeric ranges and define byte payloads for probes.
  Repeat on Linux with those checks enabled. Verify mixed versions and
  shell handoff separately.

Run one sample with the correctness checks, then repeat the timing test
with the same release binary for paired comparisons.

```sh
cargo test --locked --release --lib daemon::proto::wire_spike -- --include-ignored --nocapture --test-threads=1
```

## Compatibility and connection state

Each accepted stream starts in the greeting state. The only client greeting
is one small positional frame, `HELLO <decimal-version>`. This deliberately
retains the [v1 parser's](../src/daemon/listener.rs) bootstrap grammar.
A new client tries its highest supported version first. No application bytes
may precede acceptance. In the examples each line ends with LF and the two
directions alternate unless specified.

```text
HELLO 2
HELLO proto=2 binary=0.12.0 build=69bc1aa65cd8 schema=2 instance=d1 caps=live,history,shutdown
```

The response above is illustrative. The daemon chooses exactly the requested
version or rejects it. `instance` is a fresh opaque identifier on every
daemon start. `binary`, `build` and `schema` are diagnostics. Neither a
version string nor a build ID grants permission to replace a process.
Clients use the intersection of their features and the server's advertised
capabilities. A request opts in to that feature. New optional fields may
be ignored only when doing so preserves the operation's semantics. A new
required behavior needs a capability or a new protocol version.

| Client | Daemon | Result |
|---|---|---|
| v1 | v1 or dual | `HELLO 1` gets exactly `HELLO 1`. Keep v1 grammar, limits, replies and spool semantics for the entire stream. |
| dual | dual | `HELLO 2` selects v2. Use only offered operations. |
| dual | v1 | On the exact legacy rejection below, reconnect once with `HELLO 1` for a v1-compatible operation. |
| Any | No common version | Close, report incompatibility in diagnostics and use the operation's safe fallback. |

Here is the complete downgrade sequence against 0.11.0. The daemon closes
the first socket after the rejection. The next pair uses a new socket.

```text
HELLO 2
ERR unsupported%20version
HELLO 1
HELLO 1
```

A v2-capable listener rejects unknown numeric versions with
`ERR code=version supported=1,2` and closes. An explicit version rejection
listing a supported lower version also permits one fresh attempt. Never
infer v1 from timeout, EOF, a malformed greeting, a peer mismatch, overload
or another error. Never retry an application request by downgrading.
Keep both attempts inside the caller's original deadline. The client
must implement the selected codec. Never send an unrepresentable path or a
v2-only operation via v1. Re-negotiate on every new connection.

In v2 the stream enters control mode after the greeting. Send one request
at a time, read the complete response, then reuse or close the stream.
A successful subscription permanently switches that stream to relay mode.
A second greeting is a protocol error. A client that abandons a request
closes the socket so a late response cannot satisfy the next request.
Control and relay streams may disconnect independently. The shell session
ID does not confer ownership of another connection's resources.

## Transport and encoding

Validate the private runtime directory, connect, then verify the peer UID
before sending the greeting. The daemon verifies each accepted peer before
reading or writing. Close on mismatch. Apply admission limits before
allocating a handler. The following are proposed starting bounds for v2.

| Resource | Limit and behavior |
|---|---|
| Connections | 256 total across both versions, including handshakes and relays. Close excess connections immediately. |
| Relays | 128 within that total. Reject new registrations when full. Keep existing subscribers. |
| Greeting | 2 s from accept through the reply |
| Control | 5 s from first byte through completion of each request frame, 5 s maximum per complete response write. Close idle control streams after 5 s. |
| Relay | Heartbeat after 60 s of silence. Limit each write to 5 s. Clients allow idle intervals and reconnect on EOF, malformed frames or missed heartbeats (two intervals plus write allowance). |
| Frame | 16 KiB including LF, at most 64 fields, checked before unbounded allocation or decoding |

Client deadlines include connect, greeting, fallback, queueing, computation
and reading the last reply byte. Recompute remaining time after each partial
transfer. A trickle of bytes cannot reset the deadline. Apply bounded
admission to actor work too. Return `ERR code=busy` on a negotiated v2
connection if full. Preserve capacity for history and foreground operations
when optional workers are busy. An idle control close is normal. Reconnect
on demand and invalidate any connection-bound grants. Suspend the control
idle timer while a bounded lease is outstanding, never its expiry timer.

After the greeting, a frame has an uppercase ASCII opcode matching
`[A-Z][A-Z0-9_]*`, then zero or more `key=value` fields separated by one
ASCII space, then LF. Keys match `[a-z][a-z0-9_.]*`. No duplicate keys,
blank lines, trailing spaces, literal CR or embedded LF. Values may be
empty where allowed. Split fields before decoding values. Emit bytes in
`A-Z a-z 0-9 - . _ ~ / : @ + ,` literally and all others as uppercase
`%XX`. Accept either hex case on input. Decode once. Reject bad escapes
and raw bytes outside the literal set. For example, `/a%20b/%FF%25`
represents a space, a non-UTF-8 byte and a literal percent sign.

- Unix paths are absolute bytes without NUL. Preserve their bytes through
  lookup and comparison. Never use lossy UTF-8 conversion to form a key.
  Text fields require UTF-8. Validate decoded data before use or display.
- Integers are unsigned decimal u64 unless specified. Reject overflow.
  Durations are milliseconds, timestamps signed i64 Unix milliseconds,
  booleans `true` or `false`. IDs match `[A-Za-z0-9_.-]{1,64}`. Capability
  names match `[a-z][a-z0-9_.-]*`. Lists contain distinct comma-separated
  names. An empty list is allowed.
- Validate the whole frame before dispatch. Ignore well-formed unknown
  optional keys and capabilities. Unknown result states cannot imply success.
  Unknown decorative enum values hide that decoration only.
- Missing LF, oversize frames and broken reply framing close the stream.
  A complete invalid request returns `ERR code=malformed`. Unknown or
  unadvertised operations return `ERR code=unsupported`. Other codes are
  `version`, `busy`, `too_large`, `unavailable` and `internal`. Optional
  `msg` is diagnostic text only. Treat unknown errors as failure. Never
  dispatch from diagnostic text or include command contents in diagnostics.
  If a valid result cannot fit, send `ERR code=too_large` before emitting
  any part of it. A malformed or unexpected reply invalidates the stream.

## Git requests

Base v2 includes `VERSION`, `QUIT`, `PROMPT` and `STATUS`. For example,
a foreground request after a command can return the branch while a scan
continues. A later redraw can obtain counts.

```text
PROMPT path=/src/app wait_ms=100 after_cmd=true
GIT state=branch repo_name=app branch=main detached=false barrier=true
PROMPT path=/src/app wait_ms=0 after_cmd=false
GIT state=fresh repo_name=app branch=main detached=false rev=r7:12 age_ms=3 staged=0 modified=1 untracked=0 conflicted=0 ahead=0 behind=0 stashed=0
```

`PROMPT` requires all three fields. Keep the existing [prompt wait
policy](../src/daemon/mod.rs) and [actor ordering](../src/daemon/state.rs).
Clamp the requested scan wait to 1,000 ms. Start its clock at handler entry.
Zero permits discovery, metadata validation and scheduling with no scan
wait. The client's independent transport allowance still bounds the lookup.
Standalone `STATUS path=<path>` may compute on a miss within its own
deadline. It returns `GIT` with `fresh` or `none`, or an error. Never
fall through to standalone computation on a v2 prompt timeout.

| `GIT state` | Required payload and meaning |
|---|---|
| `fresh` | Full record valid at the actor's decision under the observed inputs and freshness policy. |
| `recent` | Full record within the allowed fallback age while refreshing. Keep this classification through rendering. |
| `branch` | Require `repo_name`, `branch` and `detached`. Omit counts, revision and age. |
| `none` | No worktree. No repository fields. Distinguish lookup failure with `ERR code=unavailable`. |

A full record requires the fields in the second reply. Counts use u32.
`repo_name` and `branch` are display data. Optional `op` uses the existing
`rebasing`, `merging`, `cherry` and `bisect` tokens. `age_ms` measures
elapsed time from scan start. `rev` has the form `<id>:<u64>` for worktree
incarnation and generation, scoped to the daemon instance. Allocate a new
incarnation on eviction and recreation. Never reuse a revision for a
different published result. Advance the invalidation generation even on a
miss. Reject old completions even when the new branch has the same name.
Recheck a fallback after any wait. Never serve a known invalidated result.

`after_cmd=true` establishes a barrier for that worktree when the actor
processes the request. Counts must come from a scan started after the
barrier. If unavailable, return branch only or an error. A later empty Enter
must not revive pre-command counts. On a lost reply retain the need for a
barrier until the actor confirms it. A local branch fallback cannot confirm
it. The shell must retain this pending flag across one-shot CLI invocations.
Reasserting it may cost a scan.

A branch-only answer must be eligible for repaint even if the next counts
equal the last full record. On any client timeout, omit counts. Only the
current shell session, cycle and request may install a response.

For a post-command request on a worktree, require `barrier=true` on a
successful `GIT` reply, including a branch-only reply. Send it only after
actor acceptance. If the actor cannot confirm in time, return an error.
Omit `barrier` on all other replies. For `state=none` there is no worktree
to invalidate. Test propagation of
the acknowledgement through the shell handoff before relying on it.

A v1 fallback uses the [existing compatibility path](../src/daemon/client.rs).
Preserve `RECENT` and legacy `STALE` as cached results. If an older operation
cannot express a required barrier, omit its counts. The v2 guarantee must
never be inferred from a successful legacy `STATUS`.

## Subscriptions and lifecycle

### Live Git updates

The optional `live` capability serves the shell's Git view. Keep the v1
general-purpose event stream for existing consumers. A v2 live subscription
takes an absolute shell directory and a scope. `cwd` selects the containing
worktree and registers interest even outside a repository so a later
`git init` can be detected. `all` also receives changes from other watched
worktrees. A directory change replaces the subscription. The following
example shows a request, registration reply and three daemon frames.

```text
SUBSCRIBE path=/src/app/sub scope=cwd
SUBSCRIBED seq=0
EVENT seq=1 type=git path=/src/app rev=r7:13
EVENT seq=2 type=resync reason=overflow
PING seq=2
```

1. Register with the actor before replying. Write the reply before any
   events, retaining events queued meanwhile. The client must preserve
   frames read alongside the reply. Immediately request `PROMPT` over a
   control stream with the same daemon instance. Check this on every control
   reconnect. If instances disagree, discard the pair and reconnect with
   bounded backoff.
2. Each subscription starts at zero. Number events at delivery after
   filtering and coalescing. Increment by one for each event, including
   resync. A heartbeat repeats the last number. Close before wraparound.
   There is no replay or `since` parameter. Sequence numbers detect gaps
   within a stream. They cannot detect a change dropped before numbering.
3. Bound each relay to 32 pending hints. On overflow replace pending hints
   with one pending resync and wake the writer. Coalesce further changes
   into it until the writer takes it. Taking the marker and clearing the
   flag must be atomic with respect to producers. A change during the
   write queues new work. Send the marker even if no further change occurs.
   On failed or stalled delivery close the stream. A watcher failure or
   lost watch coverage also forces revalidation of affected worktrees.
4. On a gap, resync, unknown event type or heartbeat mismatch, discard
   local assumptions and request current state. On disconnect resubscribe
   and read again. Never apply events as count deltas. A heartbeat still
   triggers a bounded check for edits beyond watch coverage. No last event
   or shutdown notice is required for recovery.
5. Coalesce refreshes with a pending bit per current view. A change during
   a read or deferred redraw schedules a trailing read. Clear the bit when
   starting a read, never unconditionally on completion. Failed reads retain
   pending work with bounded backoff. Suppress duplicate revisions only
   for a complete matching view of the same instance and worktree. Preserve
   input, PS2, collapse and cycle guards. A resync bypasses revision
   suppression. Discard superseded replies and events from a previous
   subscription.

### History

With `history`, accept the following fields from the [v1 event
model](../src/daemon/proto.rs) using v2 escaping. Brackets mark optional
fields. The client generates the command ID once.

```text
CMD_START id=<id> session=<id> host=<text> cwd=<path> started_at=<ms> cmd=<text>
ACK id=<id>
CMD_END id=<id> finished_at=<ms> duration_ms=<u64> exit=<i32> [output_bytes=<i64>] [output_truncated=<bool>]
ACK id=<id>
```

Each successful request receives its own ACK. A matching ACK requires a
committed write, including a committed pending end when the start has yet
to arrive. Preserve duplicate and end-before-start handling. A lost ACK
leaves the outcome unknown. Replay the same event with the same ID.
On v1 use only the existing `_DURABLE` wire opcodes.

Check the entire encoded line before sending. If too large, unavailable,
unacknowledged or unsupported, use the existing [spool](../src/daemon/spool.rs)
when enabled and representable. Never truncate a command or change its ID.
Keep the spool's own codec, 16 MiB record limit, capacity and matching-end
reservation rules. Validate lossless representation before spooling. A path
that v1 cannot represent needs a separate storage migration before claiming
replay support. If neither path succeeds, report delivery failure. A local
spool write is distinct from a daemon ACK.

### Diagnostics and shutdown

`VERSION` returns the greeting fields under the `VERSION` opcode.
`QUIT` closes without a reply. With `shutdown`, an explicit
`SHUTDOWN` requests a drain. Stop admission, reply `SHUTDOWN accepted=true`
and close relays. The reply confirms acceptance only. Complete accepted
writes within the shutdown budget, never ACK an uncommitted write, and
revoke outstanding grants. Preserve [ownership checks](../src/daemon/lifecycle.rs)
through socket cleanup. A replacement must acquire ownership before serving.
No client may infer exit from a disconnected stream alone.

A prompt, diagnostic, build mismatch or negotiation failure must never
send shutdown, signal a PID or unlink a socket. Keep explicit stop/start
available during upgrades. Check database compatibility before migration,
refuse unknown newer schemas and surface the reason independently of wire
negotiation. Wire compatibility does not imply storage compatibility.

## Probe cache exchange

This optional extension belongs to the [staged rollout](cache-rollout.md).
Do not advertise it with the base protocol. Git stays on the dedicated
request above. Before enabling a namespace, specify its typed payload,
identity inputs, ownership transition and refresh trigger. A live Git
subscription alone cannot convey probe updates. An owner must provide
a bounded way to refresh waiting views even after the last change.
Use the v2 line codec and handshake above. Require
`snapshot` for reads, `lease` for caller work, `refresh` for daemon work and
`invalidate` for clear. Require `probe.v1` for the record format below.
A peer without the required capability cannot activate that namespace.
A capability mismatch after activation uses the unavailable-owner policy.
It never authorizes a disk fallback.

The field `ref` holds a single ASCII value of the form
`ns:epoch:schema:key:ttl_ms`. The namespace is a fixed token, the epoch is
a 32-digit lowercase hex identifier, the schema is a positive decimal
revision and the key is a 64-digit lowercase hex digest. The TTL is an
unsigned decimal duration bounded by the namespace policy. It controls
reuse for this request and does not partition the stored identity. The
composite field has a 160-byte limit. Reject malformed references, unknown
schemas and duplicate required fields. Ignore unknown optional fields.
An uncached command skips this exchange. For weather and location a
zero TTL forces refresh while retaining access to eligible offline data.
Treat `ref` as a tuple of fields, each subject to the identifier limit.
The full reference is echoed on reads. Tokens bind the admitted reference
so a completion cannot change its TTL or target.

| Request | Reply and state transition |
|---|---|
| `SNAPSHOT cycle=<id> probes=<ref,...>` | Echo `SNAPSHOT cycle=<id> n=<count>`, one `PROBE` per reference in order, then `END`. Read only. No scheduling or external work. |
| `LEASE ref=<ref> budget_ms=<n>` | Check epoch, freshness, retry time and capacity again. Grant at most one live lease for the identity. Return `LEASE state=granted token=<t> gen=<g> remaining_ms=<n>` or a denial state. |
| `REFRESH ref=<ref> budget_ms=<n> ...inputs` | For a fixed daemon probe, validate its allowlisted typed inputs and recompute the identity before admission. Reply `REFRESH state=queued` or a denial state. Never accept a command, executable path or credential. |
| `PUT token=<t> value=<bytes>` | Validate the typed payload and consume the grant once. Return `PUT state=accepted` or a rejection. An empty successful command value hides its segment. |
| `FAIL token=<t> reason=timeout\|failed\|invalid\|too_large` | Consume a valid lease. Record bounded retry metadata for transient failures. Return `FAIL state=accepted` or a rejection. No stderr or raw errors. |
| `INVALIDATE ns=<ns> epoch=<epoch> [key=<key>]` | Revoke affected leases and queued work, discard values and retry metadata, advance generation even on a miss, then return `INVALIDATE gen=<g>`. Reject a retired epoch. |

Admission denials use the request opcode and `state` from the table below.
A completion rejection uses `PUT` or `FAIL` with `state=superseded` or
`state=expired`. Only a grant reply carries a token. Only `busy` and a
blocked stale candidate carry a retry delay. All durations are relative milliseconds.

For caller work, a successful command may send an empty `value=`. Only
a typed result can be published. Never send command source, credentials,
environment contents or unfiltered diagnostics. The actor can derive keys
for fixed probes from trusted local context and typed inputs. Requests that
require caller credentials use a lease instead.

A snapshot reply is the only multi-line response. Send the header,
exactly `n` body lines, then a line containing only `END`. Take all records
at one actor decision and serialize that immutable view. A partial reply
cannot be resumed. Use the daemon instance from the greeting and a
non-reused incarnation and generation per identity for `gen`.

A snapshot body line is `PROBE ref=<ref> gen=<g> state=<state>`. Use
`state=fresh` or `state=stale` only with a complete typed value. Add
`age_ms` and `value` for fresh hits and eligible stale weather or location
candidates. A stale candidate may carry `retry_ms` when refresh is blocked.
Only the domain fallback policy can authorize its display. Missing records
return `miss` unless refresh is blocked. Unknown states supply no usable
value. The client must never infer success from the presence of bytes.
Discard the entire snapshot on a mismatched cycle, count, reference,
order or missing terminator. Close the connection on framing
failure. Serialize exchanges on each control connection.

| Outcome | Caller action |
|---|---|
| `fresh` on admission | Another worker won the race. Read a new snapshot within budget. |
| `busy retry_ms=<n>` | Work is pending, capacity is full or retry backoff applies. Wait until eligible and respect the original deadline. |
| `too_large` | Omit this value. Never retry the same payload as contention or publish a prefix. |
| `unsafe` or `unavailable` | Do not use this result. Follow the namespace's degraded behavior. |
| `superseded` or `expired` on completion | Discard the result. A rejected completion cannot update retry state. |

Tokens bind a unique grant to the connection, daemon incarnation, epoch,
identity, schema and generation. Allow at most four leases on one control
connection. The daemon measures age from grant or worker dispatch on its
suspend-aware clock. No client timestamp can renew a TTL.
Clamp the requested budget to the server limit. The caller independently
enforces its remaining end-to-end deadline. Disconnect, expiry, clear or
eviction revokes the grant. The actor validates the binding and deadline
on both success and failure. A `too_large` outcome suppresses repeat work
for that identity until invalidation, a compatible limit change or the
original TTL expires. Never extend a previous success.

For example, if two shells read a miss, the first may receive a grant and
the second `LEASE state=busy retry_ms=50`. If the owner clears the key before
the first shell submits its value, the daemon replies `PUT state=superseded`.
The next snapshot must be a miss unless a newer grant has published.
A client that loses the completion reply reads a snapshot before requesting
more work. It never assumes that the previous command failed to run.

### Size and compatibility gates

Keep one line per record. Allow up to 4 KiB decoded per inline value and
16 KiB per encoded line including newline. Worst-case percent encoding of
4 KiB uses 12 KiB. Check the complete line including metadata. Admit between
1 and 16 distinct identities and at most 64 KiB of decoded values per
snapshot. Limit the full encoded reply to 288 KiB (18 lines) and apply a
single deadline through `END`.
Check counts before allocation. If the value exceeds either cap, the lease holder
sends `FAIL reason=too_large` with its token instead of the value. A daemon
worker records the same outcome locally. An overlong wire line is a framing violation.

Defer chunking. The existing 256 KiB command capture limit, proposed
64 KiB typed storage limits and 128 KiB final prompt budget serve different
purposes. Measure all three after encoding and rendering. Block namespace
activation if legitimate results cannot be represented without changing
existing behavior. A larger transport requires separate negotiation and
tests. No implicit truncation, command re-execution or retry loop.

Before enabling the capability, add golden vectors for zero-length output,
worst-case escaping and one-byte overflow. Test competing grants, lost
acknowledgements, stale tokens after clear and restart, cross-connection
replay, suspend during work and v1 peers that never receive v2 requests.

## Verification and rollout

These are acceptance criteria for future implementation. Run the relevant
[TLA+ models](../tests/tla/README.md) first, require a counterexample with
each guard removed, then reproduce it in a failing Rust or PTY regression
before changing production behavior. Test the codec directly for byte-level
properties outside the models.

| Gate | Required evidence |
|---|---|
| Bootstrap | Real 0.11.0 client against dual daemon and dual client against 0.11.0. Verify exact bytes, single bounded reconnect, v1 limits and no shutdown on error. Alternate Nix and Cargo builds, including equal versions with different IDs. |
| Codec and admission | Golden frames and round trips for escaped bytes, invalid UTF-8 paths, NUL rejection in paths, empty values and numeric bounds. Reject duplicate keys, bad escapes, oversized and unterminated lines. Exercise slow partial frames, full connection and relay quotas, idle reuse and wrong UID. |
| Git freshness | Model command, empty Enter, invalidation during wait, late scan, eviction, restart and lost reply. Compare the first count-bearing reply to Git in primary and linked worktrees, including an in-place ref rewrite with delayed watcher delivery. |
| Live recovery | Fill the queue, drop the final change and stop all producers. With a progressing writer and reader the display must converge. Repeat with changes during resync and initial read, blocked writer, disconnect, reused sequence numbers and a daemon restart between the two greetings. |
| History | Lose the ACK after commit, reverse start and end, replay duplicates, fill the spool and exercise the reserved end. Test a command over the wire limit that fits the spool. Verify byte-for-byte recovery and no premature ACK during shutdown. |
| Optional probes | Independently meet the [cache rollout gates](cache-rollout.md#release-gates) before advertising capabilities or switching owners. |

Ship the dual listener before preferring v2 clients. Test both directions
on macOS and Linux, including rollback. Keep the v1 codec and its tests
until a separate compatibility decision. Compare p50/p95/p99 and count
availability under cold, warm and shared-daemon workloads with the
[prompt benchmark](../README.md#prompt-benchmarks). Run the
[stress harness](stress-harness.md) before changing defaults. Enabling live
redraw or migrating ownership requires its own release decision.
