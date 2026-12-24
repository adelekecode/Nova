#!/usr/bin/env python3
"""Runs three voters of automatic failover (RFC 0026), each in a network namespace of its own, and cuts, loses and
restores the links between them, while clients write to all three without pause.

    sudo python3 scripts/partition.py target/release/nova-server

The clients reach every server at all times: only the links between the servers fail. The checks, at the end:

- Two servers never confirm writes at the same moment. A server whose lease ended confirms nothing more, and another
  one is elected only after the voters' extra second. So no server may confirm a write that was sent after another
  one confirmed a write, and answer it within a second of that.
- Every confirmed write is on the last primary, or in a file in `replaced/` of the server that confirmed it, which
  that server writes when it follows the new primary. Nothing is dropped silently.
- A server that was replaced follows the new primary by itself, without `REPLICA OF`, once the links are well again:
  it sets aside what only it had, and gets a copy if it needs one.
- A primary cut off from the others is replaced in less than 7 seconds, as RFC 0026 promises with the default lease.
  Links to only one voter, or between the replicas and the primary alone, change nothing, not even the term.
- Once all links are well again, there is exactly one primary, and it confirms writes.

It needs Linux, root, `ip`, `iptables`, and Python 3.11. With `--trial`, it runs the servers on 127.0.0.1 without
namespaces and cuts nothing, to try the script itself on any system: then only the checks of the writes apply.
"""

import argparse
import os
import pathlib
import random
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

PORT = 7400
BRIDGE = "nova-br"
SUBNET = "10.77.0"
# The client side, in the namespace of the script.
HOST_ADDRESS = f"{SUBNET}.1"
# Timestamps of each writer begin at its own base, so that a point says which server it was written to.
BASE = 1_000_000_000
SERIES = "cpu"
GOAL_SECONDS = 7.0
# After a voter confirmed a lease, it votes for nobody else for the lease and this long.
EXTRA_SECONDS = 1.0
READ_CHUNK = 5_000
# What `REPLICA` says of failover: who a server takes for the primary, whom it waits for, and why the voters refused it.
FAILOVER_FACTS = ("role", "failover_term", "failover_failing", "failover_waits_for", "failover_refused", "failure")
# What `REPLICA` says of a server that doesn't follow the new primary by itself.
REJOIN_FACTS = ("role", "primary", "connected", "rejoin_failing", "rejoin_next_try_ms", "copy_needs_bytes",
                "copy_free_bytes", "copy_next_try_ms", "replaced_changes", "failure")
# How often the facts are read during a cut.
SAMPLE_SECONDS = 0.5


class Failure(Exception):
    pass


def run(*command, check=True):
    done = subprocess.run(command, capture_output=True, text=True)
    if check and done.returncode != 0:
        # A feature that the runner's kernel or iptables lacks shows only here.
        output = (done.stderr.strip() or done.stdout.strip() or "nothing").replace("\n", "\n    ")
        raise Failure(f"`{' '.join(command)}` failed with exit code {done.returncode}, and printed:\n    {output}")
    return done


class Releases:
    """Notes when a server says in its log that it gives up its lease early, as a primary whose disk hangs does. The
    voters may then elect another at once, without waiting for the lease and the extra second."""

    MARK = "gives up its lease"

    def __init__(self, servers, stopping):
        self.servers = servers
        self.stopping = stopping
        self.seen = [[] for _ in servers]
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self.watch, daemon=True)

    def watch(self):
        offsets = [0] * len(self.servers)
        while not self.stopping.wait(0.05):
            for voter, server in enumerate(self.servers):
                path = server.directory / "nova.log"
                try:
                    with open(path, "rb") as log:
                        log.seek(offsets[voter])
                        lines = log.read().split(b"\n")
                except OSError:
                    continue
                # The last part may be a line that isn't complete yet.
                offsets[voter] += sum(len(line) + 1 for line in lines[:-1])
                if any(self.MARK.encode() in line for line in lines[:-1]):
                    with self.lock:
                        self.seen[voter].append(time.monotonic())

    def between(self, voter, start, end):
        """Whether the voter gave up its lease between two moments, seen in its log a little later."""
        with self.lock:
            return any(start - 0.1 <= at <= end + 1.0 for at in self.seen[voter])


class Network:
    """Three namespaces on a bridge. The script's own namespace has the address that clients use."""

    def __init__(self, count, trial):
        self.count = count
        self.trial = trial
        self.addresses = [f"127.0.0.1:{PORT + 10 + i}" for i in range(count)] if trial else [
            f"{SUBNET}.{11 + i}:{PORT}" for i in range(count)
        ]
        self.netem = False

    def ip(self, voter):
        return self.addresses[voter].rsplit(":", 1)[0]

    def namespace(self, voter):
        return f"nova{voter}"

    def create(self):
        if self.trial:
            return
        self.remove()
        run("ip", "link", "add", BRIDGE, "type", "bridge")
        run("ip", "addr", "add", f"{HOST_ADDRESS}/24", "dev", BRIDGE)
        run("ip", "link", "set", BRIDGE, "up")
        # Docker sets the policy of FORWARD to DROP, and with br_netfilter, bridged packets pass that chain.
        run("iptables", "-I", "FORWARD", "-i", BRIDGE, "-o", BRIDGE, "-j", "ACCEPT")
        for voter in range(self.count):
            namespace = self.namespace(voter)
            run("ip", "netns", "add", namespace)
            run("ip", "link", "add", f"{namespace}h", "type", "veth", "peer", "name", "eth0", "netns", namespace)
            run("ip", "link", "set", f"{namespace}h", "master", BRIDGE, "up")
            run("ip", "-n", namespace, "addr", "add", f"{self.ip(voter)}/24", "dev", "eth0")
            run("ip", "-n", namespace, "link", "set", "eth0", "up")
            run("ip", "-n", namespace, "link", "set", "lo", "up")
        # Delays are optional: some kernels lack the module for them.
        self.netem = run("ip", "netns", "exec", self.namespace(0), "tc", "qdisc", "replace", "dev", "eth0", "root",
                         "netem", "delay", "0ms", check=False).returncode == 0
        if self.netem:
            for voter in range(self.count):
                self.exec(voter, "tc", "qdisc", "del", "dev", "eth0", "root", check=False)

    def remove(self):
        if self.trial:
            return
        for voter in range(self.count):
            run("ip", "netns", "del", self.namespace(voter), check=False)
            run("ip", "link", "del", f"{self.namespace(voter)}h", check=False)
        run("iptables", "-D", "FORWARD", "-i", BRIDGE, "-o", BRIDGE, "-j", "ACCEPT", check=False)
        run("ip", "link", "del", BRIDGE, check=False)

    def exec(self, voter, *command, check=True):
        return run("ip", "netns", "exec", self.namespace(voter), *command, check=check)

    def prefix(self, voter):
        return [] if self.trial else ["ip", "netns", "exec", self.namespace(voter)]

    def drop(self, sender, receiver, per_cent=100):
        """Packets from one voter to another are lost, all of them or some at random."""
        if self.trial:
            return
        chance = [] if per_cent >= 100 else ["-m", "statistic", "--mode", "random", "--probability",
                                             f"{per_cent / 100:.2f}"]
        self.exec(sender, "iptables", "-A", "OUTPUT", "-d", self.ip(receiver), *chance, "-j", "DROP")

    def cut(self, first, second):
        self.drop(first, second)
        self.drop(second, first)

    def delay(self, milliseconds):
        if self.trial or not self.netem:
            return
        for voter in range(self.count):
            self.exec(voter, "tc", "qdisc", "replace", "dev", "eth0", "root", "netem", "delay", f"{milliseconds}ms",
                      f"{milliseconds}ms")

    def heal(self):
        if self.trial:
            return
        for voter in range(self.count):
            self.exec(voter, "iptables", "-F", "OUTPUT")
            if self.netem:
                self.exec(voter, "tc", "qdisc", "del", "dev", "eth0", "root", check=False)


def request(address, command, timeout=5.0):
    host, port = address.rsplit(":", 1)
    try:
        with socket.create_connection((host, int(port)), timeout=timeout) as connection:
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


def replica_report(address, timeout=2.0):
    """The facts of `REPLICA` as a dictionary, or None if the server doesn't answer."""
    answer = request(address, "REPLICA", timeout=timeout)
    if not answer or not answer.startswith("REPLICA "):
        return None
    facts = {}
    text = answer[len("REPLICA "):]
    if " failure=" in text:
        text, facts["failure"] = text.split(" failure=", 1)
    for word in text.split():
        name, _, value = word.partition("=")
        facts[name] = value
    return facts


class Server:
    def __init__(self, network, voter, program, work, witness):
        self.network = network
        self.voter = voter
        self.program = program
        self.directory = work / f"voter{voter}"
        self.data = self.directory / "data"
        self.address = network.addresses[voter]
        self.witness = witness
        self.process = None

    def settings(self):
        voters = ", ".join(f'"{address}"' for address in self.network.addresses)
        if self.voter == 0:
            role = "replication = true\n"
        elif self.witness:
            role = "witness = true\n"
        else:
            role = f'replica_of = "{self.network.addresses[0]}"\nreplica_name = "voter{self.voter}"\n'
        return (
            f"{role}failover = \"on\"\nvoters = [{voters}]\n"
            # The links between the namespaces are unencrypted on purpose: they are on one machine.
            "primary_allow_unencrypted = true\nvoters_allow_unencrypted = true\n"
        )

    def start(self):
        self.directory.mkdir(parents=True, exist_ok=True)
        settings = self.directory / "nova.toml"
        settings.write_text(self.settings())
        environment = os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true", "NOVA_MAX_NEW_SERIES_PER_SECOND": "0"}
        log = open(self.directory / "nova.log", "ab")
        command = self.network.prefix(self.voter) + [
            str(self.program), "--listen", self.address, "--config", str(settings), "--data-dir", str(self.data),
            "--no-banner",
        ]
        self.process = subprocess.Popen(command, env=environment, stdout=log, stderr=log)
        deadline = time.monotonic() + 60
        while request(self.address, "PING", timeout=1.0) != "PONG":
            if self.process.poll() is not None or time.monotonic() > deadline:
                raise Failure(f"voter {self.voter} didn't start; see {self.directory / 'nova.log'}")
            time.sleep(0.1)

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()

    def timestamps(self, last):
        """The timestamps in the series, in the ranges that the writers use, read in parts."""
        found = set()
        for writer in range(self.network.count):
            start = BASE * (writer + 1)
            end = start + last[writer]
            while start <= end:
                stop = min(start + READ_CHUNK - 1, end)
                answer = request(self.address, f"RANGE {SERIES} {start} {stop}", timeout=30.0)
                if answer is None or not answer.startswith("POINTS "):
                    raise Failure(f"voter {self.voter} answered a read with {answer!r}")
                body = answer.split(" ", 2)[2] if answer.count(" ") >= 2 else ""
                found.update(int(point.split(" ", 1)[0]) for point in body.split(";") if point)
                start = stop + 1
        return found

    def set_aside(self):
        """The timestamps of the writes in its `replaced/` files."""
        found = set()
        directory = self.data / "replaced"
        for path in sorted(directory.glob("*.changes")) if directory.exists() else []:
            printed = run(str(self.program), "changes", str(path), check=False)
            if printed.returncode != 0:
                raise Failure(f"`nova-server changes {path}` failed: {printed.stderr.strip()}")
            found.update(int(match) for match in re.findall(rf"^WRITE {SERIES} (-?\d+) ", printed.stdout, re.M))
        return found


class Writer:
    """Writes to one server without pause, on one connection while it lasts, and notes every confirmed write."""

    def __init__(self, voter, address, stopping):
        self.voter = voter
        self.address = address
        self.stopping = stopping
        self.confirmed = []
        self.answers = {}
        self.next = 0
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def run(self):
        connection = None
        reader = None
        while not self.stopping.is_set():
            if connection is None:
                host, port = self.address.rsplit(":", 1)
                try:
                    connection = socket.create_connection((host, int(port)), timeout=1.0)
                    reader = connection.makefile("rb")
                except OSError:
                    connection = None
                    time.sleep(0.02)
                    continue
            timestamp = BASE * (self.voter + 1) + self.next
            # A write that got no answer may still be confirmed later, so its timestamp is never used again.
            self.next += 1
            sent = time.monotonic()
            try:
                connection.sendall(f"WRITE {SERIES} {timestamp} 1.5\n".encode())
                answer = reader.readline().decode().rstrip("\r\n")
            except OSError:
                answer = ""
            answered = time.monotonic()
            if not answer:
                connection.close()
                connection = None
                continue
            code = "OK" if answer == "OK" else answer.split(" ", 2)[1] if answer.startswith("ERR ") else answer
            with self.lock:
                self.answers[code] = self.answers.get(code, 0) + 1
                if answer == "OK":
                    self.confirmed.append((timestamp, sent, answered))
            time.sleep(0.005 if answer == "OK" else 0.02)
        if connection:
            connection.close()

    def snapshot(self):
        with self.lock:
            return list(self.confirmed)


class Cluster:
    def __init__(self, options, work):
        self.options = options
        self.network = Network(3, options.trial)
        witness = not options.no_witness
        self.servers = [Server(self.network, voter, options.nova_server.resolve(), work, witness and voter == 2)
                        for voter in range(3)]
        self.stopping = threading.Event()
        self.writers = [Writer(voter, server.address, self.stopping) for voter, server in enumerate(self.servers)]
        self.failures = []
        self.random = random.Random(options.seed)
        self.releases = Releases(self.servers, self.stopping)

    def data_voters(self):
        return [server.voter for server in self.servers if not server.witness]

    def reports(self):
        return [replica_report(server.address) for server in self.servers]

    def primary(self):
        """The voter that says it is the primary, if exactly one does."""
        primaries = [voter for voter, report in enumerate(self.reports()) if report and report.get("role") == "primary"]
        return primaries[0] if len(primaries) == 1 else None

    def terms(self):
        return [int(report["failover_term"]) if report and "failover_term" in report else None
                for report in self.reports()]

    def confirmed_by(self, voter, after):
        return [write for write in self.writers[voter].snapshot() if write[1] > after]

    def wait(self, what, seconds, condition):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            result = condition()
            # Voter 0 is a result too.
            if result is not None and result is not False and result != []:
                return result
            time.sleep(0.1)
        raise Failure(f"waited {seconds} s for {what}")

    def fail(self, text):
        print(f"FAILED: {text}", flush=True)
        self.failures.append(text)

    def settle(self, title):
        """Heals every link, and waits until one primary confirms writes and every other data voter follows it."""
        self.network.heal()
        primary = self.wait(f"one primary after {title}", 60, self.primary)
        since = time.monotonic()
        self.wait(f"a confirmed write on the primary after {title}", 30,
                  lambda: self.confirmed_by(primary, since))
        for voter in self.data_voters():
            if voter != primary:
                self.follows_by_itself(title, voter, primary, since)
        return primary

    def follows_by_itself(self, title, voter, primary, since):
        """Waits until `voter` follows `primary` without help, as a server that was replaced does with failover on,
        also when it needs a copy first. Says why if it doesn't."""
        report = replica_report(self.servers[voter].address) or {}
        was = report.get("role")
        try:
            self.wait(f"voter {voter} to follow voter {primary} by itself after {title}", 180,
                      lambda: self.follows(voter))
        except Failure:
            report = replica_report(self.servers[voter].address) or {}
            facts = {name: report[name] for name in REJOIN_FACTS if name in report}
            raise Failure(f"voter {voter} doesn't follow voter {primary} by itself after {title}: {facts}") from None
        if was == "replaced":
            report = replica_report(self.servers[voter].address) or {}
            files, copies = report.get("replaced_changes", "0"), report.get("copies", "0")
            print(f"{title}: voter {voter}, which was replaced, follows voter {primary} by itself "
                  f"{time.monotonic() - since:.1f} s after the links were well, with {files} files of its own changes "
                  f"and {copies} copies", flush=True)

    def follows(self, voter):
        report = replica_report(self.servers[voter].address) or {}
        # Writes go on, so it is rarely exactly where the primary is.
        return (report.get("role") == "replica" and report.get("connected") == "true"
                and int(report.get("behind_changes", "-1")) in range(0, 1_000) and "fits_primary" not in report)

    def cut_off(self, title, cut, expect_takeover, seconds):
        """Applies a cut, and checks whether another server took over, and how fast. With `None` for
        `expect_takeover`, either is right, and only the checks of the writes apply."""
        before = self.primary()
        if before is None:
            raise Failure(f"no single primary before: {title}")
        terms = self.terms()
        print(f"{title}: the primary is voter {before}, terms {terms}", flush=True)
        self.show_lag(title, before)
        started = time.monotonic()
        cut(before)
        seen = self.sample_failover(started + seconds)
        others = [voter for voter in self.data_voters() if voter != before]
        firsts = [write[2] for voter in others for write in self.confirmed_by(voter, started)]
        if self.network.trial or expect_takeover is None:
            pass
        elif expect_takeover:
            if not firsts:
                self.fail(f"{title}: nobody took over within {seconds} s")
                self.show_seen(title, seen)
            else:
                taken = min(firsts) - started
                print(f"{title}: a write was confirmed by another voter after {taken:.2f} s", flush=True)
                if taken >= GOAL_SECONDS:
                    self.fail(f"{title}: taking over took {taken:.2f} s, not less than {GOAL_SECONDS} s")
                    self.show_seen(title, seen)
        else:
            if firsts:
                self.fail(f"{title}: another voter confirmed writes")
            if not self.confirmed_by(before, started + seconds / 2):
                self.fail(f"{title}: the primary stopped confirming writes")
            after = self.terms()
            if after != terms:
                self.fail(f"{title}: the terms changed from {terms} to {after}")
        self.show_failover(title)
        self.settle(title)

    def failover_facts(self, timeout=2.0):
        """What `REPLICA` says of failover on each data voter, as a dictionary for each, or None for no answer."""
        found = {}
        for voter in self.data_voters():
            facts = replica_report(self.servers[voter].address, timeout)
            found[voter] = None if facts is None else {name: facts[name] for name in FAILOVER_FACTS if name in facts}
        return found

    def show_failover(self, title):
        """Prints what each data voter says of failover, before the links heal."""
        parts = []
        for voter, facts in self.failover_facts().items():
            text = "no answer" if facts is None else " ".join(f"{name}={value}" for name, value in facts.items())
            parts.append(f"voter {voter}: {text}")
        print(f"{title}: at the end, " + "; ".join(parts), flush=True)

    def sample_failover(self, until):
        """Waits until `until`, and meanwhile reads the failover facts of each data voter. Returns, for each, the
        refusals and failures that it reported, with when they were first seen, since a server that takes over late
        no longer shows why it didn't earlier."""
        seen = {voter: [] for voter in self.data_voters()}
        started = time.monotonic()
        while True:
            left = until - time.monotonic()
            if left <= 0:
                return seen
            sampled = time.monotonic()
            for voter, facts in self.failover_facts(timeout=max(0.1, min(1.0, left))).items():
                if not facts:
                    continue
                for name in ("failover_refused", "failure"):
                    value = facts.get(name)
                    if value and all(old != (name, value) for _, old in seen[voter]):
                        seen[voter].append((sampled - started, (name, value)))
                if facts.get("failover_failing") == "true" and all(old[0] != "failover_failing"
                                                                    for _, old in seen[voter]):
                    seen[voter].append((sampled - started, ("failover_failing", "true")))
            time.sleep(max(0.0, min(SAMPLE_SECONDS - (time.monotonic() - sampled), until - time.monotonic())))

    def show_seen(self, title, seen):
        """Prints the refusals and failures seen during a cut, for a takeover that didn't come or came late."""
        for voter, found in seen.items():
            if not found:
                print(f"{title}: voter {voter} reported no refusal or failure during the cut", flush=True)
            for at, (name, value) in found:
                print(f"{title}: voter {voter} after {at:.1f} s: {name}={value}", flush=True)

    def show_lag(self, title, primary):
        """Prints how far each replica is behind the primary just before the cut, since that decides how many
        confirmed writes a takeover can set aside."""
        facts = replica_report(self.servers[primary].address) or {}
        parts = [f"primary at {facts.get('position', '?')}"]
        for voter in self.data_voters():
            if voter == primary:
                continue
            facts = replica_report(self.servers[voter].address) or {}
            parts.append(
                f"voter {voter} at {facts.get('position', '?')}, {facts.get('behind_changes', '?')} changes "
                f"and {facts.get('behind_ms', '?')} ms behind, connected={facts.get('connected', '?')}"
            )
        print(f"{title}: before the cut, " + "; ".join(parts), flush=True)

    def scenarios(self):
        count = self.network.count

        def others(primary):
            return [voter for voter in range(count) if voter != primary]

        def from_all(primary):
            for voter in others(primary):
                self.network.cut(primary, voter)

        def from_one(primary):
            # The witness, or the other replica: either way the primary keeps a majority.
            self.network.cut(primary, others(primary)[-1])

        def replica_from_primary(primary):
            for voter in self.data_voters():
                if voter != primary:
                    self.network.cut(primary, voter)

        def outgoing(primary):
            for voter in others(primary):
                self.network.drop(primary, voter)

        def incoming(primary):
            for voter in others(primary):
                self.network.drop(voter, primary)

        cut_seconds = self.options.cut_seconds
        self.cut_off("cut off from all", from_all, True, cut_seconds)
        self.cut_off("cut off from one voter", from_one, False, cut_seconds)
        if len(self.data_voters()) == 2:
            # The replica can't reach the primary, but the witness can: it must not raise the term again and again.
            self.cut_off("the replica cut off from the primary", replica_from_primary, False, cut_seconds)
        self.cut_off("nothing from the primary arrives", outgoing, True, cut_seconds)
        # Its heartbeats still arrive, until TCP gives up on connections whose acknowledgements are lost, so whether a
        # replica takes over depends on TCP. The primary must stop confirming writes either way.
        self.cut_off("nothing arrives at the primary", incoming, None, cut_seconds)

        print(f"lossy links: {self.options.loss} % of packets between voters lost for {cut_seconds * 2} s", flush=True)
        for sender in range(count):
            for receiver in others(sender):
                self.network.drop(sender, receiver, self.options.loss)
        self.network.delay(20)
        time.sleep(cut_seconds * 2)
        self.show_failover("lossy links")
        self.settle("lossy links")

        print(f"flapping links for {self.options.flap_seconds} s, seed {self.options.seed}", flush=True)
        end = time.monotonic() + self.options.flap_seconds
        pairs = [(first, second) for first in range(count) for second in range(first + 1, count)]
        while time.monotonic() < end:
            self.network.heal()
            for first, second in pairs:
                choice = self.random.random()
                if choice < 0.3:
                    self.network.cut(first, second)
                elif choice < 0.4:
                    self.network.drop(first, second)
                elif choice < 0.5:
                    self.network.drop(first, second, self.options.loss)
                    self.network.drop(second, first, self.options.loss)
            time.sleep(self.random.uniform(0.5, 3.0))
        self.show_failover("flapping links")
        self.settle("flapping links")

    def check_one_writer_at_a_time(self, writes):
        """Two servers never hold a lease at the same moment.

        A write is confirmed at some moment between when it was sent and when its answer came. Say Y confirmed a write
        at c, and X confirmed one later, at c'. Y held a lease at c, from a round that the voters confirmed at most a
        lease earlier, and they vote for nobody else for the lease and the extra second after that. So X can only be
        primary in a newer term, which begins after c plus the extra second, and an older term of X had ended before Y's
        began. A write of X that was sent after a write of Y was answered, and was answered itself less than the extra
        second after that write of Y was sent, is a moment with two primaries.

        A server that gives up its lease early, which its log says, may be followed by another one at once.
        """
        excused = 0
        for voter, own in enumerate(writes):
            for other, theirs in enumerate(writes):
                if other == voter or not theirs:
                    continue
                theirs = sorted(theirs, key=lambda write: write[2])
                answered = [write[2] for write in theirs]
                # The latest sending among the writes answered so far.
                latest_sent = []
                for write in theirs:
                    latest_sent.append(max(write[1], latest_sent[-1]) if latest_sent else write[1])
                for timestamp, sent, done in own:
                    # How many of the other's writes were answered before this one was sent.
                    low, high = 0, len(answered)
                    while low < high:
                        middle = (low + high) // 2
                        if answered[middle] < sent:
                            low = middle + 1
                        else:
                            high = middle
                    if low and done < latest_sent[low - 1] + EXTRA_SECONDS:
                        if self.releases.between(other, latest_sent[low - 1], done):
                            # The voters needn't wait after a lease that was given up.
                            excused += 1
                            continue
                        self.fail(f"voter {voter} confirmed {timestamp} while voter {other} could still hold a lease: "
                                  f"answered {done - latest_sent[low - 1]:.3f} s after a write to voter {other} was "
                                  f"sent, which was answered before {timestamp} was sent")
                        return
        if excused:
            print(f"{excused} writes confirmed within the extra second after another server gave up its lease",
                  flush=True)

    def check_nothing_lost(self, writes, primary, settled):
        last = [max((write[0] - BASE * (voter + 1) for write in own), default=0) for voter, own in enumerate(writes)]
        on_primary = self.servers[primary].timestamps(last)
        kept = 0
        for voter, own in enumerate(writes):
            missing = [write[0] for write in own if write[0] not in on_primary]
            if not missing:
                continue
            aside = self.servers[voter].set_aside()
            lost = [timestamp for timestamp in missing if timestamp not in aside]
            kept += len(missing) - len(lost)
            if lost:
                # After a failure, a replaced server may not have been brought back, so nothing was set aside yet.
                unsure = "" if settled else " (the cluster didn't settle, so they may still be on that voter)"
                self.fail(f"{len(lost)} writes that voter {voter} confirmed are neither on the primary nor set aside, "
                          f"such as {lost[:5]}{unsure}")
        confirmed = sum(len(own) for own in writes)
        print(f"{confirmed} writes confirmed, {kept} of them only in files in replaced/", flush=True)

    def run(self):
        self.network.create()
        for server in self.servers:
            server.start()
        self.wait("one primary", 60, self.primary)
        self.releases.thread.start()
        for writer in self.writers:
            writer.thread.start()
        # Once clients write, the writes are checked whatever happens.
        primary, settled = None, False
        try:
            self.settle("the start")
            self.scenarios()
            primary, settled = self.settle("the end"), True
            time.sleep(2)
        except Failure as error:
            self.fail(str(error))
            primary = self.primary()
        finally:
            self.stopping.set()
            for writer in self.writers:
                writer.thread.join(10)
        writes = [writer.snapshot() for writer in self.writers]
        for voter, writer in enumerate(self.writers):
            print(f"voter {voter}: answers {dict(sorted(writer.answers.items()))}", flush=True)
        self.check_one_writer_at_a_time(writes)
        if primary is None:
            self.fail("no single primary was left to read from, so the check that nothing was lost couldn't be done")
        else:
            self.check_nothing_lost(writes, primary, settled)

    def stop(self):
        self.stopping.set()
        for server in self.servers:
            server.stop()
        self.network.remove()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("nova_server", type=pathlib.Path)
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data and the logs")
    parser.add_argument("--no-witness", action="store_true", help="three servers with data instead of two and a witness")
    parser.add_argument("--cut-seconds", type=float, default=15, help="how long each cut lasts")
    parser.add_argument("--flap-seconds", type=float, default=120, help="how long the links change at random")
    parser.add_argument("--loss", type=int, default=30, help="the share of packets that lossy links lose, in per cent")
    parser.add_argument("--seed", type=int, default=None, help="for the random links, to repeat a run")
    parser.add_argument("--trial", action="store_true", help="on 127.0.0.1, without namespaces, and without cuts")
    options = parser.parse_args()
    if options.seed is None:
        options.seed = random.randrange(1 << 32)
    if not options.trial:
        if sys.platform != "linux" or os.geteuid() != 0:
            sys.exit("This needs Linux and root, or --trial.")
        for tool in ("ip", "iptables"):
            if shutil.which(tool) is None:
                sys.exit(f"This needs `{tool}`.")
    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-partition-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    print(f"Data and logs: {work}; seed {options.seed}", flush=True)

    cluster = Cluster(options, work)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    try:
        cluster.run()
    except Failure as error:
        cluster.fail(str(error))
    finally:
        cluster.stop()
    if cluster.failures:
        print(f"{len(cluster.failures)} failures; repeat with --seed {options.seed}", flush=True)
        sys.exit(1)
    print("Passed", flush=True)


if __name__ == "__main__":
    main()
