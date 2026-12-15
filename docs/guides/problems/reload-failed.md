# Changed passwords or certificates can't be used

```text
problem: changed passwords or certificates can't be used, so the old ones still are: users_file can't be used: line 4: ...; see docs/guides/problems/reload-failed.md
```

Nova looks every 10 seconds at the files in `password_file`, `users_file`, `tls_cert_file`, and `tls_key_file`, and uses
them once they changed. This time, something in them is wrong, so it [kept everything as it was](../../OPERATIONS.md#changes-without-a-restart).
The reason says which file and what, such as a missing file, a mistake on a line, or a key that doesn't belong to the
certificate.

## Is data at risk?

No. Clients log in as before, with the old passwords and the old certificate.

## What to do

1. Read the reason, and correct the file that it names. Copy a new file into place in one step, such as with `mv`, so
   that Nova never reads half of it.
2. Wait 20 seconds. Nova tries again whenever a file changes.
3. Check the files as the server's user can see them: a file that only you can read is missing for Nova.

## When it is over

The line is gone, and the log says that the new files are used. The metric `nova_failing{task="reload"}` is then 0.
