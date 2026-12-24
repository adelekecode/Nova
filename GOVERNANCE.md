# Governance

Who decides about Nova, how somebody else gets a say in that, and what happens if the maintainer can't go on.

This page describes how it is today. Lines that begin with **Open** need a decision or a fact from the owner of the
repository, and nothing has been decided there yet.

## Who decides

Nova has one maintainer: the owner of the repository, [adelekecode](https://github.com/adelekecode). Nobody else has
write access. There is no company, foundation, or committee behind Nova, and no promise of support.

The maintainer has the last word on what goes into Nova. These rules bind the maintainer too:

- **Decisions are written down with their reasons.** Formats of files, promises about durability and consistency, the
  protocol, the meaning of queries, replication, and the rules of the project need an accepted
  [RFC](docs/rfcs/README.md) before the change. Smaller decisions that are hard to reverse get a
  [record](docs/adr/README.md).
- **A change that fails a check isn't merged.** [Maintainers and reviewers](docs/policies/maintainers.md) says what else
  a change needs, and what reviewers look at.
- **Anyone can object,** in the issue, the RFC, or the pull request. An objection with a technical reason gets an answer
  with one.

With one maintainer, nobody has to approve that person's own changes. That is a weakness, and the reason why comments
on changes that need an RFC are welcome from everyone, also after they are merged.

[ROADMAP.md](ROADMAP.md) says what is planned. The maintainer decides its order.

## Becoming a maintainer

There is no application, and no number of changes to reach. The maintainer invites people who have done careful work here
for a while:

1. **Contribute.** Changes, reports of problems that others can reproduce, and work on the documentation all count.
2. **Review.** Reviews need no access. Somebody whose reviews the maintainer relies on for a part of the code is a
   reviewer of that part.
3. **Be invited.** What counts is judgment, most of all about losing or damaging data: seeing what can go wrong, saying
   when something isn't known, and leaving out what isn't needed.

A new maintainer gets write access, and is added to this page. Anyone can step down at any time.

**With a second maintainer, these things change:**

- Each change needs the approval of a maintainer who didn't write it, as
  [the policy](docs/policies/maintainers.md#merging-a-change) says already.
- The maintainers decide together where others can't agree, and write down why.
- **Open:** who decides if the maintainers themselves can't agree.
- **Open:** whether the repository moves from a personal account to an organization on GitHub, so that it doesn't depend
  on one account.

## If the maintainer can't go on

### What nobody can take away

Nova has the [MIT License](LICENSE). Everyone may use, change, publish, and sell it, now and later, without asking. The
copyright belongs to those who wrote it, "Nova contributors", and nobody signs theirs over. The license of a published
version can't be withdrawn.

So **anybody can go on with a copy of the repository** at any time. The code, the history, the decisions, and the way
to [build](README.md#quick-start), test, and [release](docs/policies/releases.md) Nova are all in it. Issues, pull
requests, and private security reports are only on GitHub.

Your data doesn't depend on the project either. A server that you run doesn't need any service of the project, and
`nova-cli` can [export](docs/COMMANDS.md#import-and-export) your points to CSV or JSON lines.

### What depends on one person

| What | Who has it today | What a successor needs |
| --- | --- | --- |
| The repository, its issues, and private security reports | The owner's account on GitHub | To be a [successor](#a-successor) on GitHub, or to be an administrator |
| Releases, and the container image `ghcr.io/adelekecode/nova` | Whoever may write to the repository. There is no key for signing | Nothing more than the repository |
| The names of the packages: `nova-timeseries` for Python and Node.js, and perhaps `nova-client` for Rust | **Nobody.** Nothing is published, so the names aren't reserved, and somebody else may take them | To be an owner of each package at PyPI, npm, and crates.io, once they are published |
| The website, the hosted console, and what they need | The owner's accounts with the companies that run them | **Open:** which accounts these are, and who else can reach them. This belongs in a private place, not here |
| The name "Nova" | Nobody has registered it as a trademark for this project, as far as this page knows. **Open:** the owner confirms this | A copy may need another name to avoid confusion |

Passwords, keys, and recovery codes never belong in this repository, and neither does the place where they are.

### A successor

**Open: nobody has been named.** Only the owner can do that, and only somebody who has agreed belongs here.

> Successor: *to be filled in by the owner, after that person has agreed*

GitHub lets the owner of an account [name a successor][continuity] in its settings, who can take over its public
repositories after the owner's death. That person can't log in as the owner, and gets nothing outside of GitHub.

[continuity]: https://docs.github.com/en/account-and-profile/setting-up-and-managing-your-personal-account-on-github/managing-access-to-your-personal-repositories/maintaining-ownership-continuity-of-your-personal-accounts-repositories

For the owner to do:

- [ ] Ask somebody, name them on GitHub, and write their name here.
- [ ] Once a package is published, add a second owner to it.
- [ ] Leave that person a way to the accounts in the table, outside of this repository.
- [ ] Look at this page once a year, and after each change of maintainers.

### If nobody answers

Until a successor is named, nothing hands the repository over, and nobody can promise you that. If issues and security
reports stay without an answer for long, assume that nobody maintains Nova, and:

- Keep a copy of the version that you run, and of its source.
- [Back up](docs/OPERATIONS.md#backups) your data, and check that you can
  [export it](docs/COMMANDS.md#import-and-export).
- If you go on with a copy, say so in an issue here, so that others find it. Please give it a name of its own.

**Open:** what happens if the maintainer decides to stop. A good way would be to say so in the README, and to archive the
repository instead of deleting it.

## Changing this page

This page is one of the rules of the project, so a change of how decisions are made needs an [RFC](docs/rfcs/README.md).
Filling in what is open, and corrections of facts, don't.
