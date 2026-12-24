# The record of commands can't be written to its file

```text
problem: the record of commands can't be written to audit_file, /var/log/nova/audit.json: No space left on device (os error 28); entries that only the log has: 2; see docs/guides/problems/audit-file-failed.md
```

Nova adds a line to the file in [`audit_file`](../../OPERATIONS.md#who-did-what) for each administrative command, such as
`DELETE`. This time, it couldn't. The reason says why, such as a full disk, a missing directory, or a disk that hasn't
answered for 10 seconds.

Administrative commands are carried out all the same, since deleting points may be the way out of a full disk. While the
disk doesn't answer, the client of the first one waits for 10 seconds.

## Is data at risk?

No points are. The file lacks as many entries as the line says. The log of the server has them, and `AUDIT` shows them
until newer ones take their place.

## What to do

1. Read the reason. Nova creates the file, but not its directory. The server's user needs the right to write there.
2. If the disk is full, make room, or move the file away. Nova then begins a new one.
3. A symbolic link and anything else that isn't a normal file are refused. Set `audit_file` to where the link leads.
4. If the entries have to be in one place, copy the missing ones from the log. They have the target `nova::audit` and
   the same numbers.

Nothing has to be started again: Nova opens the file for each line.

## When it is over

The line is gone once an entry could be written, so not before the next administrative command. The log then says how
many the file lacks. The metric `nova_failing{task="audit_file"}` is then 0.
