// What a question to the assistant counts for, however it ends.
//
//   node --test nova-console/server/test/assistant.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, beforeEach, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fakeClaude } from "./fake-claude.mjs";
import { fakeGithub } from "./fake-github.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-assistant-")), origin = "http://127.0.0.1:4417", website = "http://localhost:4416";
/** Of the plan Free: so many questions, and as many requests to Claude as these can need at most. */
const QUESTIONS = 40, REQUESTS = QUESTIONS * 6;
/** Requests of all people together: three for each question in ASSISTANT_QUESTIONS_PER_DAY. */
const ALL = 100 * 3;
let github, claude, postgres, server, log = "", ada, id;

const sql = (query) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", query], { encoding: "utf8" }).trim();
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

/** Asks and waits for the end. Returns the status, and the code of the error or what is left. */
async function question(kind = "assistant") {
  const asked = await ada("POST", `/databases/${id}/${kind}`, { turns: [{ is_person: true, text: "How many?" }] });
  if (asked.status !== 202) return [asked.status, asked.body.error.code];
  for (;;) {
    const { status, body } = await ada("GET", `/jobs/${asked.body.job}`);
    if (body.state !== "running") return [status, body.error?.code ?? body.result.left];
    await sleep(10);
  }
}

/** The questions and requests that count for ada today. */
const counted = () => (sql("SELECT asked, requests FROM assistant_questions JOIN users ON users.id = user_id WHERE login = 'ada'") || "0|0").split("|").map(Number);
/** Sets them, and what somebody else used. */
const count = (asked, requests, others = 0) =>
  sql(`DELETE FROM assistant_questions;
    INSERT INTO assistant_questions (user_id, asked, requests) SELECT id, ${asked}, ${requests} FROM users WHERE login = 'ada';
    INSERT INTO assistant_questions (user_id, asked, requests) SELECT id, 0, ${others} FROM users WHERE login = 'bola'`);

const says = (body) => (response) => response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(body));
const looksAgain = says({ stop_reason: "tool_use", content: [{ type: "tool_use", id: "a", name: "run_query", input: { command: "INFO" } }] });
const refuses = says({ stop_reason: "refusal", content: [] });
const isTooLong = says({ stop_reason: "max_tokens", content: [] });
const saysNonsense = says({ stop_reason: "end_turn", content: [{ type: "text", text: "Five" }] });
const breaksOff = (response) => {
  response.writeHead(200, { "content-type": "application/json", "content-length": 1000 }).write('{"stop_reason":');
  setTimeout(() => response.destroy(), 20);
};
const fine = { reply: "Five.", command: null, view: "table", next: [] };
const many = (answer, times = 100) => Array.from({ length: times }, () => answer);

before(async () => {
  github = await fakeGithub(4418);
  claude = await fakeClaude(4419);
  postgres = startPostgres(data, 5417);
  server = await startServer({
    port: 4417, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4418,
    settings: { ANTHROPIC_API_KEY: "test-claude", ANTHROPIC_URL: "http://127.0.0.1:4419", ASSISTANT_QUESTIONS_PER_DAY: "100" },
    log: (text) => (log += text),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
  ada = await signIn(1);
  await signIn(2);
  id = (await ada("POST", "/databases", { name: "Shop" })).body.database.id;
});
after(async () => {
  if (server?.exitCode === null) {
    server.kill("SIGTERM");
    await once(server, "exit");
  }
  postgres?.stop();
  github?.close();
  claude?.close();
  rmSync(data, { recursive: true, force: true });
});
beforeEach(() => {
  sql("DELETE FROM assistant_questions");
  [claude.answers, claude.asked] = [[], []];
});

test("a question counts once, and each request to Claude as well", async () => {
  claude.answers = [looksAgain, looksAgain, fine];
  assert.deepEqual(await question(), [200, QUESTIONS - 1]);
  assert.deepEqual(counted(), [1, 3]);
});

test("a question that was too much counts for the person", async () => {
  for (const [answers, code, requests, kind] of [
    [many(looksAgain), [503, "ASSISTANT_UNAVAILABLE"], 6],
    [[refuses], [422, "ASSISTANT_REFUSED"], 1],
    [[looksAgain, isTooLong], [503, "ASSISTANT_UNAVAILABLE"], 2],
    [[refuses], [422, "ASSISTANT_REFUSED"], 1, "design"],
  ]) {
    sql("DELETE FROM assistant_questions");
    [claude.answers, claude.asked] = [answers, []];
    assert.deepEqual(await question(kind), code);
    assert.deepEqual([counted(), claude.asked.length], [[1, requests], requests]);
  }
});

test("a question that failed without the person comes back, and what Claude did still counts", async () => {
  for (const [answers, requests, kind] of [
    [[], 0], // busy
    [[looksAgain], 1], // busy after the first step
    [[breaksOff], 1],
    [[looksAgain, breaksOff], 2],
    [[saysNonsense], 1],
    [[breaksOff], 1, "design"],
  ]) {
    sql("DELETE FROM assistant_questions");
    claude.answers = answers;
    assert.equal((await question(kind))[0], 503);
    assert.deepEqual(counted(), [0, requests]);
  }
});

test("whoever doesn't wait for the answer has asked all the same", async () => {
  let answer;
  claude.answers = [(response) => (answer = response)];
  // Nobody asks for the result.
  assert.equal((await ada("POST", `/databases/${id}/assistant`, { turns: [{ is_person: true, text: "How many?" }] })).status, 202);
  while (!answer) await sleep(10);
  assert.deepEqual(counted(), [1, 1]);
  says({ stop_reason: "end_turn", content: [{ type: "text", text: JSON.stringify(fine) }] })(answer);
  await sleep(200);
  assert.deepEqual(counted(), [1, 1]);
});

test("questions that keep failing end at the limit of the person", async () => {
  count(3, REQUESTS - 2);
  claude.answers = many(breaksOff);
  assert.deepEqual(await question(), [503, "ASSISTANT_UNAVAILABLE"]);
  assert.deepEqual(await question(), [503, "ASSISTANT_UNAVAILABLE"]);
  assert.deepEqual(await question(), [429, "ASSISTANT_LIMIT"]);
  assert.deepEqual([counted(), claude.asked.length], [[3, REQUESTS], 2]);
});

test("many questions at the same time stay within the limit of the person", async () => {
  count(3, REQUESTS - 5);
  claude.answers = many(looksAgain);
  const ended = await Promise.all(many(0, 4).map(() => question()));
  assert.ok(ended.every(([, code]) => code === "ASSISTANT_LIMIT"), JSON.stringify(ended));
  assert.equal(claude.asked.length, 5);
  // They used it up themselves, so those count. One that is asked after that is refused at once, and doesn't.
  const [asked, requests] = counted();
  assert.ok(asked > 3 && asked <= 7, String(asked));
  assert.equal(requests, REQUESTS);

  count(QUESTIONS - 2, 0);
  claude.answers = many(fine);
  const answered = await Promise.all(many(0, 4).map(() => question()));
  assert.deepEqual(answered.map(([status]) => status).sort(), [200, 200, 429, 429]);
});

test("many questions at the same time stay within the limit of all people", async () => {
  count(3, 0, ALL - 5);
  claude.answers = many(looksAgain);
  const ended = await Promise.all(many(0, 4).map(() => question()));
  assert.ok(ended.every(([status, code]) => status === 429 && code === "ASSISTANT_LIMIT"), JSON.stringify(ended));
  assert.equal(claude.asked.length, 5);
  // It wasn't their fault that nothing was left.
  assert.deepEqual(counted(), [3, 5]);
});

test("a request that never reached Claude doesn't count", async () => {
  claude.close();
  assert.deepEqual(await question(), [503, "ASSISTANT_UNAVAILABLE"]);
  assert.deepEqual(counted(), [0, 0]);
});
