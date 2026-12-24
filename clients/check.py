"""Checks that the usual Redis client of a language works with Nova.

    python3 clients/check.py python python/package typescript/package
    python3 clients/check.py typescript go java --server target/release/nova-server

Starts a server of its own with an empty database. For each language, this runs the checks in versions 2 and 3
of the Redis protocol, and then the program in the guide. See README.md in this directory.
"""

import argparse
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).resolve().parent

# How to run a program, the file with the checks, and a name for the program in the guide. A command in
# "before" looks for mistakes in both files without running them. Each language is a directory.
LANGUAGES = {
    "python": {"run": [sys.executable], "checks": "checks.py", "guide": "guide.py"},
    # Our own packages have their own lists of checks.
    "python/package": {
        "run": [sys.executable],
        "checks": "checks.py",
        "guide": "guide.py",
        "before": [[sys.executable, "-W", "error", "-m", "unittest", "discover", "tests"]],
        "settings": {"NOVA_MAX_SERIES_PER_METRIC": "2000"},
    },
    "typescript": {"run": ["node"], "checks": "checks.ts", "guide": "guide.ts", "before": [["npx", "tsc"]]},
    "typescript/package": {
        "run": ["node"],
        "checks": "checks.ts",
        "guide": "guide.ts",
        # The build comes first, because the checks and the guide use the package as others do.
        "before": [["npm", "run", "--silent", "build"], ["npx", "tsc"], ["npm", "test", "--silent"]],
        "settings": {"NOVA_MAX_SERIES_PER_METRIC": "2000"},
        # Which version it speaks is up to the package.
        "protocols": [3],
    },
    "go": {
        "run": ["go", "run"],
        "checks": "checks.go",
        "guide": "guide.go",
        "before": [["go", "vet", "checks.go"], ["go", "vet", "guide.go"]],
    },
    # Java runs a single file without compiling it first. Maven has written down where the libraries are.
    "java": {"run": ["java", "-cp", "@classpath"], "checks": "Checks.java", "guide": "Guide.java"},
}


class Server:
    """A server with an empty database, which can be restarted."""

    def __init__(self, program, settings):
        self.program = program
        self.directory = tempfile.mkdtemp(prefix="nova-clients-")
        # For the packages that make backups.
        self.backups = tempfile.mkdtemp(prefix="nova-clients-backups-")
        self.environment = {**os.environ, "NOVA_BACKUP_DIR": self.backups, **settings}
        with socket.create_server(("127.0.0.1", 0)) as free:
            self.port = free.getsockname()[1]
        self.start()

    def start(self):
        self.process = subprocess.Popen(
            [self.program, "--listen", f"127.0.0.1:{self.port}", "--data-dir", self.directory, "--no-banner"],
            stdout=subprocess.DEVNULL,
            env=self.environment,
        )
        deadline = time.monotonic() + 30
        while True:
            if self.process.poll() is not None:
                sys.exit(f"the server ended with code {self.process.returncode}")
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=1).close()
                return
            except OSError:
                if time.monotonic() > deadline:
                    sys.exit("the server didn't start")
                time.sleep(0.05)

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        self.process.wait(timeout=30)

    def empty(self):
        """Restarts the server with an empty database."""
        self.stop()
        shutil.rmtree(self.directory)
        self.start()

    def remove(self):
        self.process.kill()
        self.process.wait()
        shutil.rmtree(self.directory, ignore_errors=True)
        shutil.rmtree(self.backups, ignore_errors=True)


def command(language, file):
    words = []
    for word in LANGUAGES[language]["run"]:
        if word == "@classpath":
            word = (HERE / "java" / "target" / "classpath").read_text().strip()
        words.append(word)
    return [*words, file]


def expected_checks(language):
    own = HERE / language / "checks.txt"
    return (own if own.exists() else HERE / "checks.txt").read_text().splitlines()


def run_checks(language, protocol, server, can_lack=False):
    """Runs the checks, and returns what is wrong. An older server can lack what some of them need."""
    process = subprocess.Popen(
        [*command(language, LANGUAGES[language]["checks"]), str(server.port), str(protocol)],
        cwd=HERE / language,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    passed, problems = [], []
    for line in process.stdout:
        line = line.rstrip("\n")
        if line == "restart":
            server.stop()
            # Long enough that a client which tries again at once has to do so more than once.
            time.sleep(1)
            server.start()
            process.stdin.write("restarted\n")
            process.stdin.flush()
            continue
        print(f"  {line}", flush=True)
        if line.startswith("ok "):
            passed.append(line.removeprefix("ok "))
        elif can_lack and line.startswith("lacks "):
            passed.append(line.removeprefix("lacks ").split(":")[0])
        elif line.startswith("FAILED "):
            problems.append(line)
    if process.wait() != 0 and not problems:
        problems.append(f"the program ended with code {process.returncode}")
    expected = expected_checks(language)
    if not problems and passed != expected:
        # Otherwise, a check that one language leaves out would go unnoticed.
        problems.append(f"expected exactly the checks in checks.txt, missing {sorted(set(expected) - set(passed))}")
    return problems


def blocks(text, kind):
    return re.findall(rf"^```{kind}\n(.*?)^```$", text, flags=re.M | re.S)


def guide(language):
    """Returns the program in the guide, and what it should print."""
    text = (HERE / language / "README.md").read_text()
    programs, outputs = blocks(text, language.split("/")[0]), blocks(text, "text")
    if len(programs) != 1 or len(outputs) != 1:
        sys.exit(f"clients/{language}/README.md needs one program and one block with what it prints")
    return programs[0], outputs[0]


def run_guide(language, server):
    program, expected = guide(language)
    if "7422" not in program:
        return ["the program in the guide doesn't use port 7422"]
    done = subprocess.run(
        command(language, LANGUAGES[language]["guide"]), cwd=HERE / language, stdout=subprocess.PIPE, text=True, timeout=300
    )
    if done.returncode != 0 or done.stdout != expected:
        return [f"the guide's program ended with code {done.returncode} and printed\n{done.stdout}\ninstead of\n{expected}"]
    print("  ok the program in the guide")
    return []


def check(language, program, can_lack=False):
    file = HERE / language / LANGUAGES[language]["guide"]
    # Before the server starts, which a README without a guide would leave running.
    text = guide(language)[0]
    server = Server(program, LANGUAGES[language].get("settings", {}))
    file.write_text(text.replace("7422", str(server.port)))
    try:
        for words in LANGUAGES[language].get("before", []):
            if subprocess.run(words, cwd=HERE / language).returncode != 0:
                return [f"`{' '.join(words)}` found mistakes"]
        problems = []
        for protocol in LANGUAGES[language].get("protocols", [2, 3]):
            print(f"{language}, version {protocol} of the protocol", flush=True)
            problems += run_checks(language, protocol, server, can_lack)
        print(f"{language}, guide", flush=True)
        server.empty()
        return problems + run_guide(language, server)
    finally:
        file.unlink()
        server.remove()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("languages", nargs="+", choices=LANGUAGES)
    parser.add_argument("--server", default=str(HERE.parent / "target" / "debug" / "nova-server"))
    parser.add_argument("--older-server", action="store_true", help="accept that the server lacks features, if our packages say so")
    options = parser.parse_args()
    if not os.access(options.server, os.X_OK):
        sys.exit(f"{options.server} is missing. Build it with `cargo build -p nova-server`.")

    problems = []
    for language in options.languages:
        found = check(language, str(pathlib.Path(options.server).resolve()), options.older_server)
        problems += [f"{language}: {problem}" for problem in found]
    for problem in problems:
        print(problem, file=sys.stderr)
    print("Everything works." if not problems else f"{len(problems)} problems")
    sys.exit(1 if problems else 0)


if __name__ == "__main__":
    main()
