// Starts the whole server with empty data and uses it as people and programs would.
//
//   node --test nova-console/server/test/console.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import {
  existsSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { gzipSync } from "node:zlib";
import { fakeClaude } from "./fake-claude.mjs";
import { fakeGithub } from "./fake-github.mjs";
import { startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-console-"));
const origin = "http://127.0.0.1:4477";
/** The website has another address and passes requests on. Here, the test does that. */
const website = "http://localhost:4476";
let github,
  claude,
  postgres,
  server,
  log = "";

async function startConsole() {
  server = await startServer({
    port: 4477,
    webUrl: website,
    databaseUrl: postgres.url,
    data,
    githubPort: 4478,
    settings: {
      ANTHROPIC_API_KEY: "test-claude",
      ANTHROPIC_URL: "http://127.0.0.1:4479",
    },
    log: (text) => (log += text),
  }).catch((error) => assert.fail(`${error.message}\n${log}`));
}

/** Fails with what the console wrote to its log about a mistake of its own. The answer never says what it was. */
async function explain(what) {
  await sleep(200); // The line can still be on its way.
  const lines = log.split("\n").filter((line) => /WARN|ERROR/.test(line));
  assert.fail(`${what}\n${lines.slice(-20).join("\n")}`);
}

async function stopConsole() {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill("SIGTERM");
  await once(server, "exit");
}

before(async () => {
  github = await fakeGithub(4478);
  claude = await fakeClaude(4479);
  postgres = startPostgres(data, 5477);
  await startConsole();
});

after(async () => {
  await stopConsole();
  github?.close();
  github?.closeAllConnections();
  claude?.close();
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

const cookieOf = (answer, name) =>
  answer.headers
    .getSetCookie()
    .find((cookie) => cookie.startsWith(`${name}=`))
    ?.split(";")[0];

/** Signs in and returns a function that asks the console's own API as this person. */
async function signIn(account) {
  github.next = account;
  const started = await fetch(`${origin}/auth/github`, { redirect: "manual" });
  const signingIn = cookieOf(started, "nova_signing_in");
  const atGithub = await fetch(started.headers.get("location"), {
    redirect: "manual",
  });
  assert.ok(
    atGithub.headers
      .get("location")
      .startsWith(`${website}/auth/github/callback?`),
  );
  const back = atGithub.headers.get("location").replace(website, origin);
  const finished = await fetch(back, {
    redirect: "manual",
    headers: { cookie: signingIn },
  });
  assert.equal(finished.headers.get("location"), `${website}/app`);
  const cookie = cookieOf(finished, "nova_session");
  const ask = async (method, path, body, headers = {}) => {
    const answer = await fetch(`${origin}/api${path}`, {
      method,
      headers: {
        cookie,
        origin: website,
        "content-type": "application/json",
        ...headers,
      },
      body: body && (body instanceof Uint8Array ? body : JSON.stringify(body)),
    });
    const text = await answer.text();
    if (answer.status === 500) await explain(`${method} ${path}: ${text}`);
    return { status: answer.status, body: text && JSON.parse(text) };
  };
  return Object.assign(ask, { back, signingIn, cookie });
}

async function api(path, key, body) {
  const answer = await fetch(`${origin}/v1/${path}`, {
    method: "POST",
    headers: {
      authorization: `Bearer ${key}`,
      "content-type": "application/json",
    },
    body: JSON.stringify(body),
  });
  if (answer.status === 500) await explain(`${path}: ${await answer.text()}`);
  return { status: answer.status, body: await answer.json() };
}

const codeOf = ({ status, body }) => [status, body.error?.code];
let ada, bola, shop, key;

test("people sign in with GitHub, and only with an answer that belongs to them", async () => {
  ada = await signIn(1);
  bola = await signIn(2);
  assert.deepEqual((await ada("GET", "/session")).body.user.name, "Ada Obi");
  assert.equal((await bola("GET", "/session")).body.user.login, "bola");
  // The same address again, then without the cookie, and with another state.
  for (const [address, cookie] of [
    [ada.back, ada.signingIn],
    [ada.back, ""],
    [ada.back + "x", ada.signingIn],
  ]) {
    const answer = await fetch(address, {
      redirect: "manual",
      headers: { cookie },
    });
    assert.match(answer.headers.get("location"), /\/signin\?error=/);
    assert.equal(cookieOf(answer, "nova_session"), undefined);
  }
  assert.equal((await fetch(`${origin}/api/databases`)).status, 401);
});

test("a new database stores and answers", async () => {
  const created = await ada("POST", "/databases", { name: " Café " });
  assert.equal(created.status, 201, JSON.stringify(created));
  ({ database: shop, key } = created.body);
  assert.deepEqual([shop.name, shop.state], ["Café", "running"]);
  const points = [20, 22, 24].map((value, index) => ({
    metric: "temperature",
    labels: { room: 'the "big" room' },
    time: Date.now() - index * 60_000,
    value,
  }));
  assert.deepEqual((await api("write", key, { points })).body, { written: 3 });
  assert.deepEqual(
    (await api("write", key, { metric: "visitors", value: 7 })).body,
    { written: 1 },
  );

  const average = await api("query", key, {
    metric: "temperature",
    from: "-1h",
    show: "avg",
    by: ["room"],
  });
  assert.deepEqual(average.body.series[0].points[0][1], 22);
  assert.deepEqual(average.body.series[0].labels, [["room", 'the "big" room']]);
  const typed = await api("query", key, {
    command: "QUERY visitors -1h now LAST 1",
  });
  assert.equal(typed.body.series[0].points[0][1], 7);

  const metrics = (await ada("GET", `/databases/${shop.id}/metrics`)).body
    .metrics;
  assert.deepEqual(
    metrics.map((metric) => metric.name),
    ["temperature", "visitors"],
  );
  const labels = await ada(
    "GET",
    `/databases/${shop.id}/metrics/temperature/labels`,
  );
  assert.deepEqual(labels.body, [
    { name: "room", values: ['the "big" room'], has_more: false },
  ]);
  assert.equal((await ada("GET", "/databases")).body[0].stats.points, 4);
});

test("mistakes are explained", async () => {
  const write = async (point) => codeOf(await api("write", key, point));
  assert.deepEqual(await write({ metric: "bad name", value: 1 }), [
    400,
    "INVALID_METRIC",
  ]);
  assert.deepEqual(
    await write({ metric: "a", labels: { "": "d" }, value: 1 }),
    [400, "INVALID_LABELS"],
  );
  assert.deepEqual(
    await write({ metric: "a", labels: { __name__: "d" }, value: 1 }),
    [400, "INVALID_LABELS"],
  );
  assert.deepEqual(await write({ metric: "a", value: "1" }), [
    400,
    "INVALID_REQUEST",
  ]);
  assert.deepEqual(
    await write({ metric: "a", time: 1_700_000_000, value: 1 }),
    [400, "TIME_TOO_OLD"],
  );
  assert.deepEqual(
    await write({ metric: "a", time: Date.now() * 2, value: 1 }),
    [400, "TIME_IN_FUTURE"],
  );
  const many = Array.from({ length: 5001 }, () => ({ metric: "a", value: 1 }));
  assert.deepEqual(await write({ points: many }), [413, "TOO_MANY_POINTS"]);
  // Also if the request can't be read at all.
  const post = async (type, body) => {
    const answer = await fetch(`${origin}/v1/write`, {
      method: "POST",
      headers: { authorization: `Bearer ${key}`, ...type },
      body,
    });
    return [answer.status, (await answer.json()).error.code];
  };
  const json = { "content-type": "application/json" };
  assert.deepEqual(await post(json, "{"), [400, "INVALID_REQUEST"]);
  assert.deepEqual(await post({}, "{}"), [415, "INVALID_REQUEST"]);
  assert.deepEqual(await post(json, " ".repeat(4 * 1024 * 1024 + 1)), [
    413,
    "INVALID_REQUEST",
  ]);
  const unclear = await api("write", key, { metric: "a", time: 1.5, value: 1 });
  assert.equal(unclear.status, 400);
  assert.match(unclear.body.error.message, /whole number of milliseconds/);
  assert.deepEqual(
    codeOf(await api("query", key, { metric: "a", show: "last", every: "1m" })),
    [400, "INVALID_REQUEST"],
  );
  assert.deepEqual(codeOf(await api("query", key, { metric: "a", by: [] })), [
    400,
    "INVALID_REQUEST",
  ]);
  const ask = async (command) => codeOf(await api("query", key, { command }));
  assert.deepEqual(await ask("WRITE a now 1"), [400, "INVALID_REQUEST"]);
  assert.deepEqual(await ask("RETENTION SET a 1d"), [400, "INVALID_REQUEST"]);
  assert.deepEqual(await ask("DELETE a ALL"), [400, "INVALID_REQUEST"]);
  assert.deepEqual(await ask("PING\nWRITE a 1 1"), [400, "INVALID_REQUEST"]);
  assert.deepEqual(await ask("AUTH x"), [400, "UNKNOWN_COMMAND"]);
});

test("nobody reaches the databases of others", async () => {
  const path = `/databases/${shop.id}`;
  for (const [method, rest, body] of [
    ["GET", ""],
    ["PATCH", "", { name: "x" }],
    ["DELETE", ""],
    ["POST", "/start"],
    ["POST", "/stop"],
    ["POST", "/sample"],
    ["GET", "/metrics"],
    ["GET", "/metrics/temperature/labels"],
    ["GET", "/overview?range=1h"],
    ["POST", "/query", { metric: "temperature" }],
    ["POST", "/command", { command: "INFO" }],
    ["GET", "/keys"],
    ["POST", "/keys", { name: "x", can_read: true, can_write: true }],
  ]) {
    assert.equal(
      (await bola(method, path + rest, body)).status,
      404,
      `${method} ${rest}`,
    );
  }
  const [adasKey] = (await ada("GET", `${path}/keys`)).body;
  assert.equal(
    (await bola("DELETE", `${path}/keys/${adasKey.id}`)).status,
    404,
  );
  // The console's own database isn't anybody's.
  assert.equal(
    (await ada("GET", "/databases/00000000-0000-0000-0000-000000000000"))
      .status,
    404,
  );
});

test("another website can't use somebody's cookie", async () => {
  const answer = await ada("DELETE", `/databases/${shop.id}`, undefined, {
    origin: "https://evil.example",
  });
  assert.deepEqual(codeOf(answer), [403, "WRONG_ORIGIN"]);
  // Only the demo can be read by other websites.
  const allows = async (path) =>
    (await fetch(origin + path)).headers.get("access-control-allow-origin");
  assert.deepEqual(
    [
      await allows("/demo"),
      await allows("/api/session"),
      await allows("/v1/query"),
    ],
    ["*", null, null],
  );
});

/** Opens the stream of new points. `until` waits for a number of them. */
async function watch(path, headers) {
  const socket = new WebSocket(`${origin.replace("http", "ws")}/api${path}`, {
    headers,
  });
  const points = [];
  socket.addEventListener("message", (event) =>
    points.push(...JSON.parse(event.data).points),
  );
  const isOpen = await new Promise((resolve) => {
    socket.addEventListener("open", () => resolve(true));
    socket.addEventListener("error", () => resolve(false));
    socket.addEventListener("close", () => resolve(false));
  });
  const until = async (count) => {
    for (let tries = 0; tries < 100 && points.length < count; tries++)
      await sleep(50);
    return points;
  };
  return { isOpen, until, close: () => socket.close() };
}

test("new points arrive at once at those who watch", async () => {
  const path = `/databases/${shop.id}/live`,
    headers = { cookie: ada.cookie, origin: website };
  const all = await watch(path, headers),
    one = await watch(`${path}?metric=visitors`, headers);
  assert.deepEqual([all.isOpen, one.isOpen], [true, true]);
  const time = Date.now() - 1000;
  await api("write", key, {
    points: [
      { metric: "temperature", labels: { room: "hall" }, time, value: 19.5 },
      { metric: "visitors", time, value: 8 },
    ],
  });
  const visitors = {
    key: "visitors",
    metric: "visitors",
    labels: [],
    time,
    value: 8,
  };
  assert.deepEqual(await all.until(2), [
    {
      key: 'temperature{room="hall"}',
      metric: "temperature",
      labels: [["room", "hall"]],
      time,
      value: 19.5,
    },
    visitors,
  ]);
  assert.deepEqual(await one.until(1), [visitors]);
  all.close();
  one.close();
  // Nobody else can watch, also not with another website in somebody's browser.
  for (const wrong of [
    { origin: website },
    { cookie: bola.cookie, origin: website },
    { cookie: ada.cookie, origin: "https://evil.example" },
  ]) {
    assert.equal((await watch(path, wrong)).isOpen, false);
  }
});

test("the assistant writes commands that can run, and only those that read", async () => {
  // It answers in the background, and the website asks for the result.
  const ask = async (text) => {
    const started = await ada("POST", `/databases/${shop.id}/assistant`, {
      turns: [{ is_person: true, text }],
      result: "nothing",
      clock: "noon",
    });
    if (started.status !== 202) return started;
    for (;;) {
      const path = `/jobs/${started.body.job}`;
      const { status, body } = await ada("GET", path);
      if (body.state !== "running") return { status, body: body.result ?? body };
      assert.equal((await bola("GET", path)).status, 404);
      await sleep(20);
    }
  };
  const answer = {
    reply: "Here it is.",
    command: "QUERY visitors -1h now LAST 1",
    view: "table",
    next: ["And yesterday?"],
  };
  claude.answers = [answer];
  const first = await ask("How many visitors are there?");
  assert.deepEqual(first, { status: 200, body: { ...answer, left: 39 } });
  const [{ address, headers, body }] = claude.asked;
  assert.deepEqual(
    [address, headers["x-api-key"], body.model],
    ["/v1/messages", "test-claude", "claude-sonnet-5-5"],
  );
  assert.match(
    body.messages.at(-1).content,
    /visitors \(1 series\)[^]*How many visitors are there\?$/,
  );

  // What can't run goes back once. If that doesn't help, no command is better than a wrong one.
  claude.answers = [{ ...answer, command: "SELECT 1" }, answer];
  assert.equal((await ask("Again")).body.command, answer.command);
  claude.answers = [
    { ...answer, command: "WRITE visitors now 1" },
    { ...answer, command: "WRITE visitors now 1" },
  ];
  assert.equal((await ask("Write something")).body.command, null);

  // A question without an answer doesn't count.
  claude.answers = [];
  assert.deepEqual(codeOf(await ask("Are you there?")), [
    503,
    "ASSISTANT_UNAVAILABLE",
  ]);
  claude.answers = [answer];
  assert.equal((await ask("And now?")).body.left, 36);
  assert.equal(
    (
      await bola("POST", `/databases/${shop.id}/assistant`, {
        turns: [{ is_person: true, text: "Hello" }],
      })
    ).status,
    404,
  );
});

test("points can be imported in the console", async () => {
  const time = Date.now() - 60_000;
  const path = `/databases/${shop.id}/points`;
  const file = {
    series: ["north", "south"].map((door) => ({
      metric: "imported",
      labels: { door },
    })),
    points: [
      [0, time, 1],
      [1, time, 2],
    ],
  };
  assert.deepEqual(await ada("POST", path, file), {
    status: 200,
    body: { written: 2 },
  });
  assert.deepEqual(
    codeOf(await ada("POST", path, { ...file, points: [[0, 1, 1]] })),
    [400, "TIME_TOO_OLD"],
  );
  assert.deepEqual(
    codeOf(await ada("POST", path, { ...file, points: [[2, time, 1]] })),
    [400, "INVALID_REQUEST"],
  );
  assert.equal((await bola("POST", path, file)).status, 404);

  // Browsers send them compressed. What counts is the size after that.
  const small = (text) =>
    ada("POST", path, gzipSync(text), { "content-encoding": "gzip" });
  assert.deepEqual(await small(JSON.stringify(file)), {
    status: 200,
    body: { written: 2 },
  });
  assert.deepEqual(codeOf(await small(" ".repeat(4 * 1024 * 1024 + 1))), [
    413,
    "INVALID_REQUEST",
  ]);

  const table = await api("query", key, {
    metric: "imported",
    show: "max",
    every: "auto",
    format: "table",
  });
  assert.deepEqual(
    table.body.map(({ series, door, value }) => [series, door, value]),
    [
      ["north", "north", 1],
      ["south", "south", 2],
    ],
  );
  assert.equal(
    (await api("query", key, { metric: "imported", format: "csv" })).status,
    400,
  );
});

test("queries can be saved, and only those that read", async () => {
  const path = `/databases/${shop.id}/saved`;
  assert.equal(
    (
      await ada("POST", path, {
        name: "Doors",
        command: "QUERY imported -1h now",
      })
    ).status,
    204,
  );
  assert.equal(
    (
      await ada("POST", path, {
        name: "Doors",
        command: "QUERY imported -2h now",
      })
    ).status,
    204,
  );
  assert.equal(
    (await ada("POST", path, { name: "Bad", command: "WRITE a now 1" })).status,
    400,
  );
  const { body } = await ada("GET", path);
  assert.deepEqual(
    body.map(({ name, command }) => [name, command]),
    [["Doors", "QUERY imported -2h now"]],
  );
  assert.equal((await bola("GET", path)).status, 404);
  assert.equal((await ada("DELETE", `${path}/${body[0].id}`)).status, 204);
  assert.deepEqual((await ada("GET", path)).body, []);
});

test("a dashboard answers all of its charts, also if one of them fails", async () => {
  const path = `/databases/${shop.id}/dashboards`;
  const chart = (command) => ({
    title: "Doors",
    command,
    view: "chart",
    is_wide: false,
  });
  const charts = [
    chart("QUERY imported -1h now MAX EVERY 1m"),
    chart("RANGE imported -1h now"),
    chart("TOP METRICS"),
  ];
  const {
    status,
    body: { id },
  } = await ada("POST", path, { name: "Shop", charts });
  assert.equal(status, 201);
  assert.deepEqual((await ada("GET", path)).body, [
    { id, name: "Shop", charts },
  ]);

  const { body: answers } = await ada("GET", `${path}/${id}/answers`);
  assert.deepEqual(
    answers.map(({ command }) => command),
    charts.map(({ command }) => command),
  );
  assert.equal(answers[0].answer.series.length, 2);
  assert.equal(answers[2].answer.kind, "counts");
  // Steps of a minute would be too fine for a week.
  const week = (await ada("GET", `${path}/${id}/answers?range=7d`)).body[0]
    .answer;
  const [, from, to, every] = week.command
    .match(/ (\d+) (\d+) MAX EVERY (\d+)/)
    .map(Number);
  assert.deepEqual([to - from, every], [7 * 86_400_000, 3_600_000]);
  assert.equal(
    (await ada("GET", `${path}/${id}/answers?range=long`)).status,
    400,
  );

  assert.equal(
    (
      await ada("PUT", `${path}/${id}`, {
        name: "Doors",
        charts: [charts[1], charts[0]],
      })
    ).status,
    204,
  );
  assert.equal(
    (
      await ada("PUT", `${path}/${id}`, {
        name: "Doors",
        charts: [chart("FLUSH")],
      })
    ).status,
    400,
  );
  assert.equal(
    (await bola("PUT", `${path}/${id}`, { name: "Mine", charts: [] })).status,
    404,
  );
  assert.deepEqual((await ada("GET", path)).body, [
    { id, name: "Doors", charts: [charts[1], charts[0]] },
  ]);
  const more = await Promise.all(
    Array.from({ length: 10 }, () =>
      ada("POST", path, { name: "More", charts: [] }),
    ),
  );
  assert.ok(more.some((answer) => answer.status === 409));
  assert.equal((await ada("DELETE", `${path}/${id}`)).status, 204);
  assert.equal((await ada("GET", `${path}/${id}/answers`)).status, 404);
});

test("keys can be limited and deleted", async () => {
  const path = `/databases/${shop.id}/keys`;
  const create = async (can_read, can_write) =>
    (await ada("POST", path, { name: "limited", can_read, can_write })).body
      .key;
  const [reader, writer] = [
    await create(true, false),
    await create(false, true),
  ];
  assert.deepEqual(
    codeOf(await api("write", reader, { metric: "a", value: 1 })),
    [403, "NOT_ALLOWED"],
  );
  assert.equal(
    (await api("query", reader, { metric: "visitors" })).status,
    200,
  );
  assert.deepEqual(codeOf(await api("query", writer, { metric: "visitors" })), [
    403,
    "NOT_ALLOWED",
  ]);
  const keys = (await ada("GET", path)).body;
  assert.equal(JSON.stringify(keys).includes(reader), false);
  assert.equal((await ada("DELETE", `${path}/${keys[1].id}`)).status, 204);
  assert.deepEqual(codeOf(await api("query", reader, { metric: "visitors" })), [
    401,
    "INVALID_KEY",
  ]);
  assert.deepEqual(codeOf(await api("query", "nova_wrong", {})), [
    401,
    "INVALID_KEY",
  ]);
});

test("a database can be filled with sample data", async () => {
  assert.equal((await ada("POST", `/databases/${shop.id}/sample`)).status, 202);
  let stats;
  for (let tries = 0; tries < 50 && !(stats?.points > 15_000); tries++) {
    await sleep(200);
    ({ stats } = (await ada("GET", `/databases/${shop.id}`)).body);
  }
  assert.ok(stats.points > 15_000, JSON.stringify(stats));
  // The latest points are written last.
  let recent;
  for (let tries = 0; tries < 50; tries++) {
    recent = await ada("POST", `/databases/${shop.id}/query`, {
      metric: "visitors",
      from: "-5m",
      show: "count",
    });
    if (recent.body.series?.[0]?.points[0]?.[1] > 140) break;
    await sleep(200);
  }
  assert.ok(
    recent.body.series[0].points[0][1] > 140,
    JSON.stringify(recent.body),
  );
  const overview = async () =>
    (await ada("GET", `/databases/${shop.id}/overview?range=1h`)).body;
  const total = ({ written }) =>
    written.reduce((sum, [, value]) => sum + value, 0);
  // They are counted every few seconds, and those of earlier tests can be there already.
  for (let tries = 0; tries < 40 && total(await overview()) <= 15_000; tries++)
    await sleep(250);
  const {
    written,
    recent: minutes,
    asked,
    answer_us,
    slowest_us,
    metrics,
    from,
    to,
    width,
  } = await overview();
  assert.ok(written.reduce((sum, [, value]) => sum + value, 0) > 15_000);
  assert.ok(
    minutes.length <= 5 &&
      minutes.every(([time]) => time % 60_000 === 0 && time + 60_000 <= to),
    JSON.stringify(minutes),
  );
  assert.ok(asked.length && answer_us.length && slowest_us.length);
  const rooms = metrics.find(({ name }) => name === "temperature");
  const sampled = rooms.lines.filter(({ labels }) =>
    ["cellar", "dining", "kitchen"].includes(labels[0][1]),
  );
  assert.equal(
    sampled.length,
    3,
    JSON.stringify(rooms.lines.map(({ labels }) => labels)),
  );
  assert.ok(
    sampled.every(
      ({ points, latest }) => points.length > 55 && latest[0] > to - 60_000,
    ),
  );
  assert.ok(
    rooms.counts.every(
      ([time, count]) => time >= from && time % width === 0 && count >= 3,
    ),
    JSON.stringify(rooms.counts),
  );
  assert.ok(metrics.find(({ name }) => name === "web.requests_total").is_rate);
  assert.deepEqual(
    metrics.find(({ name }) => name === "power_watts").health.reporting,
    3,
  );
  assert.equal(
    (await ada("GET", `/databases/${shop.id}/overview?range=2h`)).status,
    400,
  );
});

test("the demo is open to everybody", async () => {
  const demo = await (await fetch(`${origin}/demo`)).json();
  assert.ok(demo.points.length > 850, String(demo.points.length));
  await sleep(1000);
  const later = await (await fetch(`${origin}/demo`)).json();
  assert.ok(later.points.at(-1)[0] > demo.points.at(-1)[0]);
  const ask = async (query) => {
    const answer = await fetch(`${origin}/demo/ask?${query}`);
    return { status: answer.status, body: await answer.json() };
  };
  const rooms = await ask("metric=temperature&show=max&by=room&range=6h");
  assert.deepEqual(
    rooms.body.series.map((series) => series.labels[0][1]),
    ["cellar", "dining", "kitchen"],
  );
  assert.ok(rooms.body.series[0].points.length > 60);
  // The console's own numbers are in the same database, so nothing else can be asked.
  for (const query of [
    "metric=console.points&show=sum&range=6h",
    "metric=temperature&show=avg&by=database&range=6h",
  ]) {
    assert.equal((await ask(query)).status, 400);
  }
});

test("a database that crashes comes back with its data", async () => {
  const pid = Number(
    readFileSync(join(data, "databases", shop.id, "pid"), "utf8"),
  );
  const before = (
    await api("query", key, {
      command: 'QUERY temperature{room=~".*big.*"} -1h now COUNT',
    })
  ).body;
  process.kill(pid, "SIGKILL");
  let answer;
  for (let tries = 0; tries < 50; tries++) {
    await sleep(100);
    answer = await api("query", key, {
      command: 'QUERY temperature{room=~".*big.*"} -1h now COUNT',
    });
    if (answer.status === 200) break;
  }
  assert.deepEqual(
    answer.body.series?.[0].points[0][1],
    before.series[0].points[0][1],
  );
});

test("a stopped database refuses requests until it is started", async () => {
  assert.equal((await ada("POST", `/databases/${shop.id}/stop`)).status, 204);
  assert.equal(
    (await ada("GET", `/databases/${shop.id}`)).body.state,
    "stopped",
  );
  assert.deepEqual(codeOf(await api("query", key, { metric: "visitors" })), [
    503,
    "DATABASE_UNAVAILABLE",
  ]);
  assert.equal((await ada("POST", `/databases/${shop.id}/start`)).status, 204);
  assert.equal((await api("query", key, { metric: "visitors" })).status, 200);
});

test("everything is still there after the console stops, also if it was killed", async () => {
  await stopConsole();
  assert.equal(processes(), "");
  await startConsole();
  await running();
  server.kill("SIGKILL");
  await once(server, "exit");
  await startConsole();
  await running();
  assert.equal(
    (await api("query", key, { metric: "visitors", show: "last" })).body.series
      .length,
    1,
  );
  assert.equal(processes().trim().split("\n").length, 2);
});

const processes = () => {
  try {
    return execFileSync(
      "pgrep",
      ["-f", `nova-server.*${data.split("/").pop()}`],
      { encoding: "utf8" },
    );
  } catch {
    return "";
  }
};

async function running() {
  for (let tries = 0; tries < 100; tries++) {
    if ((await ada("GET", `/databases/${shop.id}`)).body.state === "running")
      return;
    await sleep(100);
  }
  assert.fail(log);
}

test("there is a limit on databases, also for requests at the same time", async () => {
  const answers = await Promise.all(
    [1, 2, 3, 4, 5].map((name) =>
      bola("POST", "/databases", { name: `${name}` }),
    ),
  );
  assert.deepEqual(
    answers.map((answer) => answer.status).sort(),
    [201, 201, 201, 409, 409],
  );
  const states = answers.flatMap(({ body }) => body.database?.state ?? []);
  if (states.some((state) => state !== "running")) await explain(`${states}`);
});

test("requests that come too fast are slowed down", async () => {
  const [{ id }] = (await bola("GET", "/databases")).body;
  const made = await bola("POST", `/databases/${id}/keys`, {
    name: "fast",
    can_read: true,
    can_write: true,
  });
  // Not all at once: macOS lets 128 connections wait for a program that is busy, and refuses more.
  const answers = [];
  const ask = async () => {
    for (let count = 0; count < 2; count++)
      answers.push(await api("query", made.body.key, { metric: "a" }));
  };
  await Promise.all(Array.from({ length: 100 }, ask));
  assert.equal(answers.length, 200);
  assert.ok(answers.some((answer) => answer.status === 429));
  assert.ok(answers.every((answer) => [200, 429].includes(answer.status)));
});

test("an alert fires for each series, however long its name is", async () => {
  // Random, because Postgres would make anything else short enough for its indexes.
  const long = randomBytes(5000).toString("hex"),
    path = `/databases/${shop.id}/alerts`;
  const points = [long, "short", "line\nbreak"].map((name) => ({
    metric: "waiting",
    labels: { name },
    value: 5,
  }));
  assert.deepEqual((await api("write", key, { points })).body, { written: 3 });
  const made = await ada("POST", path, {
    name: "Too many",
    selector: "waiting",
    function: "last",
    window_ms: 3_600_000,
    condition: "above",
    threshold: 1,
    for_ms: 0,
    channel_ids: [],
    is_enabled: true,
  });
  assert.equal(made.status, 201, JSON.stringify(made));
  // Every rule is checked once a minute.
  let states = [];
  for (let tries = 0; tries < 140 && !states.length; tries++) {
    await sleep(500);
    ({ states } = (await ada("GET", path)).body.alerts[0]);
  }
  assert.deepEqual(
    states.map(({ series, is_firing }) => [series, is_firing]).sort(),
    [long, "short", "line\\nbreak"]
      .map((name) => [`waiting{name="${name}"}`, true])
      .sort(),
    log,
  );
});

test("a deleted database is gone with its files and keys", async () => {
  assert.equal((await ada("DELETE", `/databases/${shop.id}`)).status, 204);
  assert.deepEqual(codeOf(await api("query", key, { metric: "visitors" })), [
    401,
    "INVALID_KEY",
  ]);
  assert.equal(existsSync(join(data, "databases", shop.id)), false);
  assert.equal(readdirSync(join(data, "databases")).length, 4);
});

test("signing out ends the session", async () => {
  assert.equal((await ada("DELETE", "/session")).status, 204);
  assert.equal((await ada("GET", "/databases")).status, 401);
  assert.equal((await ada("GET", "/session")).body.user, null);
});
