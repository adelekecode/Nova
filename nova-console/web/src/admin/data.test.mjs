import assert from "node:assert/strict";
import { test } from "node:test";
import { concernsOf } from "./data.ts";

const hour = 3_600_000, now = 100 * hour;
const fine = {
  now, plans: { pro: 1, ending: 0, past_due: 0 }, databases: { total: 2, states: { running: 1, stopped: 1 } },
  server: { started_at: now - hour, place: "volume", disk: { total: 100, free: 60 }, backups: { hour: 3, last: null } },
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
  assert.deepEqual(titles({}, { backups: { hour: 3, last: { at: now, done: 1, failed: 1 } } }), ["danger: A database wasn't backed up last night"]);
  assert.deepEqual(titles({}, { started_at: now - 30 * hour }), ["warning: There was no backup last night"]);
});

test("a full disk gets worse", () => {
  assert.deepEqual(titles({}, { disk: { total: 100, free: 14 } }), ["warning: The disk is nearly full"]);
  assert.deepEqual(titles({}, { disk: { total: 100, free: 4 } }), ["danger: The disk is nearly full"]);
});
