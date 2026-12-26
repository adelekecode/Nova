import { deepStrictEqual, ok, rejects, strictEqual, throws } from "node:assert";
import { test } from "node:test";
import { readBackup, readBackupStatus, readHello, readList, readQuery, readRetention, readRollups, splitWords } from "../src/answers.ts";
import { readSeries } from "../src/names.ts";
import { type Duration, exists, MissingFeature, Nova, NotConnected, not, ServerError, UnexpectedAnswer } from "../src/index.ts";
import { FakeServer } from "./fake.ts";
import { NASTY } from "./nasty.ts";

const MIN = "-8640000000000000", MAX = "8640000000000000";

function start(answer: FakeServer["answer"] = () => "SERIES 0") {
  const server = new FakeServer();
  server.answer = answer;
  return { server, nova: new Nova() };
}

test("a query is the line of nova-cli", () => {
  const { nova } = start();
  const cpu = nova.query("cpu");
  for (const [query, line] of [
    [cpu, `QUERY cpu ${MIN} ${MAX}`],
    [cpu.between(1, new Date(2)), "QUERY cpu 1 2"],
    [cpu.between(1, 2).newest(1), "QUERY cpu 1 2 LAST 1"],
    [cpu.between(1, 2).oldest(5), "QUERY cpu 1 2 FIRST 5"],
    [cpu.average().between(1, 2), "QUERY cpu 1 2 AVG"],
    [cpu.sum().every("1m").between(1, 2), "QUERY cpu 1 2 SUM EVERY 60000"],
    [cpu.between(1, 2).every("1h").min().by("host"), "QUERY cpu 1 2 MIN EVERY 3600000 BY host"],
    [cpu.between(1, 2).max().by("host", "region"), "QUERY cpu 1 2 MAX BY host,region"],
    [cpu.between(1, 2).count().combined(), "QUERY cpu 1 2 COUNT COMBINED"],
    [nova.query("cpu", { host: not(exists) }).between(1, 2).rate(), "QUERY cpu{!host} 1 2 RATE"],
  ] as const) {
    strictEqual(String(query), line);
  }
});

test("last() means the time before the question", async () => {
  const { server, nova } = start();
  const query = nova.query("cpu").last("1h");
  for (let time = 0; time < 2; time++) {
    const before = Date.now();
    await query;
    const [, , from, to] = server.commands.at(-1)!;
    ok(Number(to) >= before && Number(to) <= Date.now());
    strictEqual(Number(to) - Number(from), 3_600_000);
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
});

test("a query is only sent when it is awaited, and each is of its own", async () => {
  const { server, nova } = start();
  const all = nova.query("cpu").between(1, 2);
  const newest = all.newest(1);
  strictEqual(server.connections, 0);
  await newest;
  await all;
  deepStrictEqual(server.commands, [["QUERY", "cpu", "1", "2", "LAST", "1"], ["QUERY", "cpu", "1", "2"]]);
});

test("mistakes in a query are reported before anything is sent", async () => {
  const { server, nova } = start();
  const cpu = nova.query("cpu");
  for (const wrong of [
    () => cpu.max().min(), () => cpu.newest(1).max(), () => cpu.last("1h").between(1, 2), () => cpu.max().every("1h").every("2h"),
    () => cpu.max().by("a").combined(), () => cpu.between(2, 1), () => cpu.newest(0), () => cpu.newest(1.5), () => cpu.every("1h MAX"),
    () => cpu.max().by(""), () => cpu.max().by("a", ""), () => (cpu.max().by as unknown as () => void)(), () => String(cpu.every("1h")),
    () => String(cpu.newest(1).by("host")),
  ]) {
    throws(wrong, RangeError, String(wrong));
  }
  await rejects(async () => await cpu.combined(), /needs to know what to compute/);
  throws(() => cpu.max().every(null as unknown as Duration), TypeError);
  strictEqual(server.connections, 0);
});

test("text from somebody else can't change a query", async () => {
  const { server, nova } = start();
  for (const text of NASTY) {
    await nova.query("cpu", { user: text }).between(1, 2).max();
    const command = server.commands.at(-1)!;
    deepStrictEqual([command.length, command.at(-1)], [5, "MAX"]);
    // Nova would split the line into the same words.
    deepStrictEqual(splitWords(command.join(" ")), command);
    deepStrictEqual(readSeries(command[1]!)?.labels, { user: text });
    await nova.query("cpu").between(1, 2).max().by("host", text);
    const grouped = server.commands.at(-1)!;
    deepStrictEqual([grouped.length, grouped[5]], [7, "BY"]);
    deepStrictEqual(splitWords(grouped.join(" ")), grouped);
    server.answer = () => "LIST 0 END";
    await nova.values(text);
    deepStrictEqual(splitWords(server.commands.at(-1)!.join(" "))!.length, 3);
    server.answer = () => "SERIES 0";
  }
});

test("points() is for one series", async () => {
  const { server, nova } = start(() => "SERIES 1 cpu 2 1 2.5 2 3");
  deepStrictEqual(await nova.query("cpu").points(), [{ timestamp: 1, value: 2.5 }, { timestamp: 2, value: 3 }]);
  server.answer = () => "SERIES 0";
  deepStrictEqual(await nova.query("cpu").points(), []);
  server.answer = () => 'SERIES 2 cpu{a="1"} 0 cpu{a="2"} 0';
  await rejects(nova.query("cpu").points(), /2 series were found/);
});

test("lines go to the server as they are", async () => {
  const { server, nova } = start(() => "SERIES 0");
  await nova.queryLine('QUERY cpu{a="b c", d!="}"}  1 2 MEDIAN EVERY 5');
  deepStrictEqual(server.commands.at(-1), ["QUERY", 'cpu{a="b c", d!="}"}', "1", "2", "MEDIAN", "EVERY", "5"]);
  await nova.queryLine('QUERY cpu 1 2 MAX BY host,"http route",v.1');
  deepStrictEqual(server.commands.at(-1), ["QUERY", "cpu", "1", "2", "MAX", "BY", 'host,"http route",v.1']);
  server.answer = () => "OK";
  strictEqual(await nova.command(" retention set cpu 30d "), "OK");
  deepStrictEqual(server.commands.at(-1), ["retention", "set", "cpu", "30d"]);
  const sent = server.commands.length;
  for (const line of ["", " ", "auth x", "QUIT", "PING\nPING", "LIST SERIES cpu{a", 'LIST VALUES "a']) await rejects(nova.command(line), RangeError, line);
  await rejects(nova.queryLine("PING"), RangeError);
  strictEqual(server.commands.length, sent);
});

test("rollups and backups are commands of their own", async () => {
  const { server, nova } = start(() => "OK");
  await nova.setRollup('cpu{a="b c"}', "1m", { functions: ["MAX", "COUNT"], keep: "1y", name: "cpu:1m" });
  deepStrictEqual(server.commands.at(-1), ["ROLLUP", "SET", 'cpu{a="b c"}', "EVERY", "1m", "OF", "MAX,COUNT", "KEEP", "1y", "AS", "cpu:1m"]);
  await nova.setRollup("cpu", "1h");
  deepStrictEqual(server.commands.at(-1), ["ROLLUP", "SET", "cpu", "EVERY", "1h"]);
  await nova.removeRollup("cpu:1h");
  deepStrictEqual(server.commands.at(-1), ["ROLLUP", "REMOVE", "cpu:1h"]);
  server.answer = () => "ROLLUPS 1 cpu:1m cpu 1m MAX 1y 60000 - 2";
  deepStrictEqual(await nova.rollups(), [
    { name: "cpu:1m", selector: "cpu", width: "1m", functions: ["MAX"], limit: "1y", complete: 60000, waitingSegments: 2 },
  ]);
  server.answer = () => "BACKUP nightly 10 2048 0 0";
  deepStrictEqual(await nova.backup("nightly"), { name: "nightly", points: 10, bytes: 2048, damagedBlocks: 0, unusableSegments: 0 });
  deepStrictEqual(server.commands.at(-1), ["BACKUP", "START", "nightly"]);
  server.answer = () => "BACKUPS running=none";
  deepStrictEqual(await nova.backupStatus(), { running: "none" });
  server.answer = () => "PONG";
  await rejects(nova.setRollup("cpu", "1m"), UnexpectedAnswer);
  await rejects(nova.setRollup("cpu\n", "1m"), RangeError);
});

test("lists are read to their end", async () => {
  const answers = ['LIST 2 MORE a "b c"', "LIST 1 MORE d", "LIST 0 END"];
  const { server, nova } = start(() => answers.shift()!);
  deepStrictEqual(await nova.values("sensor id", "limit"), ["a", "b c", "d"]);
  const first = ["LIST", "VALUES", '"sensor id"', "limit{}"];
  deepStrictEqual(server.commands, [first, [...first, "AFTER", '"b c"'], [...first, "AFTER", "d"]]);
  answers.push('LIST 1 END cpu{a="b c"}');
  deepStrictEqual(await nova.series("cpu", { a: "b c" }), [{ metric: "cpu", labels: { a: "b c" } }]);
});

test("reading is tried again after a lost connection, and commands that may write are not", async () => {
  const { server, nova } = start();
  let failures = 2;
  server.answer = () => (failures-- > 0 ? new NotConnected("lost") : "SERIES 0");
  deepStrictEqual(await nova.query("cpu"), []);
  failures = 1;
  await rejects(nova.command("RETENTION SET cpu 1d"), NotConnected);
  strictEqual(failures, 0);
  // As long as it wasn't sent, trying again is right.
  server.isAway = true;
  setTimeout(() => (server.isAway = false), 200);
  server.answer = () => "OK";
  strictEqual(await (nova.close(), new Nova()).command("RETENTION SET cpu 1d"), "OK");
});

test("a long query holds nobody up", async () => {
  const { server, nova } = start(() => "SERIES 0");
  server.hold();
  const query = nova.query("cpu").then(() => "query");
  const write = nova.write("cpu", 1).then(() => "write");
  await new Promise((resolve) => setTimeout(resolve, 20));
  strictEqual(server.connections, 2);
  server.letGo();
  await Promise.all([query, write]);
  // Others wait for their turn.
  server.hold();
  const many = Array.from({ length: 10 }, () => nova.query("cpu"));
  const all = Promise.all(many);
  await new Promise((resolve) => setTimeout(resolve, 20));
  strictEqual(server.connections, 5);
  server.letGo();
  strictEqual((await all).length, 10);
  strictEqual(server.connections, 5);
});

test("an error of the server has its code", async () => {
  const { nova } = start(() => new ServerError("SCAN_LIMIT", "too many"));
  await rejects(async () => await nova.query("cpu"), { name: "ServerError", code: "SCAN_LIMIT", message: "too many" });
  strictEqual(await nova.query("cpu").catch((error: Error) => error.message), "too many");
});

test("a command that a replica refuses isn't sent again, and its connection is closed", async () => {
  const { server, nova } = start(() => new ServerError("READ_ONLY", "this server is a replica; write to 10.0.0.5:7422"));
  await rejects(nova.command("RETENTION SET cpu 1d"), { name: "ServerError", code: "READ_ONLY" });
  deepStrictEqual([server.commands.length, server.connections], [1, 1]);
  server.answer = () => "SERIES 0";
  deepStrictEqual(await nova.query("cpu"), []);
  // The next command needs a new connection, which may reach the primary.
  strictEqual(server.connections, 2);
  await nova.close();
});

test("a refused password is not tried again and again", async () => {
  const { server, nova } = start();
  server.login = new ServerError("WRONGPASS", "wrong");
  for (let time = 0; time < 3; time++) await rejects(async () => await nova.query("cpu"), { code: "WRONGPASS" });
  strictEqual(server.connections, 1);
});

test("queries end when Nova is closed", async () => {
  const { server, nova } = start();
  await nova.ping();
  server.hold();
  const query = rejects(async () => await nova.query("cpu"), NotConnected);
  await new Promise((resolve) => setTimeout(resolve, 5));
  await nova.close();
  await query;
  await rejects(async () => await nova.query("cpu"), /closed/);
  await nova.close();
});

test("answers to queries", () => {
  deepStrictEqual(readQuery("SERIES 0"), []);
  deepStrictEqual(readQuery('SERIES 2 cpu 0 cpu{a="é } 2",b="x"} 4 -1 20 60000 21.5 60001 1e-7 60002 1.5e300'), [
    { metric: "cpu", labels: {}, points: [] },
    {
      metric: "cpu", labels: { a: "é } 2", b: "x" },
      points: [{ timestamp: -1, value: 20 }, { timestamp: 60000, value: 21.5 }, { timestamp: 60001, value: 1e-7 }, { timestamp: 60002, value: 1.5e300 }],
    },
  ]);
  deepStrictEqual(readQuery("SERIES 1 cpu 4 1 NaN 2 inf 3 -inf 4 -0")[0]!.points.map((point) => point.value), [NaN, Infinity, -Infinity, -0]);
});

test("other answers", () => {
  deepStrictEqual(readList('LIST 2 MORE cpu "a b"'), { names: ["cpu", '"a b"'], hasMore: true });
  deepStrictEqual(readRetention("RETENTION forever 0"), { default: "forever", rules: [] });
  deepStrictEqual(readRetention('RETENTION 30d 2 cpu 1d cpu{env="a b",!host} 12h'), {
    default: "30d", rules: [{ selector: "cpu", limit: "1d" }, { selector: 'cpu{env="a b",!host}', limit: "12h" }],
  });
  deepStrictEqual(readRollups("ROLLUPS 0"), []);
  deepStrictEqual(readRollups('ROLLUPS 2 cpu:1m cpu{env="a b"} 1m MIN,MAX 1y 1765800000000 - 0 mem:1h mem 1h COUNT forever - 5 3'), [
    { name: "cpu:1m", selector: 'cpu{env="a b"}', width: "1m", functions: ["MIN", "MAX"], limit: "1y", complete: 1765800000000, waitingSegments: 0 },
    { name: "mem:1h", selector: "mem", width: "1h", functions: ["COUNT"], limit: "forever", frozen: 5, waitingSegments: 3 },
  ]);
  // Later versions can say more.
  strictEqual(readRollups("ROLLUPS 1 a:1s a 1s SUM 1d - - 0 more")[0]!.name, "a:1s");
  // A user that may only use some metrics isn't told about the files of all of them.
  strictEqual(readRollups("ROLLUPS 1 a:1s a 1s SUM 1d - - -")[0]!.waitingSegments, undefined);
  strictEqual(readBackup("BACKUP first 10 2048 1 0 more").damagedBlocks, 1);
  deepStrictEqual(readBackupStatus("BACKUPS running=none last_result=IO message=no room: 0 bytes free"), {
    running: "none", last_result: "IO", message: "no room: 0 bytes free",
  });
});

test("answers say which points they lack", () => {
  deepStrictEqual(readQuery("SERIES 0").incomplete, []);
  const answer = readQuery('SERIES 1 cpu 1 5 1.5 INCOMPLETE 2 cpu 1 9 3 mem{a="b c"} -9223372036854775808 9223372036854775807 -');
  deepStrictEqual(answer, [{ metric: "cpu", labels: {}, points: [{ timestamp: 5, value: 1.5 }] }]);
  deepStrictEqual(answer.incomplete, [
    { metric: "cpu", labels: {}, start: 1, end: 9, points: 3 },
    { metric: "mem", labels: { a: "b c" }, start: -8.64e15, end: 8.64e15, points: null },
  ]);
  const missing = Array.from({ length: 101 }, () => "cpu 1 2 -").join(" ");
  for (const text of [
    "SERIES 0 INCOMPLETE", "SERIES 0 INCOMPLETE 0", `SERIES 0 INCOMPLETE 101 ${missing}`, "SERIES 0 INCOMPLETE 1 cpu 1 2",
    "SERIES 0 INCOMPLETE 1 cpu 2 1 -", "SERIES 0 INCOMPLETE 1 cpu 1 2 x", "SERIES 0 INCOMPLETE 1 cpu 1 2 - x", "SERIES 0 WARNING 1 cpu 1 2 -",
  ]) {
    throws(() => readQuery(text), UnexpectedAnswer, text);
  }
});

test("nothing else is accepted", () => {
  const series = [
    "", "SERIES", "SERIES 1", "SERIES 1 cpu 1 1", "SERIES 1 cpu 2 1 2", "SERIES 1 cpu 1 1 2 3", "SERIES 0 cpu", "SERIES 1 cpu -1", 'SERIES 1 cpu{a="} 0',
    "SERIES 1 a/b 0", "OK", "SERIES 1 cpu 1 a 2", "SERIES 1 cpu 1 1 2x", "SERIES 1 cpu 1 1 0x10", "SERIES 1 cpu 1 1.5 2", "SERIES 1 cpu 1 9007199254740993 2",
  ];
  for (const text of series) throws(() => readQuery(text), UnexpectedAnswer, text);
  for (const text of ["", "LIST", "LIST 0", "LIST 1 END", "LIST 0 END a", 'LIST 1 END "a', "LIST 0 end"]) throws(() => readList(text), UnexpectedAnswer, text);
  for (const text of ["", "RETENTION", "RETENTION 1d", "RETENTION 1d 1 cpu", "RETENTION 1d 0 cpu 1d"]) throws(() => readRetention(text), UnexpectedAnswer, text);
  const rollups = [
    "", "ROLLUPS", "ROLLUPS 1", "ROLLUPS 0 a", "ROLLUPS 1 a:1s a 1s SUM 1d - - x", "ROLLUPS 2 a:1s a 1s SUM 1d - - 0", "ROLLUPS 1 a:1s a 1s SUM 1d x - 0",
  ];
  for (const text of rollups) throws(() => readRollups(text), UnexpectedAnswer, text);
  for (const text of ["", "BACKUP", "BACKUP a 1 2 3", "BACKUP a 1 2 x 0", "OK"]) throws(() => readBackup(text), UnexpectedAnswer, text);
  for (const text of ["", "BACKUP running=none", "BACKUPS running"]) throws(() => readBackupStatus(text), UnexpectedAnswer, text);
});

test("addresses", () => {
  for (const address of ["localhost", "localhost:7422", "db.example:1", "127.0.0.1:7422", "[::1]:7422", "[::1]"]) new Nova(address);
  for (const address of ["", "redis://localhost", "a:b@host:1", "localhost:", "localhost:0", "localhost:65536", "::1", "a b", "host/1"]) {
    throws(() => new Nova(address), (error: Error) => error instanceof RangeError && !error.message.includes("a:b@"), address);
  }
  throws(() => new Nova("localhost", { password: "" }), TypeError);
  throws(() => new Nova("localhost", { user: "me" }), TypeError);
  throws(() => new Nova("localhost", { timeout: "soon" }), RangeError);
});

const UNKNOWN = new ServerError("ERR", "unknown command 'ROLLUP'. Nova only stores time series, and docs/REDIS.md lists its commands");
const OLDER = "HELLO version=0.2.0 protocol=1 features=batch,query";

test("what an older server lacks is named", async () => {
  const { server, nova } = start(([name]) => (name === "HELLO" ? OLDER : UNKNOWN));
  const message = "this needs a server with rollups; this one has version 0.2.0";
  await rejects(nova.rollups(), new MissingFeature("rollups", "0.2.0"));
  await rejects(nova.command("rollup remove x"), { name: "MissingFeature", code: "UNKNOWN_COMMAND", feature: "rollups", message });
  deepStrictEqual(server.commands, [["ROLLUP"], ["HELLO"], ["rollup", "remove", "x"], ["HELLO"]]);
  // The server says that it knows these, or nobody knows what it needs.
  await rejects(async () => await nova.query("cpu"), UNKNOWN);
  await rejects(nova.command("NOPE"), UNKNOWN);
});

test("a server that can't say what it lacks is believed", async () => {
  for (const hello of ["HELLO version=0.1.0", UNKNOWN, new NotConnected("lost")]) {
    const { nova } = start(([name]) => (name === "HELLO" ? hello : UNKNOWN));
    await rejects(nova.rollups(), UNKNOWN);
    await nova.close();
  }
});

test("other errors ask for nothing", async () => {
  const { server, nova } = start(() => new ServerError("SCAN_LIMIT", "too much"));
  await rejects(nova.rollups(), { code: "SCAN_LIMIT" });
  deepStrictEqual(server.commands, [["ROLLUP"]]);
});

test("reads what the server can do", () => {
  deepStrictEqual(readHello(`${OLDER},time-travel mood=good`), { version: "0.2.0", protocol: 1, features: ["batch", "query", "time-travel"] });
  strictEqual(readHello("HELLO version=0.1.0"), undefined);
  deepStrictEqual(readHello("HELLO version=0.2.0 protocol=1 features=")?.features, []);
  for (const wrong of ["", "OK", "HELLO protocol=1 features=batch", "HELLO version=1 protocol=x features=batch"]) throws(() => readHello(wrong), UnexpectedAnswer);
});
