// The checks in ../checks.txt with node-redis. Run them with ../check.py.

import { deepStrictEqual, ok, rejects } from "node:assert";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { setTimeout as sleep } from "node:timers/promises";
import { createClient } from "redis";

const HOUR = 3_600_000;
const [port, protocol] = process.argv.slice(2).map(Number);
const client = createClient({ socket: { host: "127.0.0.1", port }, RESP: protocol === 2 ? 2 : 3 });
// Without this, the program would end when the connection is lost. The client connects again by itself.
client.on("error", () => {});

const run = "r" + randomBytes(4).toString("hex"); // So that names are new in every run.
const kitchen = `${run}:kitchen`, cellar = `${run}:cellar`;
const start = (Math.floor(Date.now() / 60_000) - 30) * 60_000; // A full minute, half an hour ago.

const point = (timestamp: number, value: number) => ({ timestamp, value });
const send = (...words: (string | number)[]) => client.sendCommand(words.map(String));
const withoutPrototype = (value: unknown) => JSON.parse(JSON.stringify(value));

async function equal(found: unknown, expected: unknown) {
  deepStrictEqual(withoutPrototype(await found), expected);
}

async function check(name: string, test: () => Promise<unknown>) {
  try {
    await test();
    console.log(`ok ${name}`);
  } catch (error) {
    process.exitCode = 1;
    console.log(`FAILED ${name}: ${JSON.stringify(String(error))}`);
  }
}

await check("connects", async () => {
  await client.connect();
  await equal(client.ping(), "PONG");
});

await check("creates a series with labels and a retention", () =>
  equal(client.ts.create(kitchen, { RETENTION: HOUR, LABELS: { run, room: "kitchen" } }), "OK"));

await check("writes a point", () => equal(client.ts.add(kitchen, start, 20), start));

await check("writes a point with the time of the server", async () => {
  const written = await client.ts.add(`${run}:now`, "*", 1);
  ok(Math.abs(written - Date.now()) < 60_000, String(written));
});

await check("writes many points in one command", async () => {
  await client.ts.add(cellar, start, 12, { LABELS: { run, room: "cellar" } });
  await equal(
    client.ts.mAdd([
      { key: kitchen, timestamp: start + 1000, value: 22 },
      { key: kitchen, timestamp: start + 60_000, value: 25 },
      { key: cellar, timestamp: start + 60_000, value: 13 },
    ]),
    [start + 1000, start + 60_000, start + 60_000],
  );
});

await check("writes 10,000 points in one pipeline", async () => {
  // The client sends together what is asked for at the same time.
  const times = Array.from({ length: 10_000 }, (_, i) => start + i);
  await equal(Promise.all(times.map((time, i) => client.ts.add(`${run}:pipeline`, time, i))), times);
  deepStrictEqual((await client.ts.range(`${run}:pipeline`, "-", "+")).length, 10_000);
});

await check("reads the newest point", () => equal(client.ts.get(kitchen), point(start + 60_000, 25)));

await check("reads a range", () =>
  equal(client.ts.range(kitchen, start, start + 1000), [point(start, 20), point(start + 1000, 22)]));

await check("reads a limited number of points", () =>
  equal(client.ts.range(kitchen, "-", "+", { COUNT: 1 }), [point(start, 20)]));

await check("reads averages per minute", () =>
  equal(client.ts.range(kitchen, "-", "+", { AGGREGATION: { type: "AVG", timeBucket: 60_000 } }), [
    point(start, 21),
    point(start + 60_000, 25),
  ]));

await check("finds series by label", async () => {
  deepStrictEqual(Object.keys(await client.ts.mGet(`run=${run}`)).sort(), [cellar, kitchen]);
});

await check("reads ranges by label", () =>
  equal(client.ts.mRangeWithLabels(start, start + HOUR, [`run=${run}`, "room=cellar"]), {
    [cellar]: { labels: { run, room: "cellar" }, samples: [point(start, 12), point(start + 60_000, 13)] },
  }));

await check("finds series by the labels in their names", async () => {
  await equal(send("WRITE", `${run}:named{run="${run}n",room="hall"}`, start, 18), "OK");
  await equal(send("WRITE", `${run}:named{run="${run}n",room="attic"}`, start, 30), "OK");
  const found = await client.ts.mGet([`run=${run}n`, "room=attic"]);
  deepStrictEqual(Object.keys(found), [`${run}:named{room="attic",run="${run}n"}`]);
});

await check("replaces a value that is written again", async () => {
  await equal(client.ts.add(kitchen, start, 20.5), start);
  await equal(client.ts.range(kitchen, start, start), [point(start, 20.5)]);
});

await check("hides points that are older than the retention", async () => {
  await client.ts.create(`${run}:old`, { RETENTION: HOUR });
  await client.ts.add(`${run}:old`, start - 2 * HOUR, 1).catch(() => {}); // It may be refused at once.
  await client.ts.add(`${run}:old`, start, 1);
  await equal(client.ts.range(`${run}:old`, "-", "+"), [point(start, 1)]);
});

await check("sets a retention for a metric", async () => {
  await equal(send("RETENTION", "SET", `${run}:rule`, "30d"), "OK");
  ok(String(await send("RETENTION")).includes(`${run}:rule 30d`));
});

await check("runs a query of Nova", () =>
  equal(send("QUERY", `${run}:named`, start, start, "AVG", "COMBINED"), `SERIES 1 ${run}:named 1 ${start} 24`));

await check("reports an unknown command", () => rejects(client.get("a"), /unknown command/));

await check("reports a wrong value", () => rejects(send("TS.ADD", kitchen, start, "warm"), /value/));

await check("reports one wrong command in a pipeline and carries out the others", async () => {
  const [first, second, third] = await Promise.allSettled([
    client.ts.add(`${run}:mixed`, start, 1),
    send("TS.ADD", `${run}:mixed`, start, "warm"),
    client.ts.add(`${run}:mixed`, start + 1, 2),
  ]);
  deepStrictEqual([first.status, second.status, third.status], ["fulfilled", "rejected", "fulfilled"]);
});

await check("works again after the server restarted", async () => {
  console.log("restart");
  await once(process.stdin, "data");
  process.stdin.destroy();
  // The first attempts can fail. Writing the same point again is safe.
  for (let attempt = 0; attempt < 50; attempt++) {
    try {
      return await equal(client.ts.add(kitchen, start + 120_000, 24), start + 120_000);
    } catch {
      await sleep(200);
    }
  }
  throw new Error("no connection after 10 seconds");
});

await check("still has every point after that", () =>
  equal(client.ts.range(kitchen, "-", "+"), [
    point(start, 20.5),
    point(start + 1000, 22),
    point(start + 60_000, 25),
    point(start + 120_000, 24),
  ]));

client.destroy();
