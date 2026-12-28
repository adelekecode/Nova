// Asks every address of the console as somebody else, without signing in, and from another website.
//
//   node --test nova-console/server/test/access.test.mjs
//
// The addresses come from ../src/main.rs, so a new one is tried as well. local.mjs says which programs this uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash, createHmac, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { request } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fakeClaude } from "./fake-claude.mjs";
import { fakeGithub } from "./fake-github.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-access-")), origin = "http://127.0.0.1:4487", website = "http://localhost:4486";
const SECRET = "whsec_test";
let github, claude, postgres, server, log = "", ada, bola;

/** Every address of a router in main.rs, with its methods. */
function routesOf(router) {
  const source = readFileSync(new URL("../src/main.rs", import.meta.url), "utf8");
  const [, part] = source.split(`let ${router} = Router::new()`);
  const routes = part.slice(0, part.indexOf(".fallback(")).split(".route(").slice(1);
  return routes.flatMap((text) => {
    const [, path] = /^\s*"([^"]+)"/.exec(text);
    const methods = [...text.matchAll(/\b(get|post|put|patch|delete)\(/g)].map(([, method]) => method.toUpperCase());
    assert.ok(methods.length, `${path} has no method that this test knows`);
    return methods.map((method) => [method, path]);
  });
}

const sql = (query) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", query], { encoding: "utf8" }).trim();
const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
const codeOf = ({ status, body }) => [status, body.error?.code];

async function ask(cookie, method, path, body, from = website) {
  // fetch can't ask for a WebSocket.
  if (path.endsWith("/live")) {
    const upgrade = { connection: "upgrade", upgrade: "websocket", "sec-websocket-version": "13", "sec-websocket-key": "AAAAAAAAAAAAAAAAAAAAAA==" };
    const asked = request(`${origin}/api${path}`, { headers: { ...upgrade, origin: from, ...(cookie && { cookie }) } }).end();
    const status = await new Promise((resolve, reject) => {
      asked.on("response", (answer) => (answer.resume(), resolve(answer.statusCode)));
      asked.on("upgrade", (answer, socket) => (socket.destroy(), resolve(answer.statusCode)));
      asked.on("error", reject);
    });
    return { status, body: {} };
  }
  const headers = { origin: from, "content-type": "application/json", ...(cookie && { cookie }) };
  const answer = await fetch(`${origin}/api${path}`, { method, headers, body: body && JSON.stringify(body) });
  const text = await answer.text();
  return { status: answer.status, body: text ? JSON.parse(text) : {} };
}

async function signIn(number) {
  github.next = number;
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const back = await fetch(started.headers.get("location"), { redirect: "manual" });
  const finished = await fetch(back.headers.get("location").replace(website, origin), { redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") } });
  const cookie = cookieOf(finished, "nova_session");
  return Object.assign((...asked) => ask(cookie, ...asked), { cookie });
}

const program = async (path, key, body) => {
  const headers = { "content-type": "application/json", ...(key && { authorization: `Bearer ${key}` }) };
  const answer = await fetch(`${origin}/v1/${path}`, { method: "POST", headers, body: JSON.stringify(body) });
  return { status: answer.status, body: await answer.json() };
};

const chart = { title: "All", command: "QUERY waiting -1h now", view: "chart", is_wide: false };
const rule = { name: "Many", selector: "waiting", function: "last", window_ms: 3_600_000, condition: "above", threshold: 1 };
const turns = [{ is_person: true, text: "How many?" }];
/** What each change needs, so that it is only refused because of who asks. */
const BODIES = {
  "POST /databases": { name: "Mine" },
  "PATCH /databases/{id}": { name: "Mine" },
  "POST /databases/{id}/query": { metric: "waiting" },
  "POST /databases/{id}/command": { command: "INFO" },
  "POST /databases/{id}/assistant": { turns },
  "POST /databases/{id}/design": { turns },
  "POST /databases/{id}/points": { series: [{ metric: "waiting", labels: {} }], points: [[0, Date.now(), 9]] },
  "POST /databases/{id}/saved": { name: "Mine", command: "TOP METRICS" },
  "POST /databases/{id}/dashboards": { name: "Mine", charts: [chart] },
  "PUT /databases/{id}/dashboards/{dashboard}": { name: "Mine", charts: [chart] },
  "POST /databases/{id}/alerts": rule,
  "POST /databases/{id}/alerts/preview": rule,
  "PUT /databases/{id}/alerts/{alert}": rule,
  "POST /databases/{id}/keys": { name: "Mine", can_read: true, can_write: true },
  "POST /channels": { kind: "webhook", name: "Mine", url: "https://nobody.invalid/x" },
  "POST /account/deletion": { login: "bola" },
  "POST /billing/checkout": { cycle: "monthly" },
};

/** Creates one of everything, and returns the ids by the names that main.rs has for them. */
async function fill(person, name) {
  const { body: { database: { id }, key } } = await person("POST", "/databases", { name });
  assert.equal((await program("write", key, { metric: "waiting", labels: { door: name }, value: 5 })).status, 200);
  assert.equal((await person("POST", `/databases/${id}/saved`, { name: "All", command: "TOP METRICS" })).status, 204);
  const [saved] = (await person("GET", `/databases/${id}/saved`)).body;
  const dashboard = (await person("POST", `/databases/${id}/dashboards`, { name: "All", charts: [chart] })).body.id;
  const channel = (await person("POST", "/channels", { kind: "webhook", name: "Own", url: "https://nobody.invalid/own" })).body.id;
  const alert = (await person("POST", `/databases/${id}/alerts`, { ...rule, channel_ids: [channel] })).body.id;
  const [{ id: keyId }] = (await person("GET", `/databases/${id}/keys`)).body;
  claude.answers = [{ reply: "Five.", command: null, view: "table", next: [] }];
  const { job } = (await person("POST", `/databases/${id}/assistant`, { turns })).body;
  const ids = { id, query: saved.id, dashboard, channel, alert, key: keyId, job, metric: "waiting" };
  assert.ok(Object.values(ids).every(Boolean), JSON.stringify(ids));
  return Object.assign(person, { ids, secret: key });
}
const addressOf = (path, ids) =>
  path.replace(/\{(\w+)\}/g, (_, name) => ids[name] ?? assert.fail(`this test has no {${name}} for ${path}`)) + (path.endsWith("/overview") ? "?range=1h" : "");

/** Everything that somebody has, to see whether it changed. */
const everything = async (person) => {
  const path = `/databases/${person.ids.id}`;
  const found = await Promise.all(["/databases", `${path}/saved`, `${path}/dashboards`, `${path}/keys`, "/channels"].map((one) => person("GET", one)));
  const { alerts } = (await person("GET", `${path}/alerts`)).body;
  const [databases, ...others] = found.map(({ body }) => body);
  return [databases.map(({ id, name, state, stats }) => [id, name, state, stats?.points]), others.map((list) => list.map(({ last_used_at, ...one }) => one)), alerts.map(({ id, rule }) => [id, rule])];
};

before(async () => {
  github = await fakeGithub(4488);
  claude = await fakeClaude(4489);
  postgres = startPostgres(data, 5487);
  const settings = {
    ANTHROPIC_API_KEY: "test-claude", ANTHROPIC_URL: "http://127.0.0.1:4489", ADMIN_GITHUB_IDS: "1", ADMIN_URL: "http://localhost:4485",
    // Nothing listens there. Only what Bachs tells the console is tried here.
    BACHS_API_KEY: "test-bachs", BACHS_API_URL: "http://127.0.0.1:9", BACHS_WEBHOOK_SECRET: SECRET, BACHS_PRO_MONTHLY: "prod_monthly",
  };
  server = await startServer({ port: 4487, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4488, settings, log: (text) => (log += text) })
    .catch((error) => assert.fail(`${error.message}\n${log}`));
  ada = await fill(await signIn(1), "Ada's");
  bola = await fill(await signIn(2), "Bola's");
});

after(async () => {
  if (server && server.exitCode === null && !server.signalCode) {
    server.kill("SIGTERM");
    await once(server, "exit");
  }
  for (const stand of [github, claude]) (stand?.close(), stand?.closeAllConnections?.());
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("nobody reaches anything of others, at any address", async () => {
  const earlier = await everything(ada), routes = routesOf("console");
  let tried = 0;
  for (const [method, path] of routes) {
    const names = [...path.matchAll(/\{(\w+)\}/g)].map(([, name]) => name), body = BODIES[`${method} ${path}`];
    if (!names.length) continue;
    const others = [ada.ids];
    // Something of others isn't there in one's own database either.
    if (names.length > 1 && names[1] !== "metric") others.push({ ...ada.ids, id: bola.ids.id });
    for (const ids of others) {
      const answer = await bola(method, addressOf(path, ids), body);
      assert.equal(answer.status, 404, `${method} ${path}: ${answer.status} ${JSON.stringify(answer.body)}`);
      tried++;
    }
    // Otherwise, an address that nobody can use would count as a safe one. What deletes something is tried elsewhere.
    if (method === "GET") {
      const own = await ada(method, addressOf(path, ada.ids));
      assert.ok([101, 200].includes(own.status), `${method} ${path} for its owner: ${own.status} ${JSON.stringify(own.body)}`);
    }
  }
  assert.ok(tried > 35, `only ${tried} were tried`);
  assert.deepEqual(await everything(ada), earlier);
  // Channels of others can't be told anything, and lists only have what is one's own.
  const refused = await bola("POST", `/databases/${bola.ids.id}/alerts`, { ...rule, channel_ids: [ada.ids.channel] });
  assert.deepEqual(codeOf(refused), [400, "INVALID_REQUEST"]);
  for (const path of ["/databases", "/databases/glance", "/channels"]) {
    const { body } = await bola("GET", path);
    assert.deepEqual(body.map(({ id }) => id), [path === "/channels" ? bola.ids.channel : bola.ids.id], path);
  }
});

test("nobody gets anywhere without signing in, or from another website", async () => {
  const earlier = await everything(ada);
  for (const [method, path] of routesOf("console")) {
    const address = addressOf(path, ada.ids), body = BODIES[`${method} ${path}`];
    const stranger = await ask(undefined, method, address, body);
    if (path === "/session") {
      if (method === "GET") assert.equal(stranger.body.user, null);
    } else assert.equal(stranger.status, 401, `${method} ${path}`);
    // A WebSocket opens from any website, so it is checked as well.
    if (method === "GET" && !path.endsWith("/live")) continue;
    assert.equal((await ask(ada.cookie, method, address, body, "https://evil.example")).status, 403, `${method} ${path}`);
  }
  for (const [method, path] of routesOf("admin")) {
    for (const cookie of [undefined, bola.cookie, ada.cookie, ada.cookie.replace("nova_session", "nova_admin_session")]) {
      const answer = await ask(cookie, method, `/admin${addressOf(path, {})}`);
      if (path === "/session") assert.ok(method === "DELETE" ? answer.status === 403 : answer.body.admin === null);
      else assert.equal(answer.status, 401, `${method} /admin${path}`);
    }
  }
  for (const [, path] of routesOf("public")) {
    for (const key of [undefined, "nova_wrong", ada.cookie.split("=")[1]]) assert.deepEqual(codeOf(await program(path.slice(1), key, {})), [401, "INVALID_KEY"]);
  }
  assert.deepEqual(await everything(ada), earlier);
});

test("only Bachs changes who pays, and each event counts once and in its order", async () => {
  const user = sql("SELECT id FROM users WHERE login = 'bola'");
  const tell = async (id, status, minute, { secret = SECRET, seconds = Math.floor(Date.now() / 1000), ...headers } = {}) => {
    const event = { id, type: "customer.subscription.updated", created_at: `2026-12-01T00:0${minute}:00Z`, data: { metadata: { user_id: user }, subscription_id: "sub_1", customer: { customer_id: "cus_1" }, product_id: "prod_monthly", status } };
    const body = JSON.stringify(event), signature = createHmac("sha256", secret).update(`${seconds}.${body}`).digest("hex");
    const answer = await fetch(`${origin}/billing/webhook`, { method: "POST", headers: { "x-bachs-signature-v2": `t=${seconds},v1=${signature}`, ...headers }, body });
    return [answer.status, (await bola("GET", "/session")).body.plan];
  };
  assert.deepEqual(await tell("evt_1", "active", 1, { secret: "whsec_other" }), [400, "free"]);
  assert.deepEqual(await tell("evt_1", "active", 1, { seconds: Math.floor(Date.now() / 1000) - 600 }), [400, "free"]);
  assert.deepEqual(await tell("evt_1", "active", 1, { "x-bachs-signature-v2": "" }), [400, "free"]);
  assert.deepEqual(await tell("evt_1", "active", 1), [200, "pro"]);
  assert.deepEqual(await tell("evt_3", "canceled", 3), [200, "free"]);
  // The first again, and one from before the end that only arrives now.
  assert.deepEqual(await tell("evt_1", "active", 1), [200, "free"]);
  assert.deepEqual(await tell("evt_2", "active", 2), [200, "free"]);
  assert.equal((await ada("GET", "/session")).body.plan, "free");
});

test("what somebody can fill has an end", async () => {
  // Whoever watches only listens.
  const socket = new WebSocket(`${origin.replace("http", "ws")}/api/databases/${ada.ids.id}/live`, { headers: { cookie: ada.cookie, origin: website } });
  const closed = new Promise((resolve) => socket.addEventListener("close", () => resolve("closed")));
  await new Promise((resolve) => socket.addEventListener("open", resolve));
  socket.send("a".repeat(1024));
  assert.equal(await Promise.race([closed, sleep(300, "open")]), "open");
  socket.send("a".repeat(1025));
  assert.equal(await Promise.race([closed, sleep(5000, "open")]), "closed");

  // Also if all of them are asked for at once. Each takes a moment, so that they do overlap.
  sql("CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN PERFORM pg_sleep(0.1); RETURN NEW; END'; CREATE TRIGGER wait BEFORE INSERT ON channels FOR EACH ROW EXECUTE FUNCTION wait()");
  const made = await Promise.all(Array.from({ length: 30 }, () => ada("POST", "/channels", BODIES["POST /channels"])));
  sql("DROP TRIGGER wait ON channels; DROP FUNCTION wait");
  assert.equal(made.filter(({ status }) => status === 201).length, 9);
  assert.equal((await ada("GET", "/channels")).body.length, 10);
});

test("whoever signs out watches nothing any more", async () => {
  const other = await signIn(1);
  const watch = async ({ cookie }) => {
    const socket = new WebSocket(`${origin.replace("http", "ws")}/api/databases/${ada.ids.id}/live`, { headers: { cookie, origin: website } });
    const closed = new Promise((resolve) => socket.addEventListener("close", () => resolve("closed")));
    await new Promise((resolve) => socket.addEventListener("open", resolve));
    return { socket, closed };
  };
  const [left, stays] = [await watch(other), await watch(ada)];
  assert.equal(await Promise.race([left.closed, sleep(600, "open")]), "open");
  assert.equal((await other("DELETE", "/session")).status, 204);
  assert.equal(await Promise.race([left.closed, sleep(3000, "open")]), "closed");
  assert.equal(await Promise.race([stays.closed, sleep(600, "open")]), "open");
  stays.socket.close();
});

test("a channel can't be tested again and again", async () => {
  const path = `/channels/${ada.ids.channel}/test`;
  // Nobody has this address, so the first one fails as well.
  assert.deepEqual(codeOf(await ada("POST", path)), [400, "INVALID_REQUEST"]);
  assert.deepEqual(codeOf(await ada("POST", path)), [429, "TOO_MANY_REQUESTS"]);
  assert.deepEqual(codeOf(await bola("POST", `/channels/${bola.ids.channel}/test`)), [400, "INVALID_REQUEST"]);
});

test("the oldest entries of a full alert history make room, and alerts go on", async () => {
  const LENGTH = 10_000, MANY = 2000, FEWER = 1500, path = `/databases/${ada.ids.id}/alerts`;
  const add = (alert, count) => sql(`INSERT INTO alert_events (alert_id, series, is_firing, at) SELECT '${alert}', rpad(n::text, ${LENGTH}, '-'), true, now() - n * interval '1 minute' FROM generate_series(1, ${count}) AS n`);
  add(ada.ids.alert, MANY);
  // Whom each of them was told to goes with it.
  sql(`INSERT INTO alert_messages (alert_id, channel_id, channel_name, name, sentence, condition, first_event, last_event, state, at)
    SELECT alert_id, gen_random_uuid(), 'Own', 'Full', 'it is full', 'above', id, id, 'delivered', at FROM alert_events WHERE alert_id = '${ada.ids.alert}'`);
  // This is less than the limit, so all of it stays.
  add(bola.ids.alert, FEWER);
  const numbers = (alert) => sql(`SELECT split_part(series, '-', 1)::int FROM alert_events WHERE alert_id = '${alert}' AND length(series) = ${LENGTH} ORDER BY 1`).split("\n").map(Number);
  assert.equal((await ada("GET", path)).body.events_from, null);
  const { id } = (await ada("POST", path, { ...rule, name: "Another" })).body;
  // Every rule is checked once a minute.
  let left = numbers(ada.ids.alert);
  for (let tries = 0; tries < 160 && left.length === MANY; tries++) {
    await sleep(500);
    left = numbers(ada.ids.alert);
  }
  await sleep(500);
  left = numbers(ada.ids.alert);
  const bytes = left.length * LENGTH;
  assert.ok(bytes > 14 * 2 ** 20 && bytes < 16 * 2 ** 20, `${left.length} are left\n${log}`);
  // The newest stay, without a hole.
  assert.deepEqual(left, Array.from(left, (_, index) => index + 1));
  assert.equal(numbers(bola.ids.alert).length, FEWER);
  const orphans = "NOT EXISTS (SELECT 1 FROM alert_events WHERE alert_events.id = last_event)";
  assert.equal(sql(`SELECT count(*), count(*) FILTER (WHERE ${orphans}) FROM alert_messages WHERE name = 'Full'`), `${left.length}|0`);
  const { alerts, events, events_from } = (await ada("GET", path)).body;
  assert.ok(events.some(({ alert, is_firing }) => alert === id && is_firing));
  assert.equal(alerts.find((alert) => alert.id === id).states[0].is_firing, true);
  assert.ok(Math.abs(Date.now() - (left.length + 1) * 60_000 - events_from) < 200_000, String(new Date(events_from)));
  assert.equal((await bola("GET", `/databases/${bola.ids.id}/alerts`)).body.events_from, null);
});

test("while somebody guesses keys, a real one is never called unknown", async () => {
  // As if another copy of the console had just made it, so this one has to ask Postgres.
  const fresh = `nova_${randomUUID()}`, hash = createHash("sha256").update(fresh).digest("hex");
  sql(`INSERT INTO api_keys (database_id, name, key_hash, hint, can_read, can_write) VALUES ('${ada.ids.id}', 'New', '\\x${hash}', 'nova_', true, true)`);
  const guesses = await Promise.all(Array.from({ length: 90 }, () => program("query", `nova_${randomUUID()}`, {})));
  const codes = new Set(guesses.map(({ body }) => body.error.code));
  assert.deepEqual([...codes].sort(), ["INVALID_KEY", "TRY_AGAIN"]);
  // Those that are known don't wait for anything.
  assert.equal((await program("query", ada.secret, { command: "PING" })).status, 200);
  assert.equal((await ada("GET", "/databases")).status, 200);
  const answers = [];
  for (let tries = 0; tries < 40 && answers.at(-1)?.status !== 200; tries++) (answers.push(await program("query", fresh, { command: "PING" })), await sleep(50));
  assert.equal(answers.at(-1).status, 200);
  assert.ok(answers.every(({ status, body }) => status === 200 || body.error.code === "TRY_AGAIN"), JSON.stringify(answers));
});
