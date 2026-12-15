# Instructions for agents

People and agents follow [CONTRIBUTING.md](CONTRIBUTING.md). These rules have no exceptions unless the
owner makes one in the conversation.

## Branches

- **Work on `dev`.** It is the only working branch, and `main` only changes by merging `dev` into it.
- **At most two other branches may exist at a time**, and only for work that really has to happen next to the
  work on `dev`. Before you create one, count those that exist with `git branch --all`. If there are two
  already, wait or work on `dev`.
- **Keep them short.** Start from the latest `dev`, open the pull request against `dev`, and merge it as soon
  as its checks pass.
- **Delete a branch as soon as it is merged**, locally and on GitHub, along with its worktree.
- Never delete `dev` or `main`.
- Name a branch after the work, such as `data-expiry`. Never use the name of an AI tool.

## Design

- **Look at Redis first.** Before any decision about how Nova works, find out how Redis does the same thing, in its
  code, its `redis.conf` and its documentation, and say what you found in the pull request or design note. Redis
  sets the pace for this kind of database. Where Nova does something else, say why.
- **No caps on speed.** Nova never limits how many writes, commands or requests it takes per second, per read or
  per batch. Like Redis, it limits only memory (for example what one client may send before it is read) and
  connections. A limit that protects memory is measured in bytes, not in requests per second.
