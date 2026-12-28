#!/usr/bin/env python3
"""Runs three voters of automatic failover (RFC 0026) on this machine, and kills and pauses them one fault after
another, while clients write to all three without pause. It needs no root and runs on macOS and Linux:

    python3 scripts/failover_soak.py target/release/nova-server --minutes 10

The network stays whole; cuts and lost packets are what `partition.py` does on Linux. The faults, chosen at random with
a quiet gap between them, the most valuable ones more often:

- The primary is paused with SIGSTOP for longer than its lease, then goes on with SIGCONT. Another server has to take
  over within 7 seconds, and the old one must not confirm any write once it goes on.
- The primary is paused for a moment. Either it keeps the lease, or another server takes over.
- The primary ends with SIGKILL, and starts again after a moment, or after longer than a takeover takes.
- The other server with data, or the third voter, ends with SIGKILL or is paused. Nobody takes over, the term stays,
  and the primary goes on confirming writes.
- Both other voters end at once. The primary must stop confirming writes within its lease, and go on once they are
  back.
- The primary ends, and the server that takes over ends right after its election.
- All three start again.

The checks:

- Two servers never confirm writes at the same moment, as `partition.py` checks it: no server may confirm a write that
  was sent after another one confirmed a write, and answer it within a second of that.
- Every confirmed write is on the last primary, or in a file in `replaced/` of the server that confirmed it.
- After each fault, one primary confirms writes, and a server that was replaced follows it by itself, without
  `REPLICA OF`, also when it needs a copy first.
- The term rises only as far as the fault explains: an election that fails again and again raises it each time.
- After a fault of the primary that lasts longer than a takeover, a write is confirmed by another server in less than
  7 seconds. The table shows how long each takeover took.
- A metric with a retention of `--retention` has two series and a rollup, and short ranges of it about as old as the
  retention are deleted now and then, on the primary of the moment, as in the long pair of `upgrade_soak.py`. At the
  end, the rollup on every server with data has the sum and the count of each period, as the confirmed points give them
  less those that a deletion took, also once they have expired. A takeover is when a server calculates values for the
  first time from what it got as a replica. As in the upgrade soak, a period that a deletion cut on a replica shortly
  before it became the primary may have no value, if its log says so, but never a different one.

A run during which the machine slept fails, since a server that sleeps keeps none of the times that the checks expect.
The logs stay in `--work`; the end of the output counts their warnings and errors by message, and how often a server
restarted itself with a new copy, by the warning before it. `--break` breaks one check on purpose, to show that it
notices: the run must fail. It needs Python 3.9.
"""

import argparse
import collections
import contextlib
import datetime
import pathlib
import random
import re
import shutil
import signal
import statistics
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import partition  # noqa: E402
import upgrade_soak  # noqa: E402
from partition import Failure  # noqa: E402

# What the checks of either script raise.
FAILURES = (Failure, upgrade_soak.Failure)

# A primary confirms writes only while the voters confirmed its lease in the last 4 seconds.
LEASE_SECONDS = 4.0
# The faults, with how often each comes, relatively.
FAULTS = {
    "pause the primary past its lease": 4,
    "delete, then pause the primary past its lease": 3,
    "restart the replica, delete, then pause the primary": 3,
    "pause the primary briefly": 1,
    "kill the primary": 2,
    "kill the other server with data": 1,
    "pause the other server with data": 1,
    "kill the third voter": 1,
    "pause the third voter": 1,
    "kill both other voters": 1,
    "kill the new primary after its election": 1,
    "restart all three": 0.5,
}
# Points per second to each series of the metric with a retention, at most.
RATE = 200
# Refusals that a client sees from a server that isn't the primary, or while there is none, and of a deletion that cuts
# a period whose points are partly gone already.
EXPECTED_REFUSALS = {"no connection", "no answer", "READ_ONLY", "REPLACED", "NOT_PRIMARY", "NO_MAJORITY", "WITNESS",
                     "SHUTTING_DOWN", "ROLLUP_FROZEN"}
BREAKS = ["two", "lost", "follow", "terms", "slow", "lease", "quiet", "cut", "short"]


def clock(seconds):
    """A moment of the wall clock as the servers' logs show it, in UTC."""
    if seconds is None:
        return "?"
    return datetime.datetime.fromtimestamp(seconds, datetime.timezone.utc).strftime("%H:%M:%S.%f")[:-3]


class Server(partition.Server):
    expiry_delay_ms = upgrade_soak.EXPIRY_DELAY_MS
    segment_age_ms = upgrade_soak.SEGMENT_AGE_MS

    def settings(self):
        # Points move to disk and expire soon, so that expired points leave the segments while the run goes on.
        return (super().settings() + f"expiry_delay_ms = {self.expiry_delay_ms}\n"
                f"max_segment_age_ms = {self.segment_age_ms}\n")

    def reader(self):
        """The same server as the upgrade soak sees one, to write, delete and read the rollup."""
        reader = upgrade_soak.Server.__new__(upgrade_soak.Server)
        host, port = self.address.rsplit(":", 1)
        reader.name, reader.address, reader.data = f"voter {self.voter}", (host, int(port)), self.data
        reader.connection = upgrade_soak.Connection(reader.address)
        # It has no address for /status.
        reader.rollup_status = lambda name=None: "not shown, since this soak runs no /status"
        return reader

    def kill(self):
        if self.process and self.process.poll() is None:
            self.process.send_signal(signal.SIGKILL)
            self.process.wait()

    def pause(self):
        self.process.send_signal(signal.SIGSTOP)

    def resume(self):
        self.process.send_signal(signal.SIGCONT)

    def stop(self):
        if self.process and self.process.poll() is None:
            # A paused process ends only once it goes on.
            self.process.send_signal(signal.SIGCONT)
        super().stop()


class Rollups:
    """The metric with a retention of the upgrade soak's long pair, with its two series, its rollup, and deletions of
    ranges about as old as the retention, written to and deleted on the primary of the moment. A takeover is when a
    server calculates values for the first time, from what it got as a replica."""

    check_expiring_rollup = upgrade_soak.Pair.check_expiring_rollup

    def __init__(self, soak):
        self.soak = soak
        self.options = argparse.Namespace(rate=RATE, break_check=soak.options.break_check,
                                          retention=soak.options.retention)
        self.random = random.Random(soak.random.random())
        self.name = "the metric with a retention"
        self.readers = [server.reader() for server in soak.servers]
        self.current = 0
        self.writer = self.deleter = None
        self.thread = threading.Thread(target=self.follow, daemon=True)

    @property
    def primary(self):
        return self.readers[self.current]

    def rollup_servers(self):
        return [self.readers[self.current]] + [
            self.readers[voter] for voter in self.soak.data_voters() if voter != self.current
        ]

    def start(self, primary):
        self.current = primary
        reader = self.readers[primary]
        upgrade_soak.ok(reader.ask(f"RETENTION SET upgrade.expiring {self.options.retention}"), "RETENTION SET")
        upgrade_soak.ok(reader.ask(f"ROLLUP SET upgrade.expiring EVERY {upgrade_soak.ROLLUP_MS // 1000}s OF SUM,COUNT "
                                   f"AS {upgrade_soak.EXPIRING_ROLLUP}"), "ROLLUP SET")
        self.writer = upgrade_soak.Writer(reader, self.options)
        self.writer.start()
        self.deleter = upgrade_soak.Deleter(self)
        self.deleter.start()
        self.thread.start()

    def follow(self):
        """Points the writer and the deleter at the primary of the moment."""
        while not self.soak.stopping.wait(0.2):
            primary = self.soak.primary()
            if primary is not None and primary != self.current:
                self.current = primary
                self.writer.primary = self.readers[primary]

    def stop(self):
        if self.deleter:
            self.deleter.stop()
        if self.writer:
            self.writer.stop()

    def check(self, primary):
        """Once one primary confirms writes and the others follow it, its rollup and theirs have the values that the
        confirmed points give, less what the deletions took."""
        self.stop()
        self.current = primary
        for reader in self.readers:
            # A server that started again since has closed the connection that stays open.
            reader.connection.close()
        unexpected = {reason: count for reason, count in (self.writer.refusals + self.deleter.refusals).items()
                      if reason not in EXPECTED_REFUSALS}
        if unexpected:
            raise Failure(f"writes or deletions were refused for reasons that aren't expected: {unexpected}")
        named = {}
        for voter in self.soak.data_voters():
            named.update(self.readers[voter].set_aside(self.soak.options.nova_server))
        confirmed = self.writer.confirmed[upgrade_soak.EXPIRING]
        if not confirmed.timestamps:
            raise Failure("no point of the metric with a retention was confirmed")
        self.check_expiring_rollup(named, confirmed.timestamps[0], confirmed.timestamps[-1])
        # How often a replica carried out a deletion that cut periods whose points it had removed in part, so that it
        # has no values for them until those of its primary come.
        cut = {
            voter: sum(
                1 for line in (self.soak.servers[voter].directory / "nova.log").read_text(errors="replace").splitlines()
                if upgrade_soak.CUT_WITHOUT_VALUES in line
            )
            for voter in self.soak.data_voters()
        }
        print("a deletion cut periods whose points had expired there in part: " + ", ".join(
            f"voter {voter} ({self.soak.servers[voter].segment_age_ms} ms in memory) {count} times"
            for voter, count in cut.items()) if any(cut.values()) else
            "a deletion never cut periods whose points had expired in part on a server", flush=True)


class Soak(partition.Cluster):
    """The three voters on 127.0.0.1, each on a port of its own, with a writer for each."""

    def __init__(self, options, work):
        self.options = options
        self.network = partition.Network(3, trial=True)
        self.network.addresses = [f"127.0.0.1:{port}" for port in upgrade_soak.free_ports(3)]
        witness = not options.no_witness
        self.servers = [Server(self.network, voter, options.nova_server.resolve(), work, witness and voter == 2)
                        for voter in range(3)]
        for voter, server in enumerate(self.servers):
            server.expiry_delay_ms = options.expiry_delays[voter % len(options.expiry_delays)]
            server.segment_age_ms = options.segment_ages[voter % len(options.segment_ages)]
        self.stopping = threading.Event()
        self.writers = [partition.Writer(voter, server.address, self.stopping)
                        for voter, server in enumerate(self.servers)]
        self.failures = []
        self.random = random.Random(options.seed)
        self.releases = partition.Releases(self.servers, self.stopping)
        self.rows = []
        self.gap = upgrade_soak.clock_gap()
        self.rollups = Rollups(self)

    def term(self):
        """The highest term that a voter answers with."""
        return max((term for term in self.terms() if term is not None), default=0)

    def follows_by_itself(self, title, voter, primary, since):
        if self.options.break_check == "follow" and title != "the start":
            # As if it didn't follow: it is paused while it is waited for.
            self.servers[voter].pause()
            try:
                self.wait(f"voter {voter} to follow voter {primary} by itself after {title}", 10,
                          lambda: self.follows(voter))
            finally:
                self.servers[voter].resume()
        super().follows_by_itself(title, voter, primary, since)

    def fault(self, number, kind):
        """Sets one fault, checks what came of it, and waits until one primary confirms writes again."""
        if abs(upgrade_soak.clock_gap() - self.gap) > upgrade_soak.SLEEP_SECONDS:
            raise Failure("the machine slept, so the times that the checks expect don't hold")
        before = self.primary()
        if before is None:
            raise Failure(f"no single primary before fault {number}")
        term = self.term()
        other = next(voter for voter in self.data_voters() if voter != before)
        third = next(voter for voter in range(3) if voter not in (before, other))
        servers = self.servers
        started, started_wall = time.monotonic(), time.time()
        began_wall = started_wall
        # Whether another server has to take over (True), mustn't (False), or may (None), and how far the term may rise.
        expect, rises = None, 1
        if self.options.break_check == "quiet":
            # The primary is paused where the third voter should be, so another server takes over where nobody may.
            kind, expect, rises = "pause the primary past its lease", False, 0
        note = ""
        if kind in ("delete, then pause the primary past its lease",
                    "restart the replica, delete, then pause the primary"):
            # A deletion about as old as the retention, so that it cuts periods whose points the replica may have
            # removed in part, and the primary goes away before the replica has their values from it. A replica that
            # has just started removes expired points before its primary does, so the second kind restarts it first,
            # and waits until it carried out the deletion before the primary goes.
            deleter = self.rollups.deleter
            restart = kind.startswith("restart")
            if restart:
                servers[other].kill()
                time.sleep(self.random.uniform(1, 4))
                servers[other].start()
                # A started replica removed expired points after 3 to 8 s in the cases seen.
                time.sleep(self.random.uniform(4, 8))
                # Older than the retention, where the restarted replica has removed points that its primary may still
                # keep: in the one case seen first, the range was 17 to 24 s past the retention.
                low, high = deleter.retention_ms + 5_000, deleter.retention_ms + 25_000
            else:
                low, high = deleter.retention_ms - 3_000, deleter.retention_ms + 3_000
            start = upgrade_soak.now_ms() - self.random.randint(low, high)
            end = start + self.random.randint(300, 8_000)
            reason = deleter.delete(start, end) if self.rollups.current == before else "not sent"
            if restart and reason is None:
                path = servers[other].directory / "nova.log"
                carried = f"start={start} end={end}"
                with contextlib.suppress(Failure):
                    self.wait("the replica carries out the deletion", 5, lambda: any(
                        "deleted points" in line and carried in line
                        for line in path.read_text(errors="replace").splitlines()))
            if restart:
                # The takeover is timed from the pause, not from the restart before it.
                started, started_wall = time.monotonic(), time.time()
            servers[before].pause()
            outcome = "done" if reason is None else "unknown" if reason in upgrade_soak.MAYBE_DONE else "refused"
            if reason != "not sent":
                deleter.deletions.append((start, end, outcome, time.monotonic(), None))
                if reason is not None:
                    deleter.refusals[reason] += 1
            time.sleep(self.random.uniform(8, 14))
            servers[before].resume()
            expect = True
            note = f"deletion {outcome if reason != 'not sent' else 'not sent'}"
        elif kind == "pause the primary past its lease":
            seconds = self.random.uniform(8, 14)
            servers[before].pause()
            time.sleep(seconds)
            servers[before].resume()
            expect = True if expect is None else expect
        elif kind == "pause the primary briefly":
            servers[before].pause()
            time.sleep(self.random.uniform(0.5, 3))
            servers[before].resume()
        elif kind == "kill the primary":
            servers[before].kill()
            off = self.random.choice([self.random.uniform(0, 3), self.random.uniform(8, 15)])
            time.sleep(off)
            servers[before].start()
            expect = True if off >= 8 else None
        elif kind in ("kill the other server with data", "pause the other server with data", "kill the third voter",
                      "pause the third voter"):
            target = servers[other if "other server" in kind else third]
            if kind.startswith("kill"):
                target.kill()
                time.sleep(self.random.uniform(1, 10))
                target.start()
            else:
                target.pause()
                time.sleep(self.random.uniform(1, 10))
                target.resume()
            expect, rises = False, 0
        elif kind == "kill both other voters":
            servers[other].kill()
            servers[third].kill()
            time.sleep(self.random.uniform(6, 10))
            self.check_lease(before, started)
            servers[other].start()
            servers[third].start()
        elif kind == "kill the new primary after its election":
            servers[before].kill()
            new = self.wait("another server takes over", 15, lambda: self.taken_over_by(before, started))
            servers[before].start()
            time.sleep(self.random.uniform(0, 1))
            servers[new].kill()
            time.sleep(self.random.uniform(2, 10))
            servers[new].start()
            rises = 3
        elif kind == "restart all three":
            for server in servers:
                server.stop()
            for server in servers:
                server.start()
            rises = 2
        else:
            raise Failure(f"no such fault: {kind}")

        taken = self.check_takeover(f"fault {number}, {kind}", expect, before, started, term, started_wall)
        self.settle(f"fault {number}")
        rose = self.term() - term
        if self.options.break_check == "terms":
            rises = -1
        if rose > rises:
            self.fail(f"fault {number}, {kind}: the term rose by {rose}, and at most {rises} is explained")
        shown = "-" if taken is None else f"{taken:.2f} s"
        if note:
            path = servers[other].directory / "nova.log"
            lines = path.read_text(errors="replace").splitlines() if path.exists() else []
            cut = sum(1 for line in lines if upgrade_soak.CUT_WITHOUT_VALUES in line
                      and (upgrade_soak.log_time(line) or 0) >= began_wall)
            note = f"  {note}; voter {other} logged {cut} cut periods without values"
        print(f"fault {number:>3}: {kind:<52} {shown:>8}  term {term} -> {term + rose}  "
              f"{time.monotonic() - started:.1f} s{note}", flush=True)
        self.rows.append((kind, taken, rose))

    def taken_over_by(self, before, started):
        """The voter that confirmed a write first after `started`, other than `before`, or None."""
        firsts = [(write[2], voter) for voter in range(3) if voter != before
                  for write in self.confirmed_by(voter, started)[:1]]
        return min(firsts)[1] if firsts else None

    def waiting_for_copies(self, before, since, until):
        """What the logs of the servers with data other than `before` say of copies that they waited for between two
        moments of the wall clock: a server that waits for a copy can't be elected."""
        found = []
        for voter in self.data_voters():
            if voter == before:
                continue
            path = self.servers[voter].directory / "nova.log"
            waiting, reason, last = None, "no warning before it", None
            episodes = []
            for line in path.read_text(errors="replace").splitlines() if path.exists() else []:
                try:
                    at = datetime.datetime.fromisoformat(line.split(" ", 1)[0].rstrip("Z")).replace(
                        tzinfo=datetime.timezone.utc).timestamp()
                except ValueError:
                    continue
                if at > until:
                    break
                message = upgrade_soak.log_message(line)
                if message:
                    code = re.search(r' code="(\w+)"', line)
                    reason = message + (f" ({code[1]})" if code else "")
                if waiting is None and ("asks for a new copy" in line or "receiving a copy of the database" in line):
                    waiting, last = at, reason
                elif waiting is not None and "Nova is ready" in line:
                    episodes.append((waiting, at, last))
                    waiting = None
            if waiting is not None:
                episodes.append((waiting, None, last))
            for begun, ended, why in episodes:
                if ended is None or ended >= since:
                    shown = "still at the end of the fault" if ended is None else f"until {clock(ended)}"
                    found.append(f"voter {voter} waited for a copy from {clock(begun)} {shown}, after: {why}")
        return found

    def check_takeover(self, title, expect, before, started, term, started_wall=None):
        """Checks whether another server took over, as `expect` says, and returns how long it took, or None."""
        firsts = [write[2] for voter in range(3) if voter != before for write in self.confirmed_by(voter, started)]
        taken = min(firsts) - started if firsts else None
        goal = 0.01 if self.options.break_check == "slow" else partition.GOAL_SECONDS
        if expect is True:
            if taken is None:
                waits = self.waiting_for_copies(before, started_wall, time.time()) if started_wall else []
                cause = "; ".join(waits) if waits else "no server with data waited for a copy meanwhile"
                self.fail(f"{title}: nobody took over, from {clock(started_wall)} on; {cause}")
            elif taken >= goal:
                self.fail(f"{title}: taking over took {taken:.2f} s, not less than {goal} s")
        elif expect is False:
            if taken is not None:
                self.fail(f"{title}: another server confirmed writes, {taken:.2f} s after the fault began")
            # The primary may need a moment to confirm writes again once the other is back.
            since = time.monotonic()
            try:
                self.wait(f"{title}: the primary confirms writes", 5, lambda: self.confirmed_by(before, since))
            except FAILURES as error:
                self.fail(str(error))
            if self.term() != term:
                self.fail(f"{title}: the term changed from {term} to {self.term()}")
        return taken

    def check_lease(self, primary, started):
        """With both other voters off, the primary confirms no write that was sent once its lease was over."""
        margin = -LEASE_SECONDS if self.options.break_check == "lease" else 0.5
        late = self.confirmed_by(primary, started + LEASE_SECONDS + margin)
        if late:
            self.fail(f"with both other voters off, voter {primary} confirmed {len(late)} writes sent more than "
                      f"{LEASE_SECONDS + margin:g} s later, the first {late[0][1] - started:.2f} s later")

    def run(self):
        for server in self.servers:
            server.start()
        self.wait("one primary", 60, self.primary)
        self.releases.thread.start()
        for writer in self.writers:
            writer.thread.start()
        primary, settled = None, False
        kinds, weights = list(FAULTS), list(FAULTS.values())
        if self.options.break_check == "lease":
            kinds, weights = ["kill both other voters"], [1]
        elif self.options.break_check == "slow":
            kinds, weights = ["pause the primary past its lease"], [1]
        try:
            self.rollups.start(self.settle("the start"))
            end = time.monotonic() + self.options.minutes * 60
            number = 0
            while not self.failures and (number == 0 or time.monotonic() < end):
                number += 1
                self.fault(number, self.random.choices(kinds, weights)[0])
                time.sleep(self.options.gap_seconds)
            primary, settled = self.settle("the end"), True
            time.sleep(2)
            self.rollups.check(primary)
        except FAILURES as error:
            self.fail(str(error))
            primary = self.primary()
        finally:
            self.stopping.set()
            with contextlib.suppress(*FAILURES):
                self.rollups.stop()
            for writer in self.writers:
                writer.thread.join(10)
        writes = [writer.snapshot() for writer in self.writers]
        if self.options.break_check == "two" and primary is not None and writes[primary]:
            # A write of another voter, confirmed in the middle of the primary's.
            timestamp, sent, done = writes[primary][len(writes[primary]) // 2]
            other = (primary + 1) % 3
            writes[other] = sorted(writes[other] + [(partition.BASE * (other + 1) - 1, sent, done)],
                                   key=lambda write: write[1])
        if self.options.break_check == "lost" and primary is not None and writes[primary]:
            timestamp = writes[primary][len(writes[primary]) // 2][0]
            partition.request(self.servers[primary].address, f"DELETE {partition.SERIES} {timestamp} {timestamp}")
        for voter, writer in enumerate(self.writers):
            print(f"voter {voter}: answers {dict(sorted(writer.answers.items()))}", flush=True)
        self.check_one_writer_at_a_time(writes)
        if primary is None:
            self.fail("no single primary was left to read from, so the check that nothing was lost couldn't be done")
        else:
            self.check_nothing_lost(writes, primary, settled)

    def table(self):
        print(f"{'fault':<52} {'times':>5} {'takeovers':>9} {'shortest':>8} {'median':>8} {'longest':>8} "
              f"{'term rises':>10}")
        by_kind = collections.defaultdict(list)
        for kind, taken, rose in self.rows:
            by_kind[kind].append((taken, rose))
        for kind in FAULTS:
            rows = by_kind.get(kind)
            if not rows:
                continue
            times = sorted(taken for taken, _ in rows if taken is not None)
            shown = [f"{value:.2f}" for value in (times[0], statistics.median(times), times[-1])] if times else ["-"] * 3
            print(f"{kind:<52} {len(rows):>5} {len(times):>9} {shown[0]:>8} {shown[1]:>8} {shown[2]:>8} "
                  f"{sum(rose for _, rose in rows):>10}")
        warnings, copies = collections.Counter(), collections.Counter()
        for server in self.servers:
            path = server.directory / "nova.log"
            reason = "no warning before it"
            for line in path.read_text(errors="replace").splitlines() if path.exists() else []:
                message = upgrade_soak.log_message(line)
                if message:
                    warnings[message] += 1
                    reason = message
                elif upgrade_soak.SELF_COPY in line:
                    copies[reason] += 1
        print(f"warnings and errors in the logs ({sum(warnings.values())}), by message:")
        for message, count in warnings.most_common(25):
            print(f"  {count:>6}  {message}")
        if copies:
            print(f"a server restarted itself with a new copy {sum(copies.values())} times, after:")
            for reason, count in copies.most_common():
                print(f"  {count:>6}  {reason}")

    def stop(self):
        self.stopping.set()
        for server in self.servers:
            server.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("nova_server", type=pathlib.Path)
    parser.add_argument("--minutes", type=float, default=10.0)
    parser.add_argument("--gap-seconds", type=float, default=3.0, help="quiet time between two faults")
    parser.add_argument("--work", type=pathlib.Path, help="an empty directory for the data and the logs")
    parser.add_argument("--no-witness", action="store_true", help="three servers with data instead of two and a witness")
    parser.add_argument("--seed", type=int, default=None, help="for the faults, to repeat a run")
    parser.add_argument("--retention", default="30s", help="of the metric with a rollup and deletions")
    parser.add_argument("--segment-ages", default=str(upgrade_soak.SEGMENT_AGE_MS),
                        type=lambda text: [int(part) for part in text.split(",")],
                        help="max_segment_age_ms of each voter in turn, such as 2000,10000: a replica whose segments "
                             "reach the disk sooner than its primary's can remove expired points first")
    parser.add_argument("--expiry-delays", default=str(upgrade_soak.EXPIRY_DELAY_MS),
                        type=lambda text: [int(part) for part in text.split(",")],
                        help="expiry_delay_ms of each voter in turn, such as 1000,8000: a replica whose delay is "
                             "shorter than its primary's removes expired points first")
    parser.add_argument("--break", dest="break_check", choices=BREAKS,
                        help="break one check on purpose, to see that the run fails")
    options = parser.parse_args()
    if options.seed is None:
        options.seed = random.randrange(1 << 32)
    work = options.work or pathlib.Path(tempfile.mkdtemp(prefix="nova-failover-"))
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        sys.exit(f"{work} isn't empty.")
    print(f"Data and logs: {work}; seed {options.seed}", flush=True)
    delays = [options.expiry_delays[voter % len(options.expiry_delays)] for voter in range(3)]
    print("expiry delays: " + ", ".join(f"voter {voter} {delay} ms" for voter, delay in enumerate(delays))
          + ("" if len(set(delays)) > 1 else ", the same everywhere"), flush=True)
    ages = [options.segment_ages[voter % len(options.segment_ages)] for voter in range(3)]
    print("most time that points stay in memory: " + ", ".join(f"voter {voter} {age} ms" for voter, age in enumerate(ages))
          + ("" if len(set(ages)) > 1 else ", the same everywhere"), flush=True)

    soak = Soak(options, work)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    try:
        soak.run()
    except FAILURES as error:
        soak.fail(str(error))
    finally:
        soak.stop()
        soak.table()
    if soak.failures:
        for failure in soak.failures:
            print(f"failed: {failure}", flush=True)
        print(f"{len(soak.failures)} failures; the data stays in {work}; repeat with --seed {options.seed}", flush=True)
        sys.exit(1)
    for server in soak.servers:
        shutil.rmtree(server.data, ignore_errors=True)
    print(f"every check passed; the logs stay in {work}", flush=True)


if __name__ == "__main__":
    main()
