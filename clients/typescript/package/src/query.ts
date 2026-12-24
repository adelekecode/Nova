import { readQuery } from "./answers.ts";
import type { Command } from "./connection.ts";
import {
  checkCount, checkDuration, checkLabelName, checkLabelValue, checkMetric, checkText, checkTime, entries, labelName, MAX_TIME, quoted, shown,
} from "./names.ts";
import type { Duration, Point, QueryAnswer, Time } from "./types.ts";

/** A condition on a label that is more than "has this value". Made by `not`, `oneOf`, and `matches`, and `exists` is one. */
export class Condition {
  // Text or JSON from somewhere else can never be one of these.
  readonly #write: (label: string, isNegated: boolean) => string[];
  readonly #isNegated: boolean;

  /** @internal */
  constructor(write: (label: string, isNegated: boolean) => string[], isNegated = false) {
    this.#write = write;
    this.#isNegated = isNegated;
  }

  /** @internal */
  negated(): Condition {
    return new Condition(this.#write, !this.#isNegated);
  }

  /** @internal */
  text(label: string): string[] {
    return this.#write(label, this.#isNegated);
  }
}

/** Conditions on labels, such as `{ room: "kitchen", host: not("web-01") }`. A series has to fulfill all of them. */
export type Conditions = { readonly [label: string]: string | number | Condition };

/** The opposite, as in `not("web-01")` or `not(exists)`. Series that don't have the label at all fulfill it too. */
export function not(condition: string | number | Condition): Condition {
  return condition instanceof Condition ? condition.negated() : oneOf(condition).negated();
}

/** One of these values. Each is taken as it is, whatever characters it has. */
export function oneOf(...values: (string | number)[]): Condition {
  if (values.length === 0) throw new RangeError("oneOf() needs at least one value");
  return new Condition((label, isNegated) => {
    const texts = values.map((value) => checkLabelValue(label, value));
    if (isNegated) return texts.map((text) => `${label}!=${quoted(text)}`);
    if (texts.length === 1) return [`${label}=${quoted(texts[0]!)}`];
    return [`${label}=~${quoted(texts.map((text) => text.replace(/[\\.+*?()|[\]{}^$#&~-]/g, "\\$&")).join("|"))}`];
  });
}

/**
 * Values that fit a regular expression as a whole, such as `matches("web-.*")`. The expression is one of
 * [Rust](https://docs.rs/regex/latest/regex/#syntax). Don't put text from somebody else into it: use `oneOf` for that.
 */
export function matches(expression: string): Condition {
  if (typeof expression !== "string") throw new TypeError("matches() needs a text, not a RegExp, because Nova has rules of its own for them");
  checkText(expression, "a regular expression");
  return new Condition((label, isNegated) => [`${label}${isNegated ? "!~" : "=~"}${quoted(expression)}`]);
}

/** The series has this label, with any value. */
export const exists: Condition = new Condition((label, isNegated) => [isNegated ? `!${label}` : label]);

/** Writes a selector, such as `temperature{room="kitchen"}`. */
export function selectorText(metric: string, conditions: Conditions = {}): string {
  const texts = entries(conditions).flatMap(([label, condition]) => {
    return (condition instanceof Condition ? condition : oneOf(condition)).text(labelName(checkLabelName(label)));
  });
  return texts.length === 0 ? checkMetric(metric) : `${checkMetric(metric)}{${texts.join(",")}}`;
}

type Operation = "AVG" | "SUM" | "MIN" | "MAX" | "COUNT" | "RATE";

interface Parts {
  readonly selector: string;
  readonly range?: () => [start: number, end: number];
  readonly operation?: readonly [Operation] | readonly ["FIRST" | "LAST", number];
  readonly every?: number;
  readonly groups?: readonly string[];
}

/**
 * A question to Nova, which is sent when it is awaited. `nova.query()` makes one.
 *
 * Each method returns a new query and leaves the old one as it is. Awaiting a query again asks again, and `last("5m")` then
 * means the 5 minutes before that.
 */
export class Query implements PromiseLike<QueryAnswer> {
  readonly #read: (command: Command) => Promise<string>;
  readonly #parts: Parts;

  /** @internal */
  constructor(read: (command: Command) => Promise<string>, parts: Parts) {
    this.#read = read;
    this.#parts = parts;
  }

  /** The time up to now, such as `last("24h")`. Without this and `between`, all points count. */
  last(duration: Duration): Query {
    const milliseconds = checkDuration(duration);
    return this.#withRange(() => {
      const now = Date.now();
      return [Math.max(now - milliseconds, -MAX_TIME), now];
    });
  }

  /** The time from `start` to `end`. Both belong to it. */
  between(start: Time, end: Time): Query {
    const range: [number, number] = [checkTime(start), checkTime(end)];
    if (range[0] > range[1]) throw new RangeError("the start is after the end");
    return this.#withRange(() => range);
  }

  /** Only the newest points of each series. */
  newest(count: number): Query {
    return this.#withOperation(["LAST", checkCount(count, "the number of points")]);
  }

  /** Only the oldest points of each series. */
  oldest(count: number): Query {
    return this.#withOperation(["FIRST", checkCount(count, "the number of points")]);
  }

  /** One value for each series, or for each period and group: the average of all points. */
  average(): Query {
    return this.#withOperation(["AVG"]);
  }

  sum(): Query {
    return this.#withOperation(["SUM"]);
  }

  /** The smallest value. */
  min(): Query {
    return this.#withOperation(["MIN"]);
  }

  /** The largest value. */
  max(): Query {
    return this.#withOperation(["MAX"]);
  }

  /** The number of points. */
  count(): Query {
    return this.#withOperation(["COUNT"]);
  }

  /** The increase per second of a counter, which is a number that only grows until it starts again at 0. */
  rate(): Query {
    return this.#withOperation(["RATE"]);
  }

  /**
   * One value for each period, such as `every("1h")`, at the time the period starts. Periods start at multiples of their length
   * since 1970, in UTC. Those without points are left out, and the first and last can be incomplete.
   */
  every(period: Duration): Query {
    return this.#with({ every: checkDuration(period) });
  }

  /** Puts series together that have the same values for these labels. */
  by(...labels: [string, ...string[]]): Query {
    if (labels.length === 0) throw new RangeError("by() needs a label. Use combined() to put all series together");
    return this.#withGroups(labels.map(checkLabelName));
  }

  /** Puts all series together. */
  combined(): Query {
    return this.#withGroups([]);
  }

  /** Asks, and returns only the points. There are none if nothing is found. Throws a `RangeError` if it is more than one series. */
  async points(): Promise<Point[]> {
    const found = await this;
    if (found.length > 1) {
      throw new RangeError(`${found.length} series were found. Name more labels, put them together with combined(), or await the query itself`);
    }
    return found[0]?.points ?? [];
  }

  /** The line that `nova-cli` understands too. */
  toString(): string {
    return this.#command().join(" ");
  }

  /** Asks. This is what `await` calls. */
  then<Result = QueryAnswer, Failure = never>(
    fulfilled?: ((series: QueryAnswer) => Result | PromiseLike<Result>) | null,
    rejected?: ((reason: any) => Failure | PromiseLike<Failure>) | null,
  ): Promise<Result | Failure> {
    return this.#ask().then(fulfilled, rejected);
  }

  catch<Failure = never>(rejected?: ((reason: any) => Failure | PromiseLike<Failure>) | null): Promise<QueryAnswer | Failure> {
    return this.#ask().catch(rejected);
  }

  async #ask(): Promise<QueryAnswer> {
    return readQuery(await this.#read(this.#command()));
  }

  #command(): Command {
    const { selector, range, operation, every, groups } = this.#parts;
    const [start, end] = range?.() ?? [-MAX_TIME, MAX_TIME];
    const command = ["QUERY", selector, String(start), String(end), ...(operation ?? []).map(String)];
    if (every === undefined && groups === undefined) return command;
    if (!operation || operation.length === 2) {
      const method = every === undefined ? (groups!.length > 0 ? "by" : "combined") : "every";
      throw new RangeError(`${method}() needs to know what to compute: average(), sum(), min(), max(), count(), or rate()`);
    }
    if (every !== undefined) command.push("EVERY", String(every));
    if (groups !== undefined) command.push(...(groups.length === 0 ? ["COMBINED"] : ["BY", groups.map(labelName).join(",")]));
    return command;
  }

  #with(parts: Partial<Parts>): Query {
    // Saying something twice is a mistake, and one of both would be ignored.
    for (const name of Object.keys(parts) as (keyof Parts)[]) {
      if (this.#parts[name] !== undefined) throw new RangeError(`this query already says ${described(name, this.#parts)}`);
    }
    return new Query(this.#read, { ...this.#parts, ...parts });
  }

  #withRange(range: () => [number, number]): Query {
    return this.#with({ range });
  }

  #withOperation(operation: NonNullable<Parts["operation"]>): Query {
    return this.#with({ operation });
  }

  #withGroups(groups: string[]): Query {
    return this.#with({ groups });
  }
}

function described(name: keyof Parts, parts: Parts): string {
  if (name === "range") return "which time it is about. last() means a time up to now, and newest() a number of points";
  if (name === "operation") return `what to compute: ${parts.operation!.join(" ")}`;
  if (name === "every") return "how long a period is";
  return `how to put series together: ${shown(parts.groups!.join(",") || "combined")}`;
}
