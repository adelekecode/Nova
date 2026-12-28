import assert from "node:assert/strict";
import { test } from "node:test";
import { concernsOf, isFaulty } from "./data.ts";

const hour = 3_600_000, now = 100 * hour;
const fine = {
  now, plans: { pro: 1, ending: 0, past_due: 0 }, databases: { total: 2, states: { running: 1, stopped: 1 } },
  faults: { damaged: 0, damaged_since: null, damaged_kept: 0, damaged_without_backup: 0, unkept: 0, unkept_since: null, restored: 0, emptied: 0, old_backups: 0, oldest_backup: null },
  server: { started_at: now - hour, place: "volume", disk: { total: 100, free: 60 }, backups: { hour: 3, since: now - hour, last: null } },
};
const titles = (changes = {}, server = {}) => concernsOf({ ...fine, ...changes, server: { ...fine.server, ...server } }).map(({ level, title }) => `${level}: ${title}`);

test("a server without problems names none, also before its first night", () => assert.deepEqual(titles(), []));

test("databases that would be lost come before everything else", () => {
  assert.deepEqual(titles({ databases: { total: 3, states: { failed: 2 } }, plans: { pro: 1, ending: 0, past_due: 1 } }, { place: "container", backups: null }), [
    "danger: The next deployment deletes every database", "danger: 2 databases aren't running", "warning: A payment is late",
  ]);
});

test("backups that are missing, failed, or never came are told apart", () => {
  assert.deepEqual(titles({}, { backups: null }), ["warning: Nothing is backed up"]);
  const backups = (last, since = now - 90 * hour) => ({ backups: { hour: 3, since, last } });
  assert.deepEqual(titles({}, backups({ at: now, done: 1, failed: 1 })), ["danger: A database wasn't backed up last night"]);
  assert.deepEqual(titles({}, backups({ at: now - 35 * hour, done: 2, failed: 0 })), []);
  // The server has only just started in all of these, which must not hide it.
  assert.deepEqual(titles({}, backups({ at: now - 37 * hour, done: 2, failed: 0 })), ["danger: The nightly backups have stopped"]);
  assert.deepEqual(titles({}, backups(null, now - 37 * hour)), ["danger: There was no backup yet"]);
});

test("damaged and lost databases need somebody, although they run", () => {
  const faults = (changes) => ({ faults: { ...fine.faults, ...changes } });
  assert.deepEqual(titles(faults({ damaged: 1, damaged_since: now - hour })), ["danger: A database is damaged"]);
  assert.deepEqual(titles(faults({ damaged: 2, damaged_since: now - hour, damaged_without_backup: 1 })), ["danger: 2 databases are damaged"]);
  assert.deepEqual(titles(faults({ unkept: 1, unkept_since: now - hour })), ["danger: The last good backup of a database can get lost"]);
  assert.deepEqual(titles(faults({ restored: 1, emptied: 2 })), ["danger: 3 databases lost their files"]);
  assert.deepEqual(titles(faults({ old_backups: 1, oldest_backup: now - 50 * hour })), ["danger: A database has no new backup"]);
});

test("a backup is only said to be kept if the server looks after it", () => {
  const textOf = (faults, server = {}) => concernsOf({ ...fine, server: { ...fine.server, ...server }, faults: { ...fine.faults, damaged_since: now - hour, ...faults } })[0].text;
  assert.match(textOf({ damaged: 1, damaged_kept: 1 }), /last good backup is kept/);
  assert.match(textOf({ damaged: 1, damaged_without_backup: 1 }), /no good backup of it/);
  // The next concern says that this very backup can get lost.
  assert.doesNotMatch(textOf({ damaged: 1, unkept: 1, unkept_since: now - hour }), /backup/);
  assert.doesNotMatch(textOf({ damaged: 1, damaged_kept: 1 }, { backups: null }), /backup/);
  assert.match(textOf({ damaged: 2, damaged_kept: 2 }), /Their last good backups are kept/);
  assert.match(textOf({ damaged: 4, damaged_kept: 1, damaged_without_backup: 2, unkept: 1, unkept_since: now }), /kept for 1 of them\. There is no good backup of 2 of them/);
});

test("the list finds the same databases, and a loss is only news for a week", () => {
  const whole = { state: "running", damaged_since: null, kept_problem: null, lost_at: null, is_backup_old: false }, is = (changes) => isFaulty({ ...whole, ...changes }, now);
  assert.deepEqual([is({}), is({ state: "stopped" }), is({ lost_at: now - 8 * 24 * hour })], [false, false, false]);
  assert.deepEqual([is({ state: "failed" }), is({ damaged_since: 1 }), is({ kept_problem: "403" }), is({ lost_at: now - hour })], [true, true, true, true]);
});

test("a full disk gets worse", () => {
  assert.deepEqual(titles({}, { disk: { total: 100, free: 14 } }), ["warning: The disk is nearly full"]);
  assert.deepEqual(titles({}, { disk: { total: 100, free: 4 } }), ["danger: The disk is nearly full"]);
});
