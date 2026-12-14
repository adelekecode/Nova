import type { Point } from "../../lib/api.ts";

export type Range = "1h" | "24h" | "7d";
export const RANGES = [["1h", "Hour"], ["24h", "Day"], ["7d", "Week"]] as const;
export const DURING: Record<Range, string> = { "1h": "in the last hour", "24h": "in the last day", "7d": "in the last week" };

type Totals = [time: number, total: number][];
export type Line = { labels: [string, string][]; points: Point[]; latest: Point | null };
export type MetricCourse = {
  name: string; series: number;
  /** The values say how fast a total grows, per second. */
  is_rate: boolean;
  /** One for each series, or the average of all if there are many. Then `low` and `high` surround it. */
  lines: Line[]; low: Point[] | null; high: Point[] | null;
  counts: Totals;
  /** `named` are the labels of series that stopped within a day, and when. */
  health: { reporting: number; stopped: number; named: [labels: [string, string][], since: number][]; newest: number | null } | null;
};
export type Summary = {
  from: number; to: number; width: number; metrics: MetricCourse[]; has_more: boolean;
  /** The last five full minutes, whatever the range is. */
  recent: Totals;
  written: Totals; asked: Totals; answer_us: Totals; slowest_us: Totals; disk_bytes: Totals; memory_bytes: Totals;
};

/** The beginnings of all periods. */
export const periodsOf = ({ from, to, width }: Summary) => Array.from({ length: Math.floor((to - from) / width) + 1 }, (_, index) => from + index * width);

/** Without the time before the database existed, in which nothing can have happened. A few periods always remain. */
export const livingPart = (summary: Summary, created: number): Summary => ({
  ...summary,
  from: Math.max(summary.from, Math.min(Math.floor(created / summary.width), Math.floor(summary.to / summary.width) - 19) * summary.width),
});

/** Rates need two minutes at least. */
export const stepOf = (metric: MetricCourse, width: number) => (metric.is_rate ? Math.max(width, 120_000) : width);

/** The last rate only knows a part of its period, so it would look like a fall. */
export const linesOf = (metric: MetricCourse, { to, width }: Summary): Line[] =>
  metric.is_rate ? metric.lines.map((line) => ({ ...line, points: line.points.filter(([time]) => time + stepOf(metric, width) <= to) })) : metric.lines;

/** The labels that tell series apart. The ones that are the same everywhere say nothing. */
export const namesOf = (lines: Line[]) => lines.map(({ labels }) => withoutShared(labels, lines).map(([, value]) => value).join(", "));

const withoutShared = (labels: [string, string][], lines: Line[]) =>
  lines.length < 2 ? labels : labels.filter(([name, value]) => !lines.every(({ labels }) => labels.some((label) => label[0] === name && label[1] === value)));

export const middleOf = (numbers: number[]) => [...numbers].sort((a, b) => a - b)[numbers.length >> 1] ?? 0;

/** Points for each minute at the moment. A file that was imported says nothing about the next minute, so the middle of the last five counts. */
export const paceOf = ({ recent }: Summary) => middleOf(Array.from({ length: 5 }, (_, index) => recent[index]?.[1] ?? 0));

export type Silent = { metric: string; labels: [string, string][]; since: number };

/** How many series report, and which have stopped. `isComplete` is false if there are too many to look at each. */
export function healthOf({ metrics, has_more }: Summary) {
  const known = metrics.flatMap(({ health }) => health ?? []);
  const named: Silent[] = metrics.flatMap(({ name, health, lines }) => (health?.named ?? []).map(([labels, since]) => ({ metric: name, labels: withoutShared(labels, lines), since })));
  return {
    isComplete: !has_more && known.length === metrics.length,
    reporting: known.reduce((sum, { reporting }) => sum + reporting, 0),
    stopped: known.reduce((sum, { stopped }) => sum + stopped, 0),
    named: named.sort((a, b) => b.since - a.since),
    newest: Math.max(...known.map(({ newest }) => newest ?? 0), 0),
  };
}

/**
 * The height of a chart of totals. One import of a whole file would flatten everything else, so if few totals are
 * far above the others, the chart is as high as the others and those few are cut off.
 */
export function heightOf(totals: number[]): number {
  const some = totals.filter((total) => total > 0), usual = middleOf(some) * 8;
  const rest = some.filter((total) => total <= usual);
  return rest.length >= 3 && some.length - rest.length <= some.length * 0.1 + 1 ? Math.max(...rest) : Math.max(...some, 0);
}

/** A path through all points that never swings beyond them, as many curves do. */
export function curve(points: [x: number, y: number][]): string {
  const slopes = points.slice(1).map(([x, y], index) => (y - points[index]![1]) / (x - points[index]![0] || 1));
  const tangent = (index: number) => {
    const before = slopes[index - 1] ?? slopes[index] ?? 0, after = slopes[index] ?? before;
    return before * after <= 0 ? 0 : (2 * before * after) / (before + after);
  };
  return points.map(([x, y], index) => {
    if (!index) return `M${x.toFixed(1)} ${y.toFixed(1)}`;
    const [a, b] = points[index - 1]!, third = (x - a) / 3;
    return `C${(a + third).toFixed(1)} ${(b + tangent(index - 1) * third).toFixed(1)} ${(x - third).toFixed(1)} ${(y - tangent(index) * third).toFixed(1)} ${x.toFixed(1)} ${y.toFixed(1)}`;
  }).join("");
}
