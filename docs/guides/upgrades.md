# Upgrade Nova, and go back

To upgrade Nova, you stop the server, install the new version, and start it. The start does the rest. This guide says
what to do before, how to upgrade servers that have replicas, what to do when the new version doesn't start, and how to
go back.

[Install Nova](installing.md#update) has the commands that get a new version, for each way of installing. The promises
behind this guide are in [the compatibility policy](../COMPATIBILITY.md), and the design is in
[RFC 0023](../rfcs/0023-upgrades.md). The versions below, such as 0.2.1 and 0.3.0, are only examples.

## What Nova promises

| | Before version 1.0 | From version 1.0 on |
| --- | --- | --- |
| Older databases | Every version opens the files of every release before it, without an end date | The same |
| Going back after an upgrade | **Only by restoring the backup from before the upgrade.** What was written since is lost | By one version, without losing anything |

From 1.0 on, a new file format takes two releases: the first one reads it, and only the next one writes it. So the
version before yours can always read what yours wrote. Before 1.0, formats still change often, so the backup is the way
back.

Because every version reads the files of all earlier releases, you can go from any release straight to a later one. You
don't have to install each version in between, but read what the changelog says about each of them. Servers that
replicate are different: a replica follows a primary of the same or the previous minor version only, so while you
upgrade them, they may be at most one minor version apart. See [Upgrade servers with replicas](#3-upgrade-servers-with-replicas).

## 1. Before you upgrade

### Read the changelog

Read the [changelog](../../CHANGELOG.md) entries of every version after yours, up to the one that you install. Look for
what it says about going back, about replicas, and about settings that changed. `nova-cli INFO` shows your version and
the commit that it was built from:

```
$ nova-cli INFO
version          0.2.1
git              ...
...
```

Note both, so that you know what to install if you go back.

### Make a backup, and check it

Before 1.0, this backup is the only way back. Give it a name that says what it is for:

```text
$ nova-cli BACKUP START before-0.3.0
name               before-0.3.0
...
damaged_blocks     0
unusable_segments  0
left_out_segments  0
$ nova-server check-backup /backups/nova/before-0.3.0
Checking /backups/nova/before-0.3.0. This reads every byte of it.
...
Every file is as it was when the backup was made, so it can be restored.
```

This needs a [directory for backups](../OPERATIONS.md#backups), set with `backup_dir` in the settings, such as in
`/etc/nova/nova.toml`:

```toml
data_dir = "/var/lib/nova"
backup_dir = "/backups/nova"
```

As a service, Nova also has to [be allowed to write](../OPERATIONS.md#backups) there.

`BACKUP START` answers once the backup is complete, which can take hours for a large database. Writes and queries go on
meanwhile. **Go on only if the last three lines of the answer say 0:** they count damaged blocks, segments that can't be
opened again, and segments that the backup lacks. `check-backup` reads every byte, and shows when the backup was made
and what it has.

Without a directory for backups, stop the server and copy the whole data directory, such as with
`cp -a /var/lib/nova /var/lib/nova-before-0.3.0`. You stop the server for the upgrade anyway. Never copy the directory
while the server runs: files are replaced meanwhile, and the copy may not open.

**A backup doesn't have your settings, passwords, and certificates.** Copy them too, such as `/etc/nova/nova.toml`.

### Have enough free disk

The new version writes files again in the background, as it merges them, and gives them its own format then. Merging
needs up to 4 GiB above `min_free_disk_bytes`, and otherwise waits. Below `min_free_disk_bytes`, writes are refused with
`DISK_FULL`. So check the disk before you start:

```bash
df -h /var/lib/nova
```

If space is short, [make room first](full-disk.md). Keep the backup on another disk, since a backup on the same one is
lost with it.

## 2. Upgrade one server

1. Stop the server: `sudo systemctl stop nova-server` for a service, `docker compose down` with Docker, or Ctrl-C.
2. Install the new version, as in [Install Nova](installing.md#update).
3. Start it. It says `Ready to accept connections`, and `nova-cli INFO` shows the new version.

That is the whole upgrade. The start does this by itself:

- **It opens the files as they are.** Nothing has to be converted first, and no command is needed.
- **Files get the new format only when Nova writes them anyway:** a segment when it is merged, and small files such as
  `RULES` with their next change. So the database moves to the new format bit by bit, in the background.
- **Before it writes the first file that earlier versions can't read, it writes a note:** the file `NEEDS` in the data
  directory.

### The note `NEEDS`

`NEEDS` has one line with the lowest version that can read the files of this database:

```
$ cat /var/lib/nova/NEEDS
nova 0.3.0
```

A version that is too old reads it before it opens anything, and stops:

```text
this database needs Nova 0.3.0 or later, and this is 0.2.1. Nothing was changed. Install 0.3.0, or restore a backup from before the upgrade
```

It changes nothing. `repair`, `segments`, and `migrate` refuse in the same way. A database has no such file until a version opens it that
writes a format which the first release can't read. That version writes the note before it writes anything else. If it is missing or damaged, the server starts anyway: the files themselves refuse a version that is too
old, and the message names the file. A backup has the note too, and `nova-server check-backup` says the same about the
backup.

**Never edit or delete `NEEDS` to get around it.** The note only says what the files say. Without it, the files refuse
the old version all the same, only with a less clear message.

## 3. Upgrade servers with replicas

**Upgrade the replicas first, and the primary last.** A newer primary can write kinds of records that an older replica
can't read, such as the one that says how far a rollup is. A newer replica can always follow an older primary. Until
that one is new too, the replica doesn't learn which values of a rollup are complete. A query of the rollup, such as
`QUERY cpu:1m`, is still right, but takes longer with every hour, since it reads all points that came since. The values
of a single function, such as `cpu:1m:max`, lack the newest periods on the replica until then. So upgrade the primary
soon after its replicas.

### Without automatic failover

1. Upgrade one replica as in [step 2](#2-upgrade-one-server). It catches up with its primary by itself once it starts.
   `REPLICA` on it shows that it is connected, and how far it is behind.
2. Do the same with each of the other replicas, one at a time.
3. Upgrade the primary. While it is stopped, writes fail. The replicas keep answering reads, and connect again by
   themselves when it is back.

If writes can't stop for as long as that takes, hand over first. Send `REPLICA PROMOTE` to a replica that is already
upgraded. It becomes the primary, and no confirmed write is lost. Then upgrade the old primary, and make it a replica of
the new one with [`REPLICA OF <address>`](../COMMANDS.md#following-another-primary). Without automatic failover, the
other replicas don't follow the new primary by themselves: send `REPLICA OF` to each of them too.

### With automatic failover

The order is the same: first the replicas and the witness, one at a time, then the primary.

When the primary stops, a replica that is already upgraded takes over, usually within 7 seconds, as after any failure.
That can lose the last writes that only the old primary had. So **hand over first:** send `REPLICA PROMOTE` to an
upgraded replica, which loses no confirmed write. The other replicas follow the new primary by themselves. Then upgrade
the old primary. When it comes back, it follows the new primary by itself too. If it can't, it goes on refusing writes
with `REPLACED`, and `REPLICA` on it says why in [`rejoin_failing`](../OPERATIONS.md#an-old-primary-after-a-takeover).

Read the changelog for anything about voting: if the new version can't vote together with the old one, the changelog
says what to do during the upgrade, such as setting `failover = "observe"` on all servers until they are all new.

Builds before version 3 of the replication protocol could begin a term only up to 1,000 above their last one, so after
many elections that nobody won, as on a full disk, the server that the voters elected couldn't take over. This version
begins any term that the voters elect it in. If its terms then rise by more than 1,000 at once, it refuses replicas of
the older version with `REPLICATION_VERSION`, which says to upgrade them, and they follow by themselves once they are
upgraded. Such a server can't go back to an older version: that refuses its `REPLICATION` as newer and doesn't start.

Voters whose term an older build raised almost to the last one, 2^63, can't elect anyone, which `REPLICA` and the log
say as `NO_TERM_LEFT`. That takes billions of years of elections, or forged messages: set up such a group again.

### A replica refused with `REPLICA_TOO_OLD`

If the primary is upgraded before a replica, the primary refuses the replica with `REPLICA_TOO_OLD`. The message names
the primary's version, and says to upgrade the replica. Nothing is lost:

- The replica keeps its data, answers reads with it, and keeps trying, as after a lost connection.
- `REPLICA` and `/status` on the replica show the refusal as its last failure.
- Until it is upgraded, it falls behind, so it is no current copy of the primary.

Upgrade the replica. Once it runs the primary's version or a later one, it follows by itself. Nothing has to be done on
the primary. [Upgrading](../COMMANDS.md#upgrading) in the reference has the details.

## 4. If the new version doesn't start

Read the last lines of the log first. With a service, `journalctl -u nova-server -n 50` shows them, and with Docker
`docker compose logs nova`. The message says what is wrong. After an upgrade, it is mostly one of these, and [When Nova
doesn't start](not-starting.md) has all others.

| You see | Reason, and what to do |
| --- | --- |
| `this database needs Nova … or later` | This version is older than the one that last wrote the database. Perhaps the old program is still in the path. Install the version that the message names, or a later one |
| A file that is named as damaged | Stop the server, and run `nova-server repair --data-dir <dir>` with the new version. It shows what is damaged and changes nothing. [Repairing damaged segments](../OPERATIONS.md#repairing-damaged-segments) says what to do next |
| `REPLICATION is damaged` with `from a newer version of Nova` below it | It isn't damaged, although earlier versions call it so. This version is older than the one that wrote the file. Install that one again, or a later one |
| `the log has records from a newer version of Nova` | This version is older than the one that wrote the log. Each release reads the logs of every release before it, but not those of a later one. Install the version that wrote the log again, or a later one, or [restore the backup](#before-10-restore-the-backup) |
| `already in use by another Nova instance` | The old server still runs, with the same data directory. Stop it |
| `DISK_FULL` when clients write | The server runs, but the disk is below `min_free_disk_bytes`. [Make room](full-disk.md) |

**If you can't fix it, install the old version again and start it.** Whether that works, the changelog of the new
version says: it works if the old version reads every format that the new one writes. Otherwise the new version wrote
`NEEDS` when it opened the database, and the old one refuses, saying that the database needs a later version, or that a
file is from a newer version. Then [restore the backup](#before-10-restore-the-backup).

**With the archive of logs on** (`log_archive_max_bytes`), a version without it refuses to start, because the setting
is unknown to it: `"log_archive_max_bytes" … is not a setting`. Remove the setting, and with replication off, also
delete the file `REPLICATION` in the data directory: its role is `off`, and it only holds the archive's history. The
older version then starts with everything there. What going back ends:

- **Restores to a moment** with a backup from before reach only up to when the older version started, since its logs
  have no positions. A restore refuses logs after that, and names the last moment that it can reach.
- **The logs in `kept-logs/` stay,** and the older version neither uses nor deletes them. Keep them for restores of
  those backups, or delete the folder for the room.
- **After the next upgrade,** the archive starts a new history, and only backups made from then on fit it.

**Repair a database with the newest version that has opened it.** An earlier version can't read what a later one
wrote, and `repair --apply` itself writes the newest format. After it, the way back to an earlier version is the backup.

## 5. Go back

### Before 1.0: restore the backup

**This loses everything that was written after the backup.** Stop the server, install the old version, and check the
backup with it:

```bash
nova-server check-backup /backups/nova/before-0.3.0
```

Restore it into a data directory that is empty or doesn't exist, with the settings of the server, and start the old
version with it:

```bash
nova-server restore /backups/nova/before-0.3.0 --config nova.toml --data-dir ./nova-data-restored
nova-server --config nova.toml --data-dir ./nova-data-restored
```

`restore` never changes the backup. **Keep the data directory of the new version** until you know that you won't need
it: it has the writes since the upgrade, and the new version can still open it.

As a service, with the old package unpacked in the current directory:

```sh
sudo systemctl stop nova-server
sudo mv /var/lib/nova /var/lib/nova-after-0.3.0
sudo ./nova-server restore /backups/nova/before-0.3.0 --config /etc/nova/nova.toml --data-dir /var/lib/nova
sudo chown -R nova:nova /var/lib/nova
sudo ./install.sh ./nova-server ./nova-cli
```

The last command puts the old programs in place and starts Nova again.

If you copied the data directory instead of making a backup, put the copy in the place of the data directory, as in
[Install Nova](installing.md#update).

With replicas, go back on the primary. Then give each replica an empty data directory and start it with the old version:
it gets a new copy of the primary's data by itself.

### From 1.0 on: install the version before

Stop the server, install the version that you had before, and start it. Nothing is lost, as long as you go back by one
version. Nothing needs the backup then, but keep it anyway.

### After a crash: start the new version once more

This is about servers with replicas. If the server crashed or lost power, start the new version again and stop it
properly before you go back. A crash can interrupt several deletions that were being carried out together. The new
version finishes all of them at its next start, but one that carried out each deletion by itself finishes only the last.
The others would be missing on this server, although its replicas can have carried them out.

## Bring all files to the newest format (optional)

Nobody has to do this. Starting a new version is the upgrade, and files get the new format by themselves as Nova writes
them. `migrate` is for those who want all files in the newest format at once:

```
$ nova-server migrate --data-dir /var/lib/nova
File      Version    Files        Size   To do
segments  2              2   414 bytes   nothing
logs      -              1     4.1 KiB   move to segments

Needs 4.1 KiB of free space at most, and 115.2 GiB can be used.
Afterwards, Nova 0.1.0 or later is needed.
Nothing was changed. Add --apply to start.
```

As a service, write [`sudo -u nova`](../OPERATIONS.md#as-a-service) in front, or files of root can stop the next start.

This shows each kind of file, its format, and what it would do, how much free space that needs, and which version is
needed afterwards. It changes nothing. To do it, stop the server, and add `--apply`. It works only on a database that no
server has open, and otherwise says that the data directory is `already in use by another Nova instance`:

```
$ nova-server migrate --data-dir /var/lib/nova --apply
...
Moved the points of the logs to segments.
Every file has the newest format now.
```

- **On a server that replicates, the logs stay as they are,** as a primary or a replica, and also once it did. Moving
  their points would give up their positions in the stream and the logs kept for replicas, so that replicas would need
  a whole new copy. Only segments are written again, and the table says `keep` for the logs. They get the new format
  as the server writes new ones.
- **It checks all files first.** If one is damaged, it changes nothing, and says to run `nova-server repair`.
- **It can be interrupted at any step,** and run again. It goes on with the rest.
- **It stops below `min_free_disk_bytes`.** The database can still be opened then.
- **Points don't change.** Deleted points are left out, as whenever Nova writes a segment again. All others stay, and
  their number is compared for each segment.

**Afterwards, the version that `migrate` names, or a later one, is needed.** If earlier releases can't read the files
that it writes, it puts that version into `NEEDS` before it changes the first file. As long as every format is one that
the first release, 0.1.0, reads, it names that one, and writes no note. Make a backup before you run it.

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| `this database needs Nova … or later` | A version that is too old was started. Nothing was changed. Install the version that the message names, or [restore a backup](#before-10-restore-the-backup) from before the upgrade |
| `REPLICA_TOO_OLD` on a replica | Its primary is newer. [Upgrade the replica](#a-replica-refused-with-replica_too_old): it follows by itself then |
| `REPLACED` on the old primary | A replica took over. With automatic failover, the old primary follows it by itself. Without, make it a replica with `REPLICA OF` |
| A file that is named as damaged | Run `nova-server repair` with the newest version that opened the database |
| `check-backup` reports damage | Don't upgrade yet. Keep your older backups, and see [damage in a backup](../OPERATIONS.md#damage-in-a-backup) |
