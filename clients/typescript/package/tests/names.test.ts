import { deepStrictEqual, ok, strictEqual, throws } from "node:assert";
import { test } from "node:test";
import { splitWords } from "../src/answers.ts";
import { exists, matches, not, oneOf } from "../src/index.ts";
import { checkDuration, checkLabels, checkSeriesSize, checkTime, numberText, readSeries, seriesText, utf8Bytes } from "../src/names.ts";
import { type Conditions, selectorText } from "../src/query.ts";
import type { Labels } from "../src/types.ts";
import { NASTY } from "./nasty.ts";

const name = (labels: Labels, metric = "cpu") => seriesText(metric, checkLabels(labels));

test("names are written as Nova does", () => {
  strictEqual(name({}), "cpu");
  strictEqual(name({ room: "b", host: "a", port: 80 }), 'cpu{host="a",port="80",room="b"}');
  strictEqual(name({ host: 'a "b" \\ } , é' }), 'cpu{host="a \\"b\\" \\\\ } , é"}');
});

test("whatever a label has stays in this label", () => {
  for (const first of NASTY) {
    for (const second of NASTY) {
      const labels = { a: first + second, b: second };
      const text = name(labels);
      deepStrictEqual(readSeries(text), { metric: "cpu", labels });
      deepStrictEqual(splitWords(`QUERY ${text} 0 1 MAX`), ["QUERY", text, "0", "1", "MAX"]);
    }
  }
});

test("a label can be called like something in JavaScript", () => {
  const labels = JSON.parse('{"__proto__": "x", "constructor": "y"}') as Labels;
  const text = name(labels);
  strictEqual(text, 'cpu{__proto__="x",constructor="y"}');
  deepStrictEqual(Object.entries(readSeries(text)!.labels), [["__proto__", "x"], ["constructor", "y"]]);
});

test("what Nova would refuse is refused here", () => {
  for (const metric of ["", "a b", "a/b", "cpu\n", "cpu{", 'cpu{a="1"}', "cpu 1 2 mem", "é", "cpu;"]) {
    throws(() => selectorText(metric), RangeError, metric);
  }
  for (const label of ["", "\ud800", "a\udc00"]) {
    throws(() => name({ [label]: "1" }), RangeError, label);
    throws(() => selectorText("cpu", { [label]: "1" }), RangeError, label);
  }
  for (const value of ["", "\ud800", "a\udc00b"]) {
    throws(() => name({ a: value }), RangeError, JSON.stringify(value));
    throws(() => selectorText("cpu", { a: value }), RangeError, JSON.stringify(value));
    throws(() => selectorText("cpu", { a: oneOf("b", value) }), RangeError, JSON.stringify(value));
  }
  name({ a: "é".repeat(127) });
  throws(() => name({ __name__: "cpu" }), /stands for the name of the metric/);
  strictEqual(selectorText("cpu", { __name__: "cpu" }), 'cpu{__name__="cpu"}');
  throws(() => name(Object.fromEntries(Array.from({ length: 257 }, (_, index) => [`a${index}`, 1]))), RangeError);
  name(Object.fromEntries(Array.from({ length: 256 }, (_, index) => [`a${index}`, 1])));
  throws(() => matches("a\nb"), RangeError);
});

test("names and values of labels can have any text", () => {
  // Names that aren't plain are in quotes, and escapes keep everything in one line.
  const labels = { "http route": "a\nb", "service.name": "\x1b", "a,b": "\u2028", "é": "x".repeat(256) };
  const text = name(labels);
  strictEqual(text, `cpu{"a,b"="\\u{2028}","http route"="a\\nb",service.name="\\u{1b}","é"="${"x".repeat(256)}"}`);
  deepStrictEqual(readSeries(text), { metric: "cpu", labels });
  strictEqual(selectorText("cpu", { "http route": not("a"), "x y": exists }), 'cpu{"http route"!="a","x y"}');
  strictEqual(readSeries('cpu{a="\\q"}'), undefined);
  // 12,288 bytes of names and labels at most, where each label counts two more.
  throws(() => checkSeriesSize("m", [["a", "x".repeat(12_285)]]), /12,289 bytes of names and labels, and at most 12,288/);
  checkSeriesSize("m", [["a", "x".repeat(12_284)]]);
});

test("what comes as JSON from somewhere else is never a condition", () => {
  // Such as from ?room[$ne]= or ?room=a&room=b, or a Condition that somebody tries to write down.
  for (const value of [{ $ne: "" }, ["a", "b"], null, undefined, true, NaN, Infinity, { text: () => ['a!="b"'] }, JSON.parse(JSON.stringify(not("a")))]) {
    throws(() => selectorText("cpu", { room: value } as Conditions), TypeError);
    throws(() => name({ room: value } as Labels), TypeError);
  }
  for (const labels of [null, "room", ["room"], 1]) throws(() => selectorText("cpu", labels as unknown as Conditions), TypeError);
  for (const metric of [null, undefined, 1, ["cpu"], { toString: () => "cpu" }]) throws(() => selectorText(metric as unknown as string), TypeError);
});

test("conditions are written as in COMMANDS.md", () => {
  const text = selectorText("cpu", {
    region: "lagos", host: not("web-01"), path: matches("/api/.*"), kind: not(matches("a|b")), user: exists, test: not(exists), port: 80,
  });
  strictEqual(text, 'cpu{region="lagos",host!="web-01",path=~"/api/.*",kind!~"a|b",user,!test,port="80"}');
  strictEqual(selectorText("cpu", { host: oneOf("a") }), 'cpu{host="a"}');
  strictEqual(selectorText("cpu", { host: oneOf("a.b", "c|d", 5) }), 'cpu{host=~"a\\\\.b|c\\\\|d|5"}');
  strictEqual(selectorText("cpu", { host: not(oneOf("a", "b")) }), 'cpu{host!="a",host!="b"}');
  strictEqual(selectorText("cpu", { host: not(not("a")) }), 'cpu{host="a"}');
  throws(() => oneOf(), RangeError);
  throws(() => matches(/a/ as unknown as string), TypeError);
});

test("numbers are written so that nothing is lost", () => {
  for (const value of [0.1, 1e300, 5e-324, 2 ** 53, -1.5, 1e21, Infinity, -Infinity]) strictEqual(Number(numberText(value)), value);
  strictEqual(numberText(-0), "-0");
  strictEqual(numberText(NaN), "NaN");
  for (const value of ["1", null, undefined, 1n, [1], { valueOf: () => 1 }]) throws(() => numberText(value as number), TypeError);
});

test("times", () => {
  strictEqual(checkTime(new Date(5)), 5);
  ok(Object.is(checkTime(-0), 0));
  strictEqual(checkTime(-8.64e15), -8.64e15);
  for (const time of [1.5, NaN, Infinity, 8.64e15 + 1, new Date("never")]) throws(() => checkTime(time), RangeError);
  for (const time of ["2026-01-01", null, undefined, 5n]) throws(() => checkTime(time as unknown as number), TypeError);
});

test("durations have the units of nova-cli", () => {
  for (const [text, milliseconds] of [["1ms", 1], ["30s", 30_000], ["1h30m", 5_400_000], ["7d", 604_800_000], ["2w", 1_209_600_000], ["1y", 31_536_000_000], [250, 250]] as const) {
    strictEqual(checkDuration(text), milliseconds);
  }
  for (const text of ["", "1", "h", "-1h", "1.5h", "1 h", "1H", "1month", "0s", "now", "1h MAX", "1h\n", "999999999y", 0, -1, 1.5, NaN]) {
    throws(() => checkDuration(text), RangeError, String(text));
  }
  for (const value of [null, undefined, ["1h"], new Date()]) throws(() => checkDuration(value as unknown as string), TypeError);
});

test("bytes are counted as they are sent", () => {
  for (const text of [...NASTY, "é".repeat(9), "a😀é ", "߿ࠀ￿"]) strictEqual(utf8Bytes(text), Buffer.byteLength(text));
});
