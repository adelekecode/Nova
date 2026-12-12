# Releases

Nova has not had a release yet. This is the process for making one.

## Changelog

Every pull request that changes what a user or operator sees adds a line to the Unreleased section of
[`CHANGELOG.md`](../../CHANGELOG.md), under Added, Changed, Fixed, or Removed. Describe the effect, not
the code. Mark changes to file formats, the protocol, or guarantees with **Breaking** and say what to do
about them.

## Version numbers

All crates share the version in the root `Cargo.toml`. Before 1.0, a release with a breaking change
raises the middle number, and any other release raises the last.

## Checklist

Prepare, in a pull request:

- [ ] CI passes on `main`, including the latest [scheduled checks](../../.github/workflows/scheduled.yml).
- [ ] No known issue loses or corrupts acknowledged writes.
- [ ] A data directory written by the previous release opens, or the changelog says why not and what to
      do.
- [ ] `nova-bench compare` shows no unexplained regression against the previous release, measured on the
      same machine. New results are in [`benchmarks/results`](../../benchmarks/README.md).
- [ ] The quick start in the README works as written on a clean checkout.
- [ ] The version in `Cargo.toml` is raised, and `Cargo.lock` is updated.
- [ ] The Unreleased section of the changelog is complete and renamed to the version and date, with a new
      empty section above it.

Publish, after merging:

- [ ] Tag the merge commit as `v` followed by the version, and push the tag.
- [ ] Create a GitHub release from the tag, with the changelog section as its text.
- [ ] Build the released tag from a clean checkout and confirm that `INFO` reports its version and commit.

If a release turns out to be broken, don't move or reuse its tag. Say so in its GitHub release, and
publish a fix under a new version.
