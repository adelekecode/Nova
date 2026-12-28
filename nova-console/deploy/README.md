# The console on a VPS

One machine runs the console's server and every Nova database. Postgres, which only holds accounts, keys, and
dashboards, stays on Railway. The server keeps keys and sign-ins in memory, so a request never waits for Postgres.

```text
Browser ──► Cloudflare (HTTPS) ──► Caddy ──► server ──► Nova, one for each database
                                     VPS: all on one machine          │
                                                                     └──► Postgres on Railway, encrypted
```

- **Cloudflare** gives visitors HTTPS and hides the VPS. Caddy turns away everybody else, so nobody can go around it.
- **Caddy** passes requests to the server. Its certificate comes from Cloudflare, so nothing asks Let's Encrypt.
- **GitHub** builds the server for every change of it on `dev`, signs in to the VPS with its password, sends the server
  there, and starts it. The workflow is switched off until step 3.

## Setting it up

These steps need your accounts, so you do them. Nothing here is secret but the files that the steps say are.

### 1. Cloudflare

1. Buy a domain at Cloudflare: **Domain Registration > Register Domains**. It then uses Cloudflare already.
2. **DNS > Records > Add record**: type `A`, name `api`, the IPv4 address of the VPS, **Proxied** on. Add no `AAAA`
   record, because Caddy only knows Cloudflare's visitors by their IPv4 address.
3. **SSL/TLS > Overview**: choose **Full (strict)**.
4. **SSL/TLS > Origin Server > Create Certificate**, for `api.` and your domain. Keep the two texts it shows, for
   step 2.3. The private key is secret, and Cloudflare shows it only once.

### 2. The VPS

It needs Docker with the compose plugin. Signed in as the user that GitHub will use:

1. The folder: `mkdir -p /srv/nova-console/caddy`. If that user isn't root, it has to be in the `docker` group, and
   own the folder.
2. Copy [`.env.example`](.env.example) to `/srv/nova-console/.env`, and fill it in. Then
   `chmod 600 /srv/nova-console/.env`.
3. Save the certificate as `/srv/nova-console/caddy/origin.pem` and the key as `/srv/nova-console/caddy/origin.key`,
   then `chmod 600 /srv/nova-console/caddy/origin.key`.

If something on the VPS uses port 443 already, set `PUBLIC_PORT=8443` in `.env`, and in Cloudflare add **Rules >
Origin Rules** that send `api.` and your domain to port 8443.

### 3. GitHub

In the repository: **Settings > Secrets and variables > Actions > New repository secret**.

| Secret | What |
| --- | --- |
| `VPS_HOST` | The IPv4 address of the VPS |
| `VPS_USER` | The user that signs in, such as `root` |
| `VPS_PASSWORD` | Its password |
| `VPS_KNOWN_HOSTS` | What `ssh-keyscan <address>` prints. Check that it matches what the VPS shows with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`. |
| `VPS_PORT` | Only if SSH doesn't use port 22 |
| `VPS_FOLDER` | Only if it isn't `/srv/nova-console` |

Then **Actions > Console > Enable workflow**, and **Run workflow** on `dev`. The first build takes about 15 minutes, later ones a few. Once
it's done, `https://api.<your domain>/health` answers `ok`.

### 4. Moving over

1. At Cloudflare Pages, set `SERVER_URL` to `https://api.<your domain>`, and deploy the website again. It is built
   into the website, which shows it to programs as the address of the API.
2. Nothing changes at GitHub's sign-in app: people still sign in through the website.
3. At Railway, delete the server's service, and keep Postgres. Otherwise both servers would run the same databases.
4. Set up the backups, below.

The names, keys, dashboards, and alerts of the databases are in Postgres, so they are all there on the VPS, but the points
aren't. If the server at Railway made backups, and the VPS has the same `BACKUP_` settings **before its first start**, each
database comes back from its last one by itself. Points that were written after that backup are missing, and its owner
is told so. Without the settings, those that had a backup wait for it, and the others start empty.

## Backups

Every night at `BACKUP_HOUR` (UTC), the server backs up each database to the bucket in `BACKUP_BUCKET`, here the R2 bucket
`nova-backups`, a few at a time. It does so wherever it runs, once the `BACKUP_` settings are there. A database stops
for the seconds it takes to copy its folder, so that the copy is whole, and starts again. The copy is then compressed and
encrypted on the same machine, and sent as `backups/<database id>/<date>.nbk`.

- **Encrypted with `BACKUP_KEY`.** Nobody can read a file without the key, not Cloudflare and not somebody with the R2
  token. Each file also only opens as the backup of its own database, from its own time, so nobody with the token can
  pass one off as another. Without the key, no backup can be read, so keep it in your password manager too. Backups from
  before this server could do that are still read, and are gone after 8 days.
- **Locked for 7 days.** A rule of the bucket keeps anybody from deleting or replacing a backup in its first week, even
  the VPS. A server that was broken into can't take the backups with it.
- **Made up for.** What fails is tried again three more times in the same night, 15 minutes apart. If the server wasn't
  there at that hour, or was replaced during it, it makes the missing backups 5 minutes after its next start. A database
  gets one a night at most, and none has to stop while the storage can't be reached.
- **Confirmed.** After each one, the server asks the storage for its size. Only then it counts as a backup.
- **Deleted after 8 days.** Another rule of the bucket does that, so there are always the last 7 or 8 nights.
- **The last good one stays.** The rules of the bucket don't know whether a backup is any good. So on each night on which
  a database is damaged, doesn't start, is stopped, or can't be backed up, the server looks at its last backup from
  before that. Every 3 days it stores that one again under another name, so that it doesn't get too old. This ends on the
  night on which the database is whole again, or when it is deleted. For a database that is lost and waits for its
  backup, it does the same with the newest one if none is good.
- **The admin site tells you.** Its first page names damaged and lost databases, last good backups that the server
  couldn't look after, nights with failures, and when the last night ended more than 36 hours ago.

The name says what a backup is worth:

| Name | What it holds |
|---|---|
| `2026-12-15T03-00-00Z.nbk` | A database that started and missed nothing, as far as Nova noticed |
| `2026-12-15T03-00-00Z.again-2026-12-18T03-00-05Z.nbk` | The same backup of 15 December, stored again on 18 December |
| `….damaged.nbk` | A database that started, but points can be missing |
| `….broken.nbk` | A database that didn't start |
| `….unchecked.nbk` | A database that was stopped, or a backup made by hand. Nobody opened it to see |

Backups from before there were such names all count as good. Nova finds a damaged part when it opens or reads it, so
damage that nobody has noticed yet can be in a good one too. A version of the server from before there were such names
only sees those without a mark.

The bucket needs its rules to keep backups for more than 3 days, or the last good one is gone before it is stored again.
A copy takes as much room as the backup, and up to three of them exist at a time.

A backup needs free space for a moment: up to twice the size of the database, and 64 MiB that always stay free for the
databases that run. Without that, the database isn't stopped, its backup of that night is left out, the admin site says
so, and the last good one is kept as above. The packed file has to be on the disk because the storage wants to know its
size before it takes it.

A full disk ends this too early. Nova then deletes the files that it kept for damaged logs, the oldest first. Without
them the database counts as whole again, although points are missing, and its last good backup is gone after at most 8
days. If you want that backup, restore it before then, or download it.

The bucket and both rules exist already for the hosted console. What is left:

1. In Cloudflare: **R2 > Manage API tokens > Create Account API token**. Permission **Object Read & Write**, for the
   bucket `nova-backups` only. Put its **Access Key ID** and **Secret Access Key** into `BACKUP_ACCESS_KEY_ID` and
   `BACKUP_SECRET_ACCESS_KEY`.
2. The other `BACKUP_` settings are in `nova-console/deploy/.env` on the computer where this was set up. Copy that file
   to the VPS, as step 2.2 says.

`docker compose logs server | grep backed` shows each night's backups. The first ones come 5 minutes after the
first start with the settings.

To back up one database at once, with the server stopped:

```bash
docker compose run --rm server nova-console backup <database id>
```

### What comes back by itself

When the server starts and the folder of a database is missing, as after a deploy without a volume, it doesn't start that
database empty. It puts the newest backup in its place, or the one before if that can't be read twice, and the owner sees from
when it is. Those of a database that didn't start come last, after all others. Programs get status 503 until then.

- If the storage can't be reached, the server keeps trying, without an end. The owner can choose **Start empty** instead.
- If the storage refuses the server, or no backup can be read, a setting is wrong. The log says so. Correct it, and start
  the server again.
- If the storage lists a backup but never sends it, or not with its size, the server asks for an hour and then takes the
  one before it. The console says to the owner, and the admin site to you, that there is a newer one.
- If the newest backup was made with another `BACKUP_KEY`, the server doesn't take an older one, which would lack points.
  Put the key back, or restore an older one by hand, as below.
- A database that ever had a backup never starts empty by itself. If the storage says that it has none, or if the
  `BACKUP_` settings are missing, the database waits, and the server keeps looking. That is mostly a wrong setting, so the
  log says it once for all databases that wait for the same reason. The admin site has the reason of each.
- A database that never had a backup starts empty, and the owner is told.
- The log also names databases whose files are much newer than they are. An earlier deploy probably emptied those, and
  they are left as they are.

### Restoring a database by hand

The name of each backup is in the bucket, under **R2 > nova-backups > Objects**. Use all of it but `.nbk`. In
`/srv/nova-console`:

```bash
docker compose stop server
docker compose run --rm server nova-console restore <database id> <name, such as 2026-12-15T03-00-00Z>
docker compose start server
```

Both commands do nothing while the database is running. The one that is restored needs the console to be started again,
unless it was waiting for its backup: then the server finds it within a few minutes.

The database as it was stays next to it, in the volume, as `<database id>.before-<date>`. Delete it once the restored one
is right. It also goes when the database is deleted. When the server starts, the log names folders of databases that
Postgres doesn't know, and leaves them alone.

## Every day

- Before an update of a server that people use, read [how it goes and how to go back](../docs/updating.md).
- Every change on `dev` that touches the server or Nova deploys itself. Changes of the website deploy at Cloudflare.
- Starting the new server stops the databases for a few seconds, and they write everything to disk first.
- `docker compose logs -f server` in `/srv/nova-console` shows what happens. `sh update.sh` starts everything again.
- The volume `nova-console_databases` holds every database. Don't delete it.
