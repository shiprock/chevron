# Agent Instructions

This is the **chevron** repository. This project uses **bd** (beads) for issue tracking. Run `bd onboard` to get started.

## Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --status in_progress  # Claim work
bd close <id>         # Complete work
bd dolt push          # Sync Beads to its remote
```

## Conventional Commits

Use `type(scope): subject` or `type: subject` for new commits. Use `fix` for
bug fixes, `feat` for features, and types such as `docs`, `test`, `refactor`,
`perf`, or `chore` as appropriate. Start the subject with an imperative verb
and keep it concise. See the [Conventional Commits specification](https://www.conventionalcommits.org/en/v1.0.0/).

- `fix(history): reserve spool space for matching command ends`
- `test(git): cover late refreshes after cache eviction`

For changes that need context, leave a blank line after the subject and use
the body to explain why the change was needed and any behavior callers should
know about. Mark breaking changes with `!` before the colon or a
`BREAKING CHANGE:` footer. Reference the Beads issue when one exists.

## Branches

- `master` is the only trunk, since September 2026: work lands there,
  tags are cut from it, and CI runs on every push to it. There is no
  `unstable` any more; it was deleted once master took its place.
- The author's dotfiles flake tracks `github:shiprock/chevron/master`,
  so pushing master (plus `nix flake update chevron` and a switch in
  ~/src/dotfiles) updates the day-to-day build.
- The author is the only committer: changes can go to master directly,
  and CI checks the push as it would a pull request.

## Build & Run

```bash
cargo build --release        # optimized build
cargo run -- prompt 20 0 0 0  # run a subcommand during dev
cargo test                    # unit + CLI + PTY integration tests
cargo clippy --all-targets -- -D warnings   # lint (pedantic enabled in Cargo.toml)
cargo fmt                     # required; pre-commit hook rejects unformatted code
nix build                     # Nix build (outputs to ./result)
```

Git hooks (lefthook): pre-commit runs `cargo fmt --check` + clippy; pre-push
runs `cargo test` five times (flake detection) plus `nix build` and takes
1-3 minutes. CI mirrors this on a macOS/Linux matrix plus `cargo audit`.

## Architecture

chevron is a single-binary CLI (~15k lines) rendering powerline-styled prompt
segments, shell integration, and tmux window titles.

Subcommands (dispatched in `src/main.rs`): `path`, `git`, `nix-shell`, `aws`,
`prompt` (full composed prompt + tmux title line), `tmux-title`, `init
<zsh|bash|fish>`, `status`, `health`, `weather`, `banner`, `daemon
<serve|start|stop|status>`, `version`.

Modules:

- `src/segments/` — individual segments plus `prompt.rs` which composes them.
- `src/shell.rs` — the embedded shell init scripts emitted by `chevron init`
  (zsh/bash/fish). The zsh script carries the transient-prompt machinery and
  is the most subtle code in the repo; see below before touching it.
- `src/daemon/` — chevrond: TTL-cached `RepoStatus` served over a Unix
  socket, auto-spawned when nothing answers on the socket, FS-watch
  invalidation (`daemon` feature; `CHEVRON_NO_DAEMON=1` opts out).
  Retires itself when idle with no subscribers
  (`CHEVRON_DAEMON_IDLE_TIMEOUT_MS`, default 30 min) and shuts down
  cleanly on SIGTERM/SIGINT. Two directories (`src/daemon/paths.rs`):
  the runtime directory (socket, lock, pidfile) and the state directory
  (`commands.db`, `outputs/`, `spool/`); see "Daemon lifecycle" below.
  Lifecycle events that miss the publish budget spool to
  `$state_dir/spool/` and drain at daemon startup and on watchdog ticks
  (`src/daemon/spool.rs`), so command history has no holes across
  daemon outages or load spikes.
- `src/health/`, `src/weather/`, `src/banner/`, `src/sysinfo.rs` — auxiliary
  subcommands behind cargo features (`banner`, `weather`).
- `src/config.rs` — TOML config from `~/.config/chevron/config.toml`
  (`[segments]` toggles, `[segment.<name>]` blocks, `[weather]`).
- `src/color.rs` — ANSI 256-color helpers and per-shell escape wrapping
  (`CHEVRON_SHELL` selects `%{...%}` for zsh, `\[...\]` for bash), and
  the output boundary: `printable_styled` / `printable` spell out every
  control character (C0, DEL, C1) except chevron's own SGR sequences.
  Everything a segment interpolates is somebody else's text (directory
  and branch names, version files, command output), so every line that
  leaves the program goes through one of them (`segments/prompt.rs`,
  the single-segment subcommands in `main.rs`, `chevron history`).

Key design choices: git status via the `git2` crate (libgit2 bindings), never
a `git` subprocess, for prompt latency; powerline arrow U+E0B0 separates
segments; `tmux-title` emits tmux color codes (`#[fg=colourXX]`).

No path chevron reads or writes is ever relative to the working directory:
a directory named by an environment variable counts only when it is
absolute (`config::env_dir`, `daemon::paths`). An empty `XDG_CONFIG_HOME`
used to make the directory the shell stood in supply `config.toml`, and
with it a `custom_command` to run.

## Daemon lifecycle (src/daemon/lifecycle.rs, paths.rs)

Each of these was a live failure (thirteen daemons that could not be
stopped, history reset every few days) and is pinned by a test in
`tests/cli.rs` that was verified to fail against the old code:

- The runtime directory is not a safe place for anything that matters.
  macOS deletes regular files in `/tmp` that went untouched for three
  days (the lock file and pidfile qualified; the socket did not), systemd
  removes `$XDG_RUNTIME_DIR` at the last logout. History, captured
  output and the spool live in the state directory: `CHEVRON_STATE_DIR`,
  else an explicit `CHEVRON_SOCKET_DIR` (so tests that isolate
  themselves with it never write real state), else
  `$XDG_STATE_HOME/chevron`, else `~/.local/state/chevron`. A database
  found in the runtime directory is copied once (`VACUUM INTO`,
  integrity-checked, renamed into place; the original stays).
- The daemon renews its claim on every watchdog tick: it touches the lock
  and pidfile, takes the lock again if the path names a new inode, and
  steps down when the socket path no longer names its own socket.
- Nothing the daemon does to itself goes through the socket PATH. A
  displaced daemon that woke its accept loop by connecting to the path
  woke its successor instead and could never exit; the loop now polls a
  self-pipe. Exit cleanup removes the socket and pidfile only while they
  are still this daemon's.
- A client spawns a daemon only when `connect()` fails
  (`client::Query::NoDaemon`), never because a live daemon had no answer
  (a prompt outside any repository).
- A lifecycle event is acknowledged only if it is queued ahead of
  `Shutdown` (`state::Intake`); anything later gets `ERR` and the client
  spools it. Acknowledged-then-dropped events are holes nothing replays.
- The daemon detaches from whatever spawned it (cwd `/`, inherited
  descriptors closed), and `chevron subscribe` exits when its shell is
  gone (it checks its parent on every line; the daemon PINGs).

## zsh transient prompt (src/shell.rs)

On accept-line the prompt collapses to a neutral `❯ `; preexec saves the
cursor row via a DSR query (`ESC[6n` -> `ESC[row;colR`); precmd queries again
and rewrites the collapsed line in exit-status color via absolute positioning.
Env knobs: `CHEVRON_TRANSIENT`, `CHEVRON_OSC133`, `CHEVRON_ASYNC`,
`CHEVRON_TRANSIENT_DURATION_MS`.

Hard-won invariants, each backed by a regression test that was verified to
fail against the buggy version (do not relax these without re-running that
verification):

- Never query while input is pending (`zselect` probe): `read -d 'R'`
  otherwise swallows typed-ahead commands and a typed `R` truncates the
  exchange.
- Never leave a response in the tty queue: drain trailing duplicates after
  every successful read; on timeout, flag the in-flight response and sweep it
  in precmd. Stale responses reaching ZLE self-insert their tails as literal
  text (`1R`) when they arrive split across KEYTIMEOUT — only reproducible on
  slow machines.
- Erase the full wrapped span (`${(m)#...}` display cells / `COLUMNS`), not
  just one row; skip the rewrite entirely for multi-line (PS2) input, on any
  geometry change between preexec and precmd (resize), and when output
  scrolled the saved row away.
- Parse the response from the LAST CSI in the buffer, validate the row is
  numeric, and re-inject only printable typeahead via `print -z` (never ESC
  sequences or control bytes).
- Async fast path (`CHEVRON_ASYNC=1`): background refreshes carry a
  generation stamp; callbacks from superseded cycles discard their result.
- Never hang error suppression on a bare `exec`: every redirection on an
  `exec` is permanent, so `exec {fd}< /dev/tty 2>/dev/null` pointed the
  whole shell's stderr at /dev/null from the first prompt cycle — error
  messages vanished and ncurses `reset`/`tset` (which reach the terminal
  via fd 2) exited 1 silently. Scope it instead:
  `{ exec {fd}< /dev/tty } 2>/dev/null`.
- Flip raw mode BEFORE the pending-input probe: select on a canonical
  tty reports readability only at line boundaries, so a cooked probe is
  blind to partial-line input (paste leftovers after `read -rs`) and
  the query races it. A CSI-less read buffer is typeahead truncated at
  a typed `R` — re-inject it, never eat it, and absorb the plain tail
  still queued behind the `R` (inside the same raw window) so the burst
  re-injects as ONE ordered line: split across the buffer stack and the
  tty queue, a typed `echo BRAVO` came back as `AVO` — which EXECUTED
  as its own command — plus a parked `echo BR`. precmd's rewrite query
  must linger (drain in its own raw window) on timeout: unlike
  preexec's query there is no sweep behind it, and an unabsorbed
  straggler kernel-echoes at the cursor as literal `^[[68;1R`.
- Every tty dance (raw flip through restore) sits in a `{ try } always
  { restore }` block: ^C during the exchange or sweep unwinds the hook
  chain mid-function, and without the always-list the stty restore is
  skipped — terminal left raw with echo off, which the next exchange's
  `stty -g` save then makes permanent.
- Rewrite only after a real collapse: alternate accept widgets
  (accept-and-hold, custom widgets calling `.accept-line`) bypass the
  override, leaving the FULL prompt on screen — a rewrite sized for
  `❯ cmd` erases the wrong span over it. The row save is gated on a
  flag the accept-line override sets.
- Skip the rewrite when the transient's width is an exact multiple of
  COLUMNS: the cursor ends in auto-margin pending-wrap, from which
  emulators disagree on how the next newline advances (ble.sh's "xenl"
  trap) — the saved row may be off by one (duplicated-chevron glitch).
- Skip the rewrite when the command contains zero-width characters and
  COMBINING_CHARS is unset: ZLE then paints them as visible `<xxxx>`
  widgets (U+0301 costs six cells, not zero), so the painted span no
  longer matches the `${(m)#}` cell math and the erase eats rows it
  never painted. With the option set (the macOS default) the terminal
  composes them and the rewrite proceeds.
- Never `zle reset-prompt` from the async callback during a PS2
  continuation — it repaints PS2 re-expanded mid-handler, so `%_`
  picks up the callback's own parser stack and the user's `quote>`
  visibly mutates into `quote then cmdand>` (pure guards the same
  hazard). And `$CONTEXT` alone CANNOT stand guard: ZLE maps its
  widget specials (CONTEXT, PREBUFFER) only inside widgets, so in a
  `zle -F` fd handler CONTEXT expands empty and `!= cont` always
  passes. Capture `${(%):-%_}` as the callback's FIRST statement
  (bare stack = interactive state only), gate on CONTEXT-or-captured-%_,
  and execute the surviving `reset-prompt` as a plain top-level
  statement so flavors the probe can't see (backslash-newline opens
  no construct) still repaint with correct text.
- fish: collapse only when the line will execute — gate Enter on
  `commandline --is-valid` / empty buffer and skip when
  `--paging-mode` is active (Enter selects a completion); clear the
  armed flag on `fish_cancel`. Ported from starship/oh-my-posh.
- Rendered prompt text never goes into PROMPT/PS1 directly when the
  shell substitutes prompts (zsh `PROMPT_SUBST`, bash `promptvars`):
  a directory or branch named `$(...)` would execute on every draw.
  The prompt holds a reference to a variable carrying the text
  (`_chevron_make_prompt`, `_chevron_bash_body`); substitution results
  are not substituted again.
- zsh: `$!` is NOT set by `exec {fd}< <(...)` — it still names the
  user's last background job, which the live-subscriber teardown then
  killed on the next `cd`. The substitution prints its own pid
  (`$sysparams[pid]`) and `exec`s the subscriber.
- zsh: every hook starts with `setopt localoptions unset
  nowarncreateglobal`. The hooks read state that is legitimately unset
  between cycles and keep it in globals assigned inside functions; under
  the user's `nounset` precmd aborted before rendering, under
  `warn_create_global` it warned per variable per prompt.
- zsh: chain to the previous accept-line through a widget of our own
  (`_chevron_orig_accept_line`), bound once. `widgets[accept-line]`
  names a FUNCTION and `zle <name>` runs a WIDGET: chaining by the
  function's name printed "No such widget" on every Enter under any
  plugin that wraps accept-line, and when the script was sourced twice.
- bash: the whole script must PARSE under bash 3.2 (macOS `/bin/bash`);
  one construct from a later bash aborts the eval and leaves no prompt.
  `src/shell/live_regression_tests.rs` runs each test under every bash
  it finds (`bashes()`).
- bash: where PS0 cannot arm preexec (bash before 4.4; `promptvars`
  off), `_chevron_late_arm` does, as the LAST statement of
  `PROMPT_COMMAND` — armed earlier, the hooks after ours took the arm.
  That path cannot emit OSC 133 C or see a line that is only a subshell.
  A line that ran no DEBUG-visible command (subshell, function
  definition) is recorded from the prompt hook, start and end together.
- bash: a saved line is identified by its history number, captured
  with `\!` while PS1 expands; an unsaved one is compared against
  `$BASH_COMMAND` after expanding aliases the way bash did. Durations
  need `EPOCHREALTIME` (bash 5); the clock is read last, after the
  publish has forked.
- fish: read `$status` in the first statement of the prompt function
  (every statement resets it), and print no OSC 133 markers where fish
  prints its own (`status test-feature mark-prompt`, fish 4.0).
- bash: the DEBUG trap fires for every simple command, so preexec is
  gated on a one-shot flag armed from PS0 (expanded once per accepted
  line, in the current shell). The trap must not write to stdout (it
  inherits a compound command's redirections — OSC 133 C lives in PS0),
  must hand `$_` back (`_chevron_preexec "$_"` ... `: "$1"`), and is
  installed as the script's last statement. Command text comes from
  `history 1`, not `$BASH_COMMAND` (first simple command only, leading
  space lost — the ignorespace opt-out could never match).

## Testing

- Unit tests live inline; `tests/cli.rs` is `assert_cmd`-based CLI coverage.
- No test may reach the developer's own daemon or state: `cmd()` in
  `tests/cli.rs` sets `CHEVRON_NO_DAEMON=1` and a socket directory that
  does not exist, `DaemonGuard::cmd()` opts back in against its own
  temporary daemon, and `status_for_cwd` is compiled without its daemon
  path under `cfg(test)`. Before this, prompt tests queried the real
  `/tmp/chevrond-$UID` and spawned test binaries into it as daemons.
- `chevron capture`: a child whose stdin is not a terminal inherits it
  (nothing is pumped through the PTY, whose line discipline echoed and
  interpreted it), and the PTY descriptors are close-on-exec — a child
  holding the master of its own terminal never sees it hang up.
- `capture` and `host` never make a blocking write towards the child's
  PTY: the master is non-blocking and input that does not fit waits in
  `pty::PendingInput` (flushed on `POLLOUT`, the terminal left unread
  meanwhile). A blocking write of a paste larger than the PTY's input
  queue deadlocked wrapper and child, the terminal left raw. Test it
  with line-terminated input: the line discipline drops an unterminated
  overflow instead of making the writer wait.
- `tests/shell_pty.rs` is the PTY harness: it spawns a real interactive zsh
  in a pseudo-terminal with a hermetic `$HOME` and plays the terminal's role
  — a vt100 screen model interprets all output, and a responder answers DSR
  queries per a configurable mode (`Dsr::Immediate/Delayed/Silent/Fragmented/
  FocusNoise/DoubleResponse/AlternateDelayed/Static/MouseNoise`;
  `Render::Sync/SyncDelayed/Async/AsyncDelayed` controls `CHEVRON_ASYNC`
  and an optional render-latency wrapper). Assertions run
  against the rendered grid (rows containing `❯`, glyph counts, cell colors);
  failures dump the numbered screen plus an ESC-escaped raw byte tail.
- The harness requires `zsh` on PATH and skips loudly when absent (the nix
  sandbox has no zsh, which keeps `nix build` green).
- Adding a regression test for a shell.rs fix? Verify it bites:
  `git stash push src/shell.rs && cargo test --test shell_pty <name>; git stash pop`
  — it must fail pre-fix.
- Timing-sensitive PTY tests: prefer `wait_for(predicate)` over fixed sleeps.
  CI's loaded macOS runners reproduce scheduling races a fast local machine
  cannot (that is how the KEYTIMEOUT self-insert leak was found); treat
  shell_pty failures in CI as signal, not flakes, and read the screen dump in
  the panic message.

## Known gaps

- The PTY harness covers zsh only. The bash hooks have executable
  regressions in `src/shell/live_regression_tests.rs` (a real `bash -i`
  fed on stdin, stub `chevron` logging its argv), but nothing renders
  bash under readline in a PTY. fish (Enter-binding transient, duration
  tag) is untested end-to-end: no fish in the test environments, so its
  fixes are pinned by string assertions and were verified by hand.
- tmux titles: directory, repo and branch names are interpolated next to
  the intentional `#[fg=...]` markup without `#` escaping, and both
  `rename-window` and the status line re-expand the result. A name
  containing `#[...]` or `#{...}` restyles or corrupts the title (no
  command execution observed on tmux 3.8). Escaping needs a different
  number of `#` layers per consumer.
- bash: an existing DEBUG trap is replaced, not chained.
- The *default* PTY suite sets `CHEVRON_NO_DAEMON=1` outside a git repo. The
  daemon path, git segment, and live prompt now have a separate `#[ignore]`d,
  daemon-backed e2e suite (`LiveFixture` in `tests/shell_pty.rs`): an
  in-process chevrond in a real repo, events injected via `state_tx`, redraws
  asserted against the grid. Run with `cargo test --test shell_pty --
  --ignored`; wiring it into CI and dropping the `#[ignore]` is the live-prompt
  graduation gate (chevron-ffu).
- A preexec DSR response that arrives after the 300 ms budget while an
  interactive `read` builtin owns the terminal is consumed as that
  read's input (a pasted secret gets the response prepended). Chevron
  cannot claw it back once the query is out; only skipping the preexec
  query entirely would close this, at the cost of the transient
  rewrite.

<!-- BEGIN BEADS INTEGRATION -->
## Issue Tracking with bd (beads)

**IMPORTANT**: This project uses **bd (beads)** for ALL issue tracking. Do NOT use markdown TODOs, task lists, or other tracking methods.

### Why bd?

- Dependency-aware: Track blockers and relationships between issues
- Git-friendly: Dolt-powered version control with native sync
- Agent-optimized: JSON output, ready work detection, discovered-from links
- Prevents duplicate tracking systems and confusion

### Quick Start

**Check for ready work:**

```bash
bd ready --json
```

**Create new issues:**

```bash
bd create "Issue title" --description="Detailed context" -t bug|feature|task -p 0-4 --json
bd create "Issue title" --description="What this issue is about" -p 1 --deps discovered-from:bd-123 --json
```

**Claim and update:**

```bash
bd update <id> --claim --json
bd update bd-42 --priority 1 --json
```

**Complete work:**

```bash
bd close bd-42 --reason "Completed" --json
```

### Issue Types

- `bug` - Something broken
- `feature` - New functionality
- `task` - Work item (tests, docs, refactoring)
- `epic` - Large feature with subtasks
- `chore` - Maintenance (dependencies, tooling)

### Priorities

- `0` - Critical (security, data loss, broken builds)
- `1` - High (major features, important bugs)
- `2` - Medium (default, nice-to-have)
- `3` - Low (polish, optimization)
- `4` - Backlog (future ideas)

### Workflow for AI Agents

1. **Check ready work**: `bd ready` shows unblocked issues
2. **Claim your task atomically**: `bd update <id> --claim`
3. **Work on it**: Implement, test, document
4. **Discover new work?** Create linked issue:
   - `bd create "Found bug" --description="Details about what was found" -p 1 --deps discovered-from:<parent-id>`
5. **Complete**: `bd close <id> --reason "Done"`

### Auto-Sync

bd automatically syncs via Dolt:

- Each write auto-commits to Dolt history
- Use `bd dolt push`/`bd dolt pull` for remote sync
- No manual export/import needed!

### Important Rules

- ✅ Use bd for ALL task tracking
- ✅ Always use `--json` flag for programmatic use
- ✅ Link discovered work with `discovered-from` dependencies
- ✅ Check `bd ready` before asking "what should I work on?"
- ❌ Do NOT create markdown TODO lists
- ❌ Do NOT use external issue trackers
- ❌ Do NOT duplicate tracking systems

For more details, see README.md and docs/QUICKSTART.md.

## Landing the Plane (Session Completion)

**When ending a work session**, you MUST complete ALL steps below. Work is NOT complete until `git push` succeeds.

**MANDATORY WORKFLOW:**

1. **File issues for remaining work** - Create issues for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **PUSH TO REMOTE** - This is MANDATORY:
   ```bash
   git pull --rebase
   bd dolt push
   git push
   git status  # MUST show "up to date with origin"
   ```
5. **Clean up** - Clear stashes, prune remote branches
6. **Verify** - All changes committed AND pushed
7. **Hand off** - Provide context for next session

**CRITICAL RULES:**
- Work is NOT complete until `git push` succeeds
- NEVER stop before pushing - that leaves work stranded locally
- NEVER say "ready to push when you are" - YOU must push
- If push fails, resolve and retry until it succeeds

<!-- END BEADS INTEGRATION -->
