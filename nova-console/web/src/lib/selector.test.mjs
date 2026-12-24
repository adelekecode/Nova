// How names of labels are written. From nova-console/web:
//
//   node --test src/lib/selector.test.mjs
import assert from "node:assert/strict";
import { test } from "node:test";
import { complete } from "../console/complete.ts";
import { commandOf, readView, writeView } from "../explore/view.ts";
import { asOffered, joinSelector, labelText, splitSelector } from "./selector.ts";

const ODD = [
  "service.name",
  "room no.",
  'a"b',
  "back\\slash",
  'x="1",y',
  'x"="1"} 5 6',
  "a,b",
  "}",
  "9th",
  ".a",
  "Größe",
  "two\nlines\t\u0000\u2028",
];

test("only names that need them get quotes", () => {
  assert.equal(labelText("service.name"), "service.name");
  assert.equal(labelText("room no."), '"room no."');
  assert.equal(labelText('a"b'), '"a\\"b"');
  assert.equal(labelText("back\\slash"), '"back\\\\slash"');
  assert.equal(labelText("9th"), '"9th"');
  assert.equal(labelText("a\nb\u001b"), '"a\\nb\\u{1b}"');
});

test("no name or value can become another filter", () => {
  for (const name of ODD)
    for (const value of ODD) {
      const filters = [
        { name, value },
        { name: "host", value: "a" },
      ];
      const selector = joinSelector("cpu", filters);
      assert.ok(!/[\u0000-\u001f\u2028]/.test(selector), selector);
      assert.deepEqual(splitSelector(selector), { metric: "cpu", filters });
    }
  assert.equal(joinSelector(" cpu ", [{ name: "", value: "a" }, { name: "b", value: "" }]), "cpu");
});

test("what can't be split stays whole", () => {
  for (const selector of [
    'cpu{host!="a"}',
    'cpu{host=~"a.*"}',
    'cpu{host="a",region=~"b"}',
    "cpu{host}",
    "cpu{!host}",
    'cpu{host=""}',
    'cpu{""="a"}',
    'cpu{room no.="a"}',
    'cpu{host="a",}',
    'cpu{host="a" region="b"}',
    'cpu{host="\\x"}',
    'cpu{host="\\u{d800}"}',
    'cpu{host="a"',
  ])
    assert.deepEqual(splitSelector(` ${selector} `), { metric: selector, filters: [] });
  assert.deepEqual(splitSelector("cpu{}"), { metric: "cpu", filters: [] });
  assert.deepEqual(splitSelector('cpu{ "a b" = "\\u{e9}" , c.d="\\t" }').filters, [
    { name: "a b", value: "é" },
    { name: "c.d", value: "\t" },
  ]);
});

test("a view keeps such names in its address and its command", () => {
  for (const label of ODD) {
    const view = { ...readView(new URLSearchParams("metric=cpu"), "cpu"), by: label, where: [{ label, value: "a=b", isNot: true }] };
    assert.deepEqual(readView(writeView(view), "cpu").where, view.where);
    const command = commandOf(view);
    assert.ok(command.startsWith(`QUERY cpu{${labelText(label)}!="a=b"} `), command);
    assert.ok(command.endsWith(` BY ${labelText(label)}`), command);
  }
});

test("such names can be completed", () => {
  const known = {
    metrics: ["cpu"],
    labelsOf: () => [
      { name: "http route", values: ["/cart"] },
      { name: "service.name", values: ["shop"] },
    ],
  };
  const offered = (text) => complete(text, known).offers.map((offer) => offer.text);
  assert.deepEqual(offered("QUERY cpu{ht"), ['"http route"="']);
  assert.deepEqual(offered('QUERY cpu{"http route"='), ['"/cart"']);
  assert.deepEqual(offered("QUERY cpu{service.name="), ['"shop"']);
  assert.deepEqual(offered("QUERY cpu -1h now AVG BY ht"), ['"http route"']);
});

test("a value with a line break stays itself in a field of one line", () => {
  const offered = ["two\nlines", "short"];
  assert.equal(asOffered("twolines", offered), "two\nlines");
  assert.equal(asOffered("short", offered), "short");
  assert.equal(asOffered("typed", offered), "typed");
  assert.equal(asOffered("twolines", [...offered, "twolines"]), "twolines");
});
