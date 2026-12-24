// Measurements that wait to be stored, and the loop that sends them in batches.

import { type Answer, type Command, isLoginRefused, isTemporary, LOGIN_PAUSE, mayBeStored } from "./connection.ts";
import { type NovaError, ServerError } from "./errors.ts";
import { checkLabels, checkMetric, checkSeriesSize, checkTime, numberText, seriesText, utf8Bytes } from "./names.ts";
import { unexpected } from "./answers.ts";
import type { Measurement, NewMeasurement } from "./types.ts";

/** What a batch can take in the server's log, and what it takes there without points. */
const MAX_LOG_BYTES = 16 * 1024;
const EMPTY_LOG_BYTES = 4;
/** The most that the header of a request and the word BATCH take. */
const REQUEST_START_BYTES = 32;
/** Batches that are sent before their answers are read. Nova stores such batches together, which is faster. */
const MAX_BATCHES = 64;
/** Pauses in milliseconds after a failure, each twice as long as the one before while nothing is stored. */
const FIRST_PAUSE = 100;
const LAST_PAUSE = 5000;
/** How far the time of a measurement can be ahead, if several of a series come in the same millisecond. */
const MAX_AHEAD = 10_000;

/** Somebody who wants to know what became of a measurement. */
export interface Owner {
  onStored(parcel: Parcel): void;
  onRefused(parcel: Parcel, reason: ServerError): void;
}

/** A measurement on its way. */
export interface Parcel {
  readonly measurement: Measurement;
  readonly series: string;
  readonly words: [series: string, timestamp: string, value: string];
  readonly requestBytes: number;
  readonly logBytes: number;
  readonly owner: Owner;
  /** A batch with other series was refused, so this has to go without them. */
  isAlone: boolean;
  /** Stored, refused, or given up. */
  isOver: boolean;
  /** A server refused it, but may have stored it anyway. */
  mayBeStored: boolean;
}

export interface OutboxSettings {
  /** How many measurements a batch has at most. */
  maxPoints: number;
  maxRequestBytes: number;
  /** How many milliseconds a measurement waits for others. */
  maxDelay: number;
  /** How many wait in memory at most. */
  maxWaiting: number;
}

export class Outbox {
  readonly #send: (commands: Command[]) => Promise<Answer[]>;
  readonly #settings: OutboxSettings;
  /** Is told after each attempt why it failed, if it did. */
  readonly #attempted: (failure: NovaError | undefined) => void;
  #parcels: Parcel[] = [];
  #size = 0;
  #isRunning = false;
  #isStopped = false;
  #isUrgent = false;
  /** When the oldest has to be sent. */
  #due = 0;
  #wake: (() => void) | undefined;
  /** Why the last attempt failed. Its measurements still wait, or were given up. */
  failure: NovaError | undefined;

  constructor(
    send: (commands: Command[]) => Promise<Answer[]>,
    settings: OutboxSettings,
    attempted: (failure: NovaError | undefined) => void,
  ) {
    this.#send = send;
    this.#settings = settings;
    this.#attempted = attempted;
  }

  /** How many wait. */
  get size(): number {
    return this.#size;
  }

  /** How many more can wait. */
  get room(): number {
    return Math.max(0, this.#settings.maxWaiting - this.#size);
  }

  get isFull(): boolean {
    return this.room === 0;
  }

  /** Everything that waits. */
  parcels(): Parcel[] {
    return this.#parcels.filter((parcel) => !parcel.isOver);
  }

  add(parcel: Parcel): void {
    this.#parcels.push(parcel);
    this.#size++;
    if (this.#size === 1) this.#due = performance.now() + this.#settings.maxDelay;
    if (!this.#isRunning) void this.#run();
    else if (this.#size === this.#enough) this.#wake?.();
  }

  /** Sends everything that waits now without waiting for more. */
  hurry(): void {
    this.#isUrgent = this.#size > 0;
    this.#wake?.();
  }

  /** Gives up some measurements. They can be stored anyway if they were sent already. */
  drop(parcels: Iterable<Parcel>): void {
    for (const parcel of parcels) this.#end(parcel);
    if (this.#size === 0) this.#wake?.();
  }

  /** Gives up everything, and returns it. Nothing is sent after this. */
  stop(): Parcel[] {
    const left = this.parcels();
    this.#isStopped = true;
    this.drop(left);
    this.#wake?.();
    return left;
  }

  /** So many are sent without waiting for more. */
  get #enough(): number {
    return Math.min(this.#settings.maxPoints, this.#settings.maxWaiting);
  }

  async #run(): Promise<void> {
    this.#isRunning = true;
    let pause = 0;
    while (this.#size > 0 && !this.#isStopped) {
      if (pause > 0) await this.#sleep(pause, () => this.#size === 0 || this.#isStopped);
      else await this.#sleep(this.#due - performance.now(), () => this.#isUrgent || this.#size >= this.#enough || this.#size === 0 || this.#isStopped);
      // So that everything that is added at the same time is sent together.
      await new Promise((resolve) => setImmediate(resolve));
      const batches = this.#divide();
      if (batches.length === 0 || this.#isStopped) continue;
      this.#isUrgent = false;
      const answers = await this.#send(batches.map((batch) => ["BATCH", ...batch.flatMap((parcel) => parcel.words)]));
      if (this.#isStopped) break;
      this.failure = this.#finish(batches, answers);
      if (this.failure === undefined) {
        pause = 0;
        const isAgain = batches.some((batch) => batch.some((parcel) => !parcel.isOver));
        this.#due = performance.now() + (isAgain ? 0 : this.#settings.maxDelay);
      } else if (isLoginRefused(this.failure)) {
        pause = LOGIN_PAUSE;
      } else {
        // A server that stores some of it is busy, and not away.
        pause = batches[0]![0]!.isOver ? FIRST_PAUSE : Math.min(Math.max(2 * pause, FIRST_PAUSE), LAST_PAUSE);
      }
      this.#attempted(this.failure);
    }
    this.#isRunning = false;
    if (this.#size === 0 && !this.#isStopped) this.failure = undefined;
  }

  /** Waits until something happens that `isOver` looks for, but not longer than that. */
  async #sleep(milliseconds: number, isOver: () => boolean): Promise<void> {
    if (milliseconds <= 0) return;
    let timer: NodeJS.Timeout | undefined;
    await new Promise<void>((resolve) => {
      timer = setTimeout(resolve, milliseconds);
      this.#wake = () => {
        if (isOver()) resolve();
      };
      this.#wake();
    });
    clearTimeout(timer);
    this.#wake = undefined;
  }

  /** Divides what waits into batches, without removing it. */
  #divide(): Parcel[][] {
    this.#parcels = this.parcels();
    const { maxPoints, maxRequestBytes } = this.#settings;
    const batches: Parcel[][] = [];
    let batch: Parcel[] = [];
    let requestBytes = 0, logBytes = 0;
    for (const parcel of this.#parcels) {
      requestBytes += parcel.requestBytes;
      logBytes += parcel.logBytes;
      const last = batch.at(-1);
      const fits = last !== undefined && batch.length < maxPoints && requestBytes <= maxRequestBytes && logBytes <= MAX_LOG_BYTES
        && last.isAlone === parcel.isAlone && (!parcel.isAlone || last.series === parcel.series);
      if (!fits) {
        if (batches.length === MAX_BATCHES) break;
        batches.push((batch = []));
        requestBytes = REQUEST_START_BYTES + parcel.requestBytes;
        logBytes = EMPTY_LOG_BYTES + parcel.logBytes;
      }
      batch.push(parcel);
    }
    return batches;
  }

  /** Tells the owners what became of their measurements, and returns why the others have to wait. */
  #finish(batches: Parcel[][], answers: Answer[]): NovaError | undefined {
    let failure: NovaError | undefined;
    // Once something has to be sent again, so has everything after it, even if it is stored. Otherwise, an older value could
    // replace a newer one for the same time.
    let isOrderLost = false;
    let start = 0;
    for (const [index, batch] of batches.entries()) {
      const answer = answers[index]!;
      if (answer === "OK") {
        if (!isOrderLost) for (const parcel of batch) if (this.#end(parcel)) parcel.owner.onStored(parcel);
      } else if (typeof answer === "string" || !(answer instanceof ServerError) || isTemporary(answer)) {
        failure ??= typeof answer === "string" ? unexpected(answer) : answer;
        if (mayBeStored(answer)) for (const parcel of batch) parcel.mayBeStored = true;
        isOrderLost = true;
      } else if (batch.some((parcel) => parcel.series !== batch[0]!.series)) {
        // The server stores all of a batch or nothing. One new series too many mustn't cost the others their place.
        this.#parcels.splice(start, batch.length, ...bySeries(batch));
        isOrderLost = true;
      } else if (!isOrderLost) {
        for (const parcel of batch) if (this.#end(parcel)) parcel.owner.onRefused(parcel, answer);
      }
      start += batch.length;
    }
    return failure;
  }

  /** Returns false if that happened already, such as when somebody gave up waiting. */
  #end(parcel: Parcel): boolean {
    if (parcel.isOver) return false;
    parcel.isOver = true;
    this.#size--;
    return true;
  }
}

function bySeries(batch: Parcel[]): Parcel[] {
  for (const parcel of batch) parcel.isAlone = true;
  return [...Map.groupBy(batch, (parcel) => parcel.series).values()].flat();
}

/** Checks measurements, because the server refuses a whole batch if one in it is wrong, and gives them a time. */
export class Packer {
  readonly #maxRequestBytes: number;
  /** The last time that was given to each series. */
  readonly #given = new Map<string, number>();
  #now = 0;
  #cleanAt = 10_000;

  constructor(maxRequestBytes: number) {
    this.#maxRequestBytes = maxRequestBytes;
  }

  pack({ metric, labels, value, timestamp }: NewMeasurement, owner: Owner): Parcel {
    const pairs = checkLabels(labels ?? {});
    checkSeriesSize(checkMetric(metric), pairs);
    const series = seriesText(metric, pairs);
    const valueText = numberText(value);
    const time = timestamp === undefined ? this.#timeFor(series) : checkTime(timestamp);
    const words: Parcel["words"] = [series, String(time), valueText];
    const requestBytes = words.reduce((bytes, word) => bytes + argumentBytes(utf8Bytes(word)), 0);
    if (REQUEST_START_BYTES + requestBytes > this.#maxRequestBytes) throw new RangeError("the measurement needs more than maxRequestBytes");
    return {
      measurement: { metric, labels: Object.fromEntries(pairs), value, timestamp: time },
      series,
      words,
      requestBytes,
      logBytes: pairs.reduce((bytes, [name, text]) => bytes + 2 + utf8Bytes(name) + utf8Bytes(text), 19 + metric.length),
      owner,
      isAlone: false,
      isOver: false,
      mayBeStored: false,
    };
  }

  /**
   * Nova keeps one value for a series and a time. So the second measurement in the same millisecond gets the next one, or it
   * would silently replace the first.
   */
  #timeFor(series: string): number {
    const now = Date.now();
    // Somebody set the clock back. Corrections of a few milliseconds are normal.
    if (now < this.#now - 1000) this.#given.clear();
    this.#now = now;
    if (this.#given.size >= this.#cleanAt) {
      for (const [name, time] of this.#given) if (time < now) this.#given.delete(name);
      this.#cleanAt = Math.max(10_000, 2 * this.#given.size);
    }
    const time = Math.max(now, (this.#given.get(series) ?? 0) + 1);
    if (time - now > MAX_AHEAD) {
      throw new RangeError(`Nova keeps one value of a series for each millisecond, and ${series} gets more. Add them up first`);
    }
    this.#given.set(series, time);
    return time;
  }
}

function argumentBytes(bytes: number): number {
  return bytes + String(bytes).length + 5;
}
