# A background thread has ended

```text
problem: a background thread has ended; restart the server; see docs/guides/problems/background-stopped.md
```

One of the threads has ended that move points to disk, synchronize the log, or look at the free space. A mistake in Nova
causes this. Writes can go on for a while, but are refused once the memory is full. `/health` answers with 503, so that
a system that watches the server can restart it.

## Is data at risk?

No. Everything that was confirmed is in the log, also if points don't move to segments anymore. With
`durability = "unsafe"`, the last writes may only be in the memory of the system, so don't switch the machine off before
the server has stopped.

## What to do

1. Restart the server. Started by hand, stop it with Ctrl-C and start it again. With Docker, use
   `docker compose restart nova`.
2. [Report it](https://github.com/adelekecode/Nova/issues) with the lines of the log from before it happened. Remove
   names and addresses that nobody else should see.

## When it is over

The line is gone after the restart, and `/health` answers with 200.
