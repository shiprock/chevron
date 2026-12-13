# Agent instructions

Chevron is a Rust CLI for shell prompts, tmux titles, and command history.
This file is shared with Claude Code through the `CLAUDE.md` symlink.

## Workflow

- `master` is the only trunk. See the [CI workflow](.github/workflows/ci.yml)
  for checks and release triggers.
- Use Beads for all issue tracking. Run `bd onboard` to get started and
  `bd prime` for workflow details. Use `--json` for scripted queries and updates.
- Check `bd ready --json` when looking for work. Inspect an issue with
  `bd show <id> --json` and claim it with `bd update <id> --claim --json`.
- Record follow-up work in Beads and link it with
  `--deps discovered-from:<id>` when applicable. Close finished issues with
  `bd close <id> --reason "Completed" --json`.

## Conventional Commits

Use `type(scope): subject` or `type: subject` with a concise imperative subject.
Use `fix` for bug fixes, `feat` for features, and types such as `docs`, `test`,
`refactor`, `perf`, or `chore` as appropriate. Put the reason for a non-obvious
change in the body after a blank line. Reference the Beads issue when one exists.
Mark a breaking change with `!` before the colon or a `BREAKING CHANGE:` footer.
See the [Conventional Commits specification](https://www.conventionalcommits.org/en/v1.0.0/).

- `fix(history): reserve spool space for matching command ends`
- `docs: clarify how to run live prompt tests`

## Build and verification

```bash
cargo run -- prompt 20 0 0 0
cargo build --release --locked
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
cargo test --features host --locked --lib
nix build --no-link
```

- Run the checks relevant to your change. The [Git hooks](lefthook.yml) run
  format and Clippy checks before commit. Before push they run the default
  suite five times, run host-feature unit tests, and build with Nix.
- [CLI tests](tests/cli.rs) use `cmd()` or `DaemonGuard` for isolation. Use
  temporary runtime and state paths for daemon tests and keep the developer's
  running daemon and history out of the fixture.
- [Shell PTY tests](tests/shell_pty.rs) use real Zsh and a screen model. Prefer
  `wait_for` predicates to fixed sleeps and read the screen dump on failure.
  Verify a new regression against pre-fix code in an isolated checkout.
- CI separately runs the ignored daemon-backed Zsh PTY suite and the
  feature-gated host compose tests. To reproduce locally with Zsh installed, use
  `cargo test --test shell_pty --locked -- --ignored --test-threads=1` or
  `cargo test --features host --test shell_pty --locked host_compose`.
  The [shell regression tests](src/shell/live_regression_tests.rs) also
  exercise interactive Bash with a stub Chevron executable and check exit
  status handling in a real fish process when fish is installed.
- When changing modeled daemon or shell behavior, update the corresponding
  model in `tests/tla` and its integration regression. See the
  [TLA+ verification guide](tests/tla/README.md) for model coverage,
  counterexamples, and the independent Rust cache reference model. CI runs
  the passing configurations and expected counterexamples on Linux.
- Run `python3 scripts/stress.py run` after a release build when changing the
  daemon, history, or shell hooks. It drives real zsh panes in a private tmux
  server and leaves evidence in `target/stress/` on failure. See the
  [stress harness design](docs/stress-harness.md).
- Run `python3 scripts/bench-prompt.py` after a release build when comparing
  prompt latency. The [benchmark notes](README.md#prompt-benchmarks) describe
  the scenarios and reported measurements.

## Code paths and invariants

- Use `src/file_io.rs` for bounded regular-file reads. Allow symlinked user
  configuration, and use `open_owned` or `read_owned` for local cache and state
  entries. Check the opened descriptor and limit reads even when metadata
  reports a small file.
- Use `cli_print!` for finite CLI responses and `output::stream` for streamed
  data. Flush explicitly, accept early pipe closure and report other errors.
  Weather retains its silent status-bar contract.
- Use `daemon::proto::read_frame` for bounded newline-terminated messages.
  Keep subscription handshakes bounded and allow idle live streams.
- Resolve app directories through `config::env_dir` or `config::absolute`.
  Use `cache::TextCache` for file-backed probe storage. Keep key selection,
  expiry and fallback rules with the probe. Use atomic publication or create
  staging files exclusively under a writer lock.
- Run finite probes through `process::output` with explicit time and output
  limits. Keep arguments separate. Reserve `shell_output` for user-configured
  shell commands. Keep PTYs, daemon startup, and the Git scanner on their
  dedicated lifecycle paths. Explain any Clippy exception at the call site.
- [CLI dispatch](src/main.rs) calls the [prompt composer](src/segments/prompt.rs)
  and serves the embedded Zsh, Bash, and fish scripts in [`src/shell.rs`](src/shell.rs).
  [`Cargo.toml`](Cargo.toml) defines feature availability. `daemon` is enabled by
  default and `host` is opt-in.
- Foreground prompts render from current shell context. Zsh live redraw is
  opt-in and uses the subscriber and background render callbacks. The legacy
  `CHEVRON_ASYNC` setting no longer changes the foreground render path.
  Preserve generation and request checks, guards around prompt collapse and
  PS2, and reconnect handling. See [live prompt behavior](README.md#live-prompt).
- Keep interpolated prompt data literal under Zsh `PROMPT_SUBST` and Bash
  `promptvars`. Preserve the control-character handling in
  [`src/color.rs`](src/color.rs). Config and daemon runtime/state directory
  overrides must be absolute to avoid resolving against the shell's working
  directory. See [config](src/config.rs) and [daemon paths](src/daemon/paths.rs).
- Preserve Zsh terminal restoration on interrupts, handling of pending
  typeahead and delayed cursor reports, and geometry guards on transient
  rewrites. Keep hook setup safe under repeated sourcing, `nounset`, and
  `warn_create_global`. Bash integration must parse under Bash 3.2. Keep its
  preexec and history hooks correct with and without PS0 arming. Preserve
  fish's exit status capture, Enter gating, and OSC 133 feature detection.
  The implementation and regression names in [`src/shell.rs`](src/shell.rs)
  document the individual cases.
- The [daemon](src/daemon/mod.rs) uses libgit2. Its [state actor](src/daemon/state.rs)
  owns the worktree cache, invalidation, and refresh scheduling. Preserve
  FIFO refresh admission, stale-completion rejection, and the cold prompt
  deadline with branch-only fallback. The [scan supervisor](src/daemon/git_scan.rs)
  must reap a timed-out child before releasing its slot. Standalone Git
  status can compute a full result inline. Check [worktree watches](src/daemon/worktree_watch.rs)
  for coverage limits and the verification guide for linked-worktree and
  refresh-ordering cases.
- [Daemon lifecycle](src/daemon/lifecycle.rs) uses a persistent ownership
  guard and a self-pipe for shutdown. Runtime paths hold the socket and
  transient ownership files. The state path holds the history database,
  capture output, spool, and ownership guard. Keep the ownership checks
  around runtime replacement and shutdown.
- A command-history event ACK requires a committed write.
  [Spool replay](src/daemon/spool.rs) removes valid events only after commit.
  Preserve replay safety for duplicates and end-before-start delivery.
  An accepted spooled start reserves space for the matching end. The end can
  use that space at capacity, and cleanup can reclaim expired reservations.
- In [capture](src/capture.rs) and [host](src/host.rs), keep PTY input
  non-blocking with queued writes and maintain descriptor ownership.
  Capture inherits stdin directly when it comes from a pipe or file.
- The files [`docs/architecture.md`](docs/architecture.md),
  [`docs/cache-design.md`](docs/cache-design.md), and
  [`docs/protocol.md`](docs/protocol.md) include design proposals. For
  shipped behavior, check the source, tests, and current CI configuration.

## Finish the session

1. File Beads follow-ups and update the status of any issues you worked on.
2. Run applicable quality gates and commit the changes.
3. Run `git pull --rebase --prune`, `bd dolt push`, and `git push`.
   Resolve push failures and retry. If Beads sync is blocked, report the
   error and continue the Git push.
4. Clean up temporary work and stashes you created for the task. Verify with
   `git status` that the committed work is up to date with the upstream branch.
5. Report the result, verification, and any remaining blockers.
