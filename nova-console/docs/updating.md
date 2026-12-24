# Updating the hosted server, and going back

One deployment replaces two programs at once: the console's server and the `nova-server` that runs each database. Going
back replaces both too. This page is about Railway. On a [VPS](../deploy/README.md) the same is true of the databases,
the log and the backups, and only the way to start another version differs.

## In short

- **Without a volume at `/data`, don't deploy.** Every deployment then removes every database, and so does going back.
- **Going back works**, with every point that was written in between, as long as no database has a rule made with
  `TS.CREATERULE`. The console offers no way to make one, so this only concerns a rule that somebody made in the files
  themselves.
- **If there is such a rule**, the older `nova-server` refuses that database at each start and changes none of its
  files. Going forward again brings it back whole. The other databases run meanwhile.
- **`/health` doesn't tell you whether the databases run.** The log does.

## Before

1. **Look for the volume.** In Railway, the service has one with the mount path `/data`. The log of a running server says
   it too, right after its start: with `THE DATABASES ARE LIKELY TO BE LOST`, stop here and add the volume first. What is
   in the container then goes with the next deployment, also with the one that adds the volume. Only the last nightly
   backup stays.
2. **Have a backup of last night.** The log has `the backups of tonight are finished` with `failed=0`. Points that were
   written after it aren't in it.
3. **Check one that matters**, as [below](#checking-a-backup). `nova-server check-backup` can't do that: it reads what
   `BACKUP START` makes, and the console's nightly backups are packed and encrypted folders.
4. **Make a backup of the volume too**: the service's **Backups** tab in Railway. It holds all databases
   together, and Railway can put it back without this server.
5. **Write down what you will compare**: for two or three databases, the number of points in the last day.
6. **Know the way back.** In **Deployments**, find the one that runs now. Railway keeps its image for a limited time after
   it was replaced, between a day and a few days depending on the plan. After that, **Redeploy** builds the same version
   again, which can take 15 minutes.

## The update

A push to the connected branch deploys. With a volume, only one server can run, so all databases are away for a moment.
Programs get errors then and have to send their points again.

Then look at the log, from its start:

| What it says | Meaning |
| --- | --- |
| `the databases are backed up every night` with `place=Volume` | The volume is there, and so are the `BACKUP_` settings |
| `a database is running`, once for each | That one runs |
| `a database didn't start` | That one doesn't. The reason is in the same line |
| `a database was lost` | Its files were missing. It came back from its last backup, or started empty |
| `THE DATABASES ARE LIKELY TO BE LOST` | There is no volume. The databases are from last night's backup or empty |

`/health` answers `ok` as soon as the server itself runs, also if a database refused to start. So compare the numbers
from step 5 as well, and write a point to a database of your own and read it again.

## Going back

1. In **Deployments**, open the menu of the earlier one and choose **Rollback**.
2. **Look at the variables.** Railway brings back those of that time together with the image. If you set the `BACKUP_`
   variables after it, they are gone again, and nothing is backed up at night.
3. **Keep the next push from undoing it**: turn off automatic deployments of the service, or take the change back on the
   branch.
4. Look at the log as above. An older version may lack some of these lines, but `a database is running` and
   `a database didn't start` have been there for long.

**Postgres stays as it is.** An update only adds tables and columns, which the older server leaves alone. Don't put an
older copy of it back: databases, keys and accounts made since then would be missing.

**Don't go back without the volume.** The older server doesn't know how to bring a database back from its backup. If a
folder is missing, it starts the database empty, and its log doesn't mention it.

### If a database refuses the older version

Its line in the log then has `uses unsupported format version`, with the name of the file, such as `RULES`.
Nothing is damaged. You can:

- **Go forward again.** The database runs at once, with all its points. This is the better choice unless the new version
  itself is what you have to get away from.
- **Put back a backup from before the rule.** Everything since then is lost for this database. On a VPS,
  [restore it by hand](../deploy/README.md#restoring-a-database-by-hand). On Railway, restore the backup of the
  volume in the **Backups** tab, which takes **all** databases back to that moment. Railway mounts it as a new volume and
  keeps the old one, so nothing is gone for good.

Removing the rule before going back helps only if no points of its series were deleted while it was there. Otherwise the
older version refuses `DELETIONS` in the same way.

## Checking a backup

This downloads one backup, decrypts it into an empty folder on your own computer, and reads all of it. The server and its
databases aren't touched. You need `nova-console` and `nova-server` of the version that is meant to open the backup, so
the **older** one if it is for going back, and the five `BACKUP_` settings of the server as environment variables.

```bash
mkdir check && cd check
export DATA_DIR="$PWD" DATABASE_URL=postgres://nobody@localhost/unused
nova-console restore <database id> <date, such as 2026-12-24T03-00-00Z>
nova-server repair --data-dir <database id>/data
```

The first command has to end with `Restored`: it refuses a backup that was changed or that another key encrypted. The
second changes nothing without `--apply`, and has to say `nothing` after `Damaged`. With `uses unsupported format version`, this
version can't open the backup, although the first command unpacked it. Delete the folder afterwards, since it holds
somebody's data in plain form.

## What was tried, and what wasn't

Tried on 24 December 2026 on a Mac, with the server from before `TS.CREATERULE` (commit `279edfcc`) and the one with it,
the same Postgres and the same folders:

- Forward, back and forward again: all points were there each time, also those written in between, and nothing was
  refused.
- One database with a rule: the older version refused it at the start and when it was started by hand, its files stayed
  the same to the last byte, another database ran beside it, `/health` said `ok`, and the new version opened it again.
- Backups of both versions, unpacked by both. The older `nova-server` opens those without a rule and refuses the one
  with it. The same goes for backups made with `BACKUP START`.
- A folder that was missing: the older server started the database empty, the new one restored it.

**Not tried:**

- **Linux and release builds**, which is what runs at Railway. These were debug builds on macOS.
- **The hosted data itself**, and databases of its size. The largest here had 48,000 points.
- **Everything about Railway on this page**: rolling back, its backups of volumes, and what it does with the old
  deployment if the new one doesn't start. This is what its documentation says, and it doesn't say that the volume stays
  the same when you roll back.
- **The real storage.** A stand-in on the same machine took the backups.
- A deployment that ends while databases are being written to.
