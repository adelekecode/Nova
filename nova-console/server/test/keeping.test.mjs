// Damages databases, lets more nights go by than backups are kept, and looks at which backups are left.
//
//   node --test nova-console/server/test/keeping.test.mjs
//
// A day has only a few seconds here. local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { accounts, fakeGithub } from "./fake-github.mjs";
import { fakeStorage } from "./fake-storage.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const DAY = 3000, KEPT_DAYS = 8;
const data = mkdtempSync(join(tmpdir(), "nova-keeping-")), folders = join(data, "databases");
const origin = "http://127.0.0.1:4447", website = "http://localhost:4446";
const SECRET = "test-secret-of-the-storage";
const withBackups = {
  BACKUP_URL: "http://127.0.0.1:4449", BACKUP_BUCKET: "test-backups", BACKUP_ACCESS_KEY_ID: "test-id",
  BACKUP_SECRET_ACCESS_KEY: SECRET, BACKUP_KEY: randomBytes(32).toString("base64"),
};
let github, storage, postgres, server, log = "";

/** With `hasNights`, a night comes every few seconds. Without, the next one is hours away. */
async function startConsole(hasNights, more = {}) {
  log = "";
  const far = (new Date().getUTCHours() + 12) % 24;
  const settings = { ...withBackups, ADMIN_GITHUB_IDS: "1", ADMIN_URL: "http://localhost:4445", ...(hasNights ? { TEST_DAY_MS: `${DAY}` } : { BACKUP_HOUR: `${far}` }), ...more };
  server = await startServer({
    port: 4447, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4448, settings, log: (text) => (log += text.replace(/\x1b\[\d*m/g, "")),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
}
async function stopConsole() {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill("SIGTERM");
  await once(server, "exit");
}
const program = process.env.CONSOLE_SERVER ?? fileURLToPath(new URL("../target/debug/nova-console", import.meta.url));
const byHand = async (...words) => (await promisify(execFile)(program, words, {
  cwd: data, env: { PATH: process.env.PATH, DATABASE_URL: postgres.url, DATA_DIR: folders, ...withBackups },
})).stdout;
const sql = (text) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", text], { encoding: "utf8" }).trim();
const until = async (what, isTrue) => {
  for (let tries = 0; tries < 1200; tries++) {
    const found = await isTrue();
    if (found) return found;
    await sleep(50);
  }
  assert.fail(`${what} never happened\n${log}`);
};

async function ask(method, path, { cookie }, body) {
  const answer = await fetch(`${origin}/api${path}`, {
    method, headers: { cookie, origin: website, "content-type": "application/json" }, body: body && JSON.stringify(body),
  });
  const text = await answer.text();
  return { status: answer.status, body: text && JSON.parse(text) };
}
async function viaKey(path, { key }, body) {
  const answer = await fetch(`${origin}/v1/${path}`, {
    method: "POST", headers: { authorization: `Bearer ${key}`, "content-type": "application/json" }, body: JSON.stringify(body),
  });
  return { status: answer.status, body: await answer.json() };
}
/** What the admin site shows. Its own way of signing in is tested in admin.test.mjs. */
async function admin(path) {
  sql("INSERT INTO admin_sessions (token_hash, github_id, login, expires_at) VALUES (sha256('look'), 1, 'ada', now() + interval '1 hour') ON CONFLICT DO NOTHING");
  const answer = await fetch(`${origin}/api/admin/${path}`, { headers: { cookie: "nova_admin_session=look" } });
  assert.equal(answer.status, 200);
  return answer.json();
}
const inAdmin = async ({ id }) => (await admin("databases")).databases.find((database) => database.id === id);
const about = async (database) => (await ask("GET", `/databases/${database.id}`, database)).body;
const inState = (database, state) => until(`${database.name} ${state}`, async () => {
  const found = await about(database);
  return found.state === state && found;
});
const folderOf = ({ id }) => join(folders, id);
const write = (database, value) => viaKey("write", database, { metric: "kept", value });
const valuesIn = async (database) => {
  const { body } = await viaKey("query", database, { metric: "kept", from: "-1h" });
  return body.series.flatMap(({ points }) => points.map(([, value]) => value));
};

/** Each has an owner of its own, as everybody has room for a few databases only. */
let people = 100;
async function databaseOf(name, ...values) {
  github.next = ++people;
  accounts[people] = { ...accounts[1], id: people, login: `person-${people}` };
  const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const there = await fetch(started.headers.get("location"), { redirect: "manual" });
  const back = await fetch(there.headers.get("location").replace(website, origin), {
    redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") },
  });
  const cookie = cookieOf(back, "nova_session");
  const { status, body } = await ask("POST", "/databases", { cookie }, { name });
  assert.equal(status, 201);
  // Only older ones are missed when their folder is gone.
  sql(`UPDATE databases SET created_at = now() - interval '2 days' WHERE id = '${body.database.id}'`);
  const database = { id: body.database.id, key: body.key, cookie, name };
  for (const value of values) {
    assert.equal((await write(database, value)).status, 200);
    await sleep(5);
  }
  return database;
}

/** The names of all backups of a database, without its folder, with the oldest first. */
const backupsOf = ({ id }) => [...storage.files.keys()].filter((name) => name.startsWith(`backups/${id}/`)).map((name) => name.split("/")[2]).sort();
const timeOf = (name) => Date.parse(name.slice(0, 20).replace(/T(\d\d)-(\d\d)-/, "T$1:$2:"));

let healthy, damaged, broken, stopped, deleted, lastGood, damagedAt;

before(async () => {
  github = await fakeGithub(4448);
  storage = await fakeStorage(4449, SECRET, withBackups.BACKUP_BUCKET);
  storage.keepMs = KEPT_DAYS * DAY;
  postgres = startPostgres(data, 5447);
  await startConsole(false);
  healthy = await databaseOf("healthy", 1);
  damaged = await databaseOf("damaged", 1, 2, 3, 4, 5, 6);
  broken = await databaseOf("broken", 1, 2);
  stopped = await databaseOf("stopped", 1);
  deleted = await databaseOf("deleted", 1);
  const all = [healthy, damaged, broken, stopped, deleted];
  await stopConsole();
  await startConsole(true);
  await until("a first night", () => all.every((database) => backupsOf(database).length > 0));
  assert.equal((await ask("POST", `/databases/${stopped.id}/stop`, stopped)).status, 204);
  await stopConsole();

  lastGood = new Map(all.map((database) => [database, backupsOf(database).at(-1)]));
  damagedAt = Date.now();
  // The value of the first point. What comes before the name is a beginning of 4096 bytes and the head of a record.
  const file = join(folderOf(damaged), "data", "nova.wal"), bytes = readFileSync(file);
  bytes[bytes.indexOf("kept", 4096) + 14] ^= 0xff;
  writeFileSync(file, bytes);
  for (const one of [broken, deleted]) for (const name of ["RULES", "RULES.2"]) writeFileSync(join(folderOf(one), "data", name), "NVRL, but not what comes after it");
  await startConsole(true);
  await inState(damaged, "running");
  await inState(broken, "failed");
  await inState(deleted, "failed");
});
after(async () => {
  await stopConsole();
  github?.close();
  github?.closeAllConnections();
  storage?.close();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("the last good backup is still there after more nights than backups are kept", async () => {
  // Three nights in, so that a backup of the damaged one, and one that was stored again, may exist.
  await sleep(3 * DAY);
  assert.equal((await ask("DELETE", `/databases/${deleted.id}`, deleted)).status, 204);
  await until("enough nights", () => Date.now() - damagedAt > (2 * KEPT_DAYS + 2) * DAY);
  for (const database of [damaged, broken, stopped]) {
    const left = backupsOf(database), good = lastGood.get(database);
    assert.ok(left.some((name) => timeOf(name) === timeOf(good)), `${database.name}: ${good} is gone, and there is ${left}`);
    // Neither the good one nor the others pile up.
    assert.ok(left.length <= KEPT_DAYS + 5, `${database.name}: ${left}`);
  }
});

test("backups of a healthy database go as always, and so do all of a deleted one", async () => {
  const left = backupsOf(healthy);
  assert.ok(left.length > 0 && left.length <= KEPT_DAYS + 1, `${left}`);
  assert.ok(left.every((name) => /^[^.]+\.nbk$/.test(name)), `${left}`);
  assert.ok(timeOf(left[0]) > damagedAt, `${left}`);
  assert.deepEqual(backupsOf(deleted), []);
});

test("their owners are told since when, and which backup is kept", async () => {
  const { state, damage, kept_backup } = await inState(damaged, "running");
  assert.equal(state, "running");
  assert.ok(Math.abs(damage.since - damagedAt) < 60_000);
  assert.equal(kept_backup, timeOf(lastGood.get(damaged)));
  assert.equal((await inState(damaged, "running")).damage.since, damage.since);
  const failed = await inState(broken, "failed");
  assert.equal(failed.damage, null);
  assert.equal(failed.kept_backup, timeOf(lastGood.get(broken)));
  assert.deepEqual([(await inState(healthy, "running")).damage, (await inState(healthy, "running")).kept_backup], [null, null]);
});

test("the admin site tells of the same databases, and of backups that can't be looked after, also after a restart", async () => {
  const { faults, server: { backups } } = await admin("overview?range=24h");
  assert.deepEqual([faults.damaged, faults.damaged_kept, faults.damaged_without_backup, faults.unkept], [1, 1, 0, 0]);
  assert.equal(faults.damaged_since, (await inState(damaged, "running")).damage.since);
  assert.ok(Date.now() - backups.last.at < 60_000);
  const good = timeOf(lastGood.get(damaged));
  const { damaged_since, kept_backup, kept_problem } = await inAdmin(damaged);
  assert.deepEqual([damaged_since, kept_backup, kept_problem], [faults.damaged_since, good, null]);
  assert.equal(await until("the kept backup of the broken one", async () => (await inAdmin(broken)).kept_backup), timeOf(lastGood.get(broken)));
  const { damaged_since: none, kept_backup: neither } = await inAdmin(healthy);
  assert.deepEqual([none, neither], [null, null]);

  // A night in which the storage accepts everything and keeps nothing changes nothing about the good backup.
  const goodAt = () => sql(`SELECT extract(epoch FROM good_backup_at) FROM databases WHERE id = '${healthy.id}'`);
  storage.mode = "forgetful";
  const nightEnded = async () => (await admin("overview?range=24h")).server.backups.last;
  const night = (await nightEnded()).at;
  await until("the next night", async () => (await nightEnded()).at > night);
  const before = goodAt(), second = (await nightEnded()).at;
  await until("one more night", async () => (await nightEnded()).at > second);
  assert.ok((await nightEnded()).failed > 0);
  assert.equal(goodAt(), before);

  storage.mode = "refusing";
  await until("a night without the storage", async () => (await inAdmin(damaged)).kept_problem);
  await until("the end of that night", async () => (await admin("overview?range=24h")).server.backups.last.failed > 0);
  const during = await admin("overview?range=24h");
  assert.ok(during.reports.some(({ what, reason }) => what === "It wasn't backed up" && reason === "the storage answered 403 Forbidden SignatureDoesNotMatch"), JSON.stringify(during.reports));
  await stopConsole();
  storage.mode = "normal";
  await startConsole(false);
  await inState(damaged, "running");
  const later = await admin("overview?range=24h");
  assert.deepEqual([later.faults.damaged, later.faults.damaged_kept, later.faults.damaged_without_backup], [1, 0, 0]);
  assert.ok(later.faults.unkept > 0 && later.faults.unkept_since > damagedAt);
  assert.ok(later.server.backups.last.failed > 0);
  const found = await inAdmin(damaged);
  assert.match(found.kept_problem, /403 Forbidden SignatureDoesNotMatch/);
  // The admin learns which one it was. Its owner isn't told that it is there while that isn't sure.
  assert.equal(found.kept_backup, good);
  assert.equal((await inState(damaged, "running")).kept_backup, null);
  const everything = JSON.stringify([during, later, await admin("databases")]);
  for (const secret of [SECRET, withBackups.BACKUP_KEY, withBackups.BACKUP_ACCESS_KEY_ID]) assert.ok(!everything.includes(secret));

  await stopConsole();
  await startConsole(true);
  await until("a night with the storage", async () => (await inAdmin(damaged)).kept_problem === null);
  assert.equal((await inState(damaged, "running")).kept_backup, good);
});

test("restoring the last good backup brings everything back", async () => {
  assert.deepEqual(await valuesIn(damaged), [2, 3, 4, 5, 6]);
  await stopConsole();
  const kept = backupsOf(damaged).findLast((name) => timeOf(name) === timeOf(lastGood.get(damaged)));
  await byHand("restore", damaged.id, kept);
  // One that doesn't start is of no use in place of a lost one, however new it is.
  rmSync(folderOf(broken), { recursive: true });
  await startConsole(false);
  await inState(damaged, "running");
  await inState(broken, "running");
  assert.deepEqual(await valuesIn(damaged), [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(await valuesIn(broken), [1, 2]);
  assert.equal((await about(broken)).loss.restored_from, timeOf(lastGood.get(broken)));
  await until("a whole database", async () => (await about(damaged)).damage === null);
});

test("a night that was missed is made up for, and what fails is tried again in the same night", async () => {
  await stopConsole();
  // A day of ten minutes, whose night was a moment ago, so that the next one is far away.
  const day = 600_000, hour = Math.floor((Date.now() % day) / (day / 24));
  const others = [damaged, broken, stopped, deleted].map(({ id }) => `'${id}'`);
  sql(`UPDATE databases SET backup_at = now() - interval '1 day', good_backup_at = now() - interval '1 day'; UPDATE databases SET backup_at = now() + interval '1 hour' WHERE id IN (${others})`);
  const startedAt = Date.now(), from = backupsOf(healthy);
  storage.mode = "refusing";
  await startConsole(true, { TEST_DAY_MS: `${day}`, BACKUP_HOUR: `${hour}` });
  const ends = () => log.split("\n").filter((line) => line.includes("the backups of tonight are finished"));
  await until("a first attempt", () => ends().length > 0);
  assert.match(ends()[0], /done=0 failed=1/);
  // Nobody stops a database for a storage that takes nothing.
  assert.equal(log.split("\n").filter((line) => line.includes("a database is running") && line.includes(healthy.id)).length, 1);
  storage.mode = "normal";
  await until("a second attempt", () => ends().length > 1);
  assert.match(ends()[1], /done=1 failed=0/);
  const made = backupsOf(healthy).filter((name) => !from.includes(name));
  assert.equal(made.length, 1, `${made}`);
  assert.ok(timeOf(made[0]) >= startedAt - 1000);

  // After one more start, there is nothing to make up for.
  await stopConsole();
  await startConsole(true, { TEST_DAY_MS: `${day}`, BACKUP_HOUR: `${hour}` });
  await inState(healthy, "running");
  await sleep(4000);
  assert.deepEqual(ends(), []);
});

test("without room for its backup, a database goes on, and its last good one is kept", async () => {
  // One that is lost and waits, whose only backup is none that counts as good.
  const waiting = await databaseOf("waiting", 9);
  await stopConsole();
  await byHand("backup", waiting.id);
  rmSync(folderOf(waiting), { recursive: true });
  const startedAt = Date.now();
  // As much as has to stay free anyway.
  await startConsole(true, { TEST_FREE_BYTES: `${64 * 1024 * 1024}` });
  await inState(healthy, "running");
  // Not always in the first night, which can come before it is due.
  await until("a report about the free space", async () => (await admin("overview?range=24h")).reports.some(({ database, what, reason }) =>
    database === healthy.id && what === "It wasn't backed up" && /isn't enough free space/.test(reason)));
  await until("a night that failed", async () => (await admin("overview?range=24h")).server.backups.last?.failed > 0);
  // The admin sees which one it is and how old its last backup is, also long after the reports are gone.
  assert.deepEqual([(await inAdmin(healthy)).is_backup_old, (await admin("overview?range=24h")).faults.old_backups], [false, 0]);
  // Every night notes the real time again, and a night is short here, so one can come in between.
  await until("an old backup in both lists", async () => {
    sql(`UPDATE backup_night SET waiting_since = now() - interval '9 days'; UPDATE databases SET backup_at = now() - interval '2 days', good_backup_at = now() - interval '2 days' WHERE id = '${healthy.id}'`);
    const old = await inAdmin(healthy), { faults } = await admin("overview?range=24h");
    return old.is_backup_old && Math.abs(Date.now() - 2 * 86_400_000 - old.last_backup) < 60_000
      && faults.old_backups === 1 && faults.oldest_backup === old.last_backup;
  });
  await until("enough nights", () => Date.now() - startedAt > (KEPT_DAYS + 3) * DAY);
  const left = backupsOf(healthy);
  assert.ok(left.length > 0 && left.every((name) => timeOf(name) < startedAt), `${left}`);
  // It never stopped for a backup that there is no room for.
  const starts = log.split("\n").filter((line) => line.includes("a database is running") && line.includes(healthy.id));
  assert.equal(starts.length, 1, starts.join("\n"));
  assert.equal((await inState(waiting, "restoring")).loss, null);
  await stopConsole();
  await startConsole(false);
  await inState(waiting, "running");
  assert.deepEqual(await valuesIn(waiting), [9]);
});
