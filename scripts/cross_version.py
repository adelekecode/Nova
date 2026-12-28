#!/usr/bin/env python3
"""Runs two real builds of `nova-server` side by side as voters of automatic failover (RFC 0026), and checks that
they work together and that each says clearly what it can't do. It needs no root and runs on macOS and Linux:

    scripts/previous_main.sh /tmp/previous
    cargo build --release --locked --manifest-path /tmp/previous/Cargo.toml --target-dir /tmp/previous-target \\
        -p nova-server
    cargo build --release --locked -p nova-server
    python3 scripts/cross_version.py --old /tmp/previous-target/release/nova-server --new target/release/nova-server \\
        --work /var/tmp/cross-version

Each scenario starts three fresh voters on 127.0.0.1: two servers with data and a witness, with failover on. Points
are written to the primary of the moment, and every confirmed one has to be on each server with data at the end of the
scenario, which a server that was replaced follows by itself.

- **Old primary, new replica.** The replica of today's build follows the earlier primary. `REPLICA PROMOTE` makes it
  the primary, and the earlier server follows it by itself. Then `REPLICA PROMOTE` on the earlier server hands back.
- **New primary, old replica.** The same, the other way round.
- **Takeover from the old build**, and **from the new one**: the primary ends with SIGKILL, and the replica of the other
  build takes writes within `--takeover-seconds`. The old primary starts again with its build and follows by itself.
- **Terms far ahead.** As after many elections that nobody won, the voters' term in `VOTES` is raised far above the
  data, and the group of today's build gets a primary by itself, which stores its terms as version 3 of
  `REPLICATION`. An earlier build that doesn't know that version has to refuse to start on that data, with a text that
  says it is from a newer version, rather than read it wrong, and a replica of it has to be told to upgrade with
  `REPLICATION_VERSION`. One that knows it, as the previous main does once this version is merged, has to start and
  follow with every confirmed point instead, and so does a replica of it. The output says which was checked.

A failed scenario keeps its directories with each server's log in `--work`; one that passed is deleted. `--trial` runs
today's build as both, to try the script itself: the checks that need two versions are skipped then. It needs Python
3.9.
"""

import argparse
import os
import pathlib
import shutil
import signal
import struct
import subprocess
import sys
import time
import zlib

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import partition  # noqa: E402
from partition import Failure, replica_report, request  # noqa: E402

SERIES = "cpu"
# `VOTES`: a header of 12 bytes, then the stream, the checksum of the voters, the term, its ID and the vote.
VOTES_HEADER = 12
VOTES_TERM = VOTES_HEADER + 16 + 32
# How far the voters' term is raised, as after many elections that nobody won: more than one term may rise at once in
# builds before version 3 of the replication protocol.
FAR = 5_000
# The version of `REPLICATION` that a build writes for terms that rose that far.
FAR_TERMS_STATE = 3


class Server(partition.Server):
    """A voter that runs the build it is given, which may change between starts."""

    def run(self, program):
        self.program = program
        self.start()

    def kill(self):
        if self.process and self.process.poll() is None:
            self.process.send_signal(signal.SIGKILL)
            self.process.wait()

    def log(self):
        path = self.directory / "nova.log"
        return path.read_text(errors="replace") if path.exists() else ""


class Scenario:
    def __init__(self, title, options, work):
        self.title = title
        self.options = options
        self.work = work / title.replace(" ", "-").replace(",", "")
        shutil.rmtree(self.work, ignore_errors=True)
        self.network = partition.Network(3, True)
        self.servers = [Server(self.network, voter, None, self.work, voter == 2) for voter in range(3)]
        self.extra = []
        self.confirmed = []
        self.next = 1

    def say(self, text):
        print(f"{self.title}: {text}", flush=True)

    def wait(self, what, seconds, condition):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            result = condition()
            if result is not None and result is not False:
                return result
            time.sleep(0.1)
        facts = [replica_report(server.address) for server in self.servers]
        raise Failure(f"{self.title}: waited {seconds} s for {what}; REPLICA says {facts}")

    def primary(self):
        """The server with data that takes a write now, if one does."""
        for voter in (0, 1):
            server = self.servers[voter]
            if server.process and server.process.poll() is None and self.write_one(server) == "OK":
                return voter
        return None

    def write_one(self, server):
        timestamp = self.next
        answer = request(server.address, f"WRITE {SERIES} {timestamp} 1.5", timeout=2.0)
        if answer == "OK":
            self.confirmed.append(timestamp)
        # A write without an answer may still be confirmed later, so its timestamp is never used again.
        self.next += 1
        return answer

    def write(self, voter, count=50):
        server = self.servers[voter]
        for _ in range(count):
            answer = self.write_one(server)
            if answer != "OK":
                raise Failure(f"{self.title}: voter {voter} refused a write: {answer!r}")

    def points(self, voter):
        return self.points_of(self.servers[voter])

    def points_of(self, server):
        answer = request(server.address, f"RANGE {SERIES} 0 {self.next}", timeout=30.0)
        if answer is None or not answer.startswith("POINTS "):
            raise Failure(f"{self.title}: {server.address} answered a read with {answer!r}")
        body = answer.split(" ", 2)[2] if answer.count(" ") >= 2 else ""
        return {int(point.split(" ", 1)[0]) for point in body.split(";") if point}

    def follows(self, voter, primary):
        """Waits until `voter` follows `primary` by itself and holds every confirmed point."""
        def caught_up():
            report = replica_report(self.servers[voter].address) or {}
            return (report.get("role") == "replica" and report.get("connected") == "true"
                    and set(self.confirmed) <= self.points(voter))
        self.wait(f"voter {voter} to follow voter {primary} with every confirmed point", 60, caught_up)

    def check(self):
        for voter in (0, 1):
            missing = sorted(set(self.confirmed) - self.points(voter))
            if missing:
                raise Failure(f"{self.title}: voter {voter} lacks {len(missing)} confirmed points, "
                              f"the first {missing[:5]}")
        self.say(f"{len(self.confirmed)} confirmed points are on both servers with data")

    def start(self, programs):
        for server, program in zip(self.servers, programs):
            server.run(program)
        primary = self.wait("a primary", 30, self.primary)
        if primary != 0:
            raise Failure(f"{self.title}: voter {primary} took writes before voter 0, the primary of the settings")
        self.write(0)
        self.follows(1, 0)

    def promote(self, voter, other):
        answer = request(self.servers[voter].address, "REPLICA PROMOTE", timeout=60.0)
        if answer is None or not answer.startswith("OK"):
            raise Failure(f"{self.title}: REPLICA PROMOTE on voter {voter} answered {answer!r}")
        self.wait(f"voter {voter} to take writes after REPLICA PROMOTE", 30, lambda: self.primary() == voter)
        self.write(voter)
        self.follows(other, voter)
        self.say(f"voter {voter} took over by REPLICA PROMOTE, and voter {other} follows it by itself")

    def take_over(self, programs):
        self.servers[0].kill()
        killed = time.monotonic()
        self.wait("voter 1 to take writes after the primary ended", self.options.takeover_seconds,
                  lambda: self.primary() == 1)
        self.say(f"voter 1 took writes {time.monotonic() - killed:.1f} s after the primary ended")
        self.write(1)
        self.servers[0].run(programs[0])
        self.follows(0, 1)
        self.say("the old primary started again and follows by itself")

    def stop(self):
        for server in self.servers + self.extra:
            server.stop()

    def far_terms(self, old, new):
        self.start([new, new, new])
        self.stop()
        for server in self.servers:
            raise_votes(server.data / "VOTES", FAR)
        for server in self.servers:
            server.run(new)
        primary = self.wait("a primary after the terms rose far", 30, self.primary)
        self.write(primary)
        other = 1 - primary
        self.follows(other, primary)
        version = state_version(self.servers[primary].data)
        if version != FAR_TERMS_STATE:
            raise Failure(f"{self.title}: the primary wrote version {version} of REPLICATION, "
                          f"not {FAR_TERMS_STATE}")
        term = int((replica_report(self.servers[primary].address) or {}).get("failover_term", "0"))
        self.say(f"voter {primary} took over in term {term} and wrote version {version} of REPLICATION")
        self.check()
        if self.options.trial:
            self.say("--trial: the checks of the earlier build are skipped")
            return
        # The earlier build either refuses this data, with a text that says why, or, once it knows version 3 too,
        # follows with every confirmed point. Which one is decided by what it does, not by which build it is.
        self.servers[other].stop()
        refusal = start_on_data(old, self.servers[other])
        if refusal is None:
            self.follows(other, primary)
            self.say("the earlier build knows version 3 of REPLICATION: it started on today's data and follows")
            self.servers[other].stop()
        elif "newer version of Nova" not in refusal:
            raise Failure(f"{self.title}: the earlier build ended without saying that the data is newer: "
                          f"{refusal.strip()[-300:]!r}")
        else:
            self.say(f"the earlier build refuses today's data: {refusal.strip()[-160:]}")
        self.servers[other].run(new)
        self.follows(other, primary)
        # A replica of the earlier build, outside the voters, is told to upgrade, or follows if it knows version 3.
        older = Extra(self.work, self.servers[primary].address)
        self.extra.append(older)
        older.run(old)
        if refusal is None:
            self.wait("the replica of the earlier build to get every confirmed point", 60,
                      lambda: set(self.confirmed) <= self.points_of(older))
            self.say("a replica of the earlier build follows, since it knows version 3")
            return
        failure = self.wait("the replica of the earlier build to say why it can't follow", 30,
                            lambda: (replica_report(older.address) or {}).get("failure", "") or None)
        if "REPLICATION_VERSION" not in failure or "Upgrade the replica" not in failure:
            raise Failure(f"{self.title}: the replica of the earlier build says {failure!r}")
        if self.points_of(older):
            raise Failure(f"{self.title}: the replica of the earlier build got points")
        self.say(f"a replica of the earlier build is told: {failure}")


class Extra(Server):
    """A replica of the primary that isn't a voter, on a port of its own."""

    def __init__(self, work, primary):
        network = partition.Network(4, True)
        super().__init__(network, 3, None, work, False)
        self.primary = primary

    def settings(self):
        return (f'replica_of = "{self.primary}"\nreplica_name = "older"\n'
                "primary_allow_unencrypted = true\n")


def raise_votes(path, by):
    """Raises the term in `VOTES` by `by`, with no ID and no vote, as elections that nobody won leave it."""
    data = bytearray(path.read_bytes())
    term = struct.unpack_from("<Q", data, VOTES_TERM)[0]
    struct.pack_into("<Q", data, VOTES_TERM, term + by)
    data[VOTES_TERM + 8:VOTES_TERM + 40] = bytes(32)
    struct.pack_into("<I", data, len(data) - 4, zlib.crc32(bytes(data[VOTES_HEADER:-4])))
    path.write_bytes(bytes(data))


def state_version(data):
    return struct.unpack_from("<I", (data / "REPLICATION").read_bytes(), 4)[0]


def start_on_data(program, server):
    """Starts `program` on the server's data. Returns what it wrote if it ended by itself, and None if it started, in
    which case it runs on as the server's process."""
    settings = server.directory / "nova.toml"
    settings.write_text(server.settings())
    log = server.directory / "earlier.log"
    with open(log, "wb") as output:
        process = subprocess.Popen([str(program), "--listen", server.address, "--config", str(settings),
                                    "--data-dir", str(server.data), "--no-banner"], stdout=output, stderr=output,
                                   env=os.environ | {"NOVA_ALLOW_WITHOUT_PASSWORD": "true"})
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        if process.poll() is not None:
            if process.returncode == 0:
                raise Failure(f"the earlier build ended without an error on data of today's build; see {log}")
            return log.read_text(errors="replace")
        if request(server.address, "PING", timeout=1.0) == "PONG":
            server.process = process
            return None
        time.sleep(0.1)
    process.kill()
    process.wait()
    raise Failure(f"the earlier build neither started nor ended on data of today's build; see {log}")


def scenarios(old, new):
    def mixed(first, second):
        def run(scenario):
            scenario.start([first, second, first])
            scenario.promote(1, 0)
            scenario.promote(0, 1)
            scenario.check()
        return run

    def takeover(first, second):
        def run(scenario):
            scenario.start([first, second, second])
            scenario.take_over([first, second, second])
            scenario.check()
        return run

    return [
        ("old primary, new replica", mixed(old, new)),
        ("new primary, old replica", mixed(new, old)),
        ("takeover from the old build", takeover(old, new)),
        ("takeover from the new build", takeover(new, old)),
        ("terms far ahead", lambda scenario: scenario.far_terms(old, new)),
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--old", type=pathlib.Path, help="the earlier build of nova-server")
    parser.add_argument("--new", type=pathlib.Path, required=True, help="today's build of nova-server")
    parser.add_argument("--work", type=pathlib.Path, default=pathlib.Path("target/cross-version"))
    parser.add_argument("--only", help="run only the scenario whose title contains this")
    parser.add_argument("--takeover-seconds", type=float, default=15.0)
    parser.add_argument("--trial", action="store_true", help="run today's build as both, to try the script")
    options = parser.parse_args()
    if not options.trial and options.old is None:
        parser.error("--old is needed without --trial")
    new = options.new.resolve()
    old = new if options.trial else options.old.resolve()
    failed = []
    for title, run in scenarios(old, new):
        if options.only and options.only not in title:
            continue
        scenario = Scenario(title, options, options.work)
        try:
            run(scenario)
            print(f"PASSED: {title}", flush=True)
        except Failure as failure:
            print(f"FAILED: {failure}", flush=True)
            failed.append(title)
        finally:
            scenario.stop()
        if title not in failed:
            shutil.rmtree(scenario.work, ignore_errors=True)
    if failed:
        print(f"{len(failed)} scenarios failed: {', '.join(failed)}; their logs are in {options.work}", flush=True)
        sys.exit(1)
    print("every scenario passed", flush=True)


if __name__ == "__main__":
    main()
