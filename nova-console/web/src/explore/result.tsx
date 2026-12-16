import { useMemo, useRef, useState, type ReactNode } from "react";
import type { Answer, Series } from "../lib/api.ts";
import { Legend, LineChart, MAX_LINES, type Line } from "../charts/line-chart.tsx";
import { count, duration, moment, value as show } from "../lib/format.ts";
import { Command } from "../ui/code.tsx";
import { CopyButton, IconButton, Segments } from "../ui/basics.tsx";

/** What tells a series apart: its labels, or the metric if it has none. */
export const nameOf = (series: Series) => series.labels.map(([, value]) => value).join(" · ") || series.metric;

/** The period that a command asked for, in the time of the server. */
export function periodOf(command: string): [from: number, to: number] | undefined {
  const last = [...command.matchAll(/ (-?\d+) (-?\d+)(?= |$)/g)].at(-1);
  return last && [Number(last[1]), Number(last[2])];
}

/**
 * Gives each series a color that it keeps while others come and go. `subject` is what the series are about: with a
 * new one, the colors start again.
 */
export function useLines(series: Series[], subject: string): Line[] {
  const colors = useRef({ subject: "", slots: new Map<string, number>() });
  return useMemo(() => {
    if (colors.current.subject !== subject) colors.current = { subject, slots: new Map() };
    const { slots } = colors.current;
    const keys = new Set(series.map((series) => series.key));
    const missing = [...keys].filter((key) => !slots.has(key)).length;
    for (const key of slots.keys()) if (slots.size + missing > MAX_LINES && !keys.has(key)) slots.delete(key);
    return series.map((series) => {
      if (!slots.has(series.key)) {
        const taken = new Set(slots.values());
        slots.set(series.key, Array.from({ length: MAX_LINES }, (_, slot) => slot + 1).find((slot) => !taken.has(slot)) ?? 1);
      }
      return { key: series.key, name: nameOf(series), color: `var(--series-${slots.get(series.key)})`, points: series.points };
    });
  }, [series, subject]);
}

type Row = [time: number, values: (number | null | undefined)[]];

export function rowsOf(series: Series[]): Row[] {
  const byTime = new Map<number, Row[1]>();
  series.forEach((one, index) => one.points.forEach(([time, value]) => {
    const row = byTime.get(time) ?? [];
    row[index] = value;
    byTime.set(time, row);
  }));
  return [...byTime].sort(([a], [b]) => b - a);
}

const quoted = (text: string) => (/[",\n]/.test(text) ? `"${text.replaceAll('"', '""')}"` : text);
/** Everything, with exact values and the oldest first, for a spreadsheet or a program. */
export const csvOf = (series: Series[], rows = rowsOf(series)) =>
  [["time", ...series.map((one) => quoted(one.key))], ...[...rows].reverse().map(([time, values]) => [new Date(time).toISOString(), ...series.map((_, index) => values[index] ?? "")])].map((row) => row.join(",")).join("\n");

/** All values as text, with the newest first. */
export function PointTable({ series, label, className = "max-h-[22rem]" }: { series: Series[]; label: string; className?: string }) {
  const LIMIT = 200;
  const rows = useMemo(() => rowsOf(series), [series]);
  return (
    <div>
      <div className={`scroll-x relative ${className} overflow-y-auto rounded-md border border-line`} tabIndex={0} role="region" aria-label={`Table: ${label}`}>
        <table className="figures w-full text-[13px]">
          <thead className="sticky top-0 bg-surface text-left shadow-[0_1px_0_var(--line)]">
            <tr>
              <th scope="col" className="px-3 py-2 font-semibold">Time</th>
              {series.map((one) => <th key={one.key} scope="col" title={one.key} className="max-w-48 truncate px-3 py-2 text-right font-semibold">{nameOf(one)}</th>)}
            </tr>
          </thead>
          <tbody>
            {rows.slice(0, LIMIT).map(([time, values]) => (
              <tr key={time} className="border-t border-line first:border-0">
                <td className="px-3 py-1.5 whitespace-nowrap text-muted">{moment(time)}</td>
                {series.map((one, index) => <td key={one.key} className="px-3 py-1.5 text-right">{show(values[index])}</td>)}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <div className="mt-3 flex items-center justify-between gap-4 text-[13px] text-muted">
        <span>{rows.length > LIMIT ? `The newest ${LIMIT} of ${count(rows.length)} rows.` : ""}</span>
        <CopyButton text={csvOf(series, rows)} label="Copy all as CSV" />
      </div>
    </div>
  );
}

/** What a single line did, in place of a legend that would only repeat its name. */
function Summary({ points }: { points: Line["points"] }) {
  const values = points.flatMap(([, value]) => (value === null ? [] : [value]));
  if (!values.length) return null;
  const least = values.reduce((a, b) => Math.min(a, b)), most = values.reduce((a, b) => Math.max(a, b));
  return (
    <p className="text-[13px] leading-7 text-muted">
      <b className="font-semibold text-ink">{show(values.at(-1))}</b> at the end{least < most && <>, and between <b className="font-semibold text-ink">{show(least)}</b> and <b className="font-semibold text-ink">{show(most)}</b></>}
    </p>
  );
}

/** The series that have points, in the order of their names. */
export const inOrder = (series: Series[]) => series.filter((series) => series.points.length).sort((a, b) => a.key.localeCompare(b.key, "en", { numeric: true }));

type Props = {
  answer: Extract<Answer, { kind: "series" }>;
  from: number;
  to: number;
  /** What the series are about. With another subject, colors and choices start again. */
  subject: string;
  isStale?: boolean;
  height?: number;
  label: string;
  onZoom?: (from: number, to: number) => void;
  /** For places that have a table of their own. */
  isChartOnly?: boolean;
  /** Areas on top of each other, for parts of a whole. */
  isStacked?: boolean;
  /** More to do with the chart, beside the choice between chart and table. */
  children?: ReactNode;
};

/** Lines or a table, and what is in them. */
export function SeriesResult({ answer, from, to, subject, isStale, height, label, onZoom, isChartOnly, isStacked, children }: Props) {
  const [form, setForm] = useState<"chart" | "table">("chart");
  const [choice, setChoice] = useState({ subject, page: 0, only: [] as string[] });
  const [pointed, setPointed] = useState<string>();
  const { page, only } = choice.subject === subject ? choice : { page: 0, only: [] as string[] };

  const sorted = useMemo(() => inOrder(answer.series), [answer]);
  const pages = Math.ceil(sorted.length / MAX_LINES);
  const start = Math.min(page, Math.max(pages - 1, 0)) * MAX_LINES;
  const series = useMemo(() => sorted.slice(start, start + MAX_LINES), [sorted, start]);
  const lines = useLines(series, subject);

  const isAlone = only.some((key) => series.some((series) => series.key === key));
  const isShown = (key: string) => !isAlone || only.includes(key);
  const toggle = (key: string) => {
    const next = !isAlone ? [key] : only.includes(key) ? only.filter((other) => other !== key) : [...only, key];
    setChoice({ subject, page, only: next.length < series.length ? next : [] });
  };
  const turn = (by: number) => setChoice({ subject, page: start / MAX_LINES + by, only: [] });
  const shownLines = useMemo(() => lines.filter((line) => isShown(line.key)), [lines, choice, subject]);

  return (
    <div>
      <div className="mb-4 flex flex-wrap items-start justify-between gap-x-6 gap-y-3">
        <div className="min-w-0 flex-1 basis-64">
          {lines.length === 1 ? <Summary points={lines[0]!.points} /> : <Legend lines={lines} isShown={isShown} onToggle={toggle} onPoint={setPointed} />}
          {pages > 1 && (
            <div className="mt-1.5 flex items-center gap-1 text-[13px] text-muted">
              <span className="figures">Series {start + 1} to {start + series.length} of {count(sorted.length)}</span>
              <IconButton icon="right" label="The series before" onClick={() => turn(-1)} disabled={!start} className="rotate-180" />
              <IconButton icon="right" label="The next series" onClick={() => turn(1)} disabled={start + MAX_LINES >= sorted.length} />
            </div>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {children}
          {!isChartOnly && <Segments label="Show as" options={[["chart", "Chart"], ["table", "Table"]]} value={form} onChange={setForm} />}
        </div>
      </div>
      {form === "chart" || isChartOnly
        ? <LineChart lines={shownLines} from={from} to={to} isStale={isStale} height={height} label={label} isStacked={isStacked} highlighted={pointed !== undefined && isShown(pointed) ? pointed : undefined} onZoom={onZoom} />
        : <PointTable series={series.filter((series) => isShown(series.key))} label={label} />}
    </div>
  );
}

/** The command behind a chart, for those who want to know or use it. */
export function CommandLine({ answer, actions }: { answer: Answer; actions?: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-md bg-sunken py-1.5 pr-1.5 pl-3.5">
      <code className="scroll-x min-w-0 flex-1 basis-52 py-1 font-mono text-[13px] whitespace-nowrap max-sm:mr-2 max-sm:basis-full" tabIndex={0}><Command>{answer.command}</Command></code>
      <span className="figures mr-auto text-[13px] whitespace-nowrap text-muted">{duration(answer.took_us)}</span>
      <CopyButton text={answer.command} look="icon" label="Copy the command" />
      {actions}
    </div>
  );
}
