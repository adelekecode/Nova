# Maintainers and reviewers

## Roles

- **Contributors** open issues and pull requests. Anyone can be one.
- **Reviewers** are contributors whose reviews a maintainer relies on for part of the code. Reviewing
  does not need write access.
- **Maintainers** have write access to the repository. They merge changes, make releases, handle
  security reports, and enforce the [Code of Conduct](../../CODE_OF_CONDUCT.md).

Maintainers invite people to either role based on a record of careful work and reviews in this
repository. Anyone can step down at any time.

## Merging a change

- CI passes. A failing check is fixed, not bypassed.
- A maintainer other than the author approves it. While there is no second maintainer, the author may
  merge after CI passes and should invite comments on the changes listed below.
- Every review comment is resolved or answered.

These changes also need an accepted [RFC](../rfcs/README.md) first: file formats, durability or
consistency guarantees, the protocol, query semantics, replication, and these policies.

## What reviewers check

1. Does it solve the stated problem, in the simplest way that works?
2. Can it lose, reorder, or silently change an acknowledged write? What happens if the process dies at
   each step?
3. Is every byte from a client or a disk checked, and every allocation and queue limited?
4. Would the tests fail without the change? Do they cover the failure cases?
5. Does a performance claim come with a [measurement](../../benchmarks/README.md)?
6. Are user-visible changes documented and in the [changelog](../../CHANGELOG.md)?

## Disagreements

Reviewers give a technical reason for a requested change, and say which comments are optional. If the
people involved can't agree, the maintainers decide and write down why, in the pull request or in an
[architecture decision record](../adr/README.md).
