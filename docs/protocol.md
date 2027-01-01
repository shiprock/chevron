# chevrond wire protocol

**Chevron 0.12.1** uses [V2 JSON Lines](../src/daemon/proto/v2.rs) for all
daemon requests and subscription traffic. Normal work requires matching
release and schema versions. [V1](../src/daemon/proto.rs), used by 0.11.0,
is limited to version checks and shutdown.
The shell helper's stdout and [history spool](../src/daemon/spool.rs)
retain their existing formats. Sequenced live updates, stronger freshness
guarantees and probe caching remain proposals under `beads_plx-rzh`.

## Scope and rationale

Both versions use Unix stream sockets, bounded frames and ordered
exchanges. A control connection can serve multiple requests. Today's
short-lived CLI opens one connection per operation.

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

## JSON Lines decision

V2 uses compact JSON Lines. A single codec supports typed fields, nested
extensions, readable Unicode and standard JSON tooling. The only positional
request on a V2 stream is the greeting. The keyed alternative below remains
a benchmark baseline.

The [test-only spike](../src/daemon/proto/wire_spike.rs) uses the same
owned Rust messages with a handwritten keyed codec and Serde's internally
tagged JSON enum. Adding a field to that enum gives JSON both directions
of the mapping. Keyed text requires separate encoder and parser changes.
Here are the original benchmark requests, each terminated by LF. They predate
the client version check.

```text
PROMPT path=/Users/dev/src/chevron wait_ms=300 after_cmd=false
{"op":"PROMPT","path":"/Users/dev/src/chevron","wait_ms":300,"after_cmd":false}
```

### Original spike on Apple M5 Max, before strict validation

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

### Strict decoder measurements

Ten paired release runs per platform with the same fixture and socket
method as the original spike. Linux ran in a local ARM64 container on
the same Mac. Figures are microseconds. The final column is the median
of the ten within-run p50 differences.

| Platform | Codec | p50 | p95 | p99 | Paired p50 increase |
|---|---|---:|---:|---:|---:|
| macOS ARM64, Rust 1.95.0 | Keyed | 8.229 | 11.041 | 14.562 |  |
| macOS ARM64, Rust 1.95.0 | JSON Lines | 9.666 | 13.312 | 16.875 | +1.396 |
| Linux ARM64, Rust 1.98.1 | Keyed | 14.646 | 18.979 | 23.938 |  |
| Linux ARM64, Rust 1.98.1 | JSON Lines | 15.167 | 19.667 | 26.125 | +0.479 |

The spike uses the production JSON validation and byte-path codec with
fixed synthetic message shapes. These timings exclude request ID generation,
service logging and the production envelope. The keyed baseline lacks the
additional extension checks. The figures describe the codec tradeoff only.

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
{"op":"HELLO","request_id":"01HW4ZAA000000000000000001","proto":2,"binary":"0.12.1","build":"example","schema":"2","instance":"01HW4ZAA000000000000000000","caps":["history","subscribe","stats","shutdown"]}
```

The response above is illustrative. The daemon chooses exactly the requested
version or rejects it. `instance` is a fresh opaque identifier on every
daemon start. The client checks `proto`, `binary` (the exact package version)
and `schema` before sending any work. Each work request includes the client's
own `binary` and `schema` under `client`. The server checks both before
dispatch, including on reused connections. A missing or mismatched identity
returns an `ERR` reply with code `incompatible`. The check detects version drift. Peer UID and
directory ownership checks still apply. Build IDs remain diagnostic because
Cargo and Nix can abbreviate the same revision differently.

Clients also check required capabilities. A mismatch never authorizes a
restart or a retry over V1. Standalone Git can compute inline, prompts
retain the branch fallback and history can spool. Live subscriptions resume
when a compatible peer becomes available. Use `chevron daemon version` or
`chevron doctor` to diagnose drift, then explicitly stop the old daemon. The version command exits 1 on incompatibility.

| Client | Daemon | Result |
|---|---|---|
| V1 | Current | Accept the V1 handshake for `VERSION`, `QUIT` and `SHUTDOWN`. Refuse work. |
| Current | V2 | Require matching release and schema for work. Allow `VERSION`, `QUIT` and supported `SHUTDOWN` during upgrades. |
| Current | V1 | Retry only version checks or explicit shutdown after the exact rejection below. |
| Any | No common version | Close and use the operation's safe fallback. |

Here is the recovery handshake against 0.11.0. The daemon closes
the first socket after the rejection. The next pair uses a new socket.

```text
HELLO 2
ERR unsupported%20version
HELLO 1
HELLO 1
```

The listener retains the legacy rejection for unknown numeric versions.
Only the exact rejection above permits a single V1 retry on a new socket.
Timeout, EOF, a malformed greeting, peer mismatch or any application error
ends the exchange. Both attempts share the original deadline. A missing
capability ends the operation without a retry. Negotiate on every new connection.

In V2 send one request, read its reply, then reuse or close the stream.
Abandoning a request closes the socket so a late reply cannot satisfy
another request. A successful subscription turns its connection into a receive-only stream for the client.

## Transport and encoding

Both sides check the peer UID. Clients check the private runtime directory.
The [frame reader](../src/daemon/proto.rs) bounds allocation. The positional
greeting request retains V1 framing. Every V2 reply, including the greeting,
and every subsequent request is one UTF-8 JSON object followed by LF.

- The limit is 16 KiB **including LF**. Check the complete serialized size.
  Missing LF, invalid UTF-8 and oversized frames close the stream. A raw CR
  or embedded LF is forbidden. Escape control characters in strings.
- Count up to 64 object members and array elements in total across the
  frame, with up to four nested containers including the root. Reject
  duplicate decoded names anywhere, even in unknown extensions. Validate
  before dispatch. Ignore well-formed unknown optional fields.
- `op` is the operation. Use strings for text, JSON booleans for flags and
  arrays for lists. Only integer numbers are accepted. Timestamps are signed
  i64 Unix milliseconds. Waits are u64 milliseconds. A command duration must
  also fit SQLite's signed integer. Command and session IDs match
  `[A-Za-z0-9_.-]{1,64}`.
- Git and subscription paths are absolute Unix bytes without NUL. Use a JSON string for
  UTF-8. For other bytes use `{"pct":"/work/%FF"}`. In this tagged form
  emit `A-Z a-z 0-9 - . _ ~ / : @ + ,` literally and percent-encode every
  other byte. Accept either hex case. The ordinary string `"/work/%FF"`
  means a literal percent and two letters. History cwd remains UTF-8.
- Each complete request gets a server-generated ULID in `request_id`,
  even on error. Client-supplied request IDs have no effect. Use `id`
  for a durable command across retries. An error reply has `op` equal to
  `ERR` and a `code` of `malformed`, `unsupported`, `incompatible`, `unavailable` or
  `too_large`. A response too large to encode is replaced before writing.
  Unexpected responses fail the operation.
- The client recomputes its remaining budget on partial transfers. The
  server admits at most 128 connections and bounds each request read and
  reply write to five seconds. Idle subscriptions wait between frames.

### Cache statistics

`STATS` requires the optional `stats` capability and matching binary and
schema versions. There is no V1 retry. The CLI's `daemon stats --json`
prints the numeric fields without the protocol envelope.

```text
{"op":"STATS","client":{"binary":"0.12.1","schema":"2"}}
{"op":"STATS","request_id":"01HW4ZAA000000000000000004","cached_worktrees":2,"covered_worktrees":1,"missing_ignore_parents":1,"cache_capacity":85,"worktree_watch_capacity":85,"aged_offered":1,"aged_uncovered":1,"aged_late":0,"branch_uncovered":1,"branch_late":0}
```

`cached_worktrees` counts entries against `cache_capacity`.
`worktree_watch_capacity` is the worktree watcher pool limit. Among cached
entries, `covered_worktrees` counts those with both native watch grants.
`missing_ignore_parents` counts those whose watch registration found the
Git excludes file's parent directory missing. These counts can overlap
when a watch on an existing ancestor covers directory creation. Reading
stats does no filesystem probe and leaves cache recency unchanged.

The remaining counters reset on daemon startup. Each prompt lookup with a
matching, uninvalidated snapshot at least 30 seconds old increments one of
three counters. `aged_offered` counts snapshots offered as a fallback, even
if a fresh scan wins. `aged_uncovered` counts missing grants and `aged_late`
counts grant pairs that did not both predate the scan. `branch_uncovered`
and `branch_late` count the subset of those misses where the listener
selected a branch-only reply. A successful refresh or a separate invalidation
during the wait does not count as a coverage-related branch fallback.

### Service logs

[Opt-in logging](../README.md#daemon-request-logs) records V2 metadata as
one object per exchange. Latency covers dispatch through response write.
The operation is selected by the daemon, including `INVALID` and `UNKNOWN`.
The log omits request and reply payloads, paths, IDs from clients, and error
text. For example

```json
{"timestamp_ms":1760000000000,"request_id":"01HW4ZAA000000000000000001","op":"HELLO","outcome":"ok","latency_us":37}
```

The writer checks the directory and opened file, refuses symlinks and
multiple hard links, and creates files with mode 0600. The queue holds
256 records. Full queues, shutdown, the 4 MiB cap and filesystem failures
can lose diagnostics. A record is never proof of a history commit.

## Git requests

Base v2 includes `VERSION`, `QUIT`, `PROMPT` and `STATUS`. For example,
a foreground request after a command can return the branch while a scan
continues. A later redraw can obtain counts.

```text
{"op":"PROMPT","client":{"binary":"0.12.1","schema":"2"},"path":"/src/app","wait_ms":100,"after_cmd":true}
{"op":"GIT","request_id":"01HW4ZAA000000000000000002","state":"branch","repo_name":"app","branch":"main","detached":false}
{"op":"PROMPT","client":{"binary":"0.12.1","schema":"2"},"path":"/src/app","wait_ms":0,"after_cmd":false}
{"op":"GIT","request_id":"01HW4ZAA000000000000000003","state":"fresh","repo_name":"app","branch":"main","detached":false,"staged":0,"modified":1,"untracked":0,"conflicted":0,"ahead":0,"behind":0,"stashed":0}
```

`PROMPT` requires all three fields. Keep the existing [prompt wait
policy](../src/daemon/mod.rs) and [actor ordering](../src/daemon/state.rs).
Clamp the requested scan wait to 1,000 ms. Start its clock at handler entry.
Zero permits discovery, metadata validation and scheduling with no scan
wait. The client's independent transport allowance still bounds the lookup.
For `after_cmd=true`, optional `end_us` gives the shell's command completion
time in Unix microseconds. The daemon compares it with a running worker's
dispatch time and checks the result against monotonic elapsed time. Both
comparisons must show a gap over 1 ms and the command must have ended
within 100 ms. The actor can then use that dispatch as the command barrier.
The scan must still pass invalidation and Git metadata checks. With no
usable timestamp the barrier stays at request processing time. Older
daemons ignore the field.

Standalone `{"op":"STATUS","client":{"binary":"0.12.1","schema":"2"},"path":"/src/app"}` may compute on a miss within its own
deadline. It can also return `branch` when no stable snapshot is available. Never
fall through to standalone computation on a v2 prompt timeout.

| `GIT state` | Required payload and meaning |
|---|---|
| `fresh` | Full record valid at the actor's decision under the observed inputs and freshness policy. |
| `recent` | Full record within the allowed fallback age while refreshing. The prompt renders its counts. |
| `branch` | Require `repo_name`, `branch` and `detached`. Omit counts, revision and age. |
| `none` | No worktree. No repository fields. Discovery failures also use this state. |

A full record requires the fields in the second reply. Counts use u32.
`repo_name` and `branch` are display data. Optional `operation` uses the existing
`rebasing`, `merging`, `cherry` and `bisect` tokens.

### Proposed freshness extensions

These fields are reserved for future work. `age_ms` measures
elapsed time from scan start. `rev` has the form `<id>:<u64>` for worktree
incarnation and generation, scoped to the daemon instance. Allocate a new
incarnation on eviction and recreation. Never reuse a revision for a
different published result. Advance the invalidation generation even on a
miss. Reject old completions even when the new branch has the same name.
Recheck a fallback after any wait. Never serve a known invalidated result.

Counts must come from a scan started after the command barrier. If
unavailable, return branch only or an error. A later empty Enter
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

## Subscriptions and lifecycle

### Subscription streams

The `subscribe` capability carries both Git and command events. A subscription
can specify an exact `cwd` filter or a `shell_cwd` for events from that
directory and its ancestors. Omit both for all events. The optional
`watch_cwd` registers the shell directory independently of those filters.

```text
{"op":"SUBSCRIBE","client":{"binary":"0.12.1","schema":"2"},"shell_cwd":"/src/app/sub","watch_cwd":"/src/app/sub"}
{"op":"SUBSCRIBED","request_id":"01HW4ZAA000000000000000004"}
{"op":"EVENT","type":"git","cwd":"/src/app"}
{"op":"PING","timestamp_ms":1760000000000}
```

Registration completes before the reply. The client retains any buffered
frames that follow it. Unsolicited events and heartbeats carry no request
ID. Command events can also carry the command `id`. The relay uses a bounded mailbox
and releases the subscription on cancellation. The subscriber
helper translates notifications to the existing shell-facing line format
and negotiates again on reconnect.

### Proposed live Git updates

The optional `live` capability serves the shell's Git view. Keep the existing
general-purpose subscription stream for other consumers. A v2 live subscription
takes an absolute shell directory and a scope. `cwd` selects the containing
worktree and registers interest even outside a repository so a later
`git init` can be detected. `all` also receives changes from other watched
worktrees. A directory change replaces the subscription. The following
example shows a request, registration reply and three daemon frames.

```text
{"op":"SUBSCRIBE","client":{"binary":"0.12.1","schema":"2"},"path":"/src/app/sub","scope":"cwd"}
{"op":"SUBSCRIBED","request_id":"01HW4ZAA000000000000000004","seq":0}
{"op":"EVENT","seq":1,"type":"git","path":"/src/app","rev":"r7:13"}
{"op":"EVENT","seq":2,"type":"resync","reason":"overflow"}
{"op":"PING","seq":2}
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

With `history`, the client generates one command ID. Each transmission
receives a fresh request ID. Optional `output_bytes` (nonnegative i64) and
`output_truncated` (boolean) carry capture metadata. Exit status is i32.

```text
{"op":"CMD_START","client":{"binary":"0.12.1","schema":"2"},"id":"cmd1","session":"s1","host":"example","cwd":"/src/app","started_at":10,"cmd":"git status"}
{"op":"ACK","request_id":"01HW4ZAA000000000000000005","id":"cmd1"}
{"op":"CMD_END","client":{"binary":"0.12.1","schema":"2"},"id":"cmd1","finished_at":20,"duration_ms":10,"exit":0}
{"op":"ACK","request_id":"01HW4ZAA000000000000000006","id":"cmd1"}
```

Each successful request receives its own ACK. A matching ACK requires a
committed write, including a committed pending end when the start has yet
to arrive. Preserve duplicate and end-before-start handling. A lost ACK
leaves the outcome unknown. Replay the same event with the same ID.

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
`QUIT` receives an ACK and closes. With `shutdown`, an explicit
`SHUTDOWN` receives an ACK and requests shutdown. This confirms acceptance
only. The CLI sends V2 shutdown on its original connection. After an
explicit version rejection it may reconnect once under the ownership
lock, checking that the socket identity still matches before and after
connecting. A replacement aborts the stop. Preserve [ownership checks](../src/daemon/lifecycle.rs)
through socket cleanup. No client may infer exit from a disconnect alone.

A prompt, diagnostic, build mismatch or negotiation failure must never
send shutdown, signal a PID or unlink a socket. Keep explicit stop/start
available during upgrades. Check database compatibility before migration,
refuse unknown newer schemas and surface the reason independently of wire
negotiation. Wire compatibility does not imply storage compatibility.

## Probe cache exchange

This proposed extension belongs to the [staged rollout](cache-rollout.md).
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

The table uses field shorthand. On the wire each row uses JSON objects
with an `op` field. `probes` is an array. Each reply object echoes the same
server-generated `request_id` for that exchange.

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

For caller work, a successful command may send an empty `"value":""`. Only
a typed result can be published. Never send command source, credentials,
environment contents or unfiltered diagnostics. The actor can derive keys
for fixed probes from trusted local context and typed inputs. Requests that
require caller credentials use a lease instead.

A snapshot reply is the only multi-line response. Send the header,
exactly `n` body lines, then an `END` object. Take all records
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
16 KiB per encoded line including newline. Use the tagged `pct` object for byte values. This
caps expansion at 12 KiB for 4 KiB decoded. JSON string escaping can turn
each ESC into six bytes (`\u001b`), exceeding the frame limit. History
keeps the original text and spools oversized commands. Check the complete line including metadata. Admit between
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
| Bootstrap | Test 0.11.0 against a current peer in both directions. Verify work refusal, bounded recovery and no shutdown on error. Alternate Nix and Cargo builds, including equal versions with different IDs. |
| Codec and admission | Golden frames and round trips for escaped bytes, invalid UTF-8 paths, NUL rejection in paths, empty values and numeric bounds. Reject duplicate keys, bad escapes, oversized and unterminated lines. Exercise slow partial frames, full connection and relay quotas, idle reuse and wrong UID. |
| Git freshness | Model command, empty Enter, invalidation during wait, late scan, eviction, restart and lost reply. Compare the first count-bearing reply to Git in primary and linked worktrees, including an in-place ref rewrite with delayed watcher delivery. |
| Live recovery | Fill the queue, drop the final change and stop all producers. With a progressing writer and reader the display must converge. Repeat with changes during resync and initial read, blocked writer, disconnect, reused sequence numbers and a daemon restart between the two greetings. |
| History | Lose the ACK after commit, reverse start and end, replay duplicates, fill the spool and exercise the reserved end. Test a command over the wire limit that fits the spool. Verify byte-for-byte recovery and no premature ACK during shutdown. |
| Optional probes | Independently meet the [cache rollout gates](cache-rollout.md#release-gates) before advertising capabilities or switching owners. |

Before a release test both directions
on macOS and Linux, including rollback. Keep the v1 codec and its tests
until a separate compatibility decision. Compare p50/p95/p99 and count
availability under cold, warm and shared-daemon workloads with the
[prompt benchmark](../README.md#prompt-benchmarks). Run the
[stress harness](stress-harness.md) before changing defaults. Enabling live
redraw or migrating ownership requires its own release decision.
