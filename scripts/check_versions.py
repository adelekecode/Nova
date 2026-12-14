"""Checks that Nova and its packages for Python and Node.js have the same version, since they are released together."""

import json
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PYTHON = "clients/python/package/pyproject.toml"
NODE = "clients/typescript/package/package.json"
LOCK = "clients/typescript/package/package-lock.json"
GUIDE = "clients/typescript/package/README.md"


def main() -> None:
    read = lambda path: (ROOT / path).read_text(encoding="utf-8")
    version = tomllib.loads(read("Cargo.toml"))["workspace"]["package"]["version"]
    lock = json.loads(read(LOCK))
    found = [
        (PYTHON, tomllib.loads(read(PYTHON))["project"]["version"]),
        (NODE, json.loads(read(NODE))["version"]),
        (LOCK, lock["version"]),
        (LOCK, lock["packages"][""]["version"]),
    ]
    files = re.findall(r"nova-timeseries-(\d[\w.-]*)\.tgz", read(GUIDE))
    found += [(GUIDE, file) for file in files]
    wrong = [f"{path} has {other}" for path, other in found if other != version]
    if wrong or not files:
        sys.exit(f"Cargo.toml has version {version}, but " + (", ".join(wrong) or f"{GUIDE} names no file"))
    print(f"everything has version {version}")


if __name__ == "__main__":
    main()
