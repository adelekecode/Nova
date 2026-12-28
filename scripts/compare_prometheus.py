#!/usr/bin/env python3
"""
Asks Nova and a real Prometheus the same random questions about the same random data, and compares the answers.

    python3 scripts/compare_prometheus.py --prometheus <folder of its release> --nova target/debug/nova-server

The folder needs the programs `prometheus` and `promtool`. Everything else is written into a temporary folder. The
number that is printed first repeats a run exactly, with --seed. The first difference ends the program with status 1,
after it was reduced to the smallest query that still shows it.

With --markers, series end and come back, which Prometheus notes with a stale marker. Its text format for data can't have
any, so both servers then get the same requests of remote write.
"""

import argparse
import json
import math
import random
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

# A round time in the past, in milliseconds. Both servers then take the data without asking how old it is.
START = 1_700_006_400_000
MINUTE = 60_000
LOOK_BACK = 5 * MINUTE
# How long the data is.
LENGTH = 60 * MINUTE

HOSTS = ["a", "b", "c", ""]
ZONES = ["1", "2", ""]
METRICS = ["requests", "errors", "temperature", "free"]
COUNTERS = ["requests", "errors"]

# In place of a value: here, the series ended. In requests, it is a NaN with exactly these bits.
MARKER = None
MARKER_BITS = (0x7FF0_0000_0000_0002).to_bytes(8, "little")

# Prometheus has no such limits, or others. Nova then has no answer to compare.
LIMITS = ("SERIES_LIMIT ", "SCAN_LIMIT ", "RESULT_LIMIT ", "MEMORY_LIMIT ", "DEADLINE_EXCEEDED ")


# Where Prometheus and Nova answer.
AREAS = ("", "/prometheus")


class Query:
    """A part of a query. Its text has a place for each of the smaller parts."""

    def __init__(self, text, *parts, is_number=False, matching=None):
        """`matching` is only set for a remainder. It says how the series of its two sides are matched."""
        self.template, self.parts, self.is_number, self.matching = text, parts, is_number, matching

    def __str__(self):
        return self.template.format(*(str(part) for part in self.parts))

    def smaller(self):
        """Returns queries that are simpler than this one: its parts, and itself with one simpler part."""
        yield from self.parts
        for position, part in enumerate(self.parts):
            for smaller in part.smaller():
                if smaller.is_number == part.is_number:
                    parts = list(self.parts)
                    parts[position] = smaller
                    yield Query(self.template, *parts, is_number=self.is_number, matching=self.matching)

    def sides(self):
        """Returns queries for the two sides of a remainder, each with the series and labels of its answer."""
        # Anything to the power of 0 is 1, so this only does the matching. Without its own parentheses, -3 ^ 0 is -1.
        left, right = self.parts
        return (
            Query(f"({{}} *{self.matching} (({{}}) ^ 0))", left, right),
            Query(f"((({{}}) ^ 0) *{self.matching} {{}})", left, right),
        )


def escape(text):
    """Keeps braces as they are when the text is used as a template."""
    return text.replace("{", "{{").replace("}", "}}")


# Data


def random_series(choose):
    """Returns the points of one series as a list of times and values."""
    step = choose.choice([1_000, 10_000, 15_000, 15_000, 60_000, 7 * MINUTE])
    moves = choose.random() < 0.3
    begin, end = 0, LENGTH
    if choose.random() < 0.3:
        begin, end = sorted(choose.randrange(LENGTH) for _ in range(2))
    times = range(begin, end + 1, step)
    if choose.random() < 0.1:
        times = [begin]
    for number, time_ in enumerate(times):
        # Some are missing, and sometimes many in a row.
        if choose.random() < 0.05 or number % 40 > 30 and step < MINUTE and begin % 3 == 0:
            continue
        yield START + time_ + (choose.randrange(1, step // 2) if moves else 0)


def random_values(choose, count, is_counter):
    if is_counter:
        value = choose.choice([0.0, 0.0, 5.0, 1e6, 1e15])
        for _ in range(count):
            # A program that starts again counts from zero again.
            value = float(choose.randrange(3)) if choose.random() < 0.02 else value + choose.randrange(20)
            yield value
        return
    kind = choose.choice(["steps", "decimals", "precise", "constant", "special"])
    value = 20.0
    for _ in range(count):
        if kind == "steps":
            value += choose.randrange(-4, 5) / 4
        elif kind == "decimals":
            value = choose.randrange(-1000, 1000) / 10
        elif kind == "precise":
            value = choose.uniform(-1, 1) * 10 ** choose.randrange(-3, 6)
        elif kind == "special":
            value = choose.choice([math.nan, math.inf, -math.inf, 0.0, -0.0, 1.0, 1.7e308, 5e-324])
        yield value


def random_data(choose):
    """Returns a map from series, as a tuple of a metric, a host, and a zone, to their points."""
    data = {}
    for metric in METRICS:
        for host in HOSTS:
            for zone in ZONES:
                if choose.random() < 0.6:
                    times = list(random_series(choose))
                    values = random_values(choose, len(times), metric in COUNTERS)
                    if times:
                        data[metric, host, zone] = list(zip(times, values))
    return data


def with_markers(choose, points):
    """Returns the points of a series that ends, that ends and comes back, or that has markers anywhere."""
    kind = choose.choice(["ends", "ends", "returns", "returns", "returns", "scattered", "only", "never"])
    if kind == "ends":
        # As when a program stops: at the time at which the next point was due, or just after the last one.
        after = points[-1][0] - points[-2][0] if len(points) > 1 else MINUTE
        return [*points, (points[-1][0] + choose.choice([after, after, 1, LOOK_BACK]), MARKER)]
    if kind == "returns":
        first = choose.randrange(len(points))
        back = points[first][0] + choose.choice([1, 15_000, MINUTE, 4 * MINUTE, LOOK_BACK, 6 * MINUTE])
        return [*points[:first], (points[first][0], MARKER), *(point for point in points[first:] if point[0] >= back)]
    if kind == "scattered":
        return [(time_, MARKER if choose.random() < 0.1 else value) for time_, value in points]
    if kind == "only":
        return [(points[0][0], MARKER)]
    return points


# Series of a metric that no random query names, for questions that are asked in every database with markers.
STEP = 15_000
LAST = START + 10 * MINUTE
END = LAST + STEP
BACK = START + 12 * MINUTE


def ended_series():
    """Returns counters, of which most end."""

    def count(first, last):
        return [(time_, float(number)) for number, time_ in enumerate(range(first, last + 1, STEP))]

    whole = count(START, START + 20 * MINUTE)
    return {
        ("ended", "ends", ""): [*count(START, LAST), (END, MARKER)],
        # The program starts again, and counts from zero.
        ("ended", "returns", ""): [*count(START, LAST), (END, MARKER), *count(BACK, START + 20 * MINUTE)],
        # Only one point is missing, and the count goes on.
        ("ended", "between", ""): [(time_, MARKER if time_ == END else value) for time_, value in whole],
        # As when what sends the data stops too: nothing says that the series ended.
        ("ended", "silent", ""): count(START, LAST),
    }


def ended_queries():
    """Returns questions about these series, and the times at which a marker, or a point, begins or stops to count."""
    selectors = ["ended", "ended offset 1m", "sum(ended)", "count(ended)", "ended - ended offset 1m"]
    names = "rate increase irate delta count_over_time last_over_time present_over_time avg_over_time".split()
    selectors += [f"{name}(ended[{length}])" for name in names for length in ("15s", "2m", "5m")]
    # Exactly the time of a point or a marker, or as long before as the question looks back.
    edges = [time_ + back for time_ in (LAST, END, BACK) for back in (0, STEP, 2 * MINUTE, LOOK_BACK)]
    for text in selectors:
        query = Query(escape(text))
        yield query, (START, START + 27 * MINUTE, STEP)
        for edge in edges:
            yield query, (edge - 2, edge + 2, 1)


def write_key(series):
    metric, host, zone = series
    labels = [f'{name}="{value}"' for name, value in (("host", host), ("zone", zone)) if value]
    return metric + ("{" + ",".join(labels) + "}" if labels else "")


def write_number(value):
    return {math.inf: "+Inf", -math.inf: "-Inf"}.get(value, "NaN" if math.isnan(value) else repr(value))


def openmetrics(data):
    lines, last = [], None
    for series, points in sorted(data.items()):
        if series[0] != last:
            last = series[0]
            lines.append(f"# TYPE {last} unknown")
        for time_, value in points:
            lines.append(f"{write_key(series)} {write_number(value)} {time_ // 1000}.{time_ % 1000:03}")
    return "\n".join([*lines, "# EOF", ""])


def varint(number_):
    text = bytearray()
    while number_ >= 0x80:
        text.append(number_ & 0x7F | 0x80)
        number_ >>= 7
    return bytes([*text, number_])


def field(number_, text):
    """Returns a field of Protocol Buffers that has bytes."""
    return varint(number_ << 3 | 2) + varint(len(text)) + text


def snappy(text):
    """Returns the format of Snappy, but without making anything smaller."""
    pieces = [text[at : at + 0x1_0000] for at in range(0, len(text), 0x1_0000)]
    return varint(len(text)) + b"".join(b"\xf4" + (len(piece) - 1).to_bytes(2, "little") + piece for piece in pieces)


def write_requests(data):
    """Returns the bodies of remote write 1.0 that bring all points, the oldest first, as Prometheus needs them."""
    points = sorted((time_, series, value) for series, points in data.items() for time_, value in points)
    for first in range(0, len(points), 2_000):
        samples = {}
        for time_, series, value in points[first : first + 2_000]:
            bits = MARKER_BITS if value is MARKER else struct.pack("<d", value)
            samples.setdefault(series, []).append(field(2, b"\x09" + bits + b"\x10" + varint(time_)))
        message = b""
        for series, encoded in samples.items():
            # In the order of their names, and without those that are empty.
            labels = [(name, value) for name, value in zip(("__name__", "host", "zone"), series) if value]
            text = b"".join(field(1, field(1, name.encode()) + field(2, value.encode())) for name, value in labels)
            message += field(1, text + b"".join(encoded))
        yield snappy(message)


# Queries


def selector(choose):
    metric = choose.choice(METRICS)
    conditions = []
    if choose.random() < 0.15:
        metric, names = "", choose.sample(METRICS, 2)
        conditions.append(choose.choice([f'__name__="{names[0]}"', f'__name__=~"{"|".join(names)}"', '__name__=~".*r.*"']))
    for label, values in (("host", HOSTS), ("zone", ZONES)):
        if choose.random() < 0.35:
            value, other = choose.choice(values), choose.choice(values)
            test = choose.choice(["=", "!=", "=~", "!~"])
            if "~" in test:
                value = choose.choice([f"{value}|{other}", ".*", ".+", "[ab1]", f"{value}.*", "x?"])
            conditions.append(f'{label}{test}"{value}"')
    return metric + "{" + ",".join(conditions) + "}"


def offset(choose):
    return choose.choice([" offset 1m", " offset -90s", " offset 5m", " offset 1ms"]) if choose.random() < 0.15 else ""


def window(choose):
    length = choose.choice(["15s", "30s", "1m", "90s", "2m", "5m", "7m", "20m", "1ms"])
    return escape(f"{selector(choose)}[{length}]{offset(choose)}")


def number(choose, depth):
    if depth > 0 and choose.random() < 0.3:
        operator = choose.choice(["+", "-", "*", "/", "%", "^"])
        left, right = number(choose, depth - 1), number(choose, depth - 1)
        return Query(f"({{}} {operator} {{}})", left, right, is_number=True, matching="" if operator == "%" else None)
    return Query(choose.choice(["0", "1", "2", "0.5", "-3", "100", "NaN", "Inf", "time()"]), is_number=True)


def grouping(choose):
    labels = choose.choice(["", "host", "zone", "host, zone", "other", "__name__, host"])
    return choose.choice(["", f" by ({labels})", f" without ({labels})"])


def vector(choose, depth):
    kind = choose.random() if depth > 0 else choose.random() / 2
    if kind < 0.2:
        return Query(escape(selector(choose) + offset(choose)))
    if kind < 0.5:
        name = choose.choice(
            "rate increase irate delta avg_over_time min_over_time max_over_time sum_over_time count_over_time "
            "last_over_time present_over_time stddev_over_time stdvar_over_time quantile_over_time".split()
        )
        first = choose.choice(["0.5, ", "0, ", "1, ", "0.99, ", "-1, ", "2, "]) if name == "quantile_over_time" else ""
        return Query(f"{name}({first}{window(choose)})")
    if kind < 0.7:
        name = choose.choice(["sum", "avg", "min", "max", "count"])
        return Query(f"{name}{grouping(choose)} ({{}})", vector(choose, depth - 1))
    if kind < 0.75:
        return Query("(-{})", vector(choose, depth - 1))
    operator = choose.choice(["+", "-", "*", "/", "%", "^", "==", "!=", ">", "<", ">=", "<="])
    if operator in ("==", "!=", ">", "<", ">=", "<=") and choose.random() < 0.4:
        operator += " bool"
    if kind < 0.87:
        parts = [vector(choose, depth - 1), number(choose, 1)]
        choose.shuffle(parts)
        return Query(f"({{}} {operator} {{}})", *parts, matching="" if operator == "%" else None)
    labels = choose.choice(["", "host", "zone", "host, zone"])
    matching = choose.choice(["", "", f" on ({labels})", f" ignoring ({labels})"])
    parts = [vector(choose, depth - 1), vector(choose, depth - 1)]
    return Query(f"({{}} {operator}{matching} {{}})", *parts, matching=matching if operator == "%" else None)


# Asked in every database, before the random queries. Prometheus answers -84 and Nova -88, see `is_rounded`.
ROUNDED = Query(
    "({} % {})", Query("((-51.1) ^ 13)", is_number=True), Query("100", is_number=True), is_number=True, matching=""
)


def random_times(choose, data):
    """Returns start, end, and step. Many steps are exactly where a point just belongs to a window, or just doesn't."""
    times = [time_ for points in data.values() for time_, _ in points]
    edge = choose.choice([0, 15_000, 30_000, MINUTE, 90_000, 2 * MINUTE, LOOK_BACK])
    start = choose.choice(times) + edge + choose.choice([0, 0, 0, -1, 1])
    if choose.random() < 0.2:
        return start, start, 1_000
    step = choose.choice([1, 999, 1_000, 15_000, 30_000, MINUTE, 90_000, 5 * MINUTE, 11 * MINUTE])
    return start, start + step * choose.randrange(1, 120) + choose.randrange(step), step


# Servers


def free_ports(count):
    """Returns ports that nothing uses. All are held until the last is found, so that none comes twice."""
    listeners = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports = [listener.getsockname()[1] for listener in listeners]
    for listener in listeners:
        listener.close()
    return ports


class Server:
    """A program that answers at an address, until the block ends."""

    def __init__(self, command, port, ready, log):
        self.address, self.ready, self.log = f"http://127.0.0.1:{port}", ready, log
        with log.open("w") as output:
            self.process = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT)

    def __enter__(self):
        for _ in range(600):
            try:
                with urllib.request.urlopen(self.address + self.ready, timeout=5):
                    return self
            except OSError:
                if self.process.poll() is not None:
                    break
                time.sleep(0.1)
        self.process.kill()
        sys.exit(f"{self.process.args[0]} didn't start:\n{self.log.read_text()[-4000:]}")

    def __exit__(self, *_):
        self.process.terminate()
        self.process.wait()

    def send(self, path, body, headers=None):
        request = urllib.request.Request(self.address + path, data=body, headers=headers or {})
        try:
            with urllib.request.urlopen(request, timeout=120) as answer:
                return answer.status, answer.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()


def ask(server, area, query, times):
    """Returns the kind of the result with its series, or the text of an error."""
    start, end, step = (f"{time_ / 1000:.3f}" for time_ in times)
    parameters = {"query": str(query)}
    if start == end:
        path, parameters["time"] = "query", start
    else:
        path = "query_range"
        parameters.update(start=start, end=end, step=step)
    status, body = server.send(f"{area}/api/v1/{path}", urllib.parse.urlencode(parameters).encode())
    answer = json.loads(body)
    if answer["status"] != "success":
        if status not in (400, 422) and not answer["error"].startswith(LIMITS):
            sys.exit(f"{server.address} failed with {status} for {query}: {answer['error']}")
        return None, answer["error"]
    kind, result = answer["data"]["resultType"], answer["data"]["result"]
    if kind == "scalar":
        result = [{"metric": {}, "value": result}]
    series = {}
    for one in result:
        key = tuple(sorted(one["metric"].items()))
        assert key not in series, f"{server.address} returned {key} twice for {query}"
        points = one["values"] if "values" in one else [one["value"]]
        series[key] = {round(time_ * 1000): float(value) for time_, value in points}
    return kind, series


def is_close(a, b):
    if math.isnan(a) or math.isnan(b):
        return math.isnan(a) and math.isnan(b)
    # The last digits depend on the order in which numbers are added.
    return a == b or math.isclose(a, b, rel_tol=1e-12, abs_tol=1e-12)


def difference(expected, found):
    """Says how two answers differ, or returns None."""
    (kind, series), (found_kind, found_series) = expected, found
    if kind is None and found_kind is None:
        return None
    if found_kind is None:
        return None if found_series.startswith(LIMITS) else f"only Nova refuses it: {found_series}"
    if kind is None:
        return f"only Prometheus refuses it: {series}"
    if kind != found_kind:
        return f"Prometheus returns a {kind}, and Nova a {found_kind}"
    if series.keys() != found_series.keys():
        return f"only Prometheus has {list(series.keys() - found_series)}, only Nova {list(found_series.keys() - series)}"
    for key, points in series.items():
        others = found_series[key]
        for time_ in sorted(points.keys() | others):
            a, b = points.get(time_), others.get(time_)
            if a is None or b is None or not is_close(a, b):
                return f"at {time_} for {dict(key)}, Prometheus has {a}, and Nova {b}"
    return None


def compare(servers, query, times):
    expected, found = (ask(server, area, query, times) for server, area in zip(servers, AREAS))
    return expected, difference(expected, found)


def reduce(servers, query, times):
    """Finds the smallest part of a query, and a single step, that still differ."""
    while True:
        for smaller in query.smaller():
            if compare(servers, smaller, times)[1]:
                query = smaller
                break
        else:
            break
    start, end, step = times
    for step_ in range(start, end + 1, step):
        if compare(servers, query, (step_, step_, step))[1]:
            return query, (step_, step_, step)
    return query, times


def remainder(a, b):
    """Returns what both servers answer for a % b."""
    return math.nan if math.isnan(a) or math.isnan(b) or math.isinf(a) or b == 0 else math.fmod(a, b)


def is_rounded(servers, query, times):
    """
    Returns whether the answers for a reduced query only differ because `%` makes the last digits of its left side the
    first ones of its answer. Then both servers agree about the two sides, up to these digits, and the answer of each is
    exactly the remainder of its own sides.
    """
    if query.matching is None:
        return False
    sides = query.sides()
    if any(compare(servers, side, times)[1] for side in sides):
        return False
    for server, area in zip(servers, AREAS):
        kind, series = ask(server, area, query, times)
        (left_kind, left), (right_kind, right) = (ask(server, area, side, times) for side in sides)
        if None in (kind, left_kind, right_kind) or not series.keys() == left.keys() == right.keys():
            return False
        for key, points in series.items():
            if not points.keys() == left[key].keys() == right[key].keys():
                return False
            for time_, value in points.items():
                expected = remainder(left[key][time_], right[key][time_])
                if value != expected and not (math.isnan(value) and math.isnan(expected)):
                    return False
    return True


def report(servers, data, query, times):
    print(f"\nThe answers differ for {query}\nfrom {times[0]} to {times[1]} with a step of {times[2]} ms:")
    print(compare(servers, query, times)[1])
    print("\nThe data up to 25 minutes before:")
    for series, points in sorted(data.items()):
        if series[0] in str(query) or "__name__" in str(query):
            shown = [(time_, "marker" if value is MARKER else repr(value)) for time_, value in points]
            near = [f"{time_}: {value}" for time_, value in shown if times[0] - 25 * MINUTE <= time_ <= times[1] + 2 * MINUTE]
            print(write_key(series), ", ".join(near[-200:]))


def queries(choose, data, options):
    """Returns the queries for one database with their times."""
    yield ROUNDED, (START, START, 1_000)
    if options.markers:
        yield from ended_queries()
    for _ in range(options.queries):
        query = vector(choose, choose.randrange(4)) if choose.random() < 0.95 else number(choose, 3)
        yield query, random_times(choose, data)


def create_blocks(options, data, folder, blocks):
    """Creates the database of Prometheus from a text."""
    text, log = folder / "data.om", folder / "promtool.log"
    text.write_text(openmetrics(data))
    with log.open("w") as output:
        command = [options.prometheus / "promtool", "tsdb", "create-blocks-from", "openmetrics", text, blocks]
        if subprocess.run(command, stdout=output, stderr=subprocess.STDOUT).returncode:
            sys.exit(f"promtool failed:\n{log.read_text()[-4000:]}")


def write_lines(choose, data, server):
    """Sends all points to Nova, in any order."""
    lines = [f"{write_key(key)} {time_} {write_number(value)}" for key, points in data.items() for time_, value in points]
    choose.shuffle(lines)
    for first in range(0, len(lines), 5_000):
        status, body = server.send("/v1/write", "\n".join(lines[first : first + 5_000]).encode())
        if status != 200:
            sys.exit(f"Nova refused the data: {body.decode()}")


def write_remotely(data, servers):
    """Sends the same requests with all points and markers to both servers."""
    headers = {
        "Content-Type": "application/x-protobuf",
        "Content-Encoding": "snappy",
        "X-Prometheus-Remote-Write-Version": "0.1.0",
    }
    for body in write_requests(data):
        for server, area in zip(servers, AREAS):
            status, answer = server.send(f"{area}/api/v1/write", body, headers)
            if status not in (200, 204):
                sys.exit(f"{server.address} refused the data with {status}: {answer.decode()}")
    # If the markers were ordinary numbers for both, they would agree as well, and nothing would be tested.
    for time_, count in ((END - 1, 1), (END, 0)):
        kind, series = ask(servers[0], AREAS[0], 'ended{host="ends"}', (time_, time_, 1_000))
        if kind != "vector" or len(series) != count:
            sys.exit(f"Prometheus doesn't take the markers as such: at {time_}, it has {series}")


def check_one_database(options, seed, folder):
    """
    Returns how many answers had series, were empty, or were errors, and how many only differ by rounding. Ends the
    program if one differs otherwise.
    """
    choose = random.Random(seed)
    data = random_data(choose)
    blocks = folder / "prometheus"
    if options.markers:
        data = {series: with_markers(choose, points) for series, points in data.items()} | ended_series()
    else:
        create_blocks(options, data, folder, blocks)
    config = folder / "prometheus.yml"
    config.write_text("global: {}\n")
    port, nova_port, native_port = free_ports(3)
    prometheus = [options.prometheus / "prometheus", f"--config.file={config}", f"--storage.tsdb.path={blocks}"]
    prometheus += [f"--web.listen-address=127.0.0.1:{port}", "--storage.tsdb.retention.time=100y"]
    if options.markers:
        prometheus.append("--web.enable-remote-write-receiver")
    nova = [options.nova, "--listen", f"127.0.0.1:{native_port}", "--http-listen", f"127.0.0.1:{nova_port}"]
    nova += ["--data-dir", folder / "nova", "--no-banner"]
    counts = {"with series": 0, "empty": 0, "errors": 0, "rounded": 0}
    with (
        Server(prometheus, port, "/-/ready", folder / "prometheus.log") as reference,
        Server(nova, nova_port, "/ready", folder / "nova.log") as server,
    ):
        servers = reference, server
        if options.markers:
            write_remotely(data, servers)
        else:
            write_lines(choose, data, server)
        for query, times in queries(choose, data, options):
            (kind, series), problem = compare(servers, query, times)
            if problem:
                reduced = reduce(servers, query, times)
                if is_rounded(servers, *reduced):
                    counts["rounded"] += 1
                    continue
                print(f"{query} from {times[0]} to {times[1]} with a step of {times[2]} ms: {problem}")
                report(servers, data, *reduced)
                sys.exit(1)
            counts["errors" if kind is None else "with series" if series else "empty"] += 1
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--prometheus", type=Path, required=True, help="the folder of a release of Prometheus")
    parser.add_argument("--nova", type=Path, required=True, help="the program nova-server")
    parser.add_argument("--seed", type=int, default=random.randrange(2**32), help="repeats a run")
    parser.add_argument("--databases", type=int, default=5, help="how often to begin with new data")
    parser.add_argument("--first-database", type=int, default=1, help="skips those before it, to repeat a later one")
    parser.add_argument("--queries", type=int, default=1_000, help="how many to send to each database")
    parser.add_argument("--markers", action="store_true", help="sends series that end, with stale markers")
    options = parser.parse_args()
    print(f"--seed {options.seed}{' --markers' if options.markers else ''}", flush=True)
    total = {}
    for number_ in range(options.first_database - 1, options.first_database - 1 + options.databases):
        with tempfile.TemporaryDirectory() as folder:
            counts = check_one_database(options, f"{options.seed} {number_}", Path(folder))
        print(f"database {number_ + 1}: {counts}", flush=True)
        total = {name: total.get(name, 0) + count for name, count in counts.items()}
    # If nearly all were empty or refused, agreeing would mean little.
    if total["with series"] * 3 < sum(total.values()):
        sys.exit(f"too few queries had a result: {total}")


if __name__ == "__main__":
    main()
