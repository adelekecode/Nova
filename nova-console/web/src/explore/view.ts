import type { Question } from "../lib/api.ts";
import { labelText, quoted, unquoted } from "../lib/selector.ts";

export type Filter = { label: string; value: string; isNot?: boolean };
/** How the series are drawn. Lines, if nothing is said. */
export type Form = "stack" | "heat" | "table";

/** A question about one metric, as the words of the sentence. */
export type View = {
  metric: string;
  show: string;
  /** Empty for each series, `*` for all together, or a label. */
  by: string;
  range: string;
  /** Empty for a fitting one. */
  every: string;
  where: Filter[];
  /** A fixed period in milliseconds, in place of `range`. */
  period?: [from: number, to: number];
  /** How much earlier the period to compare with is, as a key of `EARLIER`. */
  compare?: string;
  form?: Form;
};

export const SHOW = { avg: "average", max: "highest value", min: "lowest value", sum: "sum", count: "number of points", rate: "rate per second" } as const;
export const showText = (view: View) => SHOW[view.show as keyof typeof SHOW];
/** Where the values of several series can be added up, and the total means something. */
export const isAddable = (show: string) => show === "sum" || show === "count" || show === "rate";
export const isCounter = (metric: string) => metric.endsWith("_total");

const MINUTE = 60_000, HOUR = 60 * MINUTE, DAY = 24 * HOUR;

type Range = { name: string; length: number; every: string; rate: string; refresh: number };
export const RANGES: Record<string, Range> = {
  "5m": { name: "5 minutes", length: 5 * MINUTE, every: "2s", rate: "10s", refresh: 2000 },
  "15m": { name: "15 minutes", length: 15 * MINUTE, every: "5s", rate: "30s", refresh: 5000 },
  "1h": { name: "hour", length: HOUR, every: "30s", rate: "2m", refresh: 10_000 },
  "6h": { name: "6 hours", length: 6 * HOUR, every: "2m", rate: "5m", refresh: 30_000 },
  "24h": { name: "24 hours", length: DAY, every: "10m", rate: "15m", refresh: 60_000 },
  "7d": { name: "7 days", length: 7 * DAY, every: "1h", rate: "1h", refresh: 60_000 },
  "30d": { name: "30 days", length: 30 * DAY, every: "4h", rate: "4h", refresh: 60_000 },
};

export const EARLIER: Record<string, { name: string; length: number }> = {
  "1h": { name: "an hour earlier", length: HOUR },
  "24h": { name: "a day earlier", length: DAY },
  "7d": { name: "a week earlier", length: 7 * DAY },
};

export const EVERY: [string, string, number][] = [
  ["1s", "second", 1e3], ["2s", "2 seconds", 2e3], ["5s", "5 seconds", 5e3], ["10s", "10 seconds", 1e4], ["30s", "30 seconds", 3e4], ["1m", "minute", 6e4], ["2m", "2 minutes", 12e4],
  ["5m", "5 minutes", 3e5], ["10m", "10 minutes", 6e5], ["15m", "15 minutes", 9e5], ["30m", "30 minutes", 18e5], ["1h", "hour", 36e5], ["4h", "4 hours", 144e5], ["1d", "day", 864e5],
];

export const lengthOf = (view: View) => (view.period ? view.period[1] - view.period[0] : RANGES[view.range]!.length);
export const stepOf = (every: string) => EVERY.find(([name]) => name === every)?.[2] ?? 0;

/** A distance between points that fills a period without crowding it. A rate needs several points in each step. */
export function fittingEvery(length: number, show: string): string {
  const least = show === "rate" ? Math.max(length / 60, 1e4) : length / 180;
  return (EVERY.find(([, , step]) => step >= least) ?? EVERY.at(-1)!)[0];
}

/** The distance between points: the chosen one, or one that fits the period. */
export function everyOf(view: View): string {
  if (view.every) return view.every;
  return view.period ? fittingEvery(lengthOf(view), view.show) : RANGES[view.range]![view.show === "rate" ? "rate" : "every"];
}

/** The next longer distance between points, if there is one that still makes a line. */
export const longerEvery = (view: View) => EVERY.find(([, , step]) => step > stepOf(everyOf(view)) && lengthOf(view) / step >= 4);

/** The earlier periods that don't overlap with the one that is shown. */
export const comparisons = (view: View) => Object.entries(EARLIER).filter(([, { length }]) => length >= lengthOf(view) * 0.999);

/** The view is kept in the address, so that a chart can be bookmarked or sent, and the back button works. */
export function readView(parameters: URLSearchParams, first: string): View {
  const metric = parameters.get("metric") || first;
  const show = parameters.get("show") ?? "", range = parameters.get("range") ?? "", every = parameters.get("every") ?? "", form = parameters.get("as") ?? "";
  const from = Number(parameters.get("from")), to = Number(parameters.get("to"));
  const view: View = {
    metric,
    show: Object.hasOwn(SHOW, show) ? show : isCounter(metric) ? "rate" : "avg",
    by: parameters.get("by") ?? "",
    range: Object.hasOwn(RANGES, range) ? range : "1h",
    every: stepOf(every) ? every : "",
    where: parameters.getAll("where").flatMap((text) => {
      const [, name = "", not, value] = text.match(/^("(?:[^"\\]|\\.)*"|[^=!]+)(!?)=(.*)$/s) ?? [];
      // Addresses from before had every name without quotes.
      const label = unquoted(name) ?? name;
      return label && value !== undefined ? [{ label, value, isNot: not === "!" }] : [];
    }),
    ...(to > from && from > 0 && to < 8e15 && { period: [from, to] as [number, number] }),
    ...((form === "stack" || form === "heat" || form === "table") && { form }),
  };
  const compare = parameters.get("compare");
  return compare && comparisons(view).some(([name]) => name === compare) ? { ...view, compare } : view;
}

export function writeView(view: View): URLSearchParams {
  const parameters = new URLSearchParams({ metric: view.metric, show: view.show, range: view.range });
  if (view.by) parameters.set("by", view.by);
  if (view.every) parameters.set("every", view.every);
  if (view.period) (parameters.set("from", String(view.period[0])), parameters.set("to", String(view.period[1])));
  for (const { label, value, isNot } of view.where) parameters.append("where", `${labelText(label)}${isNot ? "!" : ""}=${value}`);
  if (view.compare) parameters.set("compare", view.compare);
  if (view.form) parameters.set("as", view.form);
  return parameters;
}

/** The view as the body of a request, as programs send it as well. */
export const questionOf = (view: View): Question => ({
  metric: view.metric,
  ...(view.where.length > 0 && { where: view.where.map(({ label, value, isNot }) => ({ label, is: isNot ? "!=" : "=", value })) }),
  from: view.period?.[0] ?? `-${view.range}`,
  ...(view.period && { to: view.period[1] }),
  show: view.show,
  every: everyOf(view),
  ...(view.by && { by: view.by === "*" ? [] : [view.by] }),
});

/** The view as a command whose times move on, so that it can be asked again later. */
export function commandOf(view: View): string {
  const where = view.where.map(({ label, value, isNot }) => `${labelText(label)}${isNot ? "!=" : "="}${quoted(value)}`).join(",");
  const start = view.period ? `-${Math.max(Math.round(lengthOf(view) / 1000), 1)}s` : `-${view.range}`;
  const by = view.by === "*" ? " COMBINED" : view.by && ` BY ${labelText(view.by)}`;
  return `QUERY ${view.metric}${where && `{${where}}`} ${start} now ${view.show.toUpperCase()} EVERY ${everyOf(view)}${by}`;
}

/** Another metric, with what still makes sense for it. */
export const withMetric = (view: View, metric: string, canRate = true): View => ({
  ...view, metric, by: "", where: [], every: "", form: view.form === "stack" ? undefined : view.form,
  show: isCounter(metric) && canRate ? "rate" : view.show === "rate" ? "avg" : view.show,
});
