// The checks in checks.txt against a real server. Run them with ../../check.py.

import { deepStrictEqual, ok, rejects, strictEqual } from "node:assert";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { setTimeout as sleep } from "node:timers/promises";
import {
  connect, exists, type Labels, matches, type Measurement, MissingFeature, not, NotConnected, NotStored, Nova, oneOf, type Query, ServerError,
} from "nova-timeseries";
// Only to send what the package itself refuses.
import { labelName, quoted } from "./src/names.ts";
import { openConnection } from "./src/redis.ts";
import { NASTY } from "./tests/nasty.ts";

const port = Number(process.argv[2]);
const nova = await connect(`127.0.0.1:${port}`);

const run = "n" + randomBytes(4).toString("hex"); // So that names are new in every run.
const temperature = `${run}.temperature`;
const kitchen = { room: "kitchen" }, cellar = { room: 'the "old" {cellar}, \\ é' };
const minute = 60_000;
const start = (Math.floor(Date.now() / minute) - 30) * minute; // A full minute, half an hour ago.

const values = async (query: Query) => (await query.points()).map(({ value }) => value);

async function check(name: string, test: () => Promise<unknown>) {
  try {
    await test();
    console.log(`ok ${name}`);
  } catch (error) {
    // Only accepted from a server that is older than this. See --older-server in check.py.
    if (error instanceof MissingFeature) return console.log(`lacks ${name}: ${error.message}`);
    process.exitCode = 1;
    console.log(`FAILED ${name}: ${JSON.stringify(String(error))}`);
  }
}

async function notStored(action: Promise<unknown>): Promise<NotStored> {
  const error = await action.then(() => new Error("expected an error"), (reason: unknown) => reason);
  if (!(error instanceof NotStored)) throw error;
  return error;
}

await check("stores a write when its promise is fulfilled", async () => {
  for (const [index, value] of [20, 22.5, 25].entries()) await nova.write(temperature, kitchen, value, start + index * minute);
  await nova.write(temperature, cellar, 12, new Date(start));
  deepStrictEqual(await values(nova.query(temperature, kitchen)), [20, 22.5, 25]);
  deepStrictEqual(await nova.query(temperature, cellar), [{ metric: temperature, labels: cellar, points: [{ timestamp: start, value: 12 }] }]);
  const before = Date.now();
  await nova.write(`${run}.now`, 1);
  const [point] = await nova.query(`${run}.now`).last("1m").points();
  ok(point!.timestamp >= before);
});

await check("stores nothing that a writer only collects", async () => {
  const writer = nova.writer({ maxDelay: "1h" });
  writer.add(`${run}.early`, 1);
  await sleep(200);
  deepStrictEqual(await nova.query(`${run}.early`), []);
  await writer.close();
  deepStrictEqual(await values(nova.query(`${run}.early`)), [1]);
});

await check("stores everything when flush or close is done", async () => {
  const writer = nova.writer();
  for (let index = 0; index < 100; index++) writer.add(`${run}.flush`, index);
  await writer.flush();
  strictEqual((await values(nova.query(`${run}.flush`))).length, 100);
  writer.add(`${run}.flush`, 100);
  await writer.close();
  strictEqual((await values(nova.query(`${run}.flush`))).length, 101);
});

await check("writes 10,000 points of two series", async () => {
  const labels = [{ text: "a" }, { text: "é".repeat(100) }];
  const points = Array.from({ length: 10_000 }, (_, index) => ({ labels: labels[index % 2]!, value: index / 3, timestamp: start + index }));
  await nova.writeMany(points.map((point) => ({ metric: `${run}.many`, ...point })));
  const writer = nova.writer();
  for (const { labels, value, timestamp } of points) writer.add(`${run}.many2`, labels, value, timestamp);
  await writer.close();
  for (const metric of [`${run}.many`, `${run}.many2`]) {
    deepStrictEqual((await nova.query(metric)).map(({ points }) => points.length), [5000, 5000]);
    deepStrictEqual(await values(nova.query(metric, { text: "a" })), points.filter((_, index) => index % 2 === 0).map(({ value }) => value));
  }
  // Each of these takes most of a batch.
  const large = Object.fromEntries([..."abcdefghijklmnopqrstuvwxyz"].map((letter) => [letter.padEnd(64, "_"), "x".repeat(255)]));
  await nova.writeMany([1, 2, 3].map((id) => ({ metric: `${run}.large`, labels: { ...large, id }, value: id })));
  strictEqual((await nova.series(`${run}.large`)).length, 3);
  // The longest series that a client may write, and names of labels with any text.
  const longest = { a: "x".repeat(12_288 - `${run}.longest`.length - 3) };
  const odd = { "http route": "a\nb", "service.name": "\x1b", "a,b": "\u2028" };
  await nova.writeMany([longest, odd].map((labels) => ({ metric: `${run}.longest`, labels, value: 1 })));
  const found = (await nova.query(`${run}.longest`)).map(({ labels }) => labels);
  deepStrictEqual(found.sort((first, second) => Object.keys(first).length - Object.keys(second).length), [longest, odd]);
});

await check("writes every number and every time", async () => {
  const numbers = [0.1, -0, 1e300, 5e-324, 2 ** 53, 1e21, 1e-7, 123456789.125, Infinity, -Infinity, NaN, Number.MAX_VALUE];
  await nova.writeMany(numbers.map((value, timestamp) => ({ metric: `${run}.numbers`, value, timestamp })));
  deepStrictEqual(await values(nova.query(`${run}.numbers`)), numbers);
  const times = [-8.64e15, -1, 0, 1, 8.64e15];
  await nova.writeMany(times.map((timestamp) => ({ metric: `${run}.times`, value: 1, timestamp })));
  deepStrictEqual((await nova.query(`${run}.times`).points()).map(({ timestamp }) => timestamp), times);
});

await check("keeps text from others within its label", async () => {
  const texts = [...new Set([...NASTY, ...NASTY.map((text) => `${text}"} 0 1`), ...NASTY.map((text) => `a${text}\\`)])];
  await nova.writeMany(texts.map((user, value) => ({ metric: `${run}.nasty`, labels: { user }, value, timestamp: start })));
  strictEqual((await nova.series(`${run}.nasty`)).length, texts.length);
  strictEqual((await nova.values("user", `${run}.nasty`)).length, texts.length);
  for (const [value, user] of texts.entries()) {
    const expected = [{ metric: `${run}.nasty`, labels: { user }, points: [{ timestamp: start, value }] }];
    for (const condition of [user, oneOf(user, "nobody"), not(not(user))]) deepStrictEqual(await nova.query(`${run}.nasty`, { user: condition }), expected);
    strictEqual((await nova.query(`${run}.nasty`, { user: not(user) }).newest(1)).length, texts.length - 1);
  }
  strictEqual((await nova.query(`${run}.nasty`, { user: oneOf(...texts) })).length, texts.length);
});

await check("refuses the names that the server refuses", async () => {
  // If only the server refused a name, it would refuse the other points of the batch too.
  const connection = await openConnection({ host: "127.0.0.1", port, user: undefined, password: undefined });
  const characters = [...Array.from({ length: 0xa1 }, (_, code) => String.fromCharCode(code)), "é", "😀", "\u2028"];
  const metrics = ["", "a".repeat(12_000), "a".repeat(12_300), ...characters.map((character) => `x${character}`)];
  const labels = ["", "__name__", "__name", "a".repeat(12_000), "a".repeat(12_300), "1a", ...characters.map((character) => `x${character}`), ...characters];
  const texts = ["", "a".repeat(12_000), "a".repeat(12_300), "é".repeat(6_000), "é".repeat(6_200), ...characters];
  const points: [string, string, string][] = [
    ...metrics.map((metric): [string, string, string] => [metric, "a", "1"]),
    ...labels.map((label): [string, string, string] => [`${run}.odd`, label, "1"]),
    ...texts.map((text): [string, string, string] => [`${run}.odd`, "a", text]),
  ];
  let accepted = 0;
  for (const [metric, label, text] of points) {
    const series = `${metric}{${labelName(label)}=${quoted(text)}}`;
    const [answer] = await connection.send([["BATCH", series, "1", "1"]], 5000);
    // The server leaves out white space around names, which nobody needs. For Rust, \x85 is some too.
    const isPadded = label !== label.trim() || label.endsWith("\x85");
    const result = await nova.write(metric, { [label]: text }, 1, 1).then(() => "OK", (error: Error) => error);
    ok(result === "OK" || result instanceof RangeError, String(result));
    if (!isPadded) strictEqual(result === "OK", answer === "OK", `${JSON.stringify(series)}: ${answer}`);
    if (result === "OK") accepted++;
  }
  ok(accepted > 200 && accepted < points.length - 50, `${accepted} of ${points.length}`);
  connection.close();
});

await check("replaces a value that is written again", async () => {
  await nova.writeMany([19, 21].map((value) => ({ metric: temperature, labels: kitchen, value, timestamp: start })));
  deepStrictEqual(await values(nova.query(temperature, kitchen).oldest(1)), [21]);
});

await check("runs every kind of query", async () => {
  const query = nova.query(temperature, kitchen);
  deepStrictEqual(await query.points(), [21, 22.5, 25].map((value, index) => ({ timestamp: start + index * minute, value })));
  for (const [asked, expected] of [
    [query.newest(1), [25]], [query.oldest(2), [21, 22.5]], [query.between(start + 1, start + minute), [22.5]], [query.last("1h").max(), [25]],
    [query.min(), [21]], [query.sum(), [68.5]], [query.count(), [3]], [query.average().every("2m").between(start, start + minute - 1), [21]],
    [query.max().every("1m"), [21, 22.5, 25]], [query.last("1h").rate(), [4 / 120]],
    [nova.query(temperature).average().every("1m").combined().between(start, start), [16.5]],
    [nova.query(temperature).last("1m"), []], [nova.query(`${run}.nothing`), []],
  ] as const) {
    deepStrictEqual(await values(asked), expected, String(asked));
  }
  deepStrictEqual((await nova.query(temperature).max().by("room")).map(({ labels }) => labels), [kitchen, cellar]);
  // Words that mean something in a query can be names too.
  await nova.write("BY", { EVERY: "BY", COMBINED: "MAX" }, 1, start);
  deepStrictEqual((await nova.query("BY", { EVERY: "BY" }).max().by("EVERY", "COMBINED"))[0]!.labels, { COMBINED: "MAX", EVERY: "BY" });
  await rejects(nova.query(temperature, { room: matches("(") }).points(), (error) => error instanceof ServerError && error.code === "INVALID_REGEX");
});

await check("finds series by conditions", async () => {
  const metric = `${run}.hosts`;
  await nova.writeMany(["web-1", "web-2", "db.1", "db+1"].map((host, value) => ({ metric, labels: { host, ...(value < 2 && { port: 80 }) } as Labels, value })));
  for (const [conditions, expected] of [
    [{}, ["db+1", "db.1", "web-1", "web-2"]], [{ host: "db.1" }, ["db.1"]], [{ host: matches("web-.*") }, ["web-1", "web-2"]],
    [{ host: not(matches("web-.*")) }, ["db+1", "db.1"]], [{ host: oneOf("db.1", "web-1", "web") }, ["db.1", "web-1"]],
    [{ host: not(oneOf("db.1", "web-1")) }, ["db+1", "web-2"]], [{ port: exists }, ["web-1", "web-2"]], [{ port: not(exists) }, ["db+1", "db.1"]],
    [{ port: 80, host: not("web-1") }, ["web-2"]], [{ port: not(80) }, ["db+1", "db.1"]], [{ host: "web-.*" }, []],
  ] as const) {
    deepStrictEqual((await nova.query(metric, conditions)).map(({ labels }) => labels.host).sort(), expected, JSON.stringify(conditions));
  }
});

await check("takes the lines of nova-cli", async () => {
  const query = nova.query(temperature, cellar).between(start, start).max().every("1m").combined();
  deepStrictEqual(await nova.queryLine(String(query)), await query);
  strictEqual(await nova.command("PING"), "PONG");
  ok((await nova.command("INFO")).includes("points:"));
  strictEqual(await nova.command(`WRITE ${run}.line{a="b c"} ${start} 5`), "OK");
  deepStrictEqual((await nova.queryLine(`QUERY ${run}.line{a="b c"} ${start} ${start}`))[0]!.points, [{ timestamp: start, value: 5 }]);
  await rejects(nova.command("NONSENSE"), ServerError);
});

await check("lists metrics, labels, values, and series", async () => {
  const ids = Array.from({ length: 1200 }, (_, id) => `sensor ${String(id).padStart(4, "0")}`); // More than one part of a list.
  await nova.writeMany(ids.map((id, value) => ({ metric: `${run}.sensor`, labels: { id }, value })));
  deepStrictEqual(await nova.values("id", `${run}.sensor`), ids);
  deepStrictEqual(await nova.series(`${run}.sensor`), ids.map((id) => ({ metric: `${run}.sensor`, labels: { id } })));
  deepStrictEqual(await nova.labels(temperature), ["room"]);
  deepStrictEqual(await nova.series(temperature, { room: not("kitchen") }), [{ metric: temperature, labels: cellar }]);
  deepStrictEqual(await nova.values("room", temperature, { room: cellar.room }), [cellar.room]);
  ok((await nova.metrics()).includes(temperature) && (await nova.labels()).includes("room") && (await nova.values("room")).includes("kitchen"));
  await nova.write("LIMIT", { limit: "limit" }, 1);
  deepStrictEqual([await nova.labels("LIMIT"), await nova.values("limit", "LIMIT"), (await nova.series("LIMIT")).length], [["limit"], ["limit"], 1]);
});

await check("shows the retention", async () => {
  strictEqual(await nova.command(`RETENTION SET ${run}.rule{room="a b"} 30d`), "OK");
  const { default: limit, rules } = await nova.retention();
  strictEqual(limit, "forever");
  deepStrictEqual(rules.find(({ selector }) => selector.startsWith(`${run}.`)), { selector: `${run}.rule{room="a b"}`, limit: "30d" });
});

await check("keeps rollups", async () => {
  const selector = `${run}.rolled{room="a b"}`, name = `${run}.rolled:1m`;
  // The second time changes nothing.
  for (let time = 0; time < 2; time++) await nova.setRollup(selector, "1m", { functions: ["MAX", "COUNT"], keep: "1y", name });
  const found = (await nova.rollups()).filter((rollup) => rollup.name === name);
  deepStrictEqual(found.map(({ selector, width, functions, limit }) => ({ selector, width, functions, limit })), [
    { selector, width: "1m", functions: ["MAX", "COUNT"], limit: "365d" },
  ]);
  await nova.removeRollup(name);
  deepStrictEqual((await nova.rollups()).filter((rollup) => rollup.name === name), []);
});

await check("makes backups", async () => {
  // The server of these checks has a directory for backups. See check.py.
  const backup = await nova.backup(`${run}-backup`);
  deepStrictEqual([backup.name, backup.damagedBlocks, backup.unusableSegments], [`${run}-backup`, 0, 0]);
  ok(backup.points > 0, JSON.stringify(backup));
  const status = await nova.backupStatus();
  deepStrictEqual([status["running"], status["last"], status["last_result"]], ["none", `${run}-backup`, "complete"]);
  await rejects(nova.backup(`${run}-backup`), ServerError);
});

await check("says what the server can do", async () => {
  const hello = await nova.hello();
  ok(hello?.version, JSON.stringify(hello));
  strictEqual(hello.protocol, 1);
  for (const feature of ["batch", "query", "rollups"]) ok(hello.features.includes(feature), JSON.stringify(hello));
});

await check("reports points that the server refuses, and stores the others", async () => {
  // The server of these checks allows 2,000 series for a metric. See check.py.
  const metric = `${run}.limit`;
  const points: Measurement[] = Array.from({ length: 2100 }, (_, id) => ({ metric, labels: { id: String(id) }, value: id, timestamp: start }));
  const writer = nova.writer();
  for (const { labels, value, timestamp } of points) writer.add(metric, labels, value, timestamp);
  // Others in the same batches.
  for (let time = 0; time < 100; time++) writer.add(`${run}.other`, time, start + time);
  const error = await notStored(writer.close());
  ok(error.cause instanceof ServerError && error.cause.code === "METRIC_SERIES_LIMIT", String(error.cause));
  strictEqual(error.points.length, 100);
  // Each point is either stored or in the error.
  const stored = (await nova.query(metric)).map(({ labels }) => labels["id"]);
  deepStrictEqual([...stored, ...error.points.map(({ labels }) => labels["id"])].sort(), points.map(({ labels }) => labels["id"]).sort());
  strictEqual((await values(nova.query(`${run}.other`))).length, 100);

  const results = await Promise.allSettled([nova.write(metric, { id: "new" }, 1), nova.write(`${run}.other`, 1), nova.write(metric, { id: stored[0]! }, 1)]);
  deepStrictEqual(results.map(({ status }) => status), ["rejected", "fulfilled", "fulfilled"]);
});

await check("hands back points when the server is away", async () => {
  const away = new Nova("127.0.0.1:1", { timeout: "500ms" });
  const point = { metric: temperature, labels: kitchen, value: 1, timestamp: start };
  deepStrictEqual((await notStored(away.write(temperature, kitchen, 1, start))).points, [point]);
  away.writer().add(temperature, kitchen, 1, start);
  const error = await notStored(away.close());
  deepStrictEqual([error.points, error.stillWaiting, error.cause instanceof NotConnected], [[point], false, true]);
  await rejects(connect("127.0.0.1:1"), NotConnected);
});

await check("stores points that were written while the server restarted", async () => {
  const writer = nova.writer({ maxDelay: "10ms", timeout: "60s" });
  const writes: Promise<void>[] = [];
  const write = (index: number) => {
    writer.add(`${run}.restart`, index, start + index);
    writes.push(nova.write(`${run}.restart2`, index, start + index));
  };
  write(0);
  await writer.flush();
  console.log("restart");
  const restarted = once(process.stdin, "data");
  // The server stops, stays away for a second, and starts. All of that happens while this writes.
  for (let index = 1; index <= 300; index++) {
    write(index);
    await sleep(10);
  }
  await restarted;
  process.stdin.destroy();
  await writer.close();
  await Promise.all(writes);
  const expected = Array.from({ length: 301 }, (_, index) => index);
  for (const metric of [`${run}.restart`, `${run}.restart2`]) deepStrictEqual(await values(nova.query(metric)), expected);
});

await check("reads again after a restart", async () => {
  deepStrictEqual(await values(nova.query(temperature, kitchen)), [21, 22.5, 25]);
});

await nova.close();
