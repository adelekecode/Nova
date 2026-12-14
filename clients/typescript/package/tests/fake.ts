// A server that answers like Nova does, or as it is told. It takes the place of the connection.

import type { Answer, Command, Connection } from "../src/connection.ts";
import { NotConnected, ServerError } from "../src/errors.ts";
import { openWith } from "../src/nova.ts";

export type Stored = [series: string, timestamp: string, value: string];

export class FakeServer {
  /** The points of each batch that was stored. */
  batches: Stored[][] = [];
  /** All commands, whatever became of them. */
  commands: Command[] = [];
  /** How often commands were sent together. */
  sendings = 0;
  connections = 0;
  isAway = false;
  /** Returns an error for a batch, or nothing to store it. */
  behave: (batch: Stored[]) => Answer | undefined = () => undefined;
  /** Answers other commands. */
  answer: (command: Command) => Answer = () => "PONG";
  /** Why a login fails, if it does. */
  login: ServerError | undefined;
  #gate = Promise.resolve();
  #open = (): void => {};

  constructor() {
    openWith(async () => {
      this.connections++;
      if (this.isAway) throw new NotConnected("away");
      if (this.login) throw this.login;
      return new FakeConnection(this);
    });
  }

  /** Lets nothing through until `letGo`. */
  hold(): void {
    this.#gate = new Promise((resolve) => (this.#open = resolve));
  }

  letGo(): void {
    this.#open();
  }

  async take(commands: Command[]): Promise<Answer[]> {
    await this.#gate;
    this.sendings++;
    if (this.isAway) return commands.map(() => new NotConnected("away"));
    return commands.map((command) => {
      this.commands.push(command);
      if (command[0] !== "BATCH") return this.answer(command);
      const batch: Stored[] = [];
      for (let index = 1; index < command.length; index += 3) batch.push(command.slice(index, index + 3) as Stored);
      const error = this.behave(batch);
      if (error === undefined) this.batches.push(batch);
      return error ?? "OK";
    });
  }

  /** Every point that was stored, in the order in which that happened. */
  get all(): Stored[] {
    return this.batches.flat();
  }

  /** The last value of each series and time. */
  get stored(): { [point: string]: string } {
    return Object.fromEntries(this.all.map(([series, timestamp, value]) => [`${series} ${timestamp}`, value]));
  }
}

class FakeConnection implements Connection {
  readonly #server: FakeServer;
  isOpen = true;
  #closed = (): void => {};
  readonly #end = new Promise<void>((resolve) => (this.#closed = resolve));

  constructor(server: FakeServer) {
    this.#server = server;
  }

  async send(commands: Command[]): Promise<Answer[]> {
    const lost = commands.map(() => new NotConnected("lost"));
    if (!this.isOpen) return lost;
    const answers = await Promise.race([this.#server.take(commands), this.#end.then(() => lost)]);
    if (answers.some((answer) => answer instanceof NotConnected)) this.isOpen = false;
    return answers;
  }

  close(): void {
    this.isOpen = false;
    this.#closed();
  }
}

export async function until(condition: () => boolean): Promise<void> {
  const deadline = performance.now() + 10_000;
  while (!condition()) {
    if (performance.now() > deadline) throw new Error("this didn't happen within 10 seconds");
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
}
