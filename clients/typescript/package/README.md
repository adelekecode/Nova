# Nova for Node.js

[Nova](../../../README.md) is a small, fast database for measurements: how long a page took, how warm a room is, what something
costs. With this package, your program writes such numbers and asks questions about them, such as the average per hour. You don't
have to know any command of Nova.

- `await nova.write(…)` means that the number **is stored**.
- Numbers are sent in batches, wait while the server is away, and come back to you in an error if they can't be stored.
- Text from the people who use your app can't change a question.

> Nova is young and has no release yet. Don't use it for data that you can't afford to lose.

## Start

You need Node.js 22.18 or newer, and a Nova server on your computer ([how to start one](../../../README.md#quick-start)).

The package isn't published yet, so build it from the repository. This makes the file `nova-timeseries-0.1.0.tgz`:

```bash
npm ci --prefix clients/typescript/package
npm pack ./clients/typescript/package
```

In the directory of your program, install that file:

```bash
npm install path/to/nova-timeseries-0.1.0.tgz
```

This program writes how long some pages took to load, and asks what that means:

```typescript
import { connect, Nova, NotStored } from "nova-timeseries";

const nova = await connect("localhost:7422");

// A measurement has a name, labels that say what it is about, and a number. This one has the present time.
await nova.write("page.load", { page: "/about" }, 120);

// Others have a time of their own. This is a whole day, with one visit per minute.
const day = Date.UTC(2026, 0, 1);
const minute = 60_000;
const visits = Array.from({ length: 1440 }, (_, index) => ({
  metric: "page.load",
  labels: { page: index % 2 === 0 ? "/" : "/search" },
  value: (index % 2 === 0 ? 80 : 200) + Math.floor(index / 360), // Milliseconds. It gets slower.
  timestamp: day + index * minute,
}));
await nova.writeMany(visits);

// What was the average of one page, every six hours?
const search = nova.query("page.load", { page: "/search" }).between(day, day + 1440 * minute);
for (const { timestamp, value } of await search.average().every("6h").points()) {
  console.log("search", new Date(timestamp).toISOString(), value);
}

// What was the slowest visit to each page, in the last years?
for (const { labels, points } of await nova.query("page.load").last("5y").max().by("page")) {
  console.log("slowest", labels.page, points[0].value);
}
console.log("pages", await nova.values("page"));
await nova.close();

// If the server is away for too long, the error has what wasn't stored, so you can keep it.
const away = new Nova("localhost:1", { timeout: "1s" });
try {
  await away.write("page.load", { page: "/" }, 90);
} catch (error) {
  if (!(error instanceof NotStored)) throw error;
  console.log("not stored", error.points.length);
}
```

It prints:

```text
search 2026-01-01T00:00:00.000Z 200
search 2026-01-01T06:00:00.000Z 201
search 2026-01-01T12:00:00.000Z 202
search 2026-01-01T18:00:00.000Z 203
slowest / 83
slowest /about 120
slowest /search 203
pages [ '/', '/about', '/search' ]
not stored 1
```

## Write

```ts
await nova.write("temperature", 21.5);                                  // A name and a number
await nova.write("temperature", { room: "kitchen" }, 21.5);             // With labels
await nova.write("temperature", { room: "kitchen" }, 21.5, timestamp);  // With a time: a Date, or milliseconds since 1970
await nova.writeMany([{ metric: "temperature", labels: { room: "kitchen" }, value: 21.5, timestamp }]);
```

**`await` means stored.** Nova has then confirmed it, and it stays if Nova crashes. If the machine loses power, the numbers of
the last second can be lost, as with Redis. With [`durability = "group"`](../../../docs/OPERATIONS.md#durability) on the server,
they aren't: a number is then confirmed once it is on the disk, which takes some milliseconds.

Don't wait for one after the other if you have many: `write` sends together what you ask for at the same time, and `writeMany`
takes thousands at once.

In a web server, visitors shouldn't have to wait for this. Leave out `await`, but always look at errors:

```ts
nova.write("page.load", { page }, milliseconds).catch((error) => console.error("not recorded:", error.message));
```

Node ends a program that ignores the error of a promise.

### For very many, or for a device that is often offline

A writer collects numbers while your program goes on, and sends them ten times a second:

```ts
const writer = nova.writer();
writer.add("temperature", { room: "kitchen" }, 21.5); // Remembered, but not stored yet
await writer.flush();                                 // Everything so far is stored
await writer.close();                                 // The same, and the writer ends
```

`add` returns nothing, so there is nothing to wait for that would promise too much. Choose like this:

| | `await nova.write(…)` | `writer.add(…)` |
| --- | --- | --- |
| Means | Stored | Remembered. Stored once `flush` or `close` is done |
| You learn about an error | For each number | For all since the last `flush` |
| While the server is away | Tries for 30 seconds, then gives up | Tries for as long as the program runs |

To read a large file, for example, let the writer catch up now and then:

```ts
for await (const { time, value } of lines) {
  if (writer.isFull) await writer.flush();
  writer.add("power", value, time);
}
```

### When something goes wrong

Nothing is lost silently, unless your program ends in the middle:

| What happens | What becomes of numbers without a confirmation |
| --- | --- |
| The server is away, restarts, or has no more memory or disk space | They wait, and are sent again until it works. The pauses grow to 5 seconds |
| The server answers that it isn't the primary (`READ_ONLY` or `REPLACED`), or can't confirm that it still is (`NO_MAJORITY`) | The same, and each time on a new connection. See [Replicas](#replicas) |
| That takes longer than `timeout`, 30 seconds by default | `write` and `writeMany` throw `NotStored` and give up. `flush` throws it too, but its numbers still wait, and the writer goes on |
| The same with `close` | It throws `NotStored`, and the writer ends. The numbers are only in `error.points` |
| The server refuses some, for example because there are too many series | `NotStored` has exactly these. All others are stored. A writer reports them with the next `flush` or `close`, and until then `add` throws too |
| Memory is short on the machine of the server, and some would create a series (`MEMORY_SHORT`) | The same, so that the others don't wait for them. Write `error.points` again later |
| The password is wrong | `NotStored` at once. A writer tries again after 30 seconds |
| 100,000 numbers wait already (`maxWaiting`) | `write` and `add` throw `NotStored` at once, with the number that they didn't take. `writeMany` waits for room, unless the server is away |
| You call `nova.close()` | It waits for everything, also for writers. It throws `NotStored` with what they couldn't store in time |
| `process.exit()`, a crash, or a signal such as Ctrl-C | **They are lost** |

`NotStored` means that there is no confirmation. If the connection was lost at the wrong moment, the numbers can be stored anyway.
After `NO_MAJORITY` they may have been stored too: the message then says so, and `error.mayBeStored` is true. `error.points` is an
array for `writeMany`, and `error.cause` says why.

**Writing the same again is safe.** A number with the same name, labels, and time replaces the one before, so nothing is there
twice. This is why the package repeats batches, and you can write `error.points` again too. There is one exception: if another
program writes a different value for the same time meanwhile, or deletes it, then repeating brings back yours, and replaces the
newer value.

### Replicas

Nova's replication and automatic failover are still being worked on. Don't rely on them yet. This is what the package does
already:

- A server that isn't the primary refuses writes with `READ_ONLY` (`READONLY` in the Redis protocol, which is `READ_ONLY` here too),
  or with `REPLACED` if another server took over from it. A primary that can't reach a majority of the voters refuses them with
  `NO_MAJORITY`, and may have stored them anyway.
- After these answers, `write`, `writeMany`, and writers keep the numbers and send them again until `timeout`, like after a lost
  connection. Each time, they first open a new connection. Give `connect` an address that always leads to the primary, such as a
  name or a load balancer that asks the servers' [`/ready?role=primary`](../../../docs/OPERATIONS.md#monitoring), and the numbers reach the new
  primary once it has taken over.
- Other commands, such as `command("RETENTION SET ...")`, aren't sent again. They throw the `ServerError`, and the next command goes
  on a new connection.
- `connect` takes one address. Several are planned.

A program that should end properly does this:

```ts
process.on("SIGTERM", async () => {
  server.close(); // Yours, so that nothing new comes in.
  await nova.close().catch(keepForLater);
});
```

### Two numbers in the same millisecond

Nova keeps one number for each series and millisecond. If you write several without a time, the package gives each the next free
millisecond, so none of them disappears. **Different programs don't know of each other**, so give each a label of its own, such as
`{ instance: "web-1" }`, if they write the same things. For more than 1,000 numbers per second in one series, add them up first.

## Ask

A question is sent when you `await` it. It starts with a name, and with the labels you want:

```ts
const series = await nova.query("temperature", { room: "kitchen" }).last("24h").average().every("1h");
```

The answer has every series that fits, sorted by time:

```ts
[{ metric: "temperature", labels: { room: "kitchen" }, points: [{ timestamp: 1767225600000, value: 21.5 }] }]
```

| Which time | |
| --- | --- |
| `.last("24h")` | Up to now. The units are `ms`, `s`, `m`, `h`, `d`, `w`, and `y`, as in `"1h30m"` |
| `.between(start, end)` | Each is a `Date` or milliseconds. Both ends belong to it |
| neither | All of it |

| What you want to know | |
| --- | --- |
| nothing more | Every number |
| `.newest(1)`, `.oldest(5)` | The last or first numbers of each series |
| `.average()`, `.sum()`, `.min()`, `.max()`, `.count()` | One number for each series |
| `.rate()` | The increase per second of a counter, such as all requests since a start |
| `.every("1h")` | With one of these, a number for each hour. Hours without numbers are left out, and the first and last can be incomplete |
| `.by("room")`, `.combined()` | Puts series together: all with the same room, or all |

Add `.points()` at the end if you expect one series and only want its points: `await nova.query(…).newest(1).points()`.

If points that an answer needs can't be read on the server, it comes without them, and its `incomplete` lists the series
and the times in which points are missing: `(await nova.query("temperature").last("24h").max()).incomplete`. A sum or a
count over such a time can be too small. `.points()` doesn't say this.

Labels can have more than one value:

```ts
import { exists, matches, not, oneOf } from "nova-timeseries";

nova.query("requests", {
  region: oneOf("lagos", "accra"),
  host: not("web-01"),          // Also finds series without a host.
  path: matches("/api/.*"),     // A regular expression for the whole value.
  user: not(exists),
});
```

`nova.metrics()`, `nova.labels()`, `nova.values("room")`, and `nova.series("temperature")` say what is there, and `nova.retention()`
how long it is kept.

### Text from the people who use your app

You can use it as a label, in `write` and in `query`. It is always one value, whatever characters it has:

```ts
app.get("/chart", async (request, response) => {
  response.json(await nova.query("page.load", { page: request.query.page }).last("24h").average().every("1h"));
});
```

Anything that isn't a text or a number is refused, such as the objects that some web frameworks make of `?page[x]=`. **Don't put
such text into `matches`, `queryLine`, or `command`.** It also shouldn't choose the name of a metric or label, because
someone could then ask for any.

### Rollups and backups

These need the right `admin`. [COMMANDS.md](../../../docs/COMMANDS.md#rollups) describes them.

```ts
await nova.setRollup("temperature", "1m", { functions: ["MAX", "COUNT"], keep: "1y" }); // The largest value of each minute, for a year
console.log(await nova.rollups());
await nova.removeRollup("temperature:1m");

console.log(await nova.backup("2026-12-15")); // Waits until it is complete, at most 24 hours unless you give a timeout
console.log((await nova.backupStatus())["newest"]);
```

The server needs a directory for backups, as [OPERATIONS.md](../../../docs/OPERATIONS.md#backups) describes. If the connection is
lost, the backup goes on, and `backupStatus()` tells how it ended.

### The commands of Nova

`nova-cli` and this package ask in the same language. `String(query)` shows the line that is sent, and these take one:

```ts
await nova.queryLine('QUERY temperature{room="kitchen"} 0 1800000000000 AVG EVERY 3600000'); // Answers like nova.query()
await nova.command("RETENTION SET temperature 30d");                                         // Answers with text
```

So you can use everything that your server can do, even if this package is older. [COMMANDS.md](../../../docs/COMMANDS.md) describes
the commands. Times are in milliseconds here: only `nova-cli` understands `-1h` and `now`.

## Good to know

- `connect("localhost:7422", { password, timeout: "30s", queryTimeout: "70s" })` has all settings that most programs need. A server
  that you started with Docker has a password, in the file `.env`. If the server has several users, add `user`. The password isn't
  encrypted on its way, so keep Nova on a network that you trust.
- `connect` needs the server and throws an error after some seconds without it. `new Nova("localhost:7422")` doesn't, and connects when it
  has something to do.
- Your program needs one `Nova`, which all of it can share. It connects again by itself.
- A connection that does nothing doesn't keep your program running. Numbers that wait do.
- Reading tries again for 5 seconds while the server is away, and then throws `NotConnected`. Up to 4 questions run at once, and
  others wait.
- If Nova refuses something, the error is a `ServerError` with a `code`, such as `SCAN_LIMIT` or `READ_ONLY`. A wrong name, number, or time is a
  `RangeError` or a `TypeError`, before anything is sent.
- Names and values of labels can have any text, as in `{ "http route": "/cart" }`. A series has at most 256 labels, and its
  name and labels at most 12,288 bytes together, where each label counts two more.
- An older server may not know everything. The error is a `MissingFeature` then, which is also a `ServerError`, and says what is
  missing. To know before, look for one of the [features](../../../docs/COMMANDS.md#asking-what-a-server-can-do) in
  `(await nova.hello())?.features`.
- Labels with very many values, such as the id of a request, need much memory. Nova stops at 100,000 series for a name.
- Nova also understands the [usual client for Redis](../README.md). This package is easier if you only need time series.
