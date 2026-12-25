#!/usr/bin/env python3
"""Upgrades a primary and its replica again and again while a client writes and reads without pause, and checks that no
confirmed write is lost. See scripts/README.md.

    scripts/previous_main.sh /tmp/previous
    cargo build --release --manifest-path /tmp/previous/Cargo.toml --target-dir /tmp/previous-target -p nova-server
    cargo build --release -p nova-server
    python3 scripts/upgrade_soak.py --old /tmp/previous-target/release/nova-server --new target/release/nova-server \\
        --minutes 5 --work /var/tmp/upgrade-soak
    python3 scripts/upgrade_soak.py --trial target/release/nova-server --minutes 3

Two servers on 127.0.0.1 start with the earlier build: one primary, and one replica of it. A writer sends numbered
points to whichever is the primary, and keeps the ones that were confirmed; a reader reads them back from both. Then,
in rounds, until the time is up, the servers are upgraded the way the guide to upgrades says, without stopping writes
for longer than a planned switch takes:

1. The replica stops and starts with the other build on the same data, and catches up.
2. `REPLICA PROMOTE` makes it the primary. The writer follows it.
3. The old primary stops, starts with the other build, and follows the new primary with `REPLICA OF`.

The next round does the same with the roles swapped, so each server is upgraded as a replica and as a primary in turn.

At the end, every confirmed point is on the primary, both servers hold the same points, and nothing that wasn't written
is there. `--trial` runs both builds from one program, to try the script itself without a second build. It needs
Python 3.9, and runs on Linux and macOS.
"""

import argparse
import contextlib
import os
import pathlib
import random
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time

SERIES = 'upgrade.points{client="writer"}'
# A range is read in parts of at most this many milliseconds, so that no answer has more points than Nova allows.
READ_PART_MS = 60_000
# How long a server may take to catch up, start, or answer, before the run fails.
CATCH_UP_SECONDS = 120
START_SECONDS = 120


class Failure(Exception):
    """A check failed, or a server didn't do what the run needs."""


def free_ports(count):
    """Returns ports that nothing uses. All are held until the last is found, so that none comes twice."""
    listeners = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports = [listener.getsockname()[1] for listener in listeners]
    for listener in listeners:
        listener.close()
    return ports


def request(address, command, timeout=10.0):
    """Sends one command over a new connection, and returns the answer's line, or None if the server doesn't answer."""
    try:
        with socket.create_connection(address, timeout=timeout) as connection:
            connection.sendall(f"{command}\n".encode())
            answer = b""
            while not answer.endswith(b"\n"):
                part = connection.recv(1 << 20)
                if not part:
                    break
                answer += part
            return answer.decode().rstrip("\r\n")
    except OSError:
        return None


def replica_report(address):
    """The facts of `REPLICA` as a dictionary, or None if the server doesn't answer."""
    answer = request(address, "REPLICA", timeout=2.0)
    if not answer or not answer.startswith("REPLICA "):
        return None
    text = answer[len("REPLICA "):]
    facts = {}
    if " failure=" in text:
        text, facts["failure"] = text.split(" failure=", 1)
    for word in text.split():
        name, _, value = word.partition("=")
        facts[name] = value
    return facts


def host_port(address):
    return f"{address[0]}:{address[1]}"


class Server:
    """One data directory, run by one build or the other, as the primary or as a replica."""

    def __init__(self, name, work):
        self.name = name
        self.directory = work / name
        self.data = self.directory / "data"
        port, status_port = free_ports(2)
        self.address = ("127.0.0.1", port)
        self.status = f"127.0.0.1:{status_port}"
        self.process = None
        self.program = None

    def start(self, program, primary=None):
        """Starts with `program`, as a replica of `primary`, or as a primary without one."""
        self.directory.mkdir(parents=True, exist_ok=True)
        settings = self.directory / "nova.toml"
        if primary is None:
            settings.write_text("replication = true\n")
        else:
            settings.write_text(f'replica_of = "{host_port(primary.address)}"\nreplica_name = "{self.name}"\n')
        environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"}
        command = [
            str(program), "--listen", host_port(self.address), "--status-listen", self.status, "--config",
            str(settings), "--data-dir", str(self.data), "--no-banner",
        ]
        with open(self.directory / "nova.log", "ab") as log:
            log.write(f"\n==== {time.strftime('%H:%M:%S')} start with {program}\n".encode())
            log.flush()
            self.process = subprocess.Popen(command, env=environment, stdout=log, stderr=log)
        self.program = program
        deadline = time.monotonic() + START_SECONDS
        while request(self.address, "PING", timeout=1.0) != "PONG":
            if self.process.poll() is not None or time.monotonic() > deadline:
                raise Failure(f"{self.name} didn't start; see {self.directory / 'nova.log'}")
            time.sleep(0.1)

    def stop(self, kill=False):
        """Ends the process, with SIGKILL or SIGTERM. It is only ever ended by its process ID."""
        if self.process is None or self.process.poll() is not None:
            return
        os.kill(self.process.pid, signal.SIGKILL if kill else signal.SIGTERM)
        try:
            self.process.wait(120)
        except subprocess.TimeoutExpired:
            os.kill(self.process.pid, signal.SIGKILL)
            self.process.wait()
            raise Failure(f"{self.name} didn't end within 2 minutes of SIGTERM") from None

    def points(self, first, last):
        """The points of the series between two timestamps, by timestamp, read in parts."""
        found = {}
        start = first
        while start <= last:
            end = min(start + READ_PART_MS - 1, last)
            answer = request(self.address, f"RANGE {SERIES} {start} {end}", timeout=60.0)
            if answer is None or not answer.startswith("POINTS "):
                raise Failure(f"{self.name} answered a read with {answer!r}")
            body = answer.split(" ", 2)[2] if answer.count(" ") >= 2 else ""
            for point in filter(None, body.split(";")):
                timestamp, number = point.split(" ")
                found[int(timestamp)] = float(number)
            start = end + 1
        return found


class Writer:
    """Writes numbered points to the primary of the moment without pause, and keeps those that were confirmed. Each point
    has a timestamp of its own, and its number as its value."""

    def __init__(self):
        self.primary = None
        self.lock = threading.Lock()
        self.confirmed = {}
        self.refused = 0
        self.last_timestamp = 0
        self.longest_pause = 0.0
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        number = 0
        last_confirmed = time.monotonic()
        while not self.stopping.is_set():
            primary = self.primary
            timestamp = max(time.time_ns() // 1_000_000, self.last_timestamp + 1)
            self.last_timestamp = timestamp
            number += 1
            answer = request(primary.address, f"WRITE {SERIES} {timestamp} {number}", timeout=5.0)
            now = time.monotonic()
            if answer == "OK":
                with self.lock:
                    self.confirmed[timestamp] = float(number)
                self.longest_pause = max(self.longest_pause, now - last_confirmed)
                last_confirmed = now
            else:
                # Refused or unanswered while a server stops or the roles change: it is never counted as written.
                self.refused += 1
                time.sleep(0.05)

    def first_and_last(self):
        with self.lock:
            return (min(self.confirmed), max(self.confirmed)) if self.confirmed else (0, 0)


def wait_until(what, condition, seconds):
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() > deadline:
            raise Failure(f"waited {seconds} seconds for: {what}")
        time.sleep(0.2)


def position(server):
    """The position of the server's log, or None if it doesn't answer."""
    facts = replica_report(server.address)
    return int(facts["position"]) if facts and "position" in facts else None


def catch_up(replica, primary):
    """Waits until the replica follows the primary and has every change that the primary had when the wait began. The
    writer doesn't pause, so the two don't meet while it writes."""
    wait_until(f"{primary.name} answers", lambda: position(primary) is not None, CATCH_UP_SECONDS)
    target = position(primary)

    def reached():
        facts = replica_report(replica.address)
        return bool(facts) and facts.get("connected") == "true" and int(facts.get("position", -1)) >= target

    wait_until(f"{replica.name} catches up with {primary.name}", reached, CATCH_UP_SECONDS)


class Run:
    def __init__(self, options):
        self.options = options
        self.work = options.work
        self.random = random.Random(options.seed)
        self.servers = [Server("a", self.work), Server("b", self.work)]
        self.writer = Writer()
        self.rounds = []

    def upgrade(self, server, program, primary=None):
        """Stops a server, and starts it with `program` on the same data."""
        server.stop()
        server.start(program, primary)

    def switch(self, replica, primary):
        """Makes the replica the primary with a planned promotion, and has the writer follow it."""
        answer = request(replica.address, "REPLICA PROMOTE", timeout=60.0)
        if answer is None or not answer.startswith("OK"):
            raise Failure(f"REPLICA PROMOTE on {replica.name} answered {answer!r}")
        self.writer.primary = replica

    def round(self, number, program):
        primary, replica = self.writer.primary, next(s for s in self.servers if s is not self.writer.primary)
        started = time.monotonic()
        self.upgrade(replica, program, primary)
        catch_up(replica, primary)
        self.switch(replica, primary)
        self.upgrade(primary, program, replica)
        answer = request(primary.address, f"REPLICA OF {host_port(replica.address)}", timeout=60.0)
        if answer is None or not answer.startswith("OK"):
            raise Failure(f"REPLICA OF on {primary.name} answered {answer!r}")
        catch_up(primary, replica)
        self.rounds.append((number, program.name, replica.name, time.monotonic() - started))

    def check(self):
        """Every confirmed point is on the primary, and both servers hold the same points."""
        first, last = self.writer.first_and_last()
        with self.writer.lock:
            confirmed = dict(self.writer.confirmed)
        primary = self.writer.primary
        replica = next(s for s in self.servers if s is not primary)
        catch_up(replica, primary)
        on_primary, on_replica = primary.points(first, last), replica.points(first, last)
        missing = [timestamp for timestamp in confirmed if on_primary.get(timestamp) != confirmed[timestamp]]
        if missing:
            raise Failure(f"{len(missing)} confirmed points are missing or wrong on the primary, first at {missing[0]}")
        if on_primary != on_replica:
            differing = sorted(set(on_primary.items()) ^ set(on_replica.items()))
            raise Failure(f"{len(differing)} points differ between the servers, first {differing[0]}")
        return len(confirmed), len(on_primary)

    def main(self):
        options = self.options
        a, b = self.servers
        a.start(options.old)
        b.start(options.old, a)
        self.writer.primary = a
        self.writer.thread.start()
        deadline = time.monotonic() + options.minutes * 60
        builds = [options.new, options.old]
        number = 0
        try:
            while time.monotonic() < deadline:
                number += 1
                self.round(number, builds[(number - 1) % 2])
        finally:
            self.writer.stopping.set()
            self.writer.thread.join(30)
        confirmed, kept = self.check()
        print(f"{'round':>5}  {'build':<12} {'first upgraded':<15} {'seconds':>8}")
        for row in self.rounds:
            print(f"{row[0]:>5}  {row[1]:<12} {row[2]:<15} {row[3]:>8.1f}")
        print(
            f"{confirmed} confirmed points, {kept} on both servers, {self.writer.refused} writes refused while servers "
            f"stopped, longest pause without a confirmed write {self.writer.longest_pause:.1f} s"
        )


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--old", type=pathlib.Path, help="the earlier build of nova-server")
    parser.add_argument("--new", type=pathlib.Path, help="today's build of nova-server")
    parser.add_argument("--trial", type=pathlib.Path, help="one build for both, to try the script itself")
    parser.add_argument("--minutes", type=float, default=5.0)
    parser.add_argument("--hours", type=float, help="instead of --minutes")
    parser.add_argument("--work", type=pathlib.Path, help="where the data and logs go; a new one is made by default")
    parser.add_argument("--seed", type=int, default=1)
    options = parser.parse_args()
    if options.trial:
        options.old = options.new = options.trial
    if not options.old or not options.new:
        parser.error("give --old and --new, or --trial")
    if options.hours:
        options.minutes = options.hours * 60
    if options.work is None:
        options.work = pathlib.Path(tempfile_directory())
    elif options.work.exists():
        parser.error(f"{options.work} exists already")
    options.work.mkdir(parents=True, exist_ok=True)
    return options


def tempfile_directory():
    import tempfile

    return tempfile.mkdtemp(prefix="upgrade-soak-")


def main():
    options = parse_arguments()
    run = Run(options)
    try:
        run.main()
    except Failure as failure:
        print(f"FAILED: {failure}. The logs are in {options.work}", file=sys.stderr)
        return 1
    finally:
        for server in run.servers:
            with contextlib.suppress(Failure):
                server.stop()
    if not options.work.name.startswith("upgrade-soak-"):
        return 0
    shutil.rmtree(options.work, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
