// Signs people in to the admin site and to the console, and looks at who gets where and what they see.
//
//   node --test nova-console/server/test/admin.test.mjs
//
// local.mjs says which programs it uses.
import assert from "node:assert/strict";
import { once } from "node:events";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { fakeGithub } from "./fake-github.mjs";
import { startPostgres, startServer } from "./local.mjs";

const data = mkdtempSync(join(tmpdir(), "nova-admin-"));
const origin = "http://127.0.0.1:4457", website = "http://localhost:4456", adminSite = "http://localhost:4455";
const PAGES = ["overview?range=24h", "databases", "people", "activity"];
let github, postgres, server, log = "";

async function startConsole(settings = { ADMIN_GITHUB_IDS: "1", ADMIN_URL: adminSite }) {
  log = "";
  server = await startServer({ port: 4457, webUrl: website, databaseUrl: postgres.url, data, githubPort: 4458, settings, log: (text) => (log += text) })
    .catch((error) => assert.fail(`${error.message}\n${log}`));
}
async function stopConsole() {
  if (!server || server.exitCode !== null || server.signalCode) return;
  server.kill("SIGTERM");
  await once(server, "exit");
}

/** A browser with cookies for each site, as they have different addresses. It doesn't follow redirects by itself. */
function browser() {
  const jars = { [website]: new Map(), [adminSite]: new Map() };
  const go = async (address, { method = "GET", from, body } = {}) => {
    const url = new URL(address), jar = jars[url.origin];
    // Both sites pass requests on to the same server.
    const answer = await fetch(jar ? address.replace(url.origin, origin) : address, {
      method, redirect: "manual", body: body && JSON.stringify(body),
      headers: { "content-type": "application/json", ...(from && { origin: from }), ...(jar && { cookie: [...jar].map(([name, value]) => `${name}=${value}`).join("; ") }) },
    });
    for (const cookie of jar ? answer.headers.getSetCookie() : []) {
      const [, name, value] = /^([^=]+)=([^;]*)/.exec(cookie);
      value ? jar.set(name, value) : jar.delete(name);
      assert.match(cookie, /HttpOnly; SameSite=Lax/);
    }
    return answer;
  };
  /** Follows redirects until a page, and returns the addresses on the way. */
  const follow = async (address) => {
    const way = [address];
    for (let next; (next = (await go(way.at(-1))).headers.get("location")); ) {
      way.push(next);
      const { pathname } = new URL(next);
      if (!pathname.startsWith("/auth/") && !pathname.startsWith("/login/")) break;
    }
    return way;
  };
  const ask = async (site, path, options = {}) => {
    const answer = await go(`${site}/api${path}`, { from: site, ...options }), text = await answer.text();
    return { status: answer.status, body: text && JSON.parse(text) };
  };
  return { jars, go, follow, ask, admin: (path, options) => ask(adminSite, `/admin/${path}`, options), console: (path, options) => ask(website, `/${path}`, options) };
}
const ada = browser();

before(async () => {
  github = await fakeGithub(4458);
  postgres = startPostgres(data, 5457);
  await startConsole();
});
after(async () => {
  await stopConsole();
  github?.close();
  github?.closeAllConnections();
  postgres?.stop();
});

test("one account is signed in to both sites at once, and signing out of one leaves the other", async () => {
  const way = await ada.follow(`${adminSite}/auth/admin`);
  assert.deepEqual(way.map((address) => new URL(address).origin), [adminSite, website, "http://127.0.0.1:4458", website, adminSite, adminSite]);
  assert.equal(way.at(-1), `${adminSite}/`);
  assert.equal((await ada.admin("session")).body.admin.login, "ada");
  // This made no account in the console, and didn't sign in there.
  assert.equal((await ada.console("session")).body.user, null);
  assert.equal((await ada.admin("people")).body.total, 0);

  assert.equal((await ada.follow(`${website}/auth/github`)).at(-1), `${website}/app`);
  assert.equal((await ada.console("session")).body.user.login, "ada");
  assert.equal((await ada.admin("session")).body.admin.login, "ada");

  assert.equal((await ada.console("session", { method: "DELETE" })).status, 204);
  assert.equal((await ada.console("session")).body.user, null);
  assert.equal((await ada.admin("overview?range=24h")).status, 200);

  await ada.follow(`${website}/auth/github`);
  assert.equal((await ada.admin("session", { method: "DELETE", from: website })).status, 403);
  assert.equal((await ada.admin("session", { method: "DELETE" })).status, 204);
  assert.equal((await ada.admin("overview?range=24h")).status, 401);
  assert.equal((await ada.console("databases")).status, 200);
  await ada.follow(`${adminSite}/auth/admin`);
});

test("nobody else gets in, and a session of one site is worth nothing at the other", async () => {
  github.next = 2;
  const bola = browser();
  assert.equal((await bola.follow(`${adminSite}/auth/admin`)).at(-1), `${adminSite}/?error=not-an-admin`);
  assert.match(log, /isn't an admin tried to sign in.*bola/);
  await bola.follow(`${website}/auth/github`);
  github.next = 1;
  assert.equal((await bola.console("session")).body.user.login, "bola");
  const session = bola.jars[website].get("nova_session");
  for (const name of ["nova_session", "nova_admin_session"]) {
    bola.jars[adminSite].set(name, session);
    for (const page of PAGES) assert.equal((await bola.admin(page)).status, 401, page);
  }
  assert.deepEqual((await bola.admin("session")).body, { admin: null, can_sign_in: true, website: null });
  bola.jars[website].set("nova_session", ada.jars[adminSite].get("nova_admin_session"));
  assert.equal((await bola.console("databases")).status, 401);
});

test("the code on the way works once, and only in the browser that began", async () => {
  const [one, other] = [browser(), browser()];
  const way = [`${adminSite}/auth/admin`];
  while (!way.at(-1).includes("/finish?code=")) way.push((await one.go(way.at(-1))).headers.get("location"));
  await other.go(`${adminSite}/auth/admin`);
  assert.equal((await other.follow(way.at(-1))).at(-1), `${adminSite}/?error=expired`);
  assert.equal((await other.admin("session")).body.admin, null);
  // It was used up by that.
  assert.equal((await one.follow(way.at(-1))).at(-1), `${adminSite}/?error=expired`);
  for (const wrong of ["", "short", "a;b", "a".repeat(44)]) assert.equal((await one.go(`${website}/auth/github?admin=${encodeURIComponent(wrong)}`)).status, 404);
});

test("an admin sees who and how much, and nothing of what is in a database", async () => {
  const { body } = await ada.console("databases", { method: "POST", body: { name: "Greenhouse" } });
  const wrote = await fetch(`${origin}/v1/write`, {
    method: "POST", headers: { authorization: `Bearer ${body.key}`, "content-type": "application/json" }, body: JSON.stringify({ metric: "secret_metric", value: -4711.25 }),
  });
  assert.equal(wrote.status, 200);
  let found;
  for (let tries = 0; tries < 150 && !found?.points; tries++) {
    await sleep(100);
    [found] = (await ada.admin("databases")).body.databases;
  }
  assert.deepEqual([found.name, found.owner, found.state, found.points, found.plan, found.reason], ["Greenhouse", "ada", "running", 1, "free", null]);
  const overview = (await ada.admin("overview?range=7d")).body;
  assert.deepEqual(overview.databases, { total: 1, states: { running: 1 } });
  assert.equal(overview.people.total, 2);
  assert.equal(overview.usage.points.reduce((sum, [, points]) => sum + points, 0), 1);
  assert.ok(overview.server.disk.free > 0 && overview.server.started_at <= Date.now());
  assert.equal(overview.server.backups, null);
  const { people } = (await ada.admin("people")).body;
  assert.deepEqual(people.map(({ login, databases, points }) => [login, databases, points]), [["bola", 0, 0], ["ada", 1, 1]]);
  let entry;
  for (let tries = 0; tries < 50 && !entry; tries++) (await sleep(50), [entry] = (await ada.admin("activity")).body.entries);
  assert.deepEqual([entry.kind, entry.by, entry.database, entry.owner], ["created", "ada", "Greenhouse", "ada"]);
  const everything = JSON.stringify(await Promise.all(PAGES.map((page) => ada.admin(page))));
  // The value can't be part of a time, a size or an id: those have no fraction, or aren't negative.
  for (const secret of ["secret_metric", "-4711.25", body.key]) assert.ok(!everything.includes(secret), secret);
  assert.equal((await ada.admin("overview?range=1y")).status, 400);
  // Nothing can be changed here.
  for (const method of ["POST", "PUT", "PATCH", "DELETE"]) assert.equal((await ada.admin("databases", { method })).status, 405, method);
});

test("whoever is taken off the list is out at once, and without a list there is no admin site", async () => {
  await stopConsole();
  await startConsole({ ADMIN_GITHUB_IDS: "2", ADMIN_URL: adminSite });
  assert.equal((await ada.admin("session")).body.admin, null);
  assert.equal((await ada.admin("people")).status, 401);
  await stopConsole();
  await startConsole({});
  for (const path of ["session", ...PAGES]) assert.equal((await ada.admin(path)).status, 404, path);
  for (const address of [`${adminSite}/auth/admin`, `${adminSite}/auth/admin/finish?code=x`, `${website}/auth/github?admin=${"a".repeat(43)}`]) assert.equal((await ada.go(address)).status, 404, address);
  // The console goes on as before.
  assert.equal((await ada.console("databases")).status, 200);
});
