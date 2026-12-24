import { fileNameOf, labelOfColumn } from "../data/sheet.ts";
import { placeOf, type Table } from "./read.ts";

// What the columns of a file mean. The first guess is made here, and the person who imports the file can change it.

export type Role = "time" | "value" | "label" | "metric" | "none";
/** `name` is the metric of a value, or the name of a label. */
export type Column = { role: Role; name: string; hasComma: boolean };
export type TimeForm = "year" | "day" | "month" | "s" | "ms" | "us" | "ns";
export type Plan = {
  hasNames: boolean;
  columns: Column[];
  form: TimeForm;
  isUtc: boolean;
  /** The file was exported from here, so its texts are taken exactly. */
  isExport?: boolean;
};

export const FORMS: [TimeForm, string][] = [
  ["year", "Date, such as 2026-12-31 18:30"],
  ["day", "Day first, such as 31/12/2026 18:30"],
  ["month", "Month first, such as 12/31/2026 6:30 PM"],
  ["s", "Seconds since 1970"],
  ["ms", "Milliseconds since 1970"],
  ["us", "Microseconds since 1970"],
  ["ns", "Nanoseconds since 1970"],
];
export const isCounted = (form: TimeForm) => form.length <= 2;

const NOTHING = /^(|-|–|—|n\/?a|nan|null|none|nil|#n\/a)$/i;
export const isMissing = (text: string | undefined) =>
  text === undefined || NOTHING.test(text);

/** Reads a number. In many countries, a comma is what a point is elsewhere. */
export function readNumber(
  text: string,
  hasComma: boolean,
): number | undefined {
  let digits = text.trim().replace("−", "-");
  if (/^(true|false)$/i.test(digits))
    return digits.toLowerCase() === "true" ? 1 : 0;
  if (hasComma)
    digits = digits.replace(/[.\s'](?=\d{3}(\D|$))/g, "").replace(",", ".");
  else if (/^[+-]?\d{1,3}([,\s']\d{3})+(\.\d+)?$/.test(digits))
    digits = digits.replace(/[,\s']/g, "");
  if (!/^[+-]?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?$/i.test(digits)) return undefined;
  const value = Number(digits);
  return Number.isFinite(value) ? value : undefined;
}

const CLOCK = String.raw`(?:[T\s,]+(\d{1,2}):(\d{2})(?::(\d{2})(?:[.,](\d{1,9}))?)?\s*([AP]M)?)?\s*(Z|UTC|GMT|[+-]\d{2}(?::?\d{2})?)?$`;
const YEAR_FIRST = new RegExp(
  String.raw`^(\d{4})[-/.](\d{1,2})[-/.](\d{1,2})${CLOCK}`,
  "i",
);
const YEAR_LAST = new RegExp(
  String.raw`^(\d{1,2})[-/.](\d{1,2})[-/.](\d{4}|\d{2})${CLOCK}`,
  "i",
);
const UNITS: Partial<Record<TimeForm, number>> = {
  s: 1000,
  ms: 1,
  us: 1e-3,
  ns: 1e-6,
};

/** Milliseconds since 1970, or nothing if this isn't a time in that form. */
export function readTime(
  text: string,
  form: TimeForm,
  isUtc: boolean,
): number | undefined {
  const unit = UNITS[form];
  if (unit !== undefined) {
    const value = /^\d+(\.\d+)?(e\+?\d+)?$/i.test(text)
      ? Number(text) * unit
      : NaN;
    return value < 8.64e15 ? Math.round(value) : undefined;
  }
  const match = text.match(form === "year" ? YEAR_FIRST : YEAR_LAST);
  if (!match) {
    // A month as a word can only be read in one way, such as 14 Dec 2026.
    if (
      form !== "year" ||
      !/\b(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\b/i.test(
        text,
      ) ||
      !/\d{4}/.test(text)
    )
      return undefined;
    const time = Date.parse(
      isUtc && !/(Z|UTC|GMT|[+-]\d{2}:?\d{2})(\s*\(.*\))?$/i.test(text)
        ? `${text} UTC`
        : text,
    );
    return Number.isNaN(time) ? undefined : time;
  }
  const [one, two, three] = [
    Number(match[1]),
    Number(match[2]),
    Number(match[3]),
  ];
  const year = form === "year" ? one : three < 100 ? 2000 + three : three;
  const month = form === "month" ? one : two,
    day = form === "year" ? three : form === "day" ? one : two;
  let hour = Number(match[4] ?? 0);
  const minute = Number(match[5] ?? 0),
    second = Number(match[6] ?? 0),
    rest = Math.floor(Number(`0.${match[7] ?? 0}`) * 1000);
  if (match[8]) {
    if (hour < 1 || hour > 12) return undefined;
    hour = (hour % 12) + (match[8].toUpperCase() === "PM" ? 12 : 0);
  }
  // Dates that don't exist would become others, such as 31 February the 3rd of March.
  if (
    month < 1 ||
    month > 12 ||
    day < 1 ||
    day > new Date(Date.UTC(year, month, 0)).getUTCDate() ||
    hour > 24 ||
    minute > 59 ||
    second > 60
  )
    return undefined;
  const zone = match[9];
  if (!zone && !isUtc)
    return new Date(year, month - 1, day, hour, minute, second, rest).getTime();
  const [, sign, hours, minutes] =
    zone?.match(/^([+-])(\d{2}):?(\d{2})?$/) ?? [];
  const ahead = hours
    ? (Number(hours) * 60 + Number(minutes ?? 0)) *
      60_000 *
      (sign === "-" ? -1 : 1)
    : 0;
  return Date.UTC(year, month - 1, day, hour, minute, second, rest) - ahead;
}

/** Whether a time says itself in which zone it is, so that nobody has to be asked. */
export const hasZone = (text: string) =>
  /\d\s*(Z|UTC|GMT|[+-]\d{2}:?\d{2})$/i.test(text) && text.includes(":");

/** How times are written, if most of these are times. */
function formOf(samples: string[]): TimeForm | undefined {
  const most = (test: (text: string) => boolean) =>
    samples.length > 0 && samples.filter(test).length >= samples.length * 0.8;
  if (most((text) => /^\d+(\.\d+)?$/.test(text))) {
    const middle = samples.map(Number).sort((a, b) => a - b)[
      samples.length >> 1
    ]!;
    // Between 2001 and 2100. Other numbers are more likely to be values.
    return (["s", "ms", "us", "ns"] as const).find(
      (form) => middle * UNITS[form]! >= 1e12 && middle * UNITS[form]! < 4.1e12,
    );
  }
  if (most((text) => readTime(text, "year", true) !== undefined)) return "year";
  if (
    !most(
      (text) =>
        readTime(text, "day", true) !== undefined ||
        readTime(text, "month", true) !== undefined,
    )
  )
    return undefined;
  if (samples.some((text) => Number(text.match(YEAR_LAST)?.[1]) > 12))
    return "day";
  if (samples.some((text) => Number(text.match(YEAR_LAST)?.[2]) > 12))
    return "month";
  return samples[0]!.includes(".") || navigator.language !== "en-US"
    ? "day"
    : "month";
}

const isClock = (text: string) =>
  /^\d{1,2}:\d{2}(:\d{2}([.,]\d+)?)?\s*([ap]m)?$/i.test(text);

/** A name that Nova accepts, as close to the one in the file as possible. */
export const metricName = (text: string) =>
  text
    .normalize("NFKD")
    .replace(/[̀-ͯ]/g, "")
    .trim()
    .toLowerCase()
    .replace(/%/g, " percent ")
    .replace(/[^a-z0-9_.:-]+/g, "_")
    .replace(/^_+|_+$/g, "")
    .slice(0, 120);
/** A name for a label that needs no quotes in a command. Any other can be typed instead. */
export const labelName = (text: string) =>
  metricName(text)
    .replace(/[^a-z0-9_.]+/g, "_")
    .replace(/[_.]+$/, "")
    .replace(/^(?=[\d.])/, "_")
    .slice(0, 60);

/** Names that are in the database already. */
export type Known = { metrics: string[]; labels: string[] };

/** Without its ending, and without what a browser adds to the second file with the same name. */
const stemOf = (file: string) =>
  file.replace(/\.[a-z]{2,5}$/i, "").replace(/ \(\d+\)$/, "");

/** The metric that a file is about, as far as its name says it. */
function subjectOf(file: string, metrics: string[], isExport: boolean) {
  const stem = stemOf(file);
  const same = metrics.filter((name) => fileNameOf(name) === stem);
  if (metrics.includes(stem)) return stem;
  if (same.length === 1) return same[0]!;
  if (isExport && /^[A-Za-z0-9_.:-]+$/.test(stem)) return stem;
  return metricName(stem) || "imported";
}

/** Whether these are the columns of points that somebody exported from here. */
const isOurs = (heads: string[], times: string[]) =>
  heads.at(-1) === "value" &&
  (heads[0] === "time (UTC)" ||
    (heads[0] === "time" &&
      times.length > 0 &&
      times.every((text) =>
        /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(text),
      )));

/** Makes sense of a table without asking. */
export function guess(
  table: Table,
  file: string,
  known: Known = { metrics: [], labels: [] },
): Plan {
  const { rows } = table;
  const width = rows
    .slice(0, 200)
    .reduce((most, row) => Math.max(most, row.length), 0);
  const looksLikeData = (text: string) =>
    readNumber(text, false) !== undefined ||
    readNumber(text, true) !== undefined ||
    formOf([text]) !== undefined;
  const hasNames =
    rows.length > 1 &&
    !rows[0]!.some((text) => !isMissing(text) && looksLikeData(text));
  // From the whole file, as the beginning can be unusual.
  const step = Math.max(Math.floor(rows.length / 400), 1);
  const samples = rows.filter(
    (_, index) => index % step === 0 && (index > 0 || !hasNames),
  );
  const cells = Array.from({ length: width }, (_, column) =>
    samples
      .map((row) => row[column])
      .filter((text): text is string => !isMissing(text)),
  );
  const heads = Array.from({ length: width }, (_, column) =>
    hasNames ? (rows[0]![column] ?? "") : "",
  );

  // Such a file says itself what each column is, and every label keeps its name.
  const isExport = isOurs(heads, cells[0] ?? []);
  const forms = cells.map(formOf);
  const named = forms.findIndex(
    (form, column) =>
      form &&
      /time|date|^ts$|^at$|zeit|datum|fecha|heure/i.test(heads[column]!),
  );
  const time = isExport ? 0 : named >= 0 ? named : forms.findIndex(Boolean);
  const onlyDays =
    time >= 0 &&
    cells[time]!.every((text) => !text.includes(":")) &&
    !isCounted(forms[time]!);
  const clock = onlyDays
    ? cells.findIndex((texts) => texts.length > 0 && texts.every(isClock))
    : -1;

  const columns = cells.map((texts, column): Column => {
    const head = heads[column]!;
    // 1,234 can be more than a thousand or a bit more than one. Where commas are used in numbers like that, files
    // have semicolons between their columns.
    const withComma = texts.filter((text) => /^[+-]?[\d.]+,\d+$/.test(text));
    const hasComma =
      withComma.length > 0 &&
      (Boolean(table.hasDecimalComma) ||
        !withComma.every((text) => /^[+-]?\d{1,3}(,\d{3})+$/.test(text)));
    const part = { name: metricName(head) || `column_${column + 1}`, hasComma };
    if (column === time || (column === clock && !isExport))
      return { ...part, role: "time" };
    if (isExport && column === width - 1) return { ...part, role: "value" };
    const whole = table.spaced?.get(placeOf(0, column)) ?? head;
    if (isExport)
      return column === 1 && head === "metric"
        ? { ...part, role: "metric" }
        : {
            ...part,
            role: "label",
            name: known.labels.includes(whole) ? whole : labelOfColumn(whole),
          };
    if (!texts.length) return { ...part, role: "none" };
    const kinds = new Set(texts).size,
      isFew = kinds <= 50 && kinds <= Math.max(texts.length * 0.5, 1);
    const isNumber =
      texts.filter((text) => readNumber(text, hasComma) !== undefined).length >=
      texts.length * 0.8;
    if (
      isNumber &&
      !forms[column] &&
      !/(^|[\s_-])(id|no|nr|index|row|key)$/i.test(head)
    )
      return { ...part, role: "value" };
    if (!isNumber && /^(metric|measurement)([\s_]?name)?$/i.test(head))
      return { ...part, role: "metric" };
    return {
      ...part,
      name: known.labels.includes(head)
        ? head
        : labelName(head) || `column_${column + 1}`,
      role: isFew && !forms[column] ? "label" : "none",
    };
  });
  // "value" says nothing about what was measured. The name of the file often does.
  const values = columns.filter((column) => column.role === "value");
  if (
    values.length === 1 &&
    (!hasNames ||
      /^(values?|val|v|y|reading|readings|measurement|data|wert|valor)$/.test(
        values[0]!.name,
      ))
  )
    values[0]!.name = subjectOf(file, known.metrics, isExport);
  // Such as "time (UTC)", which is also how Excel files from here say it.
  const isUtc = /(^|[^a-z])(utc|gmt)([^a-z]|$)/i.test(heads[time] ?? "");
  return {
    hasNames,
    columns,
    form: forms[time] ?? "year",
    isUtc,
    ...(isExport && { isExport }),
  };
}

/** Why this can't be imported yet, for the person who has to change it. */
export function missingIn({ columns }: Plan): string | undefined {
  const of = (role: Role) => columns.filter((column) => column.role === role);
  const values = of("value"),
    labels = of("label");
  if (!of("time").length) return "Choose the column that has the time.";
  if (!values.length) return "Choose a column that has the values.";
  if (of("metric").length > 1)
    return "Only one column can have the name of the metric.";
  if (of("metric").length && values.length > 1)
    return "With a column for the metric, only one column can have the values.";
  const wrong =
    !of("metric").length &&
    values.find(({ name }) => !/^[A-Za-z0-9_.:-]+$/.test(name));
  if (wrong)
    return `"${wrong.name}" can't be the name of a metric. Use letters, digits, and _ - . :`;
  if (new Set(values.map(({ name }) => name)).size < values.length)
    return "Two columns have the same metric, so one would replace the other. Give them different names.";
  if (labels.some(({ name }) => !name)) return "Give every label a name.";
  if (labels.some(({ name }) => name === "__name__"))
    return '"__name__" can\'t be the name of a label, because it stands for the metric.';
  if (new Set(labels.map(({ name }) => name)).size < labels.length)
    return "Two labels have the same name. Give them different names.";
  if (labels.length > 256) return "A series can have at most 256 labels.";
  return undefined;
}

export type NewPoint = {
  metric: string;
  labels: Record<string, string>;
  time: number;
  value: number;
};
type Problem = "time" | "value" | "label" | "metric";
type Found = {
  row: number;
  point?: NewPoint;
  problem?: Problem;
  text?: string;
};

const encoder = new TextEncoder();
const bytesOf = (text: string) => encoder.encode(text).length;
/** The most bytes that the metric and all labels of a series can have together. Each label counts two more. */
const MAX_SERIES_BYTES = 12_288;
const isTooLong = (metric: string, labels: [string, string][]) => {
  const texts = [metric, ...labels.flat()];
  const letters = texts.reduce((sum, text) => sum + text.length, 0);
  const room = MAX_SERIES_BYTES - 2 * labels.length;
  // A letter has at most three bytes here, so most rows don't need a closer look.
  return (
    letters * 3 > room &&
    texts.reduce((sum, text) => sum + bytesOf(text), 0) > room
  );
};

/** Every point of the table, one after the other, and what can't be one. */
export function* pointsOf(
  table: Table,
  plan: Plan,
  shift = 0,
): Generator<Found> {
  const at = (role: Role) =>
    plan.columns.flatMap((column, index) =>
      column.role === role ? [index] : [],
    );
  const times = at("time"),
    values = at("value"),
    labels = at("label"),
    metrics = at("metric");
  for (let row = plan.hasNames ? 1 : 0; row < table.rows.length; row++) {
    const cells = table.rows[row]!;
    const written = times
      .map((column) => cells[column] ?? "")
      .join(" ")
      .trim();
    const time = readTime(written, plan.form, plan.isUtc);
    if (time === undefined) {
      yield { row, problem: "time", text: written };
      continue;
    }
    const pairs = labels.flatMap((column): [string, string][] => {
      const whole = plan.isExport && table.spaced?.get(placeOf(row, column));
      const text = whole || cells[column];
      return text ? [[plan.columns[column]!.name, text]] : [];
    });
    const own = Object.fromEntries(pairs);
    const metric = metrics.length ? (cells[metrics[0]!] ?? "") : undefined;
    const said =
      metric === undefined || /^[A-Za-z0-9_.:-]+$/.test(metric)
        ? metric
        : metricName(metric);
    if (said === "") {
      yield { row, problem: "metric", text: metric };
      continue;
    }
    // With several columns of values, the one with the longest name decides for the row.
    const longest = values.reduce((most, column) => {
      const { name } = plan.columns[column]!;
      return name.length > most.length ? name : most;
    }, "");
    if (isTooLong(said ?? longest, pairs)) {
      const texts = pairs.map(([, text]) => text);
      const text = texts.reduce((a, b) => (b.length > a.length ? b : a), "");
      yield { row, problem: "label", text: text || said };
      continue;
    }
    for (const column of values) {
      const text = cells[column],
        { name, hasComma } = plan.columns[column]!;
      if (isMissing(text)) continue;
      const value = readNumber(text!, hasComma);
      yield value === undefined
        ? { row, problem: "value", text }
        : {
            row,
            point: {
              metric: said ?? name,
              labels: own,
              time: time + shift,
              value,
            },
          };
    }
  }
}

export type Summary = {
  points: number;
  series: number;
  metrics: string[];
  /** The first and the last time, also of points that can't be stored. */
  from: number;
  to: number;
  tooOld: number;
  tooNew: number;
  problems: { kind: Problem; count: number; line: number; text: string }[];
};

/** The times that can be stored at the moment. */
export type Window = { oldest: number; newest: number };

/** Counts what would be stored, and what wouldn't. */
export function summarize(
  table: Table,
  plan: Plan,
  window: Window,
  shift = 0,
): Summary {
  const series = new Set<string>(),
    metrics = new Set<string>(),
    problems = new Map<Problem, Summary["problems"][number]>();
  const summary = {
    points: 0,
    from: Infinity,
    to: -Infinity,
    tooOld: 0,
    tooNew: 0,
  };
  for (const { row, point, problem, text } of pointsOf(table, plan, shift)) {
    if (problem) {
      const known = problems.get(problem);
      if (known) known.count++;
      else
        problems.set(problem, {
          kind: problem,
          count: 1,
          line: table.lines[row] ?? row + 1,
          text: text ?? "",
        });
      continue;
    }
    const { metric, labels, time } = point!;
    summary.from = Math.min(summary.from, time);
    summary.to = Math.max(summary.to, time);
    if (time < window.oldest) summary.tooOld++;
    else if (time > window.newest) summary.tooNew++;
    else {
      summary.points++;
      metrics.add(metric);
      series.add(`${metric}\n${JSON.stringify(labels)}`);
    }
  }
  return {
    ...summary,
    series: series.size,
    metrics: [...metrics],
    problems: [...problems.values()],
  };
}

/**
 * The points as bodies of requests that are small enough. Each names its series once, because names and labels take much
 * more room than a time and a value. The same file and plan always give the same requests.
 */
export function* requestsOf(
  table: Table,
  plan: Plan,
  window: Window,
  shift: number,
  most: { points: number; bytes: number },
): Generator<{ body: string; points: number }> {
  const places = new Map<string, number>();
  let series: string[] = [],
    points: string[] = [],
    bytes = 0;
  const take = () => {
    const request = {
      body: `{"series":[${series.join(",")}],"points":[${points.join(",")}]}`,
      points: points.length,
    };
    places.clear();
    ((series = []), (points = []), (bytes = 0));
    return request;
  };
  for (const { point } of pointsOf(table, plan, shift)) {
    if (!point || point.time < window.oldest || point.time > window.newest)
      continue;
    const { metric, labels, time, value } = point,
      name = JSON.stringify({ metric, labels });
    const size = 64 + (places.has(name) ? 0 : bytesOf(name) + 1);
    // 64 bytes are more than the longest point, and 100 are for what is around the lists.
    if (
      points.length >= most.points ||
      (points.length && bytes + size > most.bytes - 100)
    )
      yield take();
    let place = places.get(name);
    if (place === undefined) {
      places.set(name, (place = series.length));
      series.push(name);
      bytes += bytesOf(name) + 1;
    }
    const text = `[${place},${time},${value}]`;
    points.push(text);
    bytes += text.length + 1;
  }
  if (points.length) yield take();
}
