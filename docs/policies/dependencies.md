# Dependencies

Every dependency is code that runs with access to users' data, and that somebody has to keep up to date.

## Adding one

Say in the pull request why it is worth having, after considering the standard library, crates already
in `Cargo.lock`, and a small amount of our own code. Check that it is maintained, how much it brings in
with it, and how much `unsafe` code it has. Turn off the default features Nova doesn't need.

**Two dependencies need a C compiler.** `aws-lc-sys` encrypts connections. It is an optional feature, and its code for
processors is the part of Nova with the most that Rust can't check. `tikv-jemalloc-sys` is the memory allocator of the server
on Linux, and also needs `make`. Don't add another such dependency without asking.

Dependencies come from crates.io. Versions are declared once, in the root `Cargo.toml`, and `Cargo.lock`
is committed.

## What CI checks

[`deny.toml`](../../deny.toml) configures `cargo-deny`, which runs on every pull request and fails on:

- **Advisories:** known vulnerabilities, and versions that were unmaintained or withdrawn. This also runs
  every week, because new advisories appear without any change here.
- **Licenses:** anything outside a short list of permissive licenses. Adding to the list is a decision
  for a maintainer.
- **Sources:** anything not from crates.io.

These licenses ask for their text to be part of every copy. So the archives and the container image contain
[`THIRD-PARTY-LICENSES.txt`](../../THIRD-PARTY-LICENSES.txt), with the licenses of everything in `nova-server` and
`nova-cli`, and of Rust's standard library. CI fails if it isn't up to date or if a text is missing. **After changing a
dependency, its version, or the version of Rust, write it again:**

```bash
python3 scripts/licenses.py
```

If a package doesn't contain the text of its license, look for a newer version that does, or ask its authors. For a
kind of license that is new here, add words from its text to `KNOWN` in the script.

Run it locally with `cargo install cargo-deny --locked` and `cargo deny check`.

## When an advisory appears

Update the crate, or replace it. If neither is possible yet and Nova isn't affected, add the advisory to
`ignore` in `deny.toml` with a reason and a link to an issue for removing it. If Nova is affected, follow
the [security policy](../../SECURITY.md).

## GitHub Actions

Workflows get read-only access to the repository. Actions are pinned to version tags. Values from a
pull request, such as its title or branch name, must reach scripts through environment variables and
never be inserted into the script itself.
