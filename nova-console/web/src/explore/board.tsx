import { useMemo, useState, type ReactNode } from "react";
import { HeatMap } from "../charts/heat-map.tsx";
import { Histogram } from "../charts/histogram.tsx";
import { Legend, LineChart, MAX_LINES, type Line } from "../charts/line-chart.tsx";
import type { Series } from "../lib/api.ts";
import { count } from "../lib/format.ts";
import { IconButton, Segments } from "../ui/basics.tsx";
import { FigureTable, figuresOf } from "./figures.tsx";
import { inOrder, nameOf, PointTable, useLines } from "./result.tsx";
import { EARLIER, everyOf, isAddable, showText, stepOf, type Form, type View } from "./view.ts";

/** Answers about one period. Those beside `series` have the same keys. */
export type Found = {
  series: Series[];
  /** The lowest and the highest values around an average. */
  low?: Series[]; high?: Series[];
  /** An earlier period, with its times moved to this one. */
  earlier?: Series[];
  from: number; to: number;
};

type Props = {
  found: Found;
  view: View;
  /** What the series are about. With another subject, colors and choices start again. */
  subject: string;
  isStale?: boolean;
  isLive?: boolean;
  onZoom?: (from: number, to: number) => void;
  onForm: (form: Form | undefined) => void;
  controls?: ReactNode;
  /** Below the chart. */
  strip?: ReactNode;
  /** What else could help with this many series. */
  advice?: ReactNode;
};

const REST = "\u0000rest";
const pointsOf = (series: Series[] | undefined) => series && new Map(series.map((one) => [one.key, one.points]));

/** With many series, the largest ones and the rest as one, so that the total stays true. */
function withRest(series: Series[]): Series[] {
  if (series.length <= MAX_LINES) return series;
  const size = new Map(series.map((one) => [one.key, one.points.reduce((sum, [, value]) => sum + (value ?? 0), 0)]));
  const largest = new Set([...series].sort((a, b) => size.get(b.key)! - size.get(a.key)!).slice(0, MAX_LINES - 1).map((one) => one.key));
  const rest = series.filter((one) => !largest.has(one.key)), totals = new Map<number, number>();
  for (const { points } of rest) for (const [time, value] of points) totals.set(time, (totals.get(time) ?? 0) + (value ?? 0));
  return [...series.filter((one) => largest.has(one.key)), { key: REST, metric: "", labels: [["", `${rest.length} others`]], points: [...totals].sort(([a], [b]) => a - b) }];
}

/** A chart with everything that belongs to it: what each series did, and how the values are spread. */
export function Board({ found, view, subject, isStale, isLive, onZoom, onForm, controls, strip, advice }: Props) {
  const { from, to } = found;
  const [choice, setChoice] = useState({ subject, page: 0, only: [] as string[] });
  const [pointed, setPointed] = useState<string>();
  const { page, only: chosen } = choice.subject === subject ? choice : { page: 0, only: [] as string[] };

  const all = useMemo(() => inOrder(found.series), [found.series]);
  const [low, high, earlier] = useMemo(() => [pointsOf(found.low), pointsOf(found.high), pointsOf(found.earlier)], [found]);
  const only = useMemo(() => chosen.filter((key) => all.some((one) => one.key === key)), [chosen, all]);
  const canStack = isAddable(view.show) && all.length > 1 && all.every((one) => one.points.every(([, value]) => value === null || value >= 0));
  const form = view.form === "stack" && !canStack ? undefined : view.form;

  const pages = Math.ceil(all.length / MAX_LINES), start = Math.min(page, Math.max(pages - 1, 0)) * MAX_LINES;
  const drawn = useMemo(() => {
    if (form === "stack") return only.length ? all.filter((one) => only.includes(one.key)).slice(0, MAX_LINES) : withRest(all);
    const part = all.slice(start, start + MAX_LINES);
    return only.every((key) => part.some((one) => one.key === key)) ? part : all.filter((one) => only.includes(one.key)).slice(0, MAX_LINES);
  }, [all, only, start, form]);
  const colored = useLines(useMemo(() => drawn.filter((one) => one.key !== REST), [drawn]), subject);
  const lines = useMemo(() => {
    const byKey = new Map(colored.map((line) => [line.key, line]));
    return drawn.map((one): Line => ({
      ...(byKey.get(one.key) ?? { key: one.key, name: nameOf(one), color: "var(--faint)", points: one.points }),
      ...(low?.has(one.key) && high?.has(one.key) && { band: { low: low.get(one.key)!, high: high.get(one.key)! } }),
      ...(earlier?.has(one.key) && { earlier: earlier.get(one.key)! }),
    }));
  }, [drawn, colored, low, high, earlier]);
  const isShown = (key: string) => !only.length || only.includes(key);
  const shown = useMemo(() => {
    const some = lines.filter((line) => isShown(line.key));
    // Pointing at a series that isn't among the lines brings it there for a moment.
    const guest = pointed !== undefined && !some.some((line) => line.key === pointed) && form !== "stack" ? all.find((one) => one.key === pointed) : undefined;
    return guest ? [...some, { key: guest.key, name: nameOf(guest), color: "var(--ink)", points: guest.points }] : some;
  }, [lines, only, pointed, all, form]);
  const behind = useMemo(() => (only.length || form ? undefined : all.filter((one) => !lines.some((line) => line.key === one.key)).slice(0, 60).map((one) => one.points)), [all, lines, only, form]);

  const toggle = (key: string, isAdding: boolean) => {
    if (key === REST) return;
    const next = isAdding ? (only.includes(key) ? only.filter((other) => other !== key) : [...only, key].slice(-MAX_LINES)) : only.length === 1 && only[0] === key ? [] : [key];
    setChoice({ subject, page: start / MAX_LINES, only: next.length < all.length ? next : [] });
  };
  const turn = (by: number) => setChoice({ subject, page: start / MAX_LINES + by, only: [] });

  const figures = useMemo(() => figuresOf(all, low, high, earlier), [all, low, high, earlier]);
  const inView = pointed !== undefined ? [pointed] : only;
  const values = useMemo(() => all.filter((one) => !inView.length || inView.includes(one.key)).flatMap((one) => one.points.flatMap(([, value]) => (value === null ? [] : [value]))), [all, inView.join("\n")]);
  const colorOf = (key: string) => colored.find((line) => line.key === key)?.color;
  const single = inView.length === 1 ? inView[0] : all.length === 1 ? all[0]!.key : undefined;
  const singleName = single !== undefined && all.length > 1 ? nameOf(all.find((one) => one.key === single) ?? all[0]!) : undefined;

  const label = `${showText(view)} of ${view.metric}`, step = stepOf(everyOf(view));
  const earlierName = earlier && view.compare ? EARLIER[view.compare]!.name : undefined;
  const heat = useMemo(() => all.filter((one) => isShown(one.key)).slice(0, 100).map((one) => ({ key: one.key, name: nameOf(one), points: one.points })), [all, only]);
  const forms = [["lines", "Lines"], ...(canStack ? [["stack", "Stacked"] as const] : []), ["heat", "Heat map"], ["table", "Table"]] as const;
  return (
    <div className="@container">
      <div className="p-4 sm:p-5">
        <div className="mb-3 flex flex-wrap items-start justify-between gap-x-5 gap-y-2">
          <div className="min-w-0 flex-1 basis-60">
            {form === "heat" || form === "table"
              ? <p className="text-[13px] leading-8 text-muted">{only.length ? `${only.length} of ${count(all.length)} series` : all.length > 100 && form === "heat" ? `The first 100 of ${count(all.length)} series` : all.length > 1 ? `All ${count(all.length)} series` : nameOf(all[0]!)}</p>
              : lines.length > 1 ? <Legend lines={lines} isShown={isShown} onToggle={toggle} onPoint={setPointed} />
              : <p className="truncate text-[13px] leading-8 text-muted" title={nameOf(all[0]!)}><b className="font-semibold text-ink">{nameOf(all[0]!)}</b></p>}
            {!form && pages > 1 && !only.length && (
              <div className="mt-1 flex items-center gap-1 text-[13px] text-muted">
                <span className="figures">Lines {start + 1} to {Math.min(start + MAX_LINES, all.length)} of {count(all.length)}</span>
                <IconButton icon="right" label="The lines before" onClick={() => turn(-1)} disabled={!start} className="rotate-180" />
                <IconButton icon="right" label="The next lines" onClick={() => turn(1)} disabled={start + MAX_LINES >= all.length} />
              </div>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-2">
            {controls}
            <div className="scroll-x max-w-full"><Segments label="Show as" options={forms} value={form ?? "lines"} onChange={(form) => onForm(form === "lines" ? undefined : form)} /></div>
          </div>
        </div>
        {form === "heat" ? (
          <HeatMap rows={heat} from={from} to={to} step={step} height={420} label={label} isStale={isStale} highlighted={pointed} onPoint={setPointed} onChoose={(key) => toggle(key, false)} />
        ) : form === "table" ? (
          <PointTable series={all.filter((one) => isShown(one.key)).slice(0, 50)} label={label} className="max-h-[24rem]" />
        ) : (
          <LineChart lines={shown} others={behind} from={from} to={to} height={420} label={label} isStacked={form === "stack"} startsAtZero={view.show === "count"} hasMarks isLive={isLive} isStale={isStale} earlierName={earlierName} highlighted={pointed !== undefined && shown.length > 1 && shown.some((line) => line.key === pointed) ? pointed : undefined} onZoom={onZoom} />
        )}
        {strip && <div className="mt-3">{strip}</div>}
        {earlierName && !found.earlier?.some((one) => one.points.length) && <p className="mt-3 text-[13px] text-muted">There are no points {earlierName} to compare with.</p>}
        {advice}
      </div>
      <div className="grid gap-x-7 border-t border-line p-4 sm:p-5 @3xl:grid-cols-[minmax(0,1fr)_15rem] @5xl:gap-x-10 @5xl:grid-cols-[minmax(0,1fr)_22rem]">
        <section aria-label="Figures of each series" className="min-w-0"><FigureTable figures={figures} colorOf={colorOf} only={only} pointed={pointed} onPoint={setPointed} onToggle={toggle} earlierName={earlierName} /></section>
        <section className="min-w-0 @max-3xl:mt-6 @max-3xl:border-t @max-3xl:border-line @max-3xl:pt-5">
          <h2 className="truncate pt-2 text-[13px] font-semibold">How the values are spread{singleName && <span className="font-normal text-muted"> in {singleName}</span>}</h2>
          {values.length > 0 && <Histogram values={values} color={(single !== undefined && colorOf(single)) || "var(--accent)"} label={`How the values of ${view.metric} are spread`} />}
        </section>
      </div>
    </div>
  );
}

