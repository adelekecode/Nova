// Runs `nova-console check-backups` with a storage that works, and with some that don't.
//
//   node --test nova-console/server/test/check-backups.test.mjs
//
// It needs no Nova and no Postgres. CONSOLE_SERVER says which program it uses.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { fakeStorage } from "./fake-storage.mjs";

const program = process.env.CONSOLE_SERVER ?? fileURLToPath(new URL("../target/debug/nova-console", import.meta.url));
const folder = mkdtempSync(join(tmpdir(), "nova-check-"));
const settings = {
  BACKUP_URL: "http://127.0.0.1:4469", BACKUP_BUCKET: "test-backups", BACKUP_ACCESS_KEY_ID: "id-of-the-test",
  BACKUP_SECRET_ACCESS_KEY: "test-secret-of-the-storage", BACKUP_KEY: randomBytes(32).toString("base64"),
};
const other = "backups/0b7f3c52-6a0e-4a55-9d53-3f6f0a9d8c11/2026-12-15T03-00-00Z.nbk";
let storage;

/** Returns what it says for each step, everything it printed, and whether it ended well. */
async function check(changes = {}) {
  const { code, text } = await new Promise((done) =>
    execFile(program, ["check-backups"], { cwd: folder, env: { PATH: process.env.PATH, TMPDIR: folder, ...settings, ...changes } }, (error, out, log) => done({ code: error ? error.code : 0, text: out + log })));
  for (const name of ["BACKUP_ACCESS_KEY_ID", "BACKUP_SECRET_ACCESS_KEY", "BACKUP_KEY"]) for (const secret of [settings[name], changes[name] || settings[name]]) assert.ok(!text.includes(secret), name);
  assert.deepEqual(readdirSync(folder), []);
  // Whatever happened, it left everything else alone.
  assert.equal(storage.files.get(other).toString(), "a backup");
  assert.ok(storage.changed.every((name) => name.startsWith("backups/check/")));
  assert.ok(storage.asked.every((asked) => /^(PUT|GET) /.test(asked)));
  return { code, text, steps: [...text.matchAll(/^  (ok|FAILED) +(\w+)/gm)].map(([, result, step]) => `${step} ${result}`) };
}

before(async () => (storage = await fakeStorage(4469, settings.BACKUP_SECRET_ACCESS_KEY, settings.BACKUP_BUCKET)));
beforeEach(() => {
  Object.assign(storage, { mode: "normal", asked: [], changed: [] });
  storage.files.clear();
  storage.files.set(other, Buffer.from("a backup"));
});
after(() => (storage?.close(), rmSync(folder, { recursive: true, force: true })));

test("a storage that works gets two files, which stay", async () => {
  const { code, text, steps } = await check();
  assert.deepEqual([code, steps], [0, ["store ok", "copy ok", "list ok", "download ok", "decrypt ok"]], text);
  assert.match(text, /Both files stay in the storage until the rules of the bucket delete them/);
  const [first, second] = storage.changed;
  assert.equal(storage.changed.length, 2);
  assert.equal(second, first.replace(".nbk", ".copy.nbk"));
  assert.ok(text.includes(first) && text.includes(second));
  assert.ok(storage.files.get(first).length > 200_000 && storage.files.get(first).equals(storage.files.get(second)));
  assert.ok(storage.asked.includes(`GET /test-backups/${second}`));
  // Once more at once: the rules let nobody replace a file, so it needs new names.
  assert.equal((await check()).code, 0);
  assert.equal(storage.files.size, 5);
});

test("a login that isn't accepted, and a bucket that isn't there, are told apart", async () => {
  const refused = await check({ BACKUP_SECRET_ACCESS_KEY: "another-secret" });
  assert.deepEqual([refused.code, refused.steps], [1, ["store FAILED"]]);
  assert.match(refused.text, /403 Forbidden SignatureDoesNotMatch$/m);
  const missing = await check({ BACKUP_BUCKET: "another-bucket" });
  assert.deepEqual([missing.code, missing.steps], [1, ["store FAILED"]]);
  assert.match(missing.text, /404 Not Found NoSuchBucket$/m);
  assert.deepEqual(storage.changed, []);
});

test("a copy that fails after a good status is noticed, and the rest is tried with the first file", async () => {
  storage.mode = "copying badly";
  const { code, text, steps } = await check();
  assert.deepEqual([code, steps], [1, ["store ok", "copy FAILED", "list ok", "download ok", "decrypt ok"]], text);
  assert.match(text, /the storage didn't copy it: InternalError$/m);
  assert.match(text, /The file stays in the storage/);
  assert.doesNotMatch(text, /Everything that backups need/);
});

test("without the settings it says which one is missing", async () => {
  assert.match((await check({ BACKUP_URL: "" })).text, /BACKUP_URL is not set/);
  assert.match((await check({ BACKUP_ACCESS_KEY_ID: "" })).text, /BACKUP_ACCESS_KEY_ID has to be/);
});
