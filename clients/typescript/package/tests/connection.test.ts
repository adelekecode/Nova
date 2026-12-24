// The connection itself, with a server in this process that answers whatever a test needs.

import { deepStrictEqual, ok, rejects, strictEqual } from "node:assert";
import { execFile } from "node:child_process";
import { createServer, type Server, type Socket } from "node:net";
import { test, type TestContext } from "node:test";
import { promisify } from "node:util";
import { connect, Nova, NotConnected, NotStored, NovaError, ServerError } from "../src/index.ts";
import { openConnection } from "../src/redis.ts";

const HELLO = "%1\r\n+server\r\n+nova\r\n";

/** Starts a server that does something with each command, and returns its port. Without a function, it never answers. */
async function listen(context: TestContext, answer?: (command: string[], socket: Socket) => string | undefined, onConnect?: (socket: Socket) => void) {
  const sockets = new Set<Socket>();
  const server: Server = createServer((socket) => {
    sockets.add(socket);
    socket.on("error", () => {});
    onConnect?.(socket);
    let input = "";
    socket.on("data", (data) => {
      input += data.toString("latin1");
      // Every argument in these tests is short, so a command is complete if all of its lines are.
      for (let found; (found = /^\*([0-9]+)\r\n/.exec(input)); ) {
        const lines = input.slice(found[0].length).split("\r\n");
        const size = 2 * Number(found[1]);
        if (lines.length <= size) return;
        input = lines.slice(size).join("\r\n");
        const command = lines.slice(0, size).filter((_, index) => index % 2 === 1);
        const text = answer?.(command, socket);
        if (text !== undefined) socket.write(text, "latin1");
      }
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  context.after(() => {
    for (const socket of sockets) socket.destroy();
    server.close();
  });
  return (server.address() as { port: number }).port;
}

const at = (port: number, password?: string) => ({ host: "127.0.0.1", port, user: undefined, password });

test("commands and answers", async (context) => {
  const port = await listen(context, (command) => {
    if (command[0] === "HELLO") return HELLO;
    return { text: "$5\r\nh\xc3\xa9 !\r\n", status: "+OK\r\n", number: ":5\r\n", error: "-SERIES_LIMIT too many\r\n", list: "*1\r\n:1\r\n" }[command[0]!];
  });
  const connection = await openConnection(at(port));
  const answers = await connection.send([["text"], ["error"], ["number"], ["list"], ["status"]], 1000);
  deepStrictEqual([answers[0], answers[2], answers[4]], ["hé !", "5", "OK"]);
  ok(answers[1] instanceof ServerError && answers[1].code === "SERIES_LIMIT" && answers[1].message === "too many");
  ok(answers[3] instanceof NovaError);
  strictEqual(connection.isOpen, true);
  connection.close();
  ok((await connection.send([["text"]], 1000))[0] instanceof NotConnected);
});

test("a replica's READONLY is READ_ONLY, as in Nova's own protocol", async (context) => {
  const port = await listen(context, (command) => (command[0] === "HELLO" ? HELLO : "-READONLY this server is a replica; write to 10.0.0.5:7422\r\n"));
  const connection = await openConnection(at(port));
  const [answer] = await connection.send([["BATCH", "cpu", "1", "1"]], 1000);
  ok(answer instanceof ServerError);
  deepStrictEqual([answer.code, answer.message], ["READ_ONLY", "this server is a replica; write to 10.0.0.5:7422"]);
  connection.close();
});

test("logging in", async (context) => {
  const logins: string[][] = [];
  const port = await listen(context, (command) => {
    if (command[0] !== "HELLO") return "+PONG\r\n";
    logins.push(command.slice(2));
    if (command.length < 5) return "-NOAUTH log in first\r\n";
    return command[4] === "right" ? HELLO : "-WRONGPASS the user or the password is wrong\r\n";
  });
  (await openConnection(at(port, "right"))).close();
  await rejects(openConnection(at(port, "wrong")), { name: "ServerError", code: "WRONGPASS" });
  await rejects(connect(`127.0.0.1:${port}`), { name: "ServerError", code: "NOAUTH", message: /needs a password/ });
  await (await connect(`127.0.0.1:${port}`, { user: "me", password: "right" })).close();
  deepStrictEqual(logins, [["AUTH", "default", "right"], ["AUTH", "default", "wrong"], [], ["AUTH", "me", "right"]]);
});

test("a server that never answers", async (context) => {
  const port = await listen(context);
  await rejects(openConnection(at(port), 100), (error: Error) => error instanceof NotConnected && /no answer/.test(error.message));
});

test("an answer that doesn't come", async (context) => {
  let closed = 0;
  const port = await listen(
    context,
    (command) => (command[0] === "HELLO" ? HELLO : command[0] === "PING" ? "+PONG\r\n" : undefined),
    (socket) => socket.on("close", () => closed++),
  );
  const connection = await openConnection(at(port));
  const [first, second] = await connection.send([["PING"], ["QUERY"]], 100);
  strictEqual(first, "PONG");
  ok(second instanceof NotConnected && /no answer .* within 0.1 seconds/.test(second.message), String(second));
  strictEqual(connection.isOpen, false);

  // The server stops a query when its client leaves, so this doesn't ask again and again.
  const nova = new Nova(`127.0.0.1:${port}`, { queryTimeout: "100ms" });
  const begin = performance.now();
  await rejects(async () => await nova.query("cpu"), /no answer/);
  ok(performance.now() - begin < 1000);
  await new Promise((resolve) => setTimeout(resolve, 20));
  strictEqual(closed, 2);
});

test("a connection that ends in the middle", async (context) => {
  const port = await listen(context, (command, socket) => {
    if (command[0] === "HELLO") return HELLO;
    if (command[1] === "last") socket.end("+OK\r\n");
    return undefined;
  });
  const connection = await openConnection(at(port));
  const answers = await connection.send([["BATCH", "last"], ["BATCH", "more"]], 5000);
  strictEqual(answers[0], "OK");
  ok(answers[1] instanceof NotConnected);
  strictEqual(connection.isOpen, false);
});

test("something that isn't Nova, or has too many connections", async (context) => {
  for (const greeting of ["-ERR max number of clients reached\r\n", "HTTP/1.1 400 Bad Request\r\n\r\n", ""]) {
    const port = await listen(context, undefined, (socket) => socket.end(greeting));
    await rejects(openConnection(at(port)), (error: Error) => {
      ok(error instanceof NotConnected);
      // Nobody should have to know what this package is made of.
      ok(!/redis|resp|socket|client/i.test(error.message + String(error.cause ?? "")), error.message);
      return true;
    });
  }
});

test("a server without a place isn't one that refuses the login", async (context) => {
  const port = await listen(context, (_command, socket) => void socket.end("-ERR max number of clients reached\r\n"));
  await rejects(openConnection(at(port)), (error: Error) => {
    ok(error instanceof NotConnected);
    strictEqual(error.message, `can't connect to Nova at 127.0.0.1:${port}: all its connections are taken`);
    return true;
  });
});

test("errors of the system say what is wrong", async () => {
  const error = await openConnection(at(1)).catch((reason: unknown) => reason);
  ok(error instanceof NotConnected);
  strictEqual(error.message, "can't connect to Nova at 127.0.0.1:1 (ECONNREFUSED)");
  strictEqual((error.cause as { code: string }).code, "ECONNREFUSED");
});

test("after a lost connection, there is a new one", async (context) => {
  let batches = 0;
  const port = await listen(context, (command, socket) => {
    if (command[0] === "HELLO") return HELLO;
    if (command[0] === "BATCH" && ++batches % 2 === 1) return void socket.destroy();
    return command[0] === "BATCH" ? "+OK\r\n" : "$8\r\nSERIES 0\r\n";
  });
  const nova = new Nova(`127.0.0.1:${port}`);
  for (let time = 0; time < 3; time++) await nova.write("cpu", 1);
  strictEqual(batches, 6);
  deepStrictEqual(await nova.query("cpu"), []);
  await nova.close();
});

test("a program ends by itself, but not while something waits", async (context) => {
  const stored: string[] = [];
  const port = await listen(context, (command) => {
    if (command[0] === "HELLO") return HELLO;
    if (command[0] === "BATCH") stored.push(command[1]!);
    return command[0] === "BATCH" ? "+OK\r\n" : "+PONG\r\n";
  });
  const run = (program: string) =>
    promisify(execFile)(process.execPath, ["--input-type=module", "--eval", `import { connect } from ${JSON.stringify(new URL("../src/index.ts", import.meta.url).href)};
      const nova = await connect("127.0.0.1:${port}"); ${program}`], { timeout: 10_000 });
  await run("nova.writer({ maxDelay: '300ms' }).add('forgotten', 1);");
  deepStrictEqual(stored, ["forgotten"]);
  // Somebody who doesn't look at the promise is told by Node.
  await rejects(run("nova.write('a b', 1);"), /can't be the name of a metric/);
});

test("NotStored says why", () => {
  const error = new NotStored("not stored", [], false, new NotConnected("away"));
  strictEqual(String(error), "NotStored: not stored: away");
  ok(error instanceof NovaError && error.cause instanceof NotConnected);
});
