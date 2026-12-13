# chevrond wire protocol

Status: version 1 is what ships today in [proto.rs](../src/daemon/proto.rs).
Version 2 is proposed here. It changes the handshake, the value encoding and the
framing rules once, so that every later change can be additive. Implementation
tracking lives in the Beads epic named in [cache-design.md](cache-design.md).

## What version 1 gets right

Keep these properties for the life of the project.

- One message per line of text over a Unix stream socket. Every exchange can be
  read and reproduced with `socat`, and a new implementation in any language is an
  afternoon's work.
- `key=value` fields whose decoders ignore unknown keys. New fields already land
  without breaking older peers.
- Client-generated ULIDs and idempotent history writes, so a replayed or duplicated
  event lands once.
- A `VERSION` reply with three independent dimensions: binary, protocol, schema.
  A fourth, `build`, the compile-time commit identifier, was added as an optional
  key ahead of version 2; a reply without it decodes as `unknown`, which the client
  reports as a stale daemon.
- A line-length cap, per-connection timeouts and a bounded subscriber mailbox.
- A subscriber that reconnects with exponential backoff and a failure budget.

## What version 1 gets wrong for a long-lived tool

Each item names the code that shows it.

1. **Exact-match versioning.** Both ends require `HELLO` to carry exactly their own
   number and treat anything else as failure. Every change, even an added request,
   makes every mixed pair incompatible.
2. **Lossy encoding.** Paths encoded through `to_string_lossy` can collapse
   distinct byte sequences. The current frame reader requires valid UTF-8.
3. **Mixed positional and keyed grammar.** `HELLO`, `STATUS`, `PING` and `ERR` carry
   positional arguments, so the handshake in particular cannot grow a field.
4. **Silent loss on the event stream.** The subscriber mailbox sheds events past its
   cap with no marker and no sequence numbers, so a subscriber cannot tell a quiet
   period from a gap. The cache design forbids representing overflow as no change.
5. **Unknown enumeration values are decode errors.** A new operation-state token from
   a newer daemon makes an older client reject the whole status line.
6. **Different limits.** The v1 listener accepts 8 KiB requests and clients
   accept up to 64 KiB replies. A long pasted command may exceed the live
   request cap. The [history spool](../src/daemon/spool.rs) has a separate
   record limit and can still deliver that event.
7. **Schema is not forward-safe.** A database whose schema version is newer than the
   binary knows is treated as version 1 and the migration is attempted; it fails on a
   duplicate column and the daemon exits with its stderr discarded, so a downgrade
   turns into an unexplained outage.
8. **No connection or subscriber caps.** The accept loop spawns a thread per
   connection with no limit, and I found no limit on the number of subscribers.
9. **No upgrade choreography.** Nothing tells a running daemon that its binary has
   been replaced, and a newer client can only give up.

## Principles

1. **Text, one message per line, ASCII on the wire.** Everything outside the
   unreserved set is percent-encoded, so lines are lossless for arbitrary bytes and
   cannot contain a stray newline.
2. **Keyed fields everywhere.** A message is `OPCODE key=value ...`. No positional
   arguments. Unknown keys are ignored; an unknown opcode after the handshake is an
   `ERR` reply, not a disconnect.
3. **Version for framing and semantics, capabilities for features.** Adding a request,
   a field or a topic never bumps the version. A capability token gates each optional
   feature, and a client never sends a request the daemon did not advertise.
4. **The daemon speaks the current and the previous version; the client speaks only
   the current.** Client and daemon ship in the same release, so a mixed pair exists
   only during an upgrade window or when two installs coexist.
5. **A daemon that meets a newer client finishes the request and retires.** It never
   retires for an older client, which it can still serve. This ordering cannot
   flip-flop.
6. **Every enumeration decodes unknown tokens to an explicit unknown value.**
7. **Every message and field has a cap.** Only explicitly truncatable fields
   may be shortened and flagged. A partial probe value is never a hit.
8. **Required fields are frozen when published.** Fields are added as optional with
   defaults, deprecated for at least one major version, and removed only at a major
   bump.
9. **Peer credentials are verified before any byte is sent or served.** See the
   threat model in [cache-design.md](cache-design.md).
10. **The specification is normative and executable.** Golden vectors per version,
    property tests over the codec, and a cross-version job in CI.

## Transport

The socket lives in the runtime root defined in the cache design and is opened only
after the client has verified the peer UID; the daemon verifies each accepted peer
before reading. Connection limits and deadlines:

| Bound | Value |
|---|---|
| Pre-handshake deadline | 2 s |
| Request read timeout | 5 s |
| Relay write timeout | 5 s |
| Heartbeat interval in relay mode | 60 s |
| Maximum line length | 16 KiB |
| Maximum fields per line | 64 |
| Concurrent connections | 256, then accept, reply `ERR code=busy`, close |
| Subscribers | 128, oldest idle evicted with a resync marker |
| Outstanding leases per connection | 4 |

All values are initial and are tuned by measurement; the existence of each bound is
not negotiable.

## Encoding

A line is the opcode, then zero or more `key=value` fields separated by single
spaces, then `\n`. Keys match `[a-z][a-z0-9_.]*`. Values are byte strings encoded
so that every byte outside `A-Z a-z 0-9 - . _ ~ / : @ + ,` becomes `%XX` with
uppercase hex. That covers `%`, space, `=`, all control bytes, DEL and every byte at
or above 0x80, so a line is always printable ASCII, splits unambiguously on spaces
and on the first `=`, and reproduces arbitrary paths and command text exactly.
Decoders accept any well-formed `%XX` pair. Integers are decimal ASCII; booleans are
`true` or `false`; timestamps are Unix milliseconds; durations are milliseconds;
enumerations are lowercase tokens with an unknown catch-all; identifiers are at most
64 bytes.

Multi-line replies use a header line carrying `n=<count>`, exactly that many body
lines, then a line consisting of `END`. A reader that does not see `END` within the
read deadline discards the whole reply. Version 1 connections keep the version 1
encodings for the duration of the compatibility window.

## Handshake and negotiation

```text
client: HELLO proto=2 min=2 client=<semver> build=<id> caps=<a,b,c> session=<id>
daemon: HELLO proto=2 daemon=<semver> build=<id> caps=<a,b,c> retire=false
```

The daemon selects the highest version in the client's `[min, proto]` range that it
supports; with no overlap it replies `ERR code=version supported=<list>` and closes.
`caps` is the intersection the client may use. `session` is the shell session
identity from the cache design and lets the daemon release that session's leases and
subscriptions when its connection closes. `build` is a build identifier embedded at
compile time; it breaks ties between equal semantic versions and makes development
builds distinguishable.

Retirement: when the client's version is newer than the daemon's, or the versions are
equal and the build identifiers differ, the daemon sets `retire=true`, serves this
connection normally, then drains: it stops accepting, sends
`EVENT type=resync reason=retire` to subscribers, closes, and exits. The client, on
seeing `retire=true`, completes its request, waits a bounded time for the socket to
disappear, then spawns the daemon from its own binary. A daemon never retires for an
older client. Equal-version retirement means a development build takes effect on the
next prompt without manual restarts; document it as intended.

Version 1 window: a version 2 daemon accepts the positional `HELLO 1` and speaks
version 1 encodings on that connection for one release. A version 2 client that
receives `ERR` to its `HELLO` treats the daemon as version 1 and uses the lock-derived
stop path from the socket trust slice once; afterwards only `SHUTDOWN` is used.

Initial capabilities include `status`, `snapshot`, `probe.v1`, `lease`,
`refresh`, `invalidate`, `subscribe.seq`, `shutdown`, `history` and `capture`.
Each new optional feature adds a token.

## Requests and replies

`STATUS path=<bytes>` answers `STATUS found=<bool> ...fields` with the current
repository fields plus `gen=<incarnation:generation>` and `age_ms`. On a miss it
computes, as today, only when the `snapshot` capability is absent; a version 2 client
uses `SNAPSHOT` for the foreground.

### Probe cache exchange

This section proposes v2 behavior for [the staged rollout](cache-rollout.md).
It adds no v1 opcodes. Use the v2 line codec and handshake above. Negotiate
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
identity, schema and generation. The daemon measures age from grant or worker
dispatch on its suspend-aware clock. No client timestamp can renew a TTL.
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

#### Size and compatibility gates

Keep one line per record. Allow up to 4 KiB decoded per inline value and
16 KiB per encoded line including newline. Worst-case percent encoding of
4 KiB uses 12 KiB. Check the complete line including metadata. Admit at
most 16 references and 64 KiB decoded per snapshot. Limit the full encoded
reply to 288 KiB (18 lines) and apply a single deadline through `END`.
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

### Subscriptions and lifecycle

`SUBSCRIBE cwd=<bytes> shell_cwd=<bytes> topics=<list> since=<seq>` answers
`SUBSCRIBE ok=true seq=<current>` and enters relay mode, which remains terminal for
the connection; a client that also needs requests holds a second connection. Relay
lines are `EVENT seq=<n> type=<topic> [cwd=] [id=] [gen=]`, `PING ts=<ms> seq=<n>`,
and `EVENT seq=<n> type=resync reason=overflow|retire|restart`. Sequence numbers
are per subscription and contiguous; a gap or a resync means invalidate everything
and request a snapshot. The actor reserves one mailbox slot so an overflow always
delivers the resync marker instead of dropping silently.

`CMD_START` and `CMD_END` keep their fields. The sender caps `cmd` at 8 KiB of
encoded bytes and sets `cmd_truncated=true` when it does; `session` is the shared
session identity. Idempotency rules are unchanged.

`VERSION` answers `VERSION binary=<semver> build=<id> proto=<n> min_proto=<n>
schema=<n> caps=<list>`.

`SHUTDOWN drain=<bool>` answers `SHUTDOWN ok=true` and the daemon exits after
draining, sending `resync reason=restart` to subscribers. `QUIT` closes the
connection.

`ERR code=<token> msg=<bytes>` is the only error shape. Codes are stable tokens:
`version`, `unsupported`, `malformed`, `toolong`, `busy`, `unavailable`,
`internal`. New codes are additive; clients treat unknown codes as `internal`.

## Upgrade mechanisms

1. **Negotiated version range and capabilities**, so additive changes need no bump.
2. **Daemon supports N and N-1; client speaks N**, so a mixed pair always has a
   common version during the window.
3. **Retire on newer client**, so the window closes on first contact without a
   filesystem watch or a manual restart, and works with Nix store paths where the
   old binary remains present.
4. **Additive-only evolution with deprecation**: optional fields with defaults, one
   major version of deprecation, removals only at a major bump, unknown tokens
   decoded to unknown.
5. **Schema**: `meta.schema_version` becomes an integer; the daemon refuses to open a
   newer schema with a doctor-visible finding and never runs a migration on a version
   it does not know; migrations are forward-only, idempotent, and tested from a
   fixture of every prior version.
6. **Config**: `schema = <n>` in the TOML file; `chevron configure` migrates; an
   unknown newer schema is refused with a message rather than guessed.
7. **Shell contract**: the generated init script carries the protocol version it was
   generated for, and doctor reports a pasted snippet whose version no longer matches
   the binary.
8. **Executable specification**: golden vectors for every version under a
   `tests/protocol/` tree; property tests over encode and decode for arbitrary byte
   strings, including NUL, newline, percent and invalid UTF-8; a CI job that builds
   the previous release tag and runs old client against new daemon and new client
   against old daemon; a `chevron daemon probe` subcommand that prints the
   negotiated version and capabilities for humans.

## Alignment with the architecture direction

A resident client per shell, as decided in [architecture.md](architecture.md), pays
the handshake once per shell lifetime, holds one control connection and one relay
connection, and lets the daemon tie leases and subscriptions to the session so a dead
client cleans up on disconnect. A split into a thin `chevron` client and a fat
`chevrond` keeps working because both carry the same version and build identifier in
`HELLO`. Keyed ASCII lines and stable error codes remove every heuristic the shell or
client would otherwise apply to daemon output, which is the same property the cache
design demands of the prompt frame.
