// How large answers can be, and what happens while many wait to be sent.
//
//   node --test nova-console/server/test/answers.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fakeGithub } from "./fake-github.mjs";
import { startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-answers-")), origin = "http://127.0.0.1:4427", website = "http://localhost:4426";
/** Of each series here. The first has a long name, and the second as many points as an answer can have. */
const LONG = 8_000, MANY = 100_000;
/** Twice on each row of a table. All rows are then about 50 MB, more than a system keeps for a connection by itself. */
const ROOM = "r".repeat(225);
let github, postgres, server, log = "", ada, id, key;

const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];

async function signIn(number) {
  github.next = number;
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const back = await fetch(started.headers.get("location"), { redirect: "manual" });
  const finished = await fetch(back.headers.get("location").replace(website, origin), { redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") } });
  const headers = { cookie: cookieOf(finished, "nova_session"), origin: website, "content-type": "application/json" };
  return async (method, path, body) => {
    const answer = await fetch(`${origin}/api${path}`, { method, headers, body: body && JSON.stringify(body) });
    const text = await answer.text();
    return { status: answer.status, body: text ? JSON.parse(text) : {} };
  };
}

async function query(question) {
  const headers = { authorization: `Bearer ${key}`, "content-type": "application/json" };
  const answer = await fetch(`${origin}/v1/query`, { method: "POST", headers, body: JSON.stringify(question) });
  return { status: answer.status, body: await answer.json() };
}
const all = () => query({ metric: "many", from: "-10d" });
const isWhole = ({ status, body }) => status === 200 && body.series[0].points.length === MANY;

/** Asks for all points as a table, and takes nothing of the answer once it begins. */
async function askAndWait() {
  const socket = connect(4427, "127.0.0.1").pause().on("error", () => {});
  socket.isClosed = new Promise((resolve) => socket.on("close", resolve));
  const body = JSON.stringify({ metric: "many", from: "-10d", format: "table" });
  socket.write(`POST /v1/query HTTP/1.1\r\nhost: a\r\nconnection: close\r\nauthorization: Bearer ${key}\r\ncontent-type: application/json\r\ncontent-length: ${body.length}\r\n\r\n${body}`);
  await once(socket, "readable");
  socket.start = String(socket.read());
  return socket;
}

/** Asks like this until there is no more room, and returns those that have the beginning of an answer. */
async function fillTheRoom() {
  const waiting = [];
  for (;;) {
    const socket = await askAndWait();
    if (socket.start.startsWith("HTTP/1.1 503")) break;
    assert.match(socket.start, /^HTTP\/1\.1 200/);
    waiting.push(socket);
    assert.ok(waiting.length < 10, "there is always more room");
  }
  assert.ok(waiting.length > 0);
  return waiting;
}

before(async () => {
  github = await fakeGithub(4428);
  postgres = startPostgres(data, 5427);
  server = await startServer({
    port: 4427, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4428,
    // Room for one answer that arrives and a few that wait.
    settings: { ANSWERS_MEMORY_BYTES: String(16 * 1024 * 1024) },
    log: (text) => (log += text),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
  ada = await signIn(1);
  const created = (await ada("POST", "/databases", { name: "Shop" })).body;
  [id, key] = [created.database.id, created.key];
  const now = Date.now();
  const write = async (metric, labels, count, first = 0) => {
    const points = Array.from({ length: count }, (_, index) => [0, now - 1000 * (first + index + 1), index]);
    assert.deepEqual(await ada("POST", `/databases/${id}/points`, { series: [{ metric, labels }], points }), { status: 200, body: { written: count } });
  };
  await write("long", { room: "r".repeat(11_000) }, LONG);
  for (let first = 0; first < MANY; first += 20_000) await write("many", { room: ROOM }, 20_000, first);
});
after(async () => {
  if (server?.exitCode === null) {
    server.kill("SIGTERM");
    await once(server, "exit");
  }
  postgres?.stop();
  github?.close();
  rmSync(data, { recursive: true, force: true });
});

test("a table that repeats long labels has a limit in bytes", async () => {
  const table = await query({ metric: "long", from: "-1d", format: "table" });
  assert.deepEqual([table.status, table.body.error?.code], [422, "RESULT_LIMIT"]);
  // The same points without the repetition, and fewer rows with it.
  const series = await query({ metric: "long", from: "-1d" });
  assert.deepEqual([series.status, series.body.series[0].points.length], [200, LONG]);
  const rows = await query({ metric: "long", from: "-1d", format: "table", show: "last", count: 2000 });
  assert.deepEqual([rows.status, rows.body.length], [200, 2000]);
  assert.deepEqual(rows.body.map(({ time, value }) => [time, value]), series.body.series[0].points.slice(-2000));
  assert.ok(rows.body.every(({ room }) => room.length === 11_000));
});

test("answers that nobody takes don't use up the memory", async () => {
  assert.ok(isWhole(await all()));
  const waiting = await fillTheRoom();
  const refused = await all();
  assert.deepEqual([refused.status, refused.body.error?.code], [503, "BUSY"]);
  // Small ones go on.
  const small = await query({ metric: "many", from: "-10d", show: "count" });
  assert.deepEqual([small.status, small.body.series[0].points[0][1]], [200, MANY]);

  // Those that left make room at once.
  for (const socket of waiting) socket.destroy();
  await sleep(200);
  assert.ok(isWhole(await all()));
});

test("whoever takes nothing for a long time is cut off, and sees that something is missing", async () => {
  const waiting = await fillTheRoom();
  await sleep(31_000);
  assert.ok(isWhole(await all()));
  for (const socket of waiting) {
    let text = socket.start;
    socket.on("data", (part) => (text += part)).resume();
    await socket.isClosed;
    assert.ok(!text.endsWith("\r\n0\r\n\r\n"));
  }
});

test("many large questions at the same time are answered or refused, and none in part", async () => {
  const answers = await Promise.all(Array.from({ length: 12 }, all));
  const codes = answers.map((answer) => (isWhole(answer) ? "whole" : answer.body.error?.code));
  assert.ok(codes.includes("whole"), JSON.stringify(codes));
  assert.ok(codes.every((code) => code === "whole" || code === "BUSY"), JSON.stringify(codes));
  assert.ok(isWhole(await all()));
});
