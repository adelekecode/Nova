import { type Answer, type Command, isLoginRefused } from "./connection.ts";
import { type NovaError, NotStored, type ServerError } from "./errors.ts";
import { Outbox, type OutboxSettings, type Owner, type Packer } from "./outbox.ts";
import type { Labels, Measurement, NewMeasurement, Time } from "./types.ts";

/**
 * Collects measurements and writes them in batches while the program goes on. `nova.writer()` makes one.
 *
 * **A measurement is stored once `flush` or `close` is done.** Nova has then confirmed everything that was added before.
 * After `add` alone, it is only in the memory of this program, and lost if that ends without `close`.
 *
 * While the server can't be reached, measurements are kept and sent again and again. This is safe, because one with the same
 * series and time replaces the one before.
 */
export class Writer {
  readonly #outbox: Outbox;
  readonly #packer: Packer;
  readonly #timeout: number;
  readonly #owner: Owner;
  readonly #closed: () => void;
  /** How many were added, and how many of these were stored or refused. */
  #added = 0;
  #finished = 0;
  /** Refused, and not reported yet. */
  #refused: Measurement[] = [];
  #refusal: ServerError | undefined;
  /** Whether some of those that were given up may have been stored. */
  #leftMayBeStored = false;
  /** Every `flush` and `close` that waits. */
  readonly #waiting = new Set<Waiting>();
  /** What was given up when the writer ended. */
  #left: Measurement[] = [];
  #closing: Promise<void> | undefined;

  /** @internal */
  constructor(
    send: (commands: Command[]) => Promise<Answer[]>,
    packer: Packer,
    settings: OutboxSettings & { timeout: number },
    closed: () => void,
  ) {
    this.#packer = packer;
    this.#timeout = settings.timeout;
    this.#closed = closed;
    this.#owner = {
      onStored: () => void this.#finished++,
      onRefused: ({ measurement }, reason) => {
        this.#finished++;
        // Each of them reports it, so that none of them says that everything is stored.
        for (const { refused } of this.#waiting) refused.push(measurement);
        if (this.#waiting.size === 0) this.#refused.push(measurement);
        this.#refusal = reason;
      },
    };
    this.#outbox = new Outbox(send, settings, () => {
      for (const { check } of this.#waiting) check();
    });
  }

  /**
   * Adds a measurement with the present time, or the time that is given. **It isn't stored yet when this returns.**
   *
   * Throws a `TypeError` or `RangeError` if this can't be a measurement. Throws `NotStored` with this measurement if too many
   * wait already, or if earlier ones were refused. Those stay here until `flush` or `close` reports them.
   */
  add(metric: string, value: number, timestamp?: Time): void;
  add(metric: string, labels: Labels, value: number, timestamp?: Time): void;
  add(...words: [string, number, Time?] | [string, Labels, number, Time?]): void {
    this.#checkOpen();
    const parcel = this.#packer.pack(measurementOf(words), this.#owner);
    if (this.#refused.length > 0) throw new NotStored("not added, because earlier ones were refused", [parcel.measurement], false, this.#refusal);
    if (this.#outbox.isFull) {
      const message = `not added, because ${this.#outbox.size} wait already. Await flush() now and then`;
      throw new NotStored(message, [parcel.measurement], false, this.#outbox.failure);
    }
    this.#added++;
    this.#outbox.add(parcel);
  }

  /** How many measurements wait to be stored. */
  get waiting(): number {
    return this.#outbox.size;
  }

  /** Whether as many wait as there can be. `add` then throws, until you await `flush`. */
  get isFull(): boolean {
    return this.#outbox.isFull;
  }

  /**
   * Waits until everything is stored that was added so far.
   *
   * Throws `NotStored` if the server refused some of it. It has stored the rest. Also throws it if that takes longer than
   * `timeout`, or if the server wants another password. The measurements then still wait, and the writer goes on trying.
   */
  async flush(): Promise<void> {
    this.#checkOpen();
    const { isDone, refused } = await this.#untilFinished();
    if (isDone) {
      if (refused.length > 0) throw refusedError(refused, this.#refusal);
      return;
    }
    const isOver = this.#left.length > 0;
    const parcels = isOver ? [] : this.#outbox.parcels();
    const left = isOver ? this.#left : parcels.map((parcel) => parcel.measurement);
    // The others still wait. The next call says what became of them.
    if (!isOver && refused.length > 0) throw refusedError(refused, this.#refusal);
    const mayBeStored = isOver ? this.#leftMayBeStored : parcels.some((parcel) => parcel.mayBeStored);
    const count = isOver ? left.length + refused.length : left.length;
    const waitText = mayBeStored ? "still wait for a confirmation, and may have been stored" : "still wait to be stored";
    const message = isOver ? givenUp(count, mayBeStored) : `${count} ${waitText}`;
    throw new NotStored(message, [...refused, ...left], !isOver, this.#outbox.failure, mayBeStored);
  }

  /** Does the same as `flush`, and ends the writer. What isn't stored by then is only in the error. */
  close(): Promise<void> {
    return (this.#closing ??= this.#close());
  }

  async #close(): Promise<void> {
    const { refused } = await this.#untilFinished();
    const parcels = this.#outbox.stop();
    this.#left = parcels.map((parcel) => parcel.measurement);
    this.#leftMayBeStored = parcels.some((parcel) => parcel.mayBeStored);
    this.#closed();
    for (const { end } of this.#waiting) end();
    if (this.#left.length > 0) {
      const points = [...refused, ...this.#left];
      throw new NotStored(givenUp(points.length, this.#leftMayBeStored), points, false, this.#outbox.failure, this.#leftMayBeStored);
    }
    if (refused.length > 0) throw refusedError(refused, this.#refusal);
  }

  #checkOpen(): void {
    if (this.#closing) throw new Error("the writer is closed");
  }

  /** Waits for everything that was added so far, but not for too long. Also returns what was refused and isn't reported yet. */
  async #untilFinished(): Promise<{ isDone: boolean; refused: Measurement[] }> {
    const wanted = this.#added;
    const isDone = () => this.#finished >= wanted;
    const refused = this.#refused;
    this.#refused = [];
    if (!isDone()) {
      await new Promise<void>((resolve) => {
        const end = () => {
          clearTimeout(timer);
          this.#waiting.delete(waiting);
          resolve();
        };
        const check = () => {
          if (isDone() || isLoginRefused(this.#outbox.failure)) end();
        };
        const timer = setTimeout(end, this.#timeout);
        const waiting = { refused, check, end };
        this.#waiting.add(waiting);
        this.#outbox.hurry();
        check();
      });
    }
    return { isDone: isDone(), refused };
  }
}

interface Waiting {
  refused: Measurement[];
  check(): void;
  end(): void;
}

/** Says that measurements were given up. A server that answered `NO_MAJORITY` may have stored them, and nobody can tell. */
export function givenUp(count: number | string, mayBeStored: boolean): string {
  return mayBeStored ? `${count} weren't confirmed, and may have been stored` : `${count} were not stored`;
}

export function refusedError(points: Measurement[], reason: NovaError | undefined): NotStored {
  return new NotStored(`Nova refused ${points.length} of them`, points, false, reason);
}

/** Puts the arguments of `write` and `add` together. */
export function measurementOf([metric, ...words]: [string, number, Time?] | [string, Labels, number, Time?]): NewMeasurement {
  // Without labels, the value comes second. Whatever else is wrong, the check of each part says so.
  const [labels, value, timestamp] = (typeof words[0] === "object" ? words : [{}, ...words]) as [Labels, number, Time?];
  return timestamp === undefined ? { metric, labels, value } : { metric, labels, value, timestamp };
}
