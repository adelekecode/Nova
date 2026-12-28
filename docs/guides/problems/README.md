# Problems that `/status` shows

With an [address for questions about itself](../full-disk.md#notice-it-early), Nova says what is wrong, with the name of
the page that helps:

```bash
curl -s http://127.0.0.1:7423/status
```

If Nova has a password and the address isn't only for this computer, add `-u default`, and `curl` asks for it. [With
Docker](../../OPERATIONS.md#monitoring), the address has to be opened first.

If Nova doesn't run at all, [When Nova doesn't start](../not-starting.md) has the messages and what to do. If it runs
and clients don't reach it, [that has a page too](../not-connecting.md).

| Problem | Is data at risk? | First step |
| --- | --- | --- |
| **The server has to be restarted** | | |
| [The task that stores writes has ended](writer-stopped.md) | No | Restart Nova |
| [A background thread has ended](background-stopped.md) | No | Restart Nova |
| **Something failed** | | |
| [The last write failed](write-failed.md) | No | Read the reason, which mostly is the disk |
| [Confirmed writes aren't durable](sync-failed.md) | **Yes** | **Don't restart.** Save what you need, and repair the disk |
| [Points can't be moved from memory to disk](checkpoint-failed.md) | No | Read the reason, which mostly is the disk |
| [Segments can't be merged or cleaned](merge-failed.md) | If a file is damaged | Make a copy, then look with `nova-server repair` |
| [Rollups can't be calculated](rollup-failed.md) | No | Read the reason, which mostly is the disk or a limit on series |
| [Writes can be missing from a damaged log](damaged-log.md) | **Some may be lost** | Find out what is missing, then delete the kept files |
| [Blocks of segments are damaged](damaged-blocks.md) | **Yes**, their points | Make a copy, then repair |
| [Segments can't be read](segments-missing.md) | **Yes**, if a file is damaged or gone | Find the reason in the log, and bring the file back |
| **The disk** | | |
| [Writes are refused, because the disk is almost full](disk-full.md) | No | Make room |
| [The disk is filling up](disk-filling-up.md) | No | Find out what takes the space |
| [Cleaning up waits for space](waiting-for-room.md) | No | Make room |
| [The free space of the disk is unknown](disk-unknown.md) | No | Check that the disk is there |
| [The disk doesn't answer](disk-not-answering.md) | Not yet | Check the disk, and wait |
| **Backups** | | |
| [The last backup failed](backup-failed.md) | No | Read the reason, which mostly is space |
| [Points can't be read anymore after a stop](segments-unusable.md) | **Yes** | **Don't stop the server.** Restore the newest backup |
| [The newest backup has damaged blocks or lacks segments](backup-damaged.md) | **Yes** | Keep older backups |
| **Replication** | | |
| [A replica doesn't follow its primary](replica-not-following.md) | Not on the primary | Read the reason, which mostly is the network or space |
| [Two servers accept writes](two-primaries.md) | **Yes** | Send `REPLICA OF` to the old primary |
| [The state of replication isn't stored](state-unstored.md) | Only after a restart | **Don't restart.** Check the disk |
| **Memory** | | |
| [Points have too little memory](memory-short.md) | No | Allow more memory, or have fewer series |
| [There are nearly too many series](many-series.md) | No | Find out where the series come from |
| **Encryption** | | |
| [The certificate expires soon, or isn't valid](certificate.md) | No | Replace the certificate |
| [Changed passwords or certificates can't be used](reload-failed.md) | No | Read the reason, and correct the file |
| [The record of commands can't be written to its file](audit-file-failed.md) | No | Read the reason, which mostly is the disk or a missing directory |

If nothing is wrong, there is no line that starts with `problem:`. The log has most of these too, with the page as
`see`.
