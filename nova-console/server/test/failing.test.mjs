// Damages databases until they don't start, and looks at what their owner, programs, and the log are told.
//
//   node --test nova-console/server/test/failing.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { once } from "node:events";
import { chmodSync, existsSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, afterEach, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { crc32 } from "node:zlib";
import { fakeGithub } from "./fake-github.mjs";
import { startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-failing-")), folders = join(data, "databases");
const origin = "http://127.0.0.1:4467", website = "http://localhost:4466";
let github, postgres, server, cookie, healthy, log = "";

/** In place of Nova, a program that starts it. While there is a file `fault`, it lets that go wrong. */
const nova = process.env.NOVA_SERVER ?? fileURLToPath(new URL("../../../target/release/nova-server", import.meta.url));
const program = join(data, "nova-server"), fault = join(data, "fault"), holder = join(data, "holder.mjs");
writeFileSync(program, `#!/bin/sh
case "$1 $(/bin/cat "${fault}" 2>/dev/null)" in
  "--help "*) ;;
  *" broken") echo "Error: it is broken" >&2; exit 1 ;;
  *" port taken once") /bin/rm "${fault}"; exec "${process.execPath}" "${holder}" "$@" ;;
esac
exec "${nova}" "$@"
`);
chmodSync(program, 0o700);
// Has the port while Nova starts, as another program would that came first.
writeFileSync(holder, `import { spawnSync } from "node:child_process";
import { createServer } from "node:net";
const words = process.argv.slice(2), [host, port] = words[words.indexOf("--listen") + 1].split(":");
createServer().listen(Number(port), host, () => process.exit(spawnSync(${JSON.stringify(nova)}, words, { stdio: "inherit" }).status));
`);

async function startConsole(settings = {}) {
  log = "";
  server = await startServer({
    port: 4467, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4468, settings: { NOVA_SERVER: program, ...settings }, log: (text) => (log += text.replace(/\x1b\[\d*m/g, "")),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
}
async function stopConsole() {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill("SIGTERM");
  await once(server, "exit");
}
async function ask(method, path, body) {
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
const until = async (what, isTrue) => {
  for (let tries = 0; tries < 600; tries++) {
    const found = await isTrue();
    if (found) return found;
    await sleep(50);
  }
  assert.fail(`${what} never happened\n${log}`);
};
const about = async ({ id }) => (await ask("GET", `/databases/${id}`)).body;
const inState = (database, state) => until(state, async () => {
  const found = await about(database);
  return found.state === state && found;
});
const fileOf = ({ id }, ...names) => join(folders, id, ...names);
const write = (database, value) => viaKey("write", database, { metric: "kept", value });
const valuesIn = async (database) => {
  const { status, body } = await viaKey("query", database, { metric: "kept", from: "-1h" });
  assert.equal(status, 200, JSON.stringify(body));
  return body.series.flatMap(({ points }) => points.map(([, value]) => value));
};
async function databaseOf(name, ...values) {
  const { status, body } = await ask("POST", "/databases", { name });
  assert.equal(status, 201);
  const database = { id: body.database.id, key: body.key };
  for (const value of values) {
    assert.equal((await write(database, value)).status, 200);
    await sleep(5);
  }
  return database;
}
/** Puts something in place of the limits of a database and of their second copy, which Nova doesn't start without. */
const putRules = (database, bytes) => {
  for (const name of ["RULES", "RULES.2"]) bytes ? writeFileSync(fileOf(database, "data", name), bytes) : rmSync(fileOf(database, "data", name));
};
const failuresOf = ({ id }) => log.split("\n").filter((line) => /WARN|ERROR/.test(line) && line.includes(id));

/** What everybody is told, whatever is wrong. Nobody but the log hears of files. */
async function isExplained(database, reason, sentence) {
  const { problem, failed_since } = await inState(database, "failed");
  assert.match(problem, sentence);
  assert.ok(Math.abs(Date.now() - failed_since) < 60_000);
  const answers = [await write(database, 9), await viaKey("query", database, { metric: "kept", from: "-1h" })];
  for (const { status, body } of answers) {
    assert.equal(status, 503);
    assert.equal(body.error.code, "DATABASE_UNAVAILABLE");
    assert.match(body.error.message, /isn't running at the moment.*send it again later/);
  }
  const told = JSON.stringify([problem, answers]);
  for (const secret of [data, "RULES", "nova.wal", "version", "exit"]) assert.ok(!told.includes(secret), told);
  const lines = failuresOf(database);
  assert.equal(lines.length, 1, lines.join("\n"));
  assert.match(lines[0], /a database didn't start/);
  assert.match(lines[0], reason);
  // One broken database is no reason to turn the whole server down.
  assert.equal(await (await fetch(`${origin}/health`)).text(), "ok");
  await inState(healthy, "running");
  assert.equal((await write(healthy, 1)).status, 200);
}

before(async () => {
  github = await fakeGithub(4468);
  postgres = startPostgres(data, 5467);
  await startConsole();
  const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const there = await fetch(started.headers.get("location"), { redirect: "manual" });
  const back = await fetch(there.headers.get("location").replace(website, origin), {
    redirect: "manual", headers: { cookie: cookieOf(started, "nova_signing_in") },
  });
  cookie = cookieOf(back, "nova_session");
  healthy = await databaseOf("healthy", 1);
});
after(async () => {
  await stopConsole();
  github?.close();
  github?.closeAllConnections();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});
afterEach(async () => {
  // Everybody has room for a few databases only.
  for (const { id, name } of (await ask("GET", "/databases")).body) if (name !== "healthy") await ask("DELETE", `/databases/${id}`);
});

test("one with a file of a newer version says since when, is tried again, and runs once that file is gone", async () => {
  const database = await databaseOf("newer", 1, 2);
  await stopConsole();
  const header = Buffer.alloc(64);
  header.write("NVRL");
  header.writeUInt32LE(99, 4);
  header.writeUInt32LE(crc32(header.subarray(0, 8)), 8);
  putRules(database, header);
  await startConsole();
  await isExplained(database, /RULES.*unsupported format version 99/, /doesn't start.*Nothing of it was deleted.*keeps trying/);
  const { failed_since } = await about(database);
  // Trying by hand says the same, and neither that nor the next tries fill the log or begin a new failure.
  const byHand = await ask("POST", `/databases/${database.id}/start`);
  assert.equal(byHand.status, 503);
  assert.match(byHand.body.error.message, /didn't start.*Nothing of it was deleted/);
  await sleep(6000);
  assert.equal((await about(database)).state, "failed");
  assert.equal((await about(database)).failed_since, failed_since);
  assert.equal(failuresOf(database).length, 1);
  putRules(database);
  const { problem, failed_since: none } = await inState(database, "running");
  assert.deepEqual([problem, none], [null, null]);
  assert.deepEqual(await valuesIn(database), [1, 2]);
  assert.match(log, new RegExp(`a database that had failed runs again.*${database.id}`));
});

test("one with a damaged log runs without the damaged point, and the log of the console says so once", async () => {
  const database = await databaseOf("damaged", 1, 2, 3, 4, 5, 6);
  await stopConsole();
  const file = fileOf(database, "data", "nova.wal"), whole = readFileSync(file), damaged = Buffer.from(whole);
  // The value of the first point. What comes before the name is a beginning of 4096 bytes and the head of a record.
  damaged[whole.indexOf("kept", 4096) + 14] ^= 0xff;
  writeFileSync(file, damaged);
  await startConsole();
  await inState(database, "running");
  assert.deepEqual(await valuesIn(database), [2, 3, 4, 5, 6]);
  const told = failuresOf(database);
  assert.equal(told.length, 1, told.join("\n"));
  assert.match(told[0], /ERROR.*a database reports an error.*a log is damaged/);
});

test("one with damaged limits isn't changed, and stopping it ends the tries", async () => {
  const database = await databaseOf("limits", 1, 2);
  await stopConsole();
  const damaged = Buffer.from("NVRL, but not what comes after it");
  putRules(database, damaged);
  await startConsole();
  await isExplained(database, /RULES is damaged/, /doesn't start.*Nothing of it was deleted/);
  assert.deepEqual(readFileSync(fileOf(database, "data", "RULES")), damaged);
  assert.equal((await ask("POST", `/databases/${database.id}/stop`)).status, 204);
  putRules(database);
  await sleep(6000);
  const { state, failed_since } = await about(database);
  assert.deepEqual([state, failed_since], ["stopped", null]);
  assert.match((await write(database, 7)).body.error.message, /Start it in the console/);
  assert.equal((await ask("POST", `/databases/${database.id}/start`)).status, 204);
  assert.deepEqual(await valuesIn(database), [1, 2]);
});

test("a new one gets another port if a program takes its own first", async () => {
  writeFileSync(fault, "port taken once");
  const { status, body } = await ask("POST", "/databases", { name: "port" });
  assert.ok(!existsSync(fault));
  assert.equal(status, 201, `${JSON.stringify(body)}\n${log}`);
  assert.equal(body.database.state, "running", log);
  assert.match(log, new RegExp(`a database gets another port.*${body.database.id}.*another program uses`));
  assert.deepEqual(failuresOf(body.database), []);
  assert.equal((await write(body, 1)).status, 200);
});

test("a new one that doesn't start is there with its key, and runs once it can", async () => {
  writeFileSync(fault, "broken");
  const { status, body } = await ask("POST", "/databases", { name: "new", with_sample: true });
  assert.equal(status, 201, `${JSON.stringify(body)}\n${log}`);
  const database = { id: body.database.id, key: body.key };
  assert.deepEqual([body.database.name, body.database.state], ["new", "failed"]);
  await isExplained(database, /it is broken/, /doesn't start.*keeps trying/);
  rmSync(fault);
  await inState(database, "running");
  assert.equal((await write(database, 1)).status, 200);
  assert.deepEqual(await valuesIn(database), [1]);
  // The sample data that was asked for comes too.
  await until("sample data", async () => (await viaKey("query", database, { metric: "visitors", show: "last" })).body.series?.length === 1);
});

test("one whose folder goes while the server runs is never started empty", async () => {
  const database = await databaseOf("gone", 1);
  assert.equal((await ask("POST", `/databases/${database.id}/stop`)).status, 204);
  const away = join(data, "away");
  renameSync(fileOf(database), away);
  assert.equal((await ask("POST", `/databases/${database.id}/start`)).status, 503);
  await isExplained(database, /its folder is missing/, /can't find the data.*didn't delete it/);
  assert.ok(!existsSync(fileOf(database)));
  renameSync(away, fileOf(database));
  await inState(database, "running");
  assert.deepEqual(await valuesIn(database), [1]);
});

test("one that keeps ending by itself is started again, and in the end its owner is told", async () => {
  const database = await databaseOf("ending", 1);
  const kill = async () => {
    const before = readFileSync(fileOf(database, "pid"), "utf8");
    process.kill(Number(before), "SIGKILL");
    await until("a restart", () => readFileSync(fileOf(database, "pid"), "utf8") !== before);
  };
  await kill();
  await inState(database, "running");
  assert.deepEqual(await valuesIn(database), [1]);
  for (let times = 1; times < 5; times++) {
    await kill();
    await inState(database, "running");
  }
  process.kill(Number(readFileSync(fileOf(database, "pid"), "utf8")), "SIGKILL");
  const { problem, failed_since } = await inState(database, "failed");
  assert.match(problem, /keeps stopping by itself.*Nothing of it was deleted/);
  assert.ok(Date.now() - failed_since > 5000);
  assert.equal(failuresOf(database).length, 1);
  await inState(database, "running");
  assert.deepEqual(await valuesIn(database), [1]);
});
