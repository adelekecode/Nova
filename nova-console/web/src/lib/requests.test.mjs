// Programs that people copy. From nova-console/web:
//
//   node --test src/lib/requests.test.mjs
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";
import { bodyOf, requestSnippets } from "./requests.ts";

test("no value can leave the program that it is in", () => {
  const value = `it's '; echo ran >&2; ' "$(echo ran)" \\ \n":,"x`;
  const question = { metric: "cpu", where: [{ label: value, is: "=", value }], from: 1, by: ["a", "b"], show: "avg" };
  const body = bodyOf(question);
  assert.deepEqual(JSON.parse(body), question);
  const code = Object.fromEntries(requestSnippets("query", body, "http://nova.example", "nova_key").map(({ name, code }) => [name, code]));
  // Every word that curl would get, each followed by a NUL.
  const words = execFileSync("sh", ["-c", `curl() { printf '%s\\0' "$@"; }\n${code.curl}`], { encoding: "utf8" }).split("\0");
  assert.equal(words.length, 8);
  assert.deepEqual(JSON.parse(words[6]), question);
  assert.deepEqual(new Function(`return ${code.JavaScript.match(/JSON\.stringify\(([\s\S]*)\),\n/)[1]}`)(), question);
});

test("a body looks as somebody would write it", () => {
  assert.equal(
    bodyOf({ metric: "cpu", where: [{ label: "a", is: "=", value: "b" }], by: ["a", "b"] }),
    '{\n  "metric": "cpu",\n  "where": [{"label": "a", "is": "=", "value": "b"}],\n  "by": ["a", "b"]\n}',
  );
});
