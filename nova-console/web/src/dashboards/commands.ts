import type { Chart, Metric } from "../lib/api.ts";
import { SHOW } from "../explore/view.ts";

/** Commands that only look. Nothing else can be saved, because what is saved runs again and again. */
export const isReading = (command: string) => /^\s*(query|range|list|top|info|memory|explain)\b/i.test(command);

/** Whether a command is about a period that ends now, so that its answer changes as time goes by. */
export const isMoving = (command: string) => !/^\s*(query|range)\b/i.test(command) || /\snow(\s|$)/i.test(command);

/** A name for what a command asks, such as "temperature, average by room". */
export function titleOf(command: string): string {
  const [, metric] = command.match(/^\s*(?:query|range)\s+([\w.:-]+)/i) ?? [];
  if (!metric) return command.trim().slice(0, 60);
  const show = command.match(/\s(avg|min|max|sum|count|rate)(?=\s|$)/i)?.[1]?.toLowerCase() as keyof typeof SHOW | undefined;
  const by = command.match(/\sby\s+(\S+)\s*$/i)?.[1]?.replaceAll(",", " and ");
  const rest = show ? `, ${SHOW[show]}${by ? ` by ${by}` : ""}` : /\slast\s+1\s*$/i.test(command) ? ", newest" : "";
  return `${metric}${rest}`.slice(0, 60);
}

const isTotal = (metric: string) => metric.endsWith("_total");

/** What most people want to see of a metric. Too many lines can't be read, so they become one. */
export function usualCommand(metric: Metric): string {
  const all = metric.series > 8 ? " COMBINED" : "";
  return isTotal(metric.name) ? `QUERY ${metric.name} -1h now RATE EVERY 2m${all}` : `QUERY ${metric.name} -1h now AVG EVERY 30s${all}`;
}

/** A first dashboard, made of what the database has. */
export function firstCharts(metrics: Metric[]): Chart[] {
  const shown = [...metrics].sort((a, b) => Number(!a.course?.length) - Number(!b.course?.length) || a.series - b.series).slice(0, 6);
  return shown.map((metric, index) => ({
    title: metric.name.slice(0, 60),
    command: usualCommand(metric),
    view: "chart",
    // An odd number would leave a hole at the end.
    is_wide: index === 0 && shown.length % 2 === 1,
  }));
}
