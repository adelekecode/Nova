import {
  readBackup,
  readBackupStatus,
  readHello,
  readList,
  readName,
  readQuery,
  readRetention,
  readRollups,
  readSeriesName,
  splitWords,
  unexpected,
} from "./answers.ts";
import { type Address, type Command, Connections, isLoginRefused, type Open } from "./connection.ts";
import { checkCount, checkDuration, checkLabelName, checkText, quoted, shown } from "./names.ts";
import { MissingFeature, type NovaError, NotStored, ServerError } from "./errors.ts";
import { Outbox, type Owner, Packer, type Parcel } from "./outbox.ts";
import { type Conditions, Query, selectorText } from "./query.ts";
import { openConnection } from "./redis.ts";
import type { Backup, Duration, Hello, Labels, Measurement, NewMeasurement, QueryAnswer, Retention, Rollup, SeriesName, Time } from "./types.ts";
import { givenUp, measurementOf, refusedError, Writer } from "./writer.ts";

const DEFAULT_PORT = 7422;
/** How many measurements of a `writeMany` wait at once, at most. */
const PART = 20_000;

/** What a server has to be able to do for a command, if not all servers can. COMMANDS.md lists the features. */
const FEATURES: { [command: string]: string } = {
  QUERY: "query",
  EXPLAIN: "query",
  LIST: "lists",
  TOP: "lists",
  MEMORY: "lists",
  RETENTION: "retention",
  ROLLUP: "rollups",
  DELETE: "delete",
  BACKUP: "backup",
  REPLICA: "replication",
};

export interface NovaOptions {
  /** The password, if the server has one. It isn't encrypted on its way. */
  password?: string;
  /** The user whose `password` it is, if the server has several users. If none is named, it is `default`. */
  user?: string;
  /** How long `write`, `writeMany`, and `close` try before they throw `NotStored`. `"30s"` by default. */
  timeout?: Duration;
  /** How long a query can take. `"70s"` by default, which is more than the server allows by default. */
  queryTimeout?: Duration;
  /** How many measurements of `write` and `writeMany` wait in memory at most. 100,000 by default. */
  maxWaiting?: number;
  /** The setting `max_request_bytes` of the server, if that was made smaller than 262,144. */
  maxRequestBytes?: number;
}

export interface WriterOptions {
  /** How many measurements a batch has at most. 1,000 by default. It has fewer if Nova wouldn't take more. */
  maxPoints?: number;
  /** How long a measurement waits for others. `"100ms"` by default. They go earlier once `maxPoints` of them wait. */
  maxDelay?: Duration;
  /** How many measurements wait in memory at most. 100,000 by default. */
  maxWaiting?: number;
  /** How long `flush` and `close` wait before they throw `NotStored`. By default, as long as `connect` was told. */
  timeout?: Duration;
}

/**
 * Connects to Nova, and returns once it has answered. The address is a host with a port, `localhost:7422` by default.
 *
 * Throws `NotConnected` if it can't be reached for some seconds, or a `ServerError` if the password is wrong. Use `new Nova()` in
 * a program that starts without the server.
 */
export async function connect(address?: string, options?: NovaOptions): Promise<Nova> {
  const nova = new Nova(address, options);
  try {
    await nova.ping();
  } catch (error) {
    await nova.close();
    throw error;
  }
  return nova;
}

let open: Open = (address) => openConnection(address);

/** For tests, which have a server of their own. @internal */
export function openWith(other: Open): void {
  open = other;
}

/**
 * Writes and reads measurements. `connect()` makes one, and makes sure that the server is there. `new Nova()` connects when
 * something is written or read. After a lost connection, it connects again by itself.
 *
 * A program needs one of these, and calls `close()` at its end.
 */
export class Nova {
  readonly #connections: Connections;
  readonly #timeout: number;
  readonly #maxRequestBytes: number;
  readonly #packer: Packer;
  readonly #outbox: Outbox;
  /** Every `write` and `writeMany` that isn't over. */
  readonly #writing = new Set<Promise<void>>();
  /** What they wait for at the moment. */
  readonly #calls = new Set<Call>();
  readonly #waitingForRoom: (() => void)[] = [];
  readonly #writers = new Set<Writer>();
  #closing: Promise<void> | undefined;

  constructor(address = "localhost", options: NovaOptions = {}) {
    const { user, password, timeout = "30s", queryTimeout = "70s", maxWaiting = 100_000, maxRequestBytes = 256 * 1024 } = options;
    this.#timeout = checkTimer(timeout, "timeout");
    this.#maxRequestBytes = checkCount(maxRequestBytes, "maxRequestBytes");
    for (const text of [user, password]) {
      // Not shown, because it can be the password.
      if (text !== undefined && (typeof text !== "string" || text === "")) throw new TypeError("user and password are texts, and not empty");
    }
    if (user !== undefined && password === undefined) throw new TypeError("a user needs a password");
    this.#connections = new Connections({ ...readAddress(address), user, password }, open, checkTimer(queryTimeout, "queryTimeout"));
    this.#packer = new Packer(this.#maxRequestBytes);
    // While some are on their way, others gather. So there is no need to wait for more.
    const settings = { maxPoints: 1000, maxDelay: 0, maxWaiting: checkCount(maxWaiting, "maxWaiting"), maxRequestBytes };
    this.#outbox = new Outbox((commands) => this.#connections.write(commands), settings, (failure) => this.#attempted(failure));
  }

  /**
   * Writes a measurement with the present time, or the time that is given. **It is stored when the promise is fulfilled.**
   *
   * Calls at the same time are sent together, so don't wait for each one if you have several. If the server is away, this tries
   * again until `timeout`. Then the promise is rejected with `NotStored`, and nobody goes on trying.
   */
  write(metric: string, value: number, timestamp?: Time): Promise<void>;
  write(metric: string, labels: Labels, value: number, timestamp?: Time): Promise<void>;
  write(...words: [string, number, Time?] | [string, Labels, number, Time?]): Promise<void> {
    return this.#track(this.#write(measurementOf(words)));
  }

  async #write(measurement: NewMeasurement): Promise<void> {
    this.#checkOpen();
    const call = new Call();
    const parcel = this.#packer.pack(measurement, call);
    if (this.#outbox.isFull) {
      throw new NotStored(`not written, because ${this.#outbox.size} measurements wait already`, [parcel.measurement], false, this.#outbox.failure);
    }
    const { left, refused, reason, mayBeStored } = await this.#carryOut(call, [parcel]);
    if (left.length + refused.length > 0) {
      throw new NotStored(mayBeStored ? "not confirmed, and may have been stored" : "not stored", [parcel.measurement], false, reason, mayBeStored);
    }
  }

  /**
   * Writes many measurements in batches. **All of them are stored when the promise is fulfilled.**
   *
   * Nothing is sent if one of them can't be a measurement. If `NotStored` is thrown, it has those without a confirmation, and
   * all others are stored.
   */
  writeMany(measurements: readonly NewMeasurement[]): Promise<void> {
    return this.#track(this.#writeMany(measurements));
  }

  async #writeMany(measurements: readonly NewMeasurement[]): Promise<void> {
    this.#checkOpen();
    if (!Array.isArray(measurements)) throw new TypeError("writeMany() needs an array");
    const call = new Call();
    const parcels = measurements.map((measurement: NewMeasurement, index) => {
      try {
        return this.#packer.pack(measurement, call);
      } catch (error) {
        if (error instanceof Error) error.message = `measurement ${index}: ${error.message}`;
        throw error;
      }
    });
    const refused: Measurement[] = [];
    let refusal: NovaError | undefined;
    let mayBeStored = false;
    for (let start = 0; start < parcels.length; ) {
      await this.#untilRoom();
      const part = parcels.slice(start, start + Math.min(PART, this.#outbox.room));
      const result = await this.#carryOut(call, part);
      refused.push(...result.refused);
      if (result.refused.length > 0) refusal = result.reason;
      start += part.length;
      mayBeStored ||= result.mayBeStored;
      if (result.left.length > 0 || part.length === 0) {
        const points = [...refused, ...result.left, ...parcels.slice(start).map(({ measurement }) => measurement)];
        throw new NotStored(givenUp(`${points.length} of ${parcels.length}`, mayBeStored), points, false, result.reason ?? this.#outbox.failure, mayBeStored);
      }
    }
    if (refused.length > 0) throw refusedError(refused, refusal);
  }

  /** Returns a `Writer`, which collects measurements and writes them while the program goes on. */
  writer(options: WriterOptions = {}): Writer {
    this.#checkOpen();
    const { maxPoints = 1000, maxDelay = "100ms", maxWaiting = 100_000, timeout = this.#timeout } = options;
    const writer = new Writer((commands) => this.#connections.write(commands), this.#packer, {
      maxPoints: checkCount(maxPoints, "maxPoints"),
      maxDelay: checkTimer(maxDelay, "maxDelay"),
      maxWaiting: checkCount(maxWaiting, "maxWaiting"),
      timeout: checkTimer(timeout, "timeout"),
      maxRequestBytes: this.#maxRequestBytes,
    }, () => this.#writers.delete(writer));
    this.#writers.add(writer);
    return writer;
  }

  /**
   * Asks for every series of a metric, or those whose labels fulfill the conditions. `Query` has the methods that say more.
   *
   * ```ts
   * const series = await nova.query("temperature", { room: "kitchen" }).last("24h").average().every("1h");
   * ```
   */
  query(metric: string, conditions?: Conditions): Query {
    return new Query((command) => this.#read(command), { selector: selectorText(metric, conditions) });
  }

  /**
   * Sends a query as it would be written in `nova-cli`, such as `QUERY temperature 0 1800000000000 MAX BY room`. Times are in
   * milliseconds. Don't put text from somebody else into the line: `query()` is there for that.
   */
  async queryLine(line: string): Promise<QueryAnswer> {
    const command = lineWords(line);
    if (command[0]?.toUpperCase() !== "QUERY") throw new RangeError("queryLine() needs a line that starts with QUERY. command() takes any other");
    return readQuery(await this.#read(command));
  }

  /**
   * Sends any command of Nova as it is, such as `RETENTION SET temperature 30d`, and returns the answer as text. COMMANDS.md in
   * Nova's repository describes them. Don't put text from somebody else into the line.
   *
   * It is only sent once. If the connection is lost before the answer, nobody knows whether it was carried out.
   */
  async command(line: string): Promise<string> {
    const command = lineWords(line);
    const name = command[0]?.toUpperCase() ?? "";
    if (name === "") throw new RangeError("the line is empty");
    // These would change the connection, which other calls use as well.
    if (["AUTH", "HELLO", "QUIT", "RESET", "SELECT", "CLIENT"].includes(name)) throw new RangeError(`${name} is up to this package`);
    return this.#read(command, false);
  }

  /** The names of all metrics. */
  metrics(): Promise<string[]> {
    return this.#list(["METRICS"], readName);
  }

  /** The names of all labels, or of those that a metric has. */
  async labels(metric?: string, conditions?: Conditions): Promise<string[]> {
    return this.#list(["LABELS", ...optionalSelector(metric, conditions)], readName);
  }

  /** The values of a label, in all series or in those of a metric. */
  async values(label: string, metric?: string, conditions?: Conditions): Promise<string[]> {
    if (typeof label !== "string" || label === "") throw new TypeError("the name of a label is a text, and not empty");
    // Series from a Redis client can have names of labels that this package wouldn't write.
    return this.#list(["VALUES", quoted(checkLabelName(label)), ...optionalSelector(metric, conditions)], readName);
  }

  /** The series of a metric. */
  async series(metric: string, conditions?: Conditions): Promise<SeriesName[]> {
    return this.#list(["SERIES", selectorText(metric, conditions)], readSeriesName);
  }

  /** How long points are kept. */
  async retention(): Promise<Retention> {
    return readRetention(await this.#read(["RETENTION"]));
  }

  /** Every rollup, and how far it is. */
  async rollups(): Promise<Rollup[]> {
    return readRollups(await this.#read(["ROLLUP"]));
  }

  /**
   * Adds a rollup, or changes how long the values of one are kept. Needs the right `admin`.
   *
   * ```ts
   * await nova.setRollup("cpu", "1m", { functions: ["MAX", "COUNT"], keep: "1y" });
   * ```
   *
   * The width is such as `"1m"`, the functions are those of `MIN`, `MAX`, `SUM`, and `COUNT` (all of them if there are none),
   * and the limit is such as `"30d"`. COMMANDS.md in Nova's repository describes them.
   */
  async setRollup(selector: string, every: string, options: { functions?: string[]; keep?: string; name?: string } = {}): Promise<void> {
    const words = ["ROLLUP", "SET", checkText(selector, "a selector"), "EVERY", checkText(every, "the width")];
    if (options.functions?.length) words.push("OF", options.functions.map((name) => checkText(name, "a function")).join(","));
    if (options.keep !== undefined) words.push("KEEP", checkText(options.keep, "the limit"));
    if (options.name !== undefined) words.push("AS", checkText(options.name, "the name"));
    // Sent again, it changes nothing.
    expectOk(await this.#read(words));
  }

  /** Stops a rollup. Its values stay, as ordinary series. Needs the right `admin`. */
  async removeRollup(name: string): Promise<void> {
    expectOk(await this.#read(["ROLLUP", "REMOVE", checkText(name, "the name")], false));
  }

  /**
   * Makes a backup with this name in the server's directory for backups, and returns once it is complete. Needs the right
   * `admin`.
   *
   * That can take hours, so this waits for `timeout`, `"24h"` by default. If the connection is lost, the backup goes on, and
   * `backupStatus()` tells how it ended.
   */
  async backup(name: string, options: { timeout?: Duration } = {}): Promise<Backup> {
    const timeout = checkTimer(options.timeout ?? "24h", "timeout");
    // Sent again, it would be refused, because the name is taken.
    return readBackup(await this.#read(["BACKUP", "START", checkText(name, "the name")], false, timeout));
  }

  /** Whether a backup is being made, how the last one ended, and which is the newest, with the fields that COMMANDS.md lists. */
  async backupStatus(): Promise<Record<string, string>> {
    return readBackupStatus(await this.#read(["BACKUP", "STATUS"]));
  }

  /**
   * Which version of Nova the server has and what it can do, or nothing if it is older than this question. Another server can
   * answer after the connection was lost.
   *
   * ```ts
   * const hasRollups = (await nova.hello())?.features.includes("rollups");
   * ```
   */
  async hello(): Promise<Hello | undefined> {
    return readHello(await this.#read(["HELLO"]));
  }

  /** Makes sure that the server answers. */
  async ping(): Promise<void> {
    await this.#read(["PING"]);
  }

  /**
   * Waits until everything is stored that was written, also by writers, and ends the connection.
   *
   * Throws `NotStored` with what writers couldn't store within `timeout`. What `write` and `writeMany` couldn't store is in
   * their own errors. Queries that are still on their way end with `NotConnected`.
   */
  close(): Promise<void> {
    return (this.#closing ??= this.#close());
  }

  async #close(): Promise<void> {
    const results = await Promise.allSettled([...this.#writers].map((writer) => writer.close()));
    await Promise.allSettled(this.#writing);
    this.#connections.close();
    const errors = results.flatMap((result) => (result.status === "rejected" ? [result.reason as NotStored] : []));
    const points = errors.flatMap((error) => error.points);
    const mayBeStored = errors.some((error) => error.mayBeStored);
    if (points.length > 0) throw new NotStored(givenUp(points.length, mayBeStored), points, false, errors[0]!.cause, mayBeStored);
  }

  #checkOpen(): void {
    if (this.#closing) throw new Error("this connection to Nova was closed");
  }

  async #track(write: Promise<void>): Promise<void> {
    this.#writing.add(write);
    try {
      await write;
    } finally {
      this.#writing.delete(write);
    }
  }

  async #read(command: Command, isRepeatable?: boolean, timeout?: number): Promise<string> {
    this.#checkOpen();
    try {
      return await this.#connections.read(command, isRepeatable, timeout);
    } catch (error) {
      throw (await this.#missingFeature(command, error)) ?? error;
    }
  }

  /** If the server doesn't know a command, this finds out what it lacks. */
  async #missingFeature(command: Command, error: unknown): Promise<MissingFeature | undefined> {
    const feature = FEATURES[command[0]!.toUpperCase()];
    if (feature === undefined || !(error instanceof ServerError) || !error.message.startsWith("unknown command")) return undefined;
    // Without an answer, the error of the server has to do.
    const hello = await this.hello().catch(() => undefined);
    return hello && !hello.features.includes(feature) ? new MissingFeature(feature, hello.version) : undefined;
  }

  /** Reads a list to its end, in as many parts as the server makes of it. */
  async #list<Name>(words: Command, read: (word: string) => Name): Promise<Name[]> {
    const all: Name[] = [];
    for (let after: string[] = []; ; ) {
      const { names, hasMore } = readList(await this.#read(["LIST", ...words, ...after]));
      for (const name of names) all.push(read(name));
      // A list without an end would otherwise be read forever.
      if (!hasMore || names.length === 0) return all;
      after = ["AFTER", names.at(-1)!];
    }
  }

  /** Waits for what becomes of some measurements, but not longer than `timeout`. */
  async #carryOut(call: Call, parcels: Parcel[]): Promise<Result> {
    const over = call.start(parcels.length);
    this.#calls.add(call);
    for (const parcel of parcels) this.#outbox.add(parcel);
    // The server has refused the password a moment ago.
    if (isLoginRefused(this.#outbox.failure)) call.end(this.#outbox.failure);
    const timer = setTimeout(() => call.end(this.#outbox.failure), this.#timeout);
    await over;
    clearTimeout(timer);
    this.#calls.delete(call);
    const left = parcels.filter((parcel) => !parcel.isOver);
    this.#outbox.drop(left);
    const mayBeStored = left.some((parcel) => parcel.mayBeStored);
    return { left: left.map(({ measurement }) => measurement), refused: call.refused, reason: call.reason, mayBeStored };
  }

  #attempted(failure: NovaError | undefined): void {
    if (isLoginRefused(failure)) for (const call of this.#calls) call.end(failure);
    for (const resolve of this.#waitingForRoom.splice(0)) resolve();
  }

  /** Waits while there is no room for more. Nobody knows when a server that is away comes back, so this doesn't wait for it. */
  async #untilRoom(): Promise<void> {
    while (this.#outbox.isFull && this.#outbox.failure === undefined) {
      await new Promise<void>((resolve) => this.#waitingForRoom.push(resolve));
    }
  }
}

interface Result {
  /** Nobody knows what became of these, because there was no answer in time. */
  left: Measurement[];
  refused: Measurement[];
  reason: NovaError | undefined;
  /** Whether some of `left` may have been stored. */
  mayBeStored: boolean;
}

/** A call of `write` or `writeMany`, which waits for its measurements. */
class Call implements Owner {
  #missing = 0;
  #resolve = (): void => {};
  refused: Measurement[] = [];
  /** Why not everything is stored. */
  reason: NovaError | undefined;

  start(count: number): Promise<void> {
    this.#missing = count;
    this.refused = [];
    this.reason = undefined;
    if (count === 0) return Promise.resolve();
    return new Promise((resolve) => (this.#resolve = resolve));
  }

  onStored(): void {
    if (--this.#missing === 0) this.#resolve();
  }

  onRefused({ measurement }: Parcel, reason: ServerError): void {
    this.refused.push(measurement);
    this.reason = reason;
    this.onStored();
  }

  /** Gives up what is missing. */
  end(reason: NovaError | undefined): void {
    this.reason = reason ?? this.reason;
    this.#resolve();
  }
}

function expectOk(answer: string): void {
  if (answer !== "OK") throw unexpected(answer);
}

function checkTimer(duration: Duration, name: string): number {
  const milliseconds = checkDuration(duration);
  // The most that a timer of Node can do.
  if (milliseconds > 2 ** 31 - 1) throw new RangeError(`${name} is too long`);
  return milliseconds;
}

/** Reads `host`, `host:port`, or `[::1]:port`. */
function readAddress(address: string): Pick<Address, "host" | "port"> {
  if (typeof address !== "string") throw new TypeError("the address is a text such as localhost:7422");
  const found = /^(?:\[([0-9A-Fa-f:.]+)\]|([A-Za-z0-9._-]+))(?::([0-9]{1,5}))?$/.exec(address);
  const port = Number(found?.[3] ?? DEFAULT_PORT);
  if (!found || port < 1 || port > 65_535) {
    // It can have a password in it.
    throw new RangeError("the address is written as host:port, such as localhost:7422. A password is an option of its own");
  }
  return { host: (found[1] ?? found[2])!, port };
}

function optionalSelector(metric: string | undefined, conditions: Conditions | undefined): string[] {
  if (metric === undefined) {
    if (conditions !== undefined) throw new TypeError("conditions need the name of a metric");
    return [];
  }
  const selector = selectorText(metric, conditions);
  // Without braces, such a metric would be taken for the option.
  return [/^(?:AFTER|LIMIT)$/i.test(selector) ? `${selector}{}` : selector];
}

function lineWords(line: string): Command {
  if (typeof line !== "string") throw new TypeError("a line is a text");
  const words = splitWords(checkText(line, "a line"));
  if (!words) throw new RangeError(`a brace or a quote isn't closed: ${shown(line)}`);
  return words;
}
