"""Collects the licenses of everything that is compiled into the programs of a release.

Writes THIRD-PARTY-LICENSES.txt, which is part of every release. With --check, changes nothing and fails if that file
isn't up to date. Either way, fails if the text of a license is missing.
"""

import argparse
import html
import json
import re
import subprocess
import sys
from itertools import product
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILE = ROOT / "THIRD-PARTY-LICENSES.txt"
PROGRAMS = ["nova-server", "nova-cli"]
# The systems for which release.yml and the Dockerfile build.
TARGETS = [
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
]
# Files of a package that can have a license in them, or a notice that has to be kept.
NOTICES = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
# Words that only the text of each license has. If a package offers a choice, the first one here is taken.
# deny.toml decides which are allowed.
KNOWN = {
    "MIT": ["Permission is hereby granted, free of charge", "shall be included in all copies"],
    "BSD-3-Clause": ["Redistribution and use in source and binary forms", "Neither the name"],
    "BSD-2-Clause": ["Redistribution and use in source and binary forms", "Redistributions in binary form must reproduce"],
    "ISC": ["Permission to use, copy, modify, and/or distribute this software for any"],
    "Unicode-3.0": ["UNICODE LICENSE V3"],
    "BSL-1.0": ["Boost Software License"],
    "Apache-2.0": ["Apache License", "Version 2.0, January 2004", "TERMS AND CONDITIONS"],
}
# Packages that build code of others, which has a license of its own besides the package's, and the file with it.
BUNDLED = {"tikv-jemalloc-sys": ("BSD-2-Clause", "jemalloc/COPYING")}
# Packages of the standard library that no program for these systems contains. It lists them for all systems.
ELSEWHERE = re.compile(r"(cc|shlex|getopts|rand.*|windows.*|wasi|hermit-abi|r-efi.*|fortanix-.*|dlmalloc|unwinding)-\d")
LINE = "=" * 100


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="only check that the file is up to date")
    check = parser.parse_args().check

    packages = {**dependencies(), **standard_library()}
    texts: dict[str, list[str]] = {}
    missing = []
    for name, (expression, files) in sorted(packages.items()):
        kept = choose(expression, files)
        if kept is None:
            missing.append(f"{name} has the license {expression}, but not its text")
        for text in kept or []:
            texts.setdefault(text, []).append(name)
    if missing:
        sys.exit("\n".join(missing) + "\nSee docs/policies/dependencies.md")

    content = "\n".join(render(packages, texts))
    if not check:
        FILE.write_text(content, encoding="utf-8")
        print(f"wrote {FILE.name} with {len(packages)} packages and {len(texts)} texts")
    elif not FILE.exists() or FILE.read_text(encoding="utf-8") != content:
        sys.exit(f"{FILE.name} isn't up to date. Run: python3 scripts/licenses.py")
    else:
        print(f"{FILE.name} is up to date, with {len(packages)} packages and {len(texts)} texts")


def dependencies() -> dict[str, tuple[str, dict[str, str]]]:
    """Returns the license of each package from crates.io that the programs need, and its files with notices."""
    wanted = set()
    for target in TARGETS:
        # The same features as in a release. Macros are here too, since what they generate can have their code in it.
        programs = [f"--package={name}" for name in PROGRAMS]
        options = ["--edges=normal", "--prefix=none", "--format={p}", f"--target={target}"]
        tree = run("cargo", "tree", "--locked", *programs, *options)
        wanted |= {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    found = {}
    for package in json.loads(run("cargo", "metadata", "--locked", "--format-version=1"))["packages"]:
        key = (package["name"], "v" + package["version"])
        if key not in wanted:
            continue
        wanted.remove(key)
        if package["source"] is None:
            continue
        directory = Path(package["manifest_path"]).parent
        names = {path.name for path in directory.iterdir() if path.is_file() and NOTICES.search(path.stem)}
        if package["license_file"]:
            names.add(package["license_file"])
        files = {name: (directory / name).read_text(encoding="utf-8") for name in sorted(names)}
        expression = package["license"] or "unknown"
        if package["name"] in BUNDLED:
            license, name = BUNDLED[package["name"]]
            files[name] = (directory / name).read_text(encoding="utf-8")
            expression = f"({expression}) AND {license}"
        found[f"{package['name']} {package['version']}"] = (expression, files)
    assert found and not wanted, f"these packages weren't found: {wanted}"
    return found


def run(*command: str) -> str:
    return subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, check=True, encoding="utf-8").stdout


def standard_library() -> dict[str, tuple[str, dict[str, str]]]:
    """Returns the same for Rust's standard library, and for the packages in it."""
    directory = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
    page = (directory / "COPYRIGHT-library.html").read_text(encoding="utf-8")
    start, packages = page.split('<h2 id="out-of-tree-dependencies">')
    start = start.split('<h2 id="in-tree-files">')[1].split("</h2>")[1]
    notices = [line.strip() for line in plain(start).splitlines()]
    names = ["MIT", "Unicode-3.0"]
    licenses = {name: (directory / f"licenses/{name}.txt").read_text(encoding="utf-8") for name in names}
    licenses["MIT"] = licenses["MIT"].replace("<year> <copyright holders>", "The Rust Project Contributors")
    found = {
        "Rust's standard library": (
            "MIT AND Unicode-3.0",
            {"COPYRIGHT": "\n".join(line for line in notices if line), **licenses},
        )
    }
    for package in packages.split("<h3>")[1:]:
        name = plain(package.split("</h3>")[0]).split()[-1]
        if ELSEWHERE.match(name):
            continue
        expression = re.search(r"<b>License:</b>(.*?)</p>", package, re.DOTALL)
        files = re.findall(r"<summary><code>(.*?)</code></summary>\s*<pre>\n?(.*?)</pre>", package, re.DOTALL)
        name = re.sub(r"-(?=\d+\.\d+\.\d+)", " ", name, count=1) + " (in Rust's standard library)"
        found[name] = (plain(expression[1]).strip(), {file: plain(text) for file, text in files})
    assert len(found) > 4, "COPYRIGHT-library.html has another form than expected"
    return found


def plain(markup: str) -> str:
    return html.unescape(re.sub(r"<[^>]*>", "", markup))


def choose(expression: str, files: dict[str, str]) -> "list[str] | None":
    """Returns the files that have to be kept, or nothing if one is missing."""
    texts = {name: "\n".join(line.rstrip() for line in text.strip().splitlines()) for name, text in files.items()}
    contains = {name: licenses_in(text) for name, text in texts.items()}
    available = set().union(*contains.values())
    choices = [choice for choice in alternatives(expression) if choice <= available]
    if not choices:
        return None
    order = list(KNOWN)
    wanted = min(choices, key=lambda choice: sorted(order.index(kind) for kind in choice))
    # Files without any of these licenses have other notices, such as who wrote a package.
    return [text for name, text in texts.items() if contains[name] & wanted or (text and not is_license(name))]


def licenses_in(text: str) -> "set[str]":
    # Lines end in other places in each file.
    text = " ".join(text.split())
    return {license for license, words in KNOWN.items() if all(word in text for word in words)}


def is_license(name: str) -> bool:
    """Returns whether a file only has a license, and not notices that apply whichever license is taken."""
    return re.fullmatch(r"(un)?licen[sc]e([-_.].*)?", name, re.IGNORECASE) is not None and "third" not in name.lower()


def alternatives(expression: str) -> "list[set[str]]":
    """Returns each set of licenses that is enough for an expression such as `(MIT OR Apache-2.0) AND Unicode-3.0`."""
    # Some old packages separate a choice with a slash. An exception only allows more.
    words = re.findall(r"[()]|[^\s()]+", re.sub(r"WITH \S+", "", expression.replace("/", " OR ")))

    def choice() -> "list[set[str]]":
        found = both()
        while words and words[0] == "OR":
            words.pop(0)
            found = found + both()
        return found

    def both() -> "list[set[str]]":
        found = one()
        while words and words[0] == "AND":
            words.pop(0)
            found = [left | right for left, right in product(found, one())]
        return found

    def one() -> "list[set[str]]":
        word = words.pop(0)
        if word != "(":
            return [{word}]
        found = choice()
        words.pop(0)
        return found

    found = choice()
    assert not words, f"{expression} can't be read"
    return found


def render(packages: dict, texts: "dict[str, list[str]]") -> "list[str]":
    lines = [
        "Nova contains software that others wrote. These are its parts, followed by the licenses that their authors",
        "ask to be included. Nova's own license is in the file LICENSE.",
        "",
        "Made by scripts/licenses.py. Don't change it by hand.",
        "",
    ]
    lines += [f"- {name}: {expression}" for name, (expression, _) in sorted(packages.items())]
    for text, names in sorted(texts.items(), key=lambda item: (item[1], item[0])):
        lines += ["", LINE, *names, LINE, "", text]
    return [*lines, ""]


if __name__ == "__main__":
    main()
