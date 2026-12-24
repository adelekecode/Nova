"""Checks that Nova and its packages for Python and Node.js have the same version, since they are released together.

It also checks what the READMEs list: the versions of Rust and of the Redis clients that are tested, and every script.
"""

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
    missing = [f"{path} doesn't have: {text}" for path, text in listed(read) if text not in read(path)]
    if missing:
        sys.exit("\n".join(missing))
    print(f"everything has version {version}")


def listed(read):
    """Returns each README with a text that it needs, made from the files that decide it."""
    rust = tomllib.loads(read("Cargo.toml"))["workspace"]["package"]["rust-version"]
    yield "README.md", f"rust-{rust}%2B"
    yield "README.md", f"[Rust](https://rustup.rs) {rust} or newer"
    clients = [
        ("redis-py", "clients/python/requirements.txt", r"^redis==(\S+)"),
        ("node-redis", "clients/typescript/package.json", r'"redis": "([^"]+)"'),
        ("go-redis", "clients/go/go.mod", r"go-redis/v\d+ v(\S+)"),
        ("Jedis", "clients/java/pom.xml", r"<artifactId>jedis</artifactId>\s*<version>([^<]+)"),
    ]
    readme = read("clients/README.md")
    for name, path, pattern in clients:
        tested = re.search(pattern, read(path), re.MULTILINE)
        link = re.search(rf"\[{name}\]\([^)]*\)", readme)
        if not tested or not link:
            sys.exit(f"can't find {name} in {path} or clients/README.md")
        yield "clients/README.md", f"{link[0]} {tested[1]} |"
    for script in sorted((ROOT / "scripts").glob("*.*")):
        if script.suffix in (".py", ".sh"):
            yield "scripts/README.md", script.name


if __name__ == "__main__":
    main()
