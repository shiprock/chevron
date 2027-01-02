# chevron

Fast, powerline-styled terminal segments written in Rust (formerly published as `plx`). Renders path, git status, and tmux window titles using [libgit2](https://libgit2.org/) — no git subprocess calls.

## Install

**Upgrading from 0.7?** Read the [0.8 upgrade steps](docs/releases/v0.8.0.md)
before replacing the binary. They cover stopping the old daemon, migrating
history and removing the retired Zsh instant-prompt block.

**Upgrading to 0.12.1?** [Restart the daemon and open new shells](docs/releases/v0.12.1.md).
Git requests, history events and live subscriptions require a matching CLI
and daemon release.

**Upgrading an existing shell setup?** Remove `CHEVRON_ASYNC`,
`CHEVRON_CACHE_FILE` and `[shell].async_render`. These settings are ignored.
Keep `eval "$(chevron init zsh)"` in Zsh and remove any pasted block marked
`chevron-instant-prompt-v1`. Run `chevron doctor` to locate it. Live Zsh
updates remain opt-in through `CHEVRON_LIVE=1` or `[shell] live = true`.

### With Cargo

```bash
cargo install chevron
```

### With Nix

```bash
nix run github:shiprock/chevron -- path
# or, to install into a profile:
nix profile install github:shiprock/chevron
```

### From source

```bash
cargo build --release
# binary lands at target/release/chevron
```

## Usage

```
chevron <path|git|tmux-title|prompt|init|status|health|weather|...>
```

- **`path`** — Powerline path segment with truncation and home directory collapsing
- **`git`** — Git status segment showing branch, staged/modified/untracked counts, ahead/behind, stash, and repo state (rebase, merge, etc.)
- **`tmux-title`** — Compact tmux window title with repo name, branch, and dirty indicator
- **`prompt`** — Composed prompt line (the main entry point invoked from shell init)
- **`init`** — Emit shell hook code (`chevron init zsh`, `chevron init bash`, `chevron init fish`)
- **`status`** — Print a recent-commits summary for the current repo
- **`health`** — System health probe (load, memory, disk, CPU temp, network)
- **`weather`** — One-line current conditions for tmux `status-right` (see [Weather](#weather))

### Custom command segments

Enable a command segment with a configuration such as:

```toml
[segments]
order = ["path", "git", "custom_command", "character"]

[segment.custom_command]
command = "printf ready"
cache_secs = 30
timeout_ms = 100
```

Commands run in the prompt's working directory. Cached output is scoped to the
command, directory and configured lifetime. Overlapping commands can finish
in either order. Only the latest reservation can update the cache.
Use `cache_secs = 0` when changes in environment variables must be reflected
immediately. The timeout includes launch and output collection. Chevron
terminates any processes still in the command's process group after collecting
its result, even if the command succeeded and redirected all output.
On macOS and Linux, probes and their children cannot start a new process
group or session. Use ordinary non-interactive commands and shell pipelines.
macOS also blocks `posix_spawn` inside probes, and Linux prevents privilege
gain on exec. Programs that rely on these features can fail. If the OS cannot
apply the restrictions, Chevron skips the probe. See
[process supervision](docs/cache-design.md#shared-process-supervision).

Failed, timed-out, or oversized commands (more than 256 KiB of stdout) are omitted.
Line breaks in segment text are displayed as `\n` or `\r` so they cannot split
the prompt or its optional tmux title.

## Integration

### Shell prompt

Add to your shell init:

```bash
# zsh / ~/.zshrc
eval "$(chevron init zsh)"
```

```bash
# bash / ~/.bashrc
eval "$(chevron init bash)"
```

```fish
# fish / ~/.config/fish/config.fish
chevron init fish | source
```

In Bash, Chevron keeps leading-space commands out of its history. When
`HISTCONTROL=ignoreboth` or `HISTIGNORE` prevents Bash from saving a line,
Chevron skips the entry if it would have to infer the command from an
older history entry. Bash duplicate handling alone still allows repeats
to be recorded.

In Zsh, a cursor reply that stays outstanding after the drain leaves
transient prompts neutral for the rest of that shell session. The prompts
still collapse to a single chevron.

### Diagnose your setup

```bash
chevron doctor --no-color
chevron doctor --json
chevron doctor --fast --check live_prompt
chevron doctor --fast --check daemon_connection
```

Doctor reports live-update configuration (`live_prompt`), scope (`live_scope`),
configuration location (`live_config`), and daemon connectivity/version/round-trip
latency (`daemon_connection`). Inherited environment settings take precedence;
without them, config/default values describe the next shell initialization.
An enabled setting does not prove that a shell subscriber is attached.

The daemon probe is read-only and has a 500 ms deadline. Missing/stale sockets,
unresponsive peers, and binary/protocol/schema drift include recovery hints.
Doctor never starts or restarts the daemon, including during its render self-test.
`--fast` skips rendering but still checks the daemon.

Shell discovery reads startup files, literal absolute or home-relative `source`
paths, and conventional Zsh module directories (`~/.zsh`, `~/.config/zsh`). It
follows symlinks with file/depth/size limits and never executes shell code.
A reference in a module is reported as configuration evidence; custom loaders
and conditional execution cannot be verified statically.

### Daemon cache statistics

Run `chevron daemon stats` for a summary or `chevron daemon stats --json`
for [numeric fields](docs/protocol.md#cache-statistics). Both query a running
V2 daemon that advertises `stats`. Neither starts a daemon, triggers a scan,
or reports repository paths or command history.

The first section shows current cache occupancy, watch capacity and how many
cached worktrees have both worktree and Git metadata watches. A worktree
can be fully watched even if the directory for Git's global ignore file is
missing. Chevron can watch for its creation from an existing ancestor.

The second section counts prompt lookups since daemon startup involving
otherwise usable snapshots at least 30 seconds old. Chevron can offer those
counts while refreshing if both watches have been active since before the
scan. If coverage is incomplete or began too late, the branch-only figure
shows how often the prompt had to go without counts. A refresh that finishes
in time avoids that outcome.

### Daemon request logs

`chevron daemon version` reports the CLI's preferred protocol and the version
negotiated with the running daemon. All daemon operations use
[V2 JSON Lines](docs/protocol.md), including live subscriptions, doctor
and shutdown. Git, history and live updates require V2 and matching Chevron
release and database schema versions on both ends. Build IDs can differ.

After an upgrade, run `chevron daemon version` to check compatibility. If
it reports a mismatch, run `chevron daemon stop` and then `chevron daemon start`
using the installed CLI. Chevron never replaces the daemon automatically.
Until the versions match, prompts can show the local branch, standalone Git
can run inline, and history uses the existing spool when enabled. V1 remains
available only for version checks and explicit shutdown.

For opt-in diagnostics set `CHEVRON_LOG_DIR` **in the daemon environment**
to an existing absolute directory you own with mode 0700. For example, on
the next daemon start use

```sh
mkdir -m 700 -p "$HOME/.local/state/chevron/logs"
CHEVRON_LOG_DIR="$HOME/.local/state/chevron/logs" chevron daemon start
tail -f "$HOME/.local/state/chevron/logs/chevrond.log"
```

Each V2 reply includes a unique `request_id`. Use it to find the operation,
outcome, timestamp and latency in the JSON Lines log. The log excludes
commands, command IDs, paths and Git data. Writing is best effort and stops
at 4 MiB. Move the file while the daemon is stopped to start a fresh log.

### Live prompt

With live refresh enabled, the Zsh prompt updates **between keystrokes** when repository state
changes — a background `git fetch` lands, a build finishes in another pane,
a teammate's push arrives — without you pressing Enter. A background
`chevron subscribe` helper streams events from chevrond over its socket and
redraws the prompt in place; it reconnects on its own if the daemon
restarts. Live shells get first choice of filesystem watches. The daemon
also watches cached worktrees after you leave them, including repositories
prepared at startup. The one-minute idle heartbeat resamples live prompts
when an edit falls outside watch coverage.

Live refresh is opt-in and needs the `daemon` feature, which ships in the
default build. Set `[shell] live = true` in your Chevron config or export
`CHEVRON_LIVE=1`. Controls:

| Variable | Default | Effect |
|---|---|---|
| `CHEVRON_LIVE` | `0` | Set `1` to enable live prompt redraws in Zsh. |
| `CHEVRON_LIVE_SCOPE` | `cwd` | `cwd` filters events at the daemon before waking the shell, including from repo subdirectories; `all` receives every repo's events (e.g. cross-pane awareness). |

Subscriptions follow directory changes (including symlinked paths).
`chevron subscribe --cwd PATH` retains exact-directory matching for CLI consumers;
`--shell-cwd PATH` selects events from that physical directory or its ancestors.

Shells in different subdirectories of the same Git worktree share a status
cache and scan history. Other repos and linked worktrees get separate
entries. Leaving a directory keeps its entry available. The daemon tracks
up to 64 worktrees, evicting the least recently queried one without a
running refresh. It combines duplicate refresh requests and runs up to
four refreshes at once, taking up to 64 queued worktrees in arrival order.
A blocked launch or child cleanup keeps its slot until it finishes. When
the queue fills, new worktrees can retry on their next prompt.

On macOS, after a successful refresh the daemon prepares one scanner
process for the next request across all repos. It receives the paths
and starts reading Git only when a refresh gets a slot. It scans once
and exits. The daemon retires an unused scanner after 30 idle seconds.
If no scanner is ready, the refresh launches its own immediately.

Interactive prompts look up the branch alongside the daemon request.
If both lookups stall, the prompt omits Git for that render. When the cached
counts may be out of date, the prompt waits for a scan that starts after it
asks, for as long as that scan can be expected to finish within the prompt's
Git wait (300 ms by default). All repo sizes use the cache. The daemon
estimates scan time from the slowest of the first three scans. From the
fourth scan on, it uses the second slowest of up to eight recent scans
so one outlier has less influence. If the scan is expected to fit and there are
no safe cached counts, the prompt gives it the full remaining Git wait and
returns as soon as the counts arrive. This includes the first prompt after
a command or a branch switch in another shell. With cached counts to fall
back on, the prompt waits up to 1.5 times the estimate, with a 100 ms
minimum capped by the Git wait. When the scan is expected to take longer
than the Git wait, the prompt returns immediately.

Blue means the branch is known but counts are unavailable. This can happen
while a scan is running or when libgit2 cannot read the index, for example
with Git's split index. A failed scan never marks the worktree clean.

Chevron does not execute Git filter commands. A smudged file can differ
from its stored blob and still count as clean when its mode and metadata
match Git's index. When libgit2 flags such a file, Chevron can remember
a digest of the verified checkout. After a timestamp change, matching bytes,
index entry and filter settings let it keep showing the file as clean.
Scans check at most 16 files and 1 MiB of extra content. The cache holds
up to 256 digests. Without a match, a metadata-only change can still appear
as a modification until Git refreshes the index.

```toml
[segment.git]
timeout_ms = 300   # longest wait for current counts; 0 never waits, at most 1000
```

`CHEVRON_GIT_WAIT_MS` overrides the setting. The wait applies when the
prompt starts the daemon too. With a zero wait, the prompt can still use
safe cached counts. It never waits for a scan.

On startup, the daemon can prepare up to eight frequently used local
worktrees before the first prompt there. It considers the last 4,096
history rows within 30 days, ranks up to 32 directories from this host by
how often and how recently you used them, and combines directories in the
same worktree. It reads timestamps, directory names and hostnames only.
Discovery runs in a separate process with a five-second deadline.

The daemon starts one startup scan at a time, only when no foreground
scans are queued or running. It stops when half the Git metadata watch
slots are occupied. Unvisited entries are evicted first. These snapshots
follow the same freshness and fallback rules as other scans.

When a watch reports a change, the daemon invalidates the entry immediately.
It groups edits for 100 ms and refreshes in the background, even when no
shell has the repository open. Queued prompts go first. Background scans can
use up to three of the four refresh workers. After a scan, another background
attempt in that worktree waits at least 100 ms or ten times the scan duration,
whichever is longer. These scans do not count as visits for cache eviction.

Watch capacity depends on the machine. On macOS the standalone daemon tries
to raise its own soft open-file limit to 8,192, within its hard limit. It
budgets one FSEvents path per 24 available file descriptors. A single
recursive path covers a worktree regardless of directory count. On Linux,
the daemon budgets an eighth of the per-user inotify watch limit (up to
32,768 directories) and a quarter of the instance limit. Git metadata gets
a separate share. Worktrees divide the remaining directory budget, skipping
ignored directories unless they contain tracked files. A tree that exceeds
its share falls back to its root. An external Git ignore file can use one
extra watch on its parent. If the parent is missing, Chevron watches the
nearest existing directory for the first missing path component. For example,
when `~/.config` exists but `~/.config/git` does not, Chevron watches
`~/.config` for `git`. Creating or replacing the directory invalidates the
old coverage and moves the watch. If the watch cannot fit, the usual
freshness and fallback deadlines apply.

Cached counts never outlive a Git metadata change. Each prompt stats the
Git files its counts derive from (HEAD, the index, operation markers, config,
packed refs, the stash, shared `info/exclude` rules, and the loose refs and
ref directories of the branch and its upstream). It also checks the resolved
commit IDs of HEAD and the upstream, so rewriting a loose ref in place invalidates old
counts even when the directory timestamp stays the same. It tracks the
selected upstream, the effective `core.filemode` setting and Git's global ignore file,
including settings from Git config includes. An explicit `core.excludesFile`
overrides `$XDG_CONFIG_HOME/git/ignore` (normally `~/.config/git/ignore`).
Chevron compares these inputs with the values recorded
when the cached scan started. A push, fetch, commit, checkout, stage or
stash replaces one of them.
A difference discards the cached counts even before the watcher reports
the change. A Git notification also revokes old counts immediately. If a
notification for the index, HEAD, or a tracked ref arrives during a
refresh, the worker checks the metadata again. A matching result can
answer the prompt without a second scan. A working-tree edit, a missed
event, or a change outside that check still invalidates the scan.

The shell sets `CHEVRON_CMD_RAN=1` after a command. Chevron then requires
counts from a scan started after that command. If the scan misses its
deadline, the prompt shows the branch without counts. Pressing Enter again
or receiving a live redraw cannot bring back pre-command counts. A branch
switch observed during the wait also cancels the old fallback.

Several shells in one worktree can share a running scan. Zsh and Bash
with `EPOCHREALTIME` pass the command's finish time to Chevron. Within
100 ms of that time, the daemon can use a worker dispatched after the
command if its Git metadata matches the prompt and no newer invalidation
supersedes it. The wait estimate then includes only the remaining scan time.
Fish, older shell hooks and requests without a usable timestamp keep the
stricter rule that a scan must start after the prompt request.

After an empty Enter, a valid snapshot younger than 100 ms is fresh.
When the scan misses its deadline, the prompt can reuse counts younger
than 30 seconds, even after a working-tree edit.

At 30 seconds and beyond, counts qualify only as a fallback for an
unchanged worktree. The daemon must have established both Git metadata
and worktree watches on known local filesystems before the scan started.
A partial directory plan, an unwatched external ignore file, a watch gap,
or an observed edit disqualifies those older counts. Replacing a watch
requires another scan before older counts qualify again. The prompt still
requests a refresh because filesystem notifications can be delayed or lost.

Changing the worktree's Git directory discards the snapshot,
even if the original path returns. With live refresh on, the
prompt repaints when counts arrive. Otherwise they appear on the following
prompt. Standalone Git queries still wait for a full result.

The redraw reuses the async render path, so it is safe across PS2
continuations and transient-prompt collapse. Distro builds without the
`daemon` feature (e.g. nixpkgs) leave `chevron subscribe` a no-op, so the
prompt simply renders the usual way.

### Starship custom modules

```toml
[custom.path_segment]
command = "chevron path"
when = "true"
format = "$output"
shell = ["bash", "--nologin"]

[custom.git_segment]
command = "chevron git"
when = "true"
format = "$output"
shell = ["bash", "--nologin"]
```

### Tmux status bar

```tmux
set -g automatic-rename-format '#(chevron tmux-title)'
# weather in status-right:
set -g status-right '#(chevron weather --units imperial) | %H:%M'
```

## Weather

`chevron weather` prints a one-line current-conditions summary like `Tacoma, US ⛅ 58°F`. It is designed to be called from `tmux status-right` as often as `status-interval 1`: every failure path (network timeout, parse error, geocode failure, cache miss with no network) exits 0 and prints an empty string. Nothing is ever written to stdout that tmux can't render.

### Minimal example

```tmux
set -g status-right '#(chevron weather --units imperial) | %H:%M'
```

Zero-config (no API key, no lat/lon): uses [Open-Meteo](https://open-meteo.com/) and [ifconfig.co](https://ifconfig.co) for IP geolocation. Both are free and require no signup. A location from `--location-cmd`, or from an IP lookup that knows only the country, has no city name. With `--reverse-geocode` (off by default) chevron looks the city up through OpenStreetMap's [Nominatim](https://nominatim.org/), sending the coordinates rounded to two decimals (about 1 km), once per location refresh and only while the city is shown. A failed lookup is retried a minute later.

### Flags

| Flag | Description | Default |
|---|---|---|
| `--lat FLOAT` | Latitude | (IP geolocation) |
| `--lon FLOAT` | Longitude | (IP geolocation) |
| `--location-cmd CMD` | Shell command whose stdout is `"lat\|lon"` | — |
| `--provider NAME` | `openmeteo` or `openweather` | `openmeteo` |
| `--api-key KEY` | Required for `openweather` | — |
| `--units UNITS` | `metric` or `imperial` | `metric` |
| `--cache-ttl MIN` | Cache TTL in minutes | `15` |
| `--no-show-city` | Hide `City, CC` prefix | (shown) |
| `--no-show-icon` | Hide weather icon | (shown) |
| `--use-nerd-font` | Use Nerd Font glyphs instead of Unicode | off |
| `--reverse-geocode` | Name a city-less location through Nominatim, from coordinates rounded to about 1 km | off |
| `-h`, `--help` | Show help | — |

### Environment variables

All optional, and lower precedence than CLI flags:

- `CHEVRON_WEATHER_LAT`, `CHEVRON_WEATHER_LON` — fixed coordinates
- `CHEVRON_WEATHER_LOCATION_CMD` — location command (same contract as `--location-cmd`)
- `CHEVRON_WEATHER_PROVIDER`, `CHEVRON_WEATHER_API_KEY`
- `CHEVRON_WEATHER_UNITS`, `CHEVRON_WEATHER_CACHE_TTL`
- `CHEVRON_WEATHER_REVERSE_GEOCODE=1` — same as `--reverse-geocode`
- `CHEVRON_WEATHER_DEBUG=1` — log errors to stderr (otherwise fully silent)

### TOML configuration

Add a `[weather]` block to `~/.config/chevron/config.toml`:

```toml
[weather]
provider = "openmeteo"
units = "imperial"
cache_ttl = 15
show_city = true
show_icon = true
use_nerd_font = true
reverse_geocode = false     # name the city through Nominatim
# api_key = "..."           # for openweather
# lat = 47.13                # optional pinned location
# lon = -122.16
# location_cmd = "my-loc"   # shell command returning "lat|lon"
```

Precedence: **CLI flag > `CHEVRON_WEATHER_*` env > `[weather]` TOML > built-in default**.

### Caching

Chevron stores rendered lines in `$XDG_CACHE_HOME/chevron/weather.json`
or `~/.cache/chevron/weather.json`. Entries distinguish the provider,
coordinates rounded to two decimal places, units, display options and
visible location labels.

The location command and IP lookup have separate caches. If the command
fails, Chevron can use IP until the next command attempt. Each failed
command, IP lookup or forecast request retries independently after 5, 10,
20, 40 and then 60 seconds. Success resets that delay. Using an offline
fallback keeps its original timestamp.

`--cache-ttl 0` forces a refresh on every invocation and still permits
offline fallback. With a one-second status interval this can run a command
and contact the network every second.

### Robustness contract

- Every HTTP call is capped at 3 seconds.
- On network failure, falls back to the previously cached value if present, else empty string.
- `chevron weather` always exits 0.
- Never writes anything to stdout other than the rendered line or an empty string.

### Opting out

The weather subcommand is feature-gated and enabled by default. To build without it (and without the HTTP dependency):

```bash
cargo build --release --no-default-features --features banner
```

## Design

The proposed cache architecture and its review findings are documented in
[Cache contracts and design review](docs/cache-design.md). The
[probe cache rollout plan](docs/cache-rollout.md) separates fixes to the current
file caches from the proposed move to daemon ownership. The daemon wire protocol,
its compatibility policy and upgrade mechanisms are in
[chevrond wire protocol](docs/protocol.md), and the architecture decisions the review
raised beyond caches are in [Architecture direction](docs/architecture.md).
Implementation is tracked in Beads epic `beads_plx-rzh`.

### Prompt benchmarks

```bash
cargo build --release --locked
python3 scripts/bench-prompt.py --json prompt-timings.json
```

The PTY benchmark measures Enter to prompt-ready in Zsh on macOS or Linux.
It reports p50, p95 and p99 for an empty directory and a large dirty
worktree, including empty Enter, a `:` command, an expired cache and multiple
shells sharing one daemon. The first-prompt scenario times shell launch
through first paint with a fresh, ready daemon and an empty Git cache.
The counts column records how many samples displayed the fixture's modified
file count. It should be zero outside a repository.
The fixture disables shell history, live repaint, and transient prompts to
isolate foreground rendering. Compare these timings alongside the function
benchmarks in `cargo bench --bench segments`.

To isolate foreground composition, build a **separate benchmark binary**.
Keep the normal release build above for startup, init and daemon timings.

```bash
RUSTFLAGS="--cfg chevron_bench" cargo build --release --locked --target-dir target/foreground
python3 scripts/bench-prompt.py --foreground target/foreground/release/chevron \
  --runs 200 --json target/foreground/quiet.json
python3 scripts/bench-prompt.py --foreground target/foreground/release/chevron \
  --runs 200 --load-workers 4 --json target/foreground/loaded.json
```

The benchmark binary substitutes a local Git snapshot for discovery and
scanning. It emits timings on a second line, so keep it off your shell's
`PATH`. The harness checks the actual Zsh prompt on cache hits and misses.
It times the first prompt of a new shell and repeated prompts after
`false` in an existing shell. `--load-workers` adds that many busy CPU
processes for the run. See the [foreground measurements](docs/cache-design.md#foreground-measurements)
for the timing boundaries, test machines and proposed budget.

### Stress and soak

```bash
cargo build --release --locked
python3 scripts/stress.py git-diff --seed 42 --steps 40
python3 scripts/stress.py git-diff --suite git --seed 42 --steps 200
python3 scripts/stress.py run --duration 120
python3 scripts/stress.py run --fuzz   # hostile names and command text
python3 scripts/stress.py watch    # from another pane, read-only; q leaves
```

The `git-diff` command runs without tmux or a shell. It compares each
first prompt reply, one-shot scan and refreshed daemon result with Git.
Use `--suite git` for file, branch, index, stash and linked-worktree changes,
concurrent edits and daemon restarts,
`--suite metadata` for warm-cache invalidation and controls, or the default
`all` for both. The seed reproduces the operation order. Timing can vary.

On a difference, the harness saves the failing sequence and tries to
shorten it in fresh repositories. It prints a `--replay` command for each
distinct failure. To check a fix, rebuild and run that command again with
the updated binary. Use `--chevron PATH` to compare another build.
Exit codes are 0 for agreement, 1 for a mismatch and 2 for a harness error.
The `metadata` suite covers two warm-cache failures in the v0.10.2 release
involving included `core.filemode` settings and Git's default XDG ignore file.
It also reproduces stale ahead and behind counts in v0.10.3 after in-place
updates to local and upstream refs.

The `run` command starts six real zsh shells in a private tmux server
against an isolated daemon, under a seeded random load of Git mutations,
directory hops, and exit statuses. Each shell writes a journal of what it
ran. The harness checks:

- the history database against the journals, including the rule that
  space-prefixed commands are never recorded;
- the daemon's Git status against `git status` whenever a repository is
  quiet;
- that each pane's tmux title names its own directory, literally;
- daemon and shell liveness and clean teardown.

With `--fuzz`, directory, repository, branch and file names and one typed
line in five are generated from tmux format syntax, zsh prompt syntax,
protocol escapes, unusual Unicode and control characters. Some names carry
a canary command that must never run.

It never touches your tmux server, daemon, or history. A failure exits 1,
prints a command that reruns the seed, and leaves an evidence bundle in
`target/stress/`. The [design](docs/stress-harness.md) covers the checks
and how each one was shown to fail on purpose.

The [TLA+ verification suite](tests/tla/README.md) checks Git caching,
daemon ownership, command history, and shell prompt behavior. The guide
shows how to run selected models and inspect TLC action coverage. Proptest
exercises the Rust cache transitions against a reference model,
and feeds the daemon protocol generated messages, damaged lines and raw bytes.

### Kani verification

[Kani](https://model-checking.github.io/kani/) checks the
[prompt wait calculation](src/daemon/state.rs) against an independent
calculation in nanoseconds. It covers every remaining budget from zero
through one second and optional scan estimates and elapsed times that fit
in a `u64` count of nanoseconds. A running scan's remaining time counts
toward admission. A second scan is budgeted only if the running scan cannot
answer. For a shared scan, Kani also checks all Rust `Duration` values
for the estimate and elapsed time against the sum of elapsed time and
the remaining budget. With no history or no safe cached counts, an
admitted scan gets the full budget. Otherwise the wait is 150% of the expected
time, rounded down to nanoseconds, with a 100 ms floor and the caller's
limit taking precedence. The [deadline model](tests/tla/PromptDeadline.tla)
checks queueing and timeout ordering separately.

Kani checks one update of the eight-scan history from every valid length
and cursor position, with arbitrary durations. It verifies that a full
window replaces its oldest sample and a change of Git directory starts
a new window. A separate proof checks every ordering of up to eight
samples, including ties, using eight distinct duration values. It counts
the samples above and at the estimated duration to verify the rank.

For [Git cache admission](src/daemon/state.rs), Kani checks every ordering
of scan start times and optional cutoffs using symbolic `u64` ticks.
A scan must start strictly after the last invalidation and match any
existing Git directory watch. A standalone scan must also start after the
last eviction and the latest Git notification for that worktree. Tracked
refreshes keep their watches through unrelated evictions. Kani checks that
rechecking a delayed notification preserves other invalidations and revokes
older cached results. A result can replace a cached scan with the same
start time, so the last completion wins a tie.

For shared scans, Kani checks the dispatch decision over three unsigned
64-bit wall timestamps and a monotonic interval in microseconds. Reuse
requires both measurements to put dispatch more than 1 ms after command
completion. This tolerates a clock step on either side of the command
provided the other interval is accurate within 1 ms. The proof assumes
a truthful shell timestamp. A separate proof checks delayed commands,
watcher invalidations, ties and metadata agreement before a shared reply.

For a snapshot matching the Git directory and HEAD, Kani checks the
standalone freshness decision and the prompt's choice of fresh counts,
fallback counts or a miss. It covers every Rust `Duration` for the snapshot
age and every ordering of scan start, working-tree edit, metadata change
and command. The proof assumes the actor records the most recent edit,
metadata change or command as the invalidation time.
The [Git cache models](tests/tla/README.md#git-cache)
and Rust tests check event sequences, including revocation during a wait.

For [daemon workers](src/daemon/lifecycle.rs), Kani checks the shared
cleanup function with an explicit join followed by drop and with drop
alone. The stop callback runs once before the single join, and an
explicit join returns the worker's result. The [shutdown model](tests/tla/README.md#worker-shutdown)
and isolated daemon tests cover progress and worker lifetimes.

For the [history spool](src/daemon/spool.rs), Kani checks the minimum
number of slots a writer must reclaim for a request and any new reservation.
It covers every capacity and every possible directory entry count held in
the writer's vector, including counts above the cap. Filesystem tests check
that cleanup stops once the request fits and that a matching end replaces
its marker even at capacity. The [spool models](tests/tla/README.md#spool-reservations)
cover competing writers, crashes, and reservation expiry.

For [command capture](src/capture.rs), Kani checks one read from every
valid byte count and truncation state, for every `u64` file limit and
`usize` chunk length on the verification target. Each read saves exactly
the prefix that fits, without overflowing the count. Filling the file
exactly leaves the truncation flag clear until another byte arrives.
A zero per-file limit saves no bytes. The [capture model](tests/tla/README.md#capture-pty-shutdown)
checks that output still reaches the terminal during shutdown.

For capture retention, Kani checks the production pruning loop on two logs
with arbitrary ages and `u64` lengths, including tied timestamps and totals
above `u64::MAX`. It checks oldest-first attempts, the one-hour grace period,
and when to stop for every combination of age and size limits. A successful
deletion and a missing file both free their recorded bytes, but only a
successful deletion counts toward the reported number removed. Other errors
leave the bytes in the budget. Filesystem tests cover timestamp boundaries,
future timestamps and file selection.

For [captured output search](src/history.rs), Kani checks every input of
up to eight bytes after ESC. The parser stays within the input and preserves
UTF-8 boundaries, even for incomplete escapes. For ESC sequences with one
or two intermediate bytes, Kani also checks that the parser consumes the
final byte and leaves the next byte untouched. A CLI test checks that
`history --grep-output` finds text across both kinds of escape.

For the [PTY input queue](src/pty.rs) shared by capture and host, Kani
checks a write and its immediate retry for every queue up to eight bytes.
Short writes leave exactly the unsent bytes in order. An interrupt retries
the same bytes. A full PTY or a zero-byte write leaves them queued until
the next poll. A broken pipe clears the queue. A nonblocking pipe test
checks that a terminal reply stays behind typed input under backpressure.

Kani also checks the
[V2 percent decoder](src/daemon/proto/v2.rs) on every one- to three-byte
UTF-8 string starting with `%`. It proves that two hexadecimal digits
decode to exactly the byte they represent and all other tokens fail.

The same CI job runs an exhaustive Rust test over all 16,843,009 byte
strings of length zero through three. It checks that escaping produces
printable non-space ASCII, expands the input by at most a factor of three,
and decodes to the original bytes. This rules out collisions within that
bound. Separate codec tests cover JSON framing and the 16 KiB limit.

With rustup installed, these commands run the same checks as CI.

```sh
cargo install --locked kani-verifier --version '=0.69.0'
cargo kani setup
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness proto::v2::proofs
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness state::proofs
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness lifecycle::proofs
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness spool::proofs
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness capture::proofs
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness history::proofs
cargo kani --lib --no-default-features --features daemon,vendored-libgit2 --harness pty::proofs
cargo test --lib --locked --no-default-features --features daemon,vendored-libgit2 \
  -- --ignored --exact daemon::proto::v2::tests::path_bytes_round_trip_exhaustively
```
