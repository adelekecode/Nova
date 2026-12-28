// Checks what the console says about the points that are removed when Pro ends.
//
//   node --test nova-console/server/test/ending.test.mjs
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

const data = mkdtempSync(join(tmpdir(), "nova-ending-")), origin = "http://127.0.0.1:4491", website = "http://localhost:4490";
const DAY = 86_400_000;
let github, postgres, server, cookie, log = "";

const start = async () => (server = await startServer({ port: 4491, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4492, log: (text) => (log += text) }));
const stop = async () => {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill("SIGTERM");
  await once(server, "exit");
};
const sql = (query) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", query], { encoding: "utf8" }).trim();
const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
const ask = async (method, path, body) => {
  const answer = await fetch(`${origin}/api${path}`, { method, headers: { cookie, origin: website, "content-type": "application/json" }, body: body && JSON.stringify(body) });
  const text = await answer.text();
  return { status: answer.status, body: text && JSON.parse(text) };
};
const running = async (id) => {
  for (let tries = 0; tries < 100; tries++) {
    if ((await ask("GET", `/databases/${id}`)).body.state === "running") return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.fail(`It doesn't start.\n${log}`);
};

before(async () => {
  github = await fakeGithub(4492);
  postgres = startPostgres(data, 5491);
  await start();
  github.next = 1;
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const back = await fetch(started.headers.get("location"), { redirect: "manual" });
  const finished = await fetch(back.headers.get("location").replace(website, origin), { redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") } });
  cookie = cookieOf(finished, "nova_session");
});

after(async () => {
  await stop();
  github?.close();
  github?.closeAllConnections();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("the points that go with Pro are counted before it ends", async () => {
  assert.deepEqual((await ask("GET", "/billing/ending")).body, { ending: null });
  const made = [];
  for (const name of ["Shop", "Empty", "Asleep"]) made.push((await ask("POST", "/databases", { name })).body);
  const [shop, empty, asleep] = made.map(({ database }) => database);

  // Pro starts, as after a webhook of Bachs, and ends in ten days.
  await stop();
  sql("INSERT INTO billing_subscriptions (user_id, customer_id, subscription_id, product_id, status, current_period_end, changed_at) SELECT id, 'c', 's', 'p', 'active', now() + interval '10 days', now() FROM users");
  await start();
  for (const { id } of [shop, empty, asleep]) await running(id);
  await ask("POST", `/databases/${asleep.id}/stop`);

  const now = Date.now();
  const point = (metric, room, days) => ({ metric, labels: { room }, time: now - days * DAY, value: 1 });
  // Pro ends in 10 days, and Free keeps 30. So what is older than 20 days now goes then.
  const points = [
    point("temperature", "a", 300), point("temperature", "a", 21), point("temperature", "a", 19), point("temperature", "b", 25), point("temperature", "c", 1),
    point("nova:odd.name", "a", 40), point("visitors", "a", 0),
  ];
  const written = await fetch(`${origin}/v1/write`, { method: "POST", headers: { authorization: `Bearer ${made[0].key}`, "content-type": "application/json" }, body: JSON.stringify({ points }) });
  assert.equal(written.status, 200, await written.text());

  const { status, body: { ending } } = await ask("GET", "/billing/ending");
  assert.equal(status, 200);
  assert.ok(Math.abs(ending.at - (now + 10 * DAY)) < 60_000);
  assert.equal(ending.at - ending.before, 30 * DAY);
  assert.deepEqual(ending.databases.map(({ name, lost }) => [name, lost]), [
    ["Shop", { state: "counted", series: 3, points: 4, is_complete: true }],
    ["Empty", { state: "counted", series: 0, points: 0, is_complete: true }],
    ["Asleep", { state: "stopped" }],
  ]);
  // Counting changes nothing.
  assert.equal((await ask("GET", `/databases/${shop.id}`)).body.stats.points, points.length);
});

test("what was announced is what goes", async () => {
  const old = (await ask("GET", "/databases")).body.find(({ name }) => name === "Shop");
  sql("UPDATE billing_subscriptions SET current_period_end = now() - interval '1 minute'");
  const { ending } = (await ask("GET", "/billing/ending")).body;
  assert.equal(ending.at, null);
  const { points } = ending.databases[0].lost;
  assert.equal(points, 2, "those of 300 and 40 days ago");

  await stop();
  sql("UPDATE billing_subscriptions SET status = 'canceled'");
  await start();
  await running(old.id);
  const command = `QUERY temperature 0 now COUNT COMBINED`;
  const left = (await ask("POST", `/databases/${old.id}/command`, { command })).body.series[0].points[0][1];
  assert.equal(left, 4);
  assert.deepEqual((await ask("GET", "/billing/ending")).body, { ending: null });
});
