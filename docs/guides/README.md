# Guides

Each guide does one thing from beginning to end. You can type along, and it takes a few minutes. The references have
every detail: [commands](../COMMANDS.md), [running a server](../OPERATIONS.md), and [Redis clients](../REDIS.md).

| Guide | You learn |
| --- | --- |
| [Install Nova](installing.md) | How to start a server, check it, update it, and remove it |
| [Let other machines connect](network.md) | How to set a password, encrypt connections, and give a program a user |
| [Decide how to store your measurements](data.md) | What belongs in a metric and in a label, and what to avoid |
| [Change settings](settings.md) | How to write a file with settings, check it, and see what is in effect |
| [Keep data for a limited time](expiry.md) | How old points disappear by themselves, and how to undo a mistake |
| [Delete points](deleting.md) | How to remove a wrong value, a series, or everything from a test |
| [When Nova doesn't start](not-starting.md) | How to find the reason, and what to do for each message |
| [When a client can't connect](not-connecting.md) | Whether it is the server, the network, or the client, and what to do for each message |
| [When the disk is full](full-disk.md) | How to notice it early, and how to make room |
| [Back up and restore](backups.md) | How to make a backup, check it, and restore it |
| [Plan memory, disk, and processors](capacity.md) | What a server needs for a number of series, points, and days |
| [Move Nova to another machine](moving.md) | How to copy the data, compare it, and send the clients there |
| [Upgrade, and go back](upgrades.md) | What to do before an upgrade, the order with replicas, and how to go back |
| [Problems that `/status` shows](problems/README.md) | For each one: whether data is at risk, what to do, and when it is over |
| [Add a replica](replica.md) | How a second server follows the first, and takes its place when you say so |
| [Run two servers that take over from each other](pairs.md) | How to set up a primary, a replica, and a witness, hand over, and update them |
| [Use Nova from a Redis client](redis.md) | How to write and read points with the commands of Redis |
| [Test a program with a server of its own](testing.md) | How to start one for tests, and which failures to try |
| [Share a server between teams](teams.md) | How each team gets a user for its own metrics, and what it sees and doesn't |

For programs, there are guides for [Python, TypeScript, Go, and Java](../../clients/README.md), and for
[Rust](../../crates/client/README.md).

**To practice, use a machine on which no other Nova runs.** `nova-cli` talks to the server on port 7422, whichever it
is, and some guides delete points or set limits.

The guides write `nova-server` and `nova-cli`, as after [installing](installing.md) them. With Docker, `nova-cli` is in
the container: write `docker compose exec nova nova-cli` in its place, and [`docker compose run --rm
nova`](../OPERATIONS.md#with-docker) in place of `nova-server`. As a service, commands that open the data directory
[need the user `nova`](../OPERATIONS.md#as-a-service). Words such as *segment*, *block*, *checkpoint*, and *log* are
explained [in one place](../../ARCHITECTURE.md#words). Lines that start with `$` are what you type, and the lines below
are the answer. Your times will be different.
