import { useId } from "react";
import { Link } from "react-router";
import { axisTexts } from "../../charts/line-chart.tsx";
import type { Point } from "../../lib/api.ts";
import { ago, plural, value } from "../../lib/format.ts";
import { useWidth } from "../../lib/hooks.ts";
import { niceTicks, usualStep, withoutGaps } from "../../lib/scale.ts";
import { Icon } from "../../ui/icons.tsx";
import { curve, linesOf, namesOf, stepOf, type MetricCourse, type Summary } from "./data.ts";

type Props = { summary: Summary; at: number | undefined; onAt: (time: number | undefined) => void };

/** Every metric with each of its series. Pointing at one chart marks the same moment in all of them. */
export function Courses({ summary, ...shared }: Props) {
  return (
    <ul className="grid gap-px overflow-hidden rounded-xl border border-line bg-line md:grid-cols-2 xl:grid-cols-3">
      {summary.metrics.map((metric) => <Course key={metric.name} metric={metric} summary={summary} {...shared} />)}
      {/* Fills the last row, so that the panel ends in a straight line. */}
      <li className={`grid bg-surface ${summary.metrics.length % 2 ? "" : "md:max-xl:hidden"} ${["xl:hidden", "xl:col-span-2", ""][summary.metrics.length % 3]}`}>
        <Link to="explore" className="group flex min-h-24 flex-col justify-end p-5 transition-colors hover:bg-sunken focus-visible:-outline-offset-2 sm:p-6">
          <span className="title flex items-center gap-2 text-lg">Ask something <Icon name="arrow" className="transition-transform group-hover:translate-x-1" /></span>
          <span className="mt-1 max-w-[34ch] text-[13px] text-muted">{summary.has_more ? "These are the metrics with the most series. Explore shows all of them, with" : "Explore compares them, with"} other periods, filters, and groups.</span>
        </Link>
      </li>
    </ul>
  );
}

const near = (points: Point[], at: number, step: number) => points.find(([time]) => time <= at && at < time + step)?.[1];

function Course({ metric, summary, at, onAt }: { metric: MetricCourse } & Props) {
  const lines = linesOf(metric, summary), names = namesOf(lines), step = stepOf(metric, summary.width);
  const isBand = metric.series > 1 && lines.length === 1 && Boolean(metric.low);
  const shown = lines.map(({ points, latest }) => (at !== undefined ? near(points, at, step) : metric.is_rate ? points.at(-1)?.[1] : latest?.[1] ?? points.at(-1)?.[1]));
  const bound = (points: Point[] | null) => (points ? (at === undefined ? points.at(-1)?.[1] : near(points, at, step)) : undefined);
  const stopped = new Map((metric.health?.named ?? []).map(([labels, since]) => [String(labels), since]));
  const unit = metric.is_rate ? <span className="text-muted"> /s</span> : null;
  return (
    <li className="min-w-0 bg-surface">
      <Link to={`explore?metric=${encodeURIComponent(metric.name)}`} className="flex h-full flex-col p-5 pb-4 transition-colors hover:bg-sunken/60 focus-visible:-outline-offset-2 sm:px-6">
        <span className="flex h-7 items-center justify-between gap-4">
          <span className="truncate font-mono text-[13px] font-semibold" title={metric.name}>{metric.name}</span>
          {lines.length === 1 && !isBand
            ? <span className="display-small figures text-2xl">{value(shown[0])}<span className="font-sans text-sm tracking-normal">{unit}</span></span>
            : <span className="text-[13px] whitespace-nowrap text-muted">{plural(metric.series, "series", "series")}</span>}
        </span>
        <Lines metric={metric} lines={lines.map(({ points }) => points)} summary={summary} step={step} at={at} onAt={onAt} />
        {isBand ? (
          <span className="mt-auto grid grid-cols-3 pt-3 text-[13px]">
            {([["Lowest", bound(metric.low)], ["Average", shown[0]], ["Highest", bound(metric.high)]] as const).map(([name, number]) => (
              <span key={name}><span className="block text-muted">{name}</span><span className="figures font-semibold">{value(number)}</span></span>
            ))}
          </span>
        ) : lines.length > 1 && (
          <span className="mt-auto grid grid-cols-[repeat(auto-fill,minmax(9.25rem,1fr))] gap-x-4 gap-y-1 pt-3 text-[13px]">
            {names.map((name, index) => (
              <span key={name} className="flex min-w-0 items-center gap-1.5">
                <span className="h-0.5 w-2.5 shrink-0 rounded-full" style={{ background: `var(--series-${index + 1})` }} />
                <span className="truncate text-muted" title={name}>{name}</span>
                {/* The value of a sensor that stopped isn't a present one. */}
                {at === undefined && stopped.has(String(lines[index]!.labels))
                  ? <span className="ml-auto whitespace-nowrap text-warning">{ago(stopped.get(String(lines[index]!.labels))!)}</span>
                  : <span className="figures ml-auto font-semibold whitespace-nowrap">{value(shown[index])}{unit}</span>}
              </span>
            ))}
          </span>
        )}
        {!lines.some(({ points }) => points.length) && <span className="mt-auto pt-3 text-[13px] text-muted">Nothing arrived in this time.</span>}
      </Link>
    </li>
  );
}

const HEIGHT = 132, TOP = 12, BOTTOM = 8, RIGHT = 8;

function Lines({ metric, lines, summary: { from, to, width: period }, step, at, onAt }: { metric: MetricCourse; lines: Point[][]; summary: Summary; step: number } & Omit<Props, "summary">) {
  const [ref, width] = useWidth();
  const id = useId();
  const values = [...lines, metric.low ?? [], metric.high ?? []].flat().flatMap(([, value]) => (value === null ? [] : [value]));
  if (!values.length) return <span className="mt-4 block border-y border-line" style={{ height: HEIGHT - 20 }} />;
  const least = Math.min(...values), most = Math.max(...values);
  const ticks = niceTicks(least >= 0 && least < most * 0.35 ? 0 : least, most, 2), low = ticks[0]!, high = ticks.at(-1)!;
  const texts = axisTexts(ticks), left = Math.max(...texts.map((text) => text.length)) * 6.6 + 10;
  const x = (time: number) => left + ((time - from) / (to - from || 1)) * (width - left - RIGHT);
  const y = (value: number) => TOP + ((high - value) / (high - low || 1)) * (HEIGHT - TOP - BOTTOM);
  // A value stands for a whole period, so it belongs in its middle.
  const place = ([time, value]: [number, number]): [number, number] => [x(Math.min(time + step / 2, to)), y(value)];
  const floor = HEIGHT - BOTTOM, longest = Math.max(step, usualStep(lines)) * 2.2;
  const { low: lowest, high: highest } = metric;
  const band = lowest && highest && lowest.length === highest.length && lowest.length > 1
    ? `${curve(highest.map(([time, value]) => place([time, value ?? 0])))}L${[...lowest].reverse().map(([time, value]) => place([time, value ?? 0]).map((n) => n.toFixed(1)).join(" ")).join("L")}Z` : undefined;
  return (
    <svg
      ref={ref} height={HEIGHT} className="mt-3 block w-full touch-pan-y" aria-hidden
      onPointerMove={(event) => {
        const time = from + ((event.clientX - event.currentTarget.getBoundingClientRect().left - left) / (width - left - RIGHT)) * (to - from);
        onAt(time < from || time > to ? undefined : from + Math.floor((time - from) / period) * period);
      }}
      onPointerLeave={() => onAt(undefined)}
    >
      {width > 0 && (
        <>
          <defs>{lines.map((_, index) => <linearGradient key={index} id={`${id}${index}`} gradientUnits="userSpaceOnUse" x1="0" x2="0" y1={TOP} y2={floor}><stop stopColor={`var(--series-${index + 1})`} stopOpacity={lines.length === 1 ? 0.32 : 0.16} /><stop offset="1" stopColor={`var(--series-${index + 1})`} stopOpacity={0} /></linearGradient>)}</defs>
          {ticks.map((tick, index) => (
            <g key={tick}>
              <line x1={left} x2={width - RIGHT} y1={y(tick)} y2={y(tick)} stroke="var(--line)" />
              <text x={left - 8} y={y(tick)} dy="0.32em" textAnchor="end" className="figures fill-faint text-[11px]">{texts[index]}</text>
            </g>
          ))}
          {at !== undefined && <line x1={x(at + period / 2)} x2={x(at + period / 2)} y1={TOP - 6} y2={floor} stroke="var(--faint)" />}
          {band && <path d={band} fill="var(--series-1)" fillOpacity={0.16} />}
          {lines.map((points, index) => {
            const color = `var(--series-${index + 1})`, parts = withoutGaps(points, longest);
            const now = at === undefined ? parts.at(-1)?.at(-1) : parts.flat().find(([time]) => time <= at && at < time + step);
            return (
              <g key={index}>
                {parts.map((part) => {
                  const places = part.map(place), [first, last] = [places[0]!, places.at(-1)!];
                  return part.length === 1 ? <circle key={part[0]![0]} cx={first[0]} cy={first[1]} r={2} fill={color} /> : (
                    <g key={part[0]![0]}>
                      {!band && <path d={`${curve(places)}L${last[0]} ${floor}L${first[0]} ${floor}Z`} fill={`url(#${id}${index})`} />}
                      <path d={curve(places)} fill="none" stroke={color} strokeWidth={2} strokeLinejoin="round" strokeLinecap="round" />
                    </g>
                  );
                })}
                {now && <circle cx={place(now)[0]} cy={place(now)[1]} r={4} fill={color} stroke="var(--surface)" strokeWidth={2} />}
              </g>
            );
          })}
        </>
      )}
    </svg>
  );
}
