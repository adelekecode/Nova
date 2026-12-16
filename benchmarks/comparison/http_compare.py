#!/usr/bin/env python3
"""Nova next to VictoriaMetrics, QuestDB, and TimescaleDB on one Linux machine, without Docker.

Each database runs from its own release on the same two cores, and tsload (go build in tsload/, then put it on
the PATH or into $TSLOAD) sends the same 8,640,000 points to each
through the way its documentation recommends for many points, from two other cores. Then the same range reads are timed
and checked. See ../results/2026-12-16-four-databases/README.md for what came out, and README.md here for the full plan
that needs a dedicated server.

    python3 benchmarks/comparison/http_compare.py promise   --dbs DIR --results OUT   # count syncs of each setup
    python3 benchmarks/comparison/http_compare.py run       --dbs DIR --results OUT   # 3 rounds of everything
    python3 benchmarks/comparison/http_compare.py size      --dbs DIR --results OUT   # space on disk, once more
    python3 benchmarks/comparison/http_compare.py disk      --results OUT             # how long a sync takes
    python3 benchmarks/comparison/http_compare.py report    OUT                       # summary.json

DIR holds the unpacked releases: victoria-metrics-prod, questdb-<version>-rt-linux-x86-64, and TimescaleDB installed into
the system's PostgreSQL. nova-server comes from target/release.
"""

import argparse
import json
import os
import shutil
import signal
import statistics
import subprocess
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SERVER_CPUS = "0,1"
CLIENT_CPUS = "2,3"
WORK = Path("/var/tmp/http-compare")
PG_BIN = Path("/usr/lib/postgresql/16/bin")

# The setups. `before`: confirmed before the disk has it, so a power failure can take about the last second.
# `after`: confirmed once it is on disk. Settings follow databases.toml.
SETUPS = {
    "nova.before": ("nova", "before"),
    "victoriametrics.before": ("victoriametrics", "before"),
    "questdb.before": ("questdb", "before"),
    "timescaledb.before": ("timescaledb", "before"),
    "timescaledb.columnstore": ("timescaledb", "columnstore"),
    "nova.after": ("nova", "after"),
    "questdb.after": ("questdb", "after"),
    "timescaledb.after": ("timescaledb", "after"),
}

QUERIES = [  # kind, clients, warm-up, timed
    ("raw", 1, 50, 1000),
    ("raw", 8, 50, 2000),
    ("avg", 1, 20, 300),
    ("avg", 8, 20, 600),
    ("region", 1, 10, 100),
    ("region", 8, 10, 200),
]


def get(url, timeout=30, data=None):
    with urllib.request.urlopen(urllib.request.Request(url, data=data), timeout=timeout) as answer:
        return answer.read().decode()


def wait_for(check, what, seconds=120):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            if check():
                return
        except Exception:
            pass
        time.sleep(0.2)
    raise RuntimeError(f"timed out waiting for {what}")


def tree(pid):
    """The process and all of its descendants."""
    children = {}
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit():
            try:
                fields = (entry / "stat").read_text().rsplit(")", 1)[1].split()
                children.setdefault(int(fields[1]), []).append(int(entry.name))
            except OSError:
                pass
    out, todo = [], [pid]
    while todo:
        p = todo.pop()
        out.append(p)
        todo.extend(children.get(p, []))
    return out


def cpu_seconds(pid):
    """Processor time of the process tree, including children that already ended."""
    total, tick = 0, os.sysconf("SC_CLK_TCK")
    for p in tree(pid):
        try:
            fields = Path(f"/proc/{p}/stat").read_text().rsplit(")", 1)[1].split()
        except OSError:
            continue
        total += int(fields[11]) + int(fields[12])
        if p == pid:
            total += int(fields[13]) + int(fields[14])
    return total / tick


def memory_bytes(pid):
    """Proportional memory of the process tree, so that PostgreSQL's shared memory counts once."""
    total = 0
    for p in tree(pid):
        try:
            for line in Path(f"/proc/{p}/smaps_rollup").read_text().splitlines():
                if line.startswith("Pss:"):
                    total += int(line.split()[1]) * 1024
        except OSError:
            pass
    return total


def disk_bytes(path):
    """Space that the files really take. Some databases make files larger than what they hold, so their size says less."""
    out = subprocess.run(["du", "-s", "--block-size=1", str(path)], capture_output=True, text=True, check=True)
    return int(out.stdout.split()[0])


class Database:
    address = ""

    def __init__(self, name, setup, dbs):
        self.name, self.setup, self.dbs = name, setup, Path(dbs)
        self.data = WORK / f"{name}-data"
        self.process = None

    def start(self):
        shutil.rmtree(self.data, ignore_errors=True)
        self.data.mkdir(parents=True)
        self.launch()

    def pid(self):
        return self.process.pid

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
            try:
                self.process.wait(60)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()

    def clean(self):
        shutil.rmtree(self.data, ignore_errors=True)

    def version(self):
        return ""

    def settings(self):
        return []


class Nova(Database):
    address = "http://127.0.0.1:7424"

    def settings(self):
        durability = {"before": "fast", "after": "group"}[self.setup]
        return ["--durability", durability, "--max-memory-bytes", "3GiB"]

    def launch(self):
        binary = ROOT / "target/release/nova-server"
        command = ["taskset", "-c", SERVER_CPUS, str(binary), "--data-dir", str(self.data), "--listen", "127.0.0.1:7422",
                   "--http-listen", "127.0.0.1:7424", "--status-listen", "127.0.0.1:7423", "--allow-without-password",
                   *self.settings()]
        self.process = subprocess.Popen(command, stdout=open(WORK / "nova.log", "w"), stderr=subprocess.STDOUT)
        wait_for(lambda: get("http://127.0.0.1:7423/ready") is not None, "Nova")

    def settle(self):
        # Points move to disk 10 seconds after the first one reached memory, as VictoriaMetrics flushes its own.
        time.sleep(12)

        def waiting():
            for line in get("http://127.0.0.1:7423/metrics").splitlines():
                if line.startswith("nova_segments_waiting"):
                    return float(line.split()[-1]) == 0
            return False
        wait_for(waiting, "Nova to move all segments to disk", 600)

    def version(self):
        commit = subprocess.run(["git", "-C", str(ROOT), "rev-parse", "--short", "HEAD"], capture_output=True, text=True)
        return f"dev at {commit.stdout.strip()}"


class VictoriaMetrics(Database):
    address = "http://127.0.0.1:8428"

    def settings(self):
        return ["-retentionPeriod=100y", "-inmemoryDataFlushInterval=1s"]

    def launch(self):
        command = ["taskset", "-c", SERVER_CPUS, str(self.dbs / "victoria-metrics-prod"),
                   f"-storageDataPath={self.data}", "-httpListenAddr=127.0.0.1:8428", *self.settings()]
        self.process = subprocess.Popen(command, stdout=open(WORK / "vm.log", "w"), stderr=subprocess.STDOUT)
        wait_for(lambda: get(f"{self.address}/health").strip() == "OK", "VictoriaMetrics")

    def settle(self):
        get(f"{self.address}/internal/force_flush", data=b"")
        time.sleep(5)

    def version(self):
        out = subprocess.run([str(self.dbs / "victoria-metrics-prod"), "-version"], capture_output=True, text=True)
        return out.stdout.strip() or out.stderr.strip()


class QuestDB(Database):
    address = "http://127.0.0.1:9000"

    def home(self):
        return next(self.dbs.glob("questdb-*-rt-linux-x86-64"))

    def environment(self):
        env = {k: v for k, v in os.environ.items() if k != "JAVA_TOOL_OPTIONS"}
        env.update({"QDB_CAIRO_COMMIT_MODE": "adaptive", "QDB_TELEMETRY_ENABLED": "false",
                    "QDB_HTTP_BIND_TO": "127.0.0.1:9000", "QDB_PG_ENABLED": "false", "QDB_LINE_TCP_ENABLED": "false",
                    "QDB_LINE_UDP_ENABLED": "false"})
        if self.setup == "after":
            env["QDB_CAIRO_ADAPTIVE_COMMIT_GROUP_WINDOW"] = "0"
        return env

    def settings(self):
        out = ["cairo.commit.mode=adaptive"]
        if self.setup == "after":
            out.append("cairo.adaptive.commit.group.window=0")
        return out + ["table with SYMBOL host INDEX, as its documentation recommends for columns that queries filter on"]

    def launch(self):
        script = self.home() / "bin/questdb.sh"
        subprocess.run(["taskset", "-c", SERVER_CPUS, str(script), "start", "-d", str(self.data)], env=self.environment(),
                       check=True, capture_output=True)
        wait_for(lambda: '"dataset"' in get(f"{self.address}/exec?query=select%201"), "QuestDB")
        found = subprocess.run(["pgrep", "-f", f"io.questdb.*{self.data}"], capture_output=True, text=True).stdout.split()
        if not found:
            found = subprocess.run(["pgrep", "-f", "io.questdb"], capture_output=True, text=True).stdout.split()
        self.java = int(found[0])
        self.sql("CREATE TABLE cpu (host SYMBOL CAPACITY 2048 INDEX, region SYMBOL CAPACITY 64, value DOUBLE, "
                 "timestamp TIMESTAMP) TIMESTAMP(timestamp) PARTITION BY DAY WAL")

    def sql(self, text):
        return json.loads(get(f"{self.address}/exec?" + urllib.parse.urlencode({"query": text}), timeout=600))

    def pid(self):
        return self.java

    def settle(self):
        def applied():
            rows = self.sql("select name, suspended, writerTxn, sequencerTxn from wal_tables()")["dataset"]
            return all(not suspended and writer == sequencer for _, suspended, writer, sequencer in rows)
        wait_for(applied, "QuestDB to apply its log", 600)

    def stop(self):
        subprocess.run([str(self.home() / "bin/questdb.sh"), "stop", "-d", str(self.data)], env=self.environment(),
                       capture_output=True)
        wait_for(lambda: not Path(f"/proc/{self.java}").exists(), "QuestDB to stop", 60)

    def version(self):
        return self.home().name.split("-")[1]


class TimescaleDB(Database):
    address = "postgres://postgres@127.0.0.1:5433/postgres?sslmode=disable"

    def settings(self):
        out = ["timescaledb-tune --memory 6GB --cpus 2", "hypertable with chunks of a day",
               "indexes on (host, ts) and (region, ts)"]
        if self.setup in ("before", "columnstore"):
            out.append("synchronous_commit=off")
        if self.setup == "columnstore":
            out.append("after loading, every chunk converted to its columnstore, segmented by host and ordered by time")
        return out

    def run_as(self, *command, **kwargs):
        return subprocess.run(["runuser", "-u", "postgres", "--", *command], check=True, capture_output=True, text=True,
                              **kwargs)

    def launch(self):
        shutil.chown(self.data, "postgres", "postgres")
        self.run_as(str(PG_BIN / "initdb"), "-D", str(self.data), "--auth=trust", "--username=postgres")
        conf = self.data / "postgresql.conf"
        tune = Path.home() / "go/bin/timescaledb-tune"
        subprocess.run([str(tune), "--conf-path", str(conf), "--memory", "6GB", "--cpus", "2", "--max-conns", "50",
                        "--pg-version", "16", "--yes", "--quiet"], check=True, capture_output=True)
        with conf.open("a") as f:
            f.write("\nport = 5433\nlisten_addresses = '127.0.0.1'\ntimescaledb.telemetry_level = off\n")
            if self.setup in ("before", "columnstore"):
                f.write("synchronous_commit = off\n")
        self.process = subprocess.Popen(
            ["runuser", "-u", "postgres", "--", "taskset", "-c", SERVER_CPUS, str(PG_BIN / "postgres"), "-D",
             str(self.data)], stdout=open(WORK / "pg.log", "w"), stderr=subprocess.STDOUT)
        wait_for(lambda: subprocess.run([str(PG_BIN / "pg_isready"), "-h", "127.0.0.1", "-p", "5433"],
                                        capture_output=True).returncode == 0, "TimescaleDB")
        for statement in [
            "CREATE EXTENSION IF NOT EXISTS timescaledb",
            "CREATE TABLE cpu (ts timestamptz NOT NULL, host text NOT NULL, region text NOT NULL, "
            "value double precision NOT NULL)",
            "SELECT create_hypertable('cpu', by_range('ts', INTERVAL '1 day'))",
            "CREATE INDEX ON cpu (host, ts DESC)",
            "CREATE INDEX ON cpu (region, ts DESC)",
        ]:
            self.sql(statement)

    def pid(self):
        # The postmaster is the child of runuser.
        return tree(self.process.pid)[1] if len(tree(self.process.pid)) > 1 else self.process.pid

    def sql(self, text):
        return subprocess.run(["psql", "-h", "127.0.0.1", "-p", "5433", "-U", "postgres", "-At", "-c", text],
                              check=True, capture_output=True, text=True).stdout

    def settle(self):
        if self.setup == "columnstore":
            self.sql("ALTER TABLE cpu SET (timescaledb.enable_columnstore, timescaledb.segmentby = 'host', "
                     "timescaledb.orderby = 'ts DESC')")
            self.sql("SELECT count(compress_chunk(c)) FROM show_chunks('cpu') c")
        self.sql("CHECKPOINT")
        self.sql("VACUUM ANALYZE cpu")

    def version(self):
        return self.sql("SELECT extversion FROM pg_extension WHERE extname = 'timescaledb'").strip() + \
            " on " + self.sql("SHOW server_version").strip()


CLASSES = {"nova": Nova, "victoriametrics": VictoriaMetrics, "questdb": QuestDB, "timescaledb": TimescaleDB}


def tsload(*args):
    binary = os.environ.get("TSLOAD", "tsload")
    out = subprocess.run(["taskset", "-c", CLIENT_CPUS, binary, *args], capture_output=True, text=True)
    if out.returncode:
        raise RuntimeError(f"tsload {' '.join(args)}: {out.stderr.strip()}")
    return json.loads(out.stdout)


def one_run(key, dbs, round_number, results):
    name, setup = SETUPS[key]
    db = CLASSES[name](name, setup, dbs)
    out = results / f"{key}.{round_number}.json"
    if out.exists():
        print(f"{out.name} exists, skipped", flush=True)
        return
    print(f"{key}, round {round_number}", flush=True)
    WORK.mkdir(parents=True, exist_ok=True)
    db.start()
    try:
        pid = db.pid()
        record = {"database": name, "setup": setup, "round": round_number, "version": db.version(),
                  "settings": db.settings()}
        cpu_before = cpu_seconds(pid)
        peak = [0]
        sampler_stop = [False]

        import threading

        def sample():
            while not sampler_stop[0]:
                peak[0] = max(peak[0], memory_bytes(pid))
                time.sleep(0.5)
        sampler = threading.Thread(target=sample)
        sampler.start()
        try:
            record["load"] = tsload("load", "-target", name, "-url", db.address, "-clients", "8")
        finally:
            sampler_stop[0] = True
            sampler.join()
        record["load"]["server_cpu_seconds"] = cpu_seconds(pid) - cpu_before
        record["load"]["server_cpu_us_per_point"] = record["load"]["server_cpu_seconds"] * 1e6 / record["load"]["points"]
        record["load"]["peak_memory_bytes"] = peak[0]
        began = time.time()
        db.settle()
        record["settle_seconds"] = time.time() - began
        time.sleep(2)
        record["disk_bytes"] = disk_bytes(db.data)
        record["memory_after_load_bytes"] = memory_bytes(pid)
        record["check"] = tsload("check", "-target", name, "-url", db.address)
        if setup != "after":
            record["queries"] = []
            for kind, clients, warmup, count in QUERIES:
                cpu = cpu_seconds(pid)
                result = tsload("query", "-target", name, "-url", db.address, "-kind", kind, "-clients", str(clients),
                                "-warmup", str(warmup), "-queries", str(count), "-seed", str(round_number))
                result["server_cpu_ms_per_query"] = (cpu_seconds(pid) - cpu) * 1000 / (warmup + count)
                record["queries"].append(result)
            record["memory_after_queries_bytes"] = memory_bytes(pid)
        out.write_text(json.dumps(record, indent=2) + "\n")
        print(f"  {record['load']['points_per_second']:,.0f} points/s", flush=True)
    finally:
        db.stop()
        db.clean()


def run(args):
    results = Path(args.results)
    results.mkdir(parents=True, exist_ok=True)
    keys = args.only.split(",") if args.only else list(SETUPS)
    for round_number in range(1, args.rounds + 1):
        order = keys if round_number % 2 else list(reversed(keys))
        for key in order:
            one_run(key, args.dbs, round_number, results)


def promise(args):
    """Counts syncs while one client writes 1,000 points one after another, as README.md asks before measuring."""
    results = Path(args.results)
    results.mkdir(parents=True, exist_ok=True)
    WORK.mkdir(parents=True, exist_ok=True)
    found = {}
    for key, (name, setup) in SETUPS.items():
        db = CLASSES[name](name, setup, args.dbs)
        db.start()
        try:
            time.sleep(2)
            pids = ",".join(str(p) for p in tree(db.pid()))
            trace = subprocess.Popen(["strace", "-f", "-c", "-e", "trace=fsync,fdatasync,msync,sync_file_range",
                                      "-p", pids], stderr=subprocess.PIPE, text=True)
            time.sleep(1)
            load = tsload("load", "-target", name, "-url", db.address, "-clients", "1", "-batch", "1", "-steps", "1")
            time.sleep(1.5)
            trace.send_signal(signal.SIGINT)
            summary = trace.communicate(timeout=30)[1]
            calls = {}
            for line in summary.splitlines():
                parts = line.split()
                if parts and parts[-1] in ("fsync", "fdatasync", "msync", "sync_file_range"):
                    calls[parts[-1]] = int(parts[3])
            found[key] = {"writes": load["requests"], "syncs": calls, "points_per_second": load["points_per_second"]}
            print(key, found[key], flush=True)
        finally:
            db.stop()
            db.clean()
    (results / "promise.json").write_text(json.dumps(found, indent=2) + "\n")


def size(args):
    """Space on disk after the same load, once more for each setup, a minute after the data settled."""
    results = Path(args.results)
    WORK.mkdir(parents=True, exist_ok=True)
    found = {}
    for key, (name, setup) in SETUPS.items():
        if setup == "after":
            continue
        db = CLASSES[name](name, setup, args.dbs)
        db.start()
        try:
            load = tsload("load", "-target", name, "-url", db.address, "-clients", "8")
            db.settle()
            time.sleep(60)
            apparent = int(subprocess.run(["du", "-sb", str(db.data)], capture_output=True, text=True).stdout.split()[0])
            found[key] = {"disk_bytes": disk_bytes(db.data), "apparent_bytes": apparent, "points": load["points"]}
            print(key, found[key], flush=True)
        finally:
            db.stop()
            db.clean()
    (results / "size.json").write_text(json.dumps(found, indent=2) + "\n")


def disk(args):
    """How long the disk takes to sync 4 KiB appended to a file, as disk.py does on the dedicated server."""
    WORK.mkdir(parents=True, exist_ok=True)
    path, waits = WORK / "sync-test", []
    with open(path, "wb") as f:
        for _ in range(2000):
            f.write(b"\0" * 4096)
            began = time.perf_counter()
            os.fdatasync(f.fileno())
            waits.append((time.perf_counter() - began) * 1000)
    path.unlink()
    waits.sort()
    result = {"median_ms": waits[len(waits) // 2], "p99_ms": waits[int(len(waits) * 0.99)]}
    Path(args.results).mkdir(parents=True, exist_ok=True)
    (Path(args.results) / "disk.json").write_text(json.dumps(result, indent=2) + "\n")
    print(result)


def spread(values):
    values = sorted(values)
    return {"median": statistics.median(values), "min": values[0], "max": values[-1], "runs": len(values)}


def report(args):
    results = Path(args.results)
    runs = {}
    for path in sorted(results.glob("*.*.[0-9].json")):
        record = json.loads(path.read_text())
        runs.setdefault(f"{record['database']}.{record['setup']}", []).append(record)
    summary = {}
    for key, records in runs.items():
        entry = {
            "database": records[0]["database"], "setup": records[0]["setup"], "version": records[0]["version"],
            "settings": records[0]["settings"],
            "points_per_second": spread([r["load"]["points_per_second"] for r in records]),
            "request_p50_ms": spread([r["load"]["request_ms"]["p50"] for r in records]),
            "request_p99_ms": spread([r["load"]["request_ms"]["p99"] for r in records]),
            "server_cpu_us_per_point": spread([r["load"]["server_cpu_us_per_point"] for r in records]),
            "peak_memory_bytes": spread([r["load"]["peak_memory_bytes"] for r in records]),
            "disk_bytes": spread([r["disk_bytes"] for r in records]),
            "bytes_per_point": spread([r["disk_bytes"] / r["load"]["points"] for r in records]),
            "settle_seconds": spread([r["settle_seconds"] for r in records]),
        }
        if "queries" in records[0]:
            entry["queries"] = {}
            for index, (kind, clients, _, _) in enumerate(QUERIES):
                items = [r["queries"][index] for r in records]
                entry["queries"][f"{kind}.c{clients}"] = {
                    "p50_ms": spread([q["ms"]["p50"] for q in items]),
                    "p99_ms": spread([q["ms"]["p99"] for q in items]),
                    "queries_per_second": spread([q["queries_per_second"] for q in items]),
                    "server_cpu_ms_per_query": spread([q["server_cpu_ms_per_query"] for q in items]),
                }
        summary[key] = entry
    for extra in ("disk.json", "promise.json", "machine.json", "size.json"):
        if (results / extra).exists():
            summary[extra.removesuffix(".json")] = json.loads((results / extra).read_text())
    (results / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("run", "promise", "disk", "size"):
        sub = commands.add_parser(name)
        sub.add_argument("--dbs", required=name != "disk")
        sub.add_argument("--results", required=True)
        if name == "run":
            sub.add_argument("--rounds", type=int, default=3)
            sub.add_argument("--only", help="comma-separated setups, such as nova.before,questdb.before")
    sub = commands.add_parser("report")
    sub.add_argument("results")
    args = parser.parse_args()
    {"run": run, "promise": promise, "disk": disk, "size": size, "report": report}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
