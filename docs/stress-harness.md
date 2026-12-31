# Stress and soak harness: design

Status: Phase 0 done, and Phase 1 and fuzz mode implemented in
`scripts/stress.py` (2026-12-11). Sections 1 to 8 describe them as built,
with what the spike and the first runs changed. Phases 2 to 5 remain
proposals.

## Summary

`scripts/stress.py`, one stdlib-Python script, drives several real zsh
shells in a private tmux server against one isolated chevrond under a
seeded random workload. It passes or fails on a small set of invariants
and leaves an evidence bundle on failure. The developer runs it in one
tmux pane, which shows a live status display, and can attach a read-only
viewer to the wall of shells from a second pane.

The first increment does no screen scraping. Shells report what they
executed through three harness hooks that append to a journal file. The
harness compares that journal with `commands.db`, with the daemon's own
socket replies, and with `git status`. Screen checks, live-refresh checks,
chaos and soak trends come in later increments.

### What the design rests on

| Assumption | Status |
|---|---|
| A later zsh `precmd` hook still sees the command's `$?` after an earlier hook ran substitutions, external commands and a subshell | Verified by experiment (zsh 5.9 in a PTY); preflight re-checks it on every run |
| `preexec` receives the typed line exactly, leading space included; an empty Enter runs `precmd` without `preexec` | Verified by experiment; preflight re-checks it |
| `zle-line-init` fires once per prompt, is not re-fired by `zle reset-prompt`, and reports `CONTEXT=cont` on a continuation line | Verified by experiment |
| Chevron's zsh init wraps `accept-line` and defines no `zle-line-init`, so the harness widget replaces nothing | Verified in source (`src/shell.rs:711-714`) |
| Chevron's scanner agrees with `git status --porcelain=v2 --show-stash` under the mapping in section 5, including a conflicted file with a kept stash | Verified by experiment for two states; the calibration step covers the whole vocabulary |
| A private tmux server hosts Chevron's zsh integration with an isolated, auto-spawned daemon: prompt with Git counts, a `commands` row, transient collapse, window rename confined to the private server | Verified by experiment (`tmux -L`, `zsh -f`) |
| tmux mechanics: `-S` taking precedence over `TMUX`, read-only attach, manual window sizing, `capture-pane -e`, `remain-on-exit`, user options in formats | Verified in the Phase 0 spike (tmux 3.8), with three corrections in section 3, rule 1. `pipe-pane` is left to Phase 3 |
| `ps -Eww` shows the environment of a cargo-built chevron | Verified in Phase 0 for the cargo-built daemon and for zsh |
| A Python client can speak the socket protocol and read the live WAL database read-only | Precedent: `scripts/bench-prompt.py:97-111` speaks `HELLO`, and the feasibility probe read the database from Python |
| All of the above on Linux | Unverified; later CI phase |

## Seeded Git differential checks

`python3 scripts/stress.py git-diff --seed 42 --steps 40` tests each
transition. The quiet-window probe above waits a cache lifetime before
judging a reply. By then a bad cache hit immediately after an external
metadata change can have disappeared.

### Plan and isolation

Use a private daemon and Git repositories in a short-lived directory.
Give them their own HOME, XDG directories, socket, state, Git configuration
and commit identity. No shell, tmux, network remote or developer worktree
participates. Run Git with argument arrays. A replay can name only built-in
operations, never arbitrary commands, paths or a binary.

Shuffle complete rounds of a fixed operation list using a local random
generator. A seed determines the sequence, not thread scheduling. Make
each operation valid even if the reducer deletes earlier steps. The
`git` suite changes files, index, commits, branches, upstream and stash in
a repository and a linked worktree. The `concurrent` step edits both trees
in parallel and joins both writers before querying both prompts concurrently.
The `restart` step replaces the private daemon, waits for its greeting and
queries both trees concurrently. Both steps compare each worktree with Git.
The `metadata` suite changes effective
Git settings outside a warm repository, including an included file-mode
setting and the default XDG ignore file. Exercise the corresponding
direct configuration and explicit excludes paths as controls. The default
`all` interleaves the two suites. Keep the metadata fixtures independent
of the random working-tree edits.

For in-place ref updates, use two commits with identical trees in a separate
repository and linked worktree. Overwrite the current branch or its upstream
with the other commit ID. Neither ref names nor directory entries change.
The ahead and behind counts distinguish a stale answer from the current one.
Use `--suite metadata --seed 42 --steps 8` to exercise all four ref cases
alongside the configuration checks.

### Observation order

1. For an external metadata edit, warm the cache first. Change exactly one
   setting and immediately send `PROMPT_STATUS_WAIT` with the default
   300 ms wait and `after_cmd=0`. For ordinary Git operations send
   `after_cmd=1`. A working-tree edit by another process can legitimately
   reuse a recent snapshot, so do not impose the metadata rule on it.
2. Read Git porcelain v2 with optional locks and rename detection disabled,
   branch and stash enabled. Compare branch and all seven counters. A rename
   is a deletion and an addition. Use the actual Git directory of each
   linked worktree for the independent one-shot Chevron scan.
3. Compare every count-bearing first answer, even if the next scan agrees.
   A branch-only or pending response has no counts to compare. Require a
   full post-command answer within a bounded retry window. Distinguish a
   scan discrepancy from an incorrect cache hit and a missing refresh.
   Keep both the raw responses and Git's output for diagnosis.

### Reproduction

Keep the first failing prefix per operation, observation and differing
fields. Try removing contiguous chunks, replaying each candidate in a
fresh fixture. Accept a deletion only if the same failure recurs at the
last step. Limit the number of trials and retain the original evidence
even if a timing-sensitive failure does not recur. The result is a reduced
witness, with no guarantee of global minimality. Store the exact operations,
seed, versions and observations under `target/stress/` and print a
`git-diff --replay` command. Replay the recorded steps without regenerating
them. Exit 0 for agreement, 1 for a discrepancy and 2 for a harness fault.

Validate the harness against v0.10.2. The two external configuration cases
should expose the known stale counts. The direct controls and a clean
Git-only run should agree. Replay both reduced traces against the same
binary and, once fixed, use them as regression cases.

## 1. Goals and non-goals

### Goals

- Run the real system end to end under sustained concurrent load: a real
  daemon process, real file watcher, real sockets, and several real zsh
  shells in a real terminal. The TLA+ models leave "Git's filesystem
  reads, the watcher, and the socket and thread scheduling" to
  integration tests (`tests/tla/README.md:47-49`).
- Fill the gap the existing suites leave. Most daemon-backed PTY tests
  inject events into an in-process actor without a watcher, for
  determinism (`tests/shell_pty.rs:3944-3950`). Only two ignored tests use
  a real watcher, each with one shell (`tests/shell_pty.rs:4210-4213`,
  `:4434`).
- Be a test: exit 0 on pass, 1 on a violated invariant, 2 when the harness
  or environment is at fault.
- Be watchable from the developer's own tmux session without touching
  their tmux server, daemon or history.
- Leave enough evidence on failure to write a deterministic regression
  test in the existing suites, as `AGENTS.md:48-50` expects.

### Non-goals

- Not a benchmark. `scripts/bench-prompt.py` measures latency, with
  history, live repaint and transient prompts switched off (`:153-155`).
  The harness reports latencies but never gates on them.
- Not a replacement for the TLA+ models, the proptest model, the unit
  tests or the PTY suite.
- No fish, no power-loss simulation, no multi-user attacks, no protocol
  fuzzing, and no weather, health or banner segments.
- No exact replay of thread interleavings. A seed reproduces the workload
  plan, not the schedule.
- No change to Chevron itself.

## 2. Architecture

### Components

```
developer pane A:  stress.py run         driver: one process, one thread, owns the display
   |- chevron daemon serve               child, own session, stderr -> run dir
   |- cleanup guard                      child, own session, blocked on driver.lock
   `- tmux -S <root>/t                   private server, default config, N tiled panes
        `- pane k: zsh -i                ZDOTDIR=<root>/home: Chevron init + 3 journal hooks
developer pane B (optional):  stress.py watch  ->  read-only client of <root>/t
```

- **Driver.** A single-threaded loop of about 20 ms. It tails the
  journals, advances one small state machine per shell, sends due
  keystrokes, and once a second probes the daemon, samples pane liveness
  and the spool, and redraws the display. One thread keeps the harness's
  own ordering deterministic.
- **Private tmux server.** tmux is both the thing to watch and the
  terminal emulator: it answers cursor-position queries, reflows on
  resize and keeps scrollback. It is also the only way to exercise
  Chevron's tmux title path, which runs `tmux set-option` and
  `rename-window` on every prompt when `$TMUX` is set
  (`src/shell.rs:538-544`, `:603-609`).
- **Daemon, started by the harness.** An auto-spawned daemon has stdin,
  stdout and stderr on `/dev/null`. The optional [V2 service log](../README.md#daemon-request-logs)
  contains request metadata only. Starting
  `chevron daemon serve` as a child captures stderr and the exit status,
  as `scripts/bench-prompt.py:172-186` already does.
- **Journal hooks.** Three functions registered after
  `eval "$(chevron init zsh)"`. Each appends one line to
  `<root>/journal/<pane>.log`:
  - start (`preexec`): time, `$PWD`, typed line;
  - end (`precmd`): time, `$?`, `$PWD`;
  - ready (`zle-line-init`): time, `$CONTEXT`.

  A boot line records the pid, `$TMUX`, the resolved chevron path and the
  session id. The hooks print nothing to the terminal.
- **Probe client.** An independent client checks the `HELLO 2` response
  before sending a [JSON Lines](protocol.md) `PROMPT` or `VERSION` request.
  A temporary `unavailable` prompt reply counts as pending. The convergence
  check still requires fresh counts within its deadline.
- **Truth sources.** The journal says what the shells ran.
  `git --no-optional-locks status --porcelain=v2 --branch --no-renames --show-stash`
  says what the repos contain.
  - `--no-optional-locks` matters because a plain `git status` may
    rewrite the index, and gitdir writes are what the daemon's watcher
    reacts to (`src/daemon/state.rs:65-79`).
  - `--show-stash` matters because the daemon reports a stash count
    (`src/daemon/proto.rs:385`), and porcelain v2 prints no stash line
    without it.

"Ready" comes from `zle-line-init`, not the screen. `capture-pane` strips
OSC marks, and keys sent before the line editor is active are echoed by
the kernel as stray text. The ready line means the editor is reading.

Each typed line is `: s<shell>-<seq>; <body>`. The no-op prefix makes
every command line unique, so database rows join on exact `cmd` text.
Chevron publishes exactly `"$1"` and `"$PWD"` (`src/shell.rs:88-89`),
which is what the start hook records.

Sketch of the rc files. It is untested as a whole, but the hook
semantics it relies on are the verified ones above.

```zsh
# <root>/home/.zshenv
setopt no_global_rcs
# <root>/home/.zshrc
[[ $TMUX == "<root>/t,"* && $CHEVRON_SOCKET_DIR == "<root>/rt" && $HOME == "<root>/home" ]] || exit 97
path=("<root>/bin" $path)
[[ ${commands[chevron]} == "<root>/bin/chevron" ]] || exit 98
zmodload zsh/datetime; J="<root>/journal/${TMUX_PANE#%}.log"
eval "$(chevron init zsh)"
_st_pre()  { print -r -- "S"$'\t'"$EPOCHREALTIME"$'\t'"$PWD"$'\t'"${(q)1}" >> $J }
_st_post() { print -r -- "E"$'\t'"$EPOCHREALTIME"$'\t'"$?"$'\t'"$PWD" >> $J }
_st_init() { print -r -- "R"$'\t'"$EPOCHREALTIME"$'\t'"$CONTEXT" >> $J }
add-zsh-hook preexec _st_pre; add-zsh-hook precmd _st_post; zle -N zle-line-init _st_init
print -r -- "B"$'\t'"$$"$'\t'"$TMUX"$'\t'"${commands[chevron]}"$'\t'"$_chevron_session_id" >> $J
```

### Language and tooling

**Recommended: stdlib Python, one file.**

- The precedent is `scripts/bench-prompt.py`. It uses only the standard
  library, builds its environment from scratch (`:144-161`), and uses a
  `/tmp` root for short socket paths (`:221`).
- The work is process orchestration and text comparison. `subprocess`,
  `socket`, `sqlite3`, `random`, `fcntl`, `signal` and `json` cover it with
  no new dependency.
- A soak that runs for minutes or hours with a live display does not
  belong under `cargo test`, and must not lengthen the pre-push five-run
  loop.

**Rejected: a Rust test binary.**

- It would decode replies with the daemon's own decoder, so a wire-format
  regression would pass unnoticed. An independent client checks the
  documented boundary.
- The repo bans raw `Command::spawn` and several libc calls through
  Clippy (`clippy.toml`), which makes process-heavy harness code awkward.
- Compile time buys nothing for a tool that mostly runs `tmux` and `git`.

**Rejected: shell.** A smoke test in shell is feasible, as the
feasibility probe showed. But shell has no sockets, no SQLite without
forking, no seeded random generator, and fragile cleanup.

### Where it lives and the CLI

- New file: `scripts/stress.py`.
- A short "Stress and soak" subsection in `README.md` beside "Prompt
  benchmarks", and one line in the verification list of `AGENTS.md`.
- Failure bundles go to `target/stress/<run-id>/`, which the `/target`
  entry in `.gitignore` already covers.

```
python3 scripts/stress.py run     [--duration 120] [--shells 6] [--repos 6] [--seed N] [--fuzz]
                                  [--chevron target/release/chevron] [--size 200x50]
                                  [--hold | --no-hold] [--keep] [--artifacts DIR]
python3 scripts/stress.py watch     # read-only viewer for the newest live run
python3 scripts/stress.py cleanup [RUN_DIR ...]  # default: every run whose driver is gone
python3 scripts/stress.py selftest  # checker functions on synthetic inputs, no tmux
```

`run` does not build. It fails if the binary is missing, and warns when
the binary's build id differs from `git rev-parse --short=12 HEAD`.
`chevron version` prints the commit prefix, as in
`chevron 0.7.0 (6fe9e3cbceef)`. The build id is not enough to tell two
builds apart: `build.rs` reruns only when HEAD moves, so an edit made
after its last run leaves the id, and any `-dirty` suffix, unchanged. The
harness therefore also records the binary's SHA-256.

### Starting and watching

1. `cargo build --release --locked`
2. In any pane: `python3 scripts/stress.py run`. The pane shows the
   display from section 6.
3. In another pane or window: `python3 scripts/stress.py watch`. This
   execs `tmux -S <root>/t attach -r` with `TMUX` and `TMUX_PANE` removed,
   so it is a client of the private server drawn inside the developer's
   pane.
   - Per tmux(1), `-r` is "an alias for `-f read-only,ignore-size`".
   - For a read-only client, "only keys bound to the detach-client or
     switch-client commands have any effect".
   - The private server binds `q` to `detach-client` in the root table.

The harness never sends a command to the developer's tmux server, and it
does not open the viewer pane itself.

## 3. Isolation and cleanup

### Hazards

- **Inherited `TMUX`.** The harness is normally started from inside the
  developer's tmux, so its environment carries a `TMUX` that points at the
  developer's server. A shell that inherited it would have Chevron's
  hooks rename the developer's windows (`src/shell.rs:538-544`).
- **`PATH` reset by `/etc/zshenv`.** zsh always reads `/etc/zshenv`. On
  nix-darwin, when rc files are enabled, it sources the system
  `set-environment`, which replaces `PATH` with the system profile
  directories. An installed chevron, for example in `~/.local/bin` or a
  Nix profile, then shadows the binary under test.
  - The PTY suite handles this by setting `path` in `.zshrc`
    (`tests/shell_pty.rs:383-415`).
  - `zsh -f` skips the reset, but the harness uses rc files, so it must
    re-set `path` and verify it.
- **Leftover tmux sockets.** `tmux kill-server` can leave its socket file
  behind, and the default socket directory accumulates stale sockets. The
  harness keeps its socket inside the run root.

### Rules

1. **One tmux wrapper.** It is the only code that execs tmux. It always
   passes `-S <root>/t` and an explicit `-t`, and always uses the harness
   environment, which never contains `TMUX` or `TMUX_PANE`. Phase 0 added
   three rules:
   - The server starts with `-f <root>/tmux.conf`, which the harness
     writes, so the settings in rule 7 apply before the first pane starts.
   - Windows and panes are targeted by id (`@N`, `%N`), never by name.
     Chevron renames the window on every prompt.
   - Typing writes each line, with its closing CR, to a file, then runs
     `load-buffer` and `paste-buffer -d -r -S`, not `send-keys`. tmux 3.8
     refuses `send-keys` while the only attached client is read-only, as
     the watch viewer is. A file avoids two limits of passing the text as
     an argument: a tmux command line holds about 16 KiB, and an argument
     that ends in `;` is read as a command separator, losing the `;`.
     `-S` passes control characters through unchanged.
2. **One chevron wrapper.** Before every exec, it asserts that
   `CHEVRON_SOCKET_DIR`, `CHEVRON_STATE_DIR` and `HOME` lie inside the run
   root. A `chevron daemon stop` with the wrong environment would stop the
   developer's daemon.
3. **Allowlisted environment.** These variables and nothing else:
   - `PATH`, with the run's `bin` first;
   - `HOME`, `ZDOTDIR`, `USER`, `LOGNAME`, `LANG` and `TMPDIR`;
   - `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME` and
     `XDG_RUNTIME_DIR`;
   - `CHEVRON_SOCKET_DIR` and `CHEVRON_STATE_DIR`;
   - `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and a fixed
     Git author and committer;
   - `RUST_BACKTRACE=1`;
   - a run marker, `CHEVRON_STRESS_RUN=<id>`.

   These cover every path lookup: socket and state paths
   (`src/daemon/paths.rs:33-90`), config (`src/config.rs:219-225`), and
   the custom-command cache (`src/segments/custom_command.rs:79-80`).
4. **Interlock in the rc file.** `.zshrc` runs two checks before Chevron's
   hooks load:
   - It exits with status 97 unless `$TMUX` starts with the private
     socket path and the Chevron directories are the run's.
   - It exits with status 98 unless `chevron` resolves to
     `<root>/bin/chevron`.
5. **No kills by name.** No `pkill` or `killall`. A process is signalled
   only by pid, after re-checking that it carries the run marker or the
   run root in its arguments.
6. **Short private run root.** `mkdtemp` under `/tmp`, resolved with
   `realpath`, mode 0700, with `rt/` and `state/` created 0700. Chevron
   refuses runtime directories that grant group or other access
   (`src/private_dir.rs:59-68`). The tmux socket lives inside the root,
   so it is removed with it.
7. **tmux settings on the private server.**
   - `update-environment ''`, so a viewer cannot import variables;
   - `window-size manual`;
   - `remain-on-exit on`, so a dead shell's pane and exit status survive;
   - `history-limit 50000`.
8. **Production budgets in the shells.** `CHEVRON_DAEMON_TIMEOUT_MS` and
   `CHEVRON_DAEMON_IDLE_TIMEOUT_MS` stay unset. The CLI tests raise the
   budget to 2000 ms because the production budgets are "deliberately
   LOSSY under load" (`tests/cli.rs:1133-1145`). The harness tests what
   users run, and its checks are written around that.

### Preflight

Any preflight failure exits 2 and is never reported as a product failure,
with one exception. When calibration fails but Chevron's one-shot scanner
agrees with Git, the oracle holds and the daemon is wrong. That is a
git-truth failure and exits 1.

- **Tools.** Every tool is present, and its version is recorded.
- **Daemon identity.** The daemon answers `HELLO`, and `VERSION` carries
  the build id of the binary under test.
- **Shell boot.** Every shell's boot line shows the private `$TMUX`, the
  run's chevron path and a session id.
- **Hook self-check.** Each shell runs `(exit 7)` and one space-prefixed
  no-op. The journal must show start, end with status 7, then ready. This
  re-verifies the hook assumptions on whatever zsh is installed.
- **Oracle calibration.** Each mutation in the vocabulary is applied once
  to a scratch repo with no load, and the daemon's `PROMPT_STATUS` replies
  must agree with the Git oracle under the rule in section 5. Calibration
  also covers:
  - a conflict made by `git stash pop` after a commit to the same file;
  - an untracked directory, where libgit2 without
    `recurse_untracked_dirs` and `git status` in its default
    `-unormal` mode should each report one entry.

### Cleanup

| Event | Mechanism | Result |
|---|---|---|
| Normal end, failure, Python exception | `try/finally` teardown: type `exit` in shells, `kill-server` through the wrapper, `chevron daemon stop`, census, remove root | Nothing left; bundle kept on failure |
| Ctrl-C, SIGTERM, SIGHUP | Signal handlers run the same teardown. Daemon and tmux run in their own sessions, so the terminal's signal reaches only the driver | Same |
| SIGKILL of the driver, terminal closed hard | A cleanup guard child blocks in `flock` on `<root>/driver.lock`, which the driver holds for life. The kernel releases the lock when the driver dies, and the guard runs teardown | Nothing outlives the driver by more than seconds; the run dir stays |
| Guard also killed, or machine reboot | `stress.py cleanup` scans `/tmp/chevron-stress-*/run.json` and tears down any run whose lock it can acquire | Manual and safe: a held lock means a live driver |
| All else | The daemon's default idle exit after 30 minutes without clients or subscribers (`src/daemon/lifecycle.rs:40`, `:398-407`) | Last-resort bound, for the daemon only |

The lock test replaces pid checks, so pid reuse cannot mislead it. With
`--hold`, the driver stays alive, so the guard does not fire while the
developer inspects.

## 4. Workloads

Every workload draws from a per-shell generator seeded from `--seed` and
the shell index. Each shell's action sequence is therefore reproducible,
whatever the cross-shell timing.

### Phase 1: paced, product defaults

Product defaults are transient on, history on and live off
(`src/config.rs:79-90`). "Paced" means the next line is typed only after
the shell's ready line.

| Workload | What it types | What it exercises |
|---|---|---|
| Command churn | `(exit N)` with known N, `print` of a sentinel, short sleeps, an occasional 2.1 s sleep, empty Enter | `cmd-start` and `cmd-end` publishes (`src/shell.rs:88-89`, `:493-496`); the 25 ms publish budget and spool fallback (`src/daemon/client.rs:27`, `:472-492`); ACK only after commit (`src/daemon/listener.rs:462-478`); one thread per connection (`src/daemon/listener.rs:540`); the duration tag (`src/shell.rs:505-515`) |
| Space-prefixed commands | The same bodies with a leading space | The rule that such commands are never published (`src/shell.rs:82-92`) |
| Repo mutation | Append to files, `git add -A`, `git commit`, `git switch`, `git stash`, `git stash pop`, `rm`, `git reset --hard` | Recursive gitdir watch and invalidation (`src/daemon/state.rs:594-599`, `:661`); the 100 ms TTL (`:38`); rejection of scans older than an invalidation (`:508-519`); scans discarded when HEAD moves (`src/segments/git.rs:57-68`) |
| Directory hopping | `cd` between six repos and plain directories | The four-scan limit with FIFO admission (`src/daemon/state.rs:41`, `:386-394`); cold prompts that wait up to 100 ms, then fall back to branch only (`src/daemon/mod.rs:52`, `src/daemon/listener.rs:386-398`); `cwd` attribution; the tmux title path |

There are six repos by default, so more than four can refresh at once.
Each repo has its own branch namespace (`r3-main`, `r3-b1`, ...) and
directory name (`repo3`), so a value from the wrong repo is recognisable
by its text alone. The mix is about 45% churn, 40% mutation and 15%
hops. About 3% of lines are an empty Enter and 5% are space-prefixed.
A mutation drawn for a shell outside any repo, or in the frozen repo,
becomes a `print`.

Some Git commands fail under this workload, and that is expected:

- Lock contention between shells in one repo makes some commands fail.
  History checks compare the database with the status the shell
  observed, not with a planned status.
- `git stash pop` after a commit to the same file leaves a conflict and
  keeps the stash entry. The oracle maps conflicts (section 5), and
  `git reset --hard` in the vocabulary clears them.

### Fuzz mode

`run --fuzz` keeps the shells, the load and every check. It replaces the
fixed names, and one typed line in five, with generated hostile input
built from fragments:

- tmux format syntax: `#{pane_id}`, `#S`, `#[fg=red]`, `##`, a lone `#`;
- zsh prompt and expansion syntax: `%F{red}`, `%~`, `%(?.a.b)`,
  `$HOME`, `!!`;
- the wire protocol's escapes and separators: `%41`, `%0A`, `%zz`, `%`,
  a space, `=`, `a=b`;
- shell syntax: quotes, a backslash, `;`, `|`, `*`, `[a]`, `~`, `<`,
  parentheses and braces;
- Unicode: precomposed and decomposed `é`, an emoji, a right-to-left
  override, a zero-width space, a BOM, U+2028, CJK and U+0085;
- control characters, including an SGR sequence, ESC, DEL, tab, CR and
  LF.

| Input | Where it goes |
|---|---|
| Repository directories `repo<k>-<fuzz>`, branches `r<k>-<fuzz>main` and `r<k>-<fuzz>b1` to `b3` | The title, the prompt, `PROMPT_STATUS` replies and the history `cwd` |
| Six plain directories, in place of `p0` to `p2` | The title, the prompt and the history `cwd` |
| Six file names, in place of `f0` to `f5` | Git status counts, so libgit2 against `git status` |
| Command text: one line in five is `: '<fuzz>'` | The history `cmd`, the spool and the daemon's 8 KiB request line |

Most command text is 1 to 8 fragments. About 15% of these lines are 200
to 3000 bytes, 4% are 7.6 to 8.8 KB and 1% are 12 to 16 KB. The daemon
closes a connection whose request line passes 8 KiB, and the client then
spools the event (`src/daemon/proto.rs:6-11`). Long lines therefore also
exercise spool replay. The client sends an event to the socket first
(`publish_event_or_spool` in `src/daemon/client.rs`), so the short end of
a long command reaches the daemon before its start leaves the spool.

About 30% of directory, repository and branch names hold a canary
command: `#(cd;touch${IFS}canary-<id>)` for tmux, or `$(...)` and
backticks for zsh. `${IFS}` stands in for a space, which git forbids in a
branch name. The command creates `canary-<id>` in the run's HOME.

Names are distinct as macOS compares them, ignoring case and Unicode
normalization, and every branch passes `git check-ref-format --branch`.
Typed names and text are single-quoted, and a control character is typed
behind zle's quoted-insert (^V). Typing is byte-exact (section 3, rule
1); without `-S`, tmux 3.8 pastes most control characters as a caret and
a letter. Three inputs cannot be typed and are left out:

- NUL, which a command-line argument cannot carry;
- ^C, ^Q and ^S, which the terminal turns into SIGINT or flow control
  even after quoted-insert;
- invalid UTF-8, which reached the shell as `??`, or left zle waiting
  for the rest of a character.

In fuzz mode the shells start in `plain`, the parent of the fuzzed
directories. tmux expands the `-c` directory of `new-session` and
`split-window` as a format, so a fuzzed path there would run a canary
from the harness's own command.

Names are compared after canonical composition (NFC). On macOS `git init`
sets `core.precomposeUnicode`, and libgit2 then precomposes reference
names, while `git status` prints a branch as HEAD stores it. A branch
created decomposed therefore reads as NFC from Chevron and as NFD from
git. The two display the same, and setting the option to false makes
Chevron report the stored form.

### Later phases

| Workload | Targets | Phase |
|---|---|---|
| Live shells (`CHEVRON_LIVE=1`) with external mutation by the driver | The subscriber helper per shell (`src/shell.rs:837-860`); 100 ms broadcast pacing (`src/daemon/state.rs:63`, `:604-620`); worktree watches shared by live shells and idle cached repositories within kernel budgets (`src/daemon/watch_limits.rs`) | 2 |
| Transient gitdir churn: create and delete files under `.git/fsmonitor--daemon/` and `.git/*.lock` at a high rate | The filter added by 9eee3c9 and dfb12e9 (`src/daemon/state.rs:80-88`) | 2 |
| Mutation bursts during continuous queries | The flush-before-receive fix of d12039b and 5e43b68 (`src/daemon/state.rs:1013-1015`) | 2 |
| Resize storms | Geometry guards (`src/shell.rs:383-385`, `:469`); the class of open issue chevron-4cf | 3 |
| Ctrl-C at random phases | Interrupt-safe tty restoration (`src/shell.rs:231`, `:361-367`); the class of open issue chevron-9ol | 3 |
| Typeahead | The pending-input probe and re-injection (`src/shell.rs:181-186`, `:239`, `:245`) | 3 |
| Daemon stop, SIGKILL and SIGSTOP mid-load | Spool replay at startup and on each watchdog tick (`src/daemon/lifecycle.rs:308-311`, `:393`); stale socket takeover (`:270-276`); spawn deduplication (`src/daemon/client.rs:516-528`) | 4 |
| SIGSTOP of a scanner child on a large repo | Kill and reap after 5 s (`src/daemon/git_scan.rs:19`, `:63-67`) | 4 |
| A custom command that times out and leaves a child | Process-group kill from d3a3306 (`src/process.rs:107-127`, `src/segments/custom_command.rs:197`) | 4 |
| Hours of low-rate activity with idle gaps | One-minute heartbeat (`src/daemon/listener.rs:38`); resource trends | 4 |

## 5. Checks

### How false positives are avoided

Every assertion is one of three kinds.

- **Always.** Structural and free of timing: no phantom row, no duplicate
  row, no value from another repo.
- **Eventually, from a point the harness made quiet.** The deadline is
  10 s, the repo's own convention for eventual assertions
  (`tests/shell_pty.rs:554-567`, `tests/cli.rs:1184-1195`).
- **Metric.** Latencies, spool use, and the share of stale or branch-only
  prompts. These are displayed, never gated.

Five known traps:

- **The silent 10 ms fallback.**
  - A standalone query computes inline when the daemon misses its 10 ms
    budget (`src/daemon/mod.rs:65-89`, `src/daemon/client.rs:21`), and a
    prompt degrades to branch only (`src/daemon/client.rs:175-199`).
  - Shells can therefore look healthy with the daemon dead.
  - So daemon health and correctness are judged only through the
    harness's own socket client, with a 5 s timeout. A rendered prompt or
    `chevron git` is never the evidence.
- **Timing.**
  - Production budgets are lossy by design, so nothing asserts "by the
    next prompt".
  - A reply marked current may be up to 100 ms old, and an unmarked
    `RECENT` reply up to 1 s old (`src/daemon/state.rs:38`, `:43`,
    `:330-333`, `:363-367`).
  - Counts are compared only after the harness has frozen the repo.
- **Spool drain.**
  - A spooled event waits for the next watchdog tick. The tick is a
    quarter of the idle timeout, clamped between 50 ms and one minute, so
    the default 30-minute timeout gives 60 s (`src/daemon/lifecycle.rs:40`,
    `:369-374`).
  - Row presence is required only for commands older than 90 s.
  - At the end, every row must be present exactly once, checked after the
    spool has emptied.
- **Transient prompt.**
  - Old prompts collapse to `❯ <command>`, so the scrollback holds no old
    Git segments.
  - The collapsed chevron is green or red only if the rewrite ran, and
    neutral on every guard path (`src/shell.rs:445-456`).
  - Phase 3 therefore asserts "never the wrong colour", not "always
    coloured".
- **Live redraw.**
  - `zle reset-prompt` does not fire the ready hook again (verified), so
    readiness cannot be double-counted.
  - Phase 3 screen checks require two identical captures 50 ms apart
    before parsing.

### Phase 1 checks

**History is exact.**

- Invariant: every journaled command that is non-empty and does not
  start with a space has exactly one `commands` row. That row has the same
  `cmd`, the same `cwd`, the shell's session id, the journaled exit status,
  and `finished_at` set. No row exists without a journal entry, and
  `pending_command_ends` is empty at the end.
- Observed: the journals, plus a read-only SQLite connection to
  `<root>/state/commands.db`. The schema is at
  `src/daemon/state.rs:1328-1347`, and `chevron history` reads the
  database the same way (`src/history.rs:4-7`).
- Evaluated:
  - every 5 s: phantoms, duplicates and field agreement, plus presence for
    commands older than 90 s;
  - at the end: every row exactly once, after the spool holds no `.req`
    file (waited up to 90 s).
- Guards:
  - The 90 s rule prevents spurious failures.
  - If the sampled spool ever holds 512 or more files, presence is
    reported as inconclusive (exit 2). The spool drops events beyond 1024
    by design (`src/daemon/spool.rs:35`, `:91-107`).
  - A timed-out publish is spooled, not dropped (`src/daemon/client.rs:481-492`).
- A failure is labelled "lost" (no row and nothing in the spool) or
  "stuck" (still in the spool).
- Leftover `reserved-*.slot` files are reported but do not fail the run
  yet. Zero is expected once every command has ended
  (`src/daemon/spool.rs:18-22`, `src/daemon/client.rs:485-488`). It has not
  been confirmed that no legitimate leftover path exists.

**Space-prefixed commands stay private.**

- Invariant: no row and no spool file ever contains the tag of a command
  typed with a leading space.
- Evaluated with the history check. Free of timing.

**Typed input is executed exactly.**

- Invariant: each line typed at a ready prompt is followed in the journal
  by exactly one start whose text equals the typed line, one end, and one
  ready with `CONTEXT=start`. An empty line gives an end and a ready only.
- Free of timing.
- It also detects stray bytes in the edit buffer, such as a cursor-report
  tail inserted as `1R` (`src/shell.rs:346-349`), because the next start
  line would not match.

**Shells stay live.**

- Invariant: start within 10 s of typing; end within 10 s plus the
  command's known duration; ready within 10 s of end; no pane is dead.
- Observed: the journals, and one `list-panes` call a second reading
  `pane_dead` and `pane_dead_status`.
- The wide deadline, and a default shell count no larger than the core
  count, prevent spurious failures. The display shows the slowest prompt,
  so the margin is visible.

**The daemon stays live and is the right one.**

- Invariant, checked once a second:
  - a fresh connection completes the V2 greeting within 5 s;
  - `VERSION` reports the build id of the binary under test;
  - the pid file equals the harness's child, and the child is running.
- The 5 s matches the daemon's own connection timeout
  (`src/daemon/listener.rs:30`).

**The daemon converges to Git's truth.**

- Procedure:
  1. Every 2 s, the harness freezes one repo. Shells defer mutating
     commands there but keep prompting.
  2. The harness waits for in-flight mutations there to end, notes the
     moment the repo went quiet, and reads the Git oracle.
  3. From 100 ms after quiet, it sends `PROMPT_STATUS` every 25 ms until
     the first agreeing `OK`, then every 150 ms.
- Invariant, within 10 s: an `OK` agrees with the oracle on the branch and
  all seven counts (staged, modified, untracked, conflicted, ahead,
  behind, stashed), and the next two replies that carry counts agree too.
- Invariant, immediate:
  - an `OK` that differs from the oracle fails;
  - after the first agreeing `OK`, any reply whose counts differ fails.
- Why an `OK` can be held to Git, and nothing before it:
  - the daemon answers `OK` only while its cached scan began less than
    the 100 ms TTL ago and nothing invalidated it since
    (`src/daemon/state.rs:114-116`, `:320-322`, `:413`), so an `OK` to a
    request sent 100 ms after quiet comes from a scan of the quiet tree;
  - the cache only takes a newer scan, and never one older than the last
    invalidation (`src/daemon/state.rs:508-519`), so every later value
    comes from a scan of the quiet tree too;
  - a `RECENT` or `STALE` reply before that may carry a value from
    mid-mutation, which is allowed.
- Why the fast polling: each `RECENT` or `STALE` reply queues a scan
  (`src/daemon/state.rs:1050-1067`), and a cached result stays `OK` for
  only 100 ms after its scan began. Polling every 150 ms, as first
  designed, would almost never see `OK`.
- Why 10 s is safe: a scan of a small repo took 13 ms on a development
  machine.
- The oracle is read again at the end of the window. If it changed, the
  window is discarded as a harness fault.
- On failure, the bundle also records Chevron's one-shot scan of that
  repo: `chevron --internal-git-scan-v1 <workdir> <gitdir>`, with stdin
  held open, which prints one `OK` line.
  - If the daemon differs from the scan, it is a cache fault.
  - If the daemon and the scan agree but differ from Git, it is a counting
    difference.
- Oracle mapping, matching `status_counts` (`src/segments/git.rs:183-227`):
  - `1` lines: an X other than `.` counts as staged, and a Y other than
    `.` counts as modified. With `--no-renames` there are no `2` lines.
  - `u` lines count as conflicted only, never also as staged or modified
    (`src/segments/git.rs:204-207`).
  - `?` lines count as untracked.
  - `# stash N` gives stashed. The line is absent when there is no stash.
  - `# branch.ab +A -B` gives ahead and behind. The line is absent without
    an upstream, which makes both 0.
- Fixture repos carry no `.gitattributes`. Chevron does not count
  worktree changes to files with filter attributes
  (`src/segments/git.rs:216-220`), while `git status` does. The vocabulary
  also avoids renames and submodules, where libgit2 and Git can
  legitimately differ.

**No value from another repo.**

- Invariant, always: a reply for repo K has `repo_name` equal to K's
  directory name and no branch from another repo's namespace.
- For a shell at a ready prompt, the pane's `@dir_title` names its own
  directory. In repo K that means `repoK` and a branch in K's namespace,
  and no other repo. Elsewhere it means the directory name and no repo.
  The title is rendered from the same status as the prompt
  (`src/segments/prompt.rs:95-101`, `src/segments/tmux_title.rs:8-31`) and
  stored per pane. It is checked once a second for the shells idle at that
  moment, and for every pane when the load ends.
- This check found chevron-748: the title hooks ran tmux without `-t`,
  and tmux then acts on the session's current window and its active pane.
  Every prompt wrote its title into the focused pane, and the other panes
  had none. The pre-fix binary fails this check within 10 s.

**Names stay literal.**

- Invariant: read as tmux shows it, a pane's `@dir_title` holds no
  format sequence. Every `#` is doubled, except in Chevron's own `#[...]`
  style directives. The name it shows matches the directory, repo or
  branch name, with control characters escaped as `color::printable`
  writes them.
- Invariant, fuzz mode: no canary file appears. It is checked once a
  second and at the end.
- The title check is the one that does not depend on timing. Before the
  chevron-rhn fix, a `#(...)` in a title ran only while the tmux client
  that sent it stayed connected, so a canary could stay absent while the
  title was wrong.

**Teardown is clean.**

- Invariant: after the shells exit and `chevron daemon stop` returns:
  - the daemon child exited 0;
  - the socket and pid file are gone (`src/daemon/lifecycle.rs:337-347`);
  - after a 5 s grace, no process carrying the run marker or the run root
    remains.
- The census runs only after the daemon has stopped. Otherwise a
  subscriber helper may legitimately outlive its shell until the next
  one-minute ping (`src/subscribe.rs:9-17`). The same comment notes one
  case the helper never notices, a shell gone before the helper first read
  its parent pid. The Phase 4 census may surface it as an orphan.

### Later checks, in brief

- **Phase 2, live.** For a subscriber run by the harness:
  - events per workdir stay within the 100 ms pacing, over 5 s windows;
  - churn confined to transient gitdir paths produces zero events;
  - a final change during continuous queries is announced within 3 s;
  - idle live shells use well under one core. The 9eee3c9 incident was
    shells at 100% CPU.
- **Phase 3, terminal.** From `capture-pane -e -J`:
  - each executed tag appears on exactly one collapsed line, never in the
    wrong colour;
  - each sentinel output line is present once;
  - no literal cursor-report text is on screen.

  These mirror the PTY suite's predicates (`tests/shell_pty.rs:126-142`,
  `:1169-1186`, `:1826-1831`). In addition:
  - a typed `stty -g` must match the boot baseline;
  - typeahead is checked as "typed equals executed plus parked", reading
    the edit buffer through a harness widget. Its exact semantics under
    Ctrl-C need their own spike.
- **Phase 4, chaos and soak.**
  - History stays exact across daemon stop and SIGKILL.
  - A stopped scanner is gone within 5 s plus slack.
  - No orphans remain beyond the documented bounds.
  - Daemon threads and descriptors return to baseline at quiet points.
  - RSS stays under fixed ceilings.

## 6. The monitor display

Plain ANSI, redrawn in place once a second when stdout is a terminal;
otherwise one summary line every 10 s.

```
chevron-stress  run 20261211-153033-s7   load   77 s elapsed, 120 s of load
binary   .../target/release/chevron  0.7.0 (6fe9e3cbceef, sha256 d01701a494a2)   daemon pid 51234
root     /private/tmp/chevron-stress-snif12os
watch    python3 scripts/stress.py watch   (q leaves the viewer)

shells   6 ready   typed 4812   done 4806   rate 37/s   slowest prompt 212 ms
history  rows 4420   verified 4390   spool now 0, max 2
git      6 repos   windows 38 converged, 0 discarded   slowest 410 ms   frozen repo3
daemon   hello p50 0.3 ms   p99 4.0 ms   max 22.0 ms
last     s3 : s3-000801; (exit 3) -> 3
```

The slowest prompt is the longest time from `preexec` of a builtin
(`(exit N)` or `print`) to the next `zle-line-init`, which is Chevron's
prompt latency plus about a millisecond.

On failure, the block is replaced by:
- the check name;
- the shell or repo;
- expected against observed;
- the bundle path;
- the command that reproduces the run.

## 7. Failure handling and reproduction

**The first failure stops the run.** The driver stops typing at once,
because the scene at the first failure is the most informative state.

**Evidence is collected before any teardown**, into
`target/stress/<run-id>/`:

- `FAILURE.txt`: the check, expected, observed, timestamps, and the
  command that reproduces the run.
- `run.json`: seed, arguments, environment, binary build id and SHA-256,
  and tool paths.
- `actions.jsonl`, with every keystroke batch and freeze and their
  monotonic times, and `samples.jsonl`.
- All journals.
- Per pane: plain and `-e` captures of the full scrollback, the size,
  `pane_dead_status` and `@dir_title`.
- History: a consistent snapshot of `commands.db` through the SQLite
  backup API, a dump of `pending_command_ends`, and a copy of the spool
  directory.
- Daemon: captured stderr, pid, thread list, descriptor list, and the
  last probe transcripts. For an unresponsive daemon or stalled shell,
  also a stack dump (`sample` on macOS).
- The `chevron init zsh` text of the binary under test.

**Freeze for inspection.**

- With `--hold`, the shells and the daemon stay up after the bundle is
  written. The driver prints a read-write attach command, and an `env.sh`
  to source for running `chevron history` or `chevron daemon status`
  against the isolated daemon. It then waits for Enter.
- With `--no-hold`, it tears down and exits 1.

**Reproduction.**

- `--seed` replays the same per-shell plan. Because scheduling differs
  between runs, a failure may take several attempts to reproduce.
- A finding should end as a deterministic test in the PTY, CLI or state
  suites, checked against pre-fix code.
- Timing-faithful replay of `actions.jsonl` is not planned unless seeds
  prove insufficient.

## 8. Validating the harness

A green run means nothing until each check has been seen to fail on
purpose. Phase 1 is done only when the tables below have been walked.
The results are from 2026-12-11, against the release binary with the
chevron-748 fix.

**Seeded faults, applied by a script to a live run:**

| Fault | Must report | Result |
|---|---|---|
| Delete one row from the run's `commands.db` | History: one command lost, naming the tag | Caught |
| Insert a row with an unknown `cmd`; flip one `exit_status` | History: phantom row; status mismatch | Caught, both |
| Publish a space-prefixed tag with `chevron event cmd-start` in the run's environment | Privacy failure | Caught |
| `kill -STOP` the daemon for 10 s | Daemon unresponsive within about 6 s while shells keep drawing prompts, which demonstrates the fallback trap | Caught: no reply to `HELLO` and `VERSION` within 5 s |
| `kill -9` the daemon | Daemon exited, signal 9 | Caught |
| Replace `bin/chevron` with a wrapper that stops itself in one pane; `kill -9` another pane's zsh | Shell stalled; shell died, with its signal | Caught, both |
| Send one stray key to a pane with `send-keys` | Input mismatch on the next command | Caught |
| `touch` a file in a frozen repo | Window discarded as a harness fault, not a product failure | Passed, with 3 windows discarded |

The stall fault first stopped the pane's zsh with `kill -STOP`. That
fault does nothing under tmux: when a pane's process stops, the server
sends it SIGCONT at once. The wrapper stops a child the shell waits on
instead, which looks the same as a hung prompt.

**Mutants of HEAD.** Each is a one-line change in a scratch worktree,
built with its own `CARGO_TARGET_DIR` and run with `--chevron`.

| Mutant | Must report | Result |
|---|---|---|
| TTL raised to an hour and invalidation ignored (`src/daemon/state.rs:38`, `:324-328`) | Git-truth failure | Caught at calibration: a fresh `OK` differed from git, and the scanner agreed with git |
| Leading-space guard removed (`src/shell.rs:88`) | Privacy failure | Caught |
| `cmd-end` storing the status plus one | History status mismatch | Caught |
| Spool drain removed from the watchdog (`src/daemon/lifecycle.rs:393`); Phase 4, with a daemon stop to force spooling | History: stuck | Not run; Phase 4 |
| Scan timeout raised to an hour (`src/daemon/git_scan.rs:19`); Phase 4 | Stopped scanner never reaped | Not run; Phase 4 |

**Lifecycle:**

| Case | Must happen | Result |
|---|---|---|
| SIGKILL the driver mid-run | The guard tears down the shells, tmux and the daemon; `cleanup` then removes the root | Passed, with no process left |
| SIGINT to the driver | Teardown, root removed, guard gone | Passed; exit 2, "stopped by SIGINT" |
| `watch` attached during a run, keys typed into it, then `q` | The viewer draws the panes, delivers no keys and detaches; the run is unaffected | Failed at first: tmux 3.8 refused the harness's `send-keys` with "client is read-only". Passed once typing moved to `paste-buffer` |

**Pre-fix code.** Every fix commit below is an ancestor of HEAD, and the
parents listed are the commits' first parents. The cleaner route is
`git worktree add --detach` at HEAD plus `git revert -n <fix>`, so the CLI,
protocol and schema still match the harness. If a revert conflicts, fall
back to the true parent, with checks restricted to the targeted one.

| Fix | Parent | Expected to fail | Phase |
|---|---|---|---|
| 9eee3c9, dfb12e9 (transient gitdir churn, pacing) | 164b7c8, 79b9093 | Zero events on churn, event rate, shell CPU | 2 |
| d12039b, 5e43b68 (flush before receive) | 9eee3c9, dfb12e9 | Final change announced within 3 s | 2 |
| d3a3306 (process-group kill) | 5a8695e | Orphan census under the timing-out custom command | 4 |
| 562d2a4 (reap a hung scanner) | 392e922 | Cannot be validated this way: that commit introduced `src/daemon/git_scan.rs`, so the parent has no scanner child to stop. Use the mutant above | 4 |
| c4a7c51 (geometry recheck) | 8d3360a | Probably not reproducible in real tmux: the window is one cursor-report round trip, and tmux answers at once. `resize_during_precmd_cursor_query_skips_rewrite` (`tests/shell_pty.rs:1242`) covers it with a delayed reply | 3 |
| a2c9740 | 10bd7eb | A change to tests only; not a target | - |

Limits on what the harness can show:

- chevron-4cf and chevron-9ol are flakes in the emulated-terminal suite.
  The harness can show whether the product misbehaves the same way in
  real tmux, and supply the failure dump both issues lack. It cannot
  debug the PTY tests themselves.
- None of the historical bugs above is in the history pipeline, so the
  history checks rest on seeded faults and mutants only.

**Fuzz mode**, on the binary with the chevron-748 and chevron-rhn fixes
unless noted:

| Run | Result |
|---|---|
| Seed 22, 60 s | Passed: 2072 lines typed, 1904 history rows verified, 24 git-truth windows |
| Seed 22, the binary before the chevron-rhn fix | Failed the title check 9.5 s in: a branch holding `#(cd;touch${IFS}canary-5)` reached the title with its `#` undoubled |
| Seed 23, 40 s | Failed git-truth at first: a branch created decomposed came back precomposed (see section 4). Passed once names were compared under NFC: 1389 lines typed, 1276 rows verified, 16 windows |
| Seed 24, 60 s, after that change | Passed: 1933 lines typed, 1783 rows verified, 24 windows |
| Seed 22, the binary before the chevron-rhn fix, after that change | Failed the title check again, 9.7 s in |

The seed 23 run had 12 fuzzed directory and repository names: 6 held a
canary, 4 a `#` and 6 a control character. It typed 236 fuzzed lines, 12
of them over 7.6 KB and the longest 15,167 bytes. 256 history rows held
control characters, and the longest row held all 15,167 bytes. That line
could only arrive through the spool, which peaked at 12 events. No
canary file appeared.

The chevron-748 find doubles as a pre-fix check. The binary built at
6fe9e3c, before the chevron-748 fix, failed the identity check 8.5 s
into a run at seed 7, and the fixed binary passed a 60 s run at the same
seed.

`stress.py selftest` runs the checker functions on synthetic journals and
rows, so the comparison logic is covered without tmux.

## 9. Phasing

Sizes are rough.

| Phase | Contents | Size |
|---|---|---|
| 0. Spike | Settle the unverified assumptions in a scratch directory; no repo change | 1 to 2 hours |
| 1. Core | Isolation, cleanup guard, `cleanup` and `watch`; private tmux wall; daemon started by the harness; journal sync; the four paced workloads; the eight checks; display; evidence bundle; seed and trace; README and AGENTS notes; the validation tables | 600 to 700 lines |
| 2. Live refresh | `--live`, a subscriber run by the harness, churn and burst workloads, four checks, validation against two reverted fixes | +200 to 250 lines |
| 3. Terminal races | Resize, Ctrl-C and typeahead; `capture-pane -e` parsing; raw `pipe-pane` log; tty-state check | +300 to 350 lines |
| 4. Chaos and soak | Daemon stop, kill and stop; scanner stop; shell kill; custom-command timeouts; census; resource trends; an hours-long profile | +250 to 300 lines |
| 5. Bash and CI | Bash panes, including `/bin/bash` 3.2 on macOS; a `workflow_dispatch` smoke job, as the benchmark has | +150 lines |

Phase 1 is useful alone: it covers history under concurrency, cache
truthfulness, daemon and shell liveness and the privacy rule, and gives
the developer something to watch.

### Phase 0 checklist and results

Each item used a private `tmux -S` server and isolated directories (tmux
3.8, zsh 5.9, macOS, 2026-12-10).

1. `-S` with `TMUX` set in the caller still reaches only the private
   server. Passed.
2. A read-only viewer of a different size leaves
   `#{window_width}x#{window_height}` unchanged and cannot type; `q`
   detaches it. Passed.
3. `resize-window` and `resize-pane` on a detached session change
   `COLUMNS` and `LINES` in zsh. Passed. `resize-pane -x` changes nothing
   for a pane that already spans the window; `-y` does.
4. `capture-pane -e -J -S -` shows the collapsed chevron as SGR 32 or 31.
   Passed.
5. `list-panes -F '#{@dir_title}'` returns the per-pane title. The format
   works, but Chevron wrote every title into the active pane
   (chevron-748, since fixed).
6. `remain-on-exit` exposes status 97 from the interlock. Passed.
7. `send-keys -l` delivers the whole vocabulary unchanged. Passed once
   `true;` left the vocabulary: tmux took the trailing `;` as a command
   separator. Phase 1 later moved typing to `load-buffer` and
   `paste-buffer` (section 3, rule 1).
8. `ps -Eww` shows the marker for chevron processes. Passed for the
   cargo-built daemon and for zsh.
9. The Python client gets sane replies to `PROMPT_STATUS`, `VERSION` and
   `SUBSCRIBE`. Passed.
10. The rc sketch boots with `/etc/zshenv` in play and resolves the right
    chevron. Passed.

One typed command took about 0.1 s from keystroke to the next prompt
(median 0.106 to 0.123 s, range 0.095 to 0.18 s). With six shells the
Phase 1 load reaches about 37 commands a second.

## 10. Open decisions

| Decision | Options | Recommendation |
|---|---|---|
| Truth for Git state | The `git` CLI as oracle, or Chevron's one-shot scanner | `git`, with the scanner recorded on failure to classify it. The scanner alone cannot notice a counting fault. Cost: a 40-line parser and the calibration step |
| Who starts the daemon | A child of the harness, or auto-spawn by the first prompt | A child of the harness in Phases 1 to 3, because auto-spawn discards stderr. Exercise auto-spawn in Phase 4 |
| Behaviour on failure | Hold for inspection, or tear down | Hold when stdin is a terminal; tear down otherwise |
| Viewer | Read-only with a size the harness controls, or a normal attach whose size drives the panes | Read-only. Viewer resizes would add uncontrolled events. A terminal smaller than `--size` sees the top-left part |
| Layout | N tiled panes in one window, or one window per shell | Tiled, so one attach shows everything. All panes then rename the same window, which is realistic for split panes |
| Socket budgets in shells | Production, or widened with `CHEVRON_DAEMON_TIMEOUT_MS` | Production. The checks are written around lossy budgets; fallback rates are shown, not gated |
| Bundle location | `target/stress/<run-id>/`, or only the `/tmp` run root | `target/stress`, since the system cleans `/tmp` |
| Order after Phase 1 | Live refresh, or terminal races | Live refresh first. Four of the eight historical load fixes are there, it needs no screen parsing, and only a harness with a real watcher and many shells can reach it. Terminal races first if the two open flaky issues matter more |
| Cleanup guard | Include in Phase 1, or rely on `cleanup` | Include it. It is about 25 lines, and Phase 1 is when the driver is most likely to die badly |
| Reservation leftovers | Fail on any `reserved-*.slot` at the end, or report only | Report only, until several clean HEAD runs confirm that zero is the rule |
