// Deletes accounts by way of GitHub, and pays with a stand-in for Bachs.
//
//   node --test nova-console/server/test/account.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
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
  const stand = { asked: [], subscriptions: [], isBroken: false };
  const listener = createServer(async (request, response) => {
    let text = "";
    for await (const part of request) text += part;
    const url = new URL(request.url, "http://localhost"), id = url.pathname.split("/")[3];
    stand.asked.push({ what: `${request.method} ${request.url}`, body: text && JSON.parse(text), key: request.headers.authorization });
    const send = (status, body) => response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body));
    if (stand.isBroken) return send(500, {});
    if (url.pathname === "/v1/checkout-sessions") return send(200, { checkout_url: "https://pay.example/1" });
    if (url.pathname.endsWith("/portal-sessions")) return send(200, { url: `https://portal.example/${id}` });
    if (url.pathname === "/v1/subscriptions") return send(200, { items: stand.subscriptions.filter(({ customer }) => customer === url.searchParams.get("customer_id")) });
    const found = stand.subscriptions.find((one) => one.id === id);
    if (request.method === "DELETE" && found) return (found.status = "canceled"), send(200, found);
    send(200, { price: { amount: 900, currency: "USD" } });
  });
  listener.listen(port, "127.0.0.1");
  await once(listener, "listening");
  return Object.assign(stand, { close: () => (listener.close(), listener.closeAllConnections()) });
}

async function signIn(number) {
  github.next = number;
  const started = await go(`${origin}/auth/github`), back = await go(placeOf(started));
  const finished = await go(placeOf(back), cookieOf(started, "nova_signing_in")), cookie = cookieOf(finished, "nova_session");
  const ask = async (method, path, body) => {
    const headers = { cookie, origin: website, "content-type": "application/json" };
    const answer = await fetch(`${origin}/api${path}`, { method, headers, body: body && JSON.stringify(body) }), text = await answer.text();
    return { status: answer.status, body: text ? JSON.parse(text) : {} };
  };
  const { database, key } = (await ask("POST", "/databases", { name: "Shop" })).body;
  return Object.assign(ask, { cookie, database: database.id, key });
}

const query = async ({ key }) => (await fetch(`${origin}/v1/query`, { method: "POST", headers: { authorization: `Bearer ${key}`, "content-type": "application/json" }, body: '{"command":"PING"}' })).status;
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
const pays = (login, customer, id) => {
  sql(`INSERT INTO subscriptions (user_id, customer_id, subscription_id, product_id, status, cancel_at_period_end, changed_at) SELECT id, '${customer}', '${id}', 'prod_monthly', 'active', false, now() FROM users WHERE login = '${login}'`);
  bachs.subscriptions.push({ id, customer, status: "active" });
};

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
  assert.deepEqual([body.customer.email, body.metadata.user_id], ["ada@example.com", sql("SELECT id FROM users WHERE login = 'ada'")]);

  pays("ada", "cus_ada", "sub_ada");
  assert.equal((await ada("GET", "/billing")).body.subscription.status, "active");
  assert.equal((await bola("GET", "/billing")).body.subscription, null);
  const asked = bachs.asked.length;
  assert.equal((await bola("POST", "/billing/portal")).status, 400);
  assert.equal(bachs.asked.length, asked);
  assert.deepEqual((await ada("POST", "/billing/portal")).body, { url: "https://portal.example/cus_ada" });
  // Whoever has paid before stays the same customer.
  await ada("POST", "/billing/checkout", { cycle: "monthly", email: "bola@example.com" });
  assert.deepEqual(bachs.asked.at(-1).body.customer, { customer_id: "cus_ada" });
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

test("a deleted account takes its subscription and databases with it, and nothing of others", async () => {
  pays("bola", "cus_bola", "sub_bola");
  // Nobody should pay for an account that is gone.
  bachs.isBroken = true;
  assert.equal(await confirm(ada, await askToDelete(ada, "ada"), 1), refusal("billing"));
  bachs.isBroken = false;
  assert.equal(await query(ada), 200);

  assert.equal(await confirm(ada, await askToDelete(ada, "Ada"), 1), `${website}/signin?deleted=1`);
  assert.deepEqual(bachs.subscriptions.map(({ id, status }) => [id, status]), [["sub_ada", "canceled"], ["sub_bola", "active"]]);
  assert.deepEqual([(await ada("GET", "/databases")).status, await query(ada)], [401, 401]);
  assert.deepEqual(github.revoked, [1]);
  assert.equal(sql(`SELECT count(*) FROM databases WHERE id = '${ada.database}'`), "0");
  assert.deepEqual([(await bola("GET", "/databases")).body.length, await query(bola)], [1, 200]);
  assert.equal((await bola("GET", "/billing")).body.subscription.status, "active");
});
