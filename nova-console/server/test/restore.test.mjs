// Takes the files of databases away, as a deploy without a volume does, and looks at what comes back.
//
//   node --test nova-console/server/test/restore.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, renameSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { accounts, fakeGithub } from "./fake-github.mjs";
import { fakeStorage } from "./fake-storage.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-restore-")), folders = join(data, "databases");
const origin = "http://127.0.0.1:4487", website = "http://localhost:4486";
const SECRET = "test-secret-of-the-storage";
const withBackups = {
  BACKUP_URL: "http://127.0.0.1:4489", BACKUP_BUCKET: "test-backups", BACKUP_ACCESS_KEY_ID: "test-id",
  BACKUP_SECRET_ACCESS_KEY: SECRET, BACKUP_KEY: randomBytes(32).toString("base64"),
};
let github, storage, postgres, server, cookie, log = "";

async function startConsole(settings = withBackups) {
  log = "";
  server = await startServer({
    port: 4487, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4488,
    settings: { ADMIN_GITHUB_IDS: "1", ADMIN_URL: "http://localhost:4485", ...settings }, log: (text) => (log += text.replace(/\x1b\[\d*m/g, "")),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
}
async function stopConsole(signal = "SIGTERM") {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill(signal);
  await once(server, "exit");
}
const program = process.env.CONSOLE_SERVER ?? fileURLToPath(new URL("../target/debug/nova-console", import.meta.url));
// Not `execFileSync`, during which the storage couldn't answer.
const byHandWith = async (settings, ...words) => (await promisify(execFile)(program, words, {
  cwd: data, env: { PATH: process.env.PATH, DATABASE_URL: postgres.url, DATA_DIR: folders, ...withBackups, ...settings },
})).stdout;
const byHand = (...words) => byHandWith({}, ...words);
const sql = (text) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", text], { encoding: "utf8" }).trim();

async function ask(method, path, body) {
  const answer = await fetch(`${origin}/api${path}`, {
    method, headers: { cookie, origin: website, "content-type": "application/json" }, body: body && JSON.stringify(body),
  });
  const text = await answer.text();
  return { status: answer.status, body: text && JSON.parse(text) };
}
async function viaKey(path, key, body) {
  const answer = await fetch(`${origin}/v1/${path}`, {
    method: "POST", headers: { authorization: `Bearer ${key}`, "content-type": "application/json" }, body: JSON.stringify(body),
  });
  return { status: answer.status, body: await answer.json() };
}
const until = async (what, isTrue) => {
  // A build for tests unpacks slowly, and more so on a busy machine.
  for (let tries = 0; tries < 2400; tries++) {
    const found = await isTrue();
    if (found) return found;
    await sleep(50);
  }
  assert.fail(`${what} never happened\n${log}`);
};
/** What the admin site shows. Its own way of signing in is tested in admin.test.mjs. */
async function admin(path) {
  sql("INSERT INTO admin_sessions (token_hash, github_id, login, expires_at) VALUES (sha256('look'), 1, 'ada', now() + interval '1 hour') ON CONFLICT DO NOTHING");
  const answer = await fetch(`${origin}/api/admin/${path}`, { headers: { cookie: "nova_admin_session=look" } });
  assert.equal(answer.status, 200);
  return answer.json();
}
const about = async ({ id }) => (await ask("GET", `/databases/${id}`)).body;
const running = (database) => until("running", async () => (await about(database)).state === "running");
const folderOf = ({ id }) => join(folders, id);
const lose = (...databases) => databases.forEach((database) => rmSync(folderOf(database), { recursive: true }));
const write = (database, value) => viaKey("write", database.key, { metric: "kept", value });
const valuesIn = async (database) => {
  const { status, body } = await viaKey("query", database.key, { metric: "kept", from: "-1h" });
  assert.equal(status, 200, JSON.stringify(body));
  return body.series.flatMap(({ points }) => points.map(([, value]) => value));
};
/** The names of backups only differ by the second. */
const backUp = async (database) => {
  await sleep(1100);
  return (await byHand("backup", database.id)).trim().split(" ").at(-1);
};

/** Everybody has room for a few databases only, so each test takes its own person. */
let people = 100;
async function databaseOf(name, value) {
  github.next = ++people;
  accounts[people] = { ...accounts[1], id: people, login: `person-${people}` };
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
  const there = await fetch(started.headers.get("location"), { redirect: "manual" });
  const back = await fetch(there.headers.get("location").replace(website, origin), {
    redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") },
  });
  cookie = cookieOf(back, "nova_session");
  const { status, body } = await ask("POST", "/databases", { name });
  assert.equal(status, 201);
  // Younger ones are left alone, as they may not have a folder yet.
  sql(`UPDATE databases SET created_at = now() - interval '2 days' WHERE id = '${body.database.id}'`);
  const database = { id: body.database.id, key: body.key, cookie };
  assert.equal((await write(database, value)).status, 200);
  return database;
}

before(async () => {
  github = await fakeGithub(4488);
  storage = await fakeStorage(4489, SECRET, withBackups.BACKUP_BUCKET);
  postgres = startPostgres(data, 5487);
  await startConsole();
});
after(async () => {
  await stopConsole();
  github?.close();
  github?.closeAllConnections();
  storage?.close();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("a lost database comes back from its newest backup, and its owner is told", async () => {
  const shop = await databaseOf("shop", 1), other = await databaseOf("other", 5);
  cookie = shop.cookie;
  await stopConsole();
  const older = await backUp(shop);
  await startConsole();
  await running(shop);
  assert.equal((await write(shop, 2)).status, 200);
  await stopConsole();
  const newest = await backUp(shop);
  await startConsole();
  await running(shop);
  assert.equal((await write(shop, 3)).status, 200);
  await stopConsole();
  lose(shop);
  storage.asked = [];
  storage.pageSize = 1;
  await startConsole();
  await running(shop);
  assert.deepEqual(await valuesIn(shop), [1, 2]);
  const { loss } = await about(shop);
  const time = (stamp) => Date.parse(stamp.slice(0, 20).replace(/T(\d\d)-(\d\d)-/, "T$1:$2:"));
  assert.equal(loss.restored_from, time(newest));
  assert.ok(Date.now() - loss.at < 60_000);
  assert.ok(storage.asked.every((asked) => asked.startsWith("GET ")));
  assert.ok(!storage.asked.some((asked) => asked.includes(older + ".nbk") && !asked.includes("start-after")));
  assert.deepEqual(readdirSync(join(folders, ".backups")), []);
  // Each database starts by itself, so this one may still be at it.
  cookie = other.cookie;
  await running(other);
  cookie = shop.cookie;
  assert.deepEqual(await valuesIn(other), [5]);
  assert.equal((await write(shop, 4)).status, 200);
  assert.equal((await ask("POST", `/databases/${shop.id}/loss-seen`)).status, 204);
  assert.equal((await about(shop)).loss, null);
  // With its files there, nothing is asked, and nobody takes it for an emptied one.
  await stopConsole();
  storage.asked = [];
  storage.pageSize = 1000;
  await startConsole();
  await running(shop);
  assert.deepEqual(await valuesIn(shop), [1, 2, 4]);
  assert.deepEqual(storage.asked, []);
  assert.doesNotMatch(log, new RegExp(`probably emptied.*${shop.id}`));
});

test("a damaged backup is left out for the one before it", async () => {
  const database = await databaseOf("damaged", 1);
  await stopConsole();
  const older = await backUp(database), newest = await backUp(database);
  const name = `backups/${database.id}/${newest}.nbk`, file = Buffer.from(storage.files.get(name));
  file[file.length >> 1] ^= 1;
  storage.files.set(name, file);
  lose(database);
  await startConsole();
  await running(database);
  assert.deepEqual(await valuesIn(database), [1]);
  assert.match(log, new RegExp(`can't be read.*${newest}`));
  assert.match(log, new RegExp(`restored from its backup.*${older}`));
  assert.ok((await about(database)).loss.newer_backup > (await about(database)).loss.restored_from);
});

test("a backup that never arrives as it is listed is waited for, and then the one before it is taken", async () => {
  const databases = [await databaseOf("not-there", 1), await databaseOf("too-short", 2)];
  await stopConsole();
  const older = [], newest = [];
  for (const database of databases) older.push(await backUp(database));
  for (const database of databases) newest.push(await backUp(database));
  const names = databases.map(({ id }, index) => `backups/${id}/${newest[index]}.nbk`);
  storage.lacking.add(names[0]);
  storage.short.add(names[1]);
  lose(...databases);
  const patience = 7000, startedAt = Date.now();
  await startConsole({ ...withBackups, TEST_PATIENCE_MS: `${patience}` });
  for (const database of databases) {
    cookie = database.cookie;
    assert.match(await until("a problem", async () => (await about(database)).problem), /keeps asking for about an hour, and then takes the one before it/);
    assert.ok(!existsSync(folderOf(database)));
  }
  const timeOf = (name) => Date.parse(name.slice(0, 20).replace(/T(\d\d)-(\d\d)-/, "T$1:$2:"));
  for (const [index, database] of databases.entries()) {
    cookie = database.cookie;
    await running(database);
    assert.ok(Date.now() - startedAt >= patience);
    assert.deepEqual(await valuesIn(database), [index + 1]);
    // Its owner and the admin learn which one it was, and that there is a newer one.
    const { restored_from, newer_backup } = (await about(database)).loss;
    assert.deepEqual([restored_from, newer_backup], [older, newest].map((names) => timeOf(names[index])));
    const inAdmin = (await admin("databases")).databases.find(({ id }) => id === database.id);
    assert.deepEqual([inAdmin.restored_from, inAdmin.newer_backup], [restored_from, newer_backup]);
  }
  storage.lacking.clear();
  storage.short.clear();
});

test("a backup that arrives damaged is asked for again before an older one is taken", async () => {
  const database = await databaseOf("spoiled", 1);
  await stopConsole();
  await backUp(database);
  await startConsole();
  await running(database);
  assert.equal((await write(database, 2)).status, 200);
  await stopConsole();
  const newest = await backUp(database);
  lose(database);
  storage.spoiled = 1;
  await startConsole();
  await running(database);
  assert.equal(storage.spoiled, 0);
  assert.deepEqual(await valuesIn(database), [1, 2]);
  assert.match(log, new RegExp(`restored from its backup.*${newest}`));
});

test("only what the storage lists with its size counts as a backup", async (t) => {
  const database = await databaseOf("unconfirmed", 1);
  await stopConsole();
  storage.mode = "forgetful";
  await assert.rejects(backUp(database), /accepted it, but doesn't list it/);
  storage.mode = "normal";
  // Something that says yes to everything isn't a storage.
  const yes = createServer((request, answer) => (request.resume(), request.on("end", () => answer.end("<html>Welcome</html>")))).listen(4483, "127.0.0.1");
  // Also after a failure, since an open port keeps the tests from ending.
  t.after(() => yes.close());
  await once(yes, "listening");
  await assert.rejects(byHandWith({ BACKUP_URL: "http://127.0.0.1:4483" }, "backup", database.id), /isn't a storage that speaks S3/);
  yes.close();
  yes.closeAllConnections();
  assert.equal(sql(`SELECT backup_at IS NULL FROM databases WHERE id = '${database.id}'`), "t");
  await startConsole();
  await running(database);
});

test("nothing is done by hand to a database that is running", async () => {
  const database = await databaseOf("by-hand", 1);
  await stopConsole();
  const backup = await backUp(database);
  await startConsole();
  await running(database);
  const stored = storage.files.size;
  for (const words of [["backup", database.id], ["restore", database.id, backup]])
    await assert.rejects(byHand(...words), /the database is running, so nothing was done\. Stop the console first/);
  assert.equal(storage.files.size, stored);
  assert.equal((await write(database, 2)).status, 200);
  await stopConsole();
  assert.match(await byHand("restore", database.id, backup), /Restored/);
  await startConsole();
  await running(database);
  assert.deepEqual(await valuesIn(database), [1]);

  // One that was interrupted between its last two steps goes on with the backup that was chosen, not with the newest.
  await stopConsole();
  await backUp(database);
  const folder = folderOf(database), before = readdirSync(folders).find((name) => name.startsWith(`${database.id}.before-`));
  assert.ok(before);
  assert.equal((await byHand("restore", database.id, backup)).includes("Restored"), true);
  renameSync(folder, `${folder}.chosen`);
  storage.asked = [];
  await startConsole();
  await running(database);
  assert.deepEqual(await valuesIn(database), [1]);
  assert.match(log, new RegExp(`a restore by hand was interrupted.*${database.id}`));
  assert.deepEqual(storage.asked, []);

  // Deleting a database takes what the restores left next to it. What belongs to none is only told.
  const stranger = "11111111-2222-3333-4444-555555555555";
  mkdirSync(join(folders, `${stranger}.before-2026-12-15T03-00-00Z`));
  // One that can't be deleted doesn't keep the database from being deleted.
  const stuck = join(folders, `${database.id}.before-2026-12-14T03-00-00Z`);
  mkdirSync(join(stuck, "data"), { recursive: true });
  writeFileSync(join(stuck, "data", "RULES"), "");
  chmodSync(join(stuck, "data"), 0);
  assert.equal((await ask("DELETE", `/databases/${database.id}`)).status, 204);
  assert.deepEqual(readdirSync(folders).filter((name) => name.startsWith(database.id)), [basename(stuck)]);
  assert.doesNotMatch(log, /that Postgres doesn't know/);
  await stopConsole();
  await startConsole();
  const told = log.split("\n").find((line) => line.includes("that Postgres doesn't know"));
  assert.ok(told.includes(stranger) && told.includes(basename(stuck)), told);
  chmodSync(join(stuck, "data"), 0o700);
  rmSync(stuck, { recursive: true });
  assert.ok(existsSync(join(folders, `${stranger}.before-2026-12-15T03-00-00Z`)));
  rmSync(join(folders, `${stranger}.before-2026-12-15T03-00-00Z`), { recursive: true });
});

test("a server that is killed in the middle of it starts over", async () => {
  const database = await databaseOf("killed", 1);
  await stopConsole();
  // Enough that unpacking takes a moment. Nova doesn't mind a file that it doesn't know.
  writeFileSync(join(folderOf(database), "filler"), randomBytes(30_000_000));
  await backUp(database);
  const staging = join(folders, ".backups"), half = join(staging, `${database.id}.restore`);
  lose(database);
  storage.mode = "slow";
  await startConsole();
  await until("a half download", () => existsSync(`${half}.nbk`));
  assert.equal((await about(database)).state, "restoring");
  await stopConsole("SIGKILL");
  assert.ok(existsSync(`${half}.nbk`) && !existsSync(folderOf(database)));
  storage.mode = "normal";
  await startConsole();
  await until("a half folder", () => existsSync(half));
  await stopConsole("SIGKILL");
  assert.ok(existsSync(half) && !existsSync(folderOf(database)));
  await startConsole();
  await running(database);
  assert.deepEqual(await valuesIn(database), [1]);
  assert.deepEqual(readdirSync(staging), []);
  assert.ok((await about(database)).loss.restored_from);
});

test("without its storage, a database waits instead of starting empty", async () => {
  const database = await databaseOf("waiting", 1);
  await stopConsole();
  await backUp(database);
  lose(database);
  storage.mode = "down";
  await startConsole();
  const { state, problem } = await until("a problem", async () => {
    const found = await about(database);
    return found.problem && found;
  });
  assert.equal(state, "restoring");
  assert.match(problem, /can't be reached/);
  const refused = await write(database, 2);
  assert.equal(refused.status, 503);
  assert.match(refused.body.error.message, /being restored/);
  assert.equal((await ask("POST", `/databases/${database.id}/start`)).status, 503);
  assert.ok(!existsSync(folderOf(database)));
  storage.mode = "normal";
  await running(database);
  assert.deepEqual(await valuesIn(database), [1]);
});

test("a storage that refuses is told apart, and its owner can start empty", async () => {
  const database = await databaseOf("refused", 1), deleted = await databaseOf("deleted", 1);
  await stopConsole();
  const backup = await backUp(database);
  lose(database, deleted);
  storage.mode = "refusing";
  await startConsole();
  await until("a problem", async () => (await about(deleted)).problem);
  assert.equal((await ask("DELETE", `/databases/${deleted.id}`)).status, 204);
  cookie = database.cookie;
  assert.match((await until("a problem", async () => (await about(database)).problem)), /correct its settings/);
  await until("the reason", () => /the storage refuses the console/.test(log));
  assert.equal((await ask("POST", `/databases/${database.id}/start-empty`)).status, 204);
  await running(database);
  assert.equal((await about(database)).loss.restored_from, null);
  assert.equal((await ask("POST", `/databases/${database.id}/start-empty`)).body.error.code, "NOT_WAITING");
  assert.equal((await write(database, 7)).status, 200);
  storage.mode = "normal";
  await sleep(6000);
  assert.deepEqual(await valuesIn(database), [7]);
  assert.ok(storage.files.has(`backups/${database.id}/${backup}.nbk`));
  assert.ok(!existsSync(folderOf(deleted)));
});

test("a database that had a backup waits for it, whatever the storage says", async (t) => {
  const databases = [await databaseOf("one", 1), await databaseOf("two", 2), await databaseOf("three", 3)];
  await stopConsole();
  for (const database of databases) await backUp(database);
  const problemOf = async (database) => {
    cookie = database.cookie;
    return until("a problem", async () => (await about(database)).problem);
  };
  const comeBack = async () => {
    for (const [index, database] of databases.entries()) {
      cookie = database.cookie;
      await running(database);
      assert.deepEqual(await valuesIn(database), [index + 1]);
      assert.equal(typeof (await about(database)).loss.restored_from, "number");
    }
    await stopConsole();
    lose(...databases);
  };
  lose(...databases);

  // Another storage, which is there and has nothing. The log says it once, and not for each database.
  const other = await fakeStorage(4484, SECRET, withBackups.BACKUP_BUCKET);
  // Also after a failure, since an open port keeps the tests from ending.
  t.after(() => other.close());
  await startConsole({ ...withBackups, BACKUP_URL: "http://127.0.0.1:4484" });
  for (const database of databases) assert.match(await problemOf(database), /has no backup of this database, although there was one/);
  const told = () => log.split("\n").filter((line) => line.includes("databases wait for their backups"));
  await until("the reason", () => told().length > 0);
  // Long enough for another attempt of each.
  await sleep(6000);
  assert.equal(told().length, 1, log);
  assert.match(told()[0], /databases=3 .*BACKUP_URL or BACKUP_BUCKET may name another storage/);
  assert.ok(databases.every((database) => !existsSync(folderOf(database))));
  await stopConsole();
  other.close();

  // Whoever runs the console can put a backup there by hand meanwhile, without stopping it.
  await startConsole({ ...withBackups, BACKUP_URL: "http://127.0.0.1:4483" });
  await problemOf(databases[0]);
  const [name] = [...storage.files.keys()].filter((name) => name.includes(databases[0].id));
  assert.match(await byHand("restore", databases[0].id, name), /Restored/);
  cookie = databases[0].cookie;
  await running(databases[0]);
  assert.deepEqual(await valuesIn(databases[0]), [1]);
  await stopConsole();
  lose(databases[0]);

  // No storage at all.
  await startConsole({});
  assert.match(await problemOf(databases[0]), /no storage for backups at the moment/);
  assert.equal((await ask("GET", `/databases/${databases[0].id}`)).body.state, "restoring");
  await stopConsole();

  // Lists that can't be right. Once they are, the databases come back by themselves.
  for (const mode of ["lacking", "cut", "page"]) {
    storage.mode = mode;
    await startConsole();
    for (const database of databases) assert.match(await problemOf(database), /gives wrong answers at the moment/);
    storage.mode = "normal";
    await comeBack();
  }
  // Whoever doesn't want to wait can still start without the backup.
  await startConsole({});
  await problemOf(databases[2]);
  assert.equal((await ask("POST", `/databases/${databases[2].id}/start-empty`)).status, 204);
  await running(databases[2]);
  assert.deepEqual(await valuesIn(databases[2]), []);
});

test("a newer backup of another key is waited for, and no older one takes its place", async () => {
  const database = await databaseOf("other-key", 1);
  await stopConsole();
  await backUp(database);
  await startConsole();
  await running(database);
  assert.equal((await write(database, 2)).status, 200);
  await stopConsole();
  await sleep(1100);
  const otherKey = { ...withBackups, TEST_BOUND_BACKUPS: "1", BACKUP_KEY: randomBytes(32).toString("base64") };
  const newest = (await byHandWith(otherKey, "backup", database.id)).trim().split(" ").at(-1);
  lose(database);
  await startConsole();
  assert.match(await until("a problem", async () => (await about(database)).problem), /newest backup was made with another key than this console has now/);
  assert.ok(!existsSync(folderOf(database)));
  // The admin site has the reason, but not the key.
  const { reason, state } = (await admin("databases")).databases.find(({ id }) => id === database.id);
  assert.deepEqual([state, reason], ["restoring", `its newest backup ${newest} was made with another BACKUP_KEY. Put that key back, or restore an older backup by hand`]);
  const everything = JSON.stringify([await admin("databases"), await admin("overview?range=24h")]);
  for (const secret of [otherKey.BACKUP_KEY, SECRET, withBackups.BACKUP_KEY, withBackups.BACKUP_ACCESS_KEY_ID]) assert.ok(!everything.includes(secret));
  await stopConsole();
  await startConsole(otherKey);
  await running(database);
  assert.deepEqual(await valuesIn(database), [1, 2]);
});

test("a backup under the name of another database isn't taken for its own", async () => {
  const [mine, other] = [await databaseOf("mine", 1), await databaseOf("theirs", 2)];
  await stopConsole();
  await sleep(1100);
  const bound = async ({ id }) => (await byHandWith({ TEST_BOUND_BACKUPS: "1" }, "backup", id)).trim().split(" ").at(-1);
  const [backup, foreign] = [await bound(mine), await bound(other)];
  const name = `backups/${mine.id}/${backup}.nbk`, right = storage.files.get(name);
  storage.files.set(name, storage.files.get(`backups/${other.id}/${foreign}.nbk`));
  lose(mine);
  await startConsole();
  cookie = mine.cookie;
  assert.match(await until("a problem", async () => (await about(mine)).problem), /None of its backups can be read/);
  assert.ok(!existsSync(folderOf(mine)));
  await stopConsole();
  await assert.rejects(byHand("restore", mine.id, `backups/${other.id}/${foreign}.nbk`), new RegExp(`that is a backup of ${other.id}, and not of ${mine.id}`));
  storage.files.set(name, right);
  await startConsole();
  await running(mine);
  assert.deepEqual(await valuesIn(mine), [1]);
});

test("without any backup it starts empty and says so, and a stopped one stays stopped", async () => {
  const first = await databaseOf("never-backed-up", 1), second = await databaseOf("stopped", 1);
  assert.equal((await ask("POST", `/databases/${second.id}/stop`)).status, 204);
  await stopConsole();
  await backUp(second);
  lose(first, second);
  await startConsole();
  await until("a restored folder", () => existsSync(folderOf(second)));
  await until("the end", async () => (await about(second)).state === "stopped");
  assert.equal((await ask("POST", `/databases/${second.id}/start`)).status, 204);
  assert.deepEqual(await valuesIn(second), [1]);
  // The page Activity says so too, and that nobody did it by hand.
  const activityOf = async (database) => (await ask("GET", `/databases/${database.id}/activity`)).body.entries.map(({ kind, by }) => [kind, by !== null]);
  assert.deepEqual(await until("the start", async () => {
    const entries = await activityOf(second);
    return entries.length === 4 && entries;
  }), [["started", true], ["restored", false], ["stopped", true], ["created", true]]);
  cookie = first.cookie;
  await running(first);
  assert.deepEqual(await valuesIn(first), []);
  assert.deepEqual(await activityOf(first), [["started_empty", false], ["created", true]]);
  assert.equal((await about(first)).loss.restored_from, null);
  assert.match(log, /the storage has no backup of it/);
  const lost = (await admin("databases")).databases, { faults } = await admin("overview?range=24h");
  const [emptied, restored] = [first, second].map((database) => lost.find(({ id }) => id === database.id));
  assert.ok(Date.now() - emptied.lost_at < 60_000 && emptied.restored_from === null);
  assert.ok(Date.now() - restored.lost_at < 60_000 && restored.restored_from !== null);
  assert.ok(faults.emptied >= 1 && faults.restored >= 1);
  await stopConsole();
  lose(first);
  await startConsole({});
  await running(first);
  assert.match(log, /there are no backups, as BACKUP_URL is not set/);
});

test("a backup that doesn't fit leaves nothing behind, and the other databases go on", async () => {
  const large = await databaseOf("large", 1), small = await databaseOf("small", 2), kept = await databaseOf("kept", 3);
  await stopConsole();
  // Zeros need next to no room while they are packed, so the download still fits, and what is in it doesn't.
  writeFileSync(join(folderOf(large), "filler"), Buffer.alloc(8_000_000));
  const backup = await backUp(large);
  assert.ok(storage.files.get(`backups/${large.id}/${backup}.nbk`).length < 1_000_000);
  await backUp(small);
  const room = 64 * 1024 * 1024;
  for (const [free, isFetched] of [[room + 4_000_000, true], [room, false]]) {
    lose(...[large, small].filter((database) => existsSync(folderOf(database))));
    storage.asked = [];
    await startConsole({ ...withBackups, TEST_FREE_BYTES: `${free}` });
    cookie = large.cookie;
    const { state, problem } = await until("a problem", async () => {
      const found = await about(large);
      return found.problem && found;
    });
    assert.equal(state, "restoring");
    assert.match(problem, /enough free space/);
    // The other one may have taken some of it at that moment.
    await until("the reason", () => /it needs \d+ bytes, and the disk has \d+ left/.test(log));
    assert.equal(storage.asked.some((asked) => asked.includes(`${backup}.nbk`)), isFetched);
    // One that is running isn't touched by any of this, and one that fits comes back.
    cookie = kept.cookie;
    await running(kept);
    assert.equal((await write(kept, 4)).status, 200);
    cookie = small.cookie;
    if (isFetched) {
      await running(small);
      assert.deepEqual(await valuesIn(small), [2]);
    } else await until("a problem", async () => (await about(small)).problem);
    await until("an empty folder", () => !readdirSync(join(folders, ".backups")).length);
    assert.ok(!existsSync(folderOf(large)));
    await stopConsole();
  }
  await startConsole();
  cookie = large.cookie;
  await running(large);
  assert.deepEqual(await valuesIn(large), [1]);
});

test("one that an earlier deploy emptied is only told in the log", async () => {
  const database = await databaseOf("earlier", 1);
  await stopConsole();
  await backUp(database);
  storage.asked = [];
  const now = Date.now() / 1000;
  utimesSync(join(folderOf(database), "password"), now, now);
  await startConsole();
  await running(database);
  assert.match(log, new RegExp(`probably emptied.*${database.id}`));
  assert.equal((await about(database)).loss, null);
  assert.deepEqual(storage.asked, []);
});

test("no backup was ever changed or deleted", () => {
  assert.equal(new Set(storage.changed).size, storage.changed.length);
  assert.equal(storage.files.size, storage.changed.length);
});
