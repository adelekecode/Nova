import { deepStrictEqual, ok, rejects, strictEqual, throws } from "node:assert";
import { test } from "node:test";
import { type Labels, type Measurement, type NewMeasurement, Nova, NotConnected, NotStored, ServerError } from "../src/index.ts";
import { FakeServer, type Stored, until } from "./fake.ts";

const sleep = (milliseconds: number) => new Promise((resolve) => setTimeout(resolve, milliseconds));
const point = (metric: string, timestamp: number, value: number): Measurement => ({ metric, labels: {}, value, timestamp });
const away = () => new NotConnected("gone");
const full = () => new ServerError("MEMORY_LIMIT", "full");
const tooMany = () => new ServerError("SERIES_LIMIT", "too many series");
const replica = () => new ServerError("READ_ONLY", "this server is a replica; write to 10.0.0.5:7422");
const replaced = () => new ServerError("REPLACED", "another server took over: the replica 10.0.0.6:7422. This one accepts no writes");
const noMajority = () => new ServerError("NO_MAJORITY", "this server can't confirm that it is still the primary. A write that got this answer may have been stored");

/** Runs something that has to fail with `NotStored`, and returns the error. */
async function notStored(action: () => unknown): Promise<NotStored> {
  try {
    await action();
  } catch (error) {
    ok(error instanceof NotStored, String(error));
    return error;
  }
  throw new Error("expected NotStored");
}

test("a write is over once it is stored, and not before", async () => {
  const server = new FakeServer();
  const nova = new Nova();
  server.hold();
  let isOver = false;
  const write = nova.write("cpu", { host: "a" }, 1.5, 7).then(() => (isOver = true));
  await sleep(20);
  strictEqual(isOver, false);
  server.letGo();
  await write;
  deepStrictEqual(server.batches, [[['cpu{host="a"}', "7", "1.5"]]]);
  const before = Date.now();
  await nova.write("cpu", 2);
  const time = Number(server.batches[1]![0]![1]);
  ok(time >= before && time <= Date.now());
});

test("writes at the same time are sent together", async () => {
  const server = new FakeServer();
  const nova = new Nova();
  await Promise.all(Array.from({ length: 5000 }, (_, index) => nova.write("cpu", index, index)));
  strictEqual(server.sendings, 1);
  deepStrictEqual(server.all, Array.from({ length: 5000 }, (_, index) => ["cpu", String(index), String(index)]));
});

test("what can't be a measurement is refused at once", async () => {
  const server = new FakeServer();
  const nova = new Nova("localhost", { maxRequestBytes: 100 });
  const writer = nova.writer();
  for (const [error, ...words] of [
    [RangeError, "a b", 1], [RangeError, "cpu 1 2 mem", 1], [RangeError, "cpu", 1, 1.5], [RangeError, "c".repeat(100), 1], [RangeError, "cpu", { a: "" }, 1],
    [TypeError, "cpu", "1"], [TypeError, "cpu", null], [TypeError, "cpu"], [TypeError, "cpu", { a: 1 }], [TypeError, "cpu", { a: {} }, 1], [TypeError, "cpu", ["a"], 1],
    [TypeError, "cpu", 1, "1"], [TypeError, 5, 1], [TypeError, "cpu", undefined, 1],
  ] as [typeof Error, string, number][]) {
    await rejects(nova.write(...words), error, JSON.stringify(words));
    throws(() => writer.add(...words), error, JSON.stringify(words));
  }
  // Nothing of them is sent, not even those that are right.
  await rejects(nova.writeMany([{ metric: "cpu", value: 1 }, { metric: "a b", value: 1 }]), /^RangeError: measurement 1: "a b"/);
  await rejects(nova.writeMany({} as NewMeasurement[]), TypeError);
  await nova.writeMany([]);
  strictEqual(server.connections, 0);
  await nova.close();
});

test("measurements in the same millisecond don't replace each other", async () => {
  const server = new FakeServer();
  const nova = new Nova();
  const writer = nova.writer();
  for (let index = 0; index < 1000; index++) {
    void nova.write("clicks", { page: "a" }, 1);
    writer.add("clicks", { page: "a" }, 1);
  }
  await nova.close();
  const times = new Set(server.all.map(([, time]) => Number(time)));
  strictEqual(times.size, 2000);
  ok(Math.max(...times) < Date.now() + 2100);
  // A series can't have more than one for each millisecond, so this has to be said at some time.
  const other = new Nova();
  const many = Array.from({ length: 20_000 }, () => ({ metric: "clicks", value: 1 }));
  await rejects(other.writeMany(many), /one value of a series for each millisecond/);
  // Other series aren't concerned, and neither are times that the program gives.
  await other.writeMany(many.map((_, index) => ({ metric: "clicks", labels: { index }, value: 1 })));
  await other.writeMany(many.map((_, index) => ({ metric: "clicks", timestamp: index, value: 1 })));
});

test("batches keep every limit", async () => {
  const names = ["cpu", 'temperature{house="éééééééééé",room="the \\"big\\" one"}'];
  const labels: Labels[] = [{}, { room: 'the "big" one', house: "é".repeat(10) }];
  const metrics = ["cpu", "temperature"];
  for (const [maxPoints, maxRequestBytes] of [[1000, 256 * 1024], [7, 256 * 1024], [1000, 500]] as const) {
    const server = new FakeServer();
    const nova = new Nova("localhost", { maxRequestBytes });
    const writer = nova.writer({ maxPoints });
    const expected: Stored[] = [];
    for (let index = 0; index < 5000; index++) {
      writer.add(metrics[index % 2]!, labels[index % 2]!, index / 3, index);
      expected.push([names[index % 2]!, String(index), String(index / 3)]);
    }
    await writer.close();
    // In order, so that the last value for a time is the newest.
    deepStrictEqual(server.all, expected);
    for (const batch of server.batches) {
      ok(batch.length <= maxPoints);
      const words = ["BATCH", ...batch.flat()];
      const request = `*${words.length}\r\n` + words.map((word) => `$${Buffer.byteLength(word)}\r\n${word}\r\n`).join("");
      ok(Buffer.byteLength(request) <= maxRequestBytes);
      // What the server counts for its log.
      const log = batch.reduce((bytes, [name]) => bytes + 19 + (name === "cpu" ? 3 : 11 + 4 + "houseroom".length + 20 + 13), 4);
      ok(log <= 16 * 1024);
    }
  }
});

test("no batch needs more than 64 KiB, which a server that is short of memory still takes", async () => {
  // Batches are kept to 16 KiB in the server's log. Short names with the longest times and values need the most per point.
  const server = new FakeServer();
  const writer = new Nova().writer({ maxPoints: 100_000 });
  for (let index = 0; index < 5000; index++) writer.add("a", -1.2345678901234567e-308, -8.64e15 + index);
  await writer.close();
  strictEqual(server.all.length, 5000);
  const largest = Math.max(...server.batches.map((batch) => {
    const words = ["BATCH", ...batch.flat()];
    return Buffer.byteLength(`*${words.length}\r\n` + words.map((word) => `$${Buffer.byteLength(word)}\r\n${word}\r\n`).join(""));
  }));
  ok(largest > 48 * 1024 && largest <= 64 * 1024, String(largest));
});

test("a writer sends what waits after a while, or once there is enough", async () => {
  const server = new FakeServer();
  const nova = new Nova();
  const patient = nova.writer({ maxDelay: "1h", maxPoints: 3 });
  patient.add("cpu", 1, 1);
  await sleep(50);
  strictEqual(server.sendings, 0);
  strictEqual(patient.waiting, 1);
  patient.add("cpu", 2, 2);
  patient.add("cpu", 3, 3);
  await until(() => server.all.length === 3);
  const quick = nova.writer({ maxDelay: "20ms" });
  quick.add("mem", 1, 1);
  await until(() => server.all.length === 4);
  patient.add("cpu", 4, 4);
  await patient.flush();
  strictEqual(server.all.length, 5);
  strictEqual(patient.waiting, 0);
  await patient.flush();
  await nova.close();
});

test("everything is kept while the server is away", async () => {
  const server = new FakeServer();
  const nova = new Nova();
  const writer = nova.writer();
  const failures = [away(), full(), new ServerError("IO", "disk"), new ServerError("DISK_FULL", "disk"), away()];
  server.behave = () => failures.shift();
  writer.add("cpu", 1, 1);
  await writer.flush();
  deepStrictEqual([server.stored, failures], [{ "cpu 1": "1" }, []]);
  // The same for a write that somebody waits for, also if the server isn't there at the beginning.
  const other = new Nova();
  server.isAway = true;
  const write = other.write("mem", 2, 1);
  await sleep(150);
  server.isAway = false;
  await write;
  strictEqual(server.stored["mem 1"], "2");
});

test("while another server takes over, points are kept, and each refusal opens a new connection", async () => {
  const server = new FakeServer();
  const nova = new Nova();
  const writer = nova.writer();
  const failures = [replica(), replaced(), noMajority()];
  server.behave = () => failures.shift();
  writer.add("cpu", 1, 1);
  await writer.flush();
  // The first connection, and one after each refusal. A name that follows the primary leads the new ones there.
  deepStrictEqual([server.stored, failures, server.connections], [{ "cpu 1": "1" }, [], 4]);
  const more = [noMajority(), replica()];
  server.behave = () => more.shift();
  await Promise.all([nova.write("mem", 2, 1), nova.writeMany([point("disk", 1, 3)])]);
  deepStrictEqual([server.stored["mem 1"], server.stored["disk 1"], more], ["2", "3", []]);
  await nova.close();
});

test("points that got NO_MAJORITY may have been stored, and no error says otherwise", async () => {
  const server = new FakeServer();
  server.behave = noMajority;
  const nova = new Nova("localhost", { timeout: "150ms" });
  const writer = nova.writer({ timeout: "150ms" });
  writer.add("cpu", 2, 1);
  const errors = [
    await notStored(() => writer.flush()),
    await notStored(() => writer.close()),
    await notStored(() => nova.write("cpu", 3, 2)),
    await notStored(() => nova.writeMany([point("cpu", 3, 4), point("cpu", 4, 5)])),
  ];
  deepStrictEqual(errors.map(({ points }) => points.length), [1, 1, 1, 2]);
  for (const error of errors) {
    ok(error.mayBeStored && /may have been stored/.test(error.message), error.message);
    ok(!/not stored|refused/.test(error.message), error.message);
  }
  const writing = new Nova("localhost", { timeout: "150ms" });
  writing.writer({ timeout: "150ms" }).add("mem", 1, 1);
  const closing = await notStored(() => writing.close());
  ok(closing.mayBeStored && /may have been stored/.test(closing.message), closing.message);
  // Without NO_MAJORITY, nothing changes.
  server.behave = replica;
  const other = await notStored(() => new Nova("localhost", { timeout: "150ms" }).write("cpu", 1, 1));
  deepStrictEqual([other.mayBeStored, other.message.startsWith("not stored:")], [false, true]);
});

test("the order stays after a failure", async () => {
  // Otherwise, an older value could replace a newer one for the same time.
  for (const reason of [full(), away()]) {
    const server = new FakeServer();
    const writer = new Nova().writer({ maxPoints: 1 });
    const points = [[1, 0], [1, 1], [2, 2], [1, 3]] as const;
    let left = 1;
    server.behave = ([first]) => (first![0] === "cpu" && first![2] === "0" && left-- > 0 ? reason : undefined);
    // While this one is on its way, the others gather and are then sent together.
    server.hold();
    writer.add("other", 1, 1);
    await sleep(10);
    for (const [time, value] of points) writer.add("cpu", value, time);
    server.letGo();
    await writer.close();
    deepStrictEqual(server.all.slice(-4), points.map(([time, value]) => ["cpu", String(time), String(value)]));
    strictEqual(server.stored["cpu 1"], "3");
  }
});

test("flush gives up, but the writer doesn't", async () => {
  const server = new FakeServer();
  server.isAway = true;
  const writer = new Nova().writer({ timeout: "200ms" });
  writer.add("cpu", 2, 1);
  const error = await notStored(() => writer.flush());
  deepStrictEqual([error.points, error.stillWaiting], [[point("cpu", 1, 2)], true]);
  ok(error.cause instanceof NotConnected);
  server.isAway = false;
  await until(() => server.all.length === 1);
  await writer.close();
});

test("close hands back what isn't stored", async () => {
  const server = new FakeServer();
  server.isAway = true;
  const writer = new Nova().writer({ timeout: "200ms" });
  writer.add("cpu", 2, 1);
  writer.add("mem", 3, 1);
  const flush = notStored(() => writer.flush());
  const error = await notStored(() => writer.close());
  deepStrictEqual([error.points, error.stillWaiting], [[point("cpu", 1, 2), point("mem", 1, 3)], false]);
  await flush;
  throws(() => writer.add("cpu", 1), /closed/);
  await rejects(writer.flush(), /closed/);
  // They are gone from here, and aren't sent when the server is back.
  server.isAway = false;
  await sleep(300);
  deepStrictEqual([server.all, writer.waiting], [[], 0]);
});

test("a write that isn't stored in time is only in the error", async () => {
  const server = new FakeServer();
  server.isAway = true;
  const nova = new Nova("localhost", { timeout: "150ms" });
  const error = await notStored(() => nova.write("cpu", { host: "a" }, 2, 1));
  deepStrictEqual(error.points, [{ metric: "cpu", labels: { host: "a" }, value: 2, timestamp: 1 }]);
  deepStrictEqual([error.stillWaiting, error.message], [false, "not stored: away"]);
  server.isAway = false;
  await sleep(300);
  deepStrictEqual(server.all, []);
  // The points can be written as they are.
  await nova.writeMany(error.points);
  deepStrictEqual(server.all, [['cpu{host="a"}', "1", "2"]]);
});

test("only what the server refuses isn't stored", async () => {
  const server = new FakeServer();
  server.behave = (batch) => (batch.some(([name]) => name.startsWith("new")) ? tooMany() : undefined);
  const nova = new Nova();
  // All of these are in one batch, which the server refuses as a whole.
  const writes = ["a", "new1", "b", "a", "new2"].map((metric, time) => nova.write(metric, time, time));
  const results = await Promise.allSettled(writes);
  deepStrictEqual(results.map(({ status }) => status), ["fulfilled", "rejected", "fulfilled", "fulfilled", "rejected"]);
  const { reason } = results[1] as PromiseRejectedResult;
  deepStrictEqual([reason.points, reason.cause.code], [[point("new1", 1, 1)], "SERIES_LIMIT"]);
  deepStrictEqual(server.stored, { "a 0": "0", "b 2": "2", "a 3": "3" });

  const error = await notStored(() => nova.writeMany([point("c", 1, 1), point("new", 1, 1), point("c", 2, 2)]));
  deepStrictEqual(error.points, [point("new", 1, 1)]);
  ok("c 1" in server.stored && "c 2" in server.stored);
});

test("existing series go on while the server creates none", async () => {
  const server = new FakeServer();
  server.behave = (batch) => (batch.some(([name]) => name === "new") ? new ServerError("MEMORY_SHORT", "for now") : undefined);
  const nova = new Nova();
  const error = await notStored(() => nova.writeMany([point("a", 1, 1), point("new", 1, 1), point("b", 1, 1)]));
  deepStrictEqual([error.points, (error.cause as ServerError).code], [[point("new", 1, 1)], "MEMORY_SHORT"]);
  deepStrictEqual(server.stored, { "a 1": "1", "b 1": "1" });
  server.behave = () => undefined;
  await nova.writeMany(error.points);
  ok("new 1" in server.stored);
});

test("a writer reports what was refused", async () => {
  const server = new FakeServer();
  server.behave = (batch) => (batch.some(([name]) => name === "new") ? tooMany() : undefined);
  const writer = new Nova().writer({ maxDelay: "1ms" });
  writer.add("a", 1, 1);
  writer.add("new", 1, 1);
  await until(() => writer.waiting === 0);
  // Somebody who never calls flush learns about it here.
  const early = await notStored(() => writer.add("b", 2, 1));
  deepStrictEqual([early.points, early.stillWaiting], [[point("b", 1, 2)], false]);
  const error = await notStored(() => writer.flush());
  deepStrictEqual([error.points, error.stillWaiting, (error.cause as ServerError).code], [[point("new", 1, 1)], false, "SERIES_LIMIT"]);
  await writer.flush();
  // Everybody who waits is told.
  writer.add("new", 1, 2);
  const errors = await Promise.all([1, 2, 3].map((index) => notStored(() => (index === 3 ? writer.close() : writer.flush()))));
  for (const { points } of errors) deepStrictEqual(points, [point("new", 2, 1)]);
  deepStrictEqual(server.stored, { "a 1": "1" });
});

test("when the memory for waiting points is full", async () => {
  const server = new FakeServer();
  server.isAway = true;
  const nova = new Nova("localhost", { maxWaiting: 2, timeout: "300ms" });
  const writer = nova.writer({ maxWaiting: 2 });
  writer.add("cpu", 1, 1);
  strictEqual(writer.isFull, false);
  writer.add("cpu", 2, 2);
  strictEqual(writer.isFull, true);
  const error = await notStored(() => writer.add("cpu", 3, 3));
  deepStrictEqual([error.points, error.stillWaiting], [[point("cpu", 3, 3)], false]);

  const waiting = [1, 2].map((time) => notStored(() => nova.write("cpu", time, time)));
  deepStrictEqual((await notStored(() => nova.write("cpu", 3, 3))).points, [point("cpu", 3, 3)]);
  // This waits for room, but not for a server that is away.
  const begin = performance.now();
  const many = [point("cpu", 4, 4), point("cpu", 5, 5)];
  deepStrictEqual((await notStored(() => nova.writeMany(many))).points, many);
  ok(performance.now() - begin < 250);
  await Promise.all(waiting);
  strictEqual((await notStored(() => nova.close())).points.length, 2);
});

test("a slow server only makes writeMany wait", async () => {
  const server = new FakeServer();
  const nova = new Nova("localhost", { maxWaiting: 2 });
  server.hold();
  const first = [1, 2].map((time) => nova.write("a", time, time));
  const many = nova.writeMany(Array.from({ length: 50_000 }, (_, time) => point("b", time, time)));
  await sleep(20);
  server.letGo();
  await Promise.all([...first, many]);
  strictEqual(Object.keys(server.stored).length, 50_002);
});

test("a refused password is reported at once, and not tried again and again", async () => {
  const server = new FakeServer();
  server.login = new ServerError("WRONGPASS", "wrong");
  const nova = new Nova();
  const writer = nova.writer();
  const begin = performance.now();
  writer.add("cpu", 1, 1);
  const error = await notStored(() => writer.flush());
  deepStrictEqual([error.stillWaiting, (error.cause as ServerError).code], [true, "WRONGPASS"]);
  for (let time = 0; time < 3; time++) strictEqual((await notStored(() => nova.write("cpu", 1, 1))).stillWaiting, false);
  await notStored(() => nova.writeMany([point("cpu", 1, 1)]));
  strictEqual((await notStored(() => nova.close())).points.length, 1);
  ok(performance.now() - begin < 2000);
  strictEqual(server.connections, 1);
});

test("closing waits for everything", async () => {
  const server = new FakeServer();
  const nova = new Nova("localhost", { maxWaiting: 10 });
  const writer = nova.writer({ maxDelay: "1h" });
  writer.add("a", 1, 1);
  const write = nova.write("b", 1, 1);
  // This takes several rounds.
  const many = nova.writeMany(Array.from({ length: 45_000 }, (_, time) => point("c", time, 1)));
  server.hold();
  setTimeout(() => server.letGo(), 50);
  await nova.close();
  strictEqual(server.all.length, 45_002);
  await Promise.all([write, many, nova.close()]);
  for (const action of [() => nova.write("a", 1), () => nova.writeMany([]), () => nova.ping()]) await rejects(action, /closed/);
  throws(() => nova.writer(), /closed/);
  throws(() => writer.add("a", 1), /closed/);
});

test("closing reports what writers couldn't store", async () => {
  const server = new FakeServer();
  server.isAway = true;
  const nova = new Nova("localhost", { timeout: "100ms" });
  const writers = [nova.writer(), nova.writer()];
  for (const [index, writer] of writers.entries()) writer.add("cpu", index, index);
  const write = notStored(() => nova.write("mem", 1, 1));
  const error = await notStored(() => nova.close());
  deepStrictEqual([error.points, error.stillWaiting], [[point("cpu", 0, 0), point("cpu", 1, 1)], false]);
  deepStrictEqual((await write).points, [point("mem", 1, 1)]);
});

test("whatever happens, each point is stored or in an error, and the newest value wins", async () => {
  // A generator with a seed, so that a failure can be repeated.
  let seed = 1;
  const random = (below: number) => (seed = (seed * 48_271) % 2_147_483_647) % below;
  for (let round = 0; round < 25; round++) {
    const server = new FakeServer();
    server.behave = (batch) => {
      if (batch.some(([name]) => name === "refused")) return tooMany();
      return [away(), full()][random(30)];
    };
    const nova = new Nova("localhost", { timeout: "60s" });
    const writer = nova.writer({ maxPoints: 1 + random(20), maxDelay: "1ms" });
    const expected: { [point: string]: string } = {};
    const refused: string[] = [], reported: string[] = [];
    const report = (error: unknown) => {
      if (!(error instanceof NotStored)) throw error;
      strictEqual(error.stillWaiting, false);
      reported.push(...error.points.map(({ timestamp, value }) => `${timestamp} ${value}`));
    };
    const writes: Promise<void>[] = [];
    for (let value = 0; value < 60; value++) {
      const metric = random(10) === 0 ? "refused" : ["a", "b", "c"][random(3)]!;
      // With few times, many replace each other. Each way of writing has its own.
      const time = random(4);
      const isWriter = random(2) === 0;
      const timestamp = isWriter ? time : 10 + time;
      if (metric === "refused") refused.push(`${timestamp} ${value}`);
      if (isWriter) {
        try {
          writer.add(metric, value, timestamp);
          if (metric !== "refused") expected[`${metric} ${timestamp}`] = String(value);
        } catch (error) {
          report(error);
          if (metric !== "refused") refused.push(`${timestamp} ${value}`);
          await writer.flush().catch(report);
        }
      } else {
        writes.push(nova.write(metric, value, timestamp).catch(report));
        if (metric !== "refused") expected[`${metric} ${timestamp}`] = String(value);
      }
      if (random(5) === 0) await sleep(random(3));
    }
    await nova.close().catch(report);
    await Promise.all(writes);
    deepStrictEqual(server.stored, expected, `round ${round}`);
    deepStrictEqual(reported.sort(), refused.sort(), `round ${round}`);
  }
});
