// The page about alerts shows how to check the signature of a message. This runs both examples with the message that
// the page has for it. That the server really sends such a message is a test of the server.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { parse } from "./markdown.ts";

const source = readFileSync(new URL("pages/alerts.md", import.meta.url), "utf8");
const codes = parse(source).filter((block) => block.type === "code");
const code = (language) => codes.findLast((block) => block.language === language).text;
const signature = code("text").replace("X-Nova-Signature: ", ""), body = code("json");
const secret = /The secret is `([^`]+)`/.exec(source)[1];
const at = Number(/^t=(\d+),/.exec(signature)[1]);

/** What is asked: the signature, the body, the secret, and the time. Only the first and the last but one are good. */
const questions = [
  [signature, body, secret, at],
  [signature, body.replace("test", "tent"), secret, at],
  [signature, body, `${secret}!`, at],
  [signature.replace(`t=${at}`, `t=${at + 1}`), body, secret, at],
  [signature.slice(0, -2), body, secret, at],
  ["", body, secret, at],
  [null, body, secret, at],
  [signature, body, secret, at + 299],
  [signature, body, secret, at + 301],
];
const answers = [true, false, false, false, false, false, false, true, false];

test("the example in JavaScript knows a message of Nova", async (context) => {
  const { isFromNova } = await import(`data:text/javascript,${encodeURIComponent(code("javascript"))}`);
  let now = 0;
  context.mock.method(Date, "now", () => now * 1000);
  const said = questions.map(([signature, body, secret, seconds]) => ((now = seconds), isFromNova(signature, body, secret)));
  assert.deepEqual(said, answers);
  now = at;
  assert.equal(isFromNova(signature, Buffer.from(body), secret), true);
});

test("the example in Python knows a message of Nova", () => {
  const program = `${code("python")}
import json, sys
said = []
for signature, body, secret, seconds in json.load(sys.stdin):
    time.time = lambda: seconds
    said.append(is_from_nova(signature, body.encode(), secret))
print(json.dumps(said))`;
  let said;
  try {
    said = execFileSync("python3", ["-c", program], { input: JSON.stringify(questions) });
  } catch (error) {
    assert.fail(error.code === "ENOENT" ? "This test runs an example in Python. Install python3, so that it is in the PATH." : error.message);
  }
  assert.deepEqual(JSON.parse(said), answers);
});
