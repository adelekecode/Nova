# Nova Console

A place to create Nova databases, send data to them, and look at it. People sign in with GitHub, get a database in a second, and use it over HTTP or by clicking.

| Folder | What it is | Where it runs |
|---|---|---|
| [`brand`](brand) | The logo, with a transparent background. `light` and `dark` say which background it is for. | |
| [`server`](server) | Accounts, databases, and the API. Rust with Axum, and Postgres for accounts. It starts one Nova for each database. | A container, at Railway or on a VPS |
| [`web`](web) | The website, the docs, and the console. React, Vite, and Tailwind CSS. | Cloudflare Pages |

Each has its own settings and is deployed on its own. Neither reads the other's `.env`.

```
Browser ──► web (Cloudflare) ── /api, /auth ──► server ──► Nova, one for each database
Programs ─────────────────────── /v1 ─────────► server ──► Postgres: accounts, keys, dashboards, alerts
```

The website passes `/api` and `/auth` on to the server, so a browser only knows one address. Otherwise Safari and Firefox would not send the cookie that keeps people signed in. Programs and the live demo use the server's own address.

## Run it on this machine

You need Docker and Node.js 22.

1. **Create a GitHub app** at [github.com/settings/developers](https://github.com/settings/developers), under "OAuth Apps":

   | Field | Value |
   |---|---|
   | Homepage URL | `http://localhost:4400` |
   | Authorization callback URL | `http://localhost:4400/auth/github/callback` |

2. **Fill in the settings.** Copy `server/.env.example` to `server/.env`, and put the client ID, the client secret, and a password for Postgres into it. Copy `web/.env.example` to `web/.env`, which needs no change.

3. **Start the server.** The first time takes several minutes, because it builds Nova and the server. It builds them from `main` on GitHub, so changes on this machine need the next section.

   ```bash
   cd nova-console/server && docker compose up --build
   ```

4. **Start the website** in another terminal, and open <http://localhost:4400>.

   ```bash
   cd nova-console/web && npm ci && npm run dev
   ```

`docker compose down` stops the server and keeps all data. Adding `--volumes` deletes it.

### Without Docker or a GitHub app

For work on the website or the server, `node nova-console/server/test/local.mjs` starts the server with a Postgres of its own and a stand-in for GitHub that signs in without a password. It needs a local Postgres, and both programs: `cargo build` in `nova-console/server`, and `cargo build --release -p nova-server` in the first folder.

## Settings

### Server

| Name | Meaning |
|---|---|
| `DATABASE_URL` | Address of Postgres. `compose.yaml` sets it. Add `?sslmode=require` when Postgres is elsewhere, so that the connection is always encrypted. |
| `DATABASE_CA_FILE` | A certificate file that Postgres's certificate has to come from. Without it, the connection is encrypted without checking whose certificate it is, as `sslmode=require` does in `psql`. |
| `WEB_URL` | Address of the website. Needs HTTPS unless it is this machine. Only this website can use the console's own API. |
| `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET` | From the GitHub app. Without them everything works but signing in. |
| `ANTHROPIC_API_KEY` | A key from the [Claude Console](https://platform.claude.com) for the assistant on the Query page, which also designs dashboards. Without it, both are hidden. A Claude subscription has no such key. |
| `BACHS_API_KEY` | A secret key from [Bachs](https://bachs.io) for selling Pro. `sk_sandbox_` keys use the sandbox, `sk_live_` keys take real payments. Without it and the next two, everybody has Free. |
| `BACHS_WEBHOOK_SECRET` | The secret of the webhook endpoint `https://<server>/billing/webhook` in Bachs, for the events `customer.subscription.created`, `.updated` and `.deleted`. |
| `BACHS_PRO_MONTHLY`, `BACHS_PRO_YEARLY` | The product ids of Pro paid each month and each year. The yearly one is optional. |
| `DISCORD_BILLING_WEBHOOK` | Optional, and only used with the settings of Bachs above. A Discord webhook (`https://discord.com/api/webhooks/…`) that is told about every Bachs event the webhook endpoint subscribes to: new customers and subscribers, payments and failed payments, cancellations, refunds, payouts and a low balance. |
| `ASSISTANT_QUESTIONS_PER_DAY` | Questions that all people together can ask the assistant in a day. What counts are the requests to Claude, three for each of these questions, whatever becomes of the answer. Once they are used up, only people with Pro can ask more. Default: 300. |
| `ANSWERS_MEMORY_BYTES` | Memory for all answers that are being built or sent, together. Questions beyond it wait a moment and are then refused with `BUSY`. Default: an eighth of the memory of the container or machine, but at least 256 MiB and at most 1 GiB. The log says how much it is when the server starts. |
| `BACKUP_URL`, `BACKUP_BUCKET`, `BACKUP_ACCESS_KEY_ID`, `BACKUP_SECRET_ACCESS_KEY`, `BACKUP_KEY` | Where the encrypted backups of each night go: Cloudflare R2, or any storage that speaks S3. All five are needed. Without `BACKUP_URL`, there are no backups. [`deploy/README.md`](deploy/README.md#backups) explains them. |
| `BACKUP_HOUR` | The hour in UTC at which the backups start. Default: 3. |
| `ADMIN_GITHUB_IDS` | Who can use the [admin site](#admin-site-cloudflare-pages): the numbers of their GitHub accounts, with commas between them. `https://api.github.com/users/<name>` has the number of a name as `id`. Without it and the next one, there is no admin site. |
| `ADMIN_URL` | Address of the admin site, which is another one than `WEB_URL`. Needs HTTPS unless it is this machine. |
| `PORT` | Listens on this port of all addresses. Railway sets it. |
| `LISTEN` | Address and port if there is no `PORT`. Default: `127.0.0.1:4401`. |
| `NOVA_SERVER` | The program `nova-server`. Set in the image. |
| `DATA_DIR` | Folder for all databases. Default: `data`. `/data` in the image. |

`POSTGRES_PASSWORD` is only for the Postgres in `compose.yaml`.

### Website

| Name | Meaning |
|---|---|
| `SERVER_URL` | Address of the server. Used when the website is built, and by the functions that pass requests on. Everybody can read it. |

## Deploy

Use **another GitHub app** than the one for your machine, because an app has one callback address. Deploy the server first, as the website needs its address.

### Server: Railway

This is how the hosted console runs. Railway keeps no files between deploys unless the service has a volume at `/data`, so without one, every deploy empties every database. The server looks for that when it starts, and its log then has an error with `THE DATABASES ARE LIKELY TO BE LOST`.

Everything happens in Railway's dashboard. [`server/.env.railway.example`](server/.env.railway.example) holds the variables.

1. **New Project > Deploy PostgreSQL.** It creates its own password, and the service is called `Postgres`.
2. **Create > GitHub Repo**, and choose this repository. The root directory can stay as Railway sets it. The first deployment fails until the next steps are done.
3. **Variables > Raw Editor:** paste `server/.env.railway.example`, and fill in the client ID, the client secret, and `WEB_URL`. For the assistant, also fill in `ANTHROPIC_API_KEY`, and set a monthly spending limit in the Claude Console. Seal both secrets.
4. **Add a volume** to the service (right-click the canvas, or press `⌘K`), with the mount path `/data`. Without it, every deployment deletes all databases.
5. **Settings > Deploy:** set the healthcheck path to `/health`, and keep one replica.
6. **Settings > Networking > Generate Domain**, with port `4401`. This is the `SERVER_URL` of the website, and the address that programs use.
7. **Deploy**, and open `/health` at that address. The server only answers once it has reached Postgres and started. Later, it doesn't ask Postgres again for this.

Railway deploys again for every push to the branch. **Settings > Watch Paths** can keep it to `/nova-console/server/**`, `/crates/**`, `/Cargo.toml` and `/Cargo.lock`. A deployment takes the databases away for a moment, because only one server can use the volume at a time. Run exactly one replica.

**Before an update of a server that people use,** read [how it goes and how to go back](docs/updating.md): what to check first, what the log says when it worked, and when the older version can't open a database anymore.

### Server: a VPS

[`deploy/README.md`](deploy/README.md) says how. GitHub builds the server and starts it there, with Caddy and Cloudflare in front, and Postgres can stay on Railway. The workflow for it is switched off until somebody sets it up.

### Website: Cloudflare Pages

Connect the repository under **Workers & Pages > Create > Pages**:

| Field | Value |
|---|---|
| Root directory | `nova-console/web` |
| Build command | `npm run build` |
| Build output directory | `dist` |
| Environment variable | `SERVER_URL`, the address of the server |
| Build watch paths | `nova-console/web/*`, `docs/*`, `clients/*`, `crates/client/*`, `benchmarks/results/*`, `README.md` |

Use the address of the website as `WEB_URL` of the server, and for the GitHub app. Cloudflare also builds previews of other branches. They show everything, but nobody can sign in there, because the server only trusts `WEB_URL`.

The free plan includes 100,000 function requests a day. An open console makes about 1,000 an hour while it is visible.

### Admin site: Cloudflare Pages

A second site from the same code, for the people who run the server. It shows what needs attention, everybody with an account, every database with the reason if it isn't running and what is wrong with it if it is, what people do in the console, and the state of the server and its backups. It changes nothing, and has no points and no names of metrics.

Create another Pages project for the same repository, with the same fields as the website but for these two:

| Field | Value |
|---|---|
| Build command | `npm run build:admin` |
| Build output directory | `dist-admin` |

Then set `ADMIN_URL` to the address of this project and `ADMIN_GITHUB_IDS` to your GitHub number at the server, and deploy the server. The GitHub app stays as it is, because GitHub sends admins back to the website, which passes them on.

- The server checks the list at every request. Whoever is taken off it is out as soon as the server has started with the new list.
- The admin site has a session of its own, for 7 days. So one GitHub account can be signed in to the console and to the admin site at once, signing out of one leaves the other as it is, and neither session works at the other site.

On this machine, `npm run dev:admin` shows it at <http://localhost:4410>, beside `npm run dev`. With `local.mjs`, ada is an admin and bola isn't. With a GitHub app, put `ADMIN_URL=http://localhost:4410` and your number into `server/.env`.

## Limits and safety

- What each database can use is in [`server/src/limits.rs`](server/src/limits.rs). The website shows these numbers, so they only have to change there.
- Each database is a process with a password of its own that only listens inside the container. Requests of users are parsed and checked before they reach it.
- Of API keys and sessions, only a hash is stored. GitHub's token is used to ask who somebody is, and never stored. Deleting an account asks for a new one, to take back the console's access.
- The assistant sends Claude the question, the names of metrics and labels with some values of each label, and a summary of the result on the page. The server only passes on commands that read. A question costs about one cent, and each person can ask 40 a day, or 50 with Pro.
- Saved queries and dashboards are in Postgres, and belong to a database. A dashboard only has commands that read.
- Imported files are read in the browser. Only their points reach the server, with the same checks as those of programs.
- The Data page gets new points over a WebSocket from this server, so it only shows live what is written through this server.
- Alerts go to the Discord or Slack channels and the webhooks that somebody adds, with the names of series and their values. A webhook has to be on the public internet, and each message to it is signed.
- What people do with a database in the console is recorded for the page Activity: who did what, and when. Entries are kept for 90 days, at most 5,000 for each database, and go with their database or account. They have no addresses, no secrets of keys and no values of points.
- **Backups need the `BACKUP_` settings.** Without them, the volume holds the only copy of all databases. A database whose files are missing when the server starts comes back from its last backup by itself, as [`deploy/README.md`](deploy/README.md#what-comes-back-by-itself) says.

## Test

```bash
node --test nova-console/server/test/console.test.mjs
node --test nova-console/server/test/ending.test.mjs
node --test nova-console/server/test/restore.test.mjs
node --test nova-console/server/test/failing.test.mjs
node --test nova-console/server/test/keeping.test.mjs
node --test nova-console/server/test/activity.test.mjs
node --test nova-console/server/test/admin.test.mjs
```

This starts everything with empty data and uses it as people and programs would. It needs the same programs as `local.mjs`.

```bash
cd nova-console/server && cargo test
```

```bash
cd nova-console/web && npm run check && node --test src/import/import.test.mjs src/lib/*.test.mjs src/admin/*.test.mjs
```
