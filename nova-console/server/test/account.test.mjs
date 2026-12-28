// Deletes accounts by way of GitHub, and pays with a stand-in for Bachs.
//
//   node --test nova-console/server/test/account.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHmac } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fakeGithub } from "./fake-github.mjs";
import { postgresPrograms, startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-account-")), origin = "http://127.0.0.1:4437", website = "http://localhost:4436";
let github, bachs, postgres, server, log = "", ada, bola;

const sql = (query) => execFileSync(join(postgresPrograms(), "psql"), [postgres.url, "-qAtc", query], { encoding: "utf8" }).trim();
const cookieOf = (answer, name) => answer.headers.getSetCookie().find((one) => one.startsWith(`${name}=`))?.split(";")[0];
const go = (url, cookie = "") => fetch(url.replace(website, origin), { redirect: "manual", headers: { cookie } });
const placeOf = (answer) => answer.headers.get("location");

/** Has `subscriptions`, and keeps what it was asked. */
async function fakeBachs(port) {
  const stand = { asked: [], subscriptions: [], isBroken: false, isStubborn: false, isRepeating: false };
  const listener = createServer(async (request, response) => {
    let text = "";
    for await (const part of request) text += part;
    const url = new URL(request.url, "http://localhost"), id = url.pathname.split("/")[3];
    stand.asked.push({ what: `${request.method} ${request.url}`, body: text && JSON.parse(text), key: request.headers.authorization });
    const send = (status, body) => response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body));
    if (stand.isBroken) return send(500, {});
    if (url.pathname === "/v1/checkout-sessions") return send(200, { checkout_url: "https://pay.example/1" });
    if (url.pathname.endsWith("/portal-sessions")) return send(200, { url: `https://portal.example/${id}` });
    if (url.pathname === "/v1/subscriptions") {
      const all = stand.subscriptions.filter(({ customer }) => customer.customer_id === url.searchParams.get("customer_id"));
      const first = stand.isRepeating ? 0 : Number(url.searchParams.get("offset"));
      return send(200, { items: all.slice(first, first + Number(url.searchParams.get("limit"))), pagination: {} });
    }
    if (url.pathname.startsWith("/v1/subscriptions/")) {
      const found = stand.subscriptions.find((one) => one.id === id);
      if (!found) return send(404, { error_code: "NOT_FOUND", detail: "Subscription not found" });
      if (request.method === "GET") return send(200, found);
      if (found.status === "canceled" || stand.isStubborn) return send(400, { error_code: "SUBSCRIPTION_ALREADY_CANCELED", detail: "No" });
      found.status = "canceled";
      return send(200, found);
    }
    send(200, { price: { amount: 900, currency: "USD" } });
  });
  listener.listen(port, "127.0.0.1");
  await once(listener, "listening");
  return Object.assign(stand, { close: () => (listener.close(), listener.closeAllConnections()) });
}

async function signIn(number, isNew = true) {
  github.next = number;
  const started = await go(`${origin}/auth/github`), back = await go(placeOf(started));
  const finished = await go(placeOf(back), cookieOf(started, "nova_signing_in")), cookie = cookieOf(finished, "nova_session");
  const ask = async (method, path, body) => {
    const headers = { cookie, origin: website, "content-type": "application/json" };
    const answer = await fetch(`${origin}/api${path}`, { method, headers, body: body && JSON.stringify(body) }), text = await answer.text();
    return { status: answer.status, body: text ? JSON.parse(text) : {} };
  };
  if (!isNew) return Object.assign(ask, { cookie });
  const { database, key } = (await ask("POST", "/databases", { name: "Shop" })).body;
  return Object.assign(ask, { cookie, database: database.id, key });
}

/** The status of a question with the key. A database starts again with its new limits when somebody gets Pro. */
async function query({ key }) {
  const headers = { authorization: `Bearer ${key}`, "content-type": "application/json" };
  for (let tries = 0; ; tries++) {
    const { status } = await fetch(`${origin}/v1/query`, { method: "POST", headers, body: '{"command":"PING"}' });
    if (status !== 503 || tries === 200) return status;
    await sleep(50);
  }
}
const askToDelete = async (person, login) => (await person("POST", "/account/deletion", { login })).body.url;
/** The way from the console to GitHub and back, where `number` confirms. Returns where it ends. */
async function confirm(person, url, number, change = (place) => place) {
  const started = await go(`${origin}${url}`, person.cookie);
  if (!cookieOf(started, "nova_signing_in")) return placeOf(started);
  github.next = number;
  const place = change(placeOf(await go(placeOf(started))));
  return placeOf(await go(place, `${person.cookie}; ${cookieOf(started, "nova_signing_in")}`));
}
const refusal = (reason) => `${website}/app/account?deletion=${reason}`;
const idOf = (login) => sql(`SELECT id FROM users WHERE login = '${login}'`);
let events = 0;
/** What Bachs tells the console about a subscription, signed as Bachs does. */
async function tell(user, customer, id, status = "active") {
  const event = {
    id: `evt_${++events}`, type: "customer.subscription.updated", created_at: new Date(Date.UTC(2026, 11, 1, 0, events)).toISOString(),
    data: { metadata: { user_id: user }, subscription_id: id, customer: { customer_id: customer }, product_id: "prod_monthly", status },
  };
  const body = JSON.stringify(event), seconds = Math.floor(Date.now() / 1000);
  const signature = createHmac("sha256", "whsec_test").update(`${seconds}.${body}`).digest("hex");
  const answer = await fetch(`${origin}/billing/webhook`, { method: "POST", headers: { "x-bachs-signature-v2": `t=${seconds},v1=${signature}` }, body });
  assert.equal(answer.status, 200, log);
}
/** Somebody pays: Bachs has the subscription, and tells the console. */
async function pays(login, customer, id) {
  bachs.subscriptions.push({ id, customer: { customer_id: customer }, status: "active", metadata: { user_id: idOf(login) } });
  await tell(idOf(login), customer, id);
}
const openOnes = () => bachs.subscriptions.filter(({ status }) => status !== "canceled").map(({ id }) => id);

before(async () => {
  github = await fakeGithub(4438);
  bachs = await fakeBachs(4439);
  postgres = startPostgres(data, 5437);
  const settings = { BACHS_API_KEY: "test-bachs", BACHS_API_URL: "http://127.0.0.1:4439", BACHS_WEBHOOK_SECRET: "whsec_test", BACHS_PRO_MONTHLY: "prod_monthly" };
  server = await startServer({ port: 4437, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4438, settings, log: (text) => (log += text) })
    .catch((error) => assert.fail(`${error.message}\n${log}`));
  [ada, bola] = [await signIn(1), await signIn(2)];
});
after(async () => {
  if (server?.exitCode === null) {
    server.kill("SIGTERM");
    await once(server, "exit");
  }
  for (const stand of [github, bachs]) (stand?.close(), stand?.closeAllConnections?.());
  postgres?.stop();
  rmSync(data, { recursive: true, force: true });
});

test("everybody pays for themselves and sees only their own subscription", async () => {
  assert.deepEqual((await ada("POST", "/billing/checkout", { cycle: "monthly" })).body, { url: "https://pay.example/1" });
  const { body, key } = bachs.asked.at(-1);
  assert.equal(key, "Bearer test-bachs");
  assert.deepEqual([body.customer.email, body.metadata.user_id], ["ada@example.com", idOf("ada")]);

  await pays("ada", "cus_ada", "sub_ada");
  assert.equal((await ada("GET", "/billing")).body.subscription.status, "active");
  assert.equal((await bola("GET", "/billing")).body.subscription, null);
  const asked = bachs.asked.length;
  assert.equal((await bola("POST", "/billing/portal")).status, 400);
  assert.equal(bachs.asked.length, asked);
  assert.deepEqual((await ada("POST", "/billing/portal")).body, { url: "https://portal.example/cus_ada" });
  // Whoever has paid before stays the same customer, once the first subscription is over.
  await tell(idOf("ada"), "cus_ada", "sub_ada", "canceled");
  assert.equal((await ada("POST", "/billing/checkout", { cycle: "monthly" })).status, 200);
  assert.deepEqual(bachs.asked.at(-1).body.customer, { customer_id: "cus_ada" });
  await tell(idOf("ada"), "cus_ada", "sub_ada");
});

test("only the email that GitHub has checked is used", async () => {
  await bola("POST", "/billing/checkout", { cycle: "monthly", email: "ada@example.com" });
  assert.equal(bachs.asked.at(-1).body.customer.email, "bola@example.com");
  sql("UPDATE users SET email = NULL WHERE login = 'bola'");
  const asked = bachs.asked.length;
  const refused = await bola("POST", "/billing/checkout", { cycle: "monthly", email: "ada@example.com" });
  assert.deepEqual([refused.status, refused.body.error.code], [400, "NEEDS_EMAIL"]);
  assert.match(refused.body.error.message, /github\.com\/settings\/emails/);
  assert.equal(bachs.asked.length, asked);
  // Signing in again brings the address.
  bola = Object.assign(await signIn(2, false), { database: bola.database, key: bola.key });
  assert.equal((await bola("POST", "/billing/checkout", { cycle: "monthly" })).status, 200);
});

test("only the person can delete an account, and only once GitHub says it is them", async () => {
  assert.equal((await ada("POST", "/account/deletion", { login: "bola" })).status, 400);
  // The address is worth nothing to others, or without signing in.
  const url = await askToDelete(ada, "ada");
  for (const person of [bola, { cookie: "" }]) assert.equal(await confirm(person, url, 1), refusal("expired"));
  assert.equal(await confirm(ada, "/auth/github?deletion=wrong", 1), refusal("expired"));
  // Another account at GitHub, an answer that belongs to another way there, or "Cancel". Each uses up the address.
  assert.equal(await confirm(ada, url, 2), refusal("other-account"));
  assert.equal(await confirm(ada, url, 1), refusal("expired"));
  assert.equal(await confirm(ada, await askToDelete(ada, "ada"), 1, (place) => place.replace(/state=[^&]+/, "state=other")), refusal("expired"));
  assert.equal(await confirm(ada, await askToDelete(ada, "ada"), 1, (place) => place.replace(/code=[^&]+&/, "")), refusal("cancelled"));
  for (const person of [ada, bola]) assert.deepEqual([(await person("GET", "/databases")).body.length, await query(person)], [1, 200]);
  assert.deepEqual(github.revoked, []);
});

test("two accounts with the same customer both keep Pro, and neither sees the other's receipts", async () => {
  await pays("bola", "cus_ada", "sub_bola");
  const areClosed = async () => {
    const asked = bachs.asked.length;
    for (const person of [ada, bola]) {
      assert.equal((await person("GET", "/billing")).body.plan, "pro");
      const { status, body } = await person("POST", "/billing/portal");
      assert.deepEqual([status, body.error.code], [409, "BILLING_NOT_READY"]);
      assert.ok(!JSON.stringify(body).includes("cus_ada"));
    }
    assert.equal(bachs.asked.length, asked);
  };
  await areClosed();
  assert.match(log, /two accounts have the same customer.*sub_bola/);
  // It stays that way with later events, also of new subscriptions.
  await tell(idOf("ada"), "cus_ada", "sub_ada");
  await pays("bola", "cus_ada", "sub_bola_again");
  await areClosed();
  await tell(idOf("bola"), "cus_ada", "sub_bola");
  // Whoever buys again is known by the own email, and not by the shared customer.
  await tell(idOf("ada"), "cus_ada", "sub_ada", "canceled");
  assert.equal((await ada("POST", "/billing/checkout", { cycle: "monthly" })).status, 200);
  assert.deepEqual(bachs.asked.at(-1).body.customer.email, "ada@example.com");
  // With a customer of the own, the page opens again.
  await tell(idOf("ada"), "cus_ada_own", "sub_ada");
  assert.deepEqual((await ada("POST", "/billing/portal")).body, { url: "https://portal.example/cus_ada_own" });
  await tell(idOf("ada"), "cus_ada", "sub_ada");
  await areClosed();
});

test("a deleted account takes its subscriptions and databases with it, and nothing of others", async () => {
  // More than one page of old ones, another one of Ada herself, and one that somebody made by hand at Bachs.
  for (let n = 0; n < 120; n++) bachs.subscriptions.push({ id: `sub_old_${n}`, customer: { customer_id: "cus_ada" }, status: "canceled", metadata: { user_id: idOf("ada") } });
  bachs.subscriptions.push({ id: "sub_second", customer: { customer_id: "cus_ada" }, status: "active", metadata: { user_id: idOf("ada") } });
  // The same person as another customer, as after a new email address.
  await pays("ada", "cus_ada_new", "sub_third");
  bachs.subscriptions.push({ id: "sub_by_hand", customer: { customer_id: "cus_ada" }, status: "active", metadata: null });
  // Nobody should pay for an account that is gone, so a refusal only counts as the end if it is one.
  for (const problem of ["isBroken", "isStubborn", "isRepeating"]) {
    bachs[problem] = true;
    assert.equal(await confirm(ada, await askToDelete(ada, "ada"), 1), refusal("billing"), problem);
    bachs[problem] = false;
    assert.equal(await query(ada), 200);
  }
  assert.deepEqual(openOnes(), ["sub_ada", "sub_bola", "sub_bola_again", "sub_second", "sub_third", "sub_by_hand"]);
  // This one ended at Bachs, and the console doesn't know it yet.
  bachs.subscriptions[0].status = "canceled";

  const user = idOf("ada");
  assert.equal(await confirm(ada, await askToDelete(ada, "Ada"), 1), `${website}/signin?deleted=1`);
  assert.deepEqual(openOnes(), ["sub_bola", "sub_bola_again", "sub_by_hand"]);
  assert.match(log, /isn't of this account.*sub_by_hand/);
  assert.deepEqual([(await ada("GET", "/databases")).status, await query(ada)], [401, 401]);
  assert.deepEqual(github.revoked, [1]);
  assert.equal(sql(`SELECT count(*) FROM databases WHERE id = '${ada.database}'`), "0");
  assert.deepEqual([(await bola("GET", "/databases")).body.length, await query(bola)], [1, 200]);
  assert.equal((await bola("GET", "/billing")).body.subscription.status, "active");

  // A checkout that was open the whole time is paid only now.
  await tell(user, "cus_ada", "sub_late", "canceled");
  assert.doesNotMatch(log, /sub_late/);
  await tell(user, "cus_ada", "sub_late");
  assert.match(log, /account that was deleted.*sub_late/);
  assert.equal(sql("SELECT string_agg(subscription_id, ' ' ORDER BY subscription_id) FROM billing_subscriptions"), "sub_bola sub_bola_again");
});

test("a person whose customer stays closed can delete the account as well", async () => {
  assert.equal(await confirm(bola, await askToDelete(bola, "bola"), 2), `${website}/signin?deleted=1`);
  assert.deepEqual(openOnes(), ["sub_by_hand"]);
  assert.doesNotMatch(log, /doesn't know this subscription/);
});
