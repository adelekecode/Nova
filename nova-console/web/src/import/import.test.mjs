// How files become points. From nova-console/web:
//
//   node --test src/import/import.test.mjs
import assert from "node:assert/strict";
import { test } from "node:test";
import { fileNameOf, sheetOfSeries } from "../data/sheet.ts";
import { delimited } from "../data/texts.ts";
import { workbook } from "../data/xlsx.ts";
import {
  guess,
  missingIn,
  pointsOf,
  readNumber,
  readTime,
  requestsOf,
  summarize,
} from "./plan.ts";
import { FileProblem, openFile, readRows } from "./read.ts";

const ALL = { oldest: -Infinity, newest: Infinity };
const rolesOf = (plan) =>
  plan.columns.map(({ role, name }) =>
    role === "value" || role === "label" ? `${role} ${name}` : role,
  );
const points = (text, file, change = {}) => {
  const table = readRows(text),
    plan = { ...guess(table, file), isUtc: true, ...change };
  assert.equal(missingIn(plan), undefined);
  return [...pointsOf(table, plan)].map(
    ({ point, problem }) =>
      problem ?? [
        point.metric,
        point.labels,
        new Date(point.time).toISOString(),
        point.value,
      ],
  );
};

test("rows can have quotes, empty lines, and any usual separator", () => {
  assert.deepEqual(readRows('a,b\r\n"x, ""y""\nz",1\r\n\r\n2,'), {
    rows: [
      ["a", "b"],
      ['x, "y"\nz', "1"],
      ["2", ""],
    ],
    lines: [1, 2, 5],
    hasDecimalComma: false,
  });
  assert.deepEqual(readRows("﻿a;b\n1,5;2").rows, [
    ["a", "b"],
    ["1,5", "2"],
  ]);
  assert.deepEqual(readRows("sep=|\na|b,c\n").rows, [["a", "b,c"]]);
  assert.deepEqual(readRows("a\tb\n1\t2").rows, [
    ["a", "b"],
    ["1", "2"],
  ]);
});

test("numbers are read as they are written in different countries", () => {
  for (const [text, hasComma, value] of [
    ["21.5", false, 21.5],
    ["1,234.5", false, 1234.5],
    ["1.234,5", true, 1234.5],
    ["21,5", true, 21.5],
    ["−3", false, -3],
    ["1e3", false, 1000],
    ["true", false, 1],
    ["21,5", false, undefined],
    ["12 apples", false, undefined],
    ["", false, undefined],
  ]) {
    assert.equal(readNumber(text, hasComma), value, text);
  }
});

test("times are read in the form that was chosen", () => {
  const at = "2026-12-03T18:30:00.000Z";
  for (const [text, form] of [
    ["2026-12-03 18:30", "year"],
    ["2026-12-03T18:30:00Z", "year"],
    ["2026-12-03T19:30:00+01:00", "year"],
    ["2026/12/03 6:30 PM", "year"],
    ["3 Dec 2026 18:30", "year"],
    ["03.12.2026 18:30", "day"],
    ["12/3/26 6:30 pm", "month"],
    ["1796322600", "s"],
    ["1796322600000", "ms"],
    ["1796322600000000000", "ns"],
  ])
    assert.equal(new Date(readTime(text, form, true)).toISOString(), at, text);
  for (const [text, form] of [
    ["2026-02-30", "year"],
    ["31/12/2026", "month"],
    ["Room 2026", "year"],
    ["", "ms"],
    ["25:00", "year"],
  ])
    assert.equal(readTime(text, form, true), undefined, text);
});

test("the meaning of columns is guessed", () => {
  const rows = Array.from(
    { length: 20 },
    (_, index) =>
      `${index},2026-12-14 18:${10 + index},${index % 2 ? "hall" : "kitchen"},${20 + index / 10},${40 + index}`,
  );
  const table = readRows(
    `id,Time,Room,Temperature (°C),Humidity %\n${rows.join("\n")}`,
  );
  const plan = guess(table, "home.csv");
  assert.deepEqual(rolesOf(plan), [
    "none",
    "time",
    "label room",
    "value temperature_c",
    "value humidity_percent",
  ]);
  const { points, series, metrics, problems } = summarize(table, plan, ALL);
  assert.deepEqual(
    [points, series, metrics, problems],
    [40, 4, ["temperature_c", "humidity_percent"], []],
  );
});

test("a file without names, with commas in its numbers, or with the date apart still works", () => {
  const rows = ["21,5", "n/a", "x", "22,5", "23,5", "24,5", "25,5"].map(
    (value, index) => `31.12.2026;18:3${index};${value}`,
  );
  const at = (minute, value) => [
    "living_room",
    {},
    `2026-12-31T18:3${minute}:00.000Z`,
    value,
  ];
  assert.deepEqual(points(rows.join("\n"), "Living room.csv"), [
    at(0, 21.5),
    "value",
    at(3, 22.5),
    at(4, 23.5),
    at(5, 24.5),
    at(6, 25.5),
  ]);
});

test("a metric can have a column, as in files that were exported here", () => {
  const rows = [
    "2026-12-14T18:00:00.000Z,cpu,a,1",
    "2026-12-14T18:00:00.000Z,memory,b,2",
    "soon,memory,b,2",
  ];
  assert.deepEqual(
    points(`time,metric,host,value\n${rows.join("\n")}`, "x.csv", {
      form: "year",
      columns: [
        ["time", "time"],
        ["metric", "metric"],
        ["label", "host"],
        ["value", "value"],
      ].map(([role, name]) => ({ role, name, hasComma: false })),
    }),
    [
      ["cpu", { host: "a" }, "2026-12-14T18:00:00.000Z", 1],
      ["memory", { host: "b" }, "2026-12-14T18:00:00.000Z", 2],
      "time",
    ],
  );
});

test("Excel files keep their times, texts, and numbers", async () => {
  const time = Date.UTC(2026, 11, 14, 18, 30, 15);
  const columns = [
    { name: "time", kind: "time" },
    { name: "room", kind: "text" },
    { name: "value", kind: "number" },
  ];
  const blob = await workbook(columns, [
    { cells: [time, "a & b <c>", 21.5] },
    { cells: [time + 60_000, "hall", -3] },
  ]);
  const { sheets } = await openFile(new File([blob], "export.xlsx"));
  assert.equal(sheets.length, 1);
  const table = await sheets[0].read();
  assert.equal(guess(table, "export.xlsx").isUtc, true);
  assert.deepEqual(table.rows, [
    ["time (UTC)", "room", "value"],
    ["2026-12-14 18:30:15", "a & b <c>", "21.5"],
    ["2026-12-14 18:31:15", "hall", "-3"],
  ]);
  await assert.rejects(
    openFile(
      new File([new Uint8Array([0xd0, 0xcf, 0x11, 0xe0, 1])], "old.xls"),
    ),
    FileProblem,
  );
});

test("requests are small enough, and leave out what can't be stored", () => {
  const table = readRows(
    `time,value\n${Array.from({ length: 25 }, (_, index) => `${1_796_322_600_000 + index},${index}`).join("\n")}`,
  );
  const plan = guess(table, "a.csv");
  const allowed = { oldest: 1_796_322_600_005, newest: Infinity };
  assert.deepEqual(
    [...requestsOf(table, plan, allowed, 0, { points: 8, bytes: 1e6 })].map(
      ({ points }) => points,
    ),
    [8, 8, 4],
  );
  const small = [
    ...requestsOf(table, plan, allowed, 0, { points: 100, bytes: 500 }),
  ];
  assert.ok(
    small.length > 1 &&
      small.every(
        ({ body, points }) =>
          body.length < 500 && JSON.parse(body).points.length === points,
      ),
  );
  assert.equal(
    small.reduce((all, { points }) => all + points, 0),
    20,
  );

  const rooms = readRows(
    "time,room,value\n1796322600000,hall,1\n1796322600000,attic,2\n1796322660000,hall,3\n1796322660000,attic,4",
  );
  const [{ body }] = requestsOf(rooms, guess(rooms, "t.csv"), ALL, 0, {
    points: 100,
    bytes: 1e6,
  });
  assert.deepEqual(JSON.parse(body), {
    series: ["hall", "attic"].map((room) => ({
      metric: "t",
      labels: { room },
    })),
    points: [
      [0, 1796322600000, 1],
      [1, 1796322600000, 2],
      [0, 1796322660000, 3],
      [1, 1796322660000, 4],
    ],
  });
});

test("labels are only limited together", () => {
  const read = (rows) => {
    const table = { rows: [["time", "room", "floor", "value"], ...rows], lines: [] };
    const column = (role, name) => ({ role, name, hasComma: false });
    const columns = [
      column("time", "time"),
      column("label", "room"),
      column("label", "floor"),
      column("value", "cpu"),
    ];
    return [...pointsOf(table, { hasNames: true, columns, form: "ms", isUtc: true })];
  };
  const row = (room, floor) => ["1796322600000", room, floor, "1"];
  // "cpu", "room" and "floor" have 12 bytes, and each label counts two more.
  const most = 12_288 - 12 - 4;
  const [fits, tooLong, wide, tooWide, odd] = read([
    row("a".repeat(most - 1), "b"),
    row("a".repeat(most), "b"),
    row("\u20ac".repeat(Math.floor((most - 1) / 3)), "b"),
    row("\u20ac".repeat(Math.floor((most + 2) / 3)), "b"),
    row("two\nlines", ""),
  ]);
  assert.equal(fits.problem, undefined);
  assert.equal(tooLong.problem, "label");
  assert.equal(tooLong.text, "a".repeat(most));
  assert.equal(wide.problem, undefined);
  assert.equal(tooWide.problem, "label");
  assert.deepEqual(odd.point.labels, { room: "two\nlines" });
});

test("a label can have any name but none", () => {
  const text = "Time,service.name,Room No.,watts\n2026-12-01 10:00,shop,4,20\n2026-12-01 10:01,shop,4,21";
  const table = readRows(text), plan = guess(table, "x.csv");
  assert.equal(plan.columns[1].name, "service.name");
  const labels = (name) => ({ ...plan, isUtc: true, columns: plan.columns.map((column, at) => at === 2 ? { ...column, role: "label", name } : { ...column, role: at === 1 ? "none" : column.role }) });
  for (const name of ["room no.", 'a"b', "back\\slash", "9th", "Größe", "__proto__"]) {
    assert.equal(missingIn(labels(name)), undefined, name);
    const [{ body }] = requestsOf(table, labels(name), ALL, 0, { points: 10, bytes: 10_000 });
    assert.deepEqual(Object.entries(JSON.parse(body).series[0].labels), [[name, "4"]]);
  }
  assert.match(missingIn(labels("")), /a name/);
  assert.match(missingIn(labels("__name__")), /__name__/);
});

/** What comes back from a file that was exported from these series. */
const roundTrip = async (series, form, known) => {
  const { columns, rows } = sheetOfSeries(series, "long", true);
  const metrics = new Set(series.map(({ metric }) => metric));
  const name = fileNameOf(metrics.size === 1 ? [...metrics][0] : "nova");
  const [mark, ending] = form === "tsv" ? ["\t", "tsv"] : [",", form];
  const content = form === "xlsx" ? await workbook(columns, rows) : delimited(columns, rows, mark);
  const file = await openFile(new File([content], `${name}.${ending}`));
  const table = await file.sheets[0].read(), plan = guess(table, file.name, known);
  assert.equal(missingIn(plan), undefined);
  return [...pointsOf(table, plan)]
    .map(({ point }) => [point.metric, Object.entries(point.labels).sort(), point.time, point.value])
    .sort();
};
const T = Date.UTC(2026, 11, 14, 18, 30, 15, 250);
const seriesOf = (metric, labels, ...values) => ({
  key: "", metric, labels: Object.entries(labels).sort(), points: values.map((value, at) => [T + at * 1000, value]),
});
const pointsIn = (series) => series
  .flatMap(({ metric, labels, points }) => points.map(([time, value]) => [metric, labels, time, value]))
  .sort();

test("an exported file comes back as the same series", async () => {
  const odd = {
    "http route": "/a,b", 'say "hi"': 'x"y', "line\nbreak": "two\nlines", "back\\slash": "\\", "名前": "東京", Größe: "L",
    shard: "7", since: "2026-12-01", time: "noon", value: "high", metric: "none", id: "18446744073709551615", "a{b=c}": " spaces ", " x ": " ",
  };
  const one = [seriesOf("Room_Temp", odd, 21.5, -0.000001), seriesOf("Room_Temp", { ...odd, shard: "8" }, 1e21, 3)];
  const several = [seriesOf("cpu:load", { "http route": "a" }, 1, 2), seriesOf("Mem.used-now", { shard: "1" }, 3)];
  const bare = [seriesOf("up", {}, 1, 0, 1)];
  for (const form of ["csv", "tsv", "xlsx"])
    for (const series of [one, several, bare])
      assert.deepEqual(await roundTrip(series, form), pointsIn(series), form);
  // A file's name can't have the colon, so the metric is only found again where it exists.
  const colon = [seriesOf("cpu:load", { shard: "1" }, 1)];
  assert.deepEqual(await roundTrip(colon, "csv", { metrics: ["cpu:load"], labels: [] }), pointsIn(colon));
});

test("a column with the name of a label in the database is that label", () => {
  const table = readRows("Time,http route,room no,watts\n2026-12-01 10:00,/a,4,20\n2026-12-01 10:01,/b,4,21\n2026-12-01 10:02,/a,4,20\n2026-12-01 10:03,/a,4,20");
  assert.deepEqual(rolesOf(guess(table, "x.csv")).slice(1, 2), ["label http_route"]);
  const known = { metrics: ["watts"], labels: ["http route"] };
  assert.deepEqual(rolesOf(guess(table, "x.csv", known)).slice(1, 2), ["label http route"]);
});

test("spaces are left out, and only remembered between quotes", () => {
  const table = readRows('a, b ,c\n" x ", y ,"z"');
  assert.deepEqual(table.rows, [["a", "b", "c"], ["x", "y", "z"]]);
  assert.deepEqual([...table.spaced], [["1:0", " x "]]);
  assert.equal(readNumber(" 12.5 ", false), 12.5);
});
