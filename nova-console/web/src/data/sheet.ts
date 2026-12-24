import type { Answer, Series } from "../lib/api.ts";

export type Cell = string | number | null;
export type Column = { name: string; kind: "time" | "text" | "number"; title?: string };
/** A point as it is stored, for rows that stand for exactly one. */
export type StoredPoint = { key: string; metric: string; labels: [string, string][]; time: number; value: number | null };
export type Row = { cells: Cell[]; point?: StoredPoint };
/** Any answer as rows and columns. */
export type Sheet = { columns: Column[]; rows: Row[]; isStored?: boolean };
/** A row for each point, or a row for each time with a column for each series. */
export type Shape = "long" | "wide";

/** More columns than this can't be read, and every one of them costs time to draw. */
export const MAX_COLUMNS = 100;

const metricsOf = (series: Series[]) => new Set(series.map((one) => one.metric));
export const labelsOf = (series: { labels: [string, string][] }[]) => [...new Set(series.flatMap((one) => one.labels.map(([name]) => name)))].sort();

const isTaken = (label: string) => label === "time" || label === "value" || label === "metric";
/** The label that a column of `pointColumns` stands for. */
export const labelOfColumn = (column: string) => column.startsWith("label ") && isTaken(column.slice(6)) ? column.slice(6) : column;

/** What a file with this in it is called, without its ending. */
export const fileNameOf = (name: string) => name.replace(/[^\w.-]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 60) || "nova";

/** Columns for points with these labels. A label can have any name, also one that another column has. */
export const pointColumns = (labels: string[], hasMetric: boolean): Column[] => [
  { name: "time", kind: "time" },
  ...(hasMetric ? [{ name: "metric", kind: "text" } as const] : []),
  ...labels.map((name) => ({ name: isTaken(name) ? `label ${name}` : name, kind: "text" as const, title: `Label ${name}` })),
  { name: "value", kind: "number" },
];

export function pointRow(point: StoredPoint, labels: string[], hasMetric: boolean): Row {
  const values = new Map(point.labels);
  return { cells: [point.time, ...(hasMetric ? [point.metric] : []), ...labels.map((name) => values.get(name) ?? null), point.value], point };
}

/** Points of series, with the newest first. */
export function sheetOfSeries(series: Series[], shape: Shape, isStored = false): Sheet {
  if (shape === "wide") {
    const shown = series.filter((one) => one.points.length).slice(0, MAX_COLUMNS);
    const byTime = new Map<number, Cell[]>();
    shown.forEach((one, index) => one.points.forEach(([time, value]) => {
      let cells = byTime.get(time);
      if (!cells) byTime.set(time, (cells = [time, ...shown.map(() => null)]));
      cells[index + 1] = value;
    }));
    const isOneMetric = metricsOf(shown).size === 1;
    return {
      columns: [{ name: "time", kind: "time" }, ...shown.map((one) => ({ name: (isOneMetric && one.labels.map(([, value]) => value).join(" · ")) || one.key, kind: "number" as const, title: one.key }))],
      rows: [...byTime].sort(([a], [b]) => b - a).map(([, cells]) => ({ cells })),
    };
  }
  const labels = labelsOf(series), hasMetric = metricsOf(series).size > 1;
  const rows = series.flatMap((one) => one.points.map(([time, value]) => pointRow({ key: one.key, metric: one.metric, labels: one.labels, time, value }, labels, hasMetric)));
  return { columns: pointColumns(labels, hasMetric), rows: rows.sort((a, b) => b.point!.time - a.point!.time), isStored };
}

/** Whether an answer has the points themselves, and not something calculated from them. */
const hasStoredPoints = (command: string) => !/\s(AVG|MIN|MAX|SUM|COUNT|RATE)(\s+(EVERY|BY|COMBINED)\b.*)?$/i.test(command);

/** Steps start at the same times for all series, so they fit side by side. */
export const usualShape = (answer: Answer): Shape =>
  answer.kind === "series" && answer.series.length > 1 && answer.series.length <= 12 && /\sEVERY\s/i.test(answer.command) ? "wide" : "long";

const number = (text: string): Cell => (/^-?\d{1,15}(\.\d+)?$/.test(text) ? Number(text) : text);

export function sheetOf(answer: Answer, shape: Shape): Sheet {
  switch (answer.kind) {
    case "series": return sheetOfSeries(answer.series, shape, hasStoredPoints(answer.command));
    case "names": return { columns: [{ name: "name", kind: "text" }], rows: answer.names.map((name) => ({ cells: [name] })) };
    case "counts": return {
      columns: answer.columns.map((name, index) => ({ name: name.toLowerCase(), kind: index ? "number" : "text" })),
      rows: answer.rows.map(([name, numbers]) => ({ cells: [name, ...numbers] })),
    };
    case "facts": return { columns: [{ name: "name", kind: "text" }, { name: "value", kind: "text" }], rows: answer.facts.map(([name, fact]) => ({ cells: [name, number(fact)] })) };
    case "text": return { columns: [{ name: "answer", kind: "text" }], rows: [{ cells: [answer.text] }] };
  }
}

const two = (value: number) => String(value).padStart(2, "0");
/** A time to the millisecond, as a clock here shows it. */
export function exactTime(time: number): string {
  const at = new Date(time);
  if (Number.isNaN(at.getTime())) return String(time);
  return `${at.getFullYear()}-${two(at.getMonth() + 1)}-${two(at.getDate())} ${two(at.getHours())}:${two(at.getMinutes())}:${two(at.getSeconds())}.${String(at.getMilliseconds()).padStart(3, "0")}`;
}

export const cellText = (cell: Cell | undefined, column: Column): string =>
  cell === null || cell === undefined ? "" : column.kind === "time" ? exactTime(Number(cell)) : String(cell);

export type Sorting = { column: number; isDown: boolean };

/** The rows that contain all typed words, in the chosen order. */
export function arrange(sheet: Sheet, filter: string, sorting: Sorting | undefined): Row[] {
  const words = filter.toLowerCase().split(/\s+/).filter(Boolean);
  const { columns } = sheet;
  let rows = sheet.rows;
  if (words.length) {
    rows = rows.filter((row) => {
      const text = row.cells.map((cell, index) => cellText(cell, columns[index]!)).join("\n").toLowerCase();
      return words.every((word) => text.includes(word));
    });
  }
  if (!sorting || !columns[sorting.column]) return rows;
  const { column, isDown } = sorting, sign = isDown ? -1 : 1;
  return [...rows].sort((a, b) => {
    const [one, other] = [a.cells[column] ?? null, b.cells[column] ?? null];
    // What is missing comes last in both directions.
    if (one === null || other === null) return Number(one === null) - Number(other === null);
    if (typeof one === "number" && typeof other === "number") return (one - other) * sign;
    return String(one).localeCompare(String(other), "en", { numeric: true }) * sign;
  });
}
