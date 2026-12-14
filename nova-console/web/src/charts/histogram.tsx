import { useMemo, useState, type KeyboardEvent } from "react";
import { count, plural } from "../lib/format.ts";
import { useWidth } from "../lib/hooks.ts";
import { niceTicks } from "../lib/scale.ts";
import { axisTexts } from "./line-chart.tsx";

const BOTTOM = 24, TOP = 6;

/** How often values of each size occur. What it says about a bar is a line of text above it, so nothing covers it. */
export function Histogram({ values, color, label, height = 168 }: { values: number[]; color: string; label: string; height?: number }) {
  const [ref, width] = useWidth();
  const [at, setAt] = useState<number>();
  const { edges, totals } = useMemo(() => {
    const low = values.reduce((a, b) => Math.min(a, b), Infinity), high = values.reduce((a, b) => Math.max(a, b), -Infinity);
    const edges = niceTicks(low, high, 22);
    const totals = new Array<number>(edges.length - 1).fill(0);
    const step = edges[1]! - edges[0]!;
    for (const value of values) totals[Math.min(Math.max(Math.floor((value - edges[0]!) / step + 1e-9), 0), totals.length - 1)]!++;
    return { edges, totals };
  }, [values]);
  const texts = axisTexts(edges);
  const most = Math.max(...totals), band = width / totals.length, bar = Math.max(band - 2, 1);
  const active = at !== undefined && at < totals.length ? at : undefined;
  const textOf = (index: number) => `${texts[index]} to ${texts[index + 1]}: ${plural(totals[index]!, "value")}, ${Math.round((totals[index]! / values.length) * 100)}%`;
  const peak = totals.indexOf(most);
  const type = (event: KeyboardEvent) => {
    const next = { ArrowLeft: (active ?? totals.length) - 1, ArrowRight: (active ?? -1) + 1, Home: 0, End: totals.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    setAt(Math.min(Math.max(next, 0), totals.length - 1));
  };
  // As many labels as fit, and always those of the same distance.
  const every = Math.ceil(edges.length / Math.max(width / 52, 2));
  return (
    <div ref={ref}>
      <p className="figures mb-2 h-5 truncate text-[13px] text-muted">{active === undefined ? <>Most often <span className="font-semibold text-ink">{texts[peak]} to {texts[peak + 1]}</span></> : textOf(active)}</p>
      <svg width={width || "100%"} height={height} tabIndex={0} role="slider" aria-label={`${label}. The arrow keys read it.`} aria-valuemin={0} aria-valuemax={totals.length - 1} aria-valuenow={active ?? peak} aria-valuetext={textOf(active ?? peak)}
        onPointerMove={(event) => setAt(Math.min(Math.max(Math.floor((event.clientX - event.currentTarget.getBoundingClientRect().left) / band), 0), totals.length - 1))} onPointerLeave={() => setAt(undefined)} onBlur={() => setAt(undefined)} onKeyDown={type} className="block touch-pan-y">
        {width > 0 && (
          <>
            {totals.map((total, index) => {
              const tall = total ? Math.max((total / most) * (height - TOP - BOTTOM), 2) : 0, floor = height - BOTTOM, round = Math.min(4, bar / 2, tall);
              return tall > 0 && <path key={index} d={`M${index * band + 1} ${floor}v${round - tall}q0 ${-round} ${round} ${-round}h${bar - 2 * round}q${round} 0 ${round} ${round}v${tall - round}Z`} fill={color} opacity={active === undefined ? 0.8 : active === index ? 1 : 0.35} className="transition-opacity duration-100" />;
            })}
            <line x1={0} x2={width} y1={height - BOTTOM + 0.5} y2={height - BOTTOM + 0.5} stroke="var(--line-strong)" />
            {edges.map((edge, index) => index % every === 0 && <text key={edge} x={index * band} y={height - 6} textAnchor={index === 0 ? "start" : index === edges.length - 1 ? "end" : "middle"} className="figures fill-faint text-[12px]">{texts[index]}</text>)}
          </>
        )}
      </svg>
      <span className="sr-only">{count(values.length)} values</span>
    </div>
  );
}
