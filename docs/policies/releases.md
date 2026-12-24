# Releases

Nova has not had a release yet. This is the process for making one.

## Changelog

Every pull request that changes what a user or operator sees adds a line to the Unreleased section of
[`CHANGELOG.md`](../../CHANGELOG.md), under Added, Changed, Deprecated, Fixed, or Removed. Describe the effect, not
the code. Mark changes to file formats, the protocol, or guarantees with **Breaking** and say what to do
about them.

**Nothing that programs rely on is removed without being under Deprecated in an earlier release**, with what to use
instead and the first version that can lack it. [What stays the same](../COMPATIBILITY.md) says what that covers, and for
how long the old one has to work.

## Version numbers

All crates share the version in the root `Cargo.toml`. Before 1.0, a release with a breaking change
raises the middle number, and any other release raises the last.
[What stays the same](../COMPATIBILITY.md#what-the-numbers-mean) explains the numbers from 1.0 on.

## What a release contains

- **Programs:** `nova-server` and `nova-cli` for Linux and macOS, each for `amd64` and `arm64`, and a
  `SHA256SUMS` file. On Linux they need glibc 2.31 or newer, as in Debian 11 and Ubuntu 20.04.
- **A container image** for Linux on both processors, in GitHub's container registry.

Both contain Nova's license and those of its [dependencies](dependencies.md#what-ci-checks).

Two workflows make them, and nothing is released until a maintainer publishes the draft:

1. Pushing a version tag starts [`release.yml`](../../.github/workflows/release.yml). It stops if the tag
   doesn't match the version in `Cargo.toml`, or if the changelog has no section for it. Otherwise it
   builds the programs and prepares a draft of the GitHub release.
2. Publishing that draft starts [`image.yml`](../../.github/workflows/image.yml). It builds the image,
   tests that data survives a restart, and publishes the image that was tested under the version. There is
   no `latest`, so nobody changes versions without noticing.

`image.yml` runs the same test on every pull request, without publishing. `release.yml` can be started by
hand, which builds the programs and prepares no release.

Each job has read-only access to the repository, except the one that writes the draft and the one that
writes to the container registry. Neither of those runs code from the repository.

## Checklist

Prepare, in a pull request:

- [ ] CI passes on `main`, including the latest [scheduled checks](../../.github/workflows/scheduled.yml).
- [ ] No known issue loses or corrupts acknowledged writes.
- [ ] A data directory written by the previous release opens, or the changelog says why not and what to
      do.
- [ ] The clients of the last release work with this server, and the last server with these clients: the jobs in
      `clients.yml` and `scheduled.yml` passed.
- [ ] Everything under Removed was under Deprecated for as long as [the policy](../COMPATIBILITY.md#when-something-goes-away)
      says.
- [ ] `nova-bench compare` shows no unexplained regression against the previous release, measured on the
      same machine. New results are in [`benchmarks/results`](../../benchmarks/README.md).
- [ ] The quick start in the README works as written on a clean checkout, and its Docker part on a machine
      with nothing but Docker.
- [ ] The version of Rust is the same in `rust-toolchain.toml`, the `Dockerfile`, and `release.yml`.
- [ ] The version in `Cargo.toml` is raised, and `Cargo.lock` is updated.
- [ ] The Unreleased section of the changelog is complete and renamed to the version and date, such as
      `## 0.1.0 (2027-01-31)`, with a new empty section above it.

Publish, after merging:

- [ ] Tag the merge commit as `v` followed by the version, and push the tag.
- [ ] Wait for the release workflow. Check the draft on GitHub: its text is the changelog section, and it
      has four archives and `SHA256SUMS`.
- [ ] Download the archive for your computer, compare its checksum, and confirm that `INFO` reports the
      version and the commit of the tag.
- [ ] Publish the draft, as a pre-release if it is one.
- [ ] Wait for the image workflow. After the first release, make the package public in its settings on
      GitHub, because new packages are private.
- [ ] Start the published image and confirm that `INFO` reports the version and the commit of the tag.

If a release turns out to be broken, don't move or reuse its tag. Say so in its GitHub release, and
publish a fix under a new version.
