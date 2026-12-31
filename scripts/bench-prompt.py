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
import tempfile
import termios
import time
from pathlib import Path

READY = b"\x1b]777;chevron-benchmark-ready\x07"
PROMPT_END = b"\x1b]133;B\x07"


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
                return "1\u270e".encode() in tail.partition(PROMPT_END)[0]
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


def summarize(samples):
    ordered = sorted(ms for ms, _ in samples)
    return {
        "samples": len(ordered),
        "with_counts": sum(counts for _, counts in samples),
        **{f"p{p}_ms": round(ordered[math.ceil(len(ordered) * p / 100) - 1], 3)
           for p in (50, 95, 99)},
    }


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
    (root / "bin/chevron").symlink_to(args.binary)
    init = root / "init.zsh"
    init.write_bytes(
        subprocess.check_output([args.binary, "init", "zsh"], env=env, cwd=outside)
        + b"\n_chevron_bench_ready() { printf '\\033]777;chevron-benchmark-ready\\007'; }\n"
        + b"add-zsh-hook precmd _chevron_bench_ready\n"
    )
    repo = root / "dirty"
    make_repo(repo, args.files, env)
    with contextlib.ExitStack() as stack:
        def start_daemon():
            return subprocess.Popen([args.binary, "daemon", "serve"], env=env, cwd=outside,
                                    stdin=subprocess.DEVNULL)

        def stop_daemon():
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()

        cold = []
        for _ in range(args.runs):
            daemon = start_daemon()
            try:
                wait_for_daemon(daemon, root / "sock/chevrond.sock")
                start = time.perf_counter_ns()
                shell = Shell(zsh, repo, env, init)
                cold.append(((time.perf_counter_ns() - start) / 1_000_000, shell.first))
                shell.close()
            finally:
                stop_daemon()

        daemon = start_daemon()
        stack.callback(stop_daemon)
        wait_for_daemon(daemon, root / "sock/chevrond.sock")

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
    parser.add_argument("--json", type=Path, help="also write the measurements to this file")
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    zsh = shutil.which("zsh")
    if not zsh or not shutil.which("git") or not os.access(args.binary, os.X_OK):
        parser.error("requires zsh, Git, and a release Chevron binary (cargo build --release)")
    if args.runs < 1 or args.files < 1 or args.shells < 2:
        parser.error("requires positive runs and files and at least two shells")
    with tempfile.TemporaryDirectory(prefix="chevron-bench-", dir="/tmp") as directory:
        scenarios = run(args, zsh, Path(directory))
    result = {"platform": platform.platform(), "binary": str(args.binary),
              "files_each": args.files, "shared_shells": args.shells, "scenarios": scenarios}
    print(f"{'Scenario':36} {'p50 ms':>8} {'p95 ms':>8} {'p99 ms':>8} {'samples':>8} {'counts':>8}")
    for name, values in scenarios.items():
        print(f"{name:36} {values['p50_ms']:8.3f} {values['p95_ms']:8.3f}"
              f" {values['p99_ms']:8.3f} {values['samples']:8} {values['with_counts']:8}")
    if args.json:
        args.json.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
