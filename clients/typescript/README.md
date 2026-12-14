# Nova from TypeScript and JavaScript

Use [node-redis](https://github.com/redis/node-redis), the usual Redis client:

```bash
npm install redis
```

This program needs a Nova server on port 7422 ([how to start one](../../README.md#quick-start)):

```typescript
import { createClient } from "redis";

const nova = createClient({ url: "redis://localhost:7422" });
// The client connects again by itself. Without this line, a lost connection ends the program.
nova.on("error", (error) => console.error("connection:", error.message));
await nova.connect();

// A series is a name with labels. Times are in milliseconds since 1970.
const kitchen = 'temperature{room="kitchen"}';
const cellar = 'temperature{room="cellar"}';
const minute = 60_000;
const day = Math.floor(Date.now() / 86_400_000) * 86_400_000; // Midnight today, in UTC.
const end = day + 60 * minute - 1; // The end of the first hour.

// Write a point. The series doesn't have to exist.
await nova.ts.add(kitchen, day, 20);

// Write several points in one command.
await nova.ts.mAdd([
  { key: kitchen, timestamp: day + minute, value: 21 },
  { key: kitchen, timestamp: day + 2 * minute, value: 25 },
  { key: cellar, timestamp: day, value: 12 },
]);

// Write thousands of points. The client sends together what you ask for at the same time.
const seconds = Array.from({ length: 3600 }, (_, second) => second);
await Promise.all(seconds.map((second) => nova.ts.add("clicks", day + second * 1000, 2)));

// Read a range, averages per hour, and sums per half an hour.
const values = (points: { value: number }[]) => points.map((point) => point.value);
console.log("kitchen", values(await nova.ts.range(kitchen, day, end)));
console.log("average", values(await nova.ts.range(kitchen, day, end, {
  AGGREGATION: { type: "AVG", timeBucket: 60 * minute },
})));
console.log("clicks", values(await nova.ts.range("clicks", day, end, {
  AGGREGATION: { type: "SUM", timeBucket: 30 * minute },
})));

// Find series by label.
for (const [name, { sample }] of Object.entries(await nova.ts.mGet("room=(kitchen,cellar)"))) {
  console.log("newest", name, sample?.value);
}

// Use Nova's own commands. All words have to be text. This one combines all rooms.
const answer = await nova.sendCommand(
  ["QUERY", "temperature", String(day), String(end), "MAX", "COMBINED"]);
console.log("warmest", String(answer).split(" ").at(-1));

// Keep temperatures for 30 days.
await nova.sendCommand(["RETENTION", "SET", "temperature", "30d"]);

// An error of the server rejects the promise.
try {
  await nova.ts.get('temperature{room="attic"}');
} catch (error) {
  console.log("error", (error as Error).message);
}

await nova.close();
```

It prints:

```text
kitchen [ 20, 21, 25 ]
average [ 22 ]
clicks [ 3600, 3600 ]
newest temperature{room="cellar"} 12
newest temperature{room="kitchen"} 25
warmest 25
error ERR TSDB: the key does not exist
```

If you don't want to think about commands at all, there is also a [package of our own](package/README.md). It needs no knowledge of
Redis, writes in batches, and keeps points while the server is away.

## Good to know

- **Don't use `multi()` with `exec()`.** Nova has no transactions. `Promise.all`, as above, or `multi()` with
  `execAsPipeline()` sends many commands at once.
- **It is safe to write a point again.** The same time and value change nothing, and another value replaces the old
  one. When the connection is lost, the client connects again by itself, and commands wait until it has. Those
  that were already sent are rejected, and you can repeat them.
- **Send the time with every point** if you want that. With `"*"`, the server takes its present time, so writing
  again can add a second point.
- `ts.add` and `ts.create` take `LABELS` and `RETENTION`, as with Redis.

[REDIS.md](../../docs/REDIS.md) lists all commands, and what is different from Redis.
