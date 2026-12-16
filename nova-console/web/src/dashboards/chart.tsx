import { useMemo } from "react";
import type { Answer, ChartView, Series } from "../lib/api.ts";
import { Spark } from "../charts/line-chart.tsx";
import { cellText, sheetOf, usualShape } from "../data/sheet.ts";
import { inOrder, nameOf, periodOf, SeriesResult } from "../explore/result.tsx";
import { count, moment, value as show } from "../lib/format.ts";

const hasCourse = (series: Series[]) =>
  series.some((one) => one.points.length > 1);

/** The series of several answers as one, so that they can be compared in one chart. */
function together(answer: Answer, also: Answer[]): Answer {
  if (answer.kind !== "series" || !also.length) return answer;
  const seen = new Set<string>(),
    series: Series[] = [];
  for (const one of [answer, ...also]) {
    if (one.kind !== "series") continue;
    for (const part of one.series) {
      let key = part.key;
      for (let number = 2; seen.has(key); number++)
        key = `${part.key} (${number})`;
      seen.add(key);
      series.push(key === part.key ? part : { ...part, key });
    }
  }
  return { ...answer, series };
}

/** What a saved query found, in the form that was chosen for it. `also` holds what it is compared with. */
export function AnswerView({
  answer: first,
  also = [],
  view,
  title,
  isWide,
}: {
  answer: Answer;
  also?: Answer[];
  view: ChartView;
  title: string;
  isWide?: boolean;
}) {
  const answer = useMemo(() => together(first, also), [first, also]);
  if (answer.kind !== "series") return <Rows answer={answer} />;
  const series = inOrder(answer.series);
  if (!series.length)
    return (
      <p className="py-8 text-center text-sm text-muted">
        There are no points in this period.
      </p>
    );
  if (view === "number") return <Numbers series={series} />;
  if (view === "bars") return <Bars series={series} title={title} />;
  // A single value for each series isn't a course, so there is nothing to draw.
  if (view === "table" || !hasCourse(series)) return <Rows answer={answer} />;
  const [from, to] = boundsOf(answer.command, series);
  return (
    <SeriesResult
      answer={answer}
      from={from}
      to={to}
      subject={title}
      height={isWide ? 280 : 232}
      label={title}
      isStacked={view === "area"}
      isChartOnly
    />
  );
}

/**
 * One bar for each series, the largest first, to compare them. A series with a course is shown by its average, and
 * the chart says so.
 */
function Bars({ series, title }: { series: Series[]; title: string }) {
  const MOST = 12;
  const bars = series
    .map((one) => {
      const values = one.points.flatMap(([, value]) =>
        value === null ? [] : [value],
      );
      const value = values.length
        ? values.reduce((sum, value) => sum + value, 0) / values.length
        : null;
      return {
        key: one.key,
        name: nameOf(one),
        value,
        isAverage: values.length > 1,
      };
    })
    .filter((bar): bar is typeof bar & { value: number } => bar.value !== null)
    .sort((a, b) => b.value - a.value);
  if (!bars.length)
    return (
      <p className="py-8 text-center text-sm text-muted">
        There are no values in this period.
      </p>
    );
  const shown = bars.slice(0, MOST);
  const largest = Math.max(
    ...shown.map((bar) => Math.abs(bar.value)),
    Number.MIN_VALUE,
  );
  return (
    <figure aria-label={title}>
      <ul className="space-y-0.5">
        {shown.map((bar) => (
          <li
            key={bar.key}
            className="group grid grid-cols-[minmax(5rem,32%)_1fr_auto] items-center gap-3 rounded-md px-1 py-1 hover:bg-sunken"
            title={`${bar.key}: ${bar.value}`}
          >
            <span className="truncate text-[13px] text-muted group-hover:text-ink">
              {bar.name}
            </span>
            <span className="h-5 min-w-0">
              <span
                className="block h-full rounded-r-[4px] bg-(--series-1) transition-[width] duration-500"
                style={{
                  width: `${Math.max((Math.abs(bar.value) / largest) * 100, 0.8)}%`,
                }}
              />
            </span>
            <span className="figures text-right text-[13px] font-semibold">
              {show(bar.value)}
            </span>
          </li>
        ))}
      </ul>
      <figcaption className="mt-2 px-1 text-[12px] text-muted">
        {bars.some((bar) => bar.isAverage)
          ? "The average of each series in this period."
          : "The value of each series."}
        {bars.length > MOST && ` The largest ${MOST} of ${count(bars.length)}.`}
      </figcaption>
    </figure>
  );
}

function boundsOf(command: string, series: Series[]): [number, number] {
  let first = Infinity,
    last = -Infinity;
  for (const { points } of series)
    for (const [time] of points)
      ((first = Math.min(first, time)), (last = Math.max(last, time)));
  return periodOf(command) ?? [first, last];
}

/** The newest value of each series. One alone gets all the space, with its course below. */
function Numbers({ series }: { series: Series[] }) {
  const MOST = 6;
  if (series.length === 1) {
    const { points } = series[0]!,
      newest = points.at(-1)!;
    return (
      <div>
        <div
          className="display-small figures truncate text-[2.75rem] leading-none"
          title={`${newest[1] ?? "no value"} at ${moment(newest[0])}`}
        >
          {show(newest[1])}
        </div>
        <div className="mt-2 mb-4 text-[13px] text-muted">
          {moment(newest[0])}
        </div>
        {points.length > 1 && (
          <Spark
            points={points}
            from={points[0]![0]}
            to={newest[0]}
            height={48}
          />
        )}
      </div>
    );
  }
  return (
    <dl className="divide-y divide-line">
      {series.slice(0, MOST).map((one) => (
        <div
          key={one.key}
          className="flex items-baseline justify-between gap-4 py-2 first:pt-0"
        >
          <dt className="truncate text-sm text-muted" title={one.key}>
            {nameOf(one)}
          </dt>
          <dd className="title figures text-xl">
            {show(one.points.at(-1)![1])}
          </dd>
        </div>
      ))}
      {series.length > MOST && (
        <div className="pt-2 text-[13px] text-muted">
          And {count(series.length - MOST)} more
        </div>
      )}
    </dl>
  );
}

function Rows({ answer }: { answer: Answer }) {
  const MOST = 100;
  const { columns, rows } = useMemo(
    () => sheetOf(answer, usualShape(answer)),
    [answer],
  );
  if (!rows.length)
    return (
      <p className="py-8 text-center text-sm text-muted">
        There is nothing to show.
      </p>
    );
  return (
    <div>
      <div
        className="scroll-x relative max-h-72 overflow-y-auto rounded-md border border-line"
        tabIndex={0}
        role="region"
        aria-label="Table"
      >
        <table className="figures w-full text-[13px]">
          <thead className="sticky top-0 bg-surface text-left shadow-[0_1px_0_var(--line)]">
            <tr>
              {columns.map((column, index) => (
                <th
                  key={index}
                  scope="col"
                  title={column.title}
                  className={`max-w-48 truncate px-3 py-2 font-semibold ${column.kind === "number" ? "text-right" : ""}`}
                >
                  {column.name}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {rows.slice(0, MOST).map((row, index) => (
              <tr key={index} className="border-t border-line first:border-0">
                {columns.map((column, at) => {
                  const cell = row.cells[at];
                  const text =
                    column.kind === "time"
                      ? moment(Number(cell))
                      : column.kind === "number"
                        ? show(typeof cell === "number" ? cell : null)
                        : cellText(cell, column);
                  return (
                    <td
                      key={at}
                      title={cellText(cell, column)}
                      className={`max-w-72 truncate px-3 py-1.5 ${column.kind === "number" ? "text-right" : column.kind === "time" ? "whitespace-nowrap text-muted" : ""}`}
                    >
                      {text}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {rows.length > MOST && (
        <p className="mt-2 text-[13px] text-muted">
          The first {MOST} of {count(rows.length)} rows.
        </p>
      )}
    </div>
  );
}
