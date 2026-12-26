"""Checks that everything a real Prometheus sends arrives in Nova. See scripts/README.md.

    cargo build -p nova-server
    python3 scripts/prometheus.py path/to/prometheus

Nova is stopped, killed, and runs out of disk space meanwhile. In the end, both must have the same samples, except for
the series that Nova can't store. Then Prometheus sends as a user that may only use some metrics: Nova must have the
samples of those, and refuse the others.
"""

import argparse
import base64
import hashlib
import os
import http.client
import http.server
import json
import math
import pathlib
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unicodedata
import urllib.parse
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
PATH = "/prometheus/api/v1/write"
PASSWORD = "only-for-this-test"
LOGIN = "Basic " + base64.b64encode(f"default:{PASSWORD}".encode()).decode()
WRITTEN = "X-Prometheus-Remote-Write-Samples-Written"
SERIES_ENDED = struct.pack("<Q", 0x7FF0000000000002)


def limit(name):
    """Returns a limit of Nova."""
    for file in (ROOT / "crates/types/src").glob("*.rs"):
        if found := re.search(rf"pub const {name}: usize = (\w+);", file.read_text()):
            # It can be the same as another limit.
            return limit(found[1]) if found[1][0].isalpha() else int(found[1])
    sys.exit(f"{name} isn't in crates/types anymore. This script needs it")


MAX_LABELS = limit("MAX_LABELS")
MAX_SERIES_BYTES = limit("MAX_WRITTEN_SERIES_BYTES")
LABEL_BYTES = limit("STORED_LABEL_BYTES")


def size(labels):
    """Returns how much of its limit a series takes."""
    others = [(name, value) for name, value in labels.items() if name != "__name__"]
    return len(labels["__name__"]) + sum(len((name + value).encode()) + LABEL_BYTES for name, value in others)


def can_be_stored(labels):
    """Says whether Nova can store a series, without asking it."""
    return (
        re.fullmatch(r"[A-Za-z0-9_.:-]+", labels["__name__"]) is not None
        and len(labels) - 1 <= MAX_LABELS
        and size(labels) <= MAX_SERIES_BYTES
    )


def key(labels):
    return tuple(sorted(labels.items()))


def bits(value):
    """Two values are the same if this is. How a NaN is written doesn't say which one it is.

    Prometheus doesn't send a value that equals 0, and -0 does, so Nova receives 0 then.
    """
    if math.isnan(value):
        return "nan"
    return struct.pack("<d", 0.0 if value == 0 else value)


class Target:
    """The program that Prometheus watches."""

    def __init__(self):
        self.has_more = True
        self.collected = 0
        # Prometheus adds these to every series that it collects.
        self.added = {}

    def metrics(self):
        number = self.collected
        self.collected += 1
        letters = [chr(code) for code in range(0x20, 0x3000) if unicodedata.category(chr(code)) not in ("Cc", "Cs", "Cn")]
        long = {"__name__": "test_bytes", "size": "", "long": "", **self.added}
        letters_left = MAX_SERIES_BYTES - size(long)
        labels_left = MAX_LABELS - len(self.added)
        texts = ["".join(letters[start : start + 50]) for start in range(0, len(letters), 50)]
        lines = [
            # It starts again every seven times.
            series("test_requests_total", {}, number % 7 * 100),
            series("test_wave", {}, math.sin(number) * 1e-9),
            series("test_huge", {}, 1.7976931348623157e308),
            series("test_tiny", {}, 5e-324),
            series("test_zero", {}, -0.0),
            series("test_nan", {}, math.nan),
            series("test_infinity", {"sign": "+"}, math.inf),
            series("test_infinity", {"sign": "-"}, -math.inf),
            *(
                series("test_bytes", {"size": name, "long": "x" * (letters_left - len(name) + more)}, number)
                for name, more in (("longest", 0), ("too long", 1))
            ),
            series("test_labels", labels(labels_left), number),
            series("test_too_many_labels", labels(labels_left + 1), number),
            f'test_name_of_label{{"http route"="/"}} {number}',
            f'{{"test with spaces"}} {number}',
            *(series("test_text", {"text": text}, number) for text in texts),
            *(series("test_control", {"text": text}, number) for text in ("a\nb", "a\tb", "a\x7fb")),
            *(series("test_seconds_bucket", {"le": le}, number) for le in ("0.5", "1.0", "+Inf")),
            series("test_seconds_sum", {}, number * 0.3),
            series("test_seconds_count", {}, number),
        ]
        if self.has_more:
            lines += [series("test_disappearing", {"number": str(one)}, number) for one in range(20)]
        # Enough for several requests each time.
        lines += [series("test_many", {"number": str(one)}, one + number / 8) for one in range(5_000)]
        return "\n".join(["# HELP test_wave Something.", "# TYPE test_wave gauge", *lines, ""])


def labels(count):
    return {f"label_{number}": str(number) for number in range(count)}


def series(name, labels, value):
    escape = {"\\": "\\\\", '"': '\\"', "\n": "\\n"}
    inside = ",".join(
        f'{name}="{"".join(escape.get(letter, letter) for letter in value)}"' for name, value in labels.items()
    )
    return f"{name}{{{inside}}} {value!r}"


class Listener:
    """Reads every request on its way from Prometheus to Nova, since neither shows the notes that a series ended."""

    def __init__(self, nova_port, fits=can_be_stored):
        """`fits` says whether Nova stores a series, from its labels."""
        self.nova_port = nova_port
        self.fits = fits
        self.lock = threading.Lock()
        self.ended = set()
        self.statuses = {}
        self.refused = 0
        self.problems = []

    def forward(self, body, headers):
        connection = http.client.HTTPConnection("127.0.0.1", self.nova_port, timeout=60)
        try:
            names = ("Authorization", "Content-Type", "Content-Encoding", "User-Agent", WRITTEN)
            headers = {name: headers[name] for name in names if headers[name]}
            connection.request("POST", PATH, body, headers)
            answer = connection.getresponse()
            text = answer.read()
        except (OSError, http.client.HTTPException):
            # Nova is away, or was killed. The message can be in there anyway.
            with self.lock:
                self.statuses["none"] = self.statuses.get("none", 0) + 1
            return None
        finally:
            connection.close()
        with self.lock:
            self.statuses[answer.status] = self.statuses.get(answer.status, 0) + 1
            if answer.status in (204, 400):
                self.look_at(body, answer, text.decode())
            elif answer.status != 503:
                self.problems.append(f"{answer.status} {text.decode()}")
        return answer.status, answer.getheaders(), text

    def look_at(self, body, answer, text):
        message = read_message(expand(body))
        samples = sum(len(samples) for _, samples in message)
        stored = answer.getheader(WRITTEN)
        fitting = sum(len(samples) for labels, samples in message if self.fits(labels))
        if stored is None or int(stored) != fitting:
            self.problems.append(f"{stored} of {samples} samples were stored instead of {fitting}: {text}")
            return
        if (answer.status == 204) != (fitting == samples):
            self.problems.append(f"the status {answer.status} is wrong for {fitting} of {samples} samples")
        self.refused += samples - fitting
        for labels, samples in message:
            for at, value in samples:
                if value == SERIES_ENDED:
                    self.ended.add((key(labels), at))


def expand(body):
    """Expands what was compressed with Snappy."""
    size, at = read_number(body, 0)
    output = bytearray()
    while at < len(body):
        tag = body[at]
        at += 1
        if tag & 3 == 0:
            length = tag >> 2
            if length >= 60:
                more = length - 59
                length = int.from_bytes(body[at : at + more], "little")
                at += more
            output += body[at : at + length + 1]
            at += length + 1
            continue
        if tag & 3 == 1:
            length, back = (tag >> 2 & 7) + 4, tag >> 5 << 8 | body[at]
            at += 1
        else:
            more = 2 if tag & 3 == 2 else 4
            length, back = (tag >> 2) + 1, int.from_bytes(body[at : at + more], "little")
            at += more
        for _ in range(length):
            output.append(output[-back])
    assert len(output) == size
    return bytes(output)


def read_number(text, at):
    number = shift = 0
    while True:
        byte = text[at]
        at += 1
        number |= (byte & 0x7F) << shift
        shift += 7
        if byte < 0x80:
            return number, at


def read_fields(text):
    at = 0
    while at < len(text):
        tag, at = read_number(text, at)
        if tag & 7 == 0:
            value, at = read_number(text, at)
        elif tag & 7 == 1:
            value, at = text[at : at + 8], at + 8
        else:
            assert tag & 7 == 2, tag
            length, at = read_number(text, at)
            value, at = text[at : at + length], at + length
        yield tag >> 3, value


def read_message(text):
    """Returns the labels and samples of each series."""
    message = []
    for number, part in read_fields(text):
        if number != 1:
            continue
        labels, samples = {}, []
        for number, value in read_fields(part):
            fields = dict(read_fields(value))
            if number == 1:
                labels[fields.get(1, b"").decode()] = fields.get(2, b"").decode()
            elif number == 2:
                at = fields.get(2, 0)
                samples.append((at - (1 << 64) if at >> 63 else at, fields.get(1, bytes(8))))
        message.append((labels, samples))
    return message


def serve(answer):
    """Answers requests on a port of its own, which is returned. `answer` gets a request."""

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def respond(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            result = answer(body, self.headers)
            if result is None:
                # As if nobody was there.
                self.close_connection = True
                return
            status, headers, text = result
            self.send_response(status)
            for name, value in headers:
                if name.lower() in ("content-type", "retry-after", WRITTEN.lower()):
                    self.send_header(name, value)
            if status != 204:
                self.send_header("Content-Length", str(len(text)))
            self.end_headers()
            self.wfile.write(text)

        do_GET = do_POST = respond

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_port


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


class Nova:
    def __init__(self, program, folder, users=""):
        """`users` is what the users file has, besides `default` of the password file. Without any, there is no such
        file, since Nova refuses one without users."""
        self.program = program
        self.folder = folder
        self.port = free_port()
        self.log = open(folder / "nova.log", "w")
        self.process = None
        (folder / "password").write_text(PASSWORD)
        (folder / "password").chmod(0o600)
        self.environment = dict(os.environ)
        if users:
            (folder / "users.toml").write_text(users)
            self.environment["NOVA_USERS_FILE"] = str(folder / "users.toml")

    def start(self, *options):
        command = [self.program, "--listen", "127.0.0.1:0", "--http-listen", f"127.0.0.1:{self.port}", "--no-banner"]
        command += ["--data-dir", self.folder / "nova", "--password-file", self.folder / "password", *options]
        self.process = subprocess.Popen(command, stdout=self.log, stderr=self.log, env=self.environment)
        wait_for(f"http://127.0.0.1:{self.port}/ready", self.process, self.folder / "nova.log")

    def stop(self, how=signal.SIGTERM):
        self.process.send_signal(how)
        self.process.wait(60)

    def samples(self, name):
        address = f"http://127.0.0.1:{self.port}/v1/query"
        request = urllib.request.Request(address, f"{name} 0 9000000000000".encode(), {"Authorization": LOGIN})
        with urllib.request.urlopen(request, timeout=60) as answer:
            # Otherwise, -0 would become 0.
            found = json.load(answer, parse_int=float)
        return {
            key({"__name__": one["metric"], **one["labels"]}): {int(at): float(value) for at, value in one["points"]}
            for one in found["series"]
        }


def wait_for(address, process, log):
    for _ in range(300):
        if process.poll() is not None:
            said = "\n".join(log.read_text().splitlines()[-20:])
            sys.exit(f"{process.args[0]} ended with {process.returncode}:\n{said}")
        try:
            with urllib.request.urlopen(address, timeout=5):
                return
        except OSError:
            time.sleep(0.1)
    sys.exit(f"{address} didn't answer in time")


class Prometheus:
    def __init__(self, program, folder, target_port, nova_port, user="default"):
        """Sends as `user`, whose password is in the file of that name in `folder`, or in `password`."""
        password = folder / (user if user != "default" else "password")
        (folder / "prometheus.yml").write_text(f"""
global:
  scrape_interval: 1s
  scrape_timeout: 1s
scrape_configs:
  - job_name: test
    static_configs:
      - targets: ["127.0.0.1:{target_port}"]
remote_write:
  - url: http://127.0.0.1:{nova_port}{PATH}
    basic_auth:
      username: {user}
      password_file: {password}
    queue_config:
      batch_send_deadline: 1s
    metadata_config:
      send_interval: 5s
""")
        self.address = f"http://127.0.0.1:{free_port()}"
        command = [program, f"--config.file={folder / 'prometheus.yml'}", f"--storage.tsdb.path={folder / 'prometheus'}"]
        command.append(f"--web.listen-address={self.address.removeprefix('http://')}")
        with open(folder / "prometheus.log", "w") as log:
            self.process = subprocess.Popen(command, stdout=log, stderr=log)
        wait_for(f"{self.address}/-/ready", self.process, folder / "prometheus.log")

    def samples(self):
        """Returns everything that it has."""
        query = urllib.parse.urlencode({"query": '{__name__=~".+"}[1h]'})
        with urllib.request.urlopen(f"{self.address}/api/v1/query?{query}", timeout=60) as answer:
            found = json.load(answer)["data"]["result"]
        return {
            key(one["metric"]): {round(at * 1000): float(value) for at, value in one["values"]} for one in found
        }

    def counter(self, name):
        with urllib.request.urlopen(f"{self.address}/metrics", timeout=60) as answer:
            lines = answer.read().decode().splitlines()
        return sum(float(line.rsplit(" ", 1)[1]) for line in lines if re.match(rf"{name}[{{ ]", line))


def compare(prometheus, nova, until):
    """Returns how the samples until some time differ."""
    expected = {
        name: {at: bits(value) for at, value in samples.items() if at <= until}
        for name, samples in prometheus.samples().items()
    }
    expected = {name: samples for name, samples in expected.items() if samples}
    storable = {name for name in expected if can_be_stored(dict(name))}
    found = {}
    for metric in {dict(name)["__name__"] for name in storable}:
        found.update(nova.samples(metric))
    found = {name: {at: bits(value) for at, value in samples.items() if at <= until} for name, samples in found.items()}
    differences = [f"{dict(name)} isn't in Prometheus" for name, samples in found.items() if samples and name not in storable]
    for name in storable:
        missing = expected[name].items() - found.get(name, {}).items()
        unknown = found.get(name, {}).items() - expected[name].items()
        if missing or unknown:
            differences.append(f"{dict(name)}: missing {sorted(missing)[:3]}, unknown {sorted(unknown)[:3]}")
    return differences, expected, storable


def check(arguments, folder):
    target = Target()
    kind = [("Content-Type", "text/plain; version=1.0.0; escaping=allow-utf-8; charset=utf-8")]
    target_port = serve(lambda body, headers: (200, kind, target.metrics().encode()))
    target.added = {"instance": f"127.0.0.1:{target_port}", "job": "test"}
    nova = Nova(arguments.nova, folder)
    listener = Listener(nova.port)
    nova.start()
    prometheus = Prometheus(arguments.prometheus, folder, target_port, serve(listener.forward))
    try:
        step("everything works", 10)
        target.has_more = False
        step("some series have ended", 5)
        nova.stop(signal.SIGKILL)
        step("Nova was killed", 8)
        nova.start()
        for _ in range(5):
            step("Nova is back", 2)
            nova.stop(signal.SIGKILL)
            nova.start()
        step("it was killed five more times", 5)
        nova.stop()
        nova.start("--min-free-disk-bytes", "1000000000000000000")
        step("the disk seems to be full", 8)
        nova.stop()
        nova.start()
        step("there is space again", 5)

        until = int(time.time() * 1000)
        for _ in range(30):
            time.sleep(2)
            differences, expected, storable = compare(prometheus, nova, until)
            failed = prometheus.counter("prometheus_remote_storage_samples_failed_total")
            if not differences and failed == listener.refused:
                break
        samples = sum(map(len, expected.values()))
        print(f"{samples} samples of {len(expected)} series, {len(storable)} of which can be stored")
        print(f"requests with each status: {listener.statuses}")
        print(f"{listener.refused} samples were refused, and {failed:.0f} for Prometheus")
        print(f"{len(listener.ended)} notes that a series ended")
        problems = listener.problems[:5] + differences[:20]
        if failed != listener.refused:
            problems.append("they don't agree on how many samples were refused")
        if sum(dict(name)["__name__"] == "test_disappearing" for name, _ in listener.ended) != 20:
            problems.append("there isn't one note for each series that ended")
        if len(expected) - len(storable) != 3:
            problems.append("other series than expected can't be stored")
        if not {204, 400, 503, "none"} <= listener.statuses.keys():
            problems.append("not everything happened that should be tested")
        return problems
    finally:
        prometheus.process.kill()
        prometheus.process.wait()
        nova.stop(signal.SIGKILL)


# What the user `team` may use, of what the target has.
ALLOWED = ("test_wave", "test_seconds_bucket", "test_seconds_sum", "test_seconds_count")


def check_limited(arguments, folder):
    """Prometheus sends as a user that may only use some metrics."""
    target = Target()
    kind = [("Content-Type", "text/plain; version=1.0.0; escaping=allow-utf-8; charset=utf-8")]
    target_port = serve(lambda body, headers: (200, kind, target.metrics().encode()))
    target.added = {"instance": f"127.0.0.1:{target_port}", "job": "test"}
    team_password = "only-for-the-team"
    (folder / "team").write_text(team_password)
    users = (
        '[users.team]\nrights = ["read", "write"]\n'
        f'password_sha256 = ["{hashlib.sha256(team_password.encode()).hexdigest()}"]\n'
        'metrics = ["test_wave", "test_seconds_*"]\n'
    )
    nova = Nova(arguments.nova, folder, users)
    listener = Listener(nova.port, lambda labels: can_be_stored(labels) and labels.get("__name__") in ALLOWED)
    nova.start()
    prometheus = Prometheus(arguments.prometheus, folder, target_port, serve(listener.forward), "team")
    try:
        step("Prometheus sends as a user that may only use some metrics", 10)
        until = int(time.time() * 1000)
        problems = []
        for _ in range(30):
            time.sleep(2)
            expected = {
                name: {at: bits(value) for at, value in samples.items() if at <= until}
                for name, samples in prometheus.samples().items()
                if dict(name)["__name__"] in ALLOWED
            }
            found = {}
            for metric in ALLOWED:
                found.update(nova.samples(metric))
            found = {name: {at: bits(value) for at, value in samples.items() if at <= until} for name, samples in found.items()}
            problems = [
                f"{dict(name)}: missing {sorted(expected[name].items() - found.get(name, {}).items())[:3]}"
                for name in expected
                if not expected[name].items() <= found.get(name, {}).items()
            ]
            failed = prometheus.counter("prometheus_remote_storage_samples_failed_total")
            if not problems and expected and failed == listener.refused > 0:
                break
        print(f"{sum(map(len, expected.values()))} samples of {len(expected)} series of the user's metrics")
        print(f"{listener.refused} samples of other metrics were refused, and {failed:.0f} for Prometheus")
        problems += listener.problems[:5]
        if not expected:
            problems.append("Prometheus has none of the user's metrics")
        if failed != listener.refused or failed == 0:
            problems.append("the samples of other metrics weren't refused as Prometheus counts them")
        for other in ("test_many", "test_wave_other", "up", "scrape_duration_seconds"):
            if nova.samples(other):
                problems.append(f"{other} was stored, though the user may not use it")
        team = "Basic " + base64.b64encode(f"team:{team_password}".encode()).decode()
        problems += ask_as_grafana(nova.port, team, until)
        return problems
    finally:
        prometheus.process.kill()
        prometheus.process.wait()
        nova.stop(signal.SIGKILL)


# The labels of the user's metrics. The others have more.
ALLOWED_LABELS = {"__name__", "instance", "job", "le"}


def ask_as_grafana(port, login, until):
    """Asks what the Prometheus data source of Grafana asks for a dashboard and its query editor, and returns what is
    wrong: each answer may only have the user's metrics and their labels."""
    base = f"http://127.0.0.1:{port}/prometheus/api/v1/"
    start, end = until / 1000 - 600, until / 1000

    def call(path, parameters=(), post=False):
        body = urllib.parse.urlencode(list(parameters)).encode()
        headers = {"Authorization": login}
        if post:
            headers["Content-Type"] = "application/x-www-form-urlencoded"
            request = urllib.request.Request(base + path, body, headers)
        else:
            request = urllib.request.Request(f"{base}{path}?{body.decode()}", headers=headers)
        with urllib.request.urlopen(request, timeout=60) as answer:
            found = json.load(answer)
        if found.get("status") != "success":
            raise ValueError(f"{path}: {found}")
        return found["data"]

    span = [("start", start), ("end", end)]
    names = set()
    problems = []
    call("status/buildinfo")
    names |= set(call("metadata"))
    names |= set(call("label/__name__/values", span))
    labels = set(call("labels", span))
    every = [("match[]", '{__name__=~".+"}'), *span]
    for series in call("series", every):
        names.add(series["__name__"])
        labels |= series.keys()
    queries = ['count by (__name__) ({__name__=~".+"})', "up", "test_many", "scrape_duration_seconds"]
    for query in queries:
        for one in call("query", [("query", query), ("time", end)], post=True)["result"]:
            names.add(one["metric"].get("__name__", ""))
    waves = call("query_range", [("query", "test_wave"), ("step", 1), *span], post=True)["result"]
    if not waves or not waves[0]["values"]:
        problems.append("Grafana would show no values of test_wave")
    rate = 'sum by (le) (rate(test_seconds_bucket[1m]))'
    call("query_range", [("query", rate), ("step", 15), *span], post=True)
    names.discard("")
    if not names <= set(ALLOWED) or not set(ALLOWED) & names:
        problems.append(f"Grafana would show the user these metrics: {sorted(names)[:10]}")
    if not labels <= ALLOWED_LABELS:
        problems.append(f"Grafana would show the user labels of other metrics: {sorted(labels - ALLOWED_LABELS)[:10]}")
    return problems


def step(what, seconds):
    print(f"{what}, for {seconds} seconds", flush=True)
    time.sleep(seconds)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("prometheus", type=pathlib.Path, help="the program")
    parser.add_argument("--nova", type=pathlib.Path, default=ROOT / "target/debug/nova-server", help="Nova's server")
    arguments = parser.parse_args()
    problems = []
    for run in (check, check_limited):
        with tempfile.TemporaryDirectory() as folder:
            folder = pathlib.Path(folder)
            found = run(arguments, folder)
            if found:
                for log in ("prometheus.log", "nova.log"):
                    print(f"--- the end of {log}", *(folder / log).read_text().splitlines()[-40:], sep="\n")
            problems += found
    if problems:
        sys.exit("\n".join(["--- problems", *problems]))
    print("everything arrived")


if __name__ == "__main__":
    main()
