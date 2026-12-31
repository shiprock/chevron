#!/usr/bin/env python3
"""Stress and soak harness for Chevron.

Runs real zsh shells in a private tmux server against an isolated chevrond
under a seeded random workload, checks invariants as it goes, and keeps an
evidence bundle when one fails. Design: docs/stress-harness.md.

    python3 scripts/stress.py run [--duration 120] [--shells 6] [--seed N] [--fuzz]
    python3 scripts/stress.py git-diff [--seed N --steps N --suite all|git|metadata | --replay FILE]
    python3 scripts/stress.py watch          # read-only view of the newest run
    python3 scripts/stress.py cleanup [RUN_DIR ...]
    python3 scripts/stress.py selftest

Exit status: 0 when every check passed, 1 when Chevron broke an invariant,
2 when the harness or its environment failed.
"""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import contextlib
import dataclasses
import fcntl
import glob
import hashlib
import json
import os
import random
import re
import select
import shlex
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unicodedata
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
COUNTS = ("staged", "modified", "untracked", "conflicted", "ahead", "behind", "stashed")
EVENTUAL = 10.0  # deadline for eventual assertions, as in tests/shell_pty.rs
HISTORY_AGE = 90.0  # a spooled event waits for the daemon's 60 s watchdog tick
SPOOL_LIMIT = 512  # half the client spool cap in src/daemon/spool.rs
FREEZE_GAP = 2.0
PROBE_GAP = 0.15  # between probes once the daemon agrees with Git
FAST_GAP = 0.025  # between probes until a fresh OK arrives
DAEMON_TTL = 0.1  # TTL in src/daemon/state.rs
TAG_RE = re.compile(r"^ ?: (s\d+-\d{6}); ")
TAG_ANY = re.compile(r"s\d+-\d{6}")
NAMESPACE_RE = re.compile(r"(?<![\w-])r(\d+)-")

# Fuzz mode builds names and command text from these fragments: tmux format
# syntax, zsh prompt and expansion syntax, the wire protocol's escapes, shell
# syntax, awkward Unicode, and control characters. Typed text holds no NUL,
# ^C, ^Q or ^S: the terminal turns those into a signal or flow control, even
# after zle's quoted-insert. No fragment is invalid UTF-8, which tmux and zle
# cannot deliver intact.
FUZZ_FRAGMENTS = (
    "#{pane_id}", "#S", "#W", "#[fg=red]", "##", "#", "#,", "#}", "#{",
    "%F{red}", "%~", "%(?.a.b)", "%{", "%%", "$HOME", "${HOME}", "!", "!!",
    "%41", "%0A", "%2", "%zz", "%", " ", "=", "a=b", "+", "&", '"', "'", "\\",
    ";", "|", "*", "?", "[a]", "~", "<", ">", "(", ")", "{", "}", "-",
    "\u00e9", "e\u0301", "\U0001F600", "\u202e", "\u200b", "\ufeff", "\u2028", "\u65e5\u672c", "\u0085",
    "\x1b[31m",
)
FUZZ_CONTROLS = tuple(chr(c) for c in range(1, 32) if c not in (3, 17, 19)) + ("\x7f",)
# A canary command creates HOME/canary-<id>; the file must never appear.
CANARY_FORMS = ("#(cd;touch${IFS}canary-%s)", "$(cd;touch${IFS}canary-%s)", "`cd;touch${IFS}canary-%s`")
REF_FORBIDDEN = re.compile(r"[\x00-\x20\x7f~^:?*\[\\]")


class Violation(Exception):
    """Chevron broke an invariant: exit 1."""

    def __init__(self, check, message, **evidence):
        super().__init__(f"{check}: {message}")
        self.check = check
        self.message = message
        self.evidence = evidence


class HarnessFault(Exception):
    """The harness or its environment failed, not Chevron: exit 2."""


class Interrupted(Exception):
    """A signal asked the driver to stop."""


# Daemon wire protocol (src/daemon/proto/v2.rs), spoken independently of
# Chevron's own decoder so a wire-format regression cannot hide.

_SAFE = frozenset(range(0x21, 0x7F)) - {0x25}


def pct_encode(text):
    return "".join(chr(b) if b in _SAFE else f"%{b:02X}" for b in text.encode())


def pct_decode(text):
    raw, out, i = text.encode(), bytearray(), 0
    while i < len(raw):
        if raw[i] == 0x25:
            out.append(int(raw[i + 1:i + 3], 16))
            i += 3
        else:
            out.append(raw[i])
            i += 1
    return out.decode()


def parse_reply(line):
    if isinstance(line, dict):
        # Normalize JSON counts for the same oracle used by the private
        # scanner's text format and the synthetic checker fixtures.
        kind = line["op"]
        if kind == "ERR" and line.get("code") == "unavailable":
            # Discovery missed the prompt budget. The convergence check
            # still requires fresh counts within the original deadline.
            return "PENDING", {}
        if kind == "GIT":
            kind = {"fresh": "OK", "recent": "RECENT", "branch": "BRANCH", "none": "NONE"}[line["state"]]
        return kind, {k: str(v) for k, v in line.items()}
    kind, _, rest = line.partition(" ")
    fields = {}
    for token in rest.split():
        key, _, value = token.partition("=")
        fields[key] = pct_decode(value)
    return kind, fields


def daemon_call(sock_path, request, timeout=5.0):
    """Require V2 on the private daemon started by this harness."""
    def read_frame(stream):
        line = stream.readline(16384)
        if not line.endswith(b"\n"):
            raise OSError("incomplete daemon frame")
        try:
            frame = json.loads(line)
        except ValueError as err:
            raise OSError("invalid daemon JSON") from err
        if not isinstance(frame, dict) or not frame.get("request_id"):
            raise OSError(f"invalid daemon reply {frame!r}")
        return frame

    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(timeout)
        conn.connect(str(sock_path))
        conn.sendall(b"HELLO 2\n")
        with conn.makefile("rb") as stream:
            hello = read_frame(stream)
            if hello.get("op") != "HELLO" or hello.get("proto") != 2:
                raise OSError(f"bad handshake {hello!r}")
            if request["op"] == "PROMPT" and any(
                hello.get(key) != value for key, value in request["client"].items()
            ):
                raise OSError("daemon release or schema changed during the trial")
            conn.sendall((json.dumps(request) + "\n").encode())
            reply = read_frame(stream)
            expected = "GIT" if request["op"] == "PROMPT" else "VERSION"
            if expected == "GIT" and reply.get("op") == "ERR" and reply.get("code") == "unavailable":
                return reply
            if reply.get("op") != expected:
                raise OSError(f"expected {expected}, got {reply!r}")
            return reply


def parse_porcelain(text):
    """Map `git status --porcelain=v2 --branch --show-stash` onto Chevron's
    counts (src/segments/git.rs:183-227). A conflict counts only as
    conflicted; git omits the stash and ahead/behind lines when they are 0."""
    status: dict = dict.fromkeys(COUNTS, 0)
    status["branch"] = None
    for line in text.split("\n"):  # not splitlines: branch names can hold U+0085 and U+2028
        if line.startswith("# branch.head "):
            status["branch"] = line[len("# branch.head "):]
        elif line.startswith("# branch.ab "):
            ahead, behind = line.split()[2:4]
            status["ahead"], status["behind"] = int(ahead), -int(behind)
        elif line.startswith("# stash "):
            status["stashed"] = int(line.split()[2])
        elif line[:2] in ("1 ", "2 "):
            xy = line.split()[1]
            status["staged"] += xy[0] != "."
            status["modified"] += xy[1] != "."
        elif line.startswith("u "):
            status["conflicted"] += 1
        elif line.startswith("? "):
            status["untracked"] += 1
    return status


def wait_for_daemon(daemon, sock):
    deadline = time.monotonic() + 5
    while True:
        if daemon.poll() is not None:
            raise HarnessFault(f"daemon exited with {daemon.returncode} at startup")
        try:
            return daemon_call(sock, {"op": "VERSION"}, timeout=0.5)
        except OSError:
            if time.monotonic() > deadline:
                raise HarnessFault("daemon did not answer HELLO within 5 s") from None
            time.sleep(0.05)


def scan_once(binary, env, repo, git_dir):
    """Chevron's one-shot scanner, to classify a git-truth failure."""
    proc = subprocess.Popen([binary, "--internal-git-scan-v1", str(repo),
                             str(git_dir)], env=env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    out, keepalive = proc.stdout, proc.stdin  # the child exits when its stdin closes
    assert out is not None and keepalive is not None
    try:
        ready = select.select([out], [], [], EVENTUAL)[0]
        return out.readline().strip() if ready else "(no output in 10 s)"
    finally:
        keepalive.close()
        out.close()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


# Shell journals: one line per hook call, written by the .zshrc below.

def unescape(field):
    table = {"t": "\t", "n": "\n", "r": "\r"}
    return re.sub(r"\\(.)", lambda m: table.get(m.group(1), m.group(1)), field)


def parse_record(line):
    p = line.split("\t")
    try:
        if p[0] == "S" and len(p) == 4:
            return ("S", float(p[1]), unescape(p[2]), unescape(p[3]))
        if p[0] == "E" and len(p) == 4:
            return ("E", float(p[1]), int(p[2]), unescape(p[3]))
        if p[0] == "R" and len(p) == 3:
            return ("R", float(p[1]), p[2])
        if p[0] == "B" and len(p) == 7:
            return ("B", float(p[1]), int(p[2]), p[3], p[4], p[5], unescape(p[6]))
    except ValueError:
        pass
    raise Violation("input", f"malformed journal line {line!r}")


ZSHRC = r"""
[[ $TMUX == "{root}/t,"* && $CHEVRON_SOCKET_DIR == "{root}/rt" && $HOME == "{root}/home" ]] || exit 97
path=("{root}/bin" $path)
[[ ${{commands[chevron]}} == "{root}/bin/chevron" ]] || exit 98
zmodload zsh/datetime
autoload -Uz add-zsh-hook
typeset -g _st_j="{root}/journal/${{TMUX_PANE#%}}.log"
_st_enc() {{ REPLY=${{1//\\/\\\\}}; REPLY=${{REPLY//$'\t'/\\t}}; REPLY=${{REPLY//$'\n'/\\n}}; REPLY=${{REPLY//$'\r'/\\r}} }}
eval "$(chevron init zsh)"
_st_pre()  {{ local c; _st_enc "$1"; c=$REPLY; _st_enc "$PWD"; print -r -- "S"$'\t'"$EPOCHREALTIME"$'\t'"$REPLY"$'\t'"$c" >> $_st_j }}
_st_post() {{ local st=$?; _st_enc "$PWD"; print -r -- "E"$'\t'"$EPOCHREALTIME"$'\t'"$st"$'\t'"$REPLY" >> $_st_j }}
_st_init() {{ print -r -- "R"$'\t'"$EPOCHREALTIME"$'\t'"$CONTEXT" >> $_st_j }}
add-zsh-hook preexec _st_pre
add-zsh-hook precmd _st_post
zle -N zle-line-init _st_init
_st_enc "$PWD"
print -r -- "B"$'\t'"$EPOCHREALTIME"$'\t'"$$"$'\t'"$TMUX"$'\t'"${{commands[chevron]}}"$'\t'"${{_chevron_session_id-}}"$'\t'"$REPLY" >> $_st_j
"""

TMUX_CONF = """\
set -g default-terminal screen-256color
set -g update-environment ""
set -g history-limit 50000
set -g remain-on-exit on
set -g window-size manual
bind -n q detach-client
"""


@dataclasses.dataclass
class Action:
    shell: int
    session: str
    tag: str | None  # None for an empty Enter
    line: str
    kind: str
    private: bool = False
    repo: int | None = None
    mutating: bool = False
    duration: float = 0.0
    phase: str = "S"  # next journal record expected: S, E, R or done
    deadline: float = 0.0
    s_wall: float | None = None
    s_pwd: str | None = None
    e_wall: float | None = None
    e_status: int | None = None
    r_wall: float | None = None


class Shell:
    """One pane: tails its journal and checks each typed line's records."""

    def __init__(self, idx, pane, journal, rng):
        self.idx, self.pane, self.journal, self.rng = idx, pane, Path(journal), rng
        self.offset, self.partial = 0, b""
        self.pid = self.session = self.cwd = self.boot = None
        self.ready = False
        self.current: Action | None = None
        self.seq = 0
        self.next_at = 0.0

    def read(self):
        try:
            with open(self.journal, "rb") as f:
                f.seek(self.offset)
                data = f.read()
        except FileNotFoundError:
            return []
        self.offset += len(data)
        *lines, self.partial = (self.partial + data).split(b"\n")
        return [parse_record(line.decode("utf-8", "surrogateescape")) for line in lines]

    def feed(self, rec, now):
        """Apply one record; return the Action it completed, if any."""
        kind, me = rec[0], f"shell s{self.idx}"
        if kind == "B":
            self.pid, self.session, self.cwd = rec[2], rec[5], rec[6]
            self.boot = (rec[3], rec[4])
            return None
        act = self.current
        if act is None:
            if not self.ready and kind == "E":
                self.cwd = rec[3]
                return None
            if not self.ready and kind == "R":
                self.ready = True
                return None
            raise Violation("input", f"{me} recorded {kind} with no line typed", record=rec)
        if kind != act.phase:
            raise Violation("input", f"{me} recorded {kind}, expected {act.phase} for {act.line!r}", record=rec)
        if kind == "S":
            if rec[3] != act.line:
                raise Violation("input", f"{me} executed {rec[3]!r}, typed {act.line!r}", record=rec)
            act.s_wall, act.s_pwd, act.phase = rec[1], rec[2], "E"
            act.deadline = now + EVENTUAL + act.duration
        elif kind == "E":
            act.e_wall, act.e_status, act.phase = rec[1], rec[2], "R"
            self.cwd = rec[3]
            act.deadline = now + EVENTUAL
        else:
            if rec[2] != "start":
                raise Violation("input", f"{me} prompted with CONTEXT={rec[2]} after {act.line!r}", record=rec)
            act.r_wall, act.phase = rec[1], "done"
            self.current = None
            return act
        return None

    def check_deadline(self, now):
        act = self.current
        if act is not None and act.phase != "done" and now > act.deadline:
            what = {"S": "start", "E": "end", "R": "prompt"}[act.phase]
            raise Violation("shells", f"shell s{self.idx} gave no {what} for {act.line!r} in time", pane=self.pane)


def death(status, sig):
    """Describe a dead pane from tmux's pane_dead_status and pane_dead_signal.
    The signal is a lowercase name such as 'kill' where the platform has
    names, and a number elsewhere."""
    if not sig:
        return f"exited with status {status}"
    return f"was killed by SIG{sig.upper()}" if sig.isalpha() else f"was killed by signal {sig}"


def repo_index(path, repos):
    """Index of the repo that `path` lies in, given each repo's path."""
    if path is not None:
        for k, repo in enumerate(repos):
            if path == repo or path.startswith(repo + "/"):
                return k
    return None


def title_foreign(repo, title):
    """Repos other than `repo` whose branch namespace appears in a title."""
    return {int(n) for n in NAMESPACE_RE.findall(title)} - {repo}


def nfc(text):
    """Canonical composition, for comparing names. libgit2 precomposes
    reference names when core.precomposeUnicode is set, as `git init` sets it
    on macOS, while `git status` prints a branch as HEAD stores it. A branch
    created decomposed therefore reads as NFC from Chevron and NFD from git,
    and the two display the same."""
    return text if text is None else unicodedata.normalize("NFC", text)


def shown(text):
    """Text as Chevron prints it on the title line: color::printable writes
    each control character as Rust's char::escape_default does."""
    names = {"\t": "\\t", "\n": "\\n", "\r": "\\r"}
    return "".join(names.get(c, f"\\u{{{ord(c):x}}}") if unicodedata.category(c) == "Cc" else c
                   for c in text)


def tmux_text(title):
    """The text tmux shows for a title: Chevron's own #[...] style
    directives dropped and ## read as #. None if a lone # would start a tmux
    format sequence, which can insert tmux data or run a command."""
    out, i = [], 0
    while i < len(title):
        if title[i] != "#":
            out.append(title[i])
            i += 1
        elif title.startswith("##", i):
            out.append("#")
            i += 2
        elif title.startswith("#[", i) and "]" in title[i:]:
            i = title.index("]", i) + 1
        else:
            return None
    return "".join(out)


def title_problem(title, cwd, repo=None):
    """Why a pane title does not show its shell's directory, else None.
    `repo` is (index, directory name, branch prefix) for a shell in a repo.
    Titles come from src/segments/tmux_title.rs: `<icon> <repo> <branch>`
    in a repo, `<folder icon> <dir name>` elsewhere."""
    text = tmux_text(title)
    if text is None:
        return f"the title {title!r} holds a tmux format sequence"
    text = nfc(text)
    names = {int(n) for n in NAMESPACE_RE.findall(text)}
    if repo is None:
        if names or not text.endswith(nfc(f" {shown(Path(cwd).name)}")):
            return f"the title {title!r} does not name the directory"
    else:
        k, name, prefix = repo
        if names != {k} or nfc(f" {shown(name)} {shown(prefix)}") not in text:
            return f"the title {title!r} does not name {name!r} and its branch"
    return None


def sq(text):
    """`text` as one zsh word, in single quotes."""
    return "'" + text.replace("'", "'\\''") + "'"


def zle_keys(line):
    """Bytes that leave `line` in zle's buffer: a control character goes in
    behind ^V (quoted-insert), so zle inserts it rather than running the
    widget bound to it."""
    return b"".join(b"\x16" + c.encode() if c < " " or c == "\x7f" else c.encode() for c in line)


def fragment(rng):
    return rng.choice(FUZZ_CONTROLS) if rng.random() < 0.1 else rng.choice(FUZZ_FRAGMENTS)


def fuzz_text(rng):
    """Command text for fuzz mode. Some lines straddle the daemon's 8 KiB
    request line (src/daemon/listener.rs), past which the client spools the
    event, and a few go well past it."""
    roll = rng.random()
    size = (rng.randint(7600, 8800) if roll < 0.04 else rng.randint(12000, 16000) if roll < 0.05
            else rng.randint(200, 3000) if roll < 0.2 else 0)
    text = "".join(fragment(rng) for _ in range(rng.randint(1, 8)))
    while len(text.encode()) < size:
        text += fragment(rng) if rng.random() < 0.3 else "x" * rng.randint(10, 300)
    return text


def history_findings(actions, rows, spool_texts, now, final, age=HISTORY_AGE):
    """Compare typed lines with history rows.

    Returns (findings, verified). A finding is (check, message, presence),
    where presence marks the lost-or-stuck kind that spool overflow makes
    inconclusive. Rows are (id, session_id, cwd, cmd, started_at,
    finished_at, exit_status).
    """
    found, by_tag = [], {}
    for row in rows:
        _, session, cwd, cmd, _, finished, status = row
        if cmd.startswith(" "):
            found.append(("privacy", f"space-prefixed command recorded: {cmd!r}", False))
            continue
        m = TAG_RE.match(cmd)
        act = actions.get(m.group(1)) if m else None
        if act is None:
            found.append(("history", f"phantom row {cmd!r}", False))
            continue
        if act.tag in by_tag:
            found.append(("history", f"duplicate rows for {cmd!r}", False))
            continue
        by_tag[act.tag] = row
        if cmd != act.line:
            found.append(("history", f"row {cmd!r} differs from typed {act.line!r}", False))
        if session != act.session:
            found.append(("history", f"{act.tag}: session {session}, shell has {act.session}", False))
        if act.s_pwd is not None and cwd != act.s_pwd:
            found.append(("history", f"{act.tag}: cwd {cwd!r}, shell was in {act.s_pwd!r}", False))
        if finished is not None and act.e_status is not None and status != act.e_status:
            found.append(("history", f"{act.tag}: exit status {status}, shell saw {act.e_status}", False))
    spooled = "\n".join(spool_texts)
    spooled_tags = set(TAG_ANY.findall(spooled))
    verified = 0
    for tag, act in actions.items():
        if act.private:
            if tag in spooled_tags:
                found.append(("privacy", f"space-prefixed command spooled: {act.line!r}", False))
            continue
        if act.s_wall is None:
            continue
        row = by_tag.get(tag)
        if row is None:
            if final or now - act.s_wall > age:
                where = "stuck in the spool" if tag in spooled_tags else "lost"
                found.append(("history", f"{tag} has no row ({where}): {act.line!r}", True))
        elif row[5] is None:
            if act.e_wall is not None and (final or now - act.e_wall > age):
                where = "stuck in the spool" if row[0] in spooled else "lost"
                found.append(("history", f"{tag} never got its end ({where}): {act.line!r}", True))
        elif act.e_status is not None and row[6] == act.e_status:
            verified += 1
    return found, verified


def processes():
    """(pid, text) for every process; text holds arguments and environment."""
    if sys.platform == "darwin":
        out = subprocess.run(["ps", "-Eww", "-A", "-o", "pid=,command="], capture_output=True, text=True,
                             errors="replace").stdout
        result = []
        for line in out.split("\n"):  # environments hold fuzzed paths; U+2028 must not split a line
            pid, _, text = line.strip().partition(" ")
            if pid.isdigit():
                result.append((int(pid), text))
        return result
    result = []
    for proc in glob.glob("/proc/[0-9]*"):
        try:
            text = b" ".join(Path(proc, name).read_bytes().replace(b"\0", b" ") for name in ("cmdline", "environ"))
        except OSError:
            continue
        result.append((int(Path(proc).name), text.decode(errors="replace")))
    return result


def load_record(root):
    try:
        return json.loads((Path(root) / "run.json").read_text())
    except (OSError, ValueError):
        return None


def teardown_record(root, rec):
    """Stop a run's tmux server and daemon from its run.json alone."""
    root = Path(root)
    env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"), "LANG": "en_US.UTF-8"}
    subprocess.run([rec["tmux"], "-S", str(root / "t"), "kill-server"], env=env, capture_output=True)
    pid = rec.get("daemon_pid")
    if pid and any(p == pid and str(root) in text for p, text in processes()):
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + 35
        while time.monotonic() < deadline and any(p == pid for p, _ in processes()):
            time.sleep(0.2)
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)


class Run:
    def __init__(self, args):
        """Check the tools and binary, then make the run root."""
        self.args = args
        self.seed = args.seed if args.seed is not None else random.randrange(1 << 31)
        self.run_id = time.strftime("%Y%m%d-%H%M%S") + f"-s{self.seed}"
        self.tools = {}
        for name in ("tmux", "git", "zsh"):
            found = shutil.which(name)
            if not found:
                raise HarnessFault(f"{name} not found on PATH")
            self.tools[name] = os.path.realpath(found)
        self.binary = Path(args.chevron).resolve()
        if not os.access(self.binary, os.X_OK):
            raise HarnessFault(f"no Chevron binary at {self.binary}; run cargo build --release --locked")
        # The build id misses edits made after build.rs last ran; the digest does not.
        self.digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        self.root = Path(os.path.realpath(tempfile.mkdtemp(prefix="chevron-stress-", dir="/tmp")))
        self.daemon = self.guard = self.window = None
        self.shells, self.by_pane, self.actions = [], {}, {}
        self.typed = self.done = 0
        self.done_times = collections.deque(maxlen=2000)
        self.hello_ms = collections.deque(maxlen=5000)
        self.slowest_prompt = 0.0
        self.spool_now = self.spool_max = self.rows = self.verified = 0
        self.inconclusive = None
        self.last = ""
        self.phase = "setup"
        self.started = time.monotonic()
        self.load_end = None
        self.torn_down = False
        self.freezer = Freezer(self)
        self.last_summary = 0.0
        self.fuzz_rng = random.Random(f"{self.seed}:fuzz")
        self.canaries = {}

    # Setup

    def setup(self):
        root = self.root
        for d in ("bin", "home", "journal", "repos", "plain", "config", "cache", "xstate", "tmp", "typing"):
            (root / d).mkdir()
        for d in ("rt", "state", "xrt"):
            (root / d).mkdir(mode=0o700)
        for name, path in self.tools.items():
            (root / "bin" / name).symlink_to(path)
        (root / "bin/chevron").symlink_to(self.binary)
        self.sock = root / "rt/chevrond.sock"
        self.repos_dir = root / "repos"
        self.env = {
            "PATH": f"{root / 'bin'}:/usr/bin:/bin:/usr/sbin:/sbin",
            "HOME": str(root / "home"),
            "ZDOTDIR": str(root / "home"),
            "USER": os.environ.get("USER", "stress"),
            "LOGNAME": os.environ.get("LOGNAME", os.environ.get("USER", "stress")),
            "LANG": "en_US.UTF-8",
            "TERM": "xterm-256color",
            "TMPDIR": str(root / "tmp"),
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_STATE_HOME": str(root / "xstate"),
            "XDG_RUNTIME_DIR": str(root / "xrt"),
            "CHEVRON_SOCKET_DIR": str(root / "rt"),
            "CHEVRON_STATE_DIR": str(root / "state"),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "stress",
            "GIT_AUTHOR_EMAIL": "stress@example.invalid",
            "GIT_COMMITTER_NAME": "stress",
            "GIT_COMMITTER_EMAIL": "stress@example.invalid",
            "GIT_EDITOR": "true",
            "GIT_PAGER": "cat",
            "RUST_BACKTRACE": "1",
            "CHEVRON_STRESS_RUN": self.run_id,
        }
        version = self.chevron("version").stdout.strip()
        m = re.fullmatch(r"chevron (\S+) \((\S+)\)", version)
        if not m:
            raise HarnessFault(f"unexpected `chevron version` output {version!r}")
        self.version, self.build = m.group(1), m.group(2)
        head = subprocess.run(["git", "-C", str(REPO_ROOT), "rev-parse", "--short=12", "HEAD"],
                              capture_output=True, text=True).stdout.strip()
        if head and self.build.split("-")[0] != head:
            print(f"warning: binary build {self.build} is not HEAD {head}", file=sys.stderr)
        self.lock_fd = os.open(root / "driver.lock", os.O_RDWR | os.O_CREAT, 0o600)
        fcntl.flock(self.lock_fd, fcntl.LOCK_EX)
        self.save_record()
        self.guard = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "_guard", str(root)],
                                      stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                      stderr=subprocess.DEVNULL, start_new_session=True)
        self.save_record()
        (root / "home/.zshenv").write_text("setopt no_global_rcs\n")
        (root / "home/.zshrc").write_text(ZSHRC.format(root=root))
        (root / "tmux.conf").write_text(TMUX_CONF)
        self.make_repos()
        self.actions_log = open(root / "actions.jsonl", "a", buffering=1)
        self.samples_log = open(root / "samples.jsonl", "a", buffering=1)

    def save_record(self, **extra):
        rec = {"id": self.run_id, "root": str(self.root), "seed": self.seed, "args": vars(self.args),
               "created": time.time(), "tmux": self.tools["tmux"], "git": self.tools["git"],
               "zsh": self.tools["zsh"], "chevron": str(self.binary), "chevron_sha256": self.digest,
               "build": getattr(self, "build", None), "env": getattr(self, "env", None),
               "driver_pid": os.getpid(), "guard_pid": self.guard.pid if self.guard else None,
               "daemon_pid": self.daemon.pid if self.daemon else None, "torn_down": self.torn_down}
        rec.update(extra)
        tmp = self.root / "run.json.tmp"
        tmp.write_text(json.dumps(rec, indent=2))
        tmp.replace(self.root / "run.json")

    def chevron(self, *args, **kw):
        for key in ("CHEVRON_SOCKET_DIR", "CHEVRON_STATE_DIR", "HOME"):
            if not self.env[key].startswith(f"{self.root}/"):
                raise HarnessFault(f"{key}={self.env[key]} is outside the run root")
        return subprocess.run([str(self.root / "bin/chevron"), *args], env=self.env, cwd=self.root,
                              capture_output=True, text=True, **kw)

    def tmux(self, *args, check=True):
        proc = subprocess.run([self.tools["tmux"], "-u", "-S", str(self.root / "t"), "-f",
                               str(self.root / "tmux.conf"), *args],
                              env=self.env, capture_output=True, text=True)
        if check and proc.returncode != 0:
            raise HarnessFault(f"tmux {' '.join(args[:4])} failed: {proc.stderr.strip()}")
        return proc.stdout

    def git(self, cwd, *args, check=True):
        proc = subprocess.run([self.tools["git"], *args], cwd=cwd, env=self.env, capture_output=True, text=True)
        if check and proc.returncode != 0:
            raise HarnessFault(f"git {' '.join(args)} failed in {cwd}: {proc.stderr.strip()}")
        return proc

    def fuzz_name(self, where, taken, ok, canary=True):
        """A seeded name of one to four fragments, perhaps holding a canary
        command, distinct within `taken` as macOS compares names (case and
        Unicode normalization ignored), and accepted by `ok`."""
        rng = self.fuzz_rng
        while True:
            parts = [fragment(rng) for _ in range(rng.randint(1, 4))]
            cid = None
            if canary and rng.random() < 0.3:
                cid = str(len(self.canaries))
                parts.insert(rng.randrange(len(parts) + 1), rng.choice(CANARY_FORMS) % cid)
            name = "".join(parts)
            key = unicodedata.normalize("NFD", name).casefold()
            if key in taken or NAMESPACE_RE.search(name) or len(name.encode()) > 120 or not ok(name):
                continue
            taken.add(key)
            if cid is not None:
                self.canaries[cid] = (where, name)
            return name

    def branch_part_ok(self, k):
        """Whether git takes every branch built on r<k>-<part>."""
        def ok(part):
            return not REF_FORBIDDEN.search(part) and all(
                self.git(self.root, "check-ref-format", "--branch", f"r{k}-{part}{end}", check=False).returncode == 0
                for end in ("main", "b1", "b2", "b3"))
        return ok

    def make_repos(self):
        """repo<k> on branch r<k>-main with f0 to f2 committed (mutations also
        use f3 to f5), and plain directories. In fuzz mode every name past
        the fixed prefixes repo<k>- and r<k>- is fuzzed."""
        fuzz, taken, anything = self.args.fuzz, set(), (lambda name: True)
        self.file_names = [self.fuzz_name("file", taken, anything, canary=False) if fuzz else f"f{j}"
                           for j in range(6)]
        self.repo_paths, self.repo_names, self.branch_prefixes = [], [], []
        for k in range(self.args.repos):
            name = f"repo{k}-{self.fuzz_name('repository', taken, anything)}" if fuzz else f"repo{k}"
            prefix = f"r{k}-{self.fuzz_name('branch', taken, self.branch_part_ok(k))}" if fuzz else f"r{k}-"
            repo = self.repos_dir / name
            (repo / "sub").mkdir(parents=True)
            self.git(repo, "init", "-q", "-b", f"{prefix}main")
            self.git(repo, "config", "gc.auto", "0")
            self.git(repo, "config", "maintenance.auto", "false")
            for j in range(3):
                (repo / self.file_names[j]).write_text(f"{j}\n")
            (repo / "sub/keep").write_text("keep\n")
            self.git(repo, "add", "-A")
            self.git(repo, "commit", "-qm", "init")
            self.repo_paths.append(str(repo))
            self.repo_names.append(name)
            self.branch_prefixes.append(prefix)
        self.plain_dirs = []
        for j in range(6 if fuzz else 3):
            d = self.root / "plain" / (self.fuzz_name("directory", taken, anything) if fuzz else f"p{j}")
            d.mkdir()
            self.plain_dirs.append(str(d))

    def start_daemon(self):
        with open(self.root / "daemon.stdout", "wb") as out, open(self.root / "daemon.stderr", "wb") as err:
            self.daemon = daemon = subprocess.Popen([str(self.root / "bin/chevron"), "daemon", "serve"],
                                                    cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                                    stdout=out, stderr=err, start_new_session=True)
        self.save_record()
        reply = wait_for_daemon(daemon, self.sock)
        self.client = {"binary": self.version, "schema": reply["schema"]}
        if parse_reply(reply)[1].get("build") != self.build:
            raise HarnessFault(f"daemon reply {reply!r} is not build {self.build}")

    def start_shells(self):
        width, height = self.args.size
        zsh = self.tools["zsh"]
        # tmux expands -c as a format, so a fuzzed path there would run a canary itself.
        start = [str(self.root / "plain") if self.args.fuzz else self.repo_paths[i % self.args.repos]
                 for i in range(self.args.shells)]
        self.window, first = self.tmux("new-session", "-d", "-s", "stress", "-n", "wall", "-x", str(width),
                                       "-y", str(height), "-c", start[0], "-P", "-F",
                                       "#{window_id} #{pane_id}", "--", zsh, "-i").split()
        panes = [first]
        for i in range(1, self.args.shells):
            panes.append(self.tmux("split-window", "-d", "-t", self.window, "-c", start[i], "-P", "-F",
                                   "#{pane_id}", "--", zsh, "-i").strip())
            self.tmux("select-layout", "-t", self.window, "tiled")
        for i, pane in enumerate(panes):
            shell = Shell(i, pane, self.root / "journal" / f"{pane.lstrip('%')}.log",
                          random.Random(f"{self.seed}:{i}"))
            self.shells.append(shell)
            self.by_pane[pane] = shell
        deadline = time.monotonic() + 20
        while not all(s.ready for s in self.shells):
            self.pump(time.monotonic())
            dead = self.dead_panes()
            if dead:
                raise HarnessFault(f"shell panes exited during boot: {dead} "
                                   "(97: TMUX or Chevron directories are not the run's; 98: wrong chevron on PATH)")
            if time.monotonic() > deadline:
                raise HarnessFault("shells did not reach a prompt within 20 s")
            time.sleep(0.05)
        for s in self.shells:
            tmux_env, chevron = s.boot
            if not tmux_env.startswith(f"{self.root}/t,") or chevron != str(self.root / "bin/chevron") or not s.session:
                raise HarnessFault(f"shell s{s.idx} booted with TMUX={tmux_env} chevron={chevron} "
                                   f"session={s.session!r}")

    def self_check(self):
        """Re-verify the hook assumptions on the installed zsh."""
        for body, private, status in (("(exit 7)", False, 7), ("true", True, 0)):
            batch = [(s, self.new_action(s, body, "check", private=private)) for s in self.shells]
            self.send(batch)
            self.settle(EVENTUAL * 2)
            for s, act in batch:
                if act.e_status != status:
                    raise HarnessFault(f"hook self-check: {act.line!r} ended with {act.e_status}, expected {status}")

    def calibrate(self):
        """Check the Git oracle against the daemon on a quiet scratch repo."""
        repo = self.root / "calib"
        repo.mkdir()

        def g(*args, check=True):
            return self.git(repo, *args, check=check)

        def append(name, text):
            with open(repo / name, "a") as f:
                f.write(text + "\n")

        g("init", "-q", "-b", "rc-main")
        g("config", "gc.auto", "0")
        append("a", "a")
        append("b", "b")
        g("add", "-A")
        g("commit", "-qm", "init")
        steps = [
            ("clean", lambda: None),
            ("edit a tracked file", lambda: append("a", "x")),
            ("add an untracked file", lambda: append("u", "u")),
            ("stage everything", lambda: g("add", "-A")),
            ("edit a staged file", lambda: append("a", "y")),
            ("commit", lambda: g("commit", "-qm", "c1")),
            ("stash", lambda: g("stash", "-q")),
            ("commit the stashed file", lambda: (append("a", "z"), g("commit", "-qam", "c2"))),
            ("pop the stash into a conflict", lambda: g("stash", "pop", "-q", check=False)),
            ("reset", lambda: g("reset", "-q", "--hard")),
            ("add an untracked directory", lambda: ((repo / "d").mkdir(), append("d/x", "x"), append("d/y", "y"))),
            ("delete a tracked file", lambda: (repo / "b").unlink()),
            ("switch to a new branch", lambda: g("switch", "-q", "-c", "rc-b1")),
            ("drop the stash", lambda: g("stash", "drop", "-q")),
        ]
        for name, apply in steps:
            apply()
            probe = Probe(self, repo, None, self.oracle(repo), time.monotonic())
            while (result := probe.step(time.monotonic())) is None:
                time.sleep(0.005)
            if result is not True:
                scan = self.scan(repo)
                kind, fields = parse_reply(scan)
                detail = f"after '{name}': {result}; git says {probe.want}; scanner says {scan!r}"
                if kind == "OK" and fields.get("branch") == probe.want["branch"] and all(
                        fields.get(k) == str(probe.want[k]) for k in COUNTS):
                    # Git and Chevron's own scanner agree, so the oracle holds
                    # and the daemon is wrong.
                    raise Violation("git-truth", f"calibration {detail}", replies=probe.replies)
                raise HarnessFault(f"oracle calibration failed {detail}; replies {probe.replies}")

    # The load

    def new_action(self, shell, body, kind, private=False, repo=None, mutating=False, duration=0.0):
        shell.seq += 1
        tag = f"s{shell.idx}-{shell.seq:06d}"
        line = f"{' ' if private else ''}: {tag}; {body}"
        act = Action(shell.idx, shell.session, tag, line, kind, private, repo, mutating, duration)
        self.actions[tag] = act
        return act

    def plan(self, shell):
        """The next line for a shell. Draws the same random numbers whatever
        the freeze state, so a seed fixes each shell's plan."""
        rng, fuzz = shell.rng, self.args.fuzz
        empty = rng.random() < 0.03
        private = rng.random() < 0.05
        if fuzz:
            kind = rng.choices(("churn", "mutate", "hop", "text"), weights=(30, 35, 15, 20))[0]
        else:
            kind = rng.choices(("churn", "mutate", "hop"), weights=(45, 40, 15))[0]
        pick, j, b, code = rng.random(), rng.randrange(6), rng.randrange(4), rng.choice((0, 0, 0, 1, 2, 3, 7, 42, 127))
        target = rng.randrange(self.args.repos)
        nap = rng.choice((0.01, 0.02, 0.05, 0.1))
        if empty:
            return Action(shell.idx, shell.session, None, "", "empty", phase="E")
        repo = repo_index(shell.cwd, self.repo_paths)
        if kind == "mutate" and (repo is None or repo in self.freezer.frozen):
            kind, pick = "churn", 0.5
        if kind == "text":
            return self.new_action(shell, f": {sq(fuzz_text(rng))}", kind, private, repo)
        if kind == "churn":
            if pick < 0.45:
                return self.new_action(shell, f"(exit {code})", kind, private, repo)
            if pick < 0.70:
                return self.new_action(shell, "print -r -- sentinel", kind, private, repo)
            if pick < 0.98:
                return self.new_action(shell, f"sleep {nap}", kind, private, repo, duration=nap)
            return self.new_action(shell, "sleep 2.1", kind, private, repo, duration=2.1)
        if kind == "mutate":
            assert repo is not None  # a mutation outside a repo became churn above
            branch = self.branch_prefixes[repo] + ("main" if b == 0 else f"b{b}")
            f, br, opts = (sq(self.file_names[j]), sq(branch), "-- ") if fuzz else (f"f{j}", branch, "")
            body = [f"print -r -- {shell.idx}-{shell.seq} >> {f}", f"print -r -- x >> {f}", "git add -A",
                    f"git commit -qm s{shell.idx}", f"git switch -q -c {br}", f"git switch -q {br}",
                    "git stash -q", "git stash pop -q", f"rm -f {opts}{f}", "git reset -q --hard"][int(pick * 10)]
            return self.new_action(shell, body, kind, private, repo, mutating=True)
        if pick < 0.6:
            where = self.repo_paths[target]
        elif pick < 0.8:
            where = self.repo_paths[target] + "/sub"
        else:
            where = self.plain_dirs[j % len(self.plain_dirs)]
        return self.new_action(shell, f"cd {sq(where) if fuzz else where}", kind, private, repo)

    def typing(self, pane, line):
        """tmux commands that type `line` and Enter into a pane. The bytes go
        through a file and a paste buffer. Not send-keys, which tmux 3.8
        refuses while the only attached client is read-only, as the watch
        viewer is; not set-buffer, since a tmux command line holds at most
        16 KiB. paste-buffer -S passes control characters, which tmux
        otherwise shows as ^X, and -r keeps line feeds."""
        name = f"in{pane[1:]}"
        path = self.root / "typing" / name
        path.write_bytes(zle_keys(line) + b"\r")
        return [";", "load-buffer", "-b", name, str(path),
                ";", "paste-buffer", "-d", "-r", "-S", "-b", name, "-t", pane]

    def send(self, batch):
        args = []
        for shell, act in batch:
            shell.current = act
            args += self.typing(shell.pane, act.line)
        self.tmux(*args[1:])
        now, wall = time.monotonic(), time.time()
        for shell, act in batch:
            act.phase = "S" if act.line else "E"
            act.deadline = now + EVENTUAL
            self.typed += 1
            self.actions_log.write(json.dumps({"t": wall, "shell": shell.idx, "tag": act.tag, "line": act.line,
                                               "kind": act.kind}) + "\n")

    def pump(self, now):
        for shell in self.shells:
            for rec in shell.read():
                act = shell.feed(rec, now)
                if act is not None:
                    self.done += 1
                    self.done_times.append(now)
                    if act.kind == "churn" and act.duration == 0 and act.s_wall is not None \
                            and act.r_wall is not None:
                        # A builtin runs in about a millisecond, so preexec to
                        # the next prompt is Chevron's prompt latency.
                        self.slowest_prompt = max(self.slowest_prompt, act.r_wall - act.s_wall)
                    self.last = f"s{shell.idx} {repr(act.line[:200]) if act.line else '(Enter)'} -> {act.e_status}"
                    shell.next_at = now + shell.rng.uniform(0, 0.03)
            shell.check_deadline(now)

    def settle(self, timeout):
        deadline = time.monotonic() + timeout
        while any(s.current is not None for s in self.shells):
            now = time.monotonic()
            self.pump(now)
            if now > deadline:
                raise HarnessFault("shells did not settle")
            time.sleep(0.02)

    def load(self):
        self.phase = "load"
        self.load_end = time.monotonic() + self.args.duration
        next_tick = next_history = 0.0
        while True:
            now = time.monotonic()
            self.pump(now)
            loading = now < self.load_end
            if loading:
                due = [(s, self.plan(s)) for s in self.shells
                       if s.ready and s.current is None and now >= s.next_at]
                if due:
                    self.send(due)
            self.freezer.step(now, start_new=loading)
            if now >= next_tick:
                self.tick(now)
                next_tick = now + 1.0
            if now >= next_history:
                self.check_history(final=False)
                next_history = now + 5.0
            if not loading and self.freezer.repo is None and all(s.current is None for s in self.shells):
                self.check_panes()  # every shell is idle: check every title
                return
            time.sleep(0.02)

    def finish(self):
        self.phase = "drain"
        deadline = time.monotonic() + HISTORY_AGE
        while self.spool()[0] and time.monotonic() < deadline:
            self.tick(time.monotonic())
            time.sleep(0.5)
        self.check_history(final=True)
        db = self.root / "state/commands.db"
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=5)
        try:
            pending = con.execute("SELECT COUNT(*) FROM pending_command_ends").fetchone()[0]
        finally:
            con.close()
        if pending:
            raise Violation("history", f"{pending} command ends are still pending at the end")
        self.check_canaries()
        if self.inconclusive:
            raise HarnessFault(f"history presence is inconclusive: {self.inconclusive}")
        if self.freezer.converged == 0:
            raise HarnessFault("no repo stayed quiet long enough for a git-truth window")
        self.phase = "teardown"
        self.display(time.monotonic())
        self.teardown(checked=True)

    # Observation

    def oracle(self, repo):
        return parse_porcelain(self.git(repo, "--no-optional-locks", "status", "--porcelain=v2", "--branch",
                                        "--no-renames", "--show-stash").stdout)

    def prompt_status(self, path):
        try:
            return daemon_call(self.sock, {"op": "PROMPT", "client": self.client, "path": str(path), "wait_ms": 100, "after_cmd": False})
        except OSError as err:
            raise Violation("daemon", f"no PROMPT_STATUS reply within 5 s ({err})") from None

    def scan(self, repo):
        return scan_once(self.binary, self.env, repo, Path(repo) / ".git")

    def spool(self):
        d = self.root / "state/spool"
        if not d.exists():
            return [], []
        return sorted(d.glob("*.req")), sorted(d.glob("reserved-*.slot"))

    def history_rows(self):
        db = self.root / "state/commands.db"
        if not db.exists():
            return []
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=5)
        try:
            return con.execute("SELECT id, session_id, cwd, cmd, started_at, finished_at, exit_status "
                               "FROM commands").fetchall()
        finally:
            con.close()

    def check_history(self, final):
        rows = self.history_rows()
        texts = []
        for path in self.spool()[0]:
            with contextlib.suppress(FileNotFoundError):
                texts.append(path.read_text(errors="replace"))
        found, self.verified = history_findings(self.actions, rows, texts, time.time(), final)
        self.rows = len(rows)
        if not found:
            return
        if self.inconclusive and all(presence for _, _, presence in found):
            raise HarnessFault(f"history presence is inconclusive ({self.inconclusive}): {found[0][1]}")
        check, message, _ = next(f for f in found if not (self.inconclusive and f[2]))
        raise Violation(check, message, findings=[m for _, m, _ in found[:20]])

    def dead_panes(self):
        out = self.tmux("list-panes", "-s", "-t", "stress", "-F",
                        "#{pane_id} #{pane_dead} #{pane_dead_status} #{pane_dead_signal}", check=False)
        dead = []
        for line in out.splitlines():
            pane, flag, status, sig = (line.split(" ") + ["", "", ""])[:4]
            if flag == "1":
                dead.append(f"{pane} {death(status, sig)}")
        return dead

    def tick(self, now):
        daemon = self.daemon
        assert daemon is not None
        if daemon.poll() is not None:
            code = daemon.returncode
            how = f"was killed by signal {-code}" if code < 0 else f"exited with status {code}"
            raise Violation("daemon", f"the daemon {how}")
        start = time.monotonic()
        try:
            reply = daemon_call(self.sock, {"op": "VERSION"})
        except OSError as err:
            raise Violation("daemon", f"no reply to HELLO and VERSION within 5 s ({err})") from None
        self.hello_ms.append((time.monotonic() - start) * 1000)
        if parse_reply(reply)[1].get("build") != self.build:
            raise Violation("daemon", f"VERSION reply {reply!r} is not build {self.build}")
        try:
            pid = int((self.root / "rt/chevrond.pid").read_text().split()[0])
        except (OSError, ValueError, IndexError):
            pid = None
        if pid != daemon.pid:
            raise Violation("daemon", f"pid file names {pid}; the harness started {daemon.pid}")
        self.check_panes()
        self.check_canaries()
        reqs, _ = self.spool()
        self.spool_now = len(reqs)
        self.spool_max = max(self.spool_max, len(reqs))
        if len(reqs) >= SPOOL_LIMIT and not self.inconclusive:
            self.inconclusive = f"the spool held {len(reqs)} events"
        self.samples_log.write(json.dumps({"t": time.time(), "spool": len(reqs), "hello_ms": self.hello_ms[-1],
                                           "typed": self.typed, "done": self.done}) + "\n")
        self.display(now)

    def check_canaries(self):
        """A canary file in HOME means a command embedded in a name ran."""
        for path in sorted((self.root / "home").glob("canary-*")):
            where, name = self.canaries.get(path.name[len("canary-"):], ("unknown", "?"))
            raise Violation("injection", f"{path.name} appeared: the {where} name {name!r} ran a command")

    def check_panes(self):
        """Every pane is alive, and each idle shell's title describes its own
        directory. The driver types nothing between its last journal read and
        this call, so a shell it sees idle is waiting at its prompt."""
        out = self.tmux("list-panes", "-s", "-t", "stress", "-F",
                        "#{pane_id}\t#{pane_dead}\t#{pane_dead_status}\t#{pane_dead_signal}\t#{@dir_title}")
        for line in out.split("\n"):  # not splitlines: a title can hold U+2028
            if not line:
                continue
            pane, dead, status, sig, title = (line.split("\t") + ["", "", "", ""])[:5]
            if dead == "1":
                raise Violation("shells", f"pane {pane}: the shell {death(status, sig)}")
            shell = self.by_pane.get(pane)
            if shell is not None and shell.ready and shell.current is None:
                k = repo_index(shell.cwd, self.repo_paths)
                repo = None if k is None else (k, self.repo_names[k], self.branch_prefixes[k])
                problem = title_problem(title, shell.cwd, repo)
                if problem:
                    raise Violation("identity", f"pane {pane} (shell s{shell.idx} in {shell.cwd}): {problem}")

    def display(self, now):
        hello = sorted(self.hello_ms)

        def pct(p):
            return f"{hello[max(0, int(len(hello) * p) - 1)]:.1f}" if hello else "-"

        rate = sum(1 for t in self.done_times if now - t < 10) / 10
        elapsed = now - self.started
        f = self.freezer
        lines = [
            f"chevron-stress  run {self.run_id}{'  fuzz' if self.args.fuzz else ''}   {self.phase}   "
            f"{elapsed:.0f} s elapsed, "
            f"{self.args.duration} s of load",
            f"binary   {self.binary}  {self.version} ({self.build}, sha256 {self.digest[:12]})   "
            f"daemon pid {self.daemon.pid if self.daemon else '-'}",
            f"root     {self.root}",
            "watch    python3 scripts/stress.py watch   (q leaves the viewer)",
            "",
            f"shells   {sum(s.ready for s in self.shells)} ready   typed {self.typed}   done {self.done}   "
            f"rate {rate:.0f}/s   slowest prompt {self.slowest_prompt * 1000:.0f} ms",
            f"history  rows {self.rows}   verified {self.verified}   spool now {self.spool_now}, "
            f"max {self.spool_max}",
            f"git      {self.args.repos} repos   windows {f.converged} converged, {f.discarded} discarded   "
            f"slowest {f.slowest * 1000:.0f} ms" + (f"   frozen repo{f.repo}" if f.repo is not None else ""),
            f"daemon   hello p50 {pct(0.5)} ms   p99 {pct(0.99)} ms   max {pct(1.0)} ms",
            f"last     {self.last[:150]}",
        ]
        if sys.stdout.isatty():
            sys.stdout.write("\x1b[H\x1b[2J" + "\n".join(lines) + "\n")
            sys.stdout.flush()
        elif now - self.last_summary >= 10:
            self.last_summary = now
            print(f"[{elapsed:5.0f}s] {self.phase}: typed {self.typed} done {self.done} rows {self.rows} "
                  f"verified {self.verified} spool {self.spool_now} windows {f.converged}/{f.discarded}", flush=True)

    # Endings

    def census(self):
        mine = {os.getpid(), self.guard.pid if self.guard else None}
        marker = f"CHEVRON_STRESS_RUN={self.run_id}"
        return [f"{pid} {text[:240]}" for pid, text in processes()
                if pid not in mine and (str(self.root) in text or marker in text)]

    def teardown(self, checked):
        if self.torn_down:
            return
        problems, left = [], []
        if self.window:
            for s in self.shells:
                self.tmux(*self.typing(s.pane, "exit 0")[1:], check=False)
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                out = self.tmux("list-panes", "-s", "-t", "stress", "-F", "#{pane_dead} #{pane_dead_status}",
                                check=False)
                if all(line.startswith("1 ") for line in out.splitlines()):
                    if checked:
                        problems += [f"a shell exited with {line.split()[1]}" for line in out.splitlines()
                                     if line != "1 0"]
                    break
                time.sleep(0.1)
            else:
                problems.append("shells did not exit within 5 s")
            self.tmux("kill-server", check=False)
        if self.daemon is not None and self.daemon.poll() is None:
            stop = self.chevron("daemon", "stop")
            try:
                code = self.daemon.wait(timeout=35)
            except subprocess.TimeoutExpired:
                self.daemon.kill()
                code = self.daemon.wait()
                problems.append("the daemon did not stop within 35 s")
            if stop.returncode != 0:
                problems.append(f"chevron daemon stop exited {stop.returncode}: {stop.stderr.strip()}")
            if code != 0:
                problems.append(f"the daemon exited with {code}")
            for name in ("chevrond.sock", "chevrond.pid"):
                if (self.root / "rt" / name).exists():
                    problems.append(f"{name} was left behind")
        if checked:
            deadline = time.monotonic() + 5
            while (left := self.census()) and time.monotonic() < deadline:
                time.sleep(0.25)
            if left:
                problems.append(f"{len(left)} processes outlived the run")
        self.torn_down = True
        self.save_record()
        if checked and problems:
            raise Violation("teardown", "; ".join(problems), processes=left)

    def collect(self, failure):
        """Write the evidence bundle before anything is torn down."""
        out = Path(self.args.artifacts).resolve() / self.run_id
        out.mkdir(parents=True, exist_ok=True)

        def attempt(name, fn):
            try:
                fn()
            except Exception as err:  # evidence is best effort; keep the rest
                (out / f"{name}.error.txt").write_text(f"{type(err).__name__}: {err}\n")

        reproduce = (f"python3 scripts/stress.py run --seed {self.seed} --shells {self.args.shells} "
                     f"--repos {self.args.repos} --duration {self.args.duration} --chevron {self.args.chevron}"
                     + (" --fuzz" if self.args.fuzz else ""))
        evidence = getattr(failure, "evidence", {})
        (out / "FAILURE.txt").write_text(
            f"check     {getattr(failure, 'check', 'harness')}\nmessage   {getattr(failure, 'message', failure)}\n"
            f"time      {time.strftime('%Y-%m-%d %H:%M:%S')}   {time.monotonic() - self.started:.1f} s into the run\n"
            f"binary    {self.binary}   build {getattr(self, 'build', '?')}   sha256 {self.digest}\n"
            f"reproduce {reproduce}\n\nevidence\n{json.dumps(evidence, indent=2, default=str)}\n")
        for name in ("run.json", "actions.jsonl", "samples.jsonl", "daemon.stderr", "daemon.stdout"):
            attempt(name, lambda name=name: shutil.copy2(self.root / name, out / name))
        attempt("journal", lambda: shutil.copytree(self.root / "journal", out / "journal", dirs_exist_ok=True))

        def panes():
            (out / "panes").mkdir(exist_ok=True)
            for s in self.shells:
                pid = s.pane.lstrip("%")
                (out / "panes" / f"{pid}.txt").write_text(self.tmux("capture-pane", "-p", "-J", "-S", "-",
                                                                    "-t", s.pane, check=False))
                (out / "panes" / f"{pid}.ansi").write_text(self.tmux("capture-pane", "-p", "-e", "-J", "-S", "-",
                                                                     "-t", s.pane, check=False))
            (out / "panes" / "list.txt").write_text(self.tmux(
                "list-panes", "-s", "-t", "stress", "-F",
                "#{pane_id} #{pane_width}x#{pane_height} dead=#{pane_dead} status=#{pane_dead_status} "
                "title=#{@dir_title}", check=False))

        attempt("panes", panes)

        def history():
            src = sqlite3.connect(f"file:{self.root / 'state/commands.db'}?mode=ro", uri=True, timeout=5)
            dst = sqlite3.connect(out / "commands.db")
            src.backup(dst)
            rows = dst.execute("SELECT * FROM pending_command_ends").fetchall()
            (out / "pending_command_ends.txt").write_text("\n".join(map(repr, rows)) + "\n")
            dst.close()
            src.close()

        attempt("history", history)
        attempt("spool", lambda: shutil.copytree(self.root / "state/spool", out / "spool", dirs_exist_ok=True)
                if (self.root / "state/spool").exists() else None)

        def daemon(pid):
            if sys.platform == "darwin":
                threads = subprocess.run(["ps", "-M", "-p", pid], capture_output=True, text=True).stdout
            else:
                threads = subprocess.run(["ps", "-L", "-p", pid], capture_output=True, text=True).stdout
            (out / "daemon.threads.txt").write_text(threads)
            (out / "daemon.fds.txt").write_text(
                subprocess.run(["lsof", "-p", pid], capture_output=True, text=True).stdout)
            if getattr(failure, "check", "") in ("daemon", "shells") and shutil.which("sample"):
                subprocess.run(["sample", pid, "2", "-file", str(out / "daemon.sample.txt")],
                               capture_output=True, timeout=30)

        if self.daemon is not None and self.daemon.poll() is None:
            pid = str(self.daemon.pid)
            attempt("daemon", lambda: daemon(pid))
        attempt("init", lambda: (out / "init.zsh").write_text(self.chevron("init", "zsh").stdout))
        return out, reproduce

    def hold(self):
        self.tmux("unbind-key", "-n", "q", check=False)
        env_sh = self.root / "env.sh"
        env_sh.write_text("".join(f"export {k}={shlex.quote(v)}\n" for k, v in self.env.items()))
        print(f"\nHolding the run for inspection.\n"
              f"  attach:  env -u TMUX -u TMUX_PANE {self.tools['tmux']} -S {self.root}/t attach -t stress\n"
              f"  Chevron against the isolated daemon:  . {env_sh}\n"
              "Press Enter to tear down.", flush=True)
        with contextlib.suppress(EOFError):
            input()

    def close(self):
        """Idempotent final cleanup on every exit path."""
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(sig, signal.SIG_IGN)
        with contextlib.suppress(Exception):
            self.teardown(checked=False)
        if not self.args.keep:
            shutil.rmtree(self.root, ignore_errors=True)


class Probe:
    """Polls PROMPT_STATUS for a quiet repo until the daemon agrees with Git.

    Only a scan that began after the repo went quiet can be held to Git. The
    daemon answers OK only while its cached scan began less than its TTL ago
    (src/daemon/state.rs), so an OK to a request sent a TTL after the repo
    went quiet comes from such a scan, and the cache only ever takes newer
    scans. From the first fresh OK on, every answer must match Git. Every
    non-fresh answer queues a scan, so the probe polls fast until then.
    """

    def __init__(self, daemon, path, repo, want, quiet_at):
        self.daemon, self.path, self.repo, self.want = daemon, Path(path), repo, want
        self.quiet_at = quiet_at
        self.next_at = quiet_at + DAEMON_TTL
        self.agreed = 0
        self.replies = []

    def step(self, now):
        """None while waiting, True once converged, otherwise why it failed."""
        if now < self.next_at:
            return None
        reply = self.daemon.prompt_status(self.path)
        self.replies = (self.replies + [f"+{now - self.quiet_at:.3f}s {reply}"])[-12:]
        kind, fields = parse_reply(reply)
        if kind in ("OK", "RECENT", "STALE", "BRANCH"):
            foreign = title_foreign(self.repo, fields.get("branch", "")) if self.repo is not None else set()
            if nfc(fields.get("repo_name")) != nfc(self.path.name) or foreign:
                raise Violation("identity", f"PROMPT_STATUS for {self.path.name} answered {reply!r}",
                                replies=self.replies)
        if kind in ("OK", "RECENT", "STALE"):
            same = nfc(fields.get("branch")) == nfc(self.want["branch"]) and all(
                int(fields[k]) == self.want[k] for k in COUNTS)
            if self.agreed and not same:
                return f"the daemon changed its answer after agreeing with git: {reply}"
            if kind == "OK" and not same:
                return f"a fresh OK differs from git: {reply}"
            if same and (self.agreed or kind == "OK"):
                self.agreed += 1
        if self.agreed >= 3:
            return True
        if now - self.quiet_at > EVENTUAL:
            return f"no fresh answer agreed with git within {EVENTUAL:.0f} s"
        self.next_at = now + (PROBE_GAP if self.agreed else FAST_GAP)
        return None


class Freezer:
    """Holds one repo at a time still and checks the daemon against Git."""

    def __init__(self, run):
        self.run = run
        self.repo = self.probe = None
        self.count = self.converged = self.discarded = 0
        self.next_start = time.monotonic() + FREEZE_GAP
        self.slowest = 0.0

    @property
    def frozen(self):
        return set() if self.repo is None else {self.repo}

    def step(self, now, start_new):
        run = self.run
        if self.repo is None:
            if start_new and now >= self.next_start:
                self.repo = self.count % run.args.repos
                self.count += 1
            return
        if self.probe is None:
            # Frozen: no new mutation starts here. Quiet once those in flight end.
            if any(s.current is not None and s.current.mutating and s.current.repo == self.repo
                   for s in run.shells):
                return
            path = Path(run.repo_paths[self.repo])
            self.probe = Probe(run, path, self.repo, run.oracle(path), now)
            return
        result = self.probe.step(now)
        if result is None:
            return
        probe, self.repo, self.probe, self.next_start = self.probe, None, None, now + FREEZE_GAP
        if run.oracle(probe.path) != probe.want:
            self.discarded += 1
        elif result is True:
            self.converged += 1
            self.slowest = max(self.slowest, now - probe.quiet_at)
        else:
            raise Violation("git-truth", f"{probe.path.name}: {result}", oracle=probe.want, replies=probe.replies,
                            scanner=run.scan(probe.path))


def cmd_run(args):
    def interrupt(signum, frame):
        raise Interrupted(signal.Signals(signum).name)

    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupt)
    hold = args.hold if args.hold is not None else sys.stdin.isatty()
    try:
        run = Run(args)
    except HarnessFault as fault:
        print(f"HARNESS FAULT  {fault}", flush=True)
        return 2
    try:
        run.setup()
        run.start_daemon()
        run.start_shells()
        run.self_check()
        run.calibrate()
        run.load()
        run.finish()
        print(f"PASS  {run.typed} lines typed, {run.verified} history rows verified, "
              f"{run.freezer.converged} git-truth windows converged ({run.freezer.discarded} discarded)")
        return 0
    except Violation as failure:
        run.phase = "failed"
        bundle, reproduce = run.collect(failure)
        print(f"\nFAIL  {failure.check}: {failure.message}\n  evidence:  {bundle}\n  reproduce: {reproduce}",
              flush=True)
        if hold and not run.torn_down:
            run.hold()
        return 1
    except HarnessFault as fault:
        print(f"\nHARNESS FAULT  {fault}", flush=True)
        bundle, _ = run.collect(fault)
        print(f"  evidence:  {bundle}", flush=True)
        return 2
    except Interrupted as stop:
        print(f"\nstopped by {stop}", flush=True)
        return 2
    finally:
        run.close()


def cmd_guard(root):
    """Tear down a run whose driver died. Blocks until the driver's lock frees."""
    root = Path(root)
    try:
        fd = os.open(root / "driver.lock", os.O_RDWR)
    except OSError:
        return 0
    fcntl.flock(fd, fcntl.LOCK_EX)
    rec = load_record(root)
    if rec is not None and not rec.get("torn_down"):
        teardown_record(root, rec)
        rec["torn_down"] = "guard"
        with contextlib.suppress(OSError):
            (root / "run.json").write_text(json.dumps(rec, indent=2))
    return 0


def run_roots():
    roots = {os.path.realpath(p) for p in glob.glob("/tmp/chevron-stress-*") + glob.glob("/private/tmp/chevron-stress-*")}
    return sorted((Path(r) for r in roots if (Path(r) / "run.json").exists()),
                  key=lambda r: (load_record(r) or {}).get("created", 0), reverse=True)


def is_live(root):
    try:
        fd = os.open(root / "driver.lock", os.O_RDWR)
    except OSError:
        return False
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return True
    finally:
        os.close(fd)
    return False


def cmd_cleanup(args):
    roots = [Path(os.path.realpath(p)) for p in args.dirs] if args.dirs else run_roots()
    for root in roots:
        rec = load_record(root)
        if rec is None:
            print(f"{root}: no run.json, skipped")
        elif is_live(root):
            print(f"{root}: driver still running, skipped")
        else:
            teardown_record(root, rec)
            shutil.rmtree(root, ignore_errors=True)
            print(f"{root}: torn down and removed")
    return 0


def cmd_watch(args):
    for root in run_roots():
        rec = load_record(root)
        if rec is not None and is_live(root):
            env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
            os.execve(rec["tmux"], [rec["tmux"], "-u", "-S", str(root / "t"), "attach", "-r", "-t", "stress"], env)
    print("no live run found", file=sys.stderr)
    return 2


# Differential Git workload. These names are also the complete replay language.
GIT_STEPS = tuple(f"{tree}/{op}" for tree in ("main", "linked")
                  for op in ("edit", "create", "stage", "rename", "intent", "commit",
                             "switch", "upstream", "stash", "delete"))
GIT_STEPS += ("concurrent", "restart")
REF_STEPS = tuple(f"{tree}/{op}" for tree in ("refs", "refs-linked")
                  for op in ("rewrite-head", "rewrite-upstream"))
METADATA_STEPS = ("included-mode", "local-mode", "default-ignore", "explicit-ignore") + REF_STEPS
SUITES = {"git": GIT_STEPS, "metadata": METADATA_STEPS, "all": GIT_STEPS + METADATA_STEPS}


def git_plan(seed, suite, steps):
    rng = random.Random(seed)
    plan = []
    while len(plan) < steps:
        batch = list(SUITES[suite])
        rng.shuffle(batch)
        plan.extend(batch)
    return plan[:steps]


def read_trace(path):
    doc = json.loads(Path(path).read_text())
    if not isinstance(doc, dict) or doc.get("format") != "chevron-git-v1":
        raise HarnessFault("expected a chevron-git-v1 replay")
    steps = doc.get("steps")
    if not isinstance(steps, list) or not steps or any(s not in SUITES["all"] for s in steps):
        raise HarnessFault("expected a nonempty list of known Git steps")
    return steps


def reduce_trace(steps, reproduces, budget=24):
    """Drop chunks of the prefix, always retaining the operation under test."""
    width = len(steps) - 1
    while width and budget:
        start = 0
        while start + width < len(steps) and budget:
            candidate = steps[:start] + steps[start + width:]
            budget -= 1
            if reproduces(candidate):
                steps = candidate
            else:
                start += width
        width //= 2
    return steps


def differences(want, reply, first=False):
    kind, fields = parse_reply(reply)
    if first and kind == "PENDING":
        return []
    if first and kind == "BRANCH":
        return [] if fields.get("branch") == want["branch"] else ["branch"]
    if kind != "OK" and not (first and kind in ("RECENT", "STALE")):
        return ["response"]
    return [key for key in ("branch", *COUNTS) if fields.get(key) != str(want[key])]


class GitTrial:
    """One fresh, replayable sequence. No state survives into a reduction trial."""

    def __init__(self, root, binary):
        self.root = root
        self.binary = binary
        self.sock = root / "rt/chevrond.sock"
        for folder in ("rt", "state", "home", "config/git", "cache"):
            (root / folder).mkdir(mode=0o700, parents=True)
        self.env = {
            "PATH": os.environ["PATH"], "HOME": str(root / "home"), "LC_ALL": "C",
            "XDG_CONFIG_HOME": str(root / "config"), "XDG_CACHE_HOME": str(root / "cache"),
            "CHEVRON_SOCKET_DIR": str(root / "rt"), "CHEVRON_STATE_DIR": str(root / "state"),
            "CHEVRON_HISTORY": "0", "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "stress", "GIT_COMMITTER_NAME": "stress",
            "GIT_AUTHOR_EMAIL": "stress@example.invalid", "GIT_COMMITTER_EMAIL": "stress@example.invalid",
        }
        self.git_dirs = {}

    def git(self, repo, *args):
        result = subprocess.run(["git", *args], cwd=repo, env=self.env, text=True,
                                capture_output=True, timeout=EVENTUAL, check=False)
        if result.returncode:
            raise HarnessFault(f"git {shlex.join(args)}: {result.stderr.strip()}")
        return result.stdout

    def init(self, name):
        repo = self.root / name
        repo.mkdir()
        self.git(repo, "init", "-q", "-b", "main")
        self.git(repo, "config", "gc.auto", "0")
        for path in ("data", "name"):
            (repo / path).write_text("base\n")
        self.git(repo, "add", "-A")
        self.git(repo, "commit", "-qm", "base")
        return repo

    def setup(self, steps):
        if any(s in GIT_STEPS for s in steps):
            repo = self.init("main")
            self.git(repo, "branch", "base")
            self.git(repo, "worktree", "add", "-qb", "linked", str(self.root / "linked"))
            for tree in (repo, self.root / "linked"):
                self.git(tree, "branch", "--set-upstream-to=base")
        if any(s in REF_STEPS for s in steps):
            repo = self.init("refs")
            self.git(repo, "branch", "base")
            self.git(repo, "commit", "--allow-empty", "-qm", "ahead")
            linked = self.root / "refs-linked"
            self.git(repo, "worktree", "add", "-qb", "linked", str(linked))
            for tree in (repo, linked):
                self.git(tree, "branch", "--set-upstream-to=base")
            self.targets = [self.git(repo, "rev-parse", ref) for ref in ("base", "HEAD")]
        # Separate controls so no other mutation rewrites the index or the
        # config between warming the daemon and the first prompt.
        for name in METADATA_STEPS:
            if name not in steps or name in REF_STEPS:
                continue
            repo = self.init(name)
            if name.endswith("-mode"):
                self.git(repo, "config", "core.filemode", "false")
                if name == "included-mode":
                    config = self.root / "included"
                    config.write_text("[core]\nfilemode = false\n")
                    self.git(repo, "config", "include.path", str(config))
                (repo / "data").chmod(0o755)
            else:
                (repo / "sample").write_text("untracked\n")
                if name == "explicit-ignore":
                    self.git(repo, "config", "core.excludesFile", str(self.root / "rules"))
        (self.root / "config/git/ignore").write_text("# empty\n")
        (self.root / "rules").write_text("# empty\n")

    def mutate(self, repo, op, index):
        if op == "edit":
            with (repo / "data").open("a") as out:
                out.write("edit\n")
        elif op == "create":
            (repo / "extra").write_text("new\n")
        elif op == "delete":
            (repo / "data").unlink(missing_ok=True)
        elif op == "stage":
            self.git(repo, "add", "-A")
        elif op == "rename":
            old, new = ("name", "other") if (repo / "name").exists() else ("other", "name")
            self.git(repo, "mv", old, new)
        elif op == "intent":
            file = f"intent-{index}"
            (repo / file).touch()
            self.git(repo, "add", "-N", file)
        elif op == "commit":
            self.git(repo, "add", "-A")
            self.git(repo, "commit", "-qm", "next", "--allow-empty")
        elif op == "switch":
            self.git(repo, "switch", "-qc", f"topic-{index}")
            self.git(repo, "branch", "--set-upstream-to=base")
        elif op == "upstream":
            self.git(repo, "branch", "-f", "base", "HEAD")
        elif op == "stash":
            # git stash cannot save an intent-to-add entry without staging it.
            self.git(repo, "add", "-A")
            self.git(repo, "stash", "push", "-q")
        elif op in ("rewrite-head", "rewrite-upstream"):
            name = "linked" if repo.name == "refs-linked" else "main"
            ref = "base" if op == "rewrite-upstream" else name
            path = self.root / "refs/.git/refs/heads" / ref
            # A direct write leaves the inode and parent mtime unchanged.
            path.write_text(self.targets[1 - self.targets.index(path.read_text())])
        elif op == "included-mode":
            path = self.root / "included"
            value = "true" if "false" in path.read_text() else "false"
            path.write_text(f"[core]\nfilemode = {value}\n")
        elif op == "local-mode":
            old = self.git(repo, "config", "core.filemode").strip()
            self.git(repo, "config", "core.filemode", "false" if old == "true" else "true")
        elif op in ("default-ignore", "explicit-ignore"):
            path = self.root / ("config/git/ignore" if op == "default-ignore" else "rules")
            path.write_text("# empty\n" if "sample" in path.read_text() else "sample\n")
        else:
            raise HarnessFault(f"unknown operation {op}")

    def prompt(self, repo, wait, after):
        return daemon_call(self.sock, {"op": "PROMPT", "client": self.client, "path": str(repo), "wait_ms": wait, "after_cmd": bool(after)})

    def fresh(self, repo):
        deadline = time.monotonic() + EVENTUAL
        while True:
            reply = self.prompt(repo, 1000, True)
            if parse_reply(reply)[0] not in ("BRANCH", "PENDING") or time.monotonic() >= deadline:
                return reply
            time.sleep(FAST_GAP)

    def porcelain(self, repo):
        return self.git(repo, "--no-optional-locks", "status", "--porcelain=v2",
                        "--branch", "--no-renames", "--show-stash")

    def observe(self, step, index):
        if step in ("concurrent", "restart"):
            trees = ("main", "linked")
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                if step == "concurrent":
                    # Join both writers before sampling Git. Otherwise a valid
                    # answer from before an edit could look stale.
                    list(pool.map(lambda t: self.mutate(self.root / t, "edit", index), trees))
                results = list(pool.map(lambda t: self.check(step, index, t, None), trees))
                return next((failure for failure in results if failure), None)
        tree, _, op = step.partition("/")
        return self.check(step, index, tree, op or step)

    def check(self, step, index, tree, op):
        repo = self.root / tree
        if repo not in self.git_dirs:
            self.git_dirs[repo] = self.git(repo, "rev-parse", "--absolute-git-dir").strip()
        metadata = step in METADATA_STEPS
        warm = None
        if metadata:
            before = self.porcelain(repo)
            want = parse_porcelain(before)
            warm = self.fresh(repo)
            fields = differences(want, warm)
            if fields:
                return {"step": step, "source": "warm", "fields": fields, "warm": warm,
                        "expected": want, "porcelain": before}
        if op:
            self.mutate(repo, op, index)
        # Do not run even a read-only Git command in this time-sensitive gap.
        start = time.monotonic()
        first = self.prompt(repo, 300, not metadata)
        elapsed = time.monotonic() - start
        porcelain = self.porcelain(repo)
        want = parse_porcelain(porcelain)
        scan = scan_once(self.binary, self.env, repo, self.git_dirs[repo])
        fresh = self.fresh(repo)
        for source, reply in (("scan", scan), ("first", first), ("refresh", fresh)):
            fields = differences(want, reply, first=source == "first")
            if fields:
                return {"step": step, "tree": tree, "source": source, "fields": fields, "expected": want,
                        "porcelain": porcelain, "warm": warm, "first": first, "scan": scan,
                        "refresh": fresh, "first_ms": round(1000 * elapsed, 3)}
        return None


def git_trial(binary, steps):
    failures = {}
    with tempfile.TemporaryDirectory(prefix="ch-diff-", dir="/tmp") as tmp:
        trial = GitTrial(Path(tmp).resolve(), binary)
        trial.setup(steps)

        @contextlib.contextmanager
        def serving():
            with (trial.root / "daemon.log").open("w+") as log:
                daemon = subprocess.Popen([binary, "daemon", "serve"], cwd=trial.root, env=trial.env,
                                          stdin=subprocess.DEVNULL, stdout=log, stderr=log)
                try:
                    version = wait_for_daemon(daemon, trial.sock)
                    trial.client = {"binary": version["binary"], "schema": version["schema"]}
                    yield
                finally:
                    if daemon.poll() is None:
                        daemon.terminate()
                        try:
                            daemon.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            daemon.kill()
                            daemon.wait()
                            raise HarnessFault("private daemon failed to stop")
                    if daemon.returncode:
                        log.seek(0)
                        raise HarnessFault(f"private daemon exited {daemon.returncode}: {log.read()[-500:]}")

        with contextlib.ExitStack() as stack:
            stack.enter_context(serving())
            for index, step in enumerate(steps):
                if step == "restart":
                    stack.close()
                    stack.enter_context(serving())
                failure = trial.observe(step, index)
                if failure:
                    failures[index] = failure
    return failures


def git_signature(failure):
    return failure["step"], failure["source"], tuple(failure["fields"]), failure.get("tree")


def reduce_failure(binary, prefix, failure):
    key = git_signature(failure)
    witness = failure

    def reproduces(candidate):
        nonlocal witness
        last = git_trial(binary, candidate).get(len(candidate) - 1)
        if not last or git_signature(last) != key:
            return False
        witness = last
        return True

    reduced = reduce_trace(prefix, reproduces)
    return reduced, witness


def cmd_git_diff(args):
    try:
        binary = Path(args.chevron).resolve()
        if args.replay is not None:
            seed = None
            steps = read_trace(args.replay)
            label = f"replay={args.replay}"
        else:
            seed = args.seed if args.seed is not None else random.randrange(1 << 31)
            steps = git_plan(seed, args.suite, args.steps)
            label = f"seed={seed} suite={args.suite}"
        version = subprocess.check_output([binary, "--version"], text=True, timeout=5).strip()
        git = subprocess.check_output(["git", "--version"], text=True, timeout=5).strip()
        print(f"{version}, {git}, {label} steps={len(steps)}", flush=True)
        failures = git_trial(binary, steps)
        if not failures:
            print(f"PASS  {len(steps)} Git transitions")
            return 0
        root = Path(args.artifacts)
        root.mkdir(parents=True, exist_ok=True)
        bundle = Path(tempfile.mkdtemp(prefix="git-diff-", dir=root))
        seen = set()
        for index, failure in failures.items():
            key = git_signature(failure)
            if key in seen:
                continue
            seen.add(key)
            prefix = steps[:index + 1]
            print(f"FAIL  step {index + 1} {key[0]} {key[1]} differs on {', '.join(key[2])}", flush=True)
            evidence = {"format": "chevron-git-v1", "git": git, "chevron": version,
                        "seed": seed, "steps": prefix, "failure": failure}
            path = bundle / f"step-{index + 1}.json"
            path.write_text(json.dumps(evidence, indent=2) + "\n")

            if args.replay is None:
                reduced, witness = reduce_failure(binary, prefix, failure)
                if len(reduced) < len(prefix):
                    evidence["steps"] = reduced
                    evidence["failure"] = witness
                    path = bundle / f"step-{index + 1}-reduced.json"
                    path.write_text(json.dumps(evidence, indent=2) + "\n")
            print(f"  replay (steps={len(evidence['steps'])}): " +
                  shlex.join([sys.executable, sys.argv[0], "git-diff",
                              "--chevron", str(binary), "--replay", str(path)]), flush=True)
        print(f"{len(failures)} failing transitions, {len(seen)} distinct failures in {bundle}")
        return 1
    except (HarnessFault, OSError, ValueError, subprocess.SubprocessError) as fault:
        print(f"HARNESS FAULT  {fault}", file=sys.stderr)
        return 2


class SelfTest(unittest.TestCase):
    def act(self, tag, line, **kw):
        return Action(0, "S1", tag, line, "churn", **kw)

    def test_git_plan(self):
        steps = git_plan(42, "all", 50)
        self.assertEqual(steps, git_plan(42, "all", 50))
        self.assertEqual(len(steps), 50)
        self.assertCountEqual(steps[:len(SUITES["all"])], SUITES["all"])
        self.assertNotEqual(steps, git_plan(43, "all", 50))
        self.assertTrue(set(git_plan(42, "git", 50)).isdisjoint(METADATA_STEPS))

    def test_git_trace_is_data(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "replay.json"
            steps = ["linked/intent", "main/switch", "included-mode"]
            doc = {"format": "chevron-git-v1", "steps": steps, "seed": 0, "chevron": "/ignored"}
            path.write_text(json.dumps(doc))
            self.assertEqual(read_trace(path), steps)
            for invalid in ([], "main/edit", ["../edit"], ["git status"], [{"command": "exit"}]):
                path.write_text(json.dumps(dict(doc, steps=invalid)))
                with self.assertRaises(HarnessFault):
                    read_trace(path)

    def test_git_diff_distinguishes_no_counts_from_clean(self):
        want = parse_porcelain("# branch.head main\n? new\n")
        clean = "branch=main " + " ".join(f"{k}=0" for k in COUNTS)
        for kind in ("OK", "RECENT", "STALE"):
            self.assertEqual(differences(want, f"{kind} {clean}", first=True), ["untracked"])
        for reply in ("PENDING", f"BRANCH {clean}"):
            self.assertEqual(differences(want, reply, first=True), [])
            self.assertEqual(differences(want, reply), ["response"])
        self.assertEqual(differences(want, "BRANCH branch=other", first=True), ["branch"])
        self.assertEqual(differences(want, "OK " + clean.replace("untracked=0", "untracked=1")), [])
        self.assertEqual(differences(want, "NONE", first=True), ["response"])

    def test_git_reduction(self):
        trace = ["noise", "edit", "noise", "stage", "noise", "failure"]
        trials = []

        def reproduces(candidate):
            self.assertEqual(candidate[-1], "failure")
            trials.append(candidate)
            return "edit" in candidate and "stage" in candidate

        self.assertEqual(reduce_trace(trace, reproduces), ["edit", "stage", "failure"])
        self.assertEqual(reduce_trace(trace, lambda _: True), ["failure"])
        trials.clear()
        self.assertEqual(reduce_trace(trace, reproduces, budget=1), trace)
        self.assertEqual(len(trials), 1)

    def test_percent_round_trip(self):
        text = "a b%c\tdé/x"
        self.assertEqual(pct_decode(pct_encode(text)), text)
        self.assertEqual(pct_encode("/tmp/x-1"), "/tmp/x-1")

    def test_parse_reply(self):
        kind, f = parse_reply("OK repo_name=a%20b branch=r1-main staged=1 stashed=0")
        self.assertEqual((kind, f["repo_name"], f["staged"]), ("OK", "a b", "1"))
        self.assertEqual(parse_reply({"op": "GIT", "state": "fresh", "staged": 2})[1]["staged"], "2")
        self.assertEqual(parse_reply({"op": "GIT", "state": "branch"})[0], "BRANCH")
        self.assertEqual(parse_reply({"op": "ERR", "code": "unavailable"}), ("PENDING", {}))
        self.assertEqual(parse_reply({"op": "ERR", "code": "malformed"})[0], "ERR")
        self.assertEqual(parse_reply("PENDING"), ("PENDING", {}))

    def test_porcelain(self):
        text = ("# branch.oid abc\n# branch.head r1-b2\n# branch.ab +3 -1\n# stash 2\n"
                "1 M. N... 1 1 1 a b f\n1 .M N... 1 1 1 a b g\n1 MM N... 1 1 1 a b h\n"
                "u UU N... 1 1 1 1 a b c k\n? new\n? dir/\n")
        self.assertEqual(parse_porcelain(text), {"branch": "r1-b2", "staged": 2, "modified": 2, "untracked": 2,
                                                 "conflicted": 1, "ahead": 3, "behind": 1, "stashed": 2})
        clean = parse_porcelain("# branch.oid abc\n# branch.head main\n")
        self.assertEqual((clean["stashed"], clean["ahead"], clean["branch"]), (0, 0, "main"))

    def test_records(self):
        self.assertEqual(parse_record("S\t1.5\t/a\\tb\t: s0-000001; print 'a\\\\b'\\n"),
                         ("S", 1.5, "/a\tb", ": s0-000001; print 'a\\b'\n"))
        self.assertEqual(parse_record("E\t2\t7\t/x"), ("E", 2.0, 7, "/x"))
        with self.assertRaises(Violation):
            parse_record("S\tnot-a-time\t/x\tcmd")

    def test_shell_sequence(self):
        s = Shell(0, "%0", "/nonexistent", random.Random(1))
        s.feed(("B", 1.0, 10, "/r/t,1,0", "/r/bin/chevron", "S1", "/r/repos/repo0"), 0)
        s.feed(("E", 1.1, 0, "/r/repos/repo0"), 0)
        s.feed(("R", 1.2, "start"), 0)
        self.assertTrue(s.ready)
        s.current = self.act("s0-000001", ": s0-000001; (exit 3)")
        s.feed(("S", 2.0, "/r/repos/repo0", ": s0-000001; (exit 3)"), 0)
        s.feed(("E", 2.1, 3, "/r/repos/repo0"), 0)
        done = s.feed(("R", 2.2, "start"), 0)
        assert done is not None
        self.assertEqual((done.e_status, s.current), (3, None))
        with self.assertRaises(Violation):
            s.feed(("R", 3.0, "start"), 0)
        s.current = self.act("s0-000002", ": s0-000002; true")
        with self.assertRaises(Violation):
            s.feed(("S", 3.0, "/r", ": s0-000002; true1R"), 0)
        s.current = self.act("s0-000003", ": s0-000003; true", phase="E")
        s.feed(("E", 4.0, 0, "/r"), 0)
        with self.assertRaises(Violation):
            s.feed(("R", 4.1, "cont"), 0)

    def test_deadline(self):
        s = Shell(0, "%0", "/nonexistent", random.Random(1))
        s.current = self.act("s0-000001", ": s0-000001; true", deadline=5.0)
        s.check_deadline(4.0)
        with self.assertRaises(Violation):
            s.check_deadline(6.0)

    def history(self, rows, acts, spool=(), final=False, now=1000.0):
        return history_findings(acts, rows, list(spool), now, final)

    def test_history_clean_and_phantom(self):
        a = self.act("s0-000001", ": s0-000001; true", s_wall=1.0, s_pwd="/w", e_wall=1.1, e_status=0)
        row = ("id1", "S1", "/w", ": s0-000001; true", 1000, 1100, 0)
        self.assertEqual(self.history([row], acts={"s0-000001": a}), ([], 1))
        found, _ = self.history([("id2", "S1", "/w", "ls", 1, 2, 0)], acts={"s0-000001": a})
        self.assertIn("phantom", found[0][1])

    def test_history_duplicate_status_and_privacy(self):
        a = self.act("s0-000001", ": s0-000001; true", s_wall=1.0, s_pwd="/w", e_wall=1.1, e_status=0)
        row = ("id1", "S1", "/w", ": s0-000001; true", 1000, 1100, 0)
        found, _ = self.history([row, ("id9", *row[1:])], acts={"s0-000001": a})
        self.assertTrue(any("duplicate" in m for _, m, _ in found))
        found, _ = self.history([row[:6] + (1,)], acts={"s0-000001": a})
        self.assertTrue(any("exit status" in m for _, m, _ in found))
        p = self.act("s0-000002", " : s0-000002; true", private=True, s_wall=1.0)
        found, _ = self.history([("id3", "S1", "/w", " : s0-000002; true", 1, 2, 0)], acts={"s0-000002": p})
        self.assertEqual(found[0][0], "privacy")
        found, _ = self.history([], spool=["CMD_START cmd=%20:%20s0-000002;%20true"], acts={"s0-000002": p})
        self.assertEqual(found[0][0], "privacy")
        found, _ = self.history([("id4", "S1", "/w", " : s9-999999; true", 1, 2, 0)], acts={})
        self.assertEqual(found[0][0], "privacy")
        self.assertEqual(death("", "9"), "was killed by signal 9")
        self.assertEqual(death("", "kill"), "was killed by SIGKILL")
        self.assertEqual(death("97", ""), "exited with status 97")

    def test_history_presence(self):
        a = self.act("s0-000001", ": s0-000001; true", s_wall=950.0, s_pwd="/w", e_wall=951.0, e_status=0)
        self.assertEqual(self.history([], acts={"s0-000001": a}), ([], 0))
        found, _ = self.history([], final=True, acts={"s0-000001": a})
        self.assertIn("lost", found[0][1])
        found, _ = self.history([], spool=["CMD_START cmd=:%20s0-000001;%20true"], final=True, acts={"s0-000001": a})
        self.assertIn("stuck", found[0][1])
        found, _ = self.history([("id1", "S1", "/w", ": s0-000001; true", 1, None, None)], final=True,
                                acts={"s0-000001": a})
        self.assertIn("never got its end (lost)", found[0][1])
        self.assertTrue(found[0][2])

    OK = ("OK repo_name=repo1 branch=r1-main detached=0 staged=0 modified=0 untracked=0 conflicted=0 "
          "ahead=0 behind=0 stashed=0")

    def probe(self, *replies, branch="r1-main"):
        """Run a Probe against scripted replies; the last one repeats."""
        script = list(replies)

        class Daemon:
            def prompt_status(self, path):
                return script.pop(0) if len(script) > 1 else script[0]

        want = {"branch": branch, **dict.fromkeys(COUNTS, 0)}
        p = Probe(Daemon(), "/r/repos/repo1", 1, want, 0.0)
        result = None
        while result is None:
            result = p.step(p.next_at)
        return result

    def test_probe_waits_for_a_fresh_ok(self):
        stale = self.OK.replace("OK", "STALE").replace("modified=0", "modified=1")
        recent = self.OK.replace("OK", "RECENT")
        self.assertIs(self.probe(stale, "PENDING", self.OK, recent, self.OK), True)
        self.assertIn("within", str(self.probe(recent)))

    def test_probe_holds_answers_after_a_fresh_ok(self):
        self.assertIn("after agreeing", str(self.probe(self.OK, self.OK.replace("OK", "STALE").replace(
            "untracked=0", "untracked=2"))))
        self.assertIn("fresh OK differs", str(self.probe(self.OK.replace("stashed=0", "stashed=1"))))
        self.assertIn("fresh OK differs", str(self.probe(self.OK.replace("r1-main", "r1-b2"))))
        # git prints a decomposed branch as stored; libgit2 precomposes it.
        precomposed = self.OK.replace("r1-main", "r1-%C3%A9")
        self.assertIs(self.probe(precomposed, branch="r1-e\u0301"), True)

    def test_probe_identity(self):
        with self.assertRaises(Violation):
            self.probe(self.OK.replace("repo_name=repo1", "repo_name=repo2"))
        with self.assertRaises(Violation):
            self.probe(self.OK.replace("OK", "BRANCH").replace("r1-main", "r2-main"))

    def test_title_and_repo_index(self):
        self.assertEqual(title_foreign(1, "#[fg=colour117]#[default] repo1 r1-b2"), set())
        self.assertEqual(title_foreign(1, "#[fg=colour117]#[default] repo3 r3-main"), {3})
        r1 = (1, "repo1", "r1-")
        self.assertIsNone(title_problem("#[fg=colour117]x#[default] repo1 r1-b2", "/r/repos/repo1/sub", r1))
        self.assertIsNone(title_problem("#[fg=colour174]x#[default] repo1 r1-main #[fg=colour245]y#[default]",
                                        "/r/repos/repo1", r1))
        self.assertIsNone(title_problem("\U0001F4C1 p0", "/r/plain/p0"))
        self.assertIsNotNone(title_problem("", "/r/repos/repo1", r1))
        self.assertIsNotNone(title_problem("#[fg=colour117]x#[default] repo3 r3-main", "/r/repos/repo1", r1))
        self.assertIsNotNone(title_problem("", "/r/plain/p0"))
        self.assertIsNotNone(title_problem("#[fg=colour117]x#[default] repo1 r1-main", "/r/plain/p0"))
        repos = ["/r/repos/repo1", "/r/repos/repo12"]
        self.assertEqual(repo_index("/r/repos/repo12/sub", repos), 1)
        self.assertIsNone(repo_index("/r/repos/repo1x", repos))
        self.assertIsNone(repo_index("/r/plain/p0", repos))

    def test_fuzzed_titles(self):
        self.assertEqual(tmux_text("#[fg=colour117]x#[default] a##b ##[c] ##(d)"), "x a#b #[c] #(d)")
        self.assertIsNone(tmux_text("\U0001F4C1 #(touch x)"))
        self.assertIsNone(tmux_text("\U0001F4C1 a#{pane_id}"))
        self.assertEqual(shown("a\tb\x1bc\x85\u2028"), "a\\tb\\u{1b}c\\u{85}\u2028")
        name = "#(cd;touch${IFS}canary-0)\x1b;"
        self.assertIsNone(title_problem("\U0001F4C1 ##(cd;touch${IFS}canary-0)\\u{1b};", f"/r/plain/{name}"))
        self.assertIsNotNone(title_problem("\U0001F4C1 #(cd;touch${IFS}canary-0)\\u{1b};", f"/r/plain/{name}"))
        self.assertIsNotNone(title_problem("\U0001F4C1 ##(cd;touch${IFS}canary-0)\\u{1b}", f"/r/plain/{name}"))
        repo = (2, "repo2-#S", "r2-$(x)")
        self.assertIsNone(title_problem("#[fg=colour117]x#[default] repo2-##S r2-$(x)main", "/r/repos/repo2-#S", repo))
        decomposed = (3, "repo3-e\u0301", "r3-e\u0301")  # libgit2 shows the branch precomposed
        self.assertIsNone(title_problem("#[fg=colour117]x#[default] repo3-e\u0301 r3-\u00e9main", "/r/repos/repo3-e\u0301",
                                        decomposed))

    def test_typing(self):
        self.assertEqual(zle_keys(": 'a\x01b\nc\x7f\u00e9'"), b": 'a\x16\x01b\x16\nc\x16\x7f\xc3\xa9'")
        self.assertEqual(sq("it's"), "'it'\\''s'")
        rng = random.Random(1)
        for _ in range(200):
            text = fuzz_text(rng)
            self.assertFalse(set(text) & {"\x00", "\x03", "\x11", "\x13"}, text)


def parse_size(text):
    m = re.fullmatch(r"(\d+)x(\d+)", text)
    if not m:
        raise argparse.ArgumentTypeError("expected WIDTHxHEIGHT, like 200x50")
    return int(m.group(1)), int(m.group(2))


def main():
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    run = sub.add_parser("run", help="run the stress test")
    run.add_argument("--duration", type=int, default=120, help="seconds of load (default 120)")
    run.add_argument("--shells", type=int, default=6)
    run.add_argument("--repos", type=int, default=6)
    run.add_argument("--seed", type=int)
    run.add_argument("--chevron", default=str(REPO_ROOT / "target/release/chevron"))
    run.add_argument("--size", type=parse_size, default=(200, 50), help="tmux window size (default 200x50)")
    run.add_argument("--hold", dest="hold", action="store_true", default=None,
                     help="keep a failed run up for inspection (default when stdin is a terminal)")
    run.add_argument("--no-hold", dest="hold", action="store_false")
    run.add_argument("--keep", action="store_true", help="keep the run directory")
    run.add_argument("--fuzz", action="store_true",
                     help="fuzzed directory, repo, branch and file names, and fuzzed command text")
    run.add_argument("--artifacts", default=str(REPO_ROOT / "target/stress"), help="where failure bundles go")
    diff = sub.add_parser("git-diff", help="compare seeded Git transitions with the daemon and scanner")
    diff.add_argument("--steps", type=int, help="number of transitions (default 40)")
    diff.add_argument("--suite", choices=SUITES, help="workload to generate (default all)")
    diff.add_argument("--seed", type=int)
    diff.add_argument("--replay", metavar="FILE", help="execute the steps in a saved JSON witness")
    diff.add_argument("--chevron", default=str(REPO_ROOT / "target/release/chevron"))
    diff.add_argument("--artifacts", default=str(REPO_ROOT / "target/stress"))
    sub.add_parser("watch", help="read-only view of the newest live run")
    cleanup = sub.add_parser("cleanup", help="tear down runs whose driver died")
    cleanup.add_argument("dirs", nargs="*")
    sub.add_parser("selftest", help="test the checkers on synthetic input")
    guard = sub.add_parser("_guard")
    guard.add_argument("root")
    args = parser.parse_args()
    if args.command == "git-diff":
        if args.replay is not None and any(v is not None for v in (args.seed, args.steps, args.suite)):
            parser.error("--replay cannot be combined with --seed, --steps or --suite")
        if args.steps is not None and args.steps < 1:
            parser.error("--steps must be positive")
        args.steps = args.steps or 40
        args.suite = args.suite or "all"
        return cmd_git_diff(args)
    if args.command == "run":
        if args.shells < 1 or args.repos < 1 or args.duration < 1:
            parser.error("--shells, --repos and --duration must be positive")
        return cmd_run(args)
    if args.command == "watch":
        return cmd_watch(args)
    if args.command == "cleanup":
        return cmd_cleanup(args)
    if args.command == "_guard":
        return cmd_guard(args.root)
    result = unittest.main(argv=[sys.argv[0]], defaultTest="SelfTest", exit=False, verbosity=1).result
    return 0 if result.wasSuccessful() else 1


if __name__ == "__main__":
    sys.exit(main())
