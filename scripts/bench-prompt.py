#!/usr/bin/env python3
"""Measure Enter-to-prompt-ready latency in an isolated zsh PTY."""

import argparse
import concurrent.futures
import contextlib
import fcntl
import json
import math
import os
import platform
import pty
import select
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

READY = b"\x1b]777;chevron-benchmark-ready\x07"
PROMPT_END = b"\x1b]133;B\x07"
FOREGROUND_BUDGET_MS = 16


class Shell:
    def __init__(self, zsh, cwd, env, init):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execve(zsh, [zsh, "-dfi"], env)
        try:
            fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 160, 0, 0))
            os.write(self.fd, f". {shlex.quote(str(init))}\r".encode())
            self.first = self.wait_for_prompt()
        except BaseException:
            self.close()
            raise

    def close(self):
        with contextlib.suppress(ProcessLookupError):
            os.kill(self.pid, signal.SIGKILL)
        os.close(self.fd)
        os.waitpid(self.pid, 0)

    def wait_for_prompt(self):
        deadline = time.monotonic() + 5
        tail = b""
        completed_hook = False
        while (remaining := deadline - time.monotonic()) > 0:
            if not select.select([self.fd], [], [], remaining)[0]:
                break
            chunk = os.read(self.fd, 8192)
            if not chunk:
                break
            tail += chunk
            if not completed_hook and READY in tail:
                tail = tail.split(READY, 1)[1]
                completed_hook = True
            # Transient or asynchronous repaint bytes cannot match a full
            # cycle unless the last precmd hook ran before the prompt marker.
            if completed_hook and PROMPT_END in tail:
                # The fixture has exactly one modified file. The branch-only
                # fallback has no pencil chip, even on a very fast response.
                self.frame = tail.partition(PROMPT_END)[0]
                return "1\u270e".encode() in self.frame
            if not completed_hook:
                tail = tail[-len(READY):]
        raise RuntimeError(f"Timed out waiting for zsh prompt, output tail: {tail!r}")

    def cycle(self, command=b":"):
        if command:
            os.write(self.fd, command)
        start = time.perf_counter_ns()
        os.write(self.fd, b"\r")
        counts = self.wait_for_prompt()
        return (time.perf_counter_ns() - start) / 1_000_000, counts


def make_repo(path, count, env):
    def git(*args):
        subprocess.run(["git", *args], cwd=path, env=env, check=True,
                       stdout=subprocess.DEVNULL)

    path.mkdir()
    git("init", "--quiet")
    for index in range(count):
        directory = path / str(index // 50)
        directory.mkdir(exist_ok=True)
        (directory / f"tracked-{index}").write_text("tracked\n")
    git("add", ".")
    git("-c", "user.name=Benchmark", "-c", "user.email=bench@example.invalid",
        "-c", "commit.gpgsign=false", "commit", "--quiet", "-m", "fixture")
    for index in range(count):
        (path / str(index // 50) / f"untracked-{index}").write_text("untracked\n")
    (path / "0/tracked-0").write_text("modified\n")


def wait_for_daemon(daemon, socket_path):
    deadline = time.monotonic() + 5
    while daemon.poll() is None and time.monotonic() < deadline:
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(0.1)
            try:
                client.connect(str(socket_path))
                client.sendall(b"HELLO 2\n")
                with client.makefile("rb") as response:
                    hello = json.loads(response.readline(16384))
                    if hello.get("op") == "HELLO" and hello.get("proto") == 2:
                        return
            except (OSError, ValueError):
                pass
        time.sleep(0.02)
    raise RuntimeError("Benchmark daemon did not become ready")


def distribution(values):
    ordered = sorted(values)
    return {
        "samples": len(ordered),
        **{f"p{p}_ms": round(ordered[math.ceil(len(ordered) * p / 100) - 1], 6)
           for p in (50, 95, 99)},
    }


def summarize(samples):
    return {**distribution(ms for ms, _ in samples),
            "with_counts": sum(counts for _, counts in samples)}


def measure(sessions, runs, pause=0, command=b":"):
    samples = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(sessions)) as pool:
        for index in range(runs + 8):
            if pause:
                time.sleep(pause)
            if len(sessions) == 1:
                batch = [sessions[0].cycle(command)]
            else:
                batch = list(pool.map(lambda shell: shell.cycle(command), sessions))
            if index >= 8:
                samples.extend(batch)
    return summarize(samples)


@contextlib.contextmanager
def running_daemon(binary, env, cwd):
    daemon = subprocess.Popen([binary, "daemon", "serve"], env=env, cwd=cwd,
                              stdin=subprocess.DEVNULL)
    try:
        path = Path(env["CHEVRON_SOCKET_DIR"]) / "chevrond.sock"
        wait_for_daemon(daemon, path)
        yield path
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except subprocess.TimeoutExpired:
            daemon.kill()
            daemon.wait()


def transport(binary, env, cwd, runs):
    """Compare fresh subprocesses with a control exchange on a ready V2 socket."""
    def time_calls(call):
        samples = []
        for index in range(runs + 8):
            start = time.perf_counter_ns()
            call()
            if index >= 8:
                samples.append((time.perf_counter_ns() - start) / 1e6)
        return distribution(samples)

    with contextlib.ExitStack() as stack:
        master, slave = pty.openpty()
        stack.callback(os.close, master)
        stack.callback(os.close, slave)
        path = stack.enter_context(running_daemon(binary, env, cwd))
        client = stack.enter_context(socket.socket(socket.AF_UNIX))
        client.settimeout(5)
        client.connect(str(path))
        reader = stack.enter_context(client.makefile("rb"))

        def request(frame, expected):
            client.sendall(frame)
            if json.loads(reader.readline(16384))["op"] != expected:
                raise RuntimeError("unexpected daemon response")

        request(b"HELLO 2\n", "HELLO")
        rpc = time_calls(lambda: request(b'{"op":"VERSION"}\n', "VERSION"))

        def launch(*cmd):
            return time_calls(lambda: subprocess.check_output(
                cmd, env=env, cwd=cwd, stdin=slave, timeout=5))

        return {"daemon_version_connected": rpc, "stty_g": launch("stty", "-g"),
                "chevron_version": launch(binary, "version")}


def instrument(init):
    # Time the generated foreground assignment, leaving the actual Zsh
    # quoting, prompt expansion and OSC 133 markers in place.
    source = init.read_text()
    launch = '    chevron_output="$(CHEVRON_CMD_RAN='
    install = r"""    _chevron_make_prompt "${chevron_output%%$'\n'*}"
    PROMPT="$REPLY"
"""
    if source.count(launch) != 1 or source.count(install) != 1:
        raise RuntimeError("cannot locate the foreground assignment in Zsh init")
    source = source.replace(launch, "    local -F 9 bench_start=$EPOCHREALTIME\n" + launch)
    source = source.replace(install, "    local -F 9 bench_rendered=$EPOCHREALTIME\n" + install + r"""
    local -F 9 bench_end=$EPOCHREALTIME
    typeset -g bench_install=$(( bench_end - bench_rendered ))
    typeset -g bench_foreground=$(( bench_end - bench_start ))
    typeset -g bench_stages="${chevron_output#*$'\n'}"
""")
    init.write_text(source + r"""
_chevron_bench_ready() {
    printf '\033]777;chevron-benchmark-ready\007\033]777;%s %.9f %.9f\007' \
        "$bench_stages" "$bench_install" "$bench_foreground"
}
""")


def composition(zsh, cwd, env, init, runs, hit):
    def record(samples, shell, elapsed, counts):
        if (counts != hit or (b"feature/cache" in shell.frame) != hit
                or b"outside" not in shell.frame
                or (b"development" in shell.frame) != ("AWS_PROFILE" in env)):
            raise RuntimeError(f"unexpected prompt for hit={hit}: {shell.frame!r}")
        times, _, _ = shell.frame.partition(b"\x07")
        if not times.startswith(b"\x1b]777;bench "):
            raise RuntimeError("expected a chevron_bench build with foreground timing data")
        context, cache, render, install, foreground_s = map(float, times.split()[1:])
        if min(install, foreground_s) < 0:
            raise RuntimeError("Zsh wall clock moved backwards")
        samples.append((elapsed, foreground_s * 1000, context / 1e6, cache / 1e6,
                        render / 1e6, install * 1000, (context + cache + render) / 1e6 + install * 1000))

    cold, warm = [], []
    for _ in range(runs):
        start = time.perf_counter_ns()
        with contextlib.closing(Shell(zsh, cwd, env, init)) as shell:
            record(cold, shell, (time.perf_counter_ns() - start) / 1e6, shell.first)
    with contextlib.closing(Shell(zsh, cwd, env, init)) as shell:
        for index in range(runs + 8):
            elapsed, counts = shell.cycle(b"false")
            if index >= 8:
                record(warm, shell, elapsed, counts)

    stages = ("total", "foreground", "context", "cache", "format", "install", "work")
    for kind, rows in (("cold", cold), ("warm", warm)):
        for stage, values in zip(stages, zip(*rows)):
            result = distribution(values)
            if stage == "total":
                result["with_counts"] = len(rows) if hit else 0
            if stage == "foreground":
                result["over_budget"] = sum(ms >= FOREGROUND_BUDGET_MS for ms in values)
            yield f"{kind}_{stage}", result


def foreground(args, zsh, cwd, env, init):
    instrument(init)
    config = Path(env["XDG_CONFIG_HOME"]) / "chevron/config.toml"
    config.parent.mkdir(parents=True)
    snapshot = Path(env["XDG_CACHE_HOME"]) / "chevron/snapshot.json"
    snapshot.parent.mkdir(parents=True)
    env.update(USER="bench", CHEVRON_REPO_RELATIVE_PATH="0", CHEVRON_SHELL="zsh")
    # Use separate processes so the parent can still safely fork PTYs.
    with contextlib.ExitStack() as stack:
        workers = []
        for _ in range(args.load_workers):
            proc = subprocess.Popen([sys.executable, "-c",
                                     "import signal; signal.alarm(300)\nwhile True: pass"])
            workers.append(proc)
            stack.callback(proc.wait)
            stack.callback(proc.terminate)
        if workers:
            time.sleep(1)
        results = transport(args.binary, env, cwd, args.runs)
        env["CHEVRON_NO_DAEMON"] = "1"
        for profile in ("default", "custom"):
            if profile == "custom":
                env.update(VIRTUAL_ENV="/env/demo", AWS_PROFILE="development", IN_NIX_SHELL="pure")
                config.write_text("""[segments]
order = ["venv", "username", "hostname", "nix_shell", "aws", "path",
         "git", "status", "cmd_duration", "jobs", "character"]
[segment.path]
repo_relative = false
[segment.git]
timeout_ms = 50
[segment.custom_command]
command = "exit 1"
cache_secs = 30
[shell]
history = false
live = false
transient = false
""")
            for hit in (False, True):
                if hit:
                    snapshot.write_text(json.dumps({
                        "repo_name": "outside", "branch": "feature/cache", "detached": False,
                        "staged": 2, "modified": 1, "untracked": 3, "conflicted": 0,
                        "ahead": 1, "behind": 0, "stashed": 1,
                    }))
                prefix = f"{profile}_{'hit' if hit else 'miss'}"
                for key, value in composition(zsh, cwd, env, init, args.runs, hit):
                    results[f"{prefix}_{key}"] = value
                if hit:
                    snapshot.unlink()
        if any(worker.poll() is not None for worker in workers):
            raise RuntimeError("CPU worker exited early, discard this run")
        return results


def run(args, zsh, root):
    home = root / "home"
    home.mkdir()
    outside = root / "outside"
    outside.mkdir()
    # Exclude the developer's shell, Git, daemon and Chevron settings.
    env = {
        "PATH": f"{root / 'bin'}{os.pathsep}{os.environ['PATH']}",
        "HOME": str(home),
        "ZDOTDIR": str(home),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "XDG_RUNTIME_DIR": str(root / "runtime"),
        "CHEVRON_SOCKET_DIR": str(root / "sock"),
        "CHEVRON_STATE_DIR": str(root / "state"),
        "CHEVRON_DAEMON_IDLE_TIMEOUT_MS": "0",
        "CHEVRON_HISTORY": "0",
        "CHEVRON_LIVE": "0",
        "CHEVRON_TRANSIENT": "0",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "LANG": "en_US.UTF-8",
        "TERM": "xterm-256color",
    }
    (root / "bin").mkdir()
    (root / "bin/chevron").symlink_to(args.foreground or args.binary)
    init = root / "init.zsh"
    init.write_bytes(
        subprocess.check_output([args.binary, "init", "zsh"], env=env, cwd=outside)
        + b"\n_chevron_bench_ready() { printf '\\033]777;chevron-benchmark-ready\\007'; }\n"
        + b"add-zsh-hook precmd _chevron_bench_ready\n"
    )
    if args.foreground:
        return foreground(args, zsh, outside, env, init)
    repo = root / "dirty"
    make_repo(repo, args.files, env)
    with contextlib.ExitStack() as stack:
        cold = []
        for _ in range(args.runs):
            with running_daemon(args.binary, env, outside):
                start = time.perf_counter_ns()
                with contextlib.closing(Shell(zsh, repo, env, init)) as shell:
                    cold.append(((time.perf_counter_ns() - start) / 1_000_000, shell.first))

        stack.enter_context(running_daemon(args.binary, env, outside))

        def spawn(cwd, shell_env):
            shell = Shell(zsh, cwd, shell_env, init)
            stack.callback(shell.close)
            return shell

        empty = spawn(outside, env)
        inline = spawn(repo, {**env, "CHEVRON_NO_DAEMON": "1"})
        shared = [spawn(repo, env) for _ in range(args.shells)]
        # Each idle round starts after the daemon's 100 ms freshness window.
        return {
            "dirty_first_prompt_cold_daemon": summarize(cold),
            "dirty_empty_enter": measure(shared[:1], args.runs, command=b""),
            "outside_repo": measure([empty], args.runs),
            "outside_repo_after_idle": measure([empty], args.runs, pause=0.125),
            "dirty_inline_after_idle": measure([inline], args.runs, pause=0.125),
            "dirty_daemon_hot": measure(shared[:1], args.runs),
            "dirty_daemon_after_idle": measure(shared[:1], args.runs, pause=0.125),
            "dirty_shared_daemon_after_idle": measure(shared, args.runs, pause=0.125),
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/chevron"))
    parser.add_argument("--runs", type=int, default=100, help="sample rounds per scenario")
    parser.add_argument("--files", type=int, default=4000, help="tracked and untracked files each")
    parser.add_argument("--shells", type=int, default=4, help="shells sharing one daemon")
    parser.add_argument("--foreground", type=Path, metavar="BENCH_BINARY",
                        help="measure probe-free scenarios with a chevron_bench build")
    parser.add_argument("--load-workers", type=int, default=0,
                        help="CPU workers during the foreground benchmark")
    parser.add_argument("--json", type=Path, help="also write the measurements to this file")
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    zsh = shutil.which("zsh")
    if not zsh or not shutil.which("git") or not os.access(args.binary, os.X_OK):
        parser.error("requires zsh, Git, and a release Chevron binary (cargo build --release)")
    if args.runs < 1 or args.files < 1 or args.shells < 2:
        parser.error("requires positive runs and files and at least two shells")
    if args.load_workers < 0 or (args.load_workers and not args.foreground):
        parser.error("--load-workers requires --foreground and a nonnegative count")
    if args.foreground:
        args.foreground = args.foreground.resolve()
        if not os.access(args.foreground, os.X_OK) or not shutil.which("stty"):
            parser.error("--foreground requires a benchmark binary and stty")
    with tempfile.TemporaryDirectory(prefix="chevron-bench-", dir="/tmp") as directory:
        scenarios = run(args, zsh, Path(directory))
    result = {"platform": platform.platform(), "binary": str(args.binary), "scenarios": scenarios}
    if args.foreground:
        result.update(foreground=str(args.foreground), load_workers=args.load_workers,
                      foreground_budget_ms=FOREGROUND_BUDGET_MS,
                      cpus=os.cpu_count(), zsh=subprocess.check_output([zsh, "--version"], text=True).strip())
    else:
        result.update(files_each=args.files, shared_shells=args.shells)
    budget_header = f"  >={FOREGROUND_BUDGET_MS}ms" if args.foreground else ""
    print(f"{'Scenario':36} {'p50 ms':>8} {'p95 ms':>8} {'p99 ms':>8} {'samples':>8} {'counts':>8}{budget_header}")
    for name, values in scenarios.items():
        misses = f"  {values['over_budget']:6}" if "over_budget" in values else ""
        print(f"{name:36} {values['p50_ms']:8.3f} {values['p95_ms']:8.3f}"
              f" {values['p99_ms']:8.3f} {values['samples']:8} {values.get('with_counts', '-'):>8}{misses}")
    if args.json:
        args.json.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
