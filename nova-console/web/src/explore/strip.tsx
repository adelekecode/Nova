import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from "react";
import { axisTicks, axisTime, periodText, splitAtGaps } from "../charts/line-chart.tsx";
import type { Point } from "../lib/api.ts";
import { useWidth } from "../lib/hooks.ts";

type Period = [from: number, to: number];
type Part = "start" | "window" | "end";

type Props = {
  points: Point[];
  /** The longer period, and the part of it that the chart shows. */
  from: number; to: number; period: Period;
  label: string;
  /** Called while somebody drags, and once more with `isDone` when they let go. */
  onChange: (period: Period, isDone: boolean) => void;
};

const HEIGHT = 62, BOTTOM = 20, SPACE = 4;

/** A longer period with a window over the part that the chart shows. The window can be moved and resized. */
export function Strip({ points, from, to, period, label, onChange }: Props) {
  const [ref, width] = useWidth();
  const [draft, setDraft] = useState<Period>();
  const drag = useRef<{ part: Part; offset: number; start: Period } | undefined>(undefined);
  const timer = useRef(0), latest = useRef<Period>(period);
  useEffect(() => () => clearTimeout(timer.current), []);

  const [start, end] = draft ?? period;
  const x = (time: number) => SPACE + ((time - from) / (to - from || 1)) * (width - 2 * SPACE);
  const timeAt = (event: PointerEvent) => from + ((event.clientX - event.currentTarget.getBoundingClientRect().left - SPACE) / (width - 2 * SPACE)) * (to - from);
  // A shorter window couldn't be held.
  const least = Math.max(((to - from) * 14) / Math.max(width, 1), 2000);

  const { line, area } = useMemo(() => {
    const { parts } = splitAtGaps(points.filter(([time]) => time >= from - (to - from) / 50 && time <= to));
    const values = parts.flat().map(([, value]) => value);
    const low = values.reduce((a, b) => Math.min(a, b), Infinity), high = values.reduce((a, b) => Math.max(a, b), -Infinity);
    const y = (value: number) => (high === low ? (HEIGHT - BOTTOM) / 2 : 5 + ((high - value) / (high - low)) * (HEIGHT - BOTTOM - 10));
    const paths = width ? parts.map((part) => ({ path: part.map(([time, value]) => `${x(time).toFixed(1)} ${y(value).toFixed(1)}`).join("L"), first: x(part[0]![0]), last: x(part.at(-1)![0]) })) : [];
    return { line: paths.map(({ path, first, last }) => (first === last ? `M${first - 1} ${path.split(" ")[1]}h2` : `M${path}`)).join(""), area: paths.map(({ path, first, last }) => `M${path}L${last.toFixed(1)} ${HEIGHT - BOTTOM}L${first.toFixed(1)} ${HEIGHT - BOTTOM}Z`).join("") };
  }, [points, from, to, width]);

  const moved = ([start, end]: Period, part: Part, by: number): Period => {
    if (part === "start") return [Math.round(Math.min(Math.max(start + by, from), end - least)), end];
    if (part === "end") return [start, Math.round(Math.max(Math.min(end + by, to), start + least))];
    const shift = Math.round(Math.min(Math.max(by, from - start), to - end));
    return [start + shift, end + shift];
  };
  // The chart follows while somebody drags, but not more often than answers can come.
  const follow = (next: Period) => {
    setDraft(next);
    latest.current = next;
    if (!timer.current) timer.current = window.setTimeout(() => { timer.current = 0; if (drag.current) onChange(latest.current, false); }, 110);
  };
  const finish = () => {
    if (!drag.current) return;
    drag.current = undefined;
    clearTimeout(timer.current);
    timer.current = 0;
    if (draft) onChange(draft, true);
    setDraft(undefined);
  };
  const press = (event: PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const time = timeAt(event), place = event.clientX - event.currentTarget.getBoundingClientRect().left;
    event.currentTarget.setPointerCapture(event.pointerId);
    const grip = event.pointerType === "touch" ? 16 : 8, apart = Math.max((22 - (x(end) - x(start))) / 2, 0);
    const part: Part = Math.abs(place - x(start) + apart) <= grip && place < (x(start) + x(end)) / 2 ? "start" : Math.abs(place - x(end) - apart) <= grip ? "end" : "window";
    let first: Period = [start, end];
    if (part === "window" && (time < start || time > end)) {
      first = moved(first, "window", time - (start + end) / 2);
      follow(first);
    }
    drag.current = { part, offset: time, start: first };
  };
  const move = (event: PointerEvent<HTMLDivElement>) => {
    if (drag.current) follow(moved(drag.current.start, drag.current.part, timeAt(event) - drag.current.offset));
  };
  const type = (part: Part) => (event: KeyboardEvent) => {
    const step = (to - from) / (event.shiftKey ? 20 : 100);
    const by = { ArrowLeft: -step, ArrowRight: step, Home: from - to, End: to - from }[event.key];
    if (by === undefined) return;
    event.preventDefault();
    onChange(moved(period, part, by), true);
  };
  // The grips of a very small window are beside it, so that all three can be held.
  const apart = Math.max((22 - (x(end) - x(start))) / 2, 0);
  const part = (part: Part, name: string, now: number) => ({
    role: "slider", tabIndex: 0, "aria-label": name, "aria-valuemin": from, "aria-valuemax": to, "aria-valuenow": Math.round(now), "aria-valuetext": periodText(start, end), onKeyDown: type(part),
  });

  return (
    <div ref={ref} className="relative cursor-pointer touch-pan-y select-none" style={{ height: HEIGHT }} onPointerDown={press} onPointerMove={move} onPointerUp={finish} onPointerCancel={finish} role="group" aria-label={label}>
      {width > 0 && (
        <>
          <svg width={width} height={HEIGHT} className="block" aria-hidden>
            <rect x={0} y={0} width={width} height={HEIGHT - BOTTOM} rx={6} fill="var(--sunken)" />
            <path d={area} fill="var(--accent)" fillOpacity={0.1} />
            <path d={line} fill="none" stroke="var(--faint)" strokeWidth={1.25} strokeLinejoin="round" />
            {axisTicks(from, to, width / 110).map((time) => (
              <text key={time} x={x(time)} y={HEIGHT - 4} textAnchor={x(time) > width - 30 ? "end" : x(time) < 30 ? "start" : "middle"} className="figures fill-faint text-[12px]">{axisTime(time, to - from)}</text>
            ))}
          </svg>
          <div {...part("window", "The part that the chart shows", start)} className="absolute top-0 cursor-grab rounded-md border-[1.5px] border-accent active:cursor-grabbing" style={{ left: x(start), width: Math.max(x(end) - x(start), 8), height: HEIGHT - BOTTOM, background: "color-mix(in oklab, var(--accent) 16%, transparent)" }} />
          {([["start", "Where it begins", start], ["end", "Where it ends", end]] as const).map(([name, text, time]) => (
            <div key={name} {...part(name, text, time)} className="absolute top-0 grid w-6 -translate-x-1/2 cursor-ew-resize place-items-center" style={{ left: name === "start" ? x(start) - apart : x(end) + apart, height: HEIGHT - BOTTOM }}>
              <span className="h-4 w-1.5 rounded-full bg-accent shadow-[0_0_0_2px_var(--surface)]" />
            </div>
          ))}
          {draft && <span className="figures pointer-events-none absolute -top-8 z-10 rounded-md border border-line bg-surface px-2 py-0.5 text-[13px] font-semibold whitespace-nowrap shadow-float" style={x(start) > width / 2 ? { right: width - x(end) } : { left: x(start) }}>{periodText(start, end)}</span>}
        </>
      )}
    </div>
  );
}
