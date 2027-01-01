//! End-to-end PTY tests for the Zsh, Bash and fish integrations.
//!
//! Each test spawns a real interactive shell inside a pseudo-terminal and
//! plays the terminal's role: everything the shell emits is fed into a
//! vt100 screen model, and DSR cursor-position queries (`ESC [ 6 n`) are
//! answered the way a physical terminal would — immediately, after a
//! configurable latency (tmux / SSH), or never (terminals without DSR).
//!
//! Assertions run against the *rendered screen grid*, not the byte
//! stream. Transient-rewrite bugs — duplicated chevrons, rewrites landing
//! on the wrong row, DSR responses leaking into the line editor as
//! typeahead — are invisible at the string level; they only exist as
//! wrong screen state.
//!
//! Requires `zsh` on PATH and a UTF-8 locale (both present on macOS and
//! every mainstream Linux distro).

#![allow(
    clippy::disallowed_methods, // External fixtures cannot use the private runtime helpers.
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_panics_doc
)]

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd as _, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ROWS: u16 = 24;
const COLS: u16 = 120;
/// Wide terminal for the daemon-backed live fixture, so a long CI hostname
/// can't wrap the short test input. See `LiveFixture::spawn_with`.
#[cfg(feature = "daemon")]
const LIVE_COLS: u16 = 220;
/// The chevron glyph used by the transient prompt collapse/rewrite.
const CHEVRON: char = '\u{276f}'; // ❯
/// Tail of the live (un-collapsed) prompt: the `$` prompt char followed
/// by the closing powerline arrow. Collapsed lines never contain it.
const LIVE_PROMPT_MARK: &str = "$ \u{e0b0}";
/// The cursor-position query the shell init sends in preexec/precmd.
const DSR_QUERY: &[u8] = b"\x1b[6n";
/// Fish ends its startup probes with a primary device attributes request.
const DA_QUERY: &[u8] = b"\x1b[0c";

/// How the emulated terminal answers DSR cursor-position queries.
#[derive(Clone, Copy)]
enum Dsr {
    /// Respond as fast as a local terminal emulator does.
    Immediate,
    /// Respond after a fixed delay, like tmux over a slow SSH link.
    /// Values above the init script's 300 ms `read -t` budget force the
    /// query-timeout path.
    Delayed(Duration),
    /// Leave one numbered query for the test to answer with `send`, so the
    /// reply is ordered against other terminal events rather than timed.
    /// All other queries get immediate replies.
    HoldQuery(usize),
    /// Never respond, like a terminal that doesn't implement DSR.
    Silent,
    /// Deliver the response one byte at a time with a gap between
    /// bytes, like a congested SSH link fragmenting packets.
    Fragmented(Duration),
    /// Prefix the response with a focus-in report (`ESC [ I`), like a
    /// terminal with focus events enabled when the user clicks into it
    /// mid-exchange.
    FocusNoise,
    /// Answer every query twice, like buggy emulators and some
    /// multiplexer/emulator stacks that double-report. The duplicate
    /// lingers in the input queue to poison the next exchange.
    DoubleResponse,
    /// Answer odd-numbered queries (preexec's) immediately and
    /// even-numbered ones (precmd's rewrite) after a delay past the
    /// 300 ms read budget — an emulator whose load spikes mid-cycle.
    /// Exercises the precmd-side straggler, which has no sweep point
    /// behind it before ZLE takes the terminal.
    AlternateDelayed(Duration),
    /// Hold a report until the next command's preexec query.
    /// Drop that query's report and answer subsequent queries normally.
    ReportOnNextQuery(usize),
    /// Answer every query with a fixed payload regardless of the true
    /// cursor position — a lying or malformed report from a broken
    /// emulator or intermediary.
    Static(&'static [u8]),
    /// Prefix the response with an SGR mouse report (`ESC [ < 0;5;6 M`),
    /// like a terminal with mouse reporting left enabled when the user
    /// clicks mid-exchange.
    MouseNoise,
}

/// Prompt-render mode for the spawned shell.
#[derive(Clone, Copy)]
enum Render {
    /// `CHEVRON_ASYNC` unset: every prompt renders synchronously.
    Sync,
    /// Synchronous, plus a PATH wrapper delaying every render — holds
    /// the post-precmd window (echo restored, ZLE not yet up) open so
    /// straggler-arrival races become deterministic.
    SyncDelayed(Duration),
    /// Legacy `CHEVRON_ASYNC=1` must still render synchronously.
    Async,
    /// `CHEVRON_ASYNC=1` plus a PATH wrapper delaying every render —
    /// exercise rapid prompt cycles with the retired setting.
    AsyncDelayed(Duration),
}

// A descendant can retain the slave after the shell exits. Wake the
// reader directly instead of relying on EOF from the terminal.
struct PtyReader {
    file: std::fs::File,
    stop: UnixStream,
}

impl PtyReader {
    fn new(master: &dyn portable_pty::MasterPty) -> (Self, UnixStream) {
        let (stop, wake) = UnixStream::pair().unwrap();
        // SAFETY: master keeps the descriptor alive while it is duplicated.
        let fd = unsafe { BorrowedFd::borrow_raw(master.as_raw_fd().unwrap()) };
        let file = std::fs::File::from(fd.try_clone_to_owned().unwrap());
        (Self { file, stop }, wake)
    }
}

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut fds = [self.file.as_raw_fd(), self.stop.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        loop {
            // SAFETY: both descriptors and the two pollfd entries outlive poll.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if fds[1].revents != 0 {
                return Ok(0);
            }
            return self.file.read(buf);
        }
    }
}

struct TerminalThreads {
    wake: UnixStream,
    stop: Option<mpsc::Sender<()>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl TerminalThreads {
    fn start(
        master: &dyn portable_pty::MasterPty,
        parser: &Arc<Mutex<vt100::Parser>>,
        raw: &Arc<Mutex<Vec<u8>>>,
        writer: Option<&Arc<Mutex<Box<dyn Write + Send>>>>,
        dsr: Dsr,
    ) -> Self {
        let (mut reader, wake) = PtyReader::new(master);
        let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
        let (stop, stopped) = mpsc::channel::<()>();
        let mut threads = Vec::new();
        if let Some(writer) = writer {
            let writer = Arc::clone(writer);
            threads.push(std::thread::spawn(move || {
                while let Ok((due, bytes)) = rx.recv() {
                    let delay = due.saturating_duration_since(Instant::now());
                    if stopped.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                        return;
                    }
                    let mut w = writer.lock().unwrap();
                    let _ = w.write_all(&bytes);
                    let _ = w.flush();
                }
            }));
        }
        let parser = Arc::clone(parser);
        let raw = Arc::clone(raw);
        threads.push(std::thread::spawn(move || {
            pump_output(&mut reader, &parser, &raw, dsr, &tx);
        }));
        Self {
            wake,
            stop: Some(stop),
            threads,
        }
    }
}

impl Drop for TerminalThreads {
    fn drop(&mut self) {
        self.stop.take();
        let _ = self.wake.shutdown(std::net::Shutdown::Both);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

struct Term {
    _threads: TerminalThreads,
    parser: Arc<Mutex<vt100::Parser>>,
    raw: Arc<Mutex<Vec<u8>>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    // Also keeps the master side of the PTY open for the reader thread.
    master: Box<dyn portable_pty::MasterPty>,
    home: tempfile::TempDir,
}

// ── screen helpers (free functions so wait_for predicates can use them) ─────

fn lines(screen: &vt100::Screen) -> Vec<String> {
    // Read the width off the screen, not the spawn-time constant — tests
    // may have resized the terminal.
    let cols = screen.size().1.get();
    screen
        .rows(0, cols)
        .map(|r| r.trim_end().to_string())
        .collect()
}

/// Rows that contain at least one chevron glyph. After N collapsed
/// commands there must be exactly N of these — one per command.
fn chevron_rows(screen: &vt100::Screen) -> Vec<String> {
    lines(screen)
        .into_iter()
        .filter(|l| l.contains(CHEVRON))
        .collect()
}

/// Total chevron glyphs on screen. Catches duplicates that land on the
/// same row (`❯ ❯ true`), which a row count alone would miss.
fn chevron_glyphs(screen: &vt100::Screen) -> usize {
    lines(screen)
        .iter()
        .map(|l| l.matches(CHEVRON).count())
        .sum()
}

/// Column of the last cell on `row` holding a visible glyph.
fn last_glyph_col(screen: &vt100::Screen, row: u16) -> Option<u16> {
    let cols = screen.size().1.get();
    (0..cols).rev().find(|&c| {
        screen
            .cell(row, c)
            .is_some_and(|cell| !cell.contents().is_empty() && cell.contents() != " ")
    })
}

/// ` N.Ns`-shaped duration-tag row (digits vary with scheduler
/// overshoot).
fn is_duration_tag(l: &str) -> bool {
    l.strip_prefix(' ')
        .and_then(|b| b.strip_suffix('s'))
        .and_then(|b| b.split_once('.'))
        .is_some_and(|(a, b)| {
            !a.is_empty()
                && a.chars().all(|c| c.is_ascii_digit())
                && !b.is_empty()
                && b.chars().all(|c| c.is_ascii_digit())
        })
}

/// The OSC 133 markers in `raw`, in stream order, one letter each
/// (`A`/`B` prompt bounds, `C` command start, `D` command end).
fn osc133_sequence(raw: &[u8]) -> String {
    let mut marks: Vec<(usize, char)> = Vec::new();
    for kind in ['A', 'B', 'C', 'D'] {
        let needle = format!("\x1b]133;{kind}").into_bytes();
        let mut start = 0;
        while let Some(pos) = find_subslice(&raw[start..], &needle) {
            marks.push((start + pos, kind));
            start += pos + needle.len();
        }
    }
    marks.sort_unstable();
    marks.into_iter().map(|(_, k)| k).collect()
}

fn last_nonempty(screen: &vt100::Screen) -> String {
    lines(screen)
        .into_iter()
        .rev()
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

/// The live prompt is painted and is the bottom-most content on screen.
fn prompt_ready(screen: &vt100::Screen) -> bool {
    last_nonempty(screen).contains(LIVE_PROMPT_MARK)
}

/// Longest proper query prefix that is a suffix of `pend` —
/// bytes we must hold back in case the query is split across reads.
fn query_prefix_holdback(pend: &[u8]) -> usize {
    (1..DSR_QUERY.len())
        .rev()
        .find(|&keep| pend.ends_with(&DSR_QUERY[..keep]) || pend.ends_with(&DA_QUERY[..keep]))
        .unwrap_or(0)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn count_subslices(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

/// These are integration tests of the *zsh* init; environments without
/// zsh (the nix build sandbox, minimal CI images) skip them — loudly —
/// instead of failing at PTY spawn.
fn zsh_available() -> bool {
    let ok = std::process::Command::new("zsh")
        .args(["-fc", "exit 0"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping PTY test: zsh not available on PATH");
    }
    ok
}

/// Reader-thread body: feeds shell output into the vt100 screen and
/// answers DSR queries with the cursor position *at the moment the query
/// arrives* — exactly what a real terminal reports — even when delivery
/// of the response is delayed.
fn pump_output(
    reader: &mut dyn Read,
    parser: &Mutex<vt100::Parser>,
    raw: &Mutex<Vec<u8>>,
    dsr: Dsr,
    tx: &mpsc::Sender<(Instant, Vec<u8>)>,
) {
    let mut buf = [0u8; 8192];
    let mut pend: Vec<u8> = Vec::new();
    let mut query_no: usize = 0;
    let mut held_report = None;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        raw.lock().unwrap().extend_from_slice(&buf[..n]);
        pend.extend_from_slice(&buf[..n]);
        loop {
            let cursor = find_subslice(&pend, DSR_QUERY);
            if let Some(i) = find_subslice(&pend, DA_QUERY)
                && cursor.is_none_or(|pos| i < pos)
            {
                let end = i + DA_QUERY.len();
                parser.lock().unwrap().process(&pend[..end]);
                pend.drain(..end);
                let _ = tx.send((Instant::now(), b"\x1b[?1;2c".to_vec()));
                continue;
            }
            if let Some(i) = cursor {
                let end = i + DSR_QUERY.len();
                let mut p = parser.lock().unwrap();
                p.process(&pend[..end]);
                let (row, col) = p.screen().cursor_position();
                drop(p);
                pend.drain(..end);
                query_no += 1;
                let resp = format!("\x1b[{};{}R", row + 1, col + 1).into_bytes();
                match dsr {
                    Dsr::Silent => {}
                    Dsr::Immediate => {
                        let _ = tx.send((Instant::now(), resp));
                    }
                    Dsr::Delayed(d) => {
                        let _ = tx.send((Instant::now() + d, resp));
                    }
                    Dsr::HoldQuery(query) => {
                        if query_no != query {
                            let _ = tx.send((Instant::now(), resp));
                        }
                    }
                    Dsr::Fragmented(step) => {
                        let mut due = Instant::now();
                        for b in resp {
                            due += step;
                            if tx.send((due, vec![b])).is_err() {
                                break;
                            }
                        }
                    }
                    Dsr::FocusNoise => {
                        let mut noisy = b"\x1b[I".to_vec();
                        noisy.extend_from_slice(&resp);
                        let _ = tx.send((Instant::now(), noisy));
                    }
                    Dsr::DoubleResponse => {
                        let _ = tx.send((Instant::now(), resp.clone()));
                        let _ = tx.send((Instant::now(), resp));
                    }
                    Dsr::AlternateDelayed(d) => {
                        let due = if query_no % 2 == 1 {
                            Instant::now()
                        } else {
                            Instant::now() + d
                        };
                        let _ = tx.send((due, resp));
                    }
                    Dsr::ReportOnNextQuery(query) => match query_no {
                        n if n == query => held_report = Some(resp),
                        n if n == query + 1 => {
                            let _ = tx.send((Instant::now(), held_report.take().unwrap()));
                        }
                        _ => {
                            let _ = tx.send((Instant::now(), resp));
                        }
                    },
                    Dsr::Static(payload) => {
                        let _ = tx.send((Instant::now(), payload.to_vec()));
                    }
                    Dsr::MouseNoise => {
                        let mut noisy = b"\x1b[<0;5;6M".to_vec();
                        noisy.extend_from_slice(&resp);
                        let _ = tx.send((Instant::now(), noisy));
                    }
                }
            } else {
                let keep = query_prefix_holdback(&pend);
                let feed = pend.len() - keep;
                if feed > 0 {
                    parser.lock().unwrap().process(&pend[..feed]);
                    pend.drain(..feed);
                }
                break;
            }
        }
    }
}

#[test]
fn terminal_teardown_joins_helpers_with_the_slave_still_open() {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let parser = Arc::new(Mutex::new(vt100::Parser::default()));
    let raw = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
    let threads =
        TerminalThreads::start(&*pair.master, &parser, &raw, Some(&writer), Dsr::Immediate);
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel();
        scope.spawn(move || {
            drop(threads);
            done.send(()).unwrap();
        });
        let result = wait.recv_timeout(Duration::from_secs(3));
        // Release a blocked read even if the wakeup regresses.
        drop(pair.slave);
        result.expect("terminal teardown waited for slave EOF");
    });
    assert_eq!(Arc::strong_count(&parser), 1);
    assert_eq!(Arc::strong_count(&writer), 1);
}

#[test]
fn fish_startup_query_can_span_reads_before_a_cursor_report() {
    let mut reader = b"\x1b[0".as_slice().chain(b"cAB\x1b[6n".as_slice());
    let parser = Mutex::new(vt100::Parser::default());
    let (tx, rx) = mpsc::channel();
    pump_output(
        &mut reader,
        &parser,
        &Mutex::new(Vec::new()),
        Dsr::Immediate,
        &tx,
    );
    let replies = rx.try_iter().map(|(_, bytes)| bytes).collect::<Vec<_>>();
    assert_eq!(replies, [b"\x1b[?1;2c".to_vec(), b"\x1b[1;3R".to_vec()]);
}

impl Term {
    /// Spawn `zsh -i` in a fresh PTY with a hermetic `$HOME` whose
    /// `.zshrc` is exactly the documented install line. The test-built
    /// chevron binary is first in `path`.
    fn spawn_zsh(dsr: Dsr) -> Self {
        Self::spawn_inner(dsr, ROWS, COLS, Render::Sync)
    }

    fn spawn_zsh_sized(dsr: Dsr, rows: u16, cols: u16) -> Self {
        Self::spawn_inner(dsr, rows, cols, Render::Sync)
    }

    /// Spawn with `CHEVRON_ASYNC=1`. `render_delay` installs a PATH
    /// wrapper that slows every `chevron prompt` render.
    fn spawn_zsh_async(dsr: Dsr, render_delay: Option<Duration>) -> Self {
        let render = match render_delay {
            Some(d) => Render::AsyncDelayed(d),
            None => Render::Async,
        };
        Self::spawn_inner(dsr, ROWS, COLS, render)
    }

    fn spawn_inner(dsr: Dsr, rows: u16, cols: u16, mode: Render) -> Self {
        Self::spawn_customized(dsr, rows, cols, mode, |_, _| {})
    }

    /// Spawn with a fixture hook: `customize(home, path_dirs)` runs
    /// after the default `.zshenv`/`.zshrc` are written and before zsh
    /// starts. Tests use it to overwrite `.zshrc` (keep
    /// `path=({path_dirs} $path)` so the test-built chevron wins over
    /// /etc/zshenv) or to pre-seed cache files under the hermetic home.
    #[allow(clippy::too_many_lines)]
    fn spawn_customized(
        dsr: Dsr,
        rows: u16,
        cols: u16,
        mode: Render,
        customize: impl FnOnce(&std::path::Path, &str),
    ) -> Self {
        let home = tempfile::TempDir::new().unwrap();
        // macOS tempdirs live behind a /var -> /private/var symlink;
        // canonicalize so $HOME matches what getcwd() reports and the
        // path segment renders as `~`.
        let home_path = home.path().canonicalize().unwrap();
        let bin_dir = std::path::Path::new(env!("CARGO_BIN_EXE_chevron"))
            .parent()
            .unwrap()
            .to_path_buf();

        // Skip /etc/zshrc & friends — only our fixture configures the
        // shell. (/etc/zshenv still runs; NO_RCS can't disable it.)
        std::fs::write(home_path.join(".zshenv"), "setopt no_global_rcs\n").unwrap();
        // Async render-delay wrapper: shadows the real binary on PATH
        // and sleeps before `prompt` renders, so a background refresh
        // reliably outlives the next prompt cycle.
        let mut path_dirs = bin_dir.display().to_string();
        if let Render::AsyncDelayed(delay) | Render::SyncDelayed(delay) = mode {
            use std::os::unix::fs::PermissionsExt;
            let wrapper_dir = home_path.join("wrapper-bin");
            std::fs::create_dir_all(&wrapper_dir).unwrap();
            let wrapper = wrapper_dir.join("chevron");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\n[ \"$1\" = prompt ] && sleep {}\nexec {}/chevron \"$@\"\n",
                    delay.as_secs_f64(),
                    bin_dir.display()
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&wrapper, perms).unwrap();
            path_dirs = format!("{} {}", wrapper_dir.display(), path_dirs);
        }
        // Prepend path *in .zshrc* so it wins over anything /etc/zshenv
        // (nix-darwin, etc.) prepends after CommandBuilder's env.
        std::fs::write(
            home_path.join(".zshrc"),
            format!("path=({path_dirs} $path)\neval \"$(chevron init zsh)\"\n"),
        )
        .unwrap();
        customize(&home_path, &path_dirs);

        let mut cmd = CommandBuilder::new("zsh");
        cmd.arg("-i");
        cmd.cwd(&home_path);
        cmd.env("HOME", &home_path);
        cmd.env("TERM", "xterm-256color");
        cmd.env("LANG", "en_US.UTF-8");
        cmd.env("LC_ALL", "en_US.UTF-8");
        cmd.env("CHEVRON_NO_DAEMON", "1");
        // Keep this isolated from any inherited opt-in. LiveFixture sets
        // CHEVRON_LIVE=1 explicitly in its .zshrc.
        cmd.env("CHEVRON_LIVE", "0");
        // The retired v1 prompt cache lived under XDG_RUNTIME_DIR and
        // init still removes leftovers there; point it at the test home
        // so tests never touch the developer's runtime directory.
        cmd.env("XDG_RUNTIME_DIR", &home_path);
        // The test shell must not talk to an enclosing tmux server
        // (rename-window would hit the developer's session) nor inherit
        // chevron knobs from the developer's environment.
        for var in [
            "TMUX",
            "TMUX_PANE",
            "ZDOTDIR",
            "CHEVRON_TRANSIENT",
            "CHEVRON_OSC133",
            "CHEVRON_ASYNC",
            "CHEVRON_CACHE_FILE",
            "CHEVRON_NOTICE",
            "CHEVRON_TRANSIENT_DURATION_MS",
            "CHEVRON_HISTORY",
        ] {
            cmd.env_remove(var);
        }
        if matches!(mode, Render::Async | Render::AsyncDelayed(_)) {
            cmd.env("CHEVRON_ASYNC", "1");
        }

        Self::start(cmd, home, rows, cols, dsr)
    }

    fn start(cmd: CommandBuilder, home: tempfile::TempDir, rows: u16, cols: u16, dsr: Dsr) -> Self {
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        let child = pair.slave.spawn_command(cmd).unwrap();
        // Close our copy of the slave so master reads EOF once zsh exits.
        drop(pair.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            std::num::NonZeroU16::new(rows).expect("rows"),
            std::num::NonZeroU16::new(cols).expect("cols"),
            200,
        )));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let threads = TerminalThreads::start(&*pair.master, &parser, &raw, Some(&writer), dsr);
        let term = Term {
            _threads: threads,
            parser,
            raw,
            writer,
            child,
            master: pair.master,
            home,
        };
        term.wait_for("initial prompt", prompt_ready);
        term
    }

    fn send(&self, s: &str) {
        let mut w = self.writer.lock().unwrap();
        w.write_all(s.as_bytes()).unwrap();
        w.flush().unwrap();
    }

    /// Type a command and press Enter (terminals send CR for Enter).
    fn send_line(&self, s: &str) {
        self.send(&format!("{s}\r"));
    }

    /// Resize the terminal the way a real emulator does: shrink/grow the
    /// rendered grid, then update the kernel winsize (which raises
    /// SIGWINCH in the foreground process group).
    fn resize(&self, rows: u16, cols: u16) {
        self.parser.lock().unwrap().screen_mut().set_size(
            std::num::NonZeroU16::new(rows).expect("rows"),
            std::num::NonZeroU16::new(cols).expect("cols"),
        );
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
    }

    /// Send a command line, then wait until it has collapsed to a `❯`
    /// row and the next live prompt is painted below it.
    fn run(&self, cmd_line: &str) {
        let before = self.with_screen(|s| chevron_rows(s).len());
        self.send_line(cmd_line);
        self.wait_for(
            &format!("`{cmd_line}` to collapse and reprompt"),
            move |s| chevron_rows(s).len() > before && prompt_ready(s),
        );
    }

    fn with_screen<T>(&self, f: impl FnOnce(&vt100::Screen) -> T) -> T {
        let p = self.parser.lock().unwrap();
        f(p.screen())
    }

    fn wait_for(&self, what: &str, pred: impl Fn(&vt100::Screen) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.with_screen(&pred) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\n{}",
                self.dump()
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Block until a process whose command line is exactly `cmd` runs as a
    /// direct child of the spawned zsh, i.e. the foreground command has
    /// been exec'd. Signals meant for the child (^Z) sent before that point
    /// are swallowed by zsh itself. The match must be exact (`-x`): the
    /// preexec history hook runs `chevron event cmd-start ... "sleep 30"`
    /// as a direct child too, and a substring match on that short-lived
    /// process returned before the real child existed, about one run in ten.
    fn wait_for_child(&self, cmd: &str) {
        let zsh_pid = self.child.process_id().expect("zsh pid").to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = std::process::Command::new("pgrep")
                .args(["-P", &zsh_pid, "-x", "-f", cmd])
                .output()
                .is_ok_and(|o| o.status.success() && !o.stdout.is_empty());
            if found {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for child {cmd:?}\n{}",
                self.dump()
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Like `wait_for`, but the predicate runs over the raw byte stream
    /// — for syncing on emissions that never change the rendered grid
    /// (OSC markers, DSR queries).
    fn wait_for_raw(&self, what: &str, pred: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if pred(&self.raw.lock().unwrap()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\n{}",
                self.dump()
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Wait until the shell has emitted nothing for `quiet` — used after
    /// latency tests so straggling DSR responses land before asserting.
    fn wait_settled(&self, quiet: Duration) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last_len = self.raw.lock().unwrap().len();
        let mut last_change = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(15));
            let len = self.raw.lock().unwrap().len();
            if len == last_len {
                if last_change.elapsed() >= quiet {
                    return;
                }
            } else {
                last_len = len;
                last_change = Instant::now();
            }
            assert!(
                Instant::now() < deadline,
                "output never settled\n{}",
                self.dump()
            );
        }
    }

    fn chevron_cell_color(&self, row: usize, line: &str) -> vt100::Color {
        let col = line.chars().position(|c| c == CHEVRON).unwrap();
        self.with_screen(|s| {
            s.cell(u16::try_from(row).unwrap(), u16::try_from(col).unwrap())
                .unwrap()
                .fgcolor()
        })
    }

    /// Foreground color of the chevron glyph on the given row.
    fn chevron_color_on_row(&self, row_text: &str) -> vt100::Color {
        let (row, line) = self
            .with_screen(lines)
            .into_iter()
            .enumerate()
            .find(|(_, l)| l == row_text)
            .unwrap_or_else(|| panic!("row {row_text:?} not on screen\n{}", self.dump()));
        self.chevron_cell_color(row, &line)
    }

    /// Foreground color of the chevron on the n-th (0-based) chevron row
    /// — for screens where several collapsed rows have identical text.
    fn chevron_color_on_nth(&self, n: usize) -> vt100::Color {
        let (row, line) = self
            .with_screen(lines)
            .into_iter()
            .enumerate()
            .filter(|(_, l)| l.contains(CHEVRON))
            .nth(n)
            .unwrap_or_else(|| panic!("fewer than {} chevron rows\n{}", n + 1, self.dump()));
        self.chevron_cell_color(row, &line)
    }

    /// Screen + escaped raw-byte tail, for failure messages. This is the
    /// place to look when a test fails: the grid shows *what* went wrong,
    /// the raw tail shows *which bytes* caused it.
    fn dump(&self) -> String {
        let grid = self
            .with_screen(lines)
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{i:2} |{l}"))
            .collect::<Vec<_>>()
            .join("\n");
        let raw = self.raw.lock().unwrap();
        let tail_start = raw.len().saturating_sub(600);
        let tail: String = String::from_utf8_lossy(&raw[tail_start..])
            .chars()
            .map(|c| if c == '\x1b' { '\u{241b}' } else { c }) // ␛
            .collect();
        format!("── screen ──\n{grid}\n── raw tail (\u{241b} = ESC) ──\n{tail}\n")
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Exercise the actual line editor with the test-built binary. Keep all
// startup files, history and cache paths inside this terminal's home.
fn shell_acceptance(shell: &str, promptvars: bool) {
    if std::process::Command::new(shell)
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(
            std::env::var_os("CHEVRON_REQUIRE_SHELLS").is_none(),
            "missing {shell}"
        );
        eprintln!("skipping PTY test: {shell} not available on PATH");
        return;
    }
    let home = tempfile::TempDir::new().unwrap();
    let dir = home.path().canonicalize().unwrap();
    // Keep the line under test independent of the runner's hostname.
    let config = dir.join("prompt.toml");
    std::fs::write(&config, "[segments]\norder = [\"path\", \"character\"]\n").unwrap();
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_chevron"))
        .parent()
        .unwrap();
    let mut cmd = CommandBuilder::new(shell);
    cmd.env_clear();
    cmd.cwd(&dir);
    cmd.env("HOME", &dir);
    cmd.env("CHEVRON_CONFIG", config);
    cmd.env("XDG_RUNTIME_DIR", &dir);
    cmd.env("XDG_CONFIG_HOME", dir.join("config"));
    cmd.env("CHEVRON_STATE_DIR", dir.join("state"));
    cmd.env("CHEVRON_SOCKET_DIR", dir.join("runtime"));
    cmd.env("CHEVRON_NO_DAEMON", "1");
    cmd.env("CHEVRON_HISTORY", "0");
    cmd.env("TERM", "xterm-256color");
    cmd.env("LANG", "en_US.UTF-8");
    cmd.env(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    );
    if shell == "bash" {
        // System-wide bashrc files can replace PATH before our rc runs.
        cmd.env("CHEVRON_TEST_BIN", bin);
        let rc = dir.join("bashrc");
        let mode = if promptvars { "-s" } else { "-u" };
        std::fs::write(
            &rc,
            format!("export PATH=\"$CHEVRON_TEST_BIN:$PATH\"\nshopt {mode} promptvars\neval \"$(chevron init bash)\"\n"),
        )
        .unwrap();
        cmd.args(["--noprofile", "--rcfile"]);
        cmd.arg(rc);
        cmd.arg("-i");
    } else {
        cmd.args([
            "--no-config",
            "-i",
            "-C",
            "set -g fish_greeting; chevron init fish | source",
        ]);
    }
    let term = Term::start(cmd, home, ROWS, COLS, Dsr::Immediate);
    term.send("echo cancelled > cancelled");
    term.wait_for("typed input", |s| last_nonempty(s).ends_with("> cancelled"));
    term.send("\x03");
    term.wait_for("full prompt after interrupt", |s| {
        prompt_ready(s) && last_nonempty(s).ends_with(LIVE_PROMPT_MARK)
    });
    term.send("echo resize-");
    term.wait_for("partial command", |s| last_nonempty(s).ends_with("resize-"));
    term.resize(ROWS, COLS - 12);
    term.send_line("ok");
    term.wait_for("intact command and fresh prompt after resize", |s| {
        lines(s).iter().any(|l| l == "resize-ok") && prompt_ready(s)
    });
    assert!(!dir.join("cancelled").exists(), "cancelled command ran");
    if shell == "fish" {
        term.send_line("echo 'open");
        term.send("quote");
        term.wait_for("incomplete input preserved", |s| {
            last_nonempty(s).ends_with("quote")
                && lines(s)
                    .iter()
                    .any(|l| l.contains(LIVE_PROMPT_MARK) && l.contains("'open"))
        });
        term.send_line("'");
        term.wait_for("completed multiline command", |s| {
            lines(s).windows(2).any(|pair| pair == ["open", "quote"]) && prompt_ready(s)
        });
    }
}

#[test]
fn bash_shell_acceptance_with_promptvars() {
    shell_acceptance("bash", true);
}

#[test]
fn bash_shell_acceptance_without_promptvars() {
    shell_acceptance("bash", false);
}

#[test]
fn fish_shell_acceptance() {
    shell_acceptance("fish", false);
}

const GREEN: vt100::Color = vt100::Color::Idx(2);
const RED: vt100::Color = vt100::Color::Idx(1);

// ── the invariant ────────────────────────────────────────────────────────────
// After running N commands, exactly N rows contain a chevron (one collapsed
// line per command), with exactly one glyph each. The live prompt never
// contains one. Every test below is some instantiation of this.

#[test]
fn builtin_collapses_to_single_chevron_line() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("true");
    t.wait_settled(Duration::from_millis(150));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(rows, vec!["\u{276f} true"], "{}", t.dump());
    assert_eq!(t.with_screen(chevron_glyphs), 1, "{}", t.dump());
}

#[test]
fn rewrite_colors_chevron_by_exit_status() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("true");
    t.run("false");
    t.wait_settled(Duration::from_millis(150));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec!["\u{276f} true", "\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        GREEN,
        "exit 0 chevron should be rewritten green\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} false"),
        RED,
        "exit 1 chevron should be rewritten red\n{}",
        t.dump()
    );
}

#[test]
fn repeated_builtins_collapse_one_row_each() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    for cmd in ["true", ":", "export CHEVRON_TEST_X=1", "cd /"] {
        t.run(cmd);
    }
    t.wait_settled(Duration::from_millis(150));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec![
            "\u{276f} true",
            "\u{276f} :",
            "\u{276f} export CHEVRON_TEST_X=1",
            "\u{276f} cd /",
        ],
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 4, "{}", t.dump());
}

#[test]
fn external_command_keeps_output_and_single_chevron() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // `env echo` forces an external process (unlike the echo builtin)
    // without hardcoding /bin/echo, which NixOS doesn't ship.
    t.run("env echo hello-from-pty");
    t.wait_settled(Duration::from_millis(150));

    let all = t.with_screen(lines);
    assert!(
        all.iter().any(|l| l == "hello-from-pty"),
        "command output should survive the rewrite\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} env echo hello-from-pty"],
        "{}",
        t.dump()
    );
}

/// Two commands typed faster than the shell can repaint: the second line
/// is sitting in the tty input queue while preexec/precmd run their DSR
/// exchanges for the first. This is the everyday "typed ahead after a
/// builtin" case.
///
/// Regression test: the DSR `read -d 'R'` used to consume the typed-ahead
/// `true\r` together with the cursor response — the second command never
/// executed and reappeared parked in the next edit buffer, and the
/// transcript showed precmd's response kernel-echoed as literal
/// `^[[2;1R`. The query helper now probes for pending input and skips
/// the exchange rather than racing the user's keystrokes: a command run
/// with typeahead behind it may keep a neutral chevron, but every typed
/// command must execute and collapse to exactly one row.
#[test]
fn rapid_consecutive_builtins_no_duplicates() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send("true\rtrue\r");
    t.wait_for("both commands to collapse and reprompt", |s| {
        chevron_rows(s).len() >= 2 && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(200));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec!["\u{276f} true", "\u{276f} true"],
        "each command must collapse to exactly one chevron row\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    let prompt = t.with_screen(last_nonempty);
    assert!(
        !prompt.contains(CHEVRON) && !prompt.contains('R'),
        "live prompt must not contain leaked chevrons or DSR fragments: {prompt:?}\n{}",
        t.dump()
    );
    // The second command's DSR exchange runs against an empty queue, so
    // its rewrite must still happen.
    assert_eq!(
        t.chevron_color_on_nth(1),
        GREEN,
        "second command's chevron should be color-corrected\n{}",
        t.dump()
    );
}

/// `echo` is the interesting builtin: unlike `true` it produces output,
/// so the cursor row moves between preexec's query and precmd's — the
/// rewrite math runs with a non-zero delta.
#[test]
fn builtin_echo_collapses_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("echo hi");
    t.wait_settled(Duration::from_millis(150));

    let all = t.with_screen(lines);
    assert!(
        all.iter().any(|l| l == "hi"),
        "echo output must survive the rewrite\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} echo hi"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} echo hi"),
        GREEN,
        "{}",
        t.dump()
    );
}

/// Output without a trailing newline leaves the cursor mid-row: the
/// precmd query and the rewrite's reposition must put the cursor back
/// where the command left it — row AND column — or zsh's partial-line
/// handling (the inverse `%` mark) paints over the output.
#[test]
fn builtin_echo_no_newline_keeps_partial_output() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("echo -n hi");
    t.wait_settled(Duration::from_millis(150));

    let all = t.with_screen(lines);
    assert!(
        // zsh appends its PROMPT_EOL_MARK (`%`) right after the partial
        // output, so the row reads `hi%`.
        all.iter().any(|l| l.starts_with("hi")),
        "partial-line output must not be stomped by the reposition\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} echo -n hi"],
        "{}",
        t.dump()
    );
}

/// Empty enters: accept-line collapses the prompt to a bare chevron but
/// preexec never fires (there is no command), so no DSR state must leak
/// into the next real command's rewrite.
#[test]
fn empty_enters_leave_bare_chevrons_and_no_stale_state() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send("\r");
    t.wait_for("first bare chevron", |s| {
        chevron_rows(s).len() == 1 && prompt_ready(s)
    });
    t.send("\r");
    t.wait_for("second bare chevron", |s| {
        chevron_rows(s).len() == 2 && prompt_ready(s)
    });
    t.run("true");
    t.wait_settled(Duration::from_millis(150));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f}", "\u{276f}", "\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(2),
        GREEN,
        "the real command after empty enters must still be rewritten\n{}",
        t.dump()
    );
}

/// `clear` moves the cursor ABOVE the saved row (negative delta): the
/// rewrite must be skipped, leaving a clean screen with just the prompt.
#[test]
fn clear_builtin_skips_rewrite_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("true");
    t.send_line("clear");
    t.wait_for("screen cleared back to a lone prompt", |s| {
        chevron_rows(s).is_empty() && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(150));

    let all = t.with_screen(lines);
    assert!(
        all[0].contains(LIVE_PROMPT_MARK),
        "prompt must be at the top after clear\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_glyphs),
        0,
        "no rewrite may resurrect a chevron after clear\n{}",
        t.dump()
    );
}

/// Output that scrolls the saved row off-screen: the scroll guards must
/// skip the rewrite entirely — a rewrite here would paint a chevron into
/// the middle of the output.
#[test]
fn scrolling_output_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // Not run(): the collapsed row scrolls off-screen, so waiting for a
    // chevron row would never succeed. Wait on the output tail instead.
    t.send_line("print -l {1..40}");
    t.wait_for("output to finish and reprompt", |s| {
        lines(s).iter().any(|l| l == "40") && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(150));

    let all = t.with_screen(lines);
    // The collapsed line scrolled off; every chevron-free row is either
    // a number from the output or blank, and no chevron was painted into
    // the output.
    assert_eq!(
        t.with_screen(chevron_glyphs),
        0,
        "rewrite must not paint into scrolled output\n{}",
        t.dump()
    );
    assert!(
        all.iter().any(|l| l == "40"),
        "output tail must be visible\n{}",
        t.dump()
    );
}

/// A command issued from the bottom row of the screen: the collapse
/// itself scrolls, so `R_saved` sits at the screen edge and the guards
/// must leave the chevron neutral rather than rewrite a wrong row.
#[test]
fn command_from_bottom_row_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // Park the prompt on the bottom row.
    t.run("print -l {1..21}");
    t.run("true");
    t.wait_settled(Duration::from_millis(150));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec!["\u{276f} print -l {1..21}", "\u{276f} true"],
        "exactly one chevron row per command, no duplicates\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        vt100::Color::Default,
        "bottom-row command must stay neutral (rewrite skipped)\n{}",
        t.dump()
    );
}

/// Input wider than the terminal wraps the collapsed line across two
/// rows.
///
/// Regression test: the rewrite used to target only R_saved-1 — the
/// wrap REMAINDER row, not the chevron's row — erasing the remainder,
/// re-painting the full command there (wrapping over the next-prompt
/// row), and leaving the original chevron row untouched: two chevron
/// rows on screen. On an 80-column terminal any command past ~78 chars
/// triggered it. The rewrite now measures the wrapped span and erases
/// all of it.
#[test]
fn wrapped_input_line_no_duplicate_chevrons() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // `:` ignores its arguments; `❯ : ` (4 cells) + 148 `x`s = 152
    // cells, wrapping a 120-column screen onto a second row.
    let long = format!(": {}", "x".repeat(148));
    t.run(&long);
    t.wait_settled(Duration::from_millis(150));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec![format!("\u{276f} : {}", "x".repeat(116))],
        "a wrapped command must collapse to a single chevron row\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 1, "{}", t.dump());
    // The wrap remainder re-wraps onto the row below, intact.
    let all = t.with_screen(lines);
    assert_eq!(
        all[1],
        "x".repeat(32),
        "wrap remainder must survive the rewrite\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(0),
        GREEN,
        "wrapped command's chevron must still be color-corrected\n{}",
        t.dump()
    );
    let prompt = t.with_screen(last_nonempty);
    assert!(
        prompt.contains(LIVE_PROMPT_MARK),
        "live prompt must be intact below the wrapped line\n{}",
        t.dump()
    );
}

/// Resize while sitting at the prompt: ZLE handles SIGWINCH itself and
/// repaints; the next command cycle runs entirely under the new
/// geometry, so the rewrite must keep working.
#[test]
fn resize_at_prompt_keeps_rewrite_working() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("true");
    t.resize(24, 80);
    t.wait_settled(Duration::from_millis(300));
    t.run("false");
    t.wait_settled(Duration::from_millis(150));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        RED,
        "post-resize cycle must still color-correct\n{}",
        t.dump()
    );
}

// The marker can only appear after preexec saved its geometry. Keep the
// command running until the test has changed the kernel winsize.
const RESIZE_BARRIER: &str = r"printf '\e]9;running\a'; while [[ ! -f ~/go ]]; do sleep 0.01; done";

fn resize_while_running(t: &Term, rows: u16, cols: u16) {
    t.wait_for_raw("command started after preexec", |raw| {
        find_subslice(raw, b"\x1b]9;running\x07").is_some()
    });
    t.resize(rows, cols);
    std::fs::write(t.home.path().join("go"), "").unwrap();
}

/// Resize while a command is RUNNING: every coordinate saved in preexec
/// is now meaningless (reflowing terminals rewrap the transient to a
/// different row entirely), and recomputing the wrap span under the new
/// width makes the erase loop eat rows it never painted — here, the
/// previous command's collapsed line. The rewrite must detect the
/// geometry change and skip.
#[test]
fn resize_during_command_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // Sentinel: a collapsed row sitting directly above the transient.
    t.run("true");
    // Wide enough to wrap at 120 cols (2 rows) — and at the post-resize
    // 60 cols the naive span recompute says 3 rows, one of which is the
    // sentinel.
    let wide = format!("{}; : {}", RESIZE_BARRIER, "x".repeat(75));
    t.send_line(&wide);
    resize_while_running(&t, 24, 60);
    t.wait_for("reprompt after mid-command resize", prompt_ready);
    t.wait_settled(Duration::from_millis(200));

    let all = t.with_screen(lines);
    assert!(
        all.iter().any(|l| l == "\u{276f} true"),
        "rewrite after a resize must not erase rows it never painted\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_glyphs),
        2,
        "one chevron per command, no duplicates\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        vt100::Color::Default,
        "geometry changed mid-command: rewrite must skip, chevron stays neutral\n{}",
        t.dump()
    );
}

/// Rows-only resize while a command is RUNNING (cols unchanged): the
/// other half of the `$COLUMNS:$LINES` geometry guard. Terminals that
/// bottom-anchor on shrink move every saved row; the guard must treat a
/// LINES change exactly like a COLUMNS change and skip the rewrite.
#[test]
fn rows_only_resize_during_command_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // Sentinel above the transient, as in the cols-resize test.
    t.run("true");
    t.send_line(RESIZE_BARRIER);
    resize_while_running(&t, 16, COLS);
    t.wait_for("reprompt after mid-command resize", prompt_ready);
    t.wait_settled(Duration::from_millis(200));

    assert!(
        t.with_screen(lines).iter().any(|l| l == "\u{276f} true"),
        "a rows-only resize must not displace or erase earlier rows\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_glyphs),
        2,
        "one chevron per command, no duplicates\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        vt100::Color::Default,
        "height changed mid-command: rewrite must skip, chevron stays neutral\n{}",
        t.dump()
    );
}

#[test]
fn resize_during_precmd_cursor_query_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    for (rows, cols) in [(ROWS, COLS), (ROWS, 60), (16, COLS)] {
        let t = Term::spawn_customized(
            // Each command queries in preexec and precmd: hold the second
            // command's precmd reply until the resize is done.
            Dsr::HoldQuery(4),
            ROWS,
            COLS,
            Render::Sync,
            |home, _| {
                // Emit a cursor-neutral marker only when the query yields a
                // usable reply, so a timeout cannot make this test pass.
                // The held query gets a wider read budget, because a loaded
                // machine can spend 300 ms before the resize. If the budget
                // is no longer found, no marker is defined and the test fails.
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(home.join(".zshrc"))
                    .unwrap()
                    .write_all(
                        br#"
[[ "$functions[_chevron_query_row]" == *'_chevron_read_report $fd 0.3 '* ]] || return
functions[_chevron_query_row]="${functions[_chevron_query_row]/ 0.3 / \$_chevron_test_budget }"
functions -c _chevron_query_row _chevron_test_query_row
typeset -gi _chevron_test_precmds=0
_chevron_query_row() {
    local _chevron_test_budget=0.3
    [[ "$1" == 30 ]] && (( ++_chevron_test_precmds == 2 )) && _chevron_test_budget=10
    _chevron_test_query_row "$@"
    if [[ "$1" == 30 && -n "$REPLY" ]]; then
        printf '\e]9;chevron-test-dsr-reply:%d:%d\a' "$COLUMNS" "$LINES"
    fi
}
"#,
                    )
                    .unwrap();
            },
        );

        t.run("true");
        let editor_start = b"\x1b[?2004h";
        t.wait_for_raw("editor after the sentinel command", |raw| {
            count_subslices(raw, editor_start) >= 2
        });
        let (queries, editors) = {
            let raw = t.raw.lock().unwrap();
            (
                count_subslices(&raw, DSR_QUERY),
                count_subslices(&raw, editor_start),
            )
        };
        t.send_line(&format!(": {}; false", "x".repeat(133)));
        t.wait_for_raw("precmd cursor query", |raw| {
            count_subslices(raw, DSR_QUERY) >= queries + 2
        });
        // One row for `true`, two for the wrapped command.
        t.wait_for("cursor below the wrapped command", |s| {
            s.cursor_position() == (3, 0)
        });
        let boundary = t.raw.lock().unwrap().len();
        let resized = (rows, cols) != (ROWS, COLS);
        if resized {
            t.resize(rows, cols);
        }
        t.send("\x1b[4;1R");
        let reply = format!("\x1b]9;chevron-test-dsr-reply:{cols}:{rows}\x07");
        t.wait_for_raw("a valid cursor report under the current geometry", |raw| {
            find_subslice(&raw[boundary..], reply.as_bytes()).is_some()
        });
        t.wait_for_raw("editor after the cursor report", |raw| {
            count_subslices(raw, editor_start) > editors
        });

        let rewrote = find_subslice(&t.raw.lock().unwrap()[boundary..], b"\x1b[2K\x1b[B").is_some();
        assert_eq!(
            rewrote,
            !resized,
            "unexpected rewrite at {cols}x{rows}\n{}",
            t.dump()
        );
        assert!(
            t.with_screen(lines).iter().any(|line| line == "❯ true"),
            "the preceding command must survive\n{}",
            t.dump()
        );
        let expected_color = if resized { vt100::Color::Default } else { RED };
        assert_eq!(t.chevron_color_on_nth(1), expected_color, "{}", t.dump());
    }
}

#[test]
fn late_report_from_previous_command_preserves_scrollback() {
    if !zsh_available() {
        return;
    }
    for missed in [1, 2] {
        let t = Term::spawn_zsh(Dsr::ReportOnNextQuery(missed));
        t.run("echo first-output");
        assert_eq!(count_subslices(&t.raw.lock().unwrap(), DSR_QUERY), missed);
        t.run("echo second-output");
        t.run("echo third-output");
        let screen = t.with_screen(lines);
        for expected in [
            "❯ echo first-output",
            "first-output",
            "❯ echo second-output",
            "second-output",
            "❯ echo third-output",
            "third-output",
        ] {
            assert!(
                screen.iter().any(|line| line == expected),
                "query {missed} timed out, missing {expected:?}\n{}",
                t.dump()
            );
        }
        assert_eq!(count_subslices(&t.raw.lock().unwrap(), DSR_QUERY), missed);
    }
}

fn hold_cursor_report(query: usize) -> Term {
    Term::spawn_customized(
        Dsr::HoldQuery(query),
        ROWS,
        COLS,
        Render::Sync,
        |home, _| {
            // Only widen the late-reply drain for the test driver. Leave
            // the initial read and the duplicate-report drain untouched.
            std::fs::OpenOptions::new()
                .append(true)
                .open(home.join(".zshrc"))
                .unwrap()
                .write_all(
                    br#"
functions -c _chevron_drain_reports _test_drain_reports
_chevron_drain_reports() {
    if [[ "$2" == 30 ]]; then
        printf '\e]9;chevron-test-drain\a'
        _test_drain_reports "$1" 1000
    else
        _test_drain_reports "$@"
    fi
}
"#,
                )
                .unwrap();
        },
    )
}

fn reply_during_drain(t: &Term, row: usize) {
    t.wait_for_raw("late cursor report drain", |raw| {
        find_subslice(raw, b"\x1b]9;chevron-test-drain\x07").is_some()
    });
    t.send(&format!("\x1b[{row};1R"));
}

#[test]
fn cursor_reports_resume_after_the_late_reply_is_drained() {
    if !zsh_available() {
        return;
    }
    for missed in [1, 2] {
        // A fixed delay from the query can expire before Zsh even starts
        // its read. Hold the reply until the real read has timed out.
        let t = hold_cursor_report(missed);
        t.send_line("echo first-output");
        // Preexec sampled row 2, precmd sampled row 3 after the echo.
        reply_during_drain(&t, missed + 1);
        t.wait_for("prompt after the late report", |s| {
            chevron_rows(s).len() == 1 && prompt_ready(s)
        });
        t.run("echo second-output");
        assert_eq!(
            t.chevron_color_on_nth(0),
            vt100::Color::Default,
            "{}",
            t.dump()
        );
        assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
        assert_eq!(
            count_subslices(&t.raw.lock().unwrap(), DSR_QUERY),
            missed + 2
        );
    }
}

/// A full prompt WIDER than the terminal: deep working directories wrap
/// the live prompt onto further rows (an everyday case in narrow
/// splits, which the rest of the suite avoids by construction). The
/// collapse must erase the whole wrapped prompt, the rewrite must not
/// disturb rows above, and no prompt fragment (powerline arrows) may
/// survive above the live prompt.
#[test]
fn wrapped_full_prompt_collapses_and_rewrites_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_customized(Dsr::Immediate, ROWS, 40, Render::Sync, |home, _| {
        std::fs::create_dir_all(
            home.join("longdirectoryname1/longdirectoryname2/longdirectoryname3"),
        )
        .unwrap();
    });
    t.run("cd long*1/long*2/long*3");
    t.run("true");
    t.run("false");
    t.wait_settled(Duration::from_millis(200));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec![
            "\u{276f} cd long*1/long*2/long*3",
            "\u{276f} true",
            "\u{276f} false",
        ],
        "every cycle must collapse to one row despite the wrapped prompt\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 3, "{}", t.dump());
    assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
    assert_eq!(t.chevron_color_on_nth(2), RED, "{}", t.dump());
    // Powerline arrows may only exist in the live prompt at the bottom:
    // a stray arrow above the last chevron row is a leftover fragment
    // of a wrapped prompt the collapse failed to erase.
    let all = t.with_screen(lines);
    let last_chevron = all
        .iter()
        .rposition(|l| l.contains(CHEVRON))
        .expect("chevron rows exist");
    let stray = all
        .iter()
        .enumerate()
        .find(|(i, l)| *i <= last_chevron && l.contains('\u{e0b0}'));
    assert!(
        stray.is_none(),
        "prompt fragment above the live prompt: {stray:?}\n{}",
        t.dump()
    );
}

/// A congested link delivering the DSR response one byte at a time
/// (~25 ms apart, well inside the 300 ms budget): the exchange must
/// still complete and the rewrite must happen.
#[test]
fn fragmented_dsr_response_still_rewrites() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Fragmented(Duration::from_millis(25)));
    t.run("true");
    t.wait_settled(Duration::from_millis(400));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        GREEN,
        "fragmented response must still complete the rewrite\n{}",
        t.dump()
    );
}

/// A focus-in report (`ESC [ I`) lands ahead of the DSR response — a
/// terminal with focus events enabled while the user clicks into it.
/// The parser must take the LAST CSI in the buffer and validate the row
/// is numeric; parsing the first CSI fed `I\e[5` into zsh arithmetic
/// and printed a math error at the prompt.
#[test]
fn focus_event_during_dsr_exchange_is_harmless() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::FocusNoise);
    t.run("true");
    t.wait_settled(Duration::from_millis(150));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        GREEN,
        "the real response follows the noise and must still be used\n{}",
        t.dump()
    );
    let all = t.with_screen(lines);
    assert!(
        !all.iter()
            .any(|l| l.contains("bad math") || l.contains("expression")),
        "no zsh arithmetic errors may leak to the screen\n{}",
        t.dump()
    );
}

/// An SGR mouse report (`ESC [ < 0;5;6 M`) lands ahead of the response —
/// mouse reporting left enabled while the user clicks mid-exchange. The
/// last-CSI parse must still find the real row (the rewrite fires), and
/// the ESC-led noise must be dropped, never re-injected as typeahead.
#[test]
fn mouse_report_noise_during_dsr_exchange_is_harmless() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::MouseNoise);
    t.run("false");
    t.wait_settled(Duration::from_millis(150));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} false"),
        RED,
        "the real response follows the mouse noise and must still be used\n{}",
        t.dump()
    );
    assert!(
        !t.with_screen(lines).iter().any(|l| l.contains("0;5;6")),
        "mouse-report bytes must never surface as text\n{}",
        t.dump()
    );
}

/// An emulator that reports a wildly wrong cursor row (999 on a 24-row
/// screen). The range guards must reject the lie on every cycle: the
/// rewrite skips honestly, nothing lands off-screen, and the shell
/// stays fully usable.
#[test]
fn lying_dsr_row_skips_rewrite_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Static(b"\x1b[999;1R"));
    t.run("true");
    t.run("echo after");
    t.wait_settled(Duration::from_millis(200));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} echo after"],
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert!(
        t.with_screen(lines).iter().any(|l| l == "after"),
        "output must survive\n{}",
        t.dump()
    );
    for n in 0..2 {
        assert_eq!(
            t.chevron_color_on_nth(n),
            vt100::Color::Default,
            "a lying row must be rejected, chevron stays neutral\n{}",
            t.dump()
        );
    }
}

/// A malformed DSR response with an empty row field (`ESC [ ; 1 R`).
/// The numeric validation must reject it — no row learned, rewrite
/// skipped, no garbage re-injected into the edit buffer.
#[test]
fn malformed_dsr_response_degrades_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Static(b"\x1b[;1R"));
    t.run("true");
    t.run("echo after");
    t.wait_settled(Duration::from_millis(200));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} echo after"],
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert!(
        t.with_screen(lines).iter().any(|l| l == "after"),
        "output must survive\n{}",
        t.dump()
    );
    for n in 0..2 {
        assert_eq!(
            t.chevron_color_on_nth(n),
            vt100::Color::Default,
            "a rowless response must be rejected, chevron stays neutral\n{}",
            t.dump()
        );
    }
    assert!(t.with_screen(prompt_ready), "{}", t.dump());
}

/// Wide (CJK) characters count two cells each: the wrap-span math must
/// measure display cells, not chars or bytes, or the erase loop misses
/// rows. `❯ : ` (4) + 70 × あ (140) = 144 cells → 2 rows at 120 cols.
#[test]
fn wide_char_wrapped_input_rewrites_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    let cmd = format!(": {}", "\u{3042}".repeat(70));
    t.run(&cmd);
    t.wait_settled(Duration::from_millis(150));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec![format!("\u{276f} : {}", "\u{3042}".repeat(58))],
        "wide-char command must collapse to one chevron row\n{}",
        t.dump()
    );
    let all = t.with_screen(lines);
    assert_eq!(
        all[1],
        "\u{3042}".repeat(12),
        "wide-char wrap remainder must survive the rewrite\n{}",
        t.dump()
    );
    assert_eq!(t.chevron_color_on_nth(0), GREEN, "{}", t.dump());
}

/// Zero-width characters without `COMBINING_CHARS`: ZLE paints U+0301 as
/// a visible `<0301>` widget (six cells), so the collapsed line's
/// on-screen span no longer matches the `${(m)#}` cell math — a rewrite
/// erased one row of a five-row span and left duplicated chevrons.
///
/// Regression test: the rewrite must detect zero-width input and skip
/// honestly (neutral chevron), leaving ZLE's own painting untouched.
#[test]
fn zero_width_input_without_combining_chars_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("echo guard");
    // 100 combining pairs: 100 cells composed, but ZLE widgets them at
    // seven cells a pair here, wrapping the collapsed line to 5+ rows.
    let cmd = format!(": {}", "e\u{301}".repeat(100));
    t.run(&cmd);
    t.wait_settled(Duration::from_millis(200));

    assert!(
        t.with_screen(lines).iter().any(|l| l == "guard"),
        "the previous command's output must survive\n{}",
        t.dump()
    );
    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows.len(),
        2,
        "one chevron row per command (wrap continuations carry none)\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert_eq!(
        t.chevron_color_on_nth(1),
        vt100::Color::Default,
        "unknowable span must skip the rewrite, not repaint over it\n{}",
        t.dump()
    );
    assert!(t.with_screen(prompt_ready), "{}", t.dump());
}

/// ZWJ emoji without `COMBINING_CHARS`: same widget hazard as above
/// (U+200D paints as `<200d>`), plus emoji widths are where wcwidth
/// implementations disagree most. Pins the honest skip and what must
/// hold under EVERY width opinion: one chevron row per command,
/// neighbor rows intact, no duplicate glyphs.
#[test]
fn zwj_emoji_input_keeps_neighbor_rows_intact() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("echo guard");
    let cmd = format!(": {}", "\u{1f469}\u{200d}\u{1f4bb}".repeat(20));
    t.run(&cmd);
    t.wait_settled(Duration::from_millis(200));

    assert!(
        t.with_screen(lines).iter().any(|l| l == "guard"),
        "the previous command's output must survive\n{}",
        t.dump()
    );
    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows.len(),
        2,
        "one chevron row per command, whatever the width opinion\n{}",
        t.dump()
    );
    assert!(
        rows[1].contains('\u{1f469}'),
        "the emoji line's collapsed row must carry the input\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert_eq!(
        t.chevron_color_on_nth(1),
        vt100::Color::Default,
        "zero-width ZWJ makes the span unknowable — skip honestly\n{}",
        t.dump()
    );
    assert!(t.with_screen(prompt_ready), "{}", t.dump());
}

/// With `setopt combining_chars` (the macOS default), ZLE trusts the
/// terminal to compose zero-width characters: the painted span matches
/// the `${(m)#}` cell math and the rewrite proceeds. Composed input
/// collapses to ONE row and color-corrects without touching neighbors —
/// this is also the test that bites if the span math regresses from
/// display cells to characters or bytes (200 chars / 300 bytes here vs
/// 100 cells: an over-count erases the `guard` row above).
#[test]
fn combining_chars_option_composes_and_rewrites_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_customized(Dsr::Immediate, ROWS, COLS, Render::Sync, |home, path| {
        std::fs::write(
            home.join(".zshrc"),
            format!("path=({path} $path)\nsetopt combining_chars\neval \"$(chevron init zsh)\"\n"),
        )
        .unwrap();
    });
    t.run("echo guard");
    let cmd = format!(": {}", "e\u{301}".repeat(100));
    t.run(&cmd);
    t.wait_settled(Duration::from_millis(200));

    assert!(
        t.with_screen(lines).iter().any(|l| l == "guard"),
        "an over-counted span erases the previous output — it must survive\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec![
            "\u{276f} echo guard".to_string(),
            format!("\u{276f} : {}", "e\u{301}".repeat(100)),
        ],
        "composed input must collapse to a single row\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert_eq!(
        t.chevron_color_on_nth(1),
        GREEN,
        "with matching width models the rewrite must fire\n{}",
        t.dump()
    );
}

/// Ctrl-C on a half-typed line: the accept-line widget never runs, so
/// nothing collapses and no DSR state is saved; the abandoned line must
/// not leave chevrons or confuse the next real command.
#[test]
fn ctrl_c_aborts_typed_line_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send("echo oops");
    t.wait_for("typed text to echo", |s| {
        lines(s).iter().any(|l| l.contains("echo oops"))
    });
    t.send("\x03");
    // The half-typed line itself ends in a live prompt, so prompt_ready
    // alone holds before zsh has handled the interrupt; wait for a new
    // prompt line that no longer carries the aborted text.
    t.wait_for("fresh prompt after interrupt", |s| {
        prompt_ready(s) && !last_nonempty(s).contains("echo oops")
    });
    t.run("true");
    t.wait_settled(Duration::from_millis(150));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "the aborted line must not collapse or duplicate\n{}",
        t.dump()
    );
    assert!(
        !t.with_screen(lines).iter().any(|l| l == "oops"),
        "the aborted command must not run\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        GREEN,
        "{}",
        t.dump()
    );
}

/// Ctrl-C arriving in the same instant as Enter — the interrupt byte
/// lands inside the preexec DSR exchange. Whatever zsh does with the
/// interrupt, the screen must stay clean: no `^C` re-injected into the
/// next edit buffer, no chevron duplicates, and the shell must remain
/// fully usable.
#[test]
fn ctrl_c_racing_the_dsr_exchange_is_harmless() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send("true\r\x03");
    // The original prompt can still be visible before Zsh reads the input.
    t.wait_for_raw("editor after interrupted cycle", |raw| {
        count_subslices(raw, b"\x1b[?2004h") >= 2
    });
    t.wait_for("prompt after interrupted cycle", prompt_ready);

    assert!(
        t.with_screen(chevron_glyphs) <= 1,
        "at most the collapsed `true` may carry a chevron\n{}",
        t.dump()
    );
    // The shell must still work, with no leftover control bytes in the
    // edit buffer.
    t.run("echo after");
    let all = t.with_screen(lines);
    assert!(
        all.iter().any(|l| l == "after"),
        "shell must remain usable after the race\n{}",
        t.dump()
    );
    assert!(
        all.iter()
            .all(|l| !l.contains("\u{2403}") && !l.contains("^C\u{276f}")),
        "no control-byte garbage may persist\n{}",
        t.dump()
    );
}

/// A full-screen application (vim, less): enters the alternate screen,
/// draws, and leaves. The cursor is restored on exit, so the rewrite
/// must work exactly as for a no-output builtin — and nothing from the
/// alternate screen may bleed into the main one.
#[test]
fn alt_screen_app_restores_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send_line("printf '\\e[?1049h\\e[2J\\e[HFULLSCREEN'; sleep 0.6; printf '\\e[?1049l'");
    t.wait_for("app to enter the alternate screen", |s| {
        s.alternate_screen() && lines(s).iter().any(|l| l == "FULLSCREEN")
    });
    t.wait_for("app to leave the alternate screen", |s| {
        !s.alternate_screen() && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(200));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows.len(),
        1,
        "one collapsed row, no duplicates\n{}",
        t.dump()
    );
    assert!(
        rows[0].contains("1049h"),
        "collapsed row should show the typed command\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(0),
        GREEN,
        "rewrite must work after an alt-screen round trip\n{}",
        t.dump()
    );
    // The typed command itself contains the word; only rows BESIDES the
    // collapsed command line count as bleed.
    assert!(
        !t.with_screen(lines)
            .iter()
            .filter(|l| !l.contains(CHEVRON))
            .any(|l| l.contains("FULLSCREEN")),
        "alternate-screen content must not bleed into the main screen\n{}",
        t.dump()
    );
}

/// A bracketed paste (terminal wraps pasted text in `ESC[200~ … 201~`)
/// followed by Enter: ZLE strips the markers, the buffer collapses and
/// rewrites like typed input.
#[test]
fn bracketed_paste_collapses_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send("\x1b[200~echo pasted-text\x1b[201~");
    t.wait_for("paste to land in the buffer", |s| {
        lines(s).iter().any(|l| l.contains("echo pasted-text"))
    });
    t.send("\r");
    t.wait_for("pasted command to collapse and run", |s| {
        chevron_rows(s).len() == 1 && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(150));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} echo pasted-text"],
        "{}",
        t.dump()
    );
    assert!(
        t.with_screen(lines).iter().any(|l| l == "pasted-text"),
        "pasted command must execute\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} echo pasted-text"),
        GREEN,
        "{}",
        t.dump()
    );
}

/// A buggy emulator answering every DSR query twice: the duplicate
/// response lingers in the input queue. The pending-input probe must
/// notice it on the next exchange and skip rather than read a stale
/// row — the wrong-row-rewrite class of bug.
#[test]
fn double_responding_terminal_degrades_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::DoubleResponse);
    t.run("true");
    t.wait_settled(Duration::from_millis(300));
    t.run("false");
    t.wait_settled(Duration::from_millis(300));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} false"],
        "each command exactly one chevron row, no wrong-row rewrites\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    let prompt = t.with_screen(last_nonempty);
    assert!(
        prompt.contains(LIVE_PROMPT_MARK),
        "stray duplicate responses must not garble the prompt: {prompt:?}\n{}",
        t.dump()
    );
}

/// Ctrl-Z suspend and `fg` resume: two full prompt cycles wrap around a
/// job-control state change; the suspended job's collapsed row must not
/// duplicate or get rewritten onto the job-control message.
#[test]
fn suspend_resume_cycle_keeps_rows_intact() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send_line("sleep 30");
    t.wait_for("command to collapse and start", |s| {
        chevron_rows(s).len() == 1
    });
    // The collapse paints before preexec hands the terminal to the
    // child; ^Z must hit the CHILD's process group. Sent during the
    // preexec->child handoff it reaches zsh, which ignores TSTP, so the
    // sleep runs on and the suspend never happens; a fixed delay lost that
    // race about one run in five on a loaded machine. Wait for the exec'd
    // child, then send once. Detect the stop in the RAW stream, not the
    // grid (chevron-knh): the transient redraw that follows the stop wipes
    // "suspended" off the screen within a frame, so a grid match can miss
    // it entirely.
    t.wait_for_child("sleep 30");
    // Second layer: if a ^Z is still eaten by a late handoff, re-send after
    // a bounded wait. Raw-stream detection lands within a poll of the stop,
    // so a re-send cannot reach an idle prompt and self-insert.
    let suspend_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        t.send("\x1a"); // Ctrl-Z
        let attempt = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < attempt {
            if find_subslice(&t.raw.lock().unwrap(), b"suspended").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        if find_subslice(&t.raw.lock().unwrap(), b"suspended").is_some() {
            break;
        }
        assert!(
            Instant::now() < suspend_deadline,
            "sleep never suspended after repeated ^Z\n{}",
            t.dump()
        );
    }
    t.wait_for("prompt after suspend", prompt_ready);
    // Resume in the foreground. The "continued"/"running" job-control
    // notice is just as fleeting as "suspended", so match it in the raw
    // stream too rather than the grid.
    t.send_line("fg");
    t.wait_for_raw("job to resume in the foreground", |raw| {
        find_subslice(raw, b"continued").is_some() || find_subslice(raw, b"running").is_some()
    });
    t.send("\x03"); // kill the resumed sleep
    t.wait_for("prompt after killing resumed job", prompt_ready);
    t.wait_settled(Duration::from_millis(200));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec!["\u{276f} sleep 30", "\u{276f} fg"],
        "suspend/resume must leave exactly one row per command\n{}",
        t.dump()
    );
    assert!(
        {
            let raw = t.raw.lock().unwrap();
            find_subslice(&raw, b"continued").is_some() || find_subslice(&raw, b"running").is_some()
        },
        "fg should have resumed the job\n{}",
        t.dump()
    );
}

/// A tiny terminal (8 rows): every cycle runs against the bottom edge,
/// so the scroll guards fire constantly. Counts must stay exact and the
/// shell usable — no chevron may ever be painted into scrolled content.
#[test]
fn tiny_terminal_stays_consistent() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh_sized(Dsr::Immediate, 8, 60);
    for cmd in ["true", "false", "echo tiny"] {
        t.run(cmd);
    }
    t.wait_settled(Duration::from_millis(200));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec!["\u{276f} true", "\u{276f} false", "\u{276f} echo tiny"],
        "{}",
        t.dump()
    );
    assert!(
        t.with_screen(lines).iter().any(|l| l == "tiny"),
        "output must survive at the bottom edge\n{}",
        t.dump()
    );
}

/// Multi-line input through a PS2 continuation (`echo 'a` ⏎ `b'`).
///
/// Regression test: the rewrite measured only the FIRST line of the
/// command, so it erased the continuation row and painted a second
/// `❯ echo 'a` there — a duplicated chevron. Multi-line input now skips
/// the rewrite entirely (neutral chevron, rows left as painted).
#[test]
fn multiline_ps2_input_no_duplicate_chevrons() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send_line("echo 'a");
    t.wait_for("PS2 continuation prompt", |s| {
        lines(s).iter().any(|l| l.contains("quote"))
    });
    t.send_line("b'");
    t.wait_for("command to run and reprompt", |s| {
        lines(s).iter().any(|l| l == "b") && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(200));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(
        rows,
        vec!["\u{276f} echo 'a"],
        "multi-line input must keep exactly one chevron\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 1, "{}", t.dump());
    let all = t.with_screen(lines);
    assert!(
        all.iter().any(|l| l == "a") && all.iter().any(|l| l == "b"),
        "both output lines must be present\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(0),
        vt100::Color::Default,
        "multi-line transient stays neutral by design\n{}",
        t.dump()
    );
}

/// The post-exec duration tag: a dim ` N.Ns` row between a slow
/// command's output and the next prompt.
///
/// Regression test: the tag reads `$EPOCHREALTIME`, which expands EMPTY
/// unless zsh/datetime is loaded — and the init never loaded it, so in
/// a bare `.zshrc` every command measured 0 ms and the shipped feature
/// silently never fired.
#[test]
fn duration_tag_renders_for_slow_commands() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // Lower the threshold so the test stays fast; exported in-shell to
    // keep the spawn fixture identical to the documented install.
    t.run("export CHEVRON_TRANSIENT_DURATION_MS=100");
    t.run("sleep 0.2");
    t.wait_settled(Duration::from_millis(200));

    let all = t.with_screen(lines);
    let tag_rows: Vec<usize> = all
        .iter()
        .enumerate()
        .filter_map(|(i, l)| is_duration_tag(l).then_some(i))
        .collect();
    // Exactly one: the instant `export` above must NOT be tagged — the
    // measurement brackets the command only, not the DSR machinery
    // around it (which costs tens of ms and used to be billed to the
    // command under a lowered threshold).
    assert_eq!(
        tag_rows.len(),
        1,
        "exactly the slow command gets a duration tag\n{}",
        t.dump()
    );
    let tag_row = tag_rows[0];
    let sleep_row = all.iter().position(|l| l == "\u{276f} sleep 0.2").unwrap();
    assert!(
        tag_row > sleep_row,
        "tag must sit between the command and the prompt\n{}",
        t.dump()
    );
    let dim = t.with_screen(|s| {
        s.cell(u16::try_from(tag_row).unwrap(), 1)
            .is_some_and(vt100::Cell::dim)
    });
    assert!(dim, "duration tag must be dim-styled\n{}", t.dump());
}

/// A slow FAILING command collects both artifacts of one precmd: the
/// dim duration tag between its output and the next prompt, and a RED
/// rewrite on its collapsed line. The tag prints AFTER the rewrite has
/// repositioned the cursor, so it must land below the recolored row
/// without disturbing it.
#[test]
fn duration_tag_and_red_recolor_coexist_in_one_cycle() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("export CHEVRON_TRANSIENT_DURATION_MS=100");
    t.run("sleep 0.2 && false");
    t.wait_settled(Duration::from_millis(200));

    let all = t.with_screen(lines);
    let tag_rows: Vec<usize> = all
        .iter()
        .enumerate()
        .filter_map(|(i, l)| is_duration_tag(l).then_some(i))
        .collect();
    assert_eq!(
        tag_rows.len(),
        1,
        "exactly the slow command gets a duration tag\n{}",
        t.dump()
    );
    let cmd_row = all
        .iter()
        .position(|l| l == "\u{276f} sleep 0.2 && false")
        .unwrap_or_else(|| panic!("collapsed row missing\n{}", t.dump()));
    assert!(
        tag_rows[0] > cmd_row,
        "tag must sit below the recolored line\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        RED,
        "the rewrite and the tag come from the same precmd — both must land\n{}",
        t.dump()
    );
    let dim = t.with_screen(|s| {
        s.cell(u16::try_from(tag_rows[0]).unwrap(), 1)
            .is_some_and(vt100::Cell::dim)
    });
    assert!(dim, "duration tag must be dim-styled\n{}", t.dump());
}

// ── CHEVRON_ASYNC=1 (the cached fast path is retired; the flag must be inert) ──

/// `CHEVRON_ASYNC=1` no longer changes precmd: the cached fast path that
/// installed the previous cycle's prompt is retired, so every cycle
/// renders from current context. Collapse and rewrite must behave
/// exactly as in sync mode under the flag.
#[test]
fn async_mode_cycles_collapse_and_recolor() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh_async(Dsr::Immediate, None);
    t.run("true");
    t.wait_settled(Duration::from_millis(300));
    t.run("false");
    t.wait_settled(Duration::from_millis(300));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        GREEN,
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} false"),
        RED,
        "{}",
        t.dump()
    );
}

/// Formerly THE async race: cycle N served the cache and spawned a
/// refresh that could land after cycle N+1 painted a new directory. The
/// cached path is retired, so no refresh exists to land late; with every
/// render delayed 150 ms the final prompt must still show the new
/// directory and never the old one.
#[test]
fn async_stale_refresh_must_not_overwrite_newer_prompt() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh_async(Dsr::Immediate, Some(Duration::from_millis(150)));
    t.send("true\rcd /\r");
    t.wait_for("both cycles to collapse and reprompt", |s| {
        chevron_rows(s).len() >= 2 && prompt_ready(s)
    });
    // Generous settle: the stale refresh lands ~150 ms after its spawn,
    // plus the repaint it may trigger.
    t.wait_settled(Duration::from_millis(700));

    let prompt = t.with_screen(last_nonempty);
    assert!(
        prompt.contains(" / "),
        "live prompt must show the new directory: {prompt:?}\n{}",
        t.dump()
    );
    assert!(
        !prompt.contains(" ~ "),
        "a stale async refresh repainted the OLD directory's prompt: {prompt:?}\n{}",
        t.dump()
    );
}

/// Rapid typed-ahead commands with `CHEVRON_ASYNC=1`: transient
/// collapses and synchronous renders interleave; counts and the final
/// prompt must stay exact.
#[test]
fn async_rapid_typeahead_stays_consistent() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh_async(Dsr::Immediate, None);
    t.send("true\rtrue\r");
    t.wait_for("both commands to collapse and reprompt", |s| {
        chevron_rows(s).len() >= 2 && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(400));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    let prompt = t.with_screen(last_nonempty);
    assert!(
        prompt.contains(LIVE_PROMPT_MARK) && !prompt.contains(CHEVRON),
        "refresh repaints must not disturb the live prompt: {prompt:?}\n{}",
        t.dump()
    );
}

/// chevron-6tc guarded a background refresh landing in the accept
/// window and duplicating the collapsed line. Precmd no longer spawns
/// refreshes, but the accept-window guard still protects live-event
/// refreshes, so keep sweeping the Enter timing under a 150 ms render
/// delay: every cycle must still collapse to exactly one chevron row.
#[test]
fn async_refresh_at_accept_never_duplicates() {
    if !zsh_available() {
        return;
    }
    // 48 rows: 16 two-row cycles must all stay on screen for the final
    // glyph count (the default 24 rows scrolls early cycles away).
    let t = Term::spawn_inner(
        Dsr::Immediate,
        48,
        COLS,
        Render::AsyncDelayed(Duration::from_millis(150)),
    );
    let offsets: [u64; 16] = [
        110, 130, 137, 140, 143, 146, 149, 152, 155, 158, 161, 164, 167, 170, 180, 195,
    ];
    for (i, off) in offsets.iter().enumerate() {
        // The refresh for the prompt on screen was spawned by the
        // precmd that painted it; varying the typing offset sweeps the
        // race window around its arrival.
        std::thread::sleep(Duration::from_millis(*off));
        let marker = format!("c{i}-out");
        t.send_line(&format!("echo {marker}"));
        t.wait_for("cycle output and reprompt", move |s| {
            lines(s).iter().any(|l| l == &marker) && prompt_ready(s)
        });
    }
    t.wait_settled(Duration::from_millis(500));

    assert_eq!(
        t.with_screen(chevron_glyphs),
        offsets.len(),
        "every cycle must keep exactly one collapsed chevron\n{}",
        t.dump()
    );
}

/// Async mode crossed with tmux-grade DSR latency: the cached-prompt
/// fast path and the background refresh must not disturb the DSR
/// rewrite when responses run slow (every async test above answers
/// immediately).
#[test]
fn async_mode_with_tmux_latency_still_recolors() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh_async(Dsr::Delayed(Duration::from_millis(80)), None);
    t.run("false");
    t.run("true");
    t.wait_settled(Duration::from_millis(400));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} false", "\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(t.chevron_color_on_nth(0), RED, "{}", t.dump());
    assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
}

/// Async mode on a terminal without DSR: every query burns its budget,
/// the rewrite skips, and the async repaint machinery must still leave
/// a consistent screen — neutral chevrons, no duplicates.
#[test]
fn async_mode_without_dsr_stays_neutral_and_consistent() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh_async(Dsr::Silent, None);
    t.run("true");
    t.run("false");
    t.wait_settled(Duration::from_millis(400));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    for n in 0..2 {
        assert_eq!(
            t.chevron_color_on_nth(n),
            vt100::Color::Default,
            "no DSR means honest neutral, in async mode too\n{}",
            t.dump()
        );
    }
    assert!(t.with_screen(prompt_ready), "{}", t.dump());
}

/// tmux/SSH-grade latency that still fits the 300 ms read budget: the
/// rewrite must work exactly as in the immediate case.
#[test]
fn tmux_like_dsr_latency_still_rewrites() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Delayed(Duration::from_millis(80)));
    t.run("true");
    t.wait_settled(Duration::from_millis(300));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        GREEN,
        "{}",
        t.dump()
    );
}

/// Latency past the 300 ms `read -t` budget: the preexec query times out,
/// so the rewrite is skipped (honest neutral chevron) — but the response
/// still arrives *later*, while the shell is back at ZLE. It must not
/// surface as typed garbage or extra chevrons.
#[test]
fn dsr_slower_than_read_budget_degrades_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Delayed(Duration::from_millis(500)));
    t.run("true");
    // Long settle: the straggler response lands ~500 ms after the query.
    t.wait_settled(Duration::from_millis(900));

    let rows = t.with_screen(chevron_rows);
    assert_eq!(rows, vec!["\u{276f} true"], "{}", t.dump());
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        vt100::Color::Default,
        "rewrite must be skipped (neutral chevron) when DSR times out\n{}",
        t.dump()
    );
    let prompt = t.with_screen(last_nonempty);
    assert!(
        prompt.contains(LIVE_PROMPT_MARK) && prompt.ends_with('\u{e0b0}'),
        "stale DSR response must not leak into the line editor: {prompt:?}\n{}",
        t.dump()
    );
}

// Hold only the first preexec reply. Delaying every reply also risks
// timing out the next command's unrelated color correction on a busy runner.
fn type_during_preexec(text: &str) -> Term {
    let t = hold_cursor_report(1);
    t.send_line("true");
    t.wait_for_raw("preexec DSR query", |raw| {
        find_subslice(raw, DSR_QUERY).is_some()
    });
    // The cursor is below the single collapsed command row. A typed R ends
    // the read early, so the reply must arrive in the sweep, after Zsh
    // has collected any remaining keystrokes from the burst.
    if text.contains('R') {
        t.send(text);
        reply_during_drain(&t, 2);
    } else {
        t.send(&format!("{text}\x1b[2;1R"));
    }
    t
}

/// Printable input typed DURING the preexec DSR exchange — after the
/// pending-input probe passed, before the delayed response arrives.
/// `read -d 'R'` consumes the keystrokes ahead of the response; the
/// helper must re-inject them (`print -z`) so they reappear in the next
/// edit buffer instead of vanishing, and must still parse the row from
/// the LAST CSI in the buffer so the rewrite fires despite the
/// interleaved typeahead.
#[test]
fn typed_input_racing_slow_dsr_is_reinjected_not_eaten() {
    if !zsh_available() {
        return;
    }
    let t = type_during_preexec("echo rescued");
    // The keystrokes were consumed unechoed; their only legitimate way
    // back is the re-injection popping into the next edit buffer.
    t.wait_for("typed-ahead line re-injected into the edit buffer", |s| {
        last_nonempty(s).ends_with("echo rescued")
    });
    t.send("\r");
    t.wait_for("re-injected command to execute", |s| {
        lines(s).iter().any(|l| l == "rescued")
    });
    t.wait_for("prompt after the re-injected command", prompt_ready);

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} echo rescued"],
        "typed-ahead input must survive the exchange and collapse cleanly\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    // Typeahead ahead of the response must not corrupt the row parse:
    // the rewrite still fires and color-corrects both cycles.
    assert_eq!(t.chevron_color_on_nth(0), GREEN, "{}", t.dump());
    assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
}

/// A capital `R` typed mid-exchange truncates `read -d 'R'` before the
/// response exists: the read buffer is pure typeahead with no CSI. The
/// helper must re-inject the WHOLE buffer with the delimiter-eaten `R`
/// restored, flag the response as still in flight, and precmd's sweep
/// must absorb the straggler before ZLE takes the terminal. No row was
/// learned, so the rewrite skips honestly (neutral chevron).
#[test]
fn typed_r_truncating_the_exchange_reinjects_the_line_intact() {
    if !zsh_available() {
        return;
    }
    let t = type_during_preexec("echo TAG_R");
    t.wait_for("truncated typeahead re-injected intact", |s| {
        last_nonempty(s).ends_with("echo TAG_R")
    });
    t.send("\r");
    t.wait_for("re-injected command to execute", |s| {
        lines(s).iter().any(|l| l == "TAG_R")
    });
    t.wait_for("prompt after the re-injected command", prompt_ready);

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} echo TAG_R"],
        "typed text must survive truncation with the eaten R restored\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert_eq!(
        t.chevron_color_on_nth(0),
        vt100::Color::Default,
        "truncated exchange must skip the rewrite, not guess a row\n{}",
        t.dump()
    );
    // The straggler was swept in precmd, so the second cycle's exchange
    // starts clean and color-corrects normally.
    assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
}

/// A typed burst SPLIT by its own capital `R` mid-exchange: `echo BRAVO`
/// truncates the read at the `R`, leaving `AVO` queued behind it.
///
/// Regression test: the head was re-injected onto the buffer stack while
/// the tail stayed in the tty queue and fed ZLE a prompt EARLIER — the
/// burst came back as `AVO` (which EXECUTED as its own command: `zsh:
/// command not found: AVO`) plus a parked `echo BR`. The helper now
/// absorbs the plain tail inside the raw window and re-injects the whole
/// burst as one ordered line.
#[test]
fn typed_burst_split_by_r_reinjects_in_order() {
    if !zsh_available() {
        return;
    }
    let t = type_during_preexec("echo BRAVO");
    t.wait_for("whole burst re-injected in typing order", |s| {
        last_nonempty(s).ends_with("echo BRAVO")
    });
    t.send("\r");
    t.wait_for("re-injected command to execute", |s| {
        lines(s).iter().any(|l| l == "BRAVO")
    });
    t.wait_for("prompt after the re-injected command", prompt_ready);

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} echo BRAVO"],
        "the split burst must come back as one line, in order\n{}",
        t.dump()
    );
    assert!(
        !t.with_screen(lines)
            .iter()
            .any(|l| l.contains("command not found")),
        "no fragment of the burst may execute on its own\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert_eq!(
        t.chevron_color_on_nth(0),
        vt100::Color::Default,
        "truncated exchange must skip the rewrite, not guess a row\n{}",
        t.dump()
    );
    assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
}

/// Hold the rest of the report until the initial timeout. The first
/// byte in the drain belongs to the report, even though it is printable.
#[test]
fn split_cursor_report_keeps_typeahead_and_resumes_before_echo() {
    if !zsh_available() {
        return;
    }
    for (start, end) in [("\x1b", "[2;1R"), ("\x1b[2;", "1R")] {
        let t = hold_cursor_report(1);
        t.send_line("true");
        t.wait_for_raw("preexec DSR query", |raw| {
            find_subslice(raw, DSR_QUERY).is_some()
        });
        t.send(&format!("echo kept{start}"));
        t.wait_for_raw("late cursor report drain", |raw| {
            find_subslice(raw, b"\x1b]9;chevron-test-drain\x07").is_some()
        });
        t.send(end);
        t.wait_for("preserved typeahead", |s| {
            last_nonempty(s).ends_with("echo kept")
        });
        t.send("\r");
        t.wait_for("command executed without report bytes", |s| {
            lines(s).iter().any(|l| l == "kept")
        });
        t.wait_for("prompt after typed command", prompt_ready);
        assert_eq!(
            t.chevron_color_on_nth(0),
            vt100::Color::Default,
            "{}",
            t.dump()
        );
        assert_eq!(t.chevron_color_on_nth(1), GREEN, "{}", t.dump());
    }
}

/// A response fragmented so slowly it cannot complete inside the 300 ms
/// read budget (6 bytes at 80 ms each ~= 480 ms total). Depending on
/// zsh's `read -t` semantics the exchange either finishes late (rewrite
/// fires) or times out with the tail swept in precmd — both are honest;
/// what must NEVER happen is stray response bytes reaching ZLE as
/// literal text or a rewrite landing on a row parsed from a half-read
/// CSI.
#[test]
fn fragmented_response_past_read_budget_degrades_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Fragmented(Duration::from_millis(80)));
    t.run("true");
    t.wait_settled(Duration::from_millis(1200));
    t.run("echo second");
    t.wait_settled(Duration::from_millis(1200));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} echo second"],
        "slow fragments must not duplicate or displace chevron rows\n{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 2, "{}", t.dump());
    assert!(
        t.with_screen(lines).iter().any(|l| l == "second"),
        "output must survive\n{}",
        t.dump()
    );
    // Late-complete (green) and timeout-skip (neutral) are both honest
    // outcomes; red would mean a wrong exit status, and any other color
    // a corrupted rewrite.
    for n in 0..2 {
        let c = t.chevron_color_on_nth(n);
        assert!(
            c == GREEN || c == vt100::Color::Default,
            "chevron {n} must be green (late rewrite) or neutral (honest skip), got {c:?}\n{}",
            t.dump()
        );
    }
}

/// A terminal that never answers DSR: every query burns the full 300 ms
/// timeout, but the shell must stay correct — neutral chevron, no
/// duplicates, no hang.
#[test]
fn terminal_without_dsr_degrades_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Silent);
    t.run("true");
    t.wait_settled(Duration::from_millis(400));

    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} true"),
        vt100::Color::Default,
        "{}",
        t.dump()
    );
}

/// The shell's stderr must stay wired to the terminal. Regression test:
/// the query helper opened its tty fd with a bare `exec {fd}< /dev/tty
/// 2>/dev/null` — and exec makes every redirection on it permanent, so
/// the first prompt cycle pointed the shell's (and every child's) fd 2
/// at /dev/null. Error messages silently vanished from then on.
#[test]
fn command_stderr_stays_visible() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // A full prompt cycle first, so the query helper's fd dance has run.
    t.run("true");
    t.send_line("ls /chevron-no-such-path");
    t.wait_for("ls's error text to reach the terminal", |s| {
        lines(s).iter().any(|l| l.starts_with("ls:"))
    });
}

/// `reset` (ncurses tset) reads the terminal via stderr and
/// re-initializes it with RIS (`\ec`), which clears the screen and homes
/// the cursor between preexec's row save and precmd's rewrite. The
/// rewrite must skip (the homed cursor sits above the saved row, so the
/// delta goes negative), a fresh prompt must paint on the cleared
/// screen, and the shell must stay fully usable afterwards.
///
/// Regression test: with the shell's stderr left on /dev/null by the
/// bare-exec bug above, tset's `tcgetattr(STDERR_FILENO)` failed with
/// ENOTTY and it exited 1 before emitting a single byte — "the reset
/// command no longer works", with even its error message swallowed.
#[test]
fn reset_command_reinitializes_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // `env echo`: external process without hardcoding /bin/echo (NixOS).
    t.run("env echo before-reset");
    t.send_line("reset");
    t.wait_for("RIS to clear the screen and a fresh prompt", |s| {
        prompt_ready(s) && !lines(s).iter().any(|l| l.contains("before-reset"))
    });
    t.run("env echo after-reset");
    t.wait_settled(Duration::from_millis(200));

    let all = t.with_screen(lines);
    assert!(
        all.iter().any(|l| l == "after-reset"),
        "shell must stay usable after reset\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} env echo after-reset"],
        "only the post-reset command's collapsed row should remain\n{}",
        t.dump()
    );
}

/// Interactive secret entry (`read -rs "VAR?prompt"`) with paste
/// leftovers: the paste carries bytes past the newline the read
/// consumed, with no trailing newline of their own. A cooked-mode
/// pending-input probe cannot see a partial line (canonical select
/// reports readability only at line boundaries), so precmd's query
/// used to race the leftovers: `read -d 'R'` truncated at an `R`
/// inside them, ate everything before it, and left the real DSR
/// response stranded to surface as literal `^[[row;1R` garbage — the
/// shape reported with an Ashby API key paste. The probe now runs raw
/// (partials visible, query skipped) and truncated typeahead is
/// re-injected instead of eaten.
#[test]
fn paste_leftovers_during_interactive_read_stay_clean() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.send_line("read -rs \"K?key: \"; echo len-${#K}");
    t.wait_for("the read builtin's prompt", |s| {
        lines(s).iter().any(|l| l == "key:")
    });
    // Paste: the secret, the newline that finishes the read, then a
    // tail with an interior `R` that stays queued as a partial line.
    t.send("SECRETKEY9\rTRAILR-MORE");
    t.wait_for("read to finish with the key intact", |s| {
        lines(s).iter().any(|l| l.contains("len-10"))
    });
    // Poll for the parked leftovers rather than settle-then-assert: on
    // a loaded parallel run, a 400 ms quiet window can elapse while the
    // starved shell still has the typeahead pop pending.
    t.wait_for("paste leftovers parked in the edit buffer", |s| {
        last_nonempty(s).ends_with("TRAILR-MORE")
    });

    let all = t.with_screen(lines);
    assert!(
        all.iter().all(|l| !l.contains(";1") && !l.contains("^[")),
        "no DSR response may leak as literal text\n{}",
        t.dump()
    );
}

/// An emulator that answers preexec's query instantly but precmd's
/// rewrite query past the 300 ms read budget. preexec's stragglers are
/// covered by the sweep at the top of the NEXT precmd — but behind
/// precmd's own query there is no sweep, only ZLE: the response used to
/// arrive just after the helper restored echo and kernel-echo at the
/// cursor as literal `^[[row;1R` (or self-insert its tail into the
/// edit buffer). The helper now lingers in its raw window on timeout
/// and absorbs the straggler before echo returns.
#[test]
fn slow_precmd_dsr_response_never_leaks() {
    if !zsh_available() {
        return;
    }
    // The straggler lands at 400 ms: 100 ms past the read budget (the
    // helper has definitely given up) and squarely inside the 300 ms
    // render window the SyncDelayed wrapper holds open — echo is
    // restored, ZLE is not yet up, so an unabsorbed response
    // kernel-echoes. The helper's 300 ms linger covers arrivals
    // through ~600 ms.
    let t = Term::spawn_inner(
        Dsr::AlternateDelayed(Duration::from_millis(400)),
        ROWS,
        COLS,
        Render::SyncDelayed(Duration::from_millis(300)),
    );
    t.run("true");
    t.wait_settled(Duration::from_millis(700));

    // The leak is transient on screen (the next prompt can paint over
    // it), so assert on the raw byte stream: a kernel-echoed response
    // appears as caret-notation `^[[` — three printable bytes that
    // never occur in chevron's legitimate output (real CSIs are ESC
    // bytes, not caret text).
    let echoed_caret = {
        let raw = t.raw.lock().unwrap();
        raw.windows(3).any(|w| w == b"^[[")
    };
    assert!(
        !echoed_caret,
        "straggling precmd response must never kernel-echo\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "{}",
        t.dump()
    );
}

/// ^C landing inside the precmd sweep's raw-mode window (the 300 ms
/// drain paid on terminals that never answered preexec's query). The
/// interrupt unwinds the hook chain mid-function; without an
/// always-block the stty restore and fd close are skipped, leaving the
/// terminal raw with echo off — and the NEXT exchange's `stty -g` save
/// captures the wedged state and faithfully re-restores it, making the
/// wedge permanent. The tty state after the interrupt must equal the
/// state before it.
#[test]
fn ctrl_c_during_dsr_sweep_leaves_tty_sane() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Silent);
    t.run("pre_stty=$(stty -g)");
    t.send_line("true");
    // precmd announces itself with the third OSC 133 D (spawn cycle,
    // the stty capture, then `true`); the 300 ms sweep drain starts
    // just after. Land the interrupt ~100 ms into it.
    t.wait_for_raw("third OSC 133 D (precmd entered)", |raw| {
        count_subslices(raw, b"\x1b]133;D") >= 3
    });
    std::thread::sleep(Duration::from_millis(100));
    t.send("\x03");
    // The unwound precmd never reaches the prompt render, so zsh reuses
    // the collapsed stub (`❯ `) as the next prompt — cosmetic, repaired
    // by the next full cycle. Wait for output to settle, not for a full
    // prompt.
    t.wait_settled(Duration::from_millis(500));

    t.send_line("[[ \"$(stty -g)\" == \"$pre_stty\" ]] && echo TTY-SANE || echo TTY-WEDGED");
    t.wait_for("tty verdict", |s| {
        lines(s)
            .iter()
            .any(|l| l == "TTY-SANE" || l == "TTY-WEDGED")
    });
    assert!(
        t.with_screen(|s| lines(s).iter().any(|l| l == "TTY-SANE")),
        "an interrupted sweep must still restore the tty\n{}",
        t.dump()
    );
    // The cycle after the interrupt repaints the full prompt.
    t.wait_for("full prompt to return", prompt_ready);
}

fn current_uid() -> String {
    String::from_utf8(
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string()
}

/// Seed the file the retired v1 block and v1 precmd read: pwd line, a
/// zsh-shaped prompt body, tmux title line.
fn seed_v1_cache(home: &std::path::Path, uid: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let cache_dir = home.join(format!("chevron-{uid}"));
    std::fs::create_dir_all(&cache_dir).unwrap();
    // The v1 shell code created this directory with `mkdir -p -m 700`; the
    // cleanup refuses anything looser, so the seed must match.
    std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = cache_dir.join("last-prompt");
    std::fs::write(&file, format!("{}\n{body} \ntitle\n", home.display())).unwrap();
    file
}

/// The retired v1 instant-prompt block, verbatim, as users pasted it. It
/// is kept here only to prove what happens to installs that still carry it.
const V1_INSTANT_BLOCK: &str = r#"# chevron instant prompt — paste this BLOCK at the TOP of ~/.zshrc.
# Marker: chevron-instant-prompt-v1
if [[ -o interactive && -t 1 ]] \
    && [[ -z "$_chevron_instant_active" ]] \
    && ! typeset -f _chevron_make_prompt >/dev/null 2>&1; then
    _chevron_cache_file="${XDG_RUNTIME_DIR:-/tmp}/chevron-${UID:-$(id -u)}/last-prompt"
    if [[ -r "$_chevron_cache_file" ]]; then
        local _chevron_cfull="$(<"$_chevron_cache_file")"
        local _chevron_cprompt="${_chevron_cfull#*$'\n'}"
        _chevron_cprompt="${_chevron_cprompt%%$'\n'*}"
        if [[ -n "$_chevron_cprompt" \
            && "$_chevron_cprompt" == *'%{'* \
            && "$_chevron_cprompt" != *'\['* ]]; then
            _chevron_instant_buf="${TMPDIR:-/tmp}/chevron-instant-$$"
            if : > "$_chevron_instant_buf" 2>/dev/null; then
                _chevron_instant_active=1
                print -nP -- "$_chevron_cprompt"
                exec {_chevron_instant_orig_stdout}>&1 \
                     {_chevron_instant_orig_stderr}>&2
                exec >>"$_chevron_instant_buf" 2>&1
                _chevron_instant_zshexit() {
                    [[ -z "$_chevron_instant_active" ]] && return
                    exec >&"$_chevron_instant_orig_stdout" \
                         2>&"$_chevron_instant_orig_stderr"
                    [[ -s "$_chevron_instant_buf" ]] \
                        && cat -- "$_chevron_instant_buf" >&2 2>/dev/null
                    rm -f -- "$_chevron_instant_buf" 2>/dev/null
                }
                zshexit_functions+=(_chevron_instant_zshexit)
            fi
        fi
        unset _chevron_cfull _chevron_cprompt
    fi
fi
"#;

/// The current instant-prompt block is a comment-only no-op: nothing is
/// painted from a leftover cache, .zshrc output is never redirected, and
/// init retires the leftover file.
#[test]
fn instant_prompt_block_is_inert_and_retires_the_leftover_cache() {
    if !zsh_available() {
        return;
    }
    let snippet = std::process::Command::new(env!("CARGO_BIN_EXE_chevron"))
        .args(["init", "zsh", "--instant-prompt"])
        .output()
        .unwrap();
    assert!(snippet.status.success(), "init zsh --instant-prompt failed");
    let snippet = String::from_utf8(snippet.stdout).unwrap();
    let uid = current_uid();
    let cache_file = std::sync::Arc::new(std::sync::Mutex::new(None));
    let cache_slot = std::sync::Arc::clone(&cache_file);
    let t = Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Sync,
        move |home, path_dirs| {
            let file = seed_v1_cache(home, &uid, "%{\x1b[32m%}CACHED-INSTANT%{\x1b[0m%}");
            *cache_slot.lock().unwrap() = Some(file);
            std::fs::write(
                home.join(".zshrc"),
                format!(
                    "{snippet}\necho zshrc-noise\npath=({path_dirs} $path)\neval \"$(chevron init zsh)\"\n"
                ),
            )
            .unwrap();
        },
    );
    t.wait_settled(Duration::from_millis(200));

    assert!(
        {
            let raw = t.raw.lock().unwrap();
            find_subslice(&raw, b"CACHED-INSTANT").is_none()
        },
        "the no-op block must not paint a leftover cache\n{}",
        t.dump()
    );
    assert!(
        t.with_screen(lines).iter().any(|l| l == "zshrc-noise"),
        ".zshrc output must reach the terminal directly\n{}",
        t.dump()
    );
    t.send_line("ls /chevron-instant-probe");
    t.wait_for("stderr to reach the terminal", |s| {
        lines(s).iter().any(|l| l.starts_with("ls:"))
    });
    let file = cache_file.lock().unwrap().clone().unwrap();
    assert!(
        !file.exists(),
        "init must retire the leftover v1 cache file {}",
        file.display()
    );
}

/// An install that still carries the v1 block: its first startup runs
/// before init can retire the cache, so it paints once and the precmd
/// takeover must still restore fds and replay output. Init then removes
/// the file, and the next startup of the same shell has nothing to paint.
#[test]
fn legacy_v1_block_paints_once_then_the_cache_is_retired() {
    if !zsh_available() {
        return;
    }
    let uid = current_uid();
    let cache_file = std::sync::Arc::new(std::sync::Mutex::new(None));
    let cache_slot = std::sync::Arc::clone(&cache_file);
    let t = Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Sync,
        move |home, path_dirs| {
            let file = seed_v1_cache(home, &uid, "%{\x1b[32m%}CACHED-INSTANT%{\x1b[0m%}");
            *cache_slot.lock().unwrap() = Some(file);
            std::fs::write(
                home.join(".zshrc"),
                format!(
                    "{V1_INSTANT_BLOCK}\necho zshrc-noise\npath=({path_dirs} $path)\neval \"$(chevron init zsh)\"\n"
                ),
            )
            .unwrap();
        },
    );
    t.wait_for_raw("first shell editor", |raw| {
        find_subslice(raw, b"\x1b[?2004h").is_some()
    });
    {
        let raw = t.raw.lock().unwrap();
        assert!(find_subslice(&raw, b"still run the retired instant-prompt block").is_some());
        assert!(find_subslice(&raw, b"next release").is_none());
    }

    assert_eq!(
        {
            let raw = t.raw.lock().unwrap();
            count_subslices(&raw, b"CACHED-INSTANT")
        },
        1,
        "the first startup cannot be protected: the pasted block paints once\n{}",
        t.dump()
    );
    assert!(
        t.with_screen(lines).iter().any(|l| l == "zshrc-noise"),
        ".zshrc output must be replayed at takeover\n{}",
        t.dump()
    );
    t.run("ls /chevron-instant-probe");
    t.wait_for("stderr to reach the terminal after takeover", |s| {
        lines(s).iter().any(|l| l.starts_with("ls:"))
    });
    let file = cache_file.lock().unwrap().clone().unwrap();
    assert!(
        !file.exists(),
        "init must retire the v1 cache file {}",
        file.display()
    );

    // Second startup of the same install: the block finds no file.
    let offset = t.raw.lock().unwrap().len();
    t.send_line("exec zsh -i");
    t.wait_for_raw("second shell startup and editor", |raw| {
        let new = &raw[offset..];
        find_subslice(new, b"zshrc-noise")
            .is_some_and(|pos| find_subslice(&new[pos..], b"\x1b[?2004h").is_some())
    });
    t.send_line("echo second-shell-ready");
    t.wait_for("second shell", |s| {
        lines(s).iter().any(|l| l == "second-shell-ready")
    });
    assert_eq!(
        {
            let raw = t.raw.lock().unwrap();
            count_subslices(&raw, b"CACHED-INSTANT")
        },
        1,
        "the second startup must paint nothing from the retired cache\n{}",
        t.dump()
    );
}

/// A still-pasted v1 block is announced on every startup, even when it finds
/// no cache file and paints nothing, so users can find and remove it.
/// `CHEVRON_NOTICE=0` silences the line, as for the other init notices.
#[test]
fn still_pasted_v1_block_prints_a_removal_notice() {
    const NOTICE: &[u8] = b"still run the retired instant-prompt block";
    if !zsh_available() {
        return;
    }
    for (silenced, preamble) in [(false, ""), (true, "CHEVRON_NOTICE=0\n")] {
        let t = Term::spawn_customized(
            Dsr::Immediate,
            ROWS,
            COLS,
            Render::Sync,
            move |home, path_dirs| {
                std::fs::write(
                    home.join(".zshrc"),
                    format!(
                        "{V1_INSTANT_BLOCK}\n{preamble}path=({path_dirs} $path)\neval \"$(chevron init zsh)\"\n"
                    ),
                )
                .unwrap();
            },
        );
        t.send_line("echo shell-ready");
        t.wait_for("shell", |s| lines(s).iter().any(|l| l == "shell-ready"));
        let printed = {
            let raw = t.raw.lock().unwrap();
            count_subslices(&raw, NOTICE)
        };
        assert_eq!(
            printed,
            usize::from(!silenced),
            "notice count with CHEVRON_NOTICE={}\n{}",
            if silenced { "0" } else { "unset" },
            t.dump()
        );
    }
}

/// What an attacker who precreated the v1 directory could plant: a
/// zsh-shaped body carrying a command substitution, with the pwd line
/// matching so the retired fast path would have installed it as PROMPT.
/// Under `CHEVRON_ASYNC=1` and `PROMPT_SUBST` nothing may render or run.
#[test]
fn poisoned_v1_cache_is_never_rendered_or_executed() {
    if !zsh_available() {
        return;
    }
    let uid = current_uid();
    let uid_for_seed = uid.clone();
    let home_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let home_capture = std::sync::Arc::clone(&home_slot);
    let t = Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Async,
        move |home, path_dirs| {
            *home_capture.lock().unwrap() = Some(home.to_path_buf());
            let body = format!(
                "%{{\x1b[31m%}}POISONED$(touch {}/pwned)%{{\x1b[0m%}}",
                home.display()
            );
            seed_v1_cache(home, &uid_for_seed, &body);
            std::fs::write(
                home.join(".zshrc"),
                format!(
                    "setopt PROMPT_SUBST\npath=({path_dirs} $path)\neval \"$(chevron init zsh)\"\n"
                ),
            )
            .unwrap();
        },
    );
    t.run("true");
    t.wait_settled(Duration::from_millis(300));

    let home = home_slot.lock().unwrap().clone().unwrap();
    assert!(
        {
            let raw = t.raw.lock().unwrap();
            find_subslice(&raw, b"POISONED").is_none()
        },
        "poisoned cache bytes must never reach the terminal\n{}",
        t.dump()
    );
    assert!(
        !home.join("pwned").exists(),
        "a command substitution in the cache must never execute"
    );
    assert!(
        !home
            .join(format!("chevron-{uid}"))
            .join("last-prompt")
            .exists(),
        "init must retire the poisoned file"
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "the prompt must render and collapse normally\n{}",
        t.dump()
    );
}

/// A line executed through a widget other than the overridden
/// accept-line — accept-and-hold, accept-line-and-down-history, or any
/// custom widget calling `.accept-line` directly. No collapse is
/// painted, so the precmd rewrite (sized for `❯ cmd`) must not fire:
/// it would erase the wrong span and paint a collapsed line over the
/// still-visible full prompt.
#[test]
fn alternate_accept_widget_skips_rewrite() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("zle -A .accept-line direct-accept; bindkey '^O' direct-accept");
    t.send("echo bypass-probe\x0f");
    t.wait_for("bypassed line to execute and reprompt", |s| {
        lines(s).iter().any(|l| l == "bypass-probe") && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(300));

    // Only the first (normally accepted) command may carry a chevron;
    // the bypassed line keeps its full prompt, un-rewritten.
    assert_eq!(
        t.with_screen(chevron_glyphs),
        1,
        "the bypassed line must not gain a collapsed chevron\n{}",
        t.dump()
    );
    assert!(
        t.with_screen(lines)
            .iter()
            .any(|l| l.contains(LIVE_PROMPT_MARK) && l.ends_with("echo bypass-probe")),
        "the bypassed line's full prompt must stay intact\n{}",
        t.dump()
    );
}

/// The collapsed line exactly fills the terminal width (and exactly two
/// rows) — the cursor ends in the auto-margin pending-wrap state, from
/// which emulators disagree on how the following newline advances
/// (ble.sh's "xenl" trap), so the saved row can be off by one. The
/// rewrite painted a duplicated chevron one row down. It must skip
/// instead: one neutral chevron per command, no duplicates.
#[test]
fn exact_width_input_skips_rewrite_cleanly() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    // `❯ ` is 2 cells; the command fills the remaining 118 of 120.
    let one_row = format!("true {}", "a".repeat(113));
    assert_eq!(one_row.len() + 2, COLS as usize);
    let two_rows = format!("true {}", "b".repeat(113 + COLS as usize));
    t.run(&one_row);
    t.run(&two_rows);
    t.wait_settled(Duration::from_millis(200));

    assert_eq!(
        t.with_screen(chevron_glyphs),
        2,
        "exactly one chevron per exact-width command, no duplicates\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(0),
        vt100::Color::Default,
        "ambiguous-row rewrite must be skipped, chevron neutral\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        vt100::Color::Default,
        "ambiguous-row rewrite must be skipped, chevron neutral\n{}",
        t.dump()
    );
    assert!(
        t.with_screen(prompt_ready),
        "prompt must be intact below the collapsed lines\n{}",
        t.dump()
    );
}

/// The prompt's escape bytes (segment colors, OSC 133 markers) are
/// wrapped in `%{...%}` so zsh's width tracker knows they occupy no
/// cells. If that accounting drifts, ZLE paints and edits at the wrong
/// columns — invisible to every content assertion in this suite, which
/// never reads cursor state. Pinned two ways: the idle cursor must sit
/// exactly one cell past the prompt's last glyph, and an insertion at
/// line start (ctrl-a) must repaint at the believed offset without
/// smearing.
#[test]
fn prompt_width_accounting_places_the_cursor_exactly() {
    if !zsh_available() {
        return;
    }
    // The developer's environment may leak EDITOR=vi into the PTY and
    // flip the keymap; pin emacs bindings so ctrl-a means line start.
    // Include the typed text in the prompt too, as a CI hostname did.
    let t = Term::spawn_customized(Dsr::Immediate, ROWS, COLS, Render::Sync, |home, path| {
        std::fs::write(
            home.join(".zshrc"),
            format!(
                "path=({path} $path)\nexport USER=abc\neval \"$(chevron init zsh)\"\nbindkey -e\n"
            ),
        )
        .unwrap();
    });
    let (row, col) = t.with_screen(vt100::Screen::cursor_position);
    let last_glyph = t
        .with_screen(|s| last_glyph_col(s, row))
        .expect("prompt row has glyphs");
    assert_eq!(
        col,
        last_glyph + 2,
        "idle cursor must sit one cell past the prompt's trailing space \
         (last glyph at column {last_glyph})\n{}",
        t.dump()
    );
    // ZLE wraps input off its BELIEVED prompt width (single-line
    // repaints re-print the prompt from CR and are physically
    // self-correcting, so only the wrap point exposes a drifted
    // belief). Fill the row to its physical last column: an inflated
    // belief wraps early and strands empty cells at the row's end.
    let fill = usize::from(COLS) - col as usize;
    t.send(&"z".repeat(fill));
    t.wait_for("input to fill the row to the last column", move |s| {
        s.cell(row, COLS - 1)
            .is_some_and(|cell| cell.contents() == "z")
    });
    let solid = t.with_screen(|s| {
        (col..COLS).all(|c| s.cell(row, c).is_some_and(|cell| cell.contents() == "z"))
    });
    assert!(
        solid,
        "believed and physical wrap points must agree: no gap before the margin\n{}",
        t.dump()
    );
    // Abort the filler line and probe an insertion repaint on a fresh
    // prompt: same believed width, must not smear. The abandoned line
    // stays on screen, so wait for a SECOND painted prompt row with the
    // cursor parked on it — the old row's mark alone races the repaint.
    t.send("\x03");
    t.wait_for("fresh prompt after interrupt", move |s| {
        let marks: Vec<usize> = lines(s)
            .iter()
            .enumerate()
            .filter(|(_, l)| l.contains(LIVE_PROMPT_MARK))
            .map(|(i, _)| i)
            .collect();
        marks.len() >= 2 && marks.last() == Some(&(s.cursor_position().0 as usize))
    });
    // The new prompt carries the ^C exit-status segment, so it is a
    // DIFFERENT width — re-derive the expected idle column from its own
    // glyphs, which re-validates the accounting on a second prompt
    // shape.
    let (row2, col2) = t.with_screen(vt100::Screen::cursor_position);
    let last_glyph2 = t
        .with_screen(|s| last_glyph_col(s, row2))
        .expect("new prompt row has glyphs");
    assert_eq!(
        col2,
        last_glyph2 + 2,
        "idle cursor on the exit-status prompt must match its glyphs\n{}",
        t.dump()
    );
    let prompt = t.with_screen(last_nonempty);
    t.send("abc");
    t.wait_for("typed text to echo", move |s| {
        lines(s)[row2 as usize].ends_with("abc")
    });
    t.send("\x01X");
    t.wait_for("insertion to repaint the line", move |s| {
        lines(s)[row2 as usize].ends_with("Xabc")
    });
    let (row3, col3) = t.with_screen(vt100::Screen::cursor_position);
    assert_eq!(row3, row2, "insertion must not move the line\n{}", t.dump());
    assert_eq!(
        col3,
        col2 + 1,
        "cursor must sit right after the inserted X\n{}",
        t.dump()
    );
    let row_text = &t.with_screen(lines)[row2 as usize];
    assert_eq!(
        row_text,
        &format!("{prompt} Xabc"),
        "insertion must repaint in place, not smear: {row_text:?}\n{}",
        t.dump()
    );
}

/// `CHEVRON_TRANSIENT=0` is the documented escape hatch for terminals
/// whose DSR handling misbehaves. It must mean what it says: zero
/// cursor-position queries on the wire and no accept-line collapse.
#[test]
fn transient_disabled_sends_no_dsr_queries() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Sync,
        |home, path_dirs| {
            std::fs::write(
                home.join(".zshrc"),
                format!(
                    "path=({path_dirs} $path)\nexport CHEVRON_TRANSIENT=0\neval \"$(chevron init zsh)\"\n"
                ),
            )
            .unwrap();
        },
    );
    t.send_line("echo knob-probe");
    t.wait_for("first command output", |s| {
        lines(s).iter().any(|l| l == "knob-probe") && prompt_ready(s)
    });
    t.send_line("echo knob-two");
    t.wait_for("second command output", |s| {
        lines(s).iter().any(|l| l == "knob-two") && prompt_ready(s)
    });
    t.wait_settled(Duration::from_millis(300));

    assert!(
        {
            let raw = t.raw.lock().unwrap();
            find_subslice(&raw, DSR_QUERY).is_none()
        },
        "CHEVRON_TRANSIENT=0 must suppress every DSR query\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_glyphs),
        0,
        "no transient collapse with the feature off\n{}",
        t.dump()
    );
}

/// `CHEVRON_OSC133=0` must silence every OSC 133 marker: A/B around the
/// prompt, C at command start, D at command end — including the copies
/// inside the transient rewrite.
#[test]
fn osc133_disabled_emits_no_markers() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Sync,
        |home, path_dirs| {
            std::fs::write(
                home.join(".zshrc"),
                format!(
                    "path=({path_dirs} $path)\nexport CHEVRON_OSC133=0\neval \"$(chevron init zsh)\"\n"
                ),
            )
            .unwrap();
        },
    );
    t.run("echo osc-probe");
    t.run("false");
    t.wait_settled(Duration::from_millis(300));

    assert!(
        {
            let raw = t.raw.lock().unwrap();
            find_subslice(&raw, b"\x1b]133").is_none()
        },
        "CHEVRON_OSC133=0 must suppress every OSC 133 emission\n{}",
        t.dump()
    );
}

/// The OSC 133 semantic zones across one full rewritten cycle. Modern
/// terminals use these for prompt-jump and copy-output; a rewrite that
/// mis-orders them breaks that navigation silently, invisible on the
/// rendered grid. Expected stream order: the spawn precmd's `D` and
/// first prompt `A B`, then the cycle — collapse repaint `A B`,
/// preexec `C`, precmd `D`, the rewrite's own `A B` around the
/// recolored line, and the next prompt's `A B`.
#[test]
fn osc133_zones_stay_ordered_across_a_rewritten_cycle() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_zsh(Dsr::Immediate);
    t.run("true");
    t.wait_settled(Duration::from_millis(300));

    let seq = {
        let raw = t.raw.lock().unwrap();
        osc133_sequence(&raw)
    };
    assert_eq!(
        seq,
        "DABABCDABAB",
        "OSC 133 zones out of order or miscounted\n{}",
        t.dump()
    );
}

/// Spawn with a `.zshrc` whose body (after the PATH line) is `rc`.
fn spawn_with_zshrc(rc: &'static str) -> Term {
    Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Sync,
        |home, path_dirs| {
            std::fs::write(
                home.join(".zshrc"),
                format!("path=({path_dirs} $path)\n{rc}\n"),
            )
            .unwrap();
        },
    )
}

#[test]
fn zsh_history_pairs_interrupted_and_failed_commands() {
    if !zsh_available() {
        return;
    }
    let t = spawn_with_zshrc(
        r#"
CHEVRON_HISTORY=1
chevron() {
    case "$1:$2" in
        event:new-session) print -r -- test-session ;;
        event:cmd-start)
            print -r -- "start:$5" >> "$HOME/events"
            case "$5" in
                'sleep 30') print -r -- interrupted ;;
                'echo failed-start') return 1 ;;
                *) print -r -- ordinary ;;
            esac ;;
        event:cmd-end) print -r -- "end:$3:$4" >> "$HOME/events" ;;
        *) command chevron "$@" ;;
    esac
}
eval "$(chevron init zsh)"
"#,
    );
    t.send_line("sleep 30");
    t.wait_for_child("sleep 30");
    t.send("\x03");
    let editor = b"\x1b[?2004h";
    t.wait_for_raw("editor after Ctrl-C", |raw| {
        count_subslices(raw, editor) >= 2
    });
    t.run(" echo hidden");
    t.run("echo failed-start");
    t.run("false");
    t.send_line("");
    t.wait_for_raw("editor after an empty line", |raw| {
        count_subslices(raw, editor) >= 6
    });
    let events = std::fs::read_to_string(t.home.path().join("events")).unwrap();
    assert_eq!(
        events,
        "start:sleep 30\nend:interrupted:130\nstart:echo failed-start\nstart:false\nend:ordinary:1\n",
        "{}",
        t.dump()
    );
}

/// An accept-line widget installed BEFORE chevron's init — what
/// zsh-autosuggestions, zsh-syntax-highlighting and fzf-tab do, and the
/// load order the init script itself recommends. The override chained
/// with `zle <function name>`: `widgets[accept-line]` names the
/// previous widget's FUNCTION, and no widget of that name exists, so
/// every Enter printed "No such widget" and the line was never
/// accepted — the shell could not run a command.
#[test]
fn prior_accept_line_widget_is_chained_not_broken() {
    if !zsh_available() {
        return;
    }
    let t = spawn_with_zshrc(
        "_test_accept() { _test_accept_ran=yes; zle .accept-line }\n\
         zle -N accept-line _test_accept\n\
         eval \"$(chevron init zsh)\"",
    );
    t.run("echo chained=$_test_accept_ran");
    t.wait_settled(Duration::from_millis(150));

    let screen = t.with_screen(lines);
    assert!(
        screen.iter().any(|l| l == "chained=yes"),
        "Enter must run the line through the earlier widget\n{}",
        t.dump()
    );
    assert!(
        !screen.iter().any(|l| l.contains("No such widget")),
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 1, "{}", t.dump());
}

/// `source ~/.zshrc` evaluates the init a second time in the same
/// shell. The second pass found chevron's own override installed, saved
/// it as the "previous" widget and chained to it by function name:
/// Enter printed "No such widget" for `_chevron_accept_line` from then on.
#[test]
fn sourcing_the_init_twice_keeps_enter_working() {
    if !zsh_available() {
        return;
    }
    let t = spawn_with_zshrc("eval \"$(chevron init zsh)\"\neval \"$(chevron init zsh)\"");
    t.run("echo twice-ok");
    t.run("false");
    t.wait_settled(Duration::from_millis(150));

    let screen = t.with_screen(lines);
    assert!(
        screen.iter().any(|l| l == "twice-ok"),
        "Enter must still accept the line\n{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} echo twice-ok", "\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} false"),
        RED,
        "{}",
        t.dump()
    );
}

/// A plugin that wraps accept-line AFTER chevron and is itself sourced
/// again (zsh-syntax-highlighting on `source ~/.zshrc`) closes a loop:
/// chevron's saved "previous widget" is the plugin's wrapper, which
/// calls back into chevron. The override must break the cycle instead
/// of recursing until zsh aborts the widget.
#[test]
fn accept_line_wrapper_cycle_after_resourcing_terminates() {
    if !zsh_available() {
        return;
    }
    // One "rc pass": chevron init, then a wrapper in the style of
    // zsh-syntax-highlighting (rebind the current widget's function
    // under a fresh name, call it from the new accept-line).
    let t = spawn_with_zshrc(
        "_test_rc_pass() {\n\
           eval \"$(chevron init zsh)\"\n\
           (( _test_pass++ ))\n\
           zle -N _test_orig_$_test_pass ${widgets[accept-line]#user:}\n\
           eval \"_test_wrap_$_test_pass() { zle _test_orig_$_test_pass }\"\n\
           zle -N accept-line _test_wrap_$_test_pass\n\
         }\n\
         _test_rc_pass\n\
         _test_rc_pass",
    );
    t.run("echo cycle-ok");
    t.wait_settled(Duration::from_millis(150));

    let screen = t.with_screen(lines);
    assert!(
        screen.iter().any(|l| l == "cycle-ok"),
        "Enter must accept the line exactly once\n{}",
        t.dump()
    );
    assert!(
        !screen
            .iter()
            .any(|l| l.contains("No such widget") || l.contains("nested function")),
        "{}",
        t.dump()
    );
    assert_eq!(t.with_screen(chevron_glyphs), 1, "{}", t.dump());
}

/// The live subscriber can exit on its own (the daemon stays away past
/// the reconnect budget, the binary is replaced mid-session). ZLE's fd
/// handler then dropped the pipe but kept the subscriber's pid, and the
/// next teardown ran `kill` on it — by then possibly some unrelated
/// process the kernel had handed that number to.
#[test]
fn exited_live_subscriber_pid_is_forgotten() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_customized(
        Dsr::Immediate,
        ROWS,
        COLS,
        Render::Sync,
        |home, path_dirs| {
            use std::os::unix::fs::PermissionsExt;
            // A `chevron` whose subscriber exits at once; everything
            // else is the real binary.
            let wrapper_dir = home.join("wrapper-bin");
            std::fs::create_dir_all(&wrapper_dir).unwrap();
            let wrapper = wrapper_dir.join("chevron");
            std::fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\n[ \"$1\" = subscribe ] && exit 0\nexec {path_dirs}/chevron \"$@\"\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(
                home.join(".zshrc"),
                format!(
                    "path=({} {path_dirs} $path)\nexport CHEVRON_LIVE=1\neval \"$(chevron init zsh)\"\n",
                    wrapper_dir.display()
                ),
            )
            .unwrap();
        },
    );
    // Each cycle re-subscribes and the stub exits again; sample until a
    // cycle in which ZLE has already seen that EOF (fd dropped).
    let mut state = String::new();
    for _ in 0..5 {
        t.wait_settled(Duration::from_millis(300));
        t.run("echo \"fd=[${_chevron_live_fd-}] pid=[${_chevron_live_pid-}]\"");
        state = t
            .with_screen(lines)
            .into_iter()
            .rev()
            .find(|l| l.starts_with("fd=["))
            .unwrap_or_default();
        if state.starts_with("fd=[] ") {
            break;
        }
    }
    assert_eq!(
        state,
        "fd=[] pid=[]",
        "a subscriber that exited must not leave its pid armed for `kill`\n{}",
        t.dump()
    );
}

/// `setopt nounset` (zsh's `set -u`) in the user's rc: the hooks read
/// state variables that are legitimately unset between cycles, so every
/// prompt printed "parameter not set" and precmd aborted before
/// rendering. bash got this hardening in 8f8b454; zsh needs it too.
#[test]
fn nounset_shell_renders_and_collapses_without_errors() {
    if !zsh_available() {
        return;
    }
    let t = spawn_with_zshrc("setopt nounset\neval \"$(chevron init zsh)\"");
    t.run("true");
    t.run("false");
    t.wait_settled(Duration::from_millis(150));

    let screen = t.with_screen(lines);
    assert!(
        !screen.iter().any(|l| l.contains("parameter not set")),
        "{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true", "\u{276f} false"],
        "{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_row("\u{276f} false"),
        RED,
        "{}",
        t.dump()
    );
}

/// `setopt warn_create_global`: the hooks keep their state in globals
/// they assign from inside functions, which made zsh print a
/// "created globally in function" warning for each one on every cycle.
#[test]
fn warn_create_global_shell_stays_quiet() {
    if !zsh_available() {
        return;
    }
    let t = spawn_with_zshrc("setopt warn_create_global\neval \"$(chevron init zsh)\"");
    t.run("true");
    t.wait_settled(Duration::from_millis(150));

    assert!(
        !t.with_screen(lines)
            .iter()
            .any(|l| l.contains("created globally")),
        "{}",
        t.dump()
    );
    assert_eq!(
        t.with_screen(chevron_rows),
        vec!["\u{276f} true"],
        "{}",
        t.dump()
    );
}

// ── chevron-ffu.1: daemon-backed live-loop e2e ─────────────────────────
//
// The zsh live subscriber (CHEVRON_LIVE=1, src/shell.rs:689) shipped dark
// because every other PTY test runs CHEVRON_NO_DAEMON=1 and never stands up
// a daemon, so the event -> redraw path had zero end-to-end coverage. This
// is the test mode that closes that gap and gates flipping the default on
// (the parent epic, chevron-ffu).

/// Run `git <args>` in `dir` with a hermetic config (no user/system
/// gitconfig leaking in), asserting success.
#[cfg(feature = "daemon")]
fn git_in(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(feature = "daemon")]
use chevron::daemon::{
    lifecycle, listener,
    proto::{CmdEndEvent, CmdStartEvent},
    state::{self, LifecycleEvent, StateMsg},
};
#[cfg(feature = "daemon")]
use std::os::unix::net::UnixListener;

/// An in-process chevrond on a hermetic socket plus a live (`CHEVRON_LIVE=1`)
/// zsh whose `$HOME` is a one-commit git repo on branch `base`. Keeps
/// `state_tx` so a test can inject daemon events deterministically.
#[cfg(feature = "daemon")]
struct LiveFixture {
    term: Term,
    home: std::path::PathBuf,
    state_tx: std::sync::mpsc::Sender<StateMsg>,
    listener: lifecycle::Worker,
    state_join: Option<lifecycle::Worker>,
    _daemon_lock: std::fs::File,
    // Owns the socket dir; declared last so it outlives `term` on drop.
    sockdir: tempfile::TempDir,
}

#[cfg(feature = "daemon")]
impl LiveFixture {
    fn spawn() -> Self {
        Self::spawn_with("")
    }

    /// Like [`Self::spawn`], with extra shell lines (e.g. env exports)
    /// inserted before the `chevron init` eval.
    fn spawn_with(extra_env: &str) -> Self {
        Self::spawn_mode(extra_env, false)
    }

    fn spawn_mode(extra_env: &str, real_watcher: bool) -> Self {
        let sockdir = tempfile::TempDir::new().unwrap();
        // Clients connect only through an owner-only runtime directory.
        std::fs::set_permissions(
            sockdir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        // Match the real daemon's ownership lock. A status query exceeding
        // its 10 ms budget otherwise auto-spawns a real daemon, which
        // unlinks our socket and steals the reconnecting subscriber.
        let daemon_lock =
            lifecycle::try_lock_exclusive(&sockdir.path().join("chevrond.lock")).unwrap();
        let (state_tx, state_join, listener) = Self::start_daemon(sockdir.path(), real_watcher);

        let home_slot = Arc::new(Mutex::new(std::path::PathBuf::new()));
        let socket_dir = sockdir.path().to_path_buf();
        let home_out = Arc::clone(&home_slot);
        let extra = extra_env.to_string();
        let term = Term::spawn_customized(
            Dsr::Immediate,
            ROWS,
            // A wide terminal so the prompt can't wrap the short test input:
            // CI runners can have very long hostnames (e.g. the macOS
            // `iad20-...local` ephemeral names), and a wrapped command line
            // would split assertions like `screen_has("echo 'abc")` across
            // rows (chevron-ffu.2.1).
            LIVE_COLS,
            Render::Sync,
            move |home, path_dirs| {
                git_in(home, &["init", "-q", "-b", "base"]);
                git_in(home, &["config", "user.email", "t@example.com"]);
                git_in(home, &["config", "user.name", "chevron-test"]);
                git_in(home, &["commit", "-q", "--allow-empty", "-m", "init"]);
                std::fs::write(
                    home.join(".zshrc"),
                    format!(
                        "path=({path_dirs} $path)\n\
                         export CHEVRON_SOCKET_DIR=\"{sd}\"\n\
                         export CHEVRON_LIVE=1\n\
                         {extra}\
                         unset CHEVRON_NO_DAEMON\n\
                         eval \"$(chevron init zsh)\"\n",
                        sd = socket_dir.display()
                    ),
                )
                .unwrap();
                *home_out.lock().unwrap() = home.to_path_buf();
            },
        );
        let home = home_slot.lock().unwrap().clone();
        let fx = Self {
            term,
            home,
            state_tx,
            listener,
            state_join: Some(state_join),
            _daemon_lock: daemon_lock,
            sockdir,
        };
        fx.term.wait_for("initial prompt on branch `base`", |s| {
            lines(s).iter().any(|l| l.contains("base"))
        });
        fx
    }

    /// Another interactive shell on the same daemon, starting at `cwd`.
    /// Count callback entries, including events discarded by the shell filter.
    fn peer(&self, cwd: &std::path::Path, scope: &str) -> (Term, std::path::PathBuf) {
        self.peer_with_live(cwd, scope, "export CHEVRON_LIVE=1")
    }

    fn peer_with_live(
        &self,
        cwd: &std::path::Path,
        scope: &str,
        live_setup: &'static str,
    ) -> (Term, std::path::PathBuf) {
        let log_slot = Arc::new(Mutex::new(std::path::PathBuf::new()));
        let log_out = Arc::clone(&log_slot);
        let socket = self.sockdir.path().to_path_buf();
        let cwd = cwd.to_path_buf();
        let scope = scope.to_string();
        let term = Term::spawn_customized(
            Dsr::Immediate,
            ROWS,
            LIVE_COLS,
            Render::Sync,
            move |home, path_dirs| {
                let log = home.join("callbacks");
                *log_out.lock().unwrap() = log;
                std::fs::write(home.join(".zshrc"), format!(
                    "path=({path_dirs} $path)\n\
                     export CHEVRON_SOCKET_DIR='{}' CHEVRON_LIVE_SCOPE={scope} CHEVRON_HISTORY=0\n\
                     {live_setup}\n\
                     unset CHEVRON_NO_DAEMON\n\
                     cd '{}'\n\
                     eval \"$(chevron init zsh)\"\n\
                     functions[_live_original]=$functions[_chevron_live_callback]\n\
                     _chevron_live_callback() {{ print -r -- event >> \"$HOME/callbacks\"; _live_original \"$@\"; }}\n",
                    socket.display(), cwd.display(),
                )).unwrap();
            },
        );
        let log = log_slot.lock().unwrap().clone();
        term.wait_for("peer prompt", |s| {
            lines(s).iter().any(|l| l.contains("base"))
        });
        (term, log)
    }

    /// Bind a fresh listener + state actor at `dir/chevrond.sock`. Uses a
    /// NO-WATCHER actor: every event is injected via `state_tx`, so the
    /// event → redraw path is deterministic. A real `notify` watcher would
    /// fire its own `FsEvent`s off the `git checkout`s these tests do — which
    /// raced the assertions on fast Linux inotify (CI) while passing on
    /// slower/coalesced macOS `FSEvents` locally (chevron-ffu.6).
    #[deny(clippy::disallowed_methods)]
    fn start_daemon(
        dir: &std::path::Path,
        real_watcher: bool,
    ) -> (
        std::sync::mpsc::Sender<StateMsg>,
        lifecycle::Worker,
        lifecycle::Worker,
    ) {
        // Bind before replacing the public path: concurrent status queries
        // must never see a missing socket and auto-spawn a competing daemon.
        let next_socket = dir.join("chevrond-next.sock");
        let listener_sock = UnixListener::bind(&next_socket).unwrap();
        let db = state::open_db(dir).unwrap();
        let (state_tx, join) = state::spawn_with_scanner(
            state::TTL,
            db,
            real_watcher,
            env!("CARGO_BIN_EXE_chevron").into(),
        )
        .unwrap();
        let listener = listener::spawn_embedded(listener_sock, state_tx.clone()).unwrap();
        std::fs::rename(next_socket, dir.join("chevrond.sock")).unwrap();
        (state_tx, join, listener)
    }

    /// Restart the daemon on the same socket. Shutting the old state actor
    /// down drops its subscriber senders, so the helper's relay sees EOF and
    /// chevron-1mh's reconnect kicks in.
    ///
    /// Join the old actor before opening its database again, then atomically
    /// replace the listener path. The old listener remains bound until the
    /// rename, so concurrent shell queries cannot auto-spawn a real daemon.
    /// Replacing the guard then wakes and joins the old accept loop.
    fn restart_daemon(&mut self, while_offline: impl FnOnce(&std::path::Path)) {
        self.state_join.take().unwrap().join().unwrap();
        while_offline(&self.home);
        let (state_tx, join, listener) = Self::start_daemon(self.sockdir.path(), false);
        self.listener = listener;
        self.state_tx = state_tx;
        self.state_join = Some(join);
    }

    /// Fire a git `FsEvent` for `$HOME` (its gitdir watch was registered by the
    /// initial prompt's status query).
    fn fire_home_git_event(&self) {
        let head = self.home.join(".git").join("HEAD");
        let _ = self.state_tx.send(StateMsg::FsEvent(vec![head]));
    }

    /// Inject a synthetic command-lifecycle event whose broadcast cwd is
    /// `cwd` — any path, no gitdir watch required. The daemon looks the cwd
    /// up from the `CmdStart` row and broadcasts a `cmd` EVENT, which is what
    /// the live callback's cwd-scope filter keys on.
    fn fire_cmd_event(&self, cwd: &std::path::Path) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = format!("evt{}", SEQ.fetch_add(1, Ordering::Relaxed));
        self.state_tx
            .send(StateMsg::from(LifecycleEvent::Start(CmdStartEvent {
                id: id.clone(),
                session_id: "test".to_string(),
                hostname: "test".to_string(),
                cwd: cwd.to_path_buf(),
                cmd: "true".to_string(),
                started_at_ms: 0,
            })))
            .unwrap();
        self.state_tx
            .send(StateMsg::from(LifecycleEvent::End(CmdEndEvent {
                id,
                finished_at_ms: 0,
                duration_ms: 0,
                exit_status: 0,
                output_bytes: None,
                output_truncated: None,
            })))
            .unwrap();
    }

    /// True if any rendered row contains `needle`.
    fn screen_has(&self, needle: &str) -> bool {
        self.term
            .with_screen(|s| lines(s).iter().any(|l| l.contains(needle)))
    }

    /// Re-run `fire` each tick until `pred` holds over the screen, or panic
    /// with a dump. Re-firing covers the subscriber's async attach and the
    /// callback's 100 ms debounce.
    fn drive_until(&self, fire: impl Fn(), what: &str, pred: impl Fn(&vt100::Screen) -> bool) {
        // Generous deadline: the daemon-restart reconnect chain (ffu.5) plus a
        // loaded CI runner can take several seconds end to end.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            fire();
            if self.term.with_screen(&pred) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\n{}",
                self.term.dump()
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

#[cfg(feature = "daemon")]
fn callback_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .count()
}

#[test]
#[ignore = "daemon-backed live-loop e2e; run by the live-e2e CI job"]
#[cfg(feature = "daemon")]
fn default_git_prompt_updates_on_enter_without_repainting_input() {
    let fx = LiveFixture::spawn();
    let (term, log) = fx.peer_with_live(&fx.home, "cwd", "unset CHEVRON_LIVE");
    term.send("echo STABLE_");
    term.wait_for("partially typed input on the first branch", |screen| {
        let line = last_nonempty(screen);
        line.contains("base") && line.contains("echo STABLE_")
    });
    git_in(&fx.home, &["checkout", "-qb", "nextbranch"]);
    fx.fire_home_git_event();
    // The opt-in peer makes this wait a positive check that the daemon
    // and event path noticed the checkout before we inspect the idle peer.
    fx.term.wait_for("live peer to repaint", |screen| {
        last_nonempty(screen).contains("nextbranch")
    });
    assert_eq!(callback_count(&log), 0);
    assert!(term.with_screen(|screen| {
        let line = last_nonempty(screen);
        line.contains("base") && line.contains("echo STABLE_")
    }));
    term.send_line("INPUT");
    term.wait_for("next foreground prompt to show the new branch", |screen| {
        lines(screen)
            .iter()
            .any(|line| line.trim() == "STABLE_INPUT")
            && last_nonempty(screen).contains("nextbranch")
    });
}

/// Shell-side filtering alone hides redraws but still wakes every shell.
#[test]
#[ignore = "daemon-backed live-loop e2e; run by the live-e2e CI job"]
#[cfg(feature = "daemon")]
fn live_subscription_filters_before_waking_and_follows_cd() {
    let fx = LiveFixture::spawn();
    let other = tempfile::TempDir::new().unwrap();
    let other = other.path().canonicalize().unwrap();
    git_in(&other, &["init", "-q", "-b", "base"]);
    git_in(
        &other,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let subdir = fx.home.join("sub dir % space");
    std::fs::create_dir(&subdir).unwrap();
    let (peer, callbacks) = fx.peer(&subdir, "cwd");
    let (all, all_callbacks) = fx.peer(&other, "all");
    // A matching event proves registration completed, including from a subdir.
    let deadline = Instant::now() + Duration::from_secs(10);
    while callback_count(&callbacks) == 0 || callback_count(&all_callbacks) == 0 {
        fx.fire_cmd_event(&fx.home);
        assert!(Instant::now() < deadline, "peer did not subscribe");
        std::thread::sleep(Duration::from_millis(30));
    }
    // Drain prior matching events before measuring foreign traffic. A
    // prompt that missed its scan is repainted when the scan lands, which
    // on a loaded runner can be well after the command.
    peer.send_line("print READY > $HOME/ready");
    peer.wait_for("peer command", |s| {
        lines(s).iter().any(|l| l.contains("print READY"))
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut before = callback_count(&callbacks);
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = callback_count(&callbacks);
        if now == before {
            break;
        }
        before = now;
        assert!(Instant::now() < deadline, "peer callbacks never settled");
    }
    let all_before = callback_count(&all_callbacks);
    for _ in 0..30 {
        fx.fire_cmd_event(&other);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        callback_count(&callbacks),
        before,
        "foreign events must not enter the shell callback"
    );
    assert!(
        callback_count(&all_callbacks) > all_before,
        "all-scope shell must still receive foreign events"
    );
    // Change repositories through a symlink: the new physical cwd must be used.
    let link = fx.home.join("other-link");
    std::os::unix::fs::symlink(&other, &link).unwrap();
    peer.send_line(&format!("cd '{}'", link.display()));
    peer.wait_for("changed directory", |s| {
        lines(s)
            .iter()
            .any(|l| l.contains(other.file_name().unwrap().to_str().unwrap()) && !l.contains("cd "))
    });
    git_in(&other, &["checkout", "-q", "-b", "newplace"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        fx.fire_cmd_event(&other);
        if peer.with_screen(|s| lines(s).iter().any(|l| l.contains("newplace"))) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "subscription did not follow cd\n{}",
            peer.dump()
        );
        std::thread::sleep(Duration::from_millis(150));
    }
    // The last own-directory trigger can still be queued behind its redraw.
    // Let it drain before measuring callbacks from the old directory.
    std::thread::sleep(Duration::from_millis(250));
    let moved_count = callback_count(&callbacks);
    for _ in 0..20 {
        fx.fire_cmd_event(&fx.home);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        callback_count(&callbacks),
        moved_count,
        "old directory subscription survived cd"
    );
    drop(all);
}

#[cfg(feature = "daemon")]
struct Monitor(std::path::PathBuf);
#[cfg(feature = "daemon")]
impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = std::process::Command::new("git")
            .args(["fsmonitor--daemon", "stop"])
            .current_dir(&self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output();
    }
}

/// Reproduce an editor polling fsmonitor while three shells share a daemon.
#[test]
#[ignore = "real fsmonitor + PTY e2e; run by the live-e2e CI job"]
#[cfg(feature = "daemon")]
fn live_multiple_shells_remain_responsive_under_fsmonitor_polling() {
    let fx = LiveFixture::spawn_mode("export CHEVRON_HISTORY=0\n", true);
    git_in(&fx.home, &["config", "core.fsmonitor", "true"]);
    let started = std::process::Command::new("git")
        .args(["fsmonitor--daemon", "start"])
        .current_dir(&fx.home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    if !started.status.success() {
        eprintln!(
            "SKIP: native git fsmonitor unavailable: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        return;
    }
    let _monitor = Monitor(fx.home.clone());
    let foreign = tempfile::TempDir::new().unwrap();
    let foreign = foreign.path().canonicalize().unwrap();
    git_in(&foreign, &["init", "-q", "-b", "base"]);
    git_in(
        &foreign,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    let (same_repo, same_log) = fx.peer(&fx.home, "cwd");
    let (other_repo, other_log) = fx.peer(&foreign, "cwd");
    let deadline = Instant::now() + Duration::from_secs(10);
    while callback_count(&same_log) == 0 || callback_count(&other_log) == 0 {
        fx.fire_cmd_event(&fx.home);
        fx.fire_cmd_event(&foreign);
        assert!(Instant::now() < deadline, "peers did not subscribe");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Warm up the index and drain setup events before measuring the workload.
    git_in(&fx.home, &["status", "--porcelain"]);
    std::thread::sleep(Duration::from_millis(500));
    let before = callback_count(&same_log);
    let foreign_before = callback_count(&other_log);
    same_repo.send("echo LIVE_INPUT_");
    other_repo.send("echo FOREIGN_INPUT_");
    let measured_at = Instant::now();
    let root = fx.home.clone();
    let poller = std::thread::spawn(move || {
        for i in 0..50 {
            git_in(&root, &["status", "--porcelain"]);
            if i == 20 {
                git_in(&root, &["checkout", "-q", "-b", "pollchanged"]);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    // Wait for an actual background redraw with partially typed input.
    same_repo.wait_for("branch redraw preserves partial input", |s| {
        lines(s)
            .iter()
            .any(|l| l.contains("pollchanged") && l.contains("echo LIVE_INPUT_"))
    });
    // Check scope while the foreign shell is still idle. Completing its
    // own command can legitimately refresh its Git snapshot and wake it.
    assert_eq!(
        callback_count(&other_log),
        foreign_before,
        "unrelated shell woke for polled repository"
    );
    // Complete and execute that same buffer while the external poller runs.
    same_repo.send("OK\n");
    other_repo.send("OK\n");
    same_repo.wait_for("responsive same-repo input", |s| {
        lines(s).iter().any(|l| l.trim() == "LIVE_INPUT_OK")
    });
    other_repo.wait_for("responsive foreign-repo input", |s| {
        lines(s).iter().any(|l| l.trim() == "FOREIGN_INPUT_OK")
    });
    poller.join().unwrap();
    same_repo.wait_for("final state after polling", |s| {
        lines(s).iter().any(|l| l.contains("pollchanged"))
    });
    fx.term.wait_for("final state in original shell", |s| {
        lines(s).iter().any(|l| l.contains("pollchanged"))
    });
    // One event per 100 ms at most, with generous scheduling tolerance.
    assert!(
        (callback_count(&same_log) - before) as u128
            <= measured_at.elapsed().as_millis() / state::BROADCAST_MIN_INTERVAL.as_millis() + 5,
        "polling caused a callback storm"
    );
}

/// chevron-ffu.6: a cwd-scoped shell must ignore other repos' events while
/// still redrawing for its own. Bites the ffu.3 cwd filter.
#[test]
#[ignore = "daemon-backed live-loop e2e; shake out in CI (chevron-ffu.6)"]
#[cfg(feature = "daemon")]
fn live_prompt_ignores_cross_repo_events_when_scoped() {
    // The first completed Git scan broadcasts even without a watcher.
    // Populate the cache before init attaches the subscriber, so a delayed
    // startup redraw cannot surface the branch during the foreign burst.
    let fx =
        LiveFixture::spawn_with("unset CHEVRON_NO_DAEMON\nchevron prompt 20 0 0 0 >/dev/null\n");

    // The checkout itself is silent with this fixture's no-watcher daemon.
    git_in(&fx.home, &["checkout", "-q", "-b", "scopedout"]);

    // Hammer foreign-repo cmd events for >1s. With the default
    // CHEVRON_LIVE_SCOPE=cwd the callback must filter every one — the prompt
    // must NOT pick up the new branch. The own-repo redraw at the end confirms
    // the subscriber was live throughout, so a clean screen here means the
    // events were filtered, not lost.
    let foreign = std::path::Path::new("/no/such/other-repo");
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        fx.fire_cmd_event(foreign);
        std::thread::sleep(Duration::from_millis(60));
    }
    assert!(
        !fx.screen_has("scopedout"),
        "a cross-repo event leaked a redraw past the cwd-scope filter\n{}",
        fx.term.dump()
    );

    // Liveness intact: an OWN-repo event still redraws (and proves the
    // subscriber was connected for the foreign burst above — a dead
    // subscriber would time out here rather than false-pass the assertion).
    fx.drive_until(
        || fx.fire_home_git_event(),
        "own-repo redraw after the scoped-out foreign burst",
        |s| lines(s).iter().any(|l| l.contains("scopedout")),
    );
}

/// chevron-ffu.2.1: a live event landing during a PS2 continuation must be
/// harmless — the `CONTEXT == cont` guard (the `zle reset-prompt` skip in
/// `_chevron_async_callback`) is what stands between a daemon event and a
/// repaint over the secondary-prompt edit.
///
/// Runs with `CHEVRON_TRANSIENT=0` deliberately: with the transient on, the
/// accept-line collapse flag (set on Enter, cleared only in precmd) already
/// drops every async result for the whole continuation, shadowing the cont
/// guard. With it off the widget is never bound, no flag is ever set, and
/// the cont guard is the SOLE protection — the configuration where it must
/// bite.
#[test]
#[ignore = "daemon-backed live-loop e2e; shake out in CI (chevron-ffu.2.1)"]
#[cfg(feature = "daemon")]
fn live_event_during_ps2_continuation_is_harmless() {
    let fx = LiveFixture::spawn_with("export CHEVRON_TRANSIENT=0\n");

    // Open a PS2 continuation: Enter on an unterminated quote. zsh's
    // default PS2 (`%_> `) renders as `quote>` inside the open quote.
    fx.term.send("echo 'abc\r");
    fx.term.wait_for("PS2 continuation (quote>)", |s| {
        lines(s).iter().any(|l| l.contains("quote>"))
    });
    let prompt_rows_before = fx.term.with_screen(|s| {
        lines(s)
            .iter()
            .filter(|l| l.contains(LIVE_PROMPT_MARK))
            .count()
    });

    // Hammer own-repo events while the continuation is open. Each one runs
    // live callback -> async render -> async callback with CONTEXT == cont;
    // only the cont guard keeps the result from repainting mid-edit.
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        fx.fire_home_git_event();
        std::thread::sleep(Duration::from_millis(60));
    }

    // The edit display must be untouched: the buffer line and exactly one
    // PS2 row still painted, and no prompt repaint landed mid-continuation.
    assert!(
        fx.screen_has("echo 'abc"),
        "the continuation's buffer line vanished during the event burst\n{}",
        fx.term.dump()
    );
    let quote_rows = fx
        .term
        .with_screen(|s| lines(s).iter().filter(|l| l.contains("quote>")).count());
    assert_eq!(
        quote_rows,
        1,
        "PS2 row duplicated or lost during the event burst\n{}",
        fx.term.dump()
    );
    let prompt_rows_after = fx.term.with_screen(|s| {
        lines(s)
            .iter()
            .filter(|l| l.contains(LIVE_PROMPT_MARK))
            .count()
    });
    assert_eq!(
        prompt_rows_before,
        prompt_rows_after,
        "a prompt repaint landed inside the PS2 continuation\n{}",
        fx.term.dump()
    );

    // Complete the line. It must execute correctly and reprompt cleanly:
    // `echo 'abc<newline>def'` prints two output rows, `abc` and `def`.
    fx.term.send("def'\r");
    fx.term
        .wait_for("the completed command's output + a fresh prompt", |s| {
            let ls = lines(s);
            ls.iter().any(|l| l == "abc") && ls.iter().any(|l| l == "def") && prompt_ready(s)
        });
}

/// With live redraw off, only the foreground render can show a command's
/// edits. The prompt after each command must show the new untracked count,
/// not the daemon's snapshot from before the command.
#[test]
#[ignore = "daemon-backed live-loop e2e; run by the live-e2e CI job"]
#[cfg(feature = "daemon")]
fn prompt_after_a_command_shows_its_edits_without_live_redraw() {
    // A generous wait keeps a loaded runner from falling back to the branch.
    let fx = LiveFixture::spawn_with(
        "export CHEVRON_LIVE=0\nexport CHEVRON_HISTORY=0\nexport CHEVRON_GIT_WAIT_MS=1000\n",
    );
    let mut repo = git2::Repository::open(&fx.home).unwrap();
    let previous = chevron::segments::git::RepoStatus::compute(&mut repo).untracked;
    for edit in 1..=5 {
        fx.term.run(&format!("echo x > created-{edit}"));
        let expected = format!(" {}+ ", previous + edit);
        assert!(
            fx.screen_has(&expected),
            "edit {edit}: missing {expected:?}\n{}",
            fx.term.dump()
        );
    }
}

#[test]
#[cfg(feature = "daemon")]
fn regression_live_external_ignore_and_tracked_descendant() {
    let fx = LiveFixture::spawn_mode("export CHEVRON_HISTORY=0\n", true);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("work");
    let rules = tmp.path().join("config/git/ignore");
    std::fs::create_dir_all(dir.join("build")).unwrap();
    git_in(&dir, &["init", "-q", "-b", "base"]);
    git_in(
        &dir,
        &["config", "core.excludesFile", rules.to_str().unwrap()],
    );
    std::fs::write(dir.join("hidden"), "ignored").unwrap();
    std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
    std::fs::write(dir.join("build/keep"), "original").unwrap();
    git_in(&dir, &["add", "-f", "build/keep", ".gitignore"]);
    git_in(
        &dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "base",
        ],
    );
    let (term, _) = fx.peer(&dir, "cwd");
    term.wait_for("no ignore directory yet", |s| {
        last_nonempty(s).contains(" 1+ ")
    });
    term.wait_settled(state::BROADCAST_MIN_INTERVAL * 5);
    std::fs::create_dir_all(rules.parent().unwrap()).unwrap();
    std::fs::write(&rules, "hidden\n").unwrap();
    term.wait_for("first external ignore rules", |s| {
        last_nonempty(s).contains("base") && !last_nonempty(s).contains(" 1+ ")
    });
    term.wait_settled(state::BROADCAST_MIN_INTERVAL * 5);
    // Verify a root edit and its reversal before testing narrower watches.
    std::fs::write(dir.join("new"), "new").unwrap();
    term.wait_for("root edit", |s| last_nonempty(s).contains(" 1+ "));
    std::fs::remove_file(dir.join("new")).unwrap();
    term.wait_for("root edit reversed", |s| {
        last_nonempty(s).contains("base") && !last_nonempty(s).contains(" 1+ ")
    });
    term.wait_settled(state::BROADCAST_MIN_INTERVAL * 5);
    std::fs::write(&rules, "other\n").unwrap();
    term.wait_for("external ignore edit", |s| {
        last_nonempty(s).contains(" 1+ ")
    });
    term.wait_settled(state::BROADCAST_MIN_INTERVAL * 5);
    let replacement = tmp.path().join("replacement");
    std::fs::write(&replacement, "hidden\n").unwrap();
    std::fs::rename(replacement, &rules).unwrap();
    term.wait_for("atomic ignore replacement", |s| {
        last_nonempty(s).contains("base") && !last_nonempty(s).contains(" 1+ ")
    });
    term.wait_settled(state::BROADCAST_MIN_INTERVAL * 5);
    std::fs::write(dir.join("build/keep"), "edited").unwrap();
    term.wait_for("tracked edit inside ignored directory", |s| {
        last_nonempty(s).contains(" 1✎ ")
    });
}

#[test]
#[cfg(feature = "daemon")]
fn live_prompt_redraws_new_nested_worktree_edits() {
    let fx = LiveFixture::spawn_mode("export CHEVRON_HISTORY=0\n", true);
    let mut repo = git2::Repository::open(&fx.home).unwrap();
    let previous = chevron::segments::git::RepoStatus::compute(&mut repo).untracked;
    // Exceed the old fixed limit before the nested watch is established.
    for i in 0..130 {
        std::fs::create_dir(fx.home.join(format!("empty-{i}"))).unwrap();
    }
    let dir = fx.home.join("new-source/nested");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("first"), "first").unwrap();
    let first = format!(" {}+ ", previous + 1);
    fx.term.wait_for("first edit in a new directory", |s| {
        lines(s).iter().any(|line| line.contains(&first))
    });
    // Git counts a wholly untracked directory as one entry. Track the
    // first file so the next file changes the visible status.
    git_in(&fx.home, &["add", "new-source/nested/first"]);
    git_in(&fx.home, &["commit", "-qm", "track first file"]);
    fx.term.wait_for("tracked first file", |s| {
        lines(s).iter().all(|line| !line.contains(&first))
    });
    // This write is below the root watch's depth.
    std::fs::write(dir.join("second"), "second").unwrap();
    fx.term.wait_for("second edit under the new watch", |s| {
        lines(s).iter().any(|line| line.contains(&first))
    });
}

/// The production idle heartbeat refreshes an edit with no watcher event.
#[test]
#[ignore = "waits for the production daemon heartbeat"]
#[cfg(feature = "daemon")]
fn live_prompt_redraws_unwatched_edit_on_idle_heartbeat() {
    let fx = LiveFixture::spawn_with("export CHEVRON_HISTORY=0\n");
    let mut repo = git2::Repository::open(&fx.home).unwrap();
    let previous = chevron::segments::git::RepoStatus::compute(&mut repo).untracked;
    let expected = format!(" {}+ ", previous + 1);
    assert!(!fx.screen_has(&expected));
    // The fixture has no filesystem watcher. A heartbeat must discover the
    // edit without a keystroke or any injected event.
    std::fs::write(fx.home.join("edited-while-idle"), "new contents").unwrap();
    let deadline = Instant::now() + listener::HEARTBEAT_INTERVAL + Duration::from_secs(10);
    while !fx.screen_has(&expected) {
        assert!(
            Instant::now() < deadline,
            "missing {expected:?}\n{}",
            fx.term.dump()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The reconnect marker refreshes an idle prompt after a daemon restart.
#[test]
#[ignore = "daemon-backed live-loop e2e; shake out in CI (chevron-ffu.5)"]
#[cfg(feature = "daemon")]
fn live_prompt_survives_daemon_restart() {
    let mut fx = LiveFixture::spawn();

    // Liveness before the restart.
    git_in(&fx.home, &["checkout", "-q", "-b", "before"]);
    fx.drive_until(
        || fx.fire_home_git_event(),
        "redraw before the restart",
        |s| lines(s).iter().any(|l| l.contains("before")),
    );

    // Change the branch while the daemon is down. With watcher-free
    // fixtures and no post-restart event, only the reconnect marker can
    // refresh the prompt.
    fx.restart_daemon(|home| git_in(home, &["checkout", "-q", "-b", "afterrestart"]));
    fx.term
        .wait_for("redraw on reconnect with no new event", |screen| {
            lines(screen)
                .iter()
                .any(|line| line.contains("afterrestart"))
        });
}

/// End-to-end proof that the dark-launched live prompt redraws on a
/// chevrond event with NO keystroke (chevron-ffu.1).
///
/// Stands up an in-process chevrond on a hermetic socket, makes `$HOME` a
/// one-commit git repo on branch `base`, and launches an interactive zsh
/// wired to that daemon with the live subscriber on. Then — without
/// sending any input — it switches the on-disk branch to `livebranch` and
/// injects `FsEvent`s until the prompt repaints. The new branch can reach
/// the screen only via `chevron subscribe` -> `zle -F` -> async render ->
/// `reset-prompt`, so its appearance with an untouched keyboard proves the
/// event-driven redraw path end to end.
///
/// `#[ignore]`d pending shake-out across terminals/CI — that hardening *is*
/// the parent epic (chevron-ffu). Run explicitly with:
///
/// ```text
/// cargo test --test shell_pty -- --ignored live_prompt_redraws_on_daemon_event
/// ```
#[test]
#[ignore = "daemon-backed live-loop e2e; shake out in CI before un-ignoring (chevron-ffu.1)"]
#[cfg(feature = "daemon")]
fn live_prompt_redraws_on_daemon_event() {
    let fx = LiveFixture::spawn();
    // Switch the branch on disk — NO shell input — then drive daemon events
    // until the prompt repaints. The new branch reaches the screen only via
    // subscribe -> zle -F -> async render -> reset-prompt.
    git_in(&fx.home, &["checkout", "-q", "-b", "livebranch"]);
    fx.drive_until(
        || fx.fire_home_git_event(),
        "the prompt to redraw to the new branch with an untouched keyboard",
        |s| lines(s).iter().any(|l| l.contains("livebranch")),
    );
}

// ── Inc 4: host compose-mode transient (end-to-end) ──────────────────────────
//
// These spawn the test-built `chevron host` binary (only present under
// --features host) running a REAL zsh child in compose mode, and assert
// against the COMPOSITED grid chevron paints — the loop integration the
// cross-model host.rs unit tests can't reach: env plumbing (CHEVRON_TRANSIENT=0
// in the child), the DECSTBM bar, and the collapse/recolor rendered through
// chevron's own cell→ANSI. Dark until CI runs --features host (chevron-7w3).
#[cfg(feature = "host")]
impl Term {
    /// Spawn the host with its top bar, optionally compositing the child grid.
    fn spawn_host_status(rows: u16, cols: u16, compose: bool) -> Self {
        let home = tempfile::TempDir::new().unwrap();
        let home_path = home.path().canonicalize().unwrap();
        let bin = std::path::Path::new(env!("CARGO_BIN_EXE_chevron"));
        let bin_dir = bin.parent().unwrap();

        std::fs::write(home_path.join(".zshenv"), "setopt no_global_rcs\n").unwrap();
        std::fs::write(
            home_path.join(".zshrc"),
            format!(
                "path=({} $path)\neval \"$(chevron init zsh)\"\n",
                bin_dir.display()
            ),
        )
        .unwrap();

        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();

        // The test-built binary carries `chevron host` only under --features
        // host; it prepends its own dir to the child's PATH so the inner
        // zsh's `chevron init` resolves the same binary.
        let mut cmd = CommandBuilder::new(bin);
        cmd.args(["host", "--status", "--", "zsh", "-i"]);
        cmd.cwd(&home_path);
        cmd.env("HOME", &home_path);
        cmd.env("TERM", "xterm-256color");
        cmd.env("LANG", "en_US.UTF-8");
        cmd.env("LC_ALL", "en_US.UTF-8");
        cmd.env("CHEVRON_NO_DAEMON", "1");
        cmd.env("CHEVRON_LIVE", "0");
        cmd.env("XDG_RUNTIME_DIR", &home_path);
        if compose {
            cmd.env("CHEVRON_HOST_COMPOSITE", "1");
        } else {
            cmd.env_remove("CHEVRON_HOST_COMPOSITE");
        }
        for var in [
            "TMUX",
            "TMUX_PANE",
            "ZDOTDIR",
            "CHEVRON_TRANSIENT",
            "CHEVRON_OSC133",
            "CHEVRON_ASYNC",
            "CHEVRON_CACHE_FILE",
            "CHEVRON_TRANSIENT_DURATION_MS",
            "CHEVRON_HISTORY",
        ] {
            cmd.env_remove(var);
        }

        if !compose {
            cmd.env("CHEVRON_TRANSIENT", "0");
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new(
            std::num::NonZeroU16::new(rows).expect("rows"),
            std::num::NonZeroU16::new(cols).expect("cols"),
            200,
        )));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let threads = TerminalThreads::start(&*pair.master, &parser, &raw, None, Dsr::Silent);
        let term = Term {
            _threads: threads,
            parser,
            raw,
            writer,
            child,
            master: pair.master,
            home,
        };
        term.wait_for("initial host prompt", |s| {
            let ls = lines(s);
            ls.first().is_some_and(|b| b.contains("chevron host"))
                && ls.iter().any(|l| l.contains(LIVE_PROMPT_MARK))
        });
        term
    }

    /// Send `cmd`, then wait until it has collapsed to `❯ cmd` as the
    /// bottom-most glyph row with the next prompt below. Robust once the
    /// screen scrolls: the collapsed-row COUNT plateaus (old rows scroll off
    /// as new ones arrive), so `run`'s count test can't be used, but the
    /// bottom glyph row still flips when the commands alternate.
    fn collapse_expect(&self, cmd: &str) {
        self.send_line(cmd);
        let want = format!("{CHEVRON} {cmd}");
        self.wait_for(&format!("`{cmd}` collapsed at the bottom"), move |s| {
            prompt_ready(s) && chevron_rows(s).last().map(String::as_str) == Some(want.as_str())
        });
    }
}

#[cfg(feature = "host")]
#[test]
fn host_status_clear_preserves_bar_and_content() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_host_status(ROWS, COLS, false);
    t.send_line(r"printf '\e[H\e[2JCLEARED\n'");
    t.wait_for("clear homes below the status bar", |screen| {
        let rows = lines(screen);
        rows[0].contains("chevron host") && rows[1] == "CLEARED" && prompt_ready(screen)
    });
}

#[cfg(feature = "host")]
#[test]
fn host_compose_collapses_and_recolors_by_exit_status() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_host_status(ROWS, COLS, true);

    // chevron reserves row 1 for its own bar (the child scrolls below it).
    let bar = t.with_screen(|s| lines(s).first().cloned().unwrap_or_default());
    assert!(bar.contains("chevron host"), "status bar on row 1: {bar:?}");

    // A failing command: chevron collapses the prompt to `❯ false` and, on
    // OSC 133 D;1, recolors the glyph red — no shell DSR transient involved.
    t.run("false");
    t.wait_settled(Duration::from_millis(250));
    assert_eq!(
        t.with_screen(chevron_glyphs),
        1,
        "exactly one collapsed glyph, no duplicate\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(0),
        RED,
        "exit 1 recolors the collapsed glyph red\n{}",
        t.dump()
    );

    // A succeeding command: a second collapsed line, glyph green.
    t.run("true");
    t.wait_settled(Duration::from_millis(250));
    assert_eq!(
        t.with_screen(chevron_glyphs),
        2,
        "two collapsed glyphs after two commands\n{}",
        t.dump()
    );
    assert_eq!(
        t.chevron_color_on_nth(1),
        GREEN,
        "exit 0 recolors the collapsed glyph green\n{}",
        t.dump()
    );
}

/// A PTY queues only so much unread input. A paste larger than that
/// while the command under `chevron host` was busy parked the host
/// inside a blocking write to the child's PTY: it stopped draining the
/// child's output, the child blocked on the echo of the paste, and the
/// session never moved again — the outer terminal left raw.
#[cfg(feature = "host")]
#[test]
fn host_survives_a_paste_the_command_does_not_read() {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let home = tempfile::TempDir::new().unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_chevron"));
    cmd.args(["host", "--", "sh", "-c", "sleep 1; echo done"]);
    cmd.cwd(home.path());
    cmd.env("HOME", home.path());
    cmd.env("TERM", "xterm-256color");
    cmd.env("CHEVRON_NO_DAEMON", "1");
    cmd.env("XDG_RUNTIME_DIR", home.path());
    let mut host = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    // The outer terminal: shows what the host prints, and pastes 5 KiB of
    // lines while the command sleeps. A real terminal never blocks on
    // either, hence a thread each.
    let (mut screen, wake) = PtyReader::new(&*pair.master);
    let (seen_tx, seen_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = screen.read(&mut buf) {
            seen.extend_from_slice(&buf[..n]);
        }
        let _ = seen_tx.send(seen);
    });
    let mut keyboard = pair.master.take_writer().unwrap();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let _ = keyboard.write_all(&b"a line of a pasted block\r".repeat(200));
        // The join handle holds the writer open until the host exits.
        keyboard
    });

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = host.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            host.kill().unwrap();
            break host.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(writer.join().unwrap());
    drop(pair.master);
    let seen = seen_rx.recv_timeout(Duration::from_secs(5));
    let _ = wake.shutdown(std::net::Shutdown::Both);
    reader.join().unwrap();
    assert!(status.success(), "{status:?}");
    let seen = seen.unwrap();
    assert!(
        seen.windows(4).any(|w| w == b"done"),
        "the command's output never reached the terminal: {:?}",
        String::from_utf8_lossy(&seen)
    );
}

#[cfg(feature = "host")]
#[test]
fn host_compose_recolor_survives_scrolling() {
    if !zsh_available() {
        return;
    }
    let t = Term::spawn_host_status(ROWS, COLS, true);
    // Enough commands to overflow the 24-row screen so the earliest collapsed
    // lines scroll off the top. The glyphs still on screen were recolored on
    // OSC 133 D at rows that had since scrolled — the case the DSR transient's
    // stale absolute row cannot follow. Exit status alternates so a
    // mis-tracked recolor would leave a glyph neutral or the wrong color.
    for i in 0..26 {
        t.collapse_expect(if i % 2 == 0 { "true" } else { "false" });
    }
    t.wait_settled(Duration::from_millis(250));

    let count = t.with_screen(|s| chevron_rows(s).len());
    let colors: Vec<vt100::Color> = (0..count).map(|n| t.chevron_color_on_nth(n)).collect();
    assert!(
        count >= 4,
        "several collapsed lines survived the scroll\n{}",
        t.dump()
    );
    for c in &colors {
        assert!(
            *c == RED || *c == GREEN,
            "every on-screen glyph keeps a status color (never a neutral stale-recolor), got {c:?}\n{}",
            t.dump()
        );
    }
    // The last command (i = 25, odd) was `false` → the bottom-most glyph red.
    assert_eq!(
        *colors.last().unwrap(),
        RED,
        "the most recent command (false) recolored red at its scrolled row\n{}",
        t.dump()
    );
}
