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

A run during which the machine slept fails, since a server that sleeps keeps none of the times that the checks expect.
The logs stay in `--work`; the end of the output counts their warnings and errors by message, and how often a server
restarted itself with a new copy, by the warning before it. `--break` breaks one check on purpose, to show that it
notices: the run must fail. It needs Python 3.9.
"""

import argparse
import collections
import pathlib
import random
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

# A primary confirms writes only while the voters confirmed its lease in the last 4 seconds.
LEASE_SECONDS = 4.0
# The faults, with how often each comes, relatively.
FAULTS = {
    "pause the primary past its lease": 4,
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
BREAKS = ["two", "lost", "follow", "terms", "slow", "lease", "quiet"]


class Server(partition.Server):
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


class Soak(partition.Cluster):
    """The three voters on 127.0.0.1, each on a port of its own, with a writer for each."""

    def __init__(self, options, work):
        self.options = options
        self.network = partition.Network(3, trial=True)
        self.network.addresses = [f"127.0.0.1:{port}" for port in upgrade_soak.free_ports(3)]
        witness = not options.no_witness
        self.servers = [Server(self.network, voter, options.nova_server.resolve(), work, witness and voter == 2)
                        for voter in range(3)]
        self.stopping = threading.Event()
        self.writers = [partition.Writer(voter, server.address, self.stopping)
                        for voter, server in enumerate(self.servers)]
        self.failures = []
        self.random = random.Random(options.seed)
        self.releases = partition.Releases(self.servers, self.stopping)
        self.rows = []
        self.gap = upgrade_soak.clock_gap()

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
        started = time.monotonic()
        # Whether another server has to take over (True), mustn't (False), or may (None), and how far the term may rise.
        expect, rises = None, 1
        if self.options.break_check == "quiet":
            # The primary is paused where the third voter should be, so another server takes over where nobody may.
            kind, expect, rises = "pause the primary past its lease", False, 0
        if kind == "pause the primary past its lease":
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

        taken = self.check_takeover(f"fault {number}, {kind}", expect, before, started, term)
        self.settle(f"fault {number}")
        rose = self.term() - term
        if self.options.break_check == "terms":
            rises = -1
        if rose > rises:
            self.fail(f"fault {number}, {kind}: the term rose by {rose}, and at most {rises} is explained")
        shown = "-" if taken is None else f"{taken:.2f} s"
        print(f"fault {number:>3}: {kind:<42} {shown:>8}  term {term} -> {term + rose}  "
              f"{time.monotonic() - started:.1f} s", flush=True)
        self.rows.append((kind, taken, rose))

    def taken_over_by(self, before, started):
        """The voter that confirmed a write first after `started`, other than `before`, or None."""
        firsts = [(write[2], voter) for voter in range(3) if voter != before
                  for write in self.confirmed_by(voter, started)[:1]]
        return min(firsts)[1] if firsts else None

    def check_takeover(self, title, expect, before, started, term):
        """Checks whether another server took over, as `expect` says, and returns how long it took, or None."""
        firsts = [write[2] for voter in range(3) if voter != before for write in self.confirmed_by(voter, started)]
        taken = min(firsts) - started if firsts else None
        goal = 0.01 if self.options.break_check == "slow" else partition.GOAL_SECONDS
        if expect is True:
            if taken is None:
                self.fail(f"{title}: nobody took over")
            elif taken >= goal:
                self.fail(f"{title}: taking over took {taken:.2f} s, not less than {goal} s")
        elif expect is False:
            if taken is not None:
                self.fail(f"{title}: another server confirmed writes, {taken:.2f} s after the fault began")
            # The primary may need a moment to confirm writes again once the other is back.
            since = time.monotonic()
            try:
                self.wait(f"{title}: the primary confirms writes", 5, lambda: self.confirmed_by(before, since))
            except Failure as error:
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
            self.settle("the start")
            end = time.monotonic() + self.options.minutes * 60
            number = 0
            while not self.failures and (number == 0 or time.monotonic() < end):
                number += 1
                self.fault(number, self.random.choices(kinds, weights)[0])
                time.sleep(self.options.gap_seconds)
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
        print(f"{'fault':<42} {'times':>5} {'takeovers':>9} {'shortest':>8} {'median':>8} {'longest':>8} "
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
            print(f"{kind:<42} {len(rows):>5} {len(times):>9} {shown[0]:>8} {shown[1]:>8} {shown[2]:>8} "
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

    soak = Soak(options, work)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    try:
        soak.run()
    except Failure as error:
        soak.fail(str(error))
    finally:
        soak.stop()
        soak.table()
    if soak.failures:
        print(f"{len(soak.failures)} failures; the data stays in {work}; repeat with --seed {options.seed}", flush=True)
        sys.exit(1)
    for server in soak.servers:
        shutil.rmtree(server.data, ignore_errors=True)
    print(f"every check passed; the logs stay in {work}", flush=True)


if __name__ == "__main__":
    main()
