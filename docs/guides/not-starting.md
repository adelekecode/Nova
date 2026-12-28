# When Nova doesn't start

Nova says why it doesn't start in the last lines that it writes. Find those, look for the same words below, and do what
stands there. **A start that fails deletes nothing**, so take your time.

**Don't delete files from the data directory to get past a message**, and don't start with an empty directory in its
place while clients write. Each of these messages is there because going on would lose something without telling you.

## 1. Read the last lines

| How Nova runs | Command |
| --- | --- |
| As a [service](../OPERATIONS.md#as-a-service) | `journalctl -u nova-server -n 50 --no-pager` |
| With Docker | `docker compose logs --tail 50 nova` |
| On [Kubernetes](../../deploy/kubernetes/README.md) | `kubectl logs --previous <pod>` |
| In a terminal | It is above the prompt |

The reason starts with `Error:`, and the lines below `Caused by:` have the details. A service tries again every few
seconds, so the same lines repeat. That is harmless, and Nova runs again once the cause is gone.

**No `Error:` at all?**

- **Nova may still be starting.** After a crash, it first reads its log, which can take a while with much data. With a
  [`status_listen`](full-disk.md#notice-it-early), `/ready` says `starting` meanwhile.
- **It may wait for room.** `/ready` says `waiting for room on the disk`, and the log says so too.
  [Make room](full-disk.md), and the start goes on by itself.
- **The system may have ended it**, mostly because memory ran out. `systemctl status nova-server` says `oom-kill` then,
  and `docker inspect` says `"OOMKilled": true`. [Plan memory](capacity.md) says how much Nova needs.

## 2. Find the message

### Settings, addresses, and rights

Nothing is wrong with your data.

| The message has | What to do |
| --- | --- |
| `is not a setting`, `unexpected argument`, or `must be` | Correct the setting that it names. `nova-server check-config --config nova.toml` finds [all mistakes at once](settings.md) without starting anything |
| `can't use the config file` | The path after `--config` is wrong, or the user that runs Nova may not read the file |
| `another program uses 127.0.0.1:7422 already` | Mostly, Nova runs already. Look with `nova-cli PING`. If it is another program, choose another address with `listen` |
| `is already in use by another Nova instance` | Another Nova has this data directory open. Stop that one. The file `nova.lock` may stay: it doesn't block anything by itself |
| `Permission denied` | The user that runs Nova has to own the data directory. For the service: `sudo chown -R nova:nova /var/lib/nova`. This also happens after somebody ran `nova-server` once as root |
| `Read-only file system` | The disk is mounted so that nobody can write, which Linux does by itself after errors of the disk. Look at `dmesg` before you mount it again. For the service, a `data_dir` elsewhere needs [`ReadWritePaths`](../OPERATIONS.md#as-a-service) |
| `tls_cert_file can't be used` or `tls_key_file can't be used` | The file is missing, isn't readable, or isn't what it should be. [Encryption](../OPERATIONS.md#encryption) |
| `users_file can't be used` | It names the line. [Users](teams.md) |
| `failed to look up` | The name in an address isn't known on this machine. Correct it, or write the IP address |

### The wrong directory or the wrong version

Your data is whole.

| The message has | What to do |
| --- | --- |
| `this database needs Nova … or later` | This program is older than the one that last wrote the data. Install the version that it names. [Going back](upgrades.md#5-go-back) needs a backup |
| `the log has records from a newer version of Nova` | The same: install the newer version again |
| `uses unsupported format version` | The same, for a single file |
| `is a backup and not a data directory` | Restore it to a new directory, and start with that: `nova-server restore <backup> --data-dir <new directory>` |
| `because the restore didn't finish` | Delete that directory, and restore the backup again |

### A file is missing or damaged

Nova keeps two copies of each small file that it can't do without: `MANIFEST` in `segments/`, and `RULES`, `DELETIONS`,
and `DESCRIPTIONS`. The second one ends in `.2`. If one copy is missing or damaged, Nova uses the other and writes both
again. **So these messages mean that both are gone**, mostly because files were deleted or copied in part, or because
the disk is failing. Only `GAPS` has a single copy. It exists once points were lost, and says which.

Nova starts by itself with [damaged logs](problems/damaged-log.md) and with [segments that can't be
read](problems/segments-missing.md), and says so on `/status`.

**First make a copy of the whole data directory**, while Nova is stopped. Then:

| The message has | What it means | What to do |
| --- | --- | --- |
| `holds segments but no manifest` | The list that says which files count is gone | Look whether you moved or copied the directory without all of it. If so, bring the rest. Otherwise [restore a backup](#restore-a-backup) |
| `segments, which are missing` | The folder `segments/` is gone or empty | The same |
| `MANIFEST is damaged` | Both lists are damaged | [Restore a backup](#restore-a-backup) |
| `DELETIONS is missing` or `DELETIONS is damaged` | Nova no longer knows which points were deleted, and would show them again | [Restore a backup](#restore-a-backup) |
| `GAPS is missing` or `GAPS is damaged` | Nova no longer knows which points were lost earlier, and answers couldn't say what they lack | [Restore a backup](#restore-a-backup) |
| `RULES is missing` or `RULES is damaged` | The [limits](expiry.md) and rollups are gone. Nova would delete points too early | [Bring the limits back](#bring-the-limits-back) |
| `DESCRIPTIONS is missing` or `DESCRIPTIONS is damaged` | The same for what [Redis clients](redis.md) set with `TS.CREATE` | [Bring the limits back](#bring-the-limits-back) |

## 3. Check that it works

```sh
nova-cli PING
```

`PONG` means that Nova accepts commands. If it has a `status_listen`, look at `/status` too: lines that start with
`problem:` say what isn't whole, each with [its page](problems/README.md).

## Restore a backup

Put it in a new directory, and keep the old one until everything works:

```sh
nova-server check-backup /backups/nova/<backup>
nova-server restore /backups/nova/<backup> --data-dir /var/lib/nova-restored
```

As a service, [restore as the user `nova`](../OPERATIONS.md#restoring-a-backup) into the place of the old directory
instead, since the service may write nowhere else.

Then start Nova with `data_dir` set to the new directory. What was written after the backup is missing. If the server
[kept its logs](../OPERATIONS.md#restoring-to-a-chosen-moment), a restore can bring that back too. [Back up and
restore](backups.md) goes through all of it.

**Without a backup, ask before you change anything.** The points are in the files of `segments/` and in the logs, and most
of them may still be readable. [Open an issue](https://github.com/adelekecode/Nova/issues) with the message and a list of
the files, without their contents.

## Bring the limits back

**With a backup**, copy the file from there. The points stay as they are now:

```sh
cp /backups/nova/<backup>/RULES /var/lib/nova/RULES
```

As a service, copy it with `sudo install -o nova -g nova -m 600` in place of `cp`, so that the file belongs to the user
that runs Nova. Limits that were changed after the backup are as they were then. If a
rollup was added after it, Nova says again that `RULES` is missing, and the backup is too old for this.

**Without one**, give up what was in it. This keeps every point. As a service, begin each command with
`sudo -u nova /usr/local/bin/`, as in `sudo -u nova /usr/local/bin/nova-server repair`. As another user, it would leave
files that Nova can't write.

1. If the file is damaged and not missing, move `RULES` and `RULES.2` out of the data directory.
2. `nova-server repair --without RULES --data-dir /var/lib/nova` says what is lost, and changes nothing.
3. The same with `--apply` puts an empty file in its place.
4. **Before you start Nova**, look at `retention` in the settings: it applies to every series now, and older points are
   deleted. Leave it out to keep everything.
5. Start Nova, and [set the limits again](expiry.md).

For the other file, write `DESCRIPTIONS` in place of `RULES`.
