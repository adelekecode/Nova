// Several subscriptions of one person, those stored by the program from before, and that program beside this one.
//
//   node --test nova-console/server/test/subscriptions.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHmac } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { fakeGithub } from "./fake-github.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-subscriptions-")), origin = "http://127.0.0.1:4431", website = "http://localhost:4430";
const ADA = "00000000-0000-0000-0000-000000000001", BOLA = "00000000-0000-0000-0000-000000000002", CHIDI = "00000000-0000-0000-0000-000000000003";
let github, postgres, server, log = "", ada, bola;

const sql = (query) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-v", "ON_ERROR_STOP=1", "-qAtc", query], { encoding: "utf8" }).trim();
const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
const go = (url, cookie = "") => fetch(url.replace(website, origin), { redirect: "manual", headers: { cookie } });

async function signIn(number) {
  github.next = number;
  const started = await go(`${origin}/auth/github`), back = await go(started.headers.get("location"));
  const cookie = cookieOf(await go(back.headers.get("location"), cookieOf(started, "nova_signing_in")), "nova_session");
  return async (path) => (await fetch(`${origin}/api${path}`, { headers: { cookie, origin: website } })).json();
}

let events = 0;
const minute = (number) => new Date(Date.UTC(2026, 11, 1, 0, number)).toISOString();
/** What Bachs tells the console about a subscription. `at` is the minute in which Bachs made the event. */
async function tell(user, id, status, { at = ++events, customer = "cus_1", ends = minute(60 * 24 * 365), cancels = false } = {}) {
  const event = {
    id: `evt_${id}_${status}_${at}`, type: "customer.subscription.updated", created_at: minute(at),
    data: { metadata: { user_id: user }, subscription_id: id, customer: { customer_id: customer }, product_id: "prod_monthly", status, current_period_end: ends, cancel_at_period_end: cancels },
  };
  const body = JSON.stringify(event), seconds = Math.floor(Date.now() / 1000);
  const signature = createHmac("sha256", "whsec_test").update(`${seconds}.${body}`).digest("hex");
  const answer = await fetch(`${origin}/billing/webhook`, { method: "POST", headers: { "x-bachs-signature-v2": `t=${seconds},v1=${signature}` }, body });
  assert.equal(answer.status, 200, log);
}
const planOf = async (person) => (await person("/session")).plan;
const stored = (user) => sql(`SELECT subscription_id, status FROM billing_subscriptions WHERE user_id = '${user}' ORDER BY 1`).split("\n");

/** What the program from before did with an event, and how it asked who pays. */
const before16 = {
  store: (user, id, status, at) => sql(`
    INSERT INTO subscriptions (user_id, customer_id, subscription_id, product_id, status, current_period_end, cancel_at_period_end, changed_at)
    SELECT '${user}'::uuid, 'cus_1', '${id}', 'prod_monthly', '${status}', NULL, false, '${minute(at)}'::timestamptz
    WHERE EXISTS (SELECT 1 FROM users WHERE id = '${user}'::uuid)
    ON CONFLICT (user_id) DO UPDATE SET customer_id = excluded.customer_id, subscription_id = excluded.subscription_id,
        product_id = excluded.product_id, status = excluded.status, current_period_end = excluded.current_period_end,
        cancel_at_period_end = excluded.cancel_at_period_end, changed_at = excluded.changed_at
    WHERE subscriptions.changed_at <= excluded.changed_at`),
  paying: () => sql("SELECT user_id FROM subscriptions WHERE status IN ('trialing', 'active', 'past_due') ORDER BY 1").split("\n").filter(Boolean),
  of: (user) => sql(`SELECT subscription_id, status FROM subscriptions WHERE user_id = '${user}'`),
};

before(async () => {
  github = await fakeGithub(4432);
  postgres = startPostgres(data, 5431);
  // A console of before, with its tables and what it stored.
  const folder = new URL("../migrations/", import.meta.url);
  const older = readdirSync(folder).sort().filter((name) => name < "0016");
  assert.equal(older.length, 15);
  for (const name of older) sql(readFileSync(new URL(name, folder), "utf8"));
  sql("CREATE TABLE migrations (version int PRIMARY KEY); INSERT INTO migrations SELECT generate_series(1, 15)");
  sql(`INSERT INTO users (id, github_id, login) VALUES ('${ADA}', 1, 'ada'), ('${BOLA}', 2, 'bola'), ('${CHIDI}', 3, 'chidi')`);
  sql(`INSERT INTO subscriptions VALUES
    ('${ADA}', 'cus_1', 'sub_a', 'prod_monthly', 'active', '2027-03-01 00:00+00', true, '2026-11-01'),
    ('${BOLA}', 'cus_2', 'sub_b', 'prod_monthly', 'canceled', NULL, false, '2026-11-02')`);

  const settings = { BACHS_API_KEY: "test-bachs", BACHS_API_URL: "http://127.0.0.1:9", BACHS_WEBHOOK_SECRET: "whsec_test", BACHS_PRO_MONTHLY: "prod_monthly" };
  server = await startServer({ port: 4431, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4432, settings, log: (text) => (log += text) })
    .catch((error) => assert.fail(`${error.message}\n${log}`));
  [ada, bola] = [await signIn(1), await signIn(2)];
});
after(async () => {
  if (server?.exitCode === null) {
    server.kill("SIGTERM");
    await once(server, "exit");
  }
  (github?.close(), github?.closeAllConnections());
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("what the program from before stored is kept", async () => {
  const all = "user_id, customer_id, subscription_id, product_id, status, current_period_end, cancel_at_period_end, changed_at";
  assert.equal(sql(`SELECT ${all} FROM billing_subscriptions ORDER BY 1`), sql(`SELECT ${all} FROM subscriptions ORDER BY 1`));
  assert.equal(sql("SELECT count(*) FROM billing_subscriptions"), "2");
  assert.deepEqual([await planOf(ada), await planOf(bola)], ["pro", "free"]);
  assert.deepEqual((await ada("/billing")).subscription, { status: "active", cycle: "monthly", cancel_at_period_end: true, current_period_end: Date.parse("2027-03-01T00:00:00Z") });
});

test("the end of one subscription leaves what another one pays for", async () => {
  await tell(BOLA, "sub_one", "active", { at: 1, ends: minute(1000) });
  await tell(BOLA, "sub_two", "active", { at: 2, ends: minute(2000), customer: "cus_other" });
  const shown = async () => (await bola("/billing")).subscription;
  assert.deepEqual(stored(BOLA), ["sub_b|canceled", "sub_one|active", "sub_two|active"]);

  // The page shows the one that goes on, and Pro ends with the last one.
  await tell(BOLA, "sub_two", "active", { at: 3, ends: minute(2000), customer: "cus_other", cancels: true });
  assert.deepEqual(await shown(), { status: "active", cycle: "monthly", cancel_at_period_end: false, current_period_end: Date.parse(minute(1000)) });
  sql(`UPDATE billing_subscriptions SET current_period_end = now() + interval '5 days' WHERE subscription_id = 'sub_one'`);
  sql(`UPDATE billing_subscriptions SET current_period_end = now() + interval '9 days' WHERE subscription_id = 'sub_two'`);
  assert.ok(Math.abs((await bola("/billing/ending")).ending.at - Date.now() - 9 * 86_400_000) < 60_000);
  // A payment that is late matters less than one that arrives, and more than an end that was asked for.
  await tell(BOLA, "sub_one", "past_due", { at: 4 });
  assert.equal((await shown()).status, "past_due");

  await tell(BOLA, "sub_one", "canceled", { at: 5 });
  assert.equal(await planOf(bola), "pro");
  assert.deepEqual([(await shown()).status, (await shown()).cancel_at_period_end], ["active", true]);
  // Late, and older than what is known about this subscription, though not about the other one.
  await tell(BOLA, "sub_one", "active", { at: 4 });
  assert.deepEqual(stored(BOLA), ["sub_b|canceled", "sub_one|canceled", "sub_two|active"]);
  await tell(BOLA, "sub_two", "canceled", { at: 6, customer: "cus_other" });
  assert.equal(await planOf(bola), "free");
  assert.equal((await shown()).status, "canceled");
});

test("subscriptions that end at the same moment take Pro with them", async () => {
  for (let round = 0; round < 15; round++) {
    const ids = [1, 2, 3].map((number) => `sub_${round}_${number}`), at = 100 + round * 2;
    await Promise.all(ids.map((id) => tell(BOLA, id, "active", { at, customer: `cus_${id}` })));
    assert.equal(await planOf(bola), "pro");
    await Promise.all(ids.map((id) => tell(BOLA, id, "canceled", { at: at + 1, customer: `cus_${id}` })));
    assert.deepEqual([sql(`SELECT count(*) FROM main_subscriptions WHERE user_id = '${BOLA}' AND status <> 'canceled'`), before16.of(BOLA).split("|")[1]], ["0", "canceled"]);
    assert.equal(await planOf(bola), "free");
  }
});

test("a subscription stays with the person who made it", async () => {
  await tell(BOLA, "sub_a", "canceled", { at: 200 });
  assert.deepEqual(stored(ADA), ["sub_a|active"]);
  assert.deepEqual([await planOf(ada), await planOf(bola)], ["pro", "free"]);
  // That should never happen, so the log says it, but only for this event. The others were only late.
  const warnings = log.replace(/\x1b\[\d*m/g, "").split("\n").filter((line) => line.includes("an event names another person"));
  assert.equal(warnings.length, 1, log);
  for (const part of ["evt_sub_a_canceled_200", "sub_a", `named=${BOLA}`, `owner=${ADA}`]) assert.ok(warnings[0].includes(part), warnings[0]);
});

test("the program from before can run beside this one", async () => {
  // What it stores arrives here, each by its own id, also if the person had none.
  before16.store(CHIDI, "sub_old_1", "active", 10);
  before16.store(CHIDI, "sub_old_2", "active", 20);
  assert.deepEqual(stored(CHIDI), ["sub_old_1|active", "sub_old_2|active"]);
  // It skips this one, because it only compares with the newest event of the person.
  before16.store(CHIDI, "sub_old_1", "canceled", 15);
  assert.equal(before16.of(CHIDI), "sub_old_2|active");
  assert.deepEqual(stored(CHIDI), ["sub_old_1|canceled", "sub_old_2|active"]);
  // An old event of the same subscription changes nothing.
  before16.store(CHIDI, "sub_old_1", "active", 11);
  assert.deepEqual(stored(CHIDI), ["sub_old_1|canceled", "sub_old_2|active"]);
  assert.equal(sql(`SELECT subscription_id FROM main_subscriptions WHERE user_id = '${CHIDI}'`), "sub_old_2");

  // It sees what this one stores: always the subscription that decides.
  await tell(CHIDI, "sub_new", "active", { at: 30 });
  await tell(CHIDI, "sub_old_2", "canceled", { at: 31 });
  assert.equal(before16.of(CHIDI), "sub_new|active");
  assert.deepEqual(before16.paying(), [ADA, CHIDI]);
  await tell(CHIDI, "sub_new", "canceled", { at: 32 });
  assert.deepEqual(before16.paying(), [ADA]);
  // Neither has more than one of a person there, and deleting an account in either takes everything.
  sql(`DELETE FROM users WHERE id = '${CHIDI}'`);
  assert.deepEqual([stored(CHIDI), before16.of(CHIDI)], [[""], ""]);
});
