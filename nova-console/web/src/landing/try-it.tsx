import { useEffect, useState } from "react";
import { CommandLine, nameOf, SeriesResult } from "../explore/result.tsx";
import { RANGES, Sentence, type View } from "../explore/sentence.tsx";
import { ApiError, demo, messageOf, type Answer, type Label } from "../lib/api.ts";
import { tick, value as show } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Problem } from "../ui/basics.tsx";

/** What the demo knows, with the label and the unit of each. */
const CAFE: Record<string, { label: string | null; unit: string }> = {
  temperature: { label: "room", unit: " °C" },
  visitors: { label: null, unit: " people" },
  power_watts: { label: "device", unit: " W" },
  "web.latency_ms": { label: "page", unit: " ms" },
};

const view = (metric: string, show: string, range: string): View => ({ metric, show, by: CAFE[metric]!.label ?? "*", range, every: "", where: [] });
/** Keeps small text clear where the light of the scene flies past behind it. Nobody sees it otherwise. */
export const clear = "w-fit bg-ground/90 shadow-[0_0_12px_8px_rgb(11_13_26/90%)]";

const QUESTIONS: [string, View][] = [
  ["How warm is each room?", view("temperature", "avg", "24h")],
  ["When was it busiest?", view("visitors", "max", "24h")],
  ["Which device needs the most power?", view("power_watts", "avg", "6h")],
  ["Is the website slow?", view("web.latency_ms", "max", "1h")],
];
const isSame = (a: View, b: View) => a.metric === b.metric && a.show === b.show && a.range === b.range && a.by === b.by;

type SeriesAnswer = Extract<Answer, { kind: "series" }>;

/** The answer as a sentence, for everybody who would rather read than look at a chart. */
function InWords({ answer, view }: { answer: SeriesAnswer; view: View }) {
  const found = answer.series.flatMap((series) => series.points.flatMap(([time, value]) => (value === null ? [] : [{ name: series.labels.length ? nameOf(series).replaceAll("_", " ") : "", time, value }])));
  if (!found.length) return null;
  const part = (isHighest: boolean) => {
    const { name, time, value } = found.reduce((best, one) => ((isHighest ? one.value > best.value : one.value < best.value) ? one : best));
    return <><b className="font-semibold text-ink">{show(value)}{CAFE[view.metric]!.unit}</b> {name && <>({name}) </>}at {tick(time, RANGES[view.range]!.length)}</>;
  };
  return <>{view.show !== "min" && <>The highest was {part(true)}. </>}{view.show !== "max" && <>The lowest was {part(false)}.</>}</>;
}

export function TryIt() {
  const [view, setView] = useState(QUESTIONS[0]![1]);
  const label = CAFE[view.metric]!.label;
  const labels: Label[] = label ? [{ name: label, values: [], has_more: false }] : [];
  const path = `/ask?metric=${view.metric}&show=${view.show}${view.by !== "*" ? `&by=${view.by}` : ""}&range=${view.range}`;
  const { data, error, isLoading, reload } = useResource(path, async (signal) => {
    const answer = await demo<SeriesAnswer>(path, signal);
    const to = Date.now();
    return { answer, view, from: to - RANGES[view.range]!.length, to, path };
  });
  // It may be back in a moment, and then nobody should have to ask for it.
  useEffect(() => {
    if (!error) return;
    const timer = setTimeout(reload, 8000);
    return () => clearTimeout(timer);
  }, [error, reload]);
  // The demo only combines by label or completely. A new metric starts with its own label.
  const change = (next: View) => setView({ ...next, by: (next.metric === view.metric && next.by) || CAFE[next.metric]!.label || "*" });

  return (
    <>
      <div className="mt-10 min-h-[2.5em] text-[clamp(1.55rem,3.5vw,2.7rem)] [&_.choice]:border-b-[0.07em]">
        <Sentence view={view} onChange={change} metrics={Object.keys(CAFE)} labels={labels} shows={["avg", "max", "min"]} ranges={["1h", "6h", "24h"]} />
      </div>
      <div role="group" aria-label="Questions to start with" className="-mx-5 mt-7 flex gap-2 overflow-x-auto px-5 py-1 [scrollbar-width:none] sm:mx-0 sm:flex-wrap sm:overflow-visible sm:px-0">
        {QUESTIONS.map(([question, asked]) => (
          <button key={question} type="button" aria-pressed={isSame(view, asked)} onClick={() => setView(asked)} className={`h-9 shrink-0 rounded-full border px-4 text-sm font-medium whitespace-nowrap transition-colors ${isSame(view, asked) ? "border-accent bg-accent-soft text-ink" : "border-line-strong bg-ground text-muted hover:border-faint hover:text-ink"}`}>
            {question}
          </button>
        ))}
      </div>
      {error && !data ? <div className="mt-8"><Problem onRetry={reload}>{error instanceof ApiError ? messageOf(error) : "The demo can't be reached."}</Problem></div> : (
        <>
          <p aria-live="polite" className={`figures mt-8 min-h-[3lh] text-lg text-muted sm:min-h-[1lh] ${clear}`}>{error ? (error instanceof ApiError ? messageOf(error) : "The demo can't be reached.") : data && <InWords answer={data.answer} view={data.view} />}</p>
          <div data-answer className="mt-6 min-h-[23rem]">
            {data && <SeriesResult answer={data.answer} from={data.from} to={data.to} subject={data.view.metric + data.view.by} isStale={Boolean(error) || (isLoading && data.path !== path)} label={`Chart of ${data.view.metric}`} />}
          </div>
          <div className="mt-5 min-h-11">{data && <CommandLine answer={data.answer} />}</div>
        </>
      )}
    </>
  );
}
