// Starts a server with a Postgres of its own and a stand-in for GitHub, all on this machine.
//
// Run it to work on the website without Docker and without keys. `npm run dev` in ../web shows the website,
// and `npm run dev:admin` the admin site:
//
//   node nova-console/server/test/local.mjs [directory for the data]
//
// NOVA_SERVER and CONSOLE_SERVER choose other programs than those that Cargo built in this repository.
import { execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, globSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { fakeGithub } from "./fake-github.mjs";

const server = fileURLToPath(new URL("..", import.meta.url));

export function postgresPrograms() {
  // Debian doesn't put them where shells look.
  const places = [...process.env.PATH.split(":"), ...globSync("/usr/lib/postgresql/*/bin").sort().reverse()];
  const found = places.find((place) => existsSync(join(place, "initdb")));
  if (!found) throw new Error("Install Postgres to run this.");
  return found;
}

/** Starts a Postgres in `directory` and returns its address, and how to stop it. */
export function startPostgres(directory, port) {
  const programs = postgresPrograms(), cluster = join(directory, "postgres"), passwordFile = join(directory, "postgres-password");
  // Without a language, Postgres doesn't start on macOS.
  const settings = { stdio: ["ignore", "ignore", "inherit"], env: { ...process.env, LC_ALL: "C" } };
  const run = (program, ...words) => execFileSync(join(programs, program), words, settings);
  if (!existsSync(join(cluster, "PG_VERSION"))) {
    mkdirSync(directory, { recursive: true, mode: 0o700 });
    writeFileSync(passwordFile, randomBytes(24).toString("hex"), { mode: 0o600 });
    run("initdb", "-D", cluster, "-U", "nova", "-A", "scram-sha-256", `--pwfile=${passwordFile}`, "-E", "UTF8", "--locale=C");
  }
  const options = `-p ${port} -c listen_addresses=127.0.0.1 -c unix_socket_directories= -c shared_buffers=16MB -c max_connections=30`;
  run("pg_ctl", "-D", cluster, "-l", join(directory, "postgres.log"), "-w", "-s", "-o", options, "start");
  return {
    url: `postgres://nova:${readFileSync(passwordFile, "utf8")}@127.0.0.1:${port}/postgres`,
    stop: () => run("pg_ctl", "-D", cluster, "-m", "fast", "-s", "stop"),
  };
}

/** Starts the server and waits until it answers. `log` is called with everything it says. */
export async function startServer({ port, webUrl, databaseUrl, data, githubPort, settings = {}, log }) {
  const program = process.env.CONSOLE_SERVER ?? join(server, "target/debug/nova-console");
  const child = spawn(program, {
    cwd: data, // Where there is no `.env`, so that nothing here can use real settings.
    env: {
      PATH: process.env.PATH, LISTEN: `127.0.0.1:${port}`, WEB_URL: webUrl, DATABASE_URL: databaseUrl,
      NOVA_SERVER: process.env.NOVA_SERVER ?? join(server, "../../target/release/nova-server"),
      DATA_DIR: join(data, "databases"), GITHUB_CLIENT_ID: "test-id", GITHUB_CLIENT_SECRET: "test-secret",
      GITHUB_URL: `http://127.0.0.1:${githubPort}`, GITHUB_API_URL: `http://127.0.0.1:${githubPort}`,
      ...settings,
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let ended = "";
  child.on("error", (error) => (ended = `${error.message}. Build it with \`cargo build\` in nova-console/server.`));
  for (const output of [child.stdout, child.stderr]) output.on("data", (text) => log(String(text)));
  for (let tries = 0; tries < 200; tries++) {
    if (await fetch(`http://127.0.0.1:${port}/health`).then((answer) => answer.ok, () => false)) return child;
    if (ended || child.exitCode !== null) throw new Error(ended || "The server ended. What it said is above.");
    await sleep(100);
  }
  throw new Error("The server didn't start in time.");
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const data = process.argv[2] ?? join(server, "data-local");
  mkdirSync(data, { recursive: true, mode: 0o700 });
  const github = await fakeGithub(4499);
  const postgres = startPostgres(data, 5433);
  let child;
  const stop = () => {
    github.close();
    github.closeAllConnections();
    if (child?.exitCode === null) child.kill("SIGTERM");
    else postgres.stop();
  };
  for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, stop);
  try {
    child = await startServer({
      port: 4401, webUrl: "http://localhost:4400", databaseUrl: postgres.url, data, githubPort: 4499,
      // Ada is an admin, and Bola isn't.
      settings: { ADMIN_GITHUB_IDS: "1", ADMIN_URL: "http://localhost:4410" },
      log: (text) => process.stdout.write(text),
    });
    child.on("exit", () => postgres.stop());
    console.log("Sign in at http://localhost:4400/signin as ada. `curl localhost:4499/next/2` changes to bola, /next/1 back.");
    console.log("The admin site, with `npm run dev:admin`, is at http://localhost:4410. Only ada gets in.");
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
    stop();
  }
}
