import { useMemo } from "react";
import type { Answer, ChartView, Series } from "../lib/api.ts";
import { Spark } from "../charts/line-chart.tsx";
import { cellText, sheetOf, usualShape } from "../data/sheet.ts";
import { inOrder, nameOf, periodOf, SeriesResult } from "../explore/result.tsx";
import { count, moment, value as show } from "../lib/format.ts";

const hasCourse = (series: Series[]) => series.some((one) => one.points.length > 1);

/** What a saved query found, in the form that was chosen for it. */
export function AnswerView({ answer, view, title, isWide }: { answer: Answer; view: ChartView; title: string; isWide?: boolean }) {
  if (answer.kind !== "series") return <Rows answer={answer} />;
  const series = inOrder(answer.series);
  if (!series.length) return <p className="py-8 text-center text-sm text-muted">There are no points in this period.</p>;
  if (view === "number") return <Numbers series={series} />;
  // A single value for each series isn't a course, so there is nothing to draw.
  if (view === "table" || !hasCourse(series)) return <Rows answer={answer} />;
  const [from, to] = boundsOf(answer.command, series);
  return <SeriesResult answer={answer} from={from} to={to} subject={title} height={isWide ? 280 : 232} label={title} isChartOnly />;
}

function boundsOf(command: string, series: Series[]): [number, number] {
  let first = Infinity, last = -Infinity;
  for (const { points } of series) for (const [time] of points) (first = Math.min(first, time), last = Math.max(last, time));
  return periodOf(command) ?? [first, last];
}

/** The newest value of each series. One alone gets all the space, with its course below. */
function Numbers({ series }: { series: Series[] }) {
  const MOST = 6;
  if (series.length === 1) {
    const { points } = series[0]!, newest = points.at(-1)!;
    return (
      <div>
        <div className="display-small figures truncate text-[2.75rem] leading-none" title={`${newest[1] ?? "no value"} at ${moment(newest[0])}`}>{show(newest[1])}</div>
        <div className="mt-2 mb-4 text-[13px] text-muted">{moment(newest[0])}</div>
        {points.length > 1 && <Spark points={points} from={points[0]![0]} to={newest[0]} height={48} />}
      </div>
    );
  }
  return (
    <dl className="divide-y divide-line">
      {series.slice(0, MOST).map((one) => (
        <div key={one.key} className="flex items-baseline justify-between gap-4 py-2 first:pt-0">
          <dt className="truncate text-sm text-muted" title={one.key}>{nameOf(one)}</dt>
          <dd className="title figures text-xl">{show(one.points.at(-1)![1])}</dd>
        </div>
      ))}
      {series.length > MOST && <div className="pt-2 text-[13px] text-muted">And {count(series.length - MOST)} more</div>}
    </dl>
  );
}

function Rows({ answer }: { answer: Answer }) {
  const MOST = 100;
  const { columns, rows } = useMemo(() => sheetOf(answer, usualShape(answer)), [answer]);
  if (!rows.length) return <p className="py-8 text-center text-sm text-muted">There is nothing to show.</p>;
  return (
    <div>
      <div className="scroll-x relative max-h-72 overflow-y-auto rounded-md border border-line" tabIndex={0} role="region" aria-label="Table">
        <table className="figures w-full text-[13px]">
          <thead className="sticky top-0 bg-surface text-left shadow-[0_1px_0_var(--line)]">
            <tr>{columns.map((column, index) => <th key={index} scope="col" title={column.title} className={`max-w-48 truncate px-3 py-2 font-semibold ${column.kind === "number" ? "text-right" : ""}`}>{column.name}</th>)}</tr>
          </thead>
          <tbody>
            {rows.slice(0, MOST).map((row, index) => (
              <tr key={index} className="border-t border-line first:border-0">
                {columns.map((column, at) => {
                  const cell = row.cells[at];
                  const text = column.kind === "time" ? moment(Number(cell)) : column.kind === "number" ? show(typeof cell === "number" ? cell : null) : cellText(cell, column);
                  return <td key={at} title={cellText(cell, column)} className={`max-w-72 truncate px-3 py-1.5 ${column.kind === "number" ? "text-right" : column.kind === "time" ? "whitespace-nowrap text-muted" : ""}`}>{text}</td>;
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {rows.length > MOST && <p className="mt-2 text-[13px] text-muted">The first {MOST} of {count(rows.length)} rows.</p>}
    </div>
  );
}
