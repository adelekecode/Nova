"""Runs every example against a server of its own, and compares what it prints with README.md.

    python examples/run_all.py

Needs the programs in target/debug and the Python package. See README.md in this directory.
"""

import os
import pathlib
import re
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
PROGRAMS = HERE.parent / "target" / "debug"

sys.path.insert(0, str(HERE.parent / "clients"))
from check import Server, blocks  # noqa: E402

# How to run the example in each section of the README.
EXAMPLES = {
    "Sensors": [sys.executable, str(HERE / "sensors.py")],
    "Requests": [str(PROGRAMS / "examples" / "requests")],
}
# These have no section, because what they print depends on the time. They only have to work.
OTHERS = {"temperatures.rs": [str(PROGRAMS / "examples" / "temperatures")]}


def expected_output(example):
    sections = re.split(r"^## (.*)\n", (HERE / "README.md").read_text(), flags=re.M)
    return blocks(sections[sections.index(example) + 1], "text")[0]


def run(name, words, server, expected=None):
    """Runs an example, and returns whether it did what it should."""
    done = subprocess.run([*words, f"127.0.0.1:{server.port}"], stdout=subprocess.PIPE, text=True, timeout=60)
    works = done.returncode == 0 and expected in (None, done.stdout)
    print(f"{'ok' if works else 'FAILED'} {name}", flush=True)
    if not works:
        print(f"It ended with code {done.returncode} and printed\n{done.stdout}\ninstead of\n{expected}", file=sys.stderr)
    return works


def main():
    results = []
    server = Server(str(PROGRAMS / "nova-server"), {})
    try:
        for name, words in OTHERS.items():
            results.append(run(name, words, server))
        # The README says that they can run again.
        for attempt in ("", ", again"):
            for name, words in EXAMPLES.items():
                results.append(run(name + attempt, words, server, expected_output(name)))
    finally:
        server.remove()

    # The programs take the password from the same variable as the server.
    os.environ["NOVA_PASSWORD"] = "only-for-this-test"
    server = Server(str(PROGRAMS / "nova-server"), {})
    try:
        for name, words in EXAMPLES.items():
            results.append(run(f"{name}, with a password", words, server, expected_output(name)))
    finally:
        server.remove()
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
