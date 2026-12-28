// Lets alerts fire while whoever should be told can't be reached, is busy, refuses, or never answers.
//
//   node --test nova-console/server/test/telling.test.mjs
//
// It needs a build for tests, in which a file says where names lead, and checks and pauses are short. local.mjs says
// which programs it uses.
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { execFileSync } from "node:child_process";
import { after, afterEach, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fakeGithub } from "./fake-github.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-telling-")), names = join(data, "names");
const origin = "http://127.0.0.1:4421", website = "http://localhost:4420", HOST = "hook.example";
const SECRET_PATH = "a-path-that-nobody-else-knows", SECRET_TEXT = "words of the receiver";
let github, postgres, server, receiver, cookie, shop, log = "";

/** Everything that arrived, and how each path answers: a function of the request, its answer, and how many came before. */
let arrived = [];
const answers = new Map();
const at = (path) => arrived.filter((message) => message.path === path);
const status = (code, headers = {}) => (answer) => answer.writeHead(code, headers).end(SECRET_TEXT);

async function startConsole() {
  log = "";
  server = await startServer({
    port: 4421, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4422,
    settings: { TEST_NAMES: names, TEST_CHECK_MS: "250", TEST_PAUSE_MS: "400" }, log: (text) => (log += text.replace(/\x1b\[\d*m/g, "")),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
}
async function stopConsole(signal = "SIGTERM") {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill(signal);
  await once(server, "exit");
}
const sql = (text) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", text], { encoding: "utf8" }).trim();
async function ask(method, path, body) {
  const answer = await fetch(`${origin}/api${path}`, {
    method, headers: { cookie, origin: website, "content-type": "application/json" }, body: body && JSON.stringify(body),
  });
  const text = await answer.text();
  return { status: answer.status, body: text && JSON.parse(text) };
}
async function write(metric, value, room) {
  const answer = await fetch(`${origin}/v1/write`, {
    method: "POST", headers: { authorization: `Bearer ${shop.key}`, "content-type": "application/json" },
    body: JSON.stringify({ points: [{ metric, value, labels: room && { room } }] }),
  });
  assert.equal(answer.status, 200, await answer.text());
}
const until = async (what, isTrue, seconds = 30) => {
  for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(50)) {
    const found = await isTrue();
    if (found) return found;
  }
  assert.fail(`${what} never happened\n${JSON.stringify(arrived)}\n${log}`);
};
const about = async () => {
  const { status, body } = await ask("GET", `/databases/${shop.id}/alerts`);
  assert.equal(status, 200, log);
  return body;
};
/** What became of telling the entries of an alert, with the newest entry first. */
const told = async (metric) => (await about()).events.filter(({ name }) => name === metric).map(({ is_firing, told }) => [is_firing, ...told.map(({ state }) => state)]);
const isTold = (metric, ...states) => until(`${metric}: ${JSON.stringify(states)}`, async () => JSON.stringify(await told(metric)) === JSON.stringify(states));

async function channelTo(path, answer) {
  answers.set(path, answer);
  const { status, body } = await ask("POST", "/channels", { kind: "webhook", name: `To ${path.slice(0, 20)}`, url: `https://${HOST}/${path}` });
  assert.equal(status, 201, JSON.stringify(body));
  return body.id;
}
/** An alert on a metric of its own, which fires above 10. */
async function alertOf(metric, ...channel_ids) {
  const rule = { name: metric, selector: metric, function: "last", window_ms: 3_600_000, condition: "above", threshold: 10, for_ms: 0, channel_ids, is_enabled: true };
  const { status, body } = await ask("POST", `/databases/${shop.id}/alerts`, rule);
  assert.equal(status, 201, JSON.stringify(body));
  return { id: body.id, rule };
}

before(async () => {
  github = await fakeGithub(4422);
  receiver = createServer(async (request, answer) => {
    const path = request.url.slice(1), chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = Buffer.concat(chunks), count = at(path).length;
    arrived.push({ path, when: Date.now(), signature: request.headers["x-nova-signature"], text: `${body}`, ...JSON.parse(body) });
    answers.get(path)?.(answer, count, request);
  }).listen(4423, "127.0.0.1");
  await once(receiver, "listening");
  writeFileSync(names, `${HOST} 127.0.0.1:4423\n`);
  postgres = startPostgres(data, 5421);
  await startConsole();
  const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const there = await fetch(started.headers.get("location"), { redirect: "manual" });
  const back = await fetch(there.headers.get("location").replace(website, origin), {
    redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") },
  });
  cookie = cookieOf(back, "nova_session");
  const { status, body } = await ask("POST", "/databases", { name: "shop" });
  assert.equal(status, 201);
  shop = { id: body.database.id, key: body.key };
});
after(async () => {
  await stopConsole();
  receiver?.close();
  receiver?.closeAllConnections();
  github?.close();
  github?.closeAllConnections();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});
afterEach(async () => {
  // Everybody has room for a few alerts and channels only.
  writeFileSync(names, `${HOST} 127.0.0.1:4423\n`);
  for (const { id } of (await about()).alerts) await ask("DELETE", `/databases/${shop.id}/alerts/${id}`);
  for (const { id } of (await ask("GET", "/channels")).body) await ask("DELETE", `/channels/${id}`);
  arrived = [];
});

test("a message is tried again until it arrives, and is the same each time", async () => {
  const channel = await channelTo("twice", (answer, count) => (count === 0 ? status(503)(answer) : count === 1 ? answer.destroy() : status(204)(answer)));
  const { secret } = (await ask("GET", "/channels")).body.find(({ id }) => id === channel);
  await alertOf("oven", channel);
  await write("oven", 20);
  await isTold("oven", [true, "waiting"]);
  await until("a reason", async () => /problem of its own \(status 503\)|connection to it broke/.test((await about()).events[0].told[0].reason));
  await isTold("oven", [true, "delivered"]);
  const sent = at("twice");
  assert.equal(sent.length, 3);
  assert.deepEqual([...new Set(sent.map(({ text }) => text))].length, 1);
  assert.deepEqual([sent[0].type, sent[0].more, sent[0].changes], ["alert.fired", 0, [{ series: "oven", value: 20, state: "firing" }]]);
  for (const { signature, text } of sent) {
    const [, seconds, hex] = /^t=(\d+),v1=([0-9a-f]{64})$/.exec(signature);
    assert.equal(createHmac("sha256", secret).update(`${seconds}.${text}`).digest("hex"), hex);
  }
  const [{ told: [{ attempts, reason }] }] = (await about()).events;
  assert.deepEqual([attempts, reason], [3, null]);
  await sleep(1500);
  assert.equal(at("twice").length, 3);
});

test("one that never answers holds up nobody else, and is given up in the end", async () => {
  const dead = await channelTo("dead", () => {}), good = await channelTo("good", status(200));
  await alertOf("cellar", dead, good);
  await alertOf("attic", dead);
  await alertOf("roof", good);
  await write("cellar", 20);
  await write("attic", 20);
  await until("the dead one was asked", () => at("dead").length === 2);
  const from = Date.now();
  // Rules go on being checked, and others are told at once.
  for (const value of [20, 1, 20]) {
    await write("roof", value);
    await until("a change", () => at("good").filter(({ alert }) => alert.name === "roof").at(-1)?.changes[0].value === value);
  }
  assert.ok(Date.now() - from < 6000, `${Date.now() - from} ms`);
  assert.ok(at("good").some(({ alert }) => alert.name === "cellar"));
  const reason = async () => (await about()).events.find(({ name }) => name === "attic").told[0];
  await until("a reason", async () => (await reason()).reason === "it didn't answer within 10 seconds");
  // Five attempts of ten seconds.
  const last = await until("the end", async () => { const now = await reason(); return now.state === "failed" && now; }, 120);
  assert.equal(last.attempts, 5);
  assert.equal(at("dead").filter(({ alert }) => alert.name === "attic").length, 5);
});

test("a refusal is final, and says why without anybody's secrets", async () => {
  const gone = await channelTo(SECRET_PATH, status(410)), elsewhere = await channelTo("moved", status(307, { location: "/inside" }));
  await alertOf("barn", gone, elsewhere);
  await write("barn", 20);
  await isTold("barn", [true, "failed", "failed"]);
  await sleep(3000);
  assert.deepEqual([at(SECRET_PATH).length, at("moved").length, at("inside").length], [1, 1, 0]);
  const { events } = await about();
  assert.deepEqual(events[0].told.map(({ reason }) => reason).sort(), [
    "it points to another address, which isn't followed (status 307)",
    "there is nothing at this address any more (status 410)",
  ]);
  for (const secret of [HOST, SECRET_TEXT]) assert.ok(!JSON.stringify(events).includes(secret));
  for (const secret of [SECRET_PATH, SECRET_TEXT]) assert.ok(!log.includes(secret), log);
});

test("no old alarm arrives after the news that it is over", async () => {
  let isBusy = true;
  const channel = await channelTo("late", (answer) => status(isBusy ? 503 : 200)(answer));
  await alertOf("rooms", channel);
  await write("rooms", 20, "kitchen");
  await until("a first attempt", () => at("late").length > 0);
  await write("rooms", 30, "hall");
  await until("both", () => at("late").at(-1).changes.length === 2);
  await write("rooms", 1, "kitchen");
  await until("the end of one", () => at("late").at(-1).changes.some(({ state }) => state === "resolved"));
  isBusy = false;
  const before = at("late").length;
  await isTold("rooms", [false, "delivered"], [true, "delivered"], [true, "replaced"]);
  const { type, changes, id } = at("late").at(-1);
  assert.equal(type, "alert.fired");
  // The hall wasn't told yet, so it isn't lost with the message that it was in.
  assert.deepEqual(changes, [{ series: 'rooms{room="hall"}', value: 30, state: "firing" }, { series: 'rooms{room="kitchen"}', value: 1, state: "resolved" }]);
  await sleep(4000);
  assert.ok(at("late").slice(before).every((message) => message.id === id));
  assert.equal(at("late").filter((message, index) => index >= before).length, 1);
});

test("what was on its way when something newer came isn't told twice, and comes first", async () => {
  let release;
  const channel = await channelTo("slow", (answer, count) => (count === 0 ? (release = () => status(200)(answer)) : status(200)(answer)));
  await alertOf("press", channel);
  await write("press", 20);
  await until("the first", () => release);
  await write("press", 1);
  await until("the end", async () => (await told("press")).length === 2);
  await sleep(1000);
  assert.equal(at("slow").length, 1);
  release();
  await isTold("press", [false, "delivered"], [true, "delivered"]);
  assert.deepEqual(at("slow").map(({ changes }) => changes.map(({ state }) => state)), [["firing"], ["resolved"]]);
});

test("a restart neither loses a message nor sends it twice", async () => {
  let isBusy = true;
  const waiting = await channelTo("waits", (answer) => status(isBusy ? 502 : 200)(answer));
  // It has the message, and says so only after a moment.
  const slow = await channelTo("answers", (answer) => setTimeout(() => status(200)(answer), 1500));
  await alertOf("engine", waiting, slow);
  await write("engine", 20);
  await until("both", () => at("waits").length > 0 && at("answers").length > 0);
  await stopConsole();
  isBusy = false;
  const before = at("waits").length;
  await startConsole();
  await isTold("engine", [true, "delivered", "delivered"]);
  await sleep(1000);
  assert.deepEqual([at("waits").length, at("answers").length], [before + 1, 1]);
  assert.equal(new Set(at("waits").map(({ id }) => id)).size, 1);
});

test("a console that is killed in the middle of a message sends it again, with the same id", async () => {
  const channel = await channelTo("cut", (answer, count) => count > 0 && status(200)(answer));
  await alertOf("pump", channel);
  await write("pump", 20);
  await until("the first", () => at("cut").length > 0);
  await stopConsole("SIGKILL");
  await startConsole();
  await until("the second", () => at("cut").length > 1, 90);
  await isTold("pump", [true, "delivered"]);
  assert.equal(at("cut")[0].text, at("cut")[1].text);
});

test("a name that leads into a private network by then isn't asked again", async () => {
  const channel = await channelTo("inward", (answer) => {
    writeFileSync(names, `${HOST} 10.0.0.1:4423\n`);
    status(503)(answer);
  });
  await alertOf("gate", channel);
  await write("gate", 20);
  await isTold("gate", [true, "failed"]);
  const [{ told: [{ attempts, reason }] }] = (await about()).events;
  assert.deepEqual([attempts, reason, at("inward").length], [2, "it isn't on the public internet", 1]);
});

test("a receiver that asks for a pause gets it from all alerts", async () => {
  const channel = await channelTo("paused", (answer, count) => status(count === 0 ? 429 : 200, count === 0 ? { "retry-after": "4" } : {})(answer));
  await alertOf("left", channel);
  await alertOf("right", channel);
  await write("left", 20);
  await until("the first", () => at("paused").length === 1);
  await sleep(300);
  await write("right", 20);
  await isTold("left", [true, "delivered"]);
  await isTold("right", [true, "delivered"]);
  const [first, second] = at("paused");
  assert.equal(at("paused").length, 3);
  assert.ok(second.when - first.when >= 3900, `${second.when - first.when} ms`);
});

test("a message says only the beginning of a very long rule", async () => {
  const channel = await channelTo("long", status(200));
  const conditions = Array.from({ length: 5000 }, (_, number) => `room!="number ${number}"`).join();
  const rule = { name: "hatch", selector: `hatch{${conditions}}`, function: "last", window_ms: 3_600_000, condition: "above", threshold: 10, for_ms: 0, channel_ids: [channel], is_enabled: true };
  const { status: code, body } = await ask("POST", `/databases/${shop.id}/alerts`, rule);
  assert.equal(code, 201, JSON.stringify(body).slice(0, 300));
  await write("hatch", 20, "kitchen");
  await isTold("hatch", [true, "delivered"]);
  const [{ alert, changes }] = at("long");
  assert.ok(alert.condition.startsWith('the newest value of hatch{room!="number 0",'), alert.condition.slice(0, 100));
  assert.equal(alert.condition.length, 4096 + "...".length);
  assert.deepEqual(changes, [{ series: 'hatch{room="kitchen"}', value: 20, state: "firing" }]);
  assert.equal(sql(`SELECT max(octet_length(sentence)) FROM alert_messages WHERE name = 'hatch'`), "4099");
});

test("an alert that is switched off and a channel that is deleted are done with", async () => {
  const one = await channelTo("off", status(503)), other = await channelTo("deleted", status(503));
  const { id, rule } = await alertOf("lamp", one);
  await alertOf("door", other);
  await write("lamp", 20);
  await write("door", 20);
  await until("both", () => at("off").length > 0 && at("deleted").length > 0);
  assert.equal((await ask("PUT", `/databases/${shop.id}/alerts/${id}`, { ...rule, is_enabled: false })).status, 204);
  assert.equal((await ask("DELETE", `/channels/${other}`)).status, 204);
  await isTold("lamp", [true, "failed"]);
  await isTold("door", [true, "failed"]);
  await sleep(500);
  const count = arrived.length;
  await sleep(4000);
  assert.equal(arrived.length, count);
  const reasons = (await about()).events.filter(({ name }) => ["lamp", "door"].includes(name)).map(({ name, told: [{ reason }] }) => [name, reason]).sort();
  assert.deepEqual(reasons, [["door", "the channel was deleted"], ["lamp", "the alert was changed"]]);
});
