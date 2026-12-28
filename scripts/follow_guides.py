#!/usr/bin/env python3
"""Follows the guides in docs/guides and compares what Nova answers with what they say.

Usage: scripts/follow_guides.py <directory with nova-server and nova-cli> [<guide> ...]

Each guide gets an empty directory. In order, this

- writes a block of `toml` to nova.toml, or to the file that its first line names, such as `# db-1.toml`,
- runs a block of `bash`, where nova-server without a command starts a server, after stopping the one on its port,
- runs the lines of a block of `text` that start with `$`, and compares the answer with the lines below.

Blocks of `sh` are shown, not run, such as those that need root or several machines. Paths such as /var/lib/nova and
/backups/nova are in the guide's directory instead, also in settings and in answers. Some guides start from a server
that already has data, and some claims are checked after a guide, where one version of Nova can't show them in its
blocks, such as that a database which needs a later version is refused. Some pages about problems in docs/guides/problems
are followed too: the problem is made for real, such as a damaged log, and the line on /status has to come and go.

Times and other long numbers can differ. A line `...` stands for any lines. It stops if something else uses a port of the guides,
such as 7422 or 7423, because the commands would change the data of that server. redis-cli is needed for the guide about Redis.
Installing is left out, because it needs the network.

scripts/follow_guides.py --show <guide> <heading> [<kind> [<number>]] prints the first block of `bash` below a heading,
or the block of another kind with that number, counted from 1. The guide can also be a path from the top of the
repository, such as docs/OPERATIONS.md. The workflow for the container image runs those for Docker, and the one for
pull requests those for a service.
"""

import os
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

GUIDES = Path(__file__).resolve().parent.parent / "docs" / "guides"
LEFT_OUT = {"README.md", "installing.md"}
COMMANDS = {"check-config", "password", "repair", "segments", "help", "migrate", "check-backup", "restore", "changes"}
# Directories that the guides name, as they are in the guide's own directory, under "root".
PATHS = {named: "root" + named for named in ("/mnt/larger", "/var/lib/nova", "/backups/nova")}
# What a guide starts from, as lines of a block of `bash`.
SETUPS = {
    "upgrades.md": [
        "nova-server --data-dir /var/lib/nova --backup-dir /backups/nova --max-segment-points 2",
        *[f"nova-cli WRITE cpu {second}000 {second}" for second in range(1, 6)],
    ],
}
TIMEOUT = 30
PORTS = (7422, 7423, 7425, 7432, 7433, 7442, 7443)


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


def commands_below(name, heading, wanted="bash", number=1):
    """The block of a kind with a number, counted from 1, below a heading and before the next one."""
    path = GUIDES.parent.parent / name if name.endswith(".md") else GUIDES / f"{name}.md"
    # A line in a block of code that starts with `#`, such as a comment in a script, isn't a heading.
    section, inside, in_code = [], False, False
    for line in path.read_text().splitlines(keepends=True):
        if line.startswith("```"):
            in_code = not in_code
        elif not in_code and re.match(r"#+ ", line):
            if inside:
                break
            inside = line.rstrip("\n") == f"{line.split()[0]} {heading}"
            continue
        if inside:
            section.append(line)
    found = [lines for kind, lines in blocks("".join(section)) if kind == wanted]
    if len(found) < number:
        sys.exit(f"{path.name} has no block {number} of {wanted} below '{heading}'")
    return "\n".join(found[number - 1])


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

    def local(self, text):
        """Puts the directories that a guide names in its own directory."""
        for named, local in PATHS.items():
            text = text.replace(named, str(self.directory / local))
        return text

    def named(self, text):
        """Gives the directories in an answer the names that the guide uses."""
        for named, local in PATHS.items():
            text = text.replace(str(self.directory / local), named)
        return text

    def run(self, command):
        # Without a terminal, redis-cli prints its answers in another form.
        command = re.sub(r"^redis-cli ", "redis-cli --no-raw ", command)
        # As in a terminal, the arguments of the shell don't have the command. On Linux, `pkill -f` would find it there, and
        # stop the shell too.
        done = subprocess.run(
            ["/bin/sh", "-c", 'eval "$GUIDE_LINE"'], cwd=self.directory, text=True, timeout=TIMEOUT,
            env={**self.environment, "GUIDE_LINE": self.local(command)}, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )  # fmt: skip
        return self.named(done.stdout), done.returncode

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
        command = self.local(command)
        own = ports(command, self.directory)
        self.stop(own[0])
        refuse_other_servers(own)
        with open(self.directory / "server.log", "a") as log:
            server = self.servers[own[0]] = subprocess.Popen(
                ["/bin/sh", "-c", f"exec {command} --no-banner"], cwd=self.directory, env=self.environment,
                stdout=log, stderr=log,
            )  # fmt: skip
        for _ in range(TIMEOUT * 10):
            # A witness refuses PING, but answers, and so does a server that needs a password.
            output, _ = self.run(f"nova-cli -p {own[0]} PING")
            if output == "PONG\n" or output.startswith(("ERR ", "Error: the server needs a password")):
                return
            assert server.poll() is None, (self.directory / "server.log").read_text()
            time.sleep(0.1)
        raise AssertionError(f"no answer from: {command}")

    def bash(self, line):
        """Runs a line of a block of `bash`, and returns what it printed if it failed."""
        words = line.split()
        if words[0] == "nova-server" and not COMMANDS & set(words):
            self.start(line)
            return None
        if words[0] == "cp":
            self.stop()
        output, status = self.run(line)
        return output if status != 0 else None

    def follow(self):
        count = 0
        for local in PATHS.values():
            (self.directory / local).mkdir(parents=True)
        for line in SETUPS.get(self.path.name, []):
            failed = self.bash(line)
            assert failed is None, f"{self.path.name}: {line}\nfailed: {failed}"
        # The blocks of a page about a problem need that problem, which its check makes instead.
        is_problem = self.path.parent.name == "problems"
        for kind, lines in [] if is_problem else blocks(self.path.read_text()):
            if kind == "toml":
                named = re.fullmatch(r"# (\S+\.toml)", lines[0]) if lines else None
                (self.directory / (named[1] if named else "nova.toml")).write_text(self.local("\n".join(lines) + "\n"))
            elif kind == "bash":
                for line in lines:
                    count += 1
                    failed = self.bash(line)
                    if failed is not None:
                        yield f"{self.path.name}: {line}\nfailed: {failed}"
            elif kind == "text":
                for command, expected in steps(lines):
                    count += 1
                    output, _ = self.run(command)
                    if output and not output.endswith("\n"):
                        output += "\n"
                    output = re.sub(r"\n+$", "\n", output)
                    if not pattern(expected).fullmatch(output):
                        yield f"{self.path.name}: {command}\n--- the guide\n" + "\n".join(expected) + f"\n--- Nova\n{output}"
        if is_problem:
            yield from PROBLEMS[self.path.name](self)
            count += 1
        elif self.path.name in CHECKS:
            yield from CHECKS[self.path.name](self)
            count += 1
        self.stop()
        print(f"{self.path.name}: {count} steps")


def going_back_is_refused(guide):
    """A database or a backup that needs a later version is refused with the line that the guide shows, and changing
    files of a database that a server has open is refused."""
    text = guide.path.read_text()
    shown = re.search(r"^this database needs Nova (\S+) or later, and this is (\S+)\. .*$", text, re.M)
    if not shown:
        yield f"{guide.path.name}: no line about a database that needs a later version"
        return
    this = guide.run("nova-server --version")[0].split()[-1]
    later = "99.0.0"
    expected = shown[0].replace(shown[1], later).replace(shown[2], this)
    guide.stop()
    data, backups = guide.directory / PATHS["/var/lib/nova"], guide.directory / PATHS["/backups/nova"]
    (data / "NEEDS").write_text(f"nova {later}\n")
    for command in ["nova-server --no-banner --data-dir /var/lib/nova", "nova-server migrate --data-dir /var/lib/nova",
                    "nova-server repair --data-dir /var/lib/nova"]:  # fmt: skip
        output, status = guide.run(command)
        if status == 0 or expected not in output:
            yield f"{guide.path.name}: {command} with a note that needs {later}\n--- the guide\n{expected}\n--- Nova\n{output}"
    (data / "NEEDS").unlink()
    for backup in [found.parent for found in backups.glob("*/BACKUP")]:
        (backup / "NEEDS").write_text(f"nova {later}\n")
        output, status = guide.run(f"nova-server check-backup /backups/nova/{backup.name}")
        if status == 0 or f"this backup needs Nova {later} or later" not in output:
            yield f"{guide.path.name}: check-backup of a backup that needs {later}\n{output}"
        (backup / "NEEDS").unlink()
    guide.start("nova-server --data-dir /var/lib/nova")
    output, status = guide.run("nova-server migrate --data-dir /var/lib/nova --apply")
    if status == 0 or "already in use by another Nova instance" not in output:
        yield f"{guide.path.name}: migrate --apply while a server has the database open\n{output}"


def migrate_as_shown(guide):
    """`migrate` answers as the guide shows, for a database whose points are still in a log."""
    section = re.search(r"^## Bring all files to the newest format.*?(?=^## )", guide.path.read_text(), re.M | re.S)
    shown = re.findall(r"^```\n(\$ nova-server migrate .*?)^```$", section[0] if section else "", re.M | re.S)
    if len(shown) != 2:
        yield f"{guide.path.name}: no two answers of migrate below 'Bring all files to the newest format'"
        return
    guide.stop()
    shutil.rmtree(guide.directory / PATHS["/var/lib/nova"])
    guide.start("nova-server --data-dir /var/lib/nova --max-segment-points 2")
    for second in range(1, 6):
        guide.run(f"nova-cli WRITE cpu {second}000 {second}")
    guide.stop()
    for block in shown:
        (command, expected), *_ = steps(block.splitlines())
        output, _ = guide.run(command)
        # How many files there are, their sizes, and the free space differ, but not the versions.
        def numbers(text):
            return re.sub(r"\b\d+(\.\d+)?( (bytes|KiB|MiB|GiB))?(?!\.\d)", "N", text)

        expected = [numbers(line) for line in expected]
        output = numbers(output)
        if not pattern(expected).fullmatch(re.sub(r"\n+$", "\n", output)):
            yield f"{guide.path.name}: {command}\n--- the guide\n" + "\n".join(expected) + f"\n--- Nova\n{output}"


def upgrades(guide):
    yield from going_back_is_refused(guide)
    yield from migrate_as_shown(guide)


def files_in(directory):
    """The contents of every file, without the lock, which each start opens."""
    found = [path for path in directory.rglob("*") if path.is_file() and path.name != "nova.lock"]
    return {str(path.relative_to(directory)): path.read_bytes() for path in found}


def not_starting(guide):
    """Each start fails for real, with a message that the guide lists, and removes no file. What the guide says to do
    helps then."""
    page = guide.path.name
    listed = re.findall(r"`([^`]+)`", "\n".join(re.findall(r"^\| (`.*?) \| ", guide.path.read_text(), re.M)))
    root = guide.directory
    # Without a shell around it, a server that starts after all is ended too.
    start = "exec nova-server --no-banner"
    # These need a disk that Linux made read-only, or files from a later version.
    unseen = {"Read-only file system", "the log has records from a newer version of Nova", "uses unsupported format version"}
    whole, backup = root / "whole", root / "backups" / "one"
    backup.parent.mkdir()
    guide.start("nova-server --data-dir whole --backup-dir backups --max-segment-points 2")
    send([f"WRITE cpu {second}000 {second}" for second in range(1, 8)])
    send(["RETENTION SET cpu 900y", "DELETE cpu 1000 1000"])
    for series in ("mem", "disk"):
        # As a Redis client sends it.
        words = ["TS.CREATE", series, "RETENTION", "1000"]
        with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as connection:
            connection.sendall(f"*{len(words)}\r\n{''.join(f'${len(word)}\r\n{word}\r\n' for word in words)}".encode())
            answer = connection.recv(100)
        assert answer == b"+OK\r\n", answer
    guide.run("nova-cli BACKUP START one")

    def fails(message, directory, options="", listen=7432):
        """What is wrong if this start doesn't fail with this message."""
        if message not in listed:
            yield f"{page}: doesn't list `{message}`"
        unseen.add(message)
        path = root / directory
        before = files_in(path) if path.is_dir() else {}
        try:
            output, status = guide.run(f"{start} --listen 127.0.0.1:{listen} --data-dir {directory} {options}")
        except subprocess.TimeoutExpired:
            yield f"{page}: a start in {directory} goes on, but should say `{message}`"
            return
        shown = re.escape(message).replace("…", r"\S+")
        if status == 0 or not re.search(shown, output):
            yield f"{page}: a start in {directory} should say `{message}`\n--- Nova\n{output}"
        if path.is_dir() and not before.keys() <= files_in(path).keys():
            yield f"{page}: a start that said `{message}` removed files"

    def database(name, change=None):
        shutil.copytree(whole, root / name)
        if change:
            change(root / name)
        return name

    def remove(*names):
        return lambda directory: [(directory / name).unlink() for name in names]

    def damage(*names):
        # Near the start, because an incomplete end can be a write that never finished.
        return lambda directory: [flip(directory / name, 25, 1) for name in names]

    yield from fails("is already in use by another Nova instance", "whole")
    yield from fails("another program uses 127.0.0.1:7422 already", "other", listen=7422)
    guide.stop()

    (root / "wrong.toml").write_text("max_serie = 5\n")
    yield from fails("is not a setting", "other", "--config wrong.toml")
    yield from fails("unexpected argument", "other", "--max-serie 5")
    yield from fails("must be", "other", "--retention 30x")
    yield from fails("can't use the config file", "other", "--config none.toml")
    yield from fails("tls_cert_file can't be used", "other",
                     "--tls-listen 127.0.0.1:7433 --tls-cert-file none.pem --tls-key-file none.key")  # fmt: skip
    output, status = guide.run("openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj /CN=localhost"
                               " -days 5 -keyout key.pem -out cert.pem")  # fmt: skip
    assert status == 0, output
    yield from fails("tls_key_file can't be used", "other",
                     "--tls-listen 127.0.0.1:7433 --tls-cert-file cert.pem --tls-key-file none.key")  # fmt: skip
    (root / "users.toml").write_text("[team]\nrights = 5\n")
    yield from fails("users_file can't be used", "other", "--users-file users.toml")
    yield from fails("failed to look up", "other", "--status-listen no-such-host.invalid:7433")
    if os.geteuid() != 0:
        (root / "foreign").mkdir(mode=0o500)
        yield from fails("Permission denied", "foreign")

    needs = lambda directory: (directory / "NEEDS").write_text("nova 99.0.0\n")  # noqa: E731
    yield from fails("this database needs Nova … or later", database("needs", needs))
    yield from fails("is a backup and not a data directory", "backups/one")
    unfinished = lambda directory: (directory / "RESTORING").touch()  # noqa: E731
    yield from fails("because the restore didn't finish", database("unfinished", unfinished))

    lists = ("segments/MANIFEST", "segments/MANIFEST.2")
    yield from fails("holds segments but no manifest", database("no-list", remove(*lists)))
    yield from fails("MANIFEST is damaged", database("bad-list", damage(*lists)))
    without_segments = lambda directory: shutil.rmtree(directory / "segments")  # noqa: E731
    yield from fails("segments, which are missing", database("no-segments", without_segments))
    for name in ("DELETIONS", "RULES", "DESCRIPTIONS"):
        both = (name, f"{name}.2")
        yield from fails(f"{name} is damaged", database(f"bad-{name}", damage(*both)))
        yield from fails(f"{name} is missing", database(f"no-{name}", remove(*both)))
        guide.start(f"nova-server --data-dir {database(f'half-{name}', remove(name))}")
        guide.stop()

    # Points that were lost are noted, here by a restore without a damaged segment.
    shutil.copytree(backup, root / "backups" / "damaged")
    segment = min((root / "backups" / "damaged" / "segments").glob("*.seg"))
    flip(segment, segment.stat().st_size * 85 // 100, 24)
    output, _ = guide.run("nova-server restore backups/damaged --allow-damage --data-dir noted")
    assert (root / "noted" / "GAPS").exists(), output
    for word, change in [("missing", remove("GAPS")), ("damaged", damage("GAPS"))]:
        shutil.copytree(root / "noted", root / f"GAPS-{word}")
        change(root / f"GAPS-{word}")
        yield from fails(f"GAPS is {word}", f"GAPS-{word}")

    def works(directory, expected):
        guide.start(f"nova-server --data-dir {directory}")
        output, _ = guide.run("nova-cli RANGE cpu 0 100000")
        if "(6 points)" not in output:
            yield f"{page}: {directory} lacks points\n{output}"
        output, _ = guide.run("nova-cli RETENTION")
        if ("cpu" in output) != expected:
            yield f"{page}: {directory} has the wrong limits\n{output}"
        guide.stop()

    shutil.copy(backup / "RULES", root / "no-RULES" / "RULES")
    yield from works("no-RULES", True)
    for name in ("RULES", "DESCRIPTIONS"):
        directory = root / f"bad-{name}"
        remove(name, f"{name}.2")(directory)
        before = files_in(directory)
        output, _ = guide.run(f"nova-server repair --without {name} --data-dir {directory.name}")
        if "Nothing was changed" not in output or files_in(directory) != before:
            yield f"{page}: repair --without {name} without --apply\n{output}"
        output, status = guide.run(f"nova-server repair --without {name} --data-dir {directory.name} --apply")
        if status != 0:
            yield f"{page}: repair --without {name} --apply\n{output}"
        yield from works(directory.name, name != "RULES")
    output, status = guide.run("nova-server restore backups/one --data-dir restored")
    if status != 0:
        yield f"{page}: restore\n{output}"
    yield from works("restored", True)
    for message in set(listed) - unseen:
        yield f"{page}: nothing checks `{message}`"


def not_connecting(guide):
    """Each connection fails for real, with a message that the guide lists."""
    page = guide.path.name
    listed = re.findall(r"`([^`]+)`", "\n".join(re.findall(r"^\| (`.*?) \| ", guide.path.read_text(), re.M)))
    root = guide.directory
    # These need a firewall, other clients, an expired certificate, or more than one server.
    unseen = {"timed out", "unknown ca", "certificate has expired", "TOO_MANY_ATTEMPTS", "IDLE_TIMEOUT", "NO_MAJORITY",
              "REPLACED", "Received HTTP/0.9 when not allowed"}  # fmt: skip
    guide.stop()
    for name, password in [("right", "a" * 32), ("wrong", "b" * 32)]:
        (root / name).write_text(password)
    for name, valid in [("here", "IP:127.0.0.1"), ("elsewhere", "DNS:nova.example")]:
        output, status = guide.run(f"openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj /CN=nova"
                                   f" -days 30 -keyout {name}.key -out {name}.pem -addext subjectAltName={valid}"
                                   " -addext basicConstraints=critical,CA:FALSE")  # fmt: skip
        assert status == 0, output

    def server(name, options=""):
        guide.start("nova-server --data-dir data --password-file right --tls-listen 127.0.0.1:7435 --http-listen"
                    f" 127.0.0.1:7436 --status-listen 127.0.0.1:7437 --tls-cert-file {name}.pem --tls-key-file {name}.key"
                    f" {options}")  # fmt: skip

    def says(output, *messages):
        for message in messages:
            if message not in listed:
                yield f"{page}: doesn't list `{message}`"
            unseen.add(message)
            if not re.search(re.escape(message).replace("…", r"\S+"), output):
                yield f"{page}: a connection should say `{message}`\n--- Nova\n{output}"

    def fails(options, *messages):
        output, status = guide.run(f"nova-cli {options} PING")
        if status == 0:
            yield f"{page}: nova-cli {options} connects\n{output}"
        yield from says(output, *messages)

    def encrypts(port, certificate):
        """What programs that use OpenSSL say, such as redis-py."""
        try:
            context = ssl.create_default_context(cafile=certificate and root / certificate)
            with socket.create_connection(("127.0.0.1", port), timeout=TIMEOUT) as connection:
                context.wrap_socket(connection, server_hostname="127.0.0.1").close()
        except ssl.SSLError as error:
            return str(error)
        return "It connects"

    known = "--password-file right"
    yield from fails(f"-p 7499 {known}", "Connection refused")
    yield from fails(f"-h nova.invalid {known}", "failed to lookup address information")
    server("here")
    yield from fails("", "the server needs a password")
    yield from fails("--password-file wrong", "WRONGPASS")
    yield from fails(f"-p 7435 {known}", "TLS_NEEDED")
    yield from fails(f"-p 7436 {known}", "HTTP/1.1 400 Bad Request")
    yield from fails(f"-p 7437 {known}", "unexpected end of file")
    yield from fails(f"--tls-ca here.pem {known}", "the server doesn't encrypt connections to this address")
    yield from fails(f"-p 7435 --tls {known}", "the certificate of the server isn't one that this client trusts")
    yield from says(encrypts(7422, "here.pem"), "WRONG_VERSION_NUMBER")
    yield from says(encrypts(7435, None), "self-signed certificate")
    output, status = guide.run(f"nova-cli -p 7435 --tls-ca here.pem {known} PING")
    if status != 0:
        yield f"{page}: can't connect with the right certificate\n{output}"
    with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as connection:
        connection.sendall(b"PING\n")
        yield from says(connection.recv(200).decode(), "NOAUTH")
    server("elsewhere")
    yield from fails(f"-p 7435 --tls-ca elsewhere.pem {known}", "the certificate of the server is for another name than …")
    yield from says(encrypts(7435, "elsewhere.pem"), "IP address mismatch")

    output, status = guide.run("nova-server password --user sensors --rights write")
    assert status == 0, output
    (root / "users.toml").write_text(output.replace("[users.sensors]", "[users.sensors]\nmax_connections = 1"))
    password = re.search(r"^# ([0-9a-f]{32,})$", output, re.M)[1]
    login = f"AUTH sensors {password}\n".encode()
    server("here", "--users-file users.toml --max-connections 2")
    with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as first:
        first.sendall(login + b"RANGE cpu 0 1\n")
        with first.makefile("rb") as answers:
            assert answers.readline() == b"OK\n"
            yield from says(answers.readline().decode(), "NOPERM")
        with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as second:
            second.sendall(login)
            yield from says(second.recv(200).decode(), "USER_CONNECTION_LIMIT")
            second.sendall(b"AUTH " + b"a" * 32 + b"\n")
            assert second.recv(200) == b"OK\n"
            yield from fails(known, "TOO_MANY_CONNECTIONS")
            with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as third:
                yield from says(third.recv(200).decode(), "max number of clients reached")
    guide.stop()

    guide.start("nova-server --data-dir replica --replica-of 127.0.0.1:7499")
    output, _ = guide.run("nova-cli WRITE cpu 1000 1")
    yield from says(output, "READ_ONLY")
    with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as connection:
        connection.sendall(b"*4\r\n$6\r\nTS.ADD\r\n$3\r\ncpu\r\n$4\r\n1000\r\n$1\r\n1\r\n")
        yield from says(connection.recv(200).decode(), "READONLY")
    for message in {message for message in listed if message.isupper() or " " in message} - unseen:
        yield f"{page}: nothing checks `{message}`"


# Claims of a guide that one version of Nova can't show in its blocks.
CHECKS = {"upgrades.md": upgrades, "not-starting.md": not_starting, "not-connecting.md": not_connecting}


# The pages about problems: each check makes the problem for real, does what the page says, and expects the line that
# names the page on /status, and that it is gone afterwards.
STATUS = "http://127.0.0.1:7423"
SERVER = "nova-server --data-dir data --status-listen 127.0.0.1:7423"


def fetch(path):
    with urllib.request.urlopen(STATUS + path, timeout=5) as answer:
        return answer.read().decode()


def lines_about(page):
    """The problem lines of /status that name a page."""
    return [line for line in fetch("/status").splitlines() if line.startswith("problem:") and f"/{page} " in line + " "]


def metric(name):
    found = re.search(rf"^{name} (\S+)$", fetch("/metrics"), re.M)
    return float(found[1]) if found else None


def eventually(condition, seconds=TIMEOUT):
    for _ in range(seconds * 10):
        if condition():
            return True
        time.sleep(0.1)
    return False


def send(commands):
    """Sends commands over one connection, and returns the answers."""
    with socket.create_connection(("127.0.0.1", 7422), timeout=TIMEOUT) as connection:
        stream, answers = connection.makefile("rwb"), []
        for start in range(0, len(commands), 1000):
            part = commands[start : start + 1000]
            stream.write("".join(f"{command}\n" for command in part).encode())
            stream.flush()
            answers += [stream.readline().decode().strip() for _ in part]
        return answers


def flip(path, start, count):
    """Damages bytes of a file, as a failing disk would."""
    data = bytearray(path.read_bytes())
    for at in range(start, min(start + count, len(data))):
        data[at] ^= 0xFF
    path.write_bytes(data)


def kill_server(guide):
    """Ends the server as a loss of power would end it, for what is already on the disk."""
    for server in guide.servers.values():
        server.kill()
        server.wait()
    guide.servers.clear()


def damaged_log(guide):
    page = "damaged-log.md"
    guide.start(f"{SERVER} --durability always")
    send([f"WRITE cpu {second}000 {second}" for second in range(1, 201)])
    kill_server(guide)
    log = guide.directory / "data" / "nova.wal"
    flip(log, log.stat().st_size // 2, 40)
    guide.start(f"{SERVER} --durability always")
    if not [line for line in lines_about(page) if "a part that was synchronized is damaged" in line]:
        yield f"{page}: no line after a damaged log\n{fetch('/status')}"
        return
    guide.stop()
    output, status = guide.run("nova-server repair --data-dir data")
    if status != 0:
        yield f"{page}: nova-server repair failed\n{output}"
    guide.start(SERVER)
    kept = lambda: [*guide.directory.glob("data/*.damage"), *guide.directory.glob("data/*.damaged-*")]  # noqa: E731
    if not eventually(lambda: len(kept()) >= 2):
        yield f"{page}: no note and kept file after the start: {sorted(path.name for path in (guide.directory / 'data').iterdir())}"
    for path in kept():
        path.unlink()
    if not eventually(lambda: not lines_about(page)) or metric("nova_damaged_logs") != 0:
        yield f"{page}: the line stays after the kept files were deleted\n{fetch('/status')}"


def certificate(guide):
    """Only with a certificate that expires soon, since older versions of openssl can't make one that has expired."""
    page = "certificate.md"

    def make(days):
        output, status = guide.run(
            "openssl req -x509 -newkey rsa:2048 -nodes -keyout key.new -out cert.new -subj /CN=nova "
            f"-addext subjectAltName=DNS:localhost -days {days} && mv key.new key.pem && mv cert.new cert.pem"
        )
        assert status == 0, output

    make(5)
    guide.start(f"{SERVER} --tls-listen 127.0.0.1:7425 --tls-cert-file cert.pem --tls-key-file key.pem")
    if not [line for line in lines_about(page) if re.search(r"the certificate expires in \d+ days", line)]:
        yield f"{page}: no line for a certificate that expires soon\n{fetch('/status')}"
    make(365)
    # The page promises 20 seconds.
    if not eventually(lambda: not lines_about(page), 25):
        yield f"{page}: the line stays after the certificate was replaced\n{fetch('/status')}"


def many_series(guide):
    page = "many-series.md"
    guide.start(f"{SERVER} --max-memory-bytes 64MiB")
    answers = send([f'WRITE flood{{id="{number}",kind="{number % 7}"}} 1000 1' for number in range(60_000)])
    if not any(answer.startswith("ERR SERIES_MEMORY_LIMIT") for answer in answers):
        yield f"{page}: no new series was refused"
    if not lines_about(page) or metric("nova_series_nearly_full") != 1:
        yield f"{page}: no line with too many series\n{fetch('/status')}"
    output, _ = guide.run("nova-cli TOP LABELS")
    if not re.search(r"^id +(\d+) +\1$", output, re.M):
        yield f"{page}: TOP LABELS doesn't show a label with as many values as series\n{output}"
    output, _ = guide.run("nova-cli DELETE MATCHING flood ALL")
    if not eventually(lambda: not lines_about(page)) or metric("nova_series_nearly_full") != 0:
        yield f"{page}: the line stays after the series were deleted\n{output}\n{fetch('/status')}"


def segments_unusable(guide):
    page = "segments-unusable.md"
    (guide.directory / "backups").mkdir()
    guide.start(f"{SERVER} --backup-dir backups")
    send([f"WRITE cpu {second}000 {second}" for second in range(1, 301)])
    # A backup moves the points to a segment first.
    guide.run("nova-cli BACKUP START first")
    segments = guide.directory / "data" / "segments"
    with_copy = lambda: [path for path in segments.glob("*.seg") if path.with_suffix(".index").exists()]  # noqa: E731
    if not eventually(with_copy):
        yield f"{page}: no segment with a copy of its index: {sorted(path.name for path in segments.iterdir())}"
        return
    segment = sorted(with_copy())[0]
    # Its index is at the end of the segment, and the copy is the whole file next to it.
    flip(segment, segment.stat().st_size * 85 // 100, 24)
    flip(segment.with_suffix(".index"), segment.with_suffix(".index").stat().st_size // 2, 24)
    output, _ = guide.run("nova-cli BACKUP START night")
    if "unusable_segments  1" not in output or not lines_about(page):
        yield f"{page}: no line after a backup found a damaged index\n{output}\n{fetch('/status')}"
    output, status = guide.run("nova-server check-backup backups/night")
    if status != 0:
        yield f"{page}: check-backup failed\n{output}"
    guide.stop()
    output, status = guide.run("nova-server restore backups/night --data-dir restored")
    if status != 0:
        yield f"{page}: restore failed\n{output}"
    guide.start("nova-server --data-dir restored --status-listen 127.0.0.1:7423")
    output, _ = guide.run("nova-cli RANGE cpu 0 1000000")
    if "(300 points)" not in output or lines_about(page):
        yield f"{page}: the restored database lacks points or has the line\n{output}\n{fetch('/status')}"


# The pages about problems that can be followed on any machine, without root.
PROBLEMS = {
    "damaged-log.md": damaged_log,
    "certificate.md": certificate,
    "many-series.md": many_series,
    "segments-unusable.md": segments_unusable,
}


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    if sys.argv[1] == "--show" and 4 <= len(sys.argv) <= 6:
        name, heading, *rest = sys.argv[2:]
        print(commands_below(name, heading, *rest[:1], *[int(number) for number in rest[1:]]))
        return
    programs, names = Path(sys.argv[1]).resolve(), sys.argv[2:]
    failures = []
    refuse_other_servers()
    pages = sorted(GUIDES.glob("*.md")) + [GUIDES / "problems" / name for name in PROBLEMS]
    unknown = set(names) - {path.stem for path in pages if path.name not in LEFT_OUT}
    if unknown:
        sys.exit(f"no guide to follow is named {', '.join(sorted(unknown))}. Leave out the .md at the end")
    for path in pages:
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
