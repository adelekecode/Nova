"""Checks that no answer of a version of the protocol that people already rely on was changed or removed.

    python3 scripts/check_protocol.py origin/main

Compares each file `crates/server/tests/protocol/version-*.txt` with the one in another commit. Requests can be added
anywhere, but the old ones have to be there with the same answers, in the same order.
"""

import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DIRECTORY = "crates/server/tests/protocol"


def git(*words: str) -> str:
    done = subprocess.run(["git", *words], cwd=ROOT, stdout=subprocess.PIPE, check=True, encoding="utf-8")
    return done.stdout


def answers(text: str) -> list[tuple[str, ...]]:
    """Each request with its answer."""
    found = []
    for line in text.splitlines():
        if line.startswith("> "):
            found.append((line,))
        elif line and not line.startswith("#") and found:
            found[-1] += (line,)
    return found


def missing(old: list[tuple[str, ...]], new: list[tuple[str, ...]]) -> list[tuple[str, ...]]:
    """What is in the old list and doesn't come in this order in the new one."""
    rest, lost = new, []
    for entry in old:
        if entry in rest:
            rest = rest[rest.index(entry) + 1 :]
        else:
            lost.append(entry)
    return lost


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    commit = git("rev-parse", "--verify", f"{sys.argv[1]}^{{commit}}").strip()
    paths = git("ls-tree", "--name-only", commit, f"{DIRECTORY}/").splitlines()
    problems = []
    for path in paths:
        old = answers(git("show", f"{commit}:{path}"))
        new = ROOT / path
        lost = missing(old, answers(new.read_text(encoding="utf-8")) if new.exists() else [])
        problems += [f"{path} no longer has\n  " + "\n  ".join(entry) for entry in lost]
        print(f"{path}: {len(old) - len(lost)} of {len(old)} answers are still there")
    if problems:
        sys.exit("\n".join([*problems, "Programs rely on these answers. docs/COMPATIBILITY.md says what may change."]))
    if not paths:
        print(f"{sys.argv[1]} has no such files yet, so nothing can have changed")


if __name__ == "__main__":
    main()
