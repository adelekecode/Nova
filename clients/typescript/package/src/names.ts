// Names, times, and numbers: what Nova would refuse is refused here, and text can never become more than text.

import type { Duration, Labels, SeriesName, Time } from "./types.ts";

const METRIC = /^[A-Za-z0-9_.:-]+$/;
/** Names of labels that are written without quotes. All others are in quotes. */
const PLAIN_LABEL_NAME = /^[A-Za-z_][A-Za-z0-9_.]*$/;
const RESERVED_LABEL = "__name__";
const CONTROL = /[\x00-\x1f\x7f-\x9f]/;
/** Written as escapes, so that a name stays in one line and doesn't change a terminal. */
const NEEDS_ESCAPE = /["\\\x00-\x1f\x7f-\x9f\u2028\u2029]/g;
const ESCAPES: { readonly [character: string]: string } = { '"': '\\"', "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\t": "\\t" };
/** The name of the metric and the labels of a series together, where each label counts two more. */
const MAX_SERIES_BYTES = 12_288;
const MAX_LABELS = 256;
/** The earliest and the latest time that a `Date` can have. */
export const MAX_TIME = 8.64e15;

/** Shows text from anywhere in an error, short and in one line. */
export function shown(value: unknown): string {
  const text = typeof value === "string" ? JSON.stringify(value) : String(value);
  return text.length > 100 ? `${text.slice(0, 100)}…` : text;
}

/** Says what something is, without carrying out code of it. */
function kind(value: unknown): string {
  if (value === null) return "null";
  return Array.isArray(value) ? "an array" : typeof value;
}

export function checkMetric(metric: string): string {
  if (typeof metric !== "string") throw new TypeError(`the name of a metric is a text, not ${kind(metric)}`);
  if (!METRIC.test(metric)) {
    throw new RangeError(`${shown(metric)} can't be the name of a metric: letters, digits, or any of _-.:`);
  }
  return metric;
}

export function checkLabelName(name: string): string {
  if (typeof name !== "string") throw new TypeError(`the name of a label is a text, not ${kind(name)}`);
  if (name === "") throw new RangeError("the name of a label can't be empty");
  if (!name.isWellFormed()) throw new RangeError(`the name of a label has half of a character: ${shown(name)}`);
  return name;
}

/** Refuses what can't be in a line, or would arrive as something else. */
export function checkText(text: string, what: string): string {
  if (CONTROL.test(text)) throw new RangeError(`${what} can't have line breaks or other control characters: ${shown(text)}`);
  // Half of a character would be replaced on its way.
  if (!text.isWellFormed()) throw new RangeError(`${what} has half of a character: ${shown(text)}`);
  return text;
}

export function checkLabelValue(name: string, value: string | number): string {
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  if (typeof value !== "string") {
    throw new TypeError(`the label ${name} needs a text or a number, not ${typeof value === "number" ? value : kind(value)}`);
  }
  if (value === "") throw new RangeError(`the label ${shown(name)} is empty. Leave it out instead`);
  // Half of a character would be replaced on its way.
  if (!value.isWellFormed()) throw new RangeError(`the label ${shown(name)} has half of a character: ${shown(value)}`);
  return value;
}

/** Refuses a series that is longer than Nova accepts. */
export function checkSeriesSize(metric: string, labels: [name: string, value: string][]): void {
  const bytes = labels.reduce((sum, [name, value]) => sum + utf8Bytes(name) + utf8Bytes(value) + 2, utf8Bytes(metric));
  if (bytes > MAX_SERIES_BYTES) {
    const [found, limit] = [bytes, MAX_SERIES_BYTES].map((number) => number.toLocaleString("en-US"));
    throw new RangeError(`the series has ${found} bytes of names and labels, and at most ${limit} are allowed`);
  }
}

/** The labels of a series to write as text, sorted by name as Nova does. */
export function checkLabels(labels: Labels): [name: string, value: string][] {
  const pairs = entries(labels).map(([name, value]): [string, string] => [checkLabelName(name), checkLabelValue(name, value)]);
  // Only for writing. Older databases can have such series, so queries find them.
  if (pairs.some(([name]) => name === RESERVED_LABEL)) {
    throw new RangeError(`a label can't be called ${RESERVED_LABEL}, because that stands for the name of the metric in Prometheus`);
  }
  if (pairs.length > MAX_LABELS) throw new RangeError(`there can be at most ${MAX_LABELS} labels`);
  // Nova sorts by the bytes of UTF-8, which is the order of code points, not of UTF-16.
  const order = (name: string) => Array.from(name, (character) => character.codePointAt(0)!);
  return pairs.sort(([first], [second]) => {
    const [a, b] = [order(first), order(second)];
    for (let index = 0; index < Math.min(a.length, b.length); index++) if (a[index] !== b[index]) return a[index]! - b[index]!;
    return a.length - b.length;
  });
}

export function entries<Value>(labels: { readonly [name: string]: Value }): [string, Value][] {
  if (typeof labels !== "object" || labels === null || Array.isArray(labels)) {
    throw new TypeError(`labels are written as { name: value }, not as ${kind(labels)}`);
  }
  return Object.entries(labels);
}

/** Writes the name of a series, such as `temperature{room="kitchen"}`. */
export function seriesText(metric: string, labels: [name: string, value: string][]): string {
  if (labels.length === 0) return metric;
  return `${metric}{${labels.map(([name, value]) => `${labelName(name)}=${quoted(value)}`).join(",")}}`;
}

/** Writes the name of a label: as it is if it is a letter or _ followed by letters, digits, _, or dots, and otherwise in quotes. */
export function labelName(name: string): string {
  return PLAIN_LABEL_NAME.test(name) ? name : quoted(name);
}

export function quoted(text: string): string {
  const escaped = text.replace(NEEDS_ESCAPE, (character) => ESCAPES[character] ?? `\\u{${character.codePointAt(0)!.toString(16)}}`);
  return `"${escaped}"`;
}

/** Reads text in quotes as Nova writes it. Returns nothing for an escape that Nova doesn't write. */
export function unquoted(text: string): string | undefined {
  let wrong = false;
  const read = text.slice(1, -1).replace(/\\(["\\nrt]|u\{([0-9A-Fa-f]{1,6})\}|.?)/gs, (_, escaped: string, code?: string) => {
    if (code !== undefined) {
      const number = parseInt(code, 16);
      if (number <= 0x10ffff && (number < 0xd800 || number > 0xdfff)) return String.fromCodePoint(number);
    } else if (escaped !== undefined && escaped.length === 1 && '"\\nrt'.includes(escaped)) {
      return { n: "\n", r: "\r", t: "\t" }[escaped] ?? escaped;
    }
    wrong = true;
    return "";
  });
  return wrong ? undefined : read;
}

const QUOTED = String.raw`"(?:[^"\\]|\\(?:["\\nrt]|u\{[0-9A-Fa-f]{1,6}\}))*"`;
const LABEL = new RegExp(String.raw`([A-Za-z_][A-Za-z0-9_.]*|${QUOTED})=(${QUOTED})(,|}$)`, "y");

/** Reads the name of a series as Nova writes it. Returns nothing if it isn't one. */
export function readSeries(text: string): SeriesName | undefined {
  const brace = text.indexOf("{");
  const metric = brace < 0 ? text : text.slice(0, brace);
  if (!METRIC.test(metric)) return undefined;
  const labels: [string, string][] = [];
  LABEL.lastIndex = brace + 1;
  for (let separator = brace < 0 ? "}" : ","; separator === ","; ) {
    const found = LABEL.exec(text);
    if (!found) return undefined;
    const name = found[1]!.startsWith('"') ? unquoted(found[1]!) : found[1]!;
    const value = unquoted(found[2]!);
    if (name === undefined || value === undefined) return undefined;
    labels.push([name, value]);
    separator = found[3]!;
  }
  // In this way, a label called __proto__ is one like any other.
  return { metric, labels: Object.fromEntries(labels) };
}

/** Writes a number so that Nova reads exactly the same one. */
export function numberText(value: number): string {
  if (typeof value !== "number") throw new TypeError(`a value is a number, not ${kind(value)}`);
  return Object.is(value, -0) ? "-0" : String(value);
}

export function checkTime(time: Time): number {
  const milliseconds = time instanceof Date ? time.getTime() : time;
  if (typeof milliseconds !== "number") throw new TypeError(`a time is a Date or a number of milliseconds, not ${kind(time)}`);
  if (!Number.isInteger(milliseconds) || Math.abs(milliseconds) > MAX_TIME) {
    throw new RangeError(`a time is a valid Date or a whole number of milliseconds since 1970, not ${milliseconds}`);
  }
  // Not -0, which Nova doesn't read.
  return milliseconds + 0;
}

const UNITS: { [unit: string]: number } = {
  ms: 1, s: 1000, m: 60_000, h: 3_600_000, d: 86_400_000, w: 7 * 86_400_000, y: 365 * 86_400_000,
};

/** Returns a number of milliseconds, with the units that `nova-cli` has too. */
export function checkDuration(duration: Duration): number {
  if (typeof duration !== "number" && typeof duration !== "string") {
    throw new TypeError(`a duration is a text such as "1h" or a number of milliseconds, not ${kind(duration)}`);
  }
  let milliseconds = NaN;
  if (typeof duration === "number") {
    milliseconds = duration;
  } else if (/^(?:[0-9]+(?:ms|[smhdwy]))+$/.test(duration)) {
    milliseconds = 0;
    for (const [, count, unit] of duration.matchAll(/([0-9]+)(ms|[smhdwy])/g)) milliseconds += Number(count) * UNITS[unit!]!;
  }
  if (!Number.isInteger(milliseconds) || milliseconds < 1 || milliseconds > MAX_TIME) {
    throw new RangeError(`${shown(duration)} isn't a duration such as "30s", "24h", or "1h30m", with the units ms, s, m, h, d, w, and y`);
  }
  return milliseconds;
}

export function checkCount(count: number, what: string, least = 1): number {
  if (typeof count !== "number") throw new TypeError(`${what} is a number, not ${kind(count)}`);
  if (!Number.isSafeInteger(count) || count < least) throw new RangeError(`${what} is a whole number from ${least}, not ${count}`);
  return count;
}

export function utf8Bytes(text: string): number {
  let bytes = text.length;
  for (let index = 0; index < text.length; index++) {
    const unit = text.charCodeAt(index);
    // Half of a pair counts 2, so that the whole pair has 4.
    if (unit >= 0x80) bytes += unit < 0x800 || (unit >= 0xd800 && unit < 0xe000) ? 1 : 2;
  }
  return bytes;
}
