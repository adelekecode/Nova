#!/usr/bin/env python3
"""Uses nova-cli in a terminal, as a person would, and checks that it leaves the terminal as it found it.

    python3 scripts/cli_terminal.py target/release

The directory has nova-server and nova-cli. nova-cli runs in a pseudo-terminal of its own: live views, the interactive
session and the hidden question for a password, each ended with a key, by itself, or with a signal from `kill` or from
a terminal that closed. After each, the terminal must work as before: it shows what is typed, reads whole lines, and a
live view's screen was left. A signal must end nova-cli with 128 and the signal's number, as a shell expects.

It needs Linux or macOS and Python 3.9 or later. It writes only into a temporary directory.
"""

import argparse
import contextlib
import fcntl
import math
import os
import pathlib
import pty
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time

PASSWORD = "correct-horse-battery"
ENTER_VIEW = b"\x1b[?1049h"
LEAVE_VIEW = b"\x1b[?1049l"
FRAME = b"\x1b[?2026h"
PROMPT = b"nova> "
QUESTION = b"Password for "
# How long anything may take on a busy machine.
PATIENCE = 20


class Failed(Exception):
    pass


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Server:
    """A nova-server of its own, with a password or without."""

    def __init__(self, programs: pathlib.Path, work: pathlib.Path, password: "str | None"):
        self.programs = programs
        self.port = free_port()
        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(work)}
        if password:
            env["NOVA_PASSWORD"] = password
        data = work / f"data-{self.port}"
        self.process = subprocess.Popen(
            [programs / "nova-server", "--no-banner", "--listen", f"127.0.0.1:{self.port}", "--data-dir", data],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        end = time.monotonic() + PATIENCE
        while time.monotonic() < end:
            with contextlib.suppress(OSError), socket.create_connection(("127.0.0.1", self.port), timeout=1):
                return
            time.sleep(0.1)
        raise Failed("the server didn't start")

    def stop(self) -> None:
        self.process.terminate()
        self.process.wait()


class Terminal:
    """nova-cli in a pseudo-terminal of its own, which is its controlling terminal too."""

    def __init__(self, programs: pathlib.Path, work: pathlib.Path, port: int, *words: str):
        self.main, self.other = pty.openpty()
        fcntl.ioctl(self.other, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        # Read from this end, since the other one can't be used once nova-cli, which led its session, has ended.
        self.before = modes(self.main)
        self.seen = b""

        def own_terminal() -> None:
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(work), "TERM": "xterm-256color"}
        self.process = subprocess.Popen(
            [programs / "nova-cli", "-p", str(port), "--no-history", *words],
            stdin=self.other,
            stdout=self.other,
            stderr=self.other,
            preexec_fn=own_terminal,
            env=env,
        )

    def read(self, seconds: float) -> None:
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if select.select([self.main], [], [], 0.05)[0]:
                try:
                    self.seen += os.read(self.main, 65536)
                except OSError:
                    return

    def until(self, text: bytes) -> None:
        end = time.monotonic() + PATIENCE
        while text not in self.seen:
            if time.monotonic() > end:
                raise Failed(f"{text!r} didn't appear. The end of what did: {self.seen[-300:]!r}")
            self.read(0.1)

    def type(self, text: bytes) -> None:
        os.write(self.main, text)

    def ended(self) -> int:
        end = time.monotonic() + PATIENCE
        while self.process.poll() is None:
            if time.monotonic() > end:
                self.process.kill()
                raise Failed("nova-cli didn't end")
            self.read(0.05)
        self.read(0.2)
        return self.process.returncode

    def check(self, name: str, status: int, view: bool) -> None:
        """Waits for the end, and checks the status, the screen and how the terminal works."""
        got = self.ended()
        problems = []
        if got != status:
            problems.append(f"ended with {got}, not {status}")
        after = modes(self.main)
        if after != self.before:
            problems.append(f"the terminal works differently: {self.before} before, {after} after")
        if view:
            entered, left = self.seen.count(ENTER_VIEW), self.seen.count(LEAVE_VIEW)
            if not entered or entered != left:
                problems.append(f"the view's screen was entered {entered} times and left {left} times")
            elif self.seen.rfind(b"\x1b[?25h") < self.seen.rfind(b"\x1b[?25l"):
                problems.append("the cursor stayed hidden")
        os.close(self.main)
        os.close(self.other)
        if problems:
            raise Failed(f"{name}: " + "; ".join(problems))
        print(f"ok: {name}")


def modes(terminal: int) -> "list":
    """Whether the terminal shows what is typed, reads lines, and turns Ctrl-C into a signal."""
    local = termios.tcgetattr(terminal)[3]
    return [name for name in ("ECHO", "ICANON", "ISIG", "ECHONL") if local & getattr(termios, name)]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("programs", type=pathlib.Path, help="the directory with nova-server and nova-cli")
    programs = parser.parse_args().programs.resolve()

    with tempfile.TemporaryDirectory() as directory:
        work = pathlib.Path(directory)
        server = Server(programs, work, None)
        locked = Server(programs, work, PASSWORD)
        try:
            run(programs, work, server.port, locked.port)
        except Failed as failure:
            sys.exit(f"FAILED: {failure}")
        finally:
            server.stop()
            locked.stop()
    print("PASSED")


def run(programs: pathlib.Path, work: pathlib.Path, port: int, locked: int) -> None:
    now = int(time.time() * 1000)
    points = work / "points.csv"
    lines = (f'"cpu{{host=""{host}""}}",{now - i * 1000},{50 + 40 * math.sin(i / 40)}\n' for host in "ab" for i in range(600))
    points.write_text("series,timestamp,value\n" + "".join(lines))
    imported = subprocess.run([programs / "nova-cli", "-p", str(port), "IMPORT", points], capture_output=True)
    if imported.returncode != 0:
        raise Failed(f"the points weren't imported: {imported.stderr!r}")

    def terminal(*words: str, to: int = port) -> Terminal:
        return Terminal(programs, work, to, *words)

    # Live views, ended in each way. A latency test writes lines, and has no screen of its own.
    for name, words, end, status in [
        ("a live view ended with Q", ["LIVE", "cpu", "10m"], b"q", 0),
        ("TOP ended with Ctrl-C", ["TOP"], b"\x03", 0),
        ("a live view ended by kill", ["LIVE", "cpu", "10m"], signal.SIGTERM, 128 + 15),
        ("a live view whose terminal closed", ["LIVE", "cpu", "10m"], signal.SIGHUP, 128 + 1),
        ("a latency test that ends by itself", ["LATENCY", "1s"], None, 0),
        ("a latency test ended by kill", ["LATENCY", "10s"], signal.SIGTERM, 128 + 15),
    ]:
        shown = terminal(*words)
        view = words[0] != "LATENCY"
        shown.until(FRAME if view else b"answers")
        if isinstance(end, bytes):
            shown.type(end)
        elif end is not None:
            shown.process.send_signal(end)
        shown.check(name, status, view=view)

    # The interactive session, where the line editor has changed the terminal.
    session = terminal()
    session.until(PROMPT)
    session.type(b"PING\r")
    session.until(b"PONG")
    session.until(PROMPT)
    session.type(b"QUIT\r")
    session.check("a session ended with QUIT", 0, view=False)

    session = terminal()
    session.until(PROMPT)
    session.read(0.3)
    session.process.send_signal(signal.SIGTERM)
    session.check("a session ended by kill at the prompt", 128 + 15, view=False)

    session = terminal()
    session.until(PROMPT)
    session.type(b"LIVE cpu 1m\r")
    # The line editor marks its frames in the same way.
    session.until(ENTER_VIEW)
    session.read(0.5)
    session.process.send_signal(signal.SIGTERM)
    session.check("a session ended by kill during a live view", 128 + 15, view=True)

    # The hidden question for a password.
    asked = terminal("PING", to=locked)
    asked.until(QUESTION)
    asked.type(PASSWORD.encode() + b"\r")
    asked.until(b"PONG")
    asked.check("a password given at the hidden question", 0, view=False)
    if PASSWORD.encode() in asked.seen:
        raise Failed("the password was shown")

    asked = terminal("PING", to=locked)
    asked.until(QUESTION)
    asked.read(0.3)
    asked.process.send_signal(signal.SIGTERM)
    asked.check("the hidden question ended by kill", 128 + 15, view=False)

    asked = terminal("PING", to=locked)
    asked.until(QUESTION)
    asked.read(0.3)
    asked.process.send_signal(signal.SIGHUP)
    asked.check("the hidden question whose terminal closed", 128 + 1, view=False)


if __name__ == "__main__":
    main()
