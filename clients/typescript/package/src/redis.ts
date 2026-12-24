// The only file that knows how commands travel: in the protocol of Redis, which Nova speaks too, with the package `redis`.

import { createClient, ErrorReply } from "redis";
import { type Address, type Answer, type Command, type Connection, NoAnswer } from "./connection.ts";
import { NotConnected, ServerError } from "./errors.ts";
import { unexpected } from "./answers.ts";

const CONNECT_TIMEOUT = 5000;
/** A wrong password takes a second, and others may wait for theirs. */
const LOGIN_TIMEOUT = 10_000;
/** What a server without a place for the connection sends, as Redis does, before it reads anything. */
const NO_PLACE = "ERR max number of clients reached";

export async function openConnection({ host, port, user, password }: Address, loginTimeout = LOGIN_TIMEOUT): Promise<Connection> {
  const client = createClient({
    socket: { host, port, connectTimeout: CONNECT_TIMEOUT, reconnectStrategy: false },
    ...(password === undefined ? {} : { username: user ?? "default", password }),
    // Nothing waits in there for a connection. Connections that are lost are replaced, so nobody else sends again what
    // this package has given up already.
    disableOfflineQueue: true,
    disableClientInfo: true,
    maintNotifications: "disabled",
  });
  const connection = new RedisConnection(client, host.includes(":") ? `[${host}]:${port}` : `${host}:${port}`);
  await connection.open(loginTimeout);
  return connection;
}

type Client = ReturnType<typeof createClient>;

class RedisConnection implements Connection {
  readonly #client: Pick<Client, "connect" | "destroy" | "on" | "ref" | "unref" | "sendCommand">;
  readonly #name: string;
  isOpen = false;
  /** Why the connection ended, if it did. */
  #end: NotConnected | undefined;
  #pending = 0;

  constructor(client: unknown, name: string) {
    this.#client = client as Client;
    this.#name = name;
    this.#client.on("error", (error: unknown) => this.#endWith(this.#explain(error, `lost the connection to Nova at ${name}`)));
  }

  async open(timeout: number): Promise<void> {
    const timer = setTimeout(() => {
      this.#end = new NotConnected(`no answer from Nova at ${this.#name}`);
      this.#client.destroy();
    }, timeout);
    try {
      await this.#client.connect();
    } catch (error) {
      this.#client.destroy();
      // It looks like the answer to the login, but another attempt can succeed.
      if (error instanceof ErrorReply && error.message === NO_PLACE) {
        throw new NotConnected(`can't connect to Nova at ${this.#name}: all its connections are taken`);
      }
      if (error instanceof ErrorReply) throw loginError(serverError(error));
      throw this.#explain(error, `can't connect to Nova at ${this.#name}`, ": it ended the connection. Perhaps it has too many, or isn't Nova");
    } finally {
      clearTimeout(timer);
    }
    this.isOpen = true;
    // While nothing is on its way, the connection doesn't keep the program from ending.
    this.#client.unref();
  }

  async send(commands: Command[], timeout: number): Promise<Answer[]> {
    if (this.#pending++ === 0) this.#client.ref();
    const timer = setTimeout(() => {
      this.#endWith(new NoAnswer(`no answer from Nova at ${this.#name} within ${timeout / 1000} seconds`));
    }, timeout);
    try {
      return await Promise.all(commands.map(async (command): Promise<Answer> => {
        try {
          const answer: unknown = await this.#client.sendCommand(command, { timeout: undefined });
          timer.refresh();
          if (typeof answer === "number") return String(answer);
          if (command[0] === "HELLO") return helloText(answer);
          return typeof answer === "string" ? answer : unexpected(answer);
        } catch (error) {
          if (error instanceof ErrorReply) {
            timer.refresh();
            return serverError(error);
          }
          const reason = this.#end ?? this.#explain(error, `lost the connection to Nova at ${this.#name}`);
          this.#endWith(reason);
          return reason;
        }
      }));
    } finally {
      clearTimeout(timer);
      if (--this.#pending === 0) this.#client.unref();
    }
  }

  close(): void {
    this.#endWith(new NotConnected("this connection to Nova was closed"));
  }

  #endWith(reason: NotConnected): void {
    if (!this.isOpen) return;
    this.isOpen = false;
    this.#end = reason;
    this.#client.destroy();
  }

  /** Only passes on errors of the system. Those of the library would confuse people who don't know that it is there. */
  #explain(error: unknown, message: string, otherwise = ""): NotConnected {
    if (this.#end) return this.#end;
    const code = error instanceof Error && "code" in error && typeof error.code === "string" ? error.code : undefined;
    return code === undefined ? new NotConnected(message + otherwise) : new NotConnected(`${message} (${code})`, { cause: error });
  }
}

/** Writes the answer to `HELLO` as Nova's own protocol does. Redis has a map for it, and in its version 2 a list. */
function helloText(answer: unknown): string {
  const list: unknown[] = Array.isArray(answer) ? answer : Object.entries(answer ?? {}).flat();
  const words = ["HELLO"];
  for (let index = 0; index < list.length; index += 2) {
    const name = String(list[index]).replace("nova_", "");
    if (["version", "protocol", "features"].includes(name)) words.push(`${name}=${String(list[index + 1])}`);
  }
  return words.join(" ");
}

/** Nova's errors are a code and a text. */
function serverError(error: ErrorReply): ServerError {
  const [, code = "ERR", message = error.message] = /^([A-Z_]+) (.*)$/s.exec(error.message) ?? [];
  // Redis clients know a replica by READONLY, so Nova sends that code over RESP. Its own name is READ_ONLY.
  return new ServerError(code === "READONLY" ? "READ_ONLY" : code, message);
}

/** Says what to do in the words of this package. The server's are for people who write commands. */
function loginError(error: ServerError): ServerError {
  if (error.code === "NOAUTH") return new ServerError("NOAUTH", "this server needs a password. Connect with { password }");
  if (error.message.startsWith("AUTH was sent")) return new ServerError("NO_PASSWORD_SET", "there was a password, but this server has none");
  return error;
}
