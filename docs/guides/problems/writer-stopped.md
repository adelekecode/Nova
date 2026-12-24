# The task that stores writes has ended

```text
problem: the task that stores writes has ended; restart the server; see docs/guides/problems/writer-stopped.md
```

Every write fails, and reads still work. A mistake in Nova causes this, and it doesn't repair itself. `/health` answers
with 503, so that a system that watches the server can restart it.

## Is data at risk?

No. Everything that was confirmed is in the log, and Nova reads it from there after the restart. Writes that were on their way got an error or no answer, so send them
again. Writing the same point twice does no harm.

## What to do

1. Restart the server. Started by hand, stop it with Ctrl-C and start it again. With Docker, use
   `docker compose restart nova`.
2. [Report it](https://github.com/adelekecode/Nova/issues) with the lines of the log from before it happened. Remove
   names and addresses that nobody else should see.

## When it is over

The line is gone after the restart, `/health` answers with 200, and writes get `OK`.
