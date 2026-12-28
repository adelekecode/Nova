// Checks the record of what people do with their databases in the console.
//
//   node --test nova-console/server/test/activity.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { fakeGithub } from "./fake-github.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-activity-")), origin = "http://127.0.0.1:4494", website = "http://localhost:4493";
let github, postgres, server, cookie, log = "", shop;

const start = async () => (server = await startServer({ port: 4494, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4495, log: (text) => (log += text) }));
const stop = async () => {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill("SIGTERM");
  await once(server, "exit");
};
const sql = (query) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", query], { encoding: "utf8" }).trim();
const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
const ask = async (method, path, body, as = cookie) => {
  const answer = await fetch(`${origin}/api${path}`, { method, headers: { cookie: as, origin: website, "content-type": "application/json" }, body: body && JSON.stringify(body) });
  const text = await answer.text();
  return { status: answer.status, body: text && JSON.parse(text) };
};
const succeed = async (...request) => {
  const { status, body } = await ask(...request);
  assert.ok(status < 300, `${request.slice(0, 2).join(" ")}: ${status} ${JSON.stringify(body)}`);
  return body;
};
const signIn = async (number) => {
  github.next = number;
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const back = await fetch(started.headers.get("location"), { redirect: "manual" });
  const finished = await fetch(back.headers.get("location").replace(website, origin), { redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") } });
  return cookieOf(finished, "nova_session");
};
/** Entries are written a moment after the answer, so this waits until there are enough. */
const entriesOf = async (id, least) => {
  for (let tries = 0; ; tries++) {
    const { entries } = await succeed("GET", `/databases/${id}/activity`);
    if (entries.length >= least || tries === 50) return entries;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
};

before(async () => {
  github = await fakeGithub(4495);
  postgres = startPostgres(data, 5494);
  await start();
  cookie = await signIn(1);
  shop = (await succeed("POST", "/databases", { name: "Shop" })).database;
});

after(async () => {
  await stop();
  github?.close();
  github?.closeAllConnections();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("everything that somebody does is listed, the newest first", async () => {
  const at = `/databases/${shop.id}`, rule = { name: "Too hot", selector: "temperature", function: "avg", window_ms: 60_000, condition: "above", threshold: 5, for_ms: 0, channel_ids: [], is_enabled: true };
  await succeed("PATCH", at, { name: "Shop 2" });
  await succeed("PATCH", at, { name: "Shop 2" }); // The same name again is nothing new.
  const { key } = await succeed("POST", `${at}/keys`, { name: "Sensor", can_read: false, can_write: true });
  const { id: sensor } = (await succeed("GET", `${at}/keys`)).find(({ name }) => name === "Sensor");
  await succeed("DELETE", `${at}/keys/${sensor}`);
  const alert = (await succeed("POST", `${at}/alerts`, rule)).id;
  await succeed("PUT", `${at}/alerts/${alert}`, { ...rule, name: "Much too hot" });
  await succeed("DELETE", `${at}/alerts/${alert}`);
  // A file arrives in several requests.
  const points = (first, count) => ({ series: [{ metric: "temperature", labels: {} }], points: Array.from({ length: count }, (_, i) => [0, Date.now() - (first + i) * 1000, 71.25]) });
  await succeed("POST", `${at}/points`, points(0, 30));
  await succeed("POST", `${at}/points`, points(30, 12));
  await succeed("POST", `${at}/stop`);
  await succeed("POST", `${at}/stop`);
  await succeed("POST", `${at}/start`);

  const entries = await entriesOf(shop.id, 10);
  assert.deepEqual(entries.map(({ kind, name, points }) => [kind, name ?? points]), [
    ["started", null], ["stopped", null], ["imported", 42], ["alert_deleted", "Much too hot"], ["alert_changed", "Much too hot"],
    ["alert_created", "Too hot"], ["key_deleted", "Sensor"], ["key_created", "Sensor"], ["renamed", "Shop 2"], ["created", null],
  ]);
  const { user } = await succeed("GET", "/session");
  assert.ok(entries.every(({ by, at }) => by === user.login && Math.abs(Date.now() - at) < 60_000));

  const stored = sql("SELECT string_agg(activity::text, ' ') FROM activity");
  // The value of the points can't be part of a time, as no second is the 71st, nor of an id, which has no dot.
  const secrets = { "the key": key, "the start of the key": key.slice(0, 11), "an address": "127.0.0.1", "the value of a point": "71.25" };
  for (const [what, secret] of Object.entries(secrets)) assert.ok(!stored.includes(secret), `${what} is stored: ${stored}`);
});

test("nobody sees what others do", async () => {
  const other = await signIn(2);
  assert.equal((await ask("GET", `/databases/${shop.id}/activity`, undefined, other)).status, 404);
  assert.equal((await ask("GET", `/databases/${shop.id}/activity`, undefined, "")).status, 401);
});

test("a long record comes in pages, and old entries go", async () => {
  sql(`INSERT INTO activity (database_id, kind, at) SELECT '${shop.id}', 'started', now() - interval '1 day' FROM generate_series(1, 5100)`);
  sql(`INSERT INTO activity (database_id, kind, name, at) VALUES ('${shop.id}', 'key_created', 'Old', now() - interval '91 days'), ('${shop.id}', 'key_created', 'Less old', now() - interval '89 days')`);
  const first = await succeed("GET", `/databases/${shop.id}/activity`);
  assert.equal(first.entries.length, 50);
  assert.ok(first.has_more);
  const second = await succeed("GET", `/databases/${shop.id}/activity?before=${first.entries.at(-1).id}`);
  assert.equal(second.entries[0].id, first.entries.at(-1).id - 1);

  await stop();
  await start(); // It looks for old entries at the start, and every hour.
  for (let tries = 0; sql("SELECT count(*) FROM activity") !== "5000" && tries < 50; tries++) await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(sql("SELECT count(*) FROM activity"), "5000");
  assert.equal(sql("SELECT string_agg(name, ',') FROM activity WHERE at < now() - interval '2 days'"), "Less old");
  const last = await succeed("GET", `/databases/${shop.id}/activity?before=${sql("SELECT min(id) + 3 FROM activity")}`);
  assert.deepEqual([last.entries.length, last.has_more], [3, false]);
});

test("what cannot be recorded still works", async () => {
  sql("ALTER TABLE activity RENAME TO away");
  await succeed("POST", `/databases/${shop.id}/keys`, { name: "Unrecorded", can_read: true, can_write: false });
  await succeed("PATCH", `/databases/${shop.id}`, { name: "Shop 3" });
  for (let tries = 0; !log.includes("can't be written") && tries < 50; tries++) await new Promise((resolve) => setTimeout(resolve, 100));
  assert.match(log, /an entry of the activity can't be written/);
  sql("ALTER TABLE away RENAME TO activity");
  await succeed("PATCH", `/databases/${shop.id}`, { name: "Shop 4" });
  for (let tries = 0; sql("SELECT count(*) FROM activity WHERE name = 'Shop 4'") !== "1" && tries < 50; tries++) await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(sql("SELECT string_agg(name, ',') FROM activity WHERE name LIKE 'Shop _' AND name > 'Shop 2'"), "Shop 4");
});

test("the record goes with its database, and what is written last isn't lost", async () => {
  const { database } = await succeed("POST", "/databases", { name: "Second" });
  await succeed("PATCH", `/databases/${database.id}`, { name: "Second, renamed" });
  await stop();
  assert.equal(sql("SELECT count(*) FROM activity WHERE name = 'Second, renamed'"), "1");
  await start();
  await succeed("DELETE", `/databases/${database.id}`);
  assert.equal(sql(`SELECT count(*) FROM activity WHERE database_id = '${database.id}'`), "0");
});
