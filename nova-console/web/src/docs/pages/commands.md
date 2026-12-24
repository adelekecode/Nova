This is the complete language of Nova, as a server that you run yourself understands it.

> [!IMPORTANT]
> Databases in the console only take commands that read, and `WRITE` and `BATCH` on the **Query** page. [Run commands](run-commands) lists them. Everything here that deletes points, changes rules, shows who did what, or is about backups and replicas needs [a Nova of your own](run).

> [!NOTE]
> If your program has to work with several versions of Nova, let it send `HELLO` first. The answer lists [what the server can do](#asking-what-a-server-can-do), so nobody has to compare versions.

> [!NOTE]
> [Replicas](#replication) and [automatic failover](#automatic-failover) are new and off by default. Try them with data that you also have elsewhere.

@include docs/COMMANDS.md
