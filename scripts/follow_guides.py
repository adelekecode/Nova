#!/usr/bin/env python3
"""Follows the guides in docs/guides and compares what Nova answers with what they say.

Usage: scripts/follow_guides.py <directory with nova-server and nova-cli> [<guide> ...]

Each guide gets an empty directory. In order, this

- writes a block of `toml` to nova.toml, or to the file that its first line names, such as `# db-1.toml`,
- runs a block of `bash`, where nova-server without a command starts a server, after stopping the one on its port,
- runs the lines of a block of `text` that start with `$`, and compares the answer with the lines below.

Blocks of `sh` are shown, not run, such as those that need root or several machines.

Times and other long numbers can differ. A line `...` stands for any lines. It stops if something else uses a port of the guides,
such as 7422 or 7423, because the commands would change the data of that server. redis-cli is needed for the guide about Redis.
Installing is left out, because it needs the network.

scripts/follow_guides.py --show <guide> <heading> prints the commands of the first block of `bash` below a heading. The
workflow for the container image runs those for Docker.
"""

import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

GUIDES = Path(__file__).resolve().parent.parent / "docs" / "guides"
LEFT_OUT = {"README.md", "installing.md"}
COMMANDS = {"check-config", "password", "repair", "segments", "help"}
TIMEOUT = 30
PORTS = (7422, 7423, 7432, 7433, 7442, 7443)


def blocks(text):
    """The kind and the lines of each block of code."""
    for kind, body in re.findall(r"^```(\w+)\n(.*?)^```$", text, re.M | re.S):
        yield kind, body.splitlines()


def steps(lines):
    """Pairs of a command and the lines of its answer."""
    found = []
    for line in lines:
        if line.startswith("$ "):
            found.append((line[2:], []))
        elif found:
            found[-1][1].append(line)
    return found


def pattern(lines):
    """Matches an answer, in which long numbers and the width of columns can differ."""
    parts = []
    for line in lines:
        if line == "...":
            parts.append(r"(?:.*\n)*?")
            continue
        words = [re.sub(r"\d{10,}", r"\\d+", re.escape(word)) for word in line.split()]
        parts.append(r"[ ]*" + r"[ ]+".join(words) + r"[ ]*\n")
    return re.compile("".join(parts))


def refuse_other_servers(ports=PORTS):
    """Some guides delete points, which must never reach a server that this script didn't start."""
    for port in ports:
        with socket.socket() as probe:
            probe.settimeout(1)
            if probe.connect_ex(("127.0.0.1", port)) == 0:
                sys.exit(f"something else uses port {port}. Stop it first, because the guides write and delete points")


def commands_below(name, heading):
    """The first block of `bash` below a heading, and before the next one."""
    text = (GUIDES / f"{name}.md").read_text()
    section = re.search(rf"^#+ {re.escape(heading)}\n(.*?)(?=^#+ |\Z)", text, re.M | re.S)
    found = [lines for kind, lines in blocks(section[1]) if kind == "bash"] if section else []
    if not found:
        sys.exit(f"{name}.md has no commands below '{heading}'")
    return "\n".join(found[0])


def ports(command, directory):
    """The port on which a server takes commands, and the one for its status, if any, by its settings and options."""
    found = {"listen": "127.0.0.1:7422", "status_listen": None}
    settings = re.search(r"--config (\S+)", command)
    if settings and (directory / settings[1]).exists():
        for key, value in re.findall(r'^(listen|status_listen) = "(.*)"$', (directory / settings[1]).read_text(), re.M):
            found[key] = value
    for key, value in re.findall(r"--(listen|status-listen)[ =](\S+)", command):
        found[key.replace("-", "_")] = value
    return [int(address.rsplit(":", 1)[1]) for address in found.values() if address]


class Guide:
    def __init__(self, path, programs, directory):
        self.path, self.directory = path, directory
        # The servers that run, by the port on which they take commands.
        self.servers = {}
        self.environment = {k: v for k, v in os.environ.items() if not k.startswith("NOVA_")}
        self.environment["PATH"] = f"{programs}{os.pathsep}{self.environment['PATH']}"
        self.environment["NOVA_CLI_HISTORY"] = str(directory / "history")

    def run(self, command):
        # Without a terminal, redis-cli prints its answers in another form.
        command = re.sub(r"^redis-cli ", "redis-cli --no-raw ", command)
        command = command.replace("/mnt/larger", str(self.directory / "larger"))
        done = subprocess.run(
            command, shell=True, cwd=self.directory, env=self.environment, text=True, timeout=TIMEOUT,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )  # fmt: skip
        return done.stdout, done.returncode

    def stop(self, port=None):
        """Stops the server on this port, or all of them. One that a guide stopped has to have ended cleanly."""
        for running in [port] if port else list(self.servers):
            server = self.servers.pop(running, None)
            if server:
                if server.poll() is None:
                    server.send_signal(signal.SIGTERM)
                assert server.wait(TIMEOUT) == 0, f"the server on port {running} failed"

    def kill(self):
        for server in self.servers.values():
            server.kill()
            server.wait()

    def start(self, command):
        command = command.replace("/mnt/larger", str(self.directory / "larger"))
        own = ports(command, self.directory)
        self.stop(own[0])
        refuse_other_servers(own)
        with open(self.directory / "server.log", "a") as log:
            server = self.servers[own[0]] = subprocess.Popen(
                ["/bin/sh", "-c", f"exec {command} --no-banner"], cwd=self.directory, env=self.environment,
                stdout=log, stderr=log,
            )  # fmt: skip
        for _ in range(TIMEOUT * 10):
            # A witness refuses PING, but answers.
            output, _ = self.run(f"nova-cli -p {own[0]} PING")
            if output == "PONG\n" or output.startswith("ERR "):
                return
            assert server.poll() is None, (self.directory / "server.log").read_text()
            time.sleep(0.1)
        raise AssertionError(f"no answer from: {command}")

    def follow(self):
        count = 0
        (self.directory / "larger").mkdir()
        for kind, lines in blocks(self.path.read_text()):
            if kind == "toml":
                named = re.fullmatch(r"# (\S+\.toml)", lines[0]) if lines else None
                (self.directory / (named[1] if named else "nova.toml")).write_text("\n".join(lines) + "\n")
            elif kind == "bash":
                for line in lines:
                    words = line.split()
                    count += 1
                    if words[0] == "nova-server" and not COMMANDS & set(words):
                        self.start(line)
                        continue
                    if words[0] == "cp":
                        self.stop()
                    output, status = self.run(line)
                    if status != 0:
                        yield f"{self.path.name}: {line}\nfailed: {output}"
            elif kind == "text":
                for command, expected in steps(lines):
                    count += 1
                    output, _ = self.run(command)
                    if output and not output.endswith("\n"):
                        output += "\n"
                    output = re.sub(r"\n+$", "\n", output)
                    if not pattern(expected).fullmatch(output):
                        yield f"{self.path.name}: {command}\n--- the guide\n" + "\n".join(expected) + f"\n--- Nova\n{output}"
        self.stop()
        print(f"{self.path.name}: {count} steps")


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    if sys.argv[1] == "--show" and len(sys.argv) == 4:
        print(commands_below(*sys.argv[2:]))
        return
    programs, names = Path(sys.argv[1]).resolve(), sys.argv[2:]
    failures = []
    refuse_other_servers()
    for path in sorted(GUIDES.glob("*.md")):
        if path.name in LEFT_OUT or (names and path.stem not in names):
            continue
        with tempfile.TemporaryDirectory() as directory:
            guide = Guide(path, programs, Path(directory))
            try:
                failures += list(guide.follow())
            finally:
                guide.kill()
    print("\n".join(failures))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
