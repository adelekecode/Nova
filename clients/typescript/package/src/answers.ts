// Reads the texts with which Nova answers, and splits a line into its words.

import { UnexpectedAnswer } from "./errors.ts";
import { MAX_TIME, readSeries, shown, unquoted } from "./names.ts";
import type { Backup, Hello, Missing, Point, QueryAnswer, Retention, Rollup, Series, SeriesName } from "./types.ts";

/** How many times with missing points an answer lists at most. */
const MAX_INCOMPLETE = 100;

/** Reads the answer to `QUERY`. */
export function readQuery(answer: string): QueryAnswer {
  const words = split(answer);
  const result: Series[] = [];
  let position = 2;
  if (words[0] !== "SERIES") throw unexpected(answer);
  for (let left = count(words[1], answer); left > 0; left--) {
    const name = readSeries(words[position] ?? "");
    const end = position + 2 + 2 * count(words[position + 1], answer);
    if (!name || end > words.length) throw unexpected(answer);
    const points: Point[] = [];
    for (let index = position + 2; index < end; index += 2) {
      points.push({ timestamp: readTime(words[index]!, answer), value: readNumber(words[index + 1]!, answer) });
    }
    result.push({ ...name, points });
    position = end;
  }
  const incomplete: Missing[] = [];
  if (position < words.length) {
    if (words[position] !== "INCOMPLETE") throw unexpected(answer);
    const listed = count(words[position + 1], answer);
    if (listed === 0 || listed > MAX_INCOMPLETE) throw unexpected(answer);
    position += 2;
    for (let left = listed; left > 0; left--) {
      const name = readSeries(words[position] ?? "");
      const [start, end, points] = [words[position + 1], words[position + 2], words[position + 3]];
      if (!name || start === undefined || end === undefined || points === undefined) throw unexpected(answer);
      const times = [readMissingTime(start, answer), readMissingTime(end, answer)] as const;
      if (times[0] > times[1]) throw unexpected(answer);
      incomplete.push({ ...name, start: times[0], end: times[1], points: points === "-" ? null : count(points, answer) });
      position += 4;
    }
  }
  if (position !== words.length) throw unexpected(answer);
  // Not enumerable, so that the answer still compares as a list of series.
  return Object.defineProperty(result, "incomplete", { value: incomplete }) as QueryAnswer;
}

/** Reads a time in which points are missing. It can be beyond what a `Date` can have, and then becomes its limit. */
function readMissingTime(word: string, answer: string): number {
  if (!/^-?[0-9]{1,19}$/.test(word)) throw unexpected(answer);
  return Math.max(-MAX_TIME, Math.min(MAX_TIME, Number(word)));
}

/** Reads the answer to `LIST`, and whether there are more names. */
export function readList(answer: string): { names: string[]; hasMore: boolean } {
  const [kind, size, state, ...names] = split(answer);
  if (kind !== "LIST" || (state !== "END" && state !== "MORE") || count(size, answer) !== names.length) throw unexpected(answer);
  return { names, hasMore: state === "MORE" };
}

export function readName(word: string): string {
  if (!word.startsWith('"')) return word;
  const name = unquoted(word);
  if (name === undefined) throw unexpected(word);
  return name;
}

export function readSeriesName(word: string): SeriesName {
  const name = readSeries(word);
  if (!name) throw unexpected(word);
  return name;
}

/** Reads the answer to `HELLO`, or returns nothing if the server can't say yet what it can do. */
export function readHello(answer: string): Hello | undefined {
  const [kind, ...fields] = answer.split(" ");
  if (kind !== "HELLO") throw unexpected(answer);
  const find = (name: string) => fields.find((field) => field.startsWith(`${name}=`))?.slice(name.length + 1);
  const [version, protocol, features] = [find("version"), find("protocol"), find("features")];
  if (features === undefined) return undefined;
  if (version === undefined) throw unexpected(answer);
  return { version, protocol: count(protocol, answer), features: features.split(",").filter((name) => name !== "") };
}

/** Reads the answer to `RETENTION`. */
export function readRetention(answer: string): Retention {
  const [kind, limit, size, ...words] = split(answer);
  if (kind !== "RETENTION" || limit === undefined || 2 * count(size, answer) !== words.length) throw unexpected(answer);
  const rules: Retention["rules"] = [];
  for (let index = 0; index < words.length; index += 2) rules.push({ selector: words[index]!, limit: words[index + 1]! });
  return { default: limit, rules };
}

/** How many words describe a rollup. Later versions can add more. */
const ROLLUP_WORDS = 8;

/** Reads the answer to `ROLLUP`. */
export function readRollups(answer: string): Rollup[] {
  const [kind, size, ...words] = split(answer);
  const rollups = count(size, answer);
  if (kind !== "ROLLUPS") throw unexpected(answer);
  if (rollups === 0 && words.length === 0) return [];
  const each = rollups > 0 ? Math.floor(words.length / rollups) : 0;
  if (each < ROLLUP_WORDS || each * rollups !== words.length) throw unexpected(answer);
  const result: Rollup[] = [];
  for (let start = 0; start < words.length; start += each) {
    const [name, selector, width, functions, limit, complete, frozen, waiting] = words.slice(start, start + ROLLUP_WORDS) as [
      string, string, string, string, string, string, string, string,
    ];
    const rollup: Rollup = { name, selector, width, functions: functions.split(","), limit };
    if (waiting !== "-") rollup.waitingSegments = count(waiting, answer);
    if (complete !== "-") rollup.complete = readTime(complete, answer);
    if (frozen !== "-") rollup.frozen = readTime(frozen, answer);
    result.push(rollup);
  }
  return result;
}

/** Reads the answer to `BACKUP START`. */
export function readBackup(answer: string): Backup {
  const [kind, name, points, bytes, damaged, unusable] = answer.split(" ");
  if (kind !== "BACKUP" || name === undefined) throw unexpected(answer);
  return {
    name,
    points: count(points, answer),
    bytes: count(bytes, answer),
    damagedBlocks: count(damaged, answer),
    unusableSegments: count(unusable, answer),
  };
}

/** Reads the answer to `BACKUP STATUS`. */
export function readBackupStatus(answer: string): Record<string, string> {
  // The message is the last field, and can have spaces.
  const at = answer.indexOf(" message=");
  const head = at < 0 ? answer : answer.slice(0, at);
  const [kind, ...fields] = head.split(" ");
  if (kind !== "BACKUPS" || !fields.every((field) => field.includes("="))) throw unexpected(answer);
  const status: Record<string, string> = {};
  for (const field of fields) {
    const equals = field.indexOf("=");
    status[field.slice(0, equals)] = field.slice(equals + 1);
  }
  if (at >= 0) status["message"] = answer.slice(at + " message=".length);
  return status;
}

/**
 * Splits a line in the same way as Nova: at white space, except between braces and between quotes, as in `host,"http route"`.
 * Returns nothing if a brace or a quote isn't closed.
 */
export function splitWords(line: string): string[] | undefined {
  const words: string[] = [];
  let start = -1;
  let inLabels = false, inQuotes = false;
  for (let index = 0; index < line.length; index++) {
    const character = line[index]!;
    if (inQuotes) {
      if (character === "\\") index++;
      else if (character === '"') inQuotes = false;
    } else if (inLabels) {
      if (character === '"') inQuotes = true;
      else if (character === "}") inLabels = false;
    } else if (character === " " || character === "\t") {
      if (start >= 0) words.push(line.slice(start, index));
      start = -1;
    } else {
      if (start < 0) start = index;
      inQuotes = character === '"';
      inLabels = character === "{";
    }
  }
  if (inLabels || inQuotes) return undefined;
  if (start >= 0) words.push(line.slice(start));
  return words;
}

function split(answer: string): string[] {
  const words = splitWords(answer);
  if (!words) throw unexpected(answer);
  return words;
}

function count(word: string | undefined, answer: string): number {
  if (word === undefined || !/^[0-9]{1,15}$/.test(word)) throw unexpected(answer);
  return Number(word);
}

function readTime(word: string, answer: string): number {
  if (!/^-?[0-9]{1,19}$/.test(word)) throw unexpected(answer);
  const time = Number(word);
  if (Math.abs(time) > MAX_TIME) throw new UnexpectedAnswer(`the time ${word} is outside of what a Date can have`);
  return time;
}

function readNumber(word: string, answer: string): number {
  if (word === "inf") return Infinity;
  if (word === "-inf") return -Infinity;
  if (word === "NaN") return NaN;
  if (!/^-?[0-9]+(?:\.[0-9]+)?(?:e-?[0-9]+)?$/.test(word)) throw unexpected(answer);
  return Number(word);
}

export function unexpected(answer: unknown): UnexpectedAnswer {
  return new UnexpectedAnswer(`Nova doesn't answer this: ${shown(answer)}`);
}
