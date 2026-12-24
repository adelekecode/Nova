// How the rest of the package talks to a server. Only redis.ts knows how that is done.

import { NotConnected, NovaError, ServerError } from "./errors.ts";

/** The words of a line that Nova understands, such as `["QUERY", "temperature", "0", "1000"]`. No word can become two. */
export type Command = string[];

/** What Nova answered to a command, or why there is no answer. */
export type Answer = string | NovaError;

export interface Connection {
  /**
   * Sends commands together, and returns their answers in the same order. It never throws. Without any answer for `timeout`
   * milliseconds, the connection ends. A command without an answer may have been carried out.
   */
  send(commands: Command[], timeout: number): Promise<Answer[]>;
  readonly isOpen: boolean;
  /** Ends the connection at once. Commands without an answer get `NotConnected`. */
  close(): void;
}

export interface Address {
  host: string;
  port: number;
  user: string | undefined;
  password: string | undefined;
}

/** Opens a connection and logs in. Throws `NotConnected`, or a `ServerError` if the server doesn't want this client. */
export type Open = (address: Address) => Promise<Connection>;

/** How long a server can take to store a batch, in milliseconds. */
const WRITE_TIMEOUT = 15_000;
/** How long reading is tried again while the server is away. */
const READ_RETRIES = 5000;
/** Trying the same password again and again only looks like somebody who guesses it. */
export const LOGIN_PAUSE = 30_000;
/** As many queries as a server runs at once by default. */
const MAX_READERS = 4;

/** Opens connections when they are needed: one for writing, and some for reading, so that a long query holds nobody up. */
export class Connections {
  readonly #address: Address;
  readonly #open: Open;
  readonly #readTimeout: number;
  readonly #opened = new Set<Connection>();
  #writer: Connection | undefined;
  #nextWriter: Promise<Connection> | undefined;
  readonly #idle: Connection[] = [];
  #readers = 0;
  readonly #waiting: (() => void)[] = [];
  #refusal: { error: ServerError; until: number } | undefined;
  #isClosed = false;

  constructor(address: Address, open: Open, readTimeout: number) {
    this.#address = address;
    this.#open = open;
    this.#readTimeout = readTimeout;
  }

  /** Sends commands that write. It never throws, and doesn't try again. */
  async write(commands: Command[]): Promise<Answer[]> {
    try {
      if (!this.#writer?.isOpen) {
        this.#nextWriter ??= this.#connect().finally(() => (this.#nextWriter = undefined));
        this.#writer = await this.#nextWriter;
      }
      const writer = this.#writer;
      const answers = await writer.send(commands, WRITE_TIMEOUT);
      // The next connection to the same address can reach the server that took over, if the address follows the primary.
      if (answers.some(isNotPrimary)) writer.close();
      return answers;
    } catch (error) {
      return commands.map(() => asNovaError(error));
    }
  }

  /**
   * Sends a command and returns the answer. If the connection is lost, it tries again for some seconds. A command that isn't
   * `repeatable` is only sent once. Without an answer for `timeout` milliseconds, it throws `NoAnswer`.
   */
  async read(command: Command, isRepeatable = true, timeout = this.#readTimeout): Promise<string> {
    if (this.#readers < MAX_READERS) this.#readers++;
    else await new Promise<void>((resolve) => this.#waiting.push(resolve));
    try {
      let giveUp = Infinity;
      for (let pause = 50; ; pause = Math.min(2 * pause, 1000)) {
        let answer: Answer;
        let wasSent = false;
        try {
          const connection = this.#takeIdle() ?? (await this.#connect());
          wasSent = true;
          [answer] = (await connection.send([command], timeout)) as [Answer];
          if (isNotPrimary(answer)) connection.close();
          else if (connection.isOpen) this.#idle.push(connection);
        } catch (error) {
          answer = asNovaError(error);
        }
        if (typeof answer === "string") return answer;
        giveUp = Math.min(giveUp, performance.now() + READ_RETRIES);
        const canRepeat = answer instanceof NotConnected && !(answer instanceof NoAnswer) && (isRepeatable || !wasSent);
        if (!canRepeat || this.#isClosed || performance.now() + pause > giveUp) throw answer;
        await new Promise((resolve) => setTimeout(resolve, pause));
      }
    } finally {
      const next = this.#waiting.shift();
      if (next) next();
      else this.#readers--;
    }
  }

  close(): void {
    this.#isClosed = true;
    for (const connection of this.#opened) connection.close();
    this.#opened.clear();
  }

  #takeIdle(): Connection | undefined {
    for (let found; (found = this.#idle.pop()); ) if (found.isOpen) return found;
    return undefined;
  }

  async #connect(): Promise<Connection> {
    if (this.#isClosed) throw new NotConnected("this connection to Nova was closed");
    if (this.#refusal && performance.now() < this.#refusal.until) throw this.#refusal.error;
    this.#refusal = undefined;
    for (const connection of this.#opened) if (!connection.isOpen) this.#opened.delete(connection);
    let connection;
    try {
      connection = await this.#open(this.#address);
    } catch (error) {
      if (isLoginRefused(error)) this.#refusal = { error, until: performance.now() + LOGIN_PAUSE };
      throw error;
    }
    if (this.#isClosed) {
      connection.close();
      throw new NotConnected("this connection to Nova was closed");
    }
    this.#opened.add(connection);
    return connection;
  }
}

/** The connection is there, but the answer took too long. Asking again would only take as long. */
export class NoAnswer extends NotConnected {}

/** Whether the server wants another password. Nothing is right until somebody changes it. */
export function isLoginRefused(error: unknown): error is ServerError {
  return error instanceof ServerError && ["WRONGPASS", "NOAUTH", "NO_PASSWORD_SET"].includes(error.code);
}

/**
 * Whether a server refused a write because it isn't the primary, or can't be sure that it still is. Another server can take
 * over within seconds.
 */
export function isNotPrimary(error: unknown): error is ServerError {
  return error instanceof ServerError && ["READ_ONLY", "REPLACED", "NO_MAJORITY"].includes(error.code);
}

/** Whether a write may have been stored although the server refused it. */
export function mayBeStored(error: unknown): boolean {
  return error instanceof ServerError && error.code === "NO_MAJORITY";
}

/**
 * Whether everything has to wait, because the same command can be right later. `MEMORY_SHORT` isn't one of these: it only
 * concerns new series and may take long, and measurements of all others would have to wait with them.
 */
export function isTemporary(error: NovaError): boolean {
  if (error instanceof ServerError) {
    return ["MEMORY_LIMIT", "DISK_FULL", "IO", "TOO_MANY_ATTEMPTS"].includes(error.code) || isLoginRefused(error) || isNotPrimary(error);
  }
  return true;
}

function asNovaError(error: unknown): NovaError {
  return error instanceof NovaError ? error : new NovaError(String(error), { cause: error });
}
