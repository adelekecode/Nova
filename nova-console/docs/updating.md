# Updating the hosted server, and going back

One deployment replaces two programs at once: the console's server and the `nova-server` that runs each database. Going
back replaces both too. This page is about Railway. On a [VPS](../deploy/README.md) the same is true of the databases,
the log and the backups, and only the way to start another version differs.

## In short

- **Without a volume at `/data`, every deployment removes every database**, and so does going back. Before you add the
  volume, read [which version should start on it first](#the-first-start-on-a-new-volume).
- **Going back works**, with every point that was written in between, as long as no database has a rule made with
  `TS.CREATERULE`. The console offers no way to make one, so this only concerns a rule that somebody made in the files
  themselves.
- **If there is such a rule**, the older `nova-server` refuses that database at each start and changes none of its
  files. Going forward again brings it back whole. The other databases run meanwhile.
- **`/health` doesn't tell you whether the databases run.** The log does.

## Before

1. **Look for the volume.** In Railway, the service has one with the mount path `/data`. If there is none, stop here and
   read [the first start on a new volume](#the-first-start-on-a-new-volume). A server newer than `279edfcc` also says it
   in its log, right after its start: `THE DATABASES ARE LIKELY TO BE LOST`. `279edfcc` and older ones say nothing.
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

## The first start on a new volume

A new volume is empty, and what was in the container is gone with the deployment that adds the volume. So all databases
lose their files once more, and never again after that. Accounts, keys, dashboards and alerts are in Postgres and stay.

**Which version starts first on the empty volume decides what comes back:**

| First on the volume | With the `BACKUP_` settings | Without |
| --- | --- | --- |
| A version that restores by itself | Each database comes back from its last nightly backup, and its owner sees from when it is | Each starts empty, and its owner is told |
| An older one, such as `279edfcc` | Each starts empty, and neither the log nor its owner is told | The same |

An older one also spoils it for later: it makes the empty folders, so a newer version finds them and restores nothing.
If the backup of last night holds something to keep, deploy the newer version first, and then add the volume. Both
deployments go back to that backup, so points written since then are lost.

1. Add the volume with the mount path `/data`, and set `RAILWAY_RUN_UID=0`, since Railway's volumes belong to root, and
   `RAILWAY_DEPLOYMENT_DRAINING_SECONDS=60`, so that the databases can write everything to disk before they stop.
2. Deploy, and look at the log. A newer version says one of these about the place:

   | What it says | Meaning |
   | --- | --- |
   | `the databases are backed up every night` with `place=Volume` | All is well |
   | `nothing is backed up, as BACKUP_URL is not set` with `place=Volume` | The volume works, but holds the only copy |
   | `THE DATABASES ARE LIKELY TO BE LOST` | The volume isn't there, or not at `/data` |

   Then, only this once, it says `databases are without their files, and are restored now`, and for each database
   `a database was lost, and restored from its backup` or `a database was lost, and starts empty`.
3. **The check that works with every version:** write a point to a database of your own, deploy the same version once
   more, and read the point again. Do it right after adding the volume, before anybody relies on it: if the volume
   isn't there after all, this deployment empties every database. The lines of step 2 must not come again.

Only the log says where the databases are. The console shows it to nobody.

## The update

A push to the connected branch deploys. With a volume, only one server can run, so all databases are away for a moment.
Programs get errors then and have to send their points again.

Then look at the log, from its start:

| What it says | Meaning |
| --- | --- |
| `the databases are backed up every night` with `place=Volume` | The volume is there, and so are the `BACKUP_` settings |
| `a database is running`, once for each | That one runs |
| `a database didn't start` | That one doesn't. The `reason` is in the same line |
| `a database that had failed runs again` | It started later by itself |
| `a database reports an error` | It runs, but something is wrong, such as a damaged log whose points are partly lost. `problem` says what |
| `a database was lost` | Its files were missing. It came back from its last backup, or started empty |
| `THE DATABASES ARE LIKELY TO BE LOST` | There is no volume. The databases are from last night's backup or empty |

`/health` answers `ok` as soon as the server itself runs, also if a database refused to start. Otherwise one broken
database would keep a deployment from everybody. So look for `a database didn't start` instead. The server tries again by
itself, after a few seconds at first and then every 15 minutes, and logs the same failure only once a day. The owner of
the database sees on its page since when it hasn't worked, and programs get status 503 and can send their request again
later. Neither of them sees the reason. The admin site has it, if there is one.

Compare the numbers from step 5 as well, and write a point to a database of your own and read it again.

## Going back

1. In **Deployments**, open the menu of the earlier one and choose **Rollback**.
2. **Look at the variables.** Railway brings back those of that time together with the image. If you set the `BACKUP_`
   variables after it, they are gone again, and nothing is backed up at night.
3. **Keep the next push from undoing it**: turn off automatic deployments of the service, or take the change back on the
   branch.
4. Look at the log as above. An older version may lack some of these lines, but `a database is running` and
   `a database didn't start` have been there for long.

**Going back by one version keeps every backup readable.** A server writes a new format of backups only from the version
after the one that could first read it. If you go back further, it may only restore older backups. The format that
begins with `NOVABAK2` is read by every server that has the migration `0018_newer_backups.sql`. So one that writes it
must not be deployed before a server with that migration has run here: `SELECT max(version) FROM migrations` in Postgres
then says 18 or more.

**Let databases that wait for their backup come back first.** The admin site lists them. An older version may not wait
for a backup as long as this one does, and start such a database empty.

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
second changes nothing without `--apply`, and has to say `nothing` after `Damaged`. With `uses unsupported format
version`, this version can't open the backup, although the first command unpacked it. Delete the folder afterwards,
since it holds somebody's data in plain form.

## What was tried, and what wasn't

Tried on 24 December 2026 on a Mac, with the server from before `TS.CREATERULE` (commit `279edfcc`) and the one with it,
the same Postgres and the same folders:

- Forward, back and forward again: all points were there each time, also those written in between, and nothing was
  refused.
- One database with a rule: the older version refused it at the start and when it was started by hand, its files stayed
  the same to the last byte, another database ran beside it, `/health` said `ok`, and the new version opened it again.
- Backups of both versions, unpacked by both. The older `nova-server` opens those without a rule and refuses the one
  with it. The same goes for backups made with `BACKUP START`.
- A folder for all databases that was empty, as a new volume is: with the older and with the newer version first, and
  with and without backups, as the table above says. A second start restored nothing again.

**Not tried:**

- **Linux and release builds**, which is what runs at Railway. These were debug builds on macOS.
- **The hosted data itself**, and databases of its size. The largest here had 48,000 points.
- **A real volume in a container.** On a Mac the log says `place=Unknown`. How `place=Volume` is recognized is only
  tested with examples of what Linux says.
- **Everything about Railway on this page**: adding a volume, rolling back, its backups of volumes, and what it
  does with the old deployment if the new one doesn't start. This is what its documentation says, and it doesn't say
  that the volume stays the same when you roll back.
- **The real storage.** A stand-in on the same machine took the backups.
- A deployment that ends while databases are being written to.
