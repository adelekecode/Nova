import { useId, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from "react";
import type { Point } from "../lib/api.ts";
import { date, moment, tick, value as show } from "../lib/format.ts";
import { useWidth } from "../lib/hooks.ts";
import { niceTicks, timeTicks, type Lines } from "../lib/scale.ts";

export type Line = {
  key: string; name: string; color: string; points: Point[];
  /** The lowest and the highest value in each step, around an average. */
  band?: { low: Point[]; high: Point[] };
  /** The same line during an earlier period, with its times moved to this one. */
  earlier?: Point[];
};

export const MAX_LINES = 8;
const SPACE = { top: 12, bottom: 28, right: 14 };
const UNITS = [[1e12, "T"], [1e9, "B"], [1e6, "M"], [1e5, "K"]] as const;

/** The numbers beside an axis, with just enough digits to tell neighbors apart: 2.28B and 2.3B, or 0.0002 and 0.00025. */
export function axisTexts(ticks: number[]): string[] {
  const largest = Math.max(...ticks.map(Math.abs));
  if (largest >= 1e15 || (largest > 0 && largest < 1e-6)) return ticks.map((tick) => (tick ? tick.toExponential(1) : "0"));
  const unit = UNITS.find(([size]) => largest >= size);
  const size = unit ? (unit[1] === "K" ? 1000 : unit[0]) : 1;
  let digits = 0;
  while (digits < 10 && ticks.some((tick) => Math.abs((tick / size) * 10 ** digits - Math.round((tick / size) * 10 ** digits)) > 1e-6)) digits++;
  const format = new Intl.NumberFormat("en", { maximumFractionDigits: digits, minimumFractionDigits: digits });
  return ticks.map((tick) => (tick ? format.format(tick / size) + (unit?.[1] ?? "") : "0"));
}

const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit" });
/** The time on an axis. Midnight is the day that begins, if a chart is long enough for that to matter. */
export const axisTime = (time: number, length: number) =>
  length > 6 * 3_600_000 && length <= 36 * 3_600_000 && clock.format(time) === clock.format(new Date(time).setHours(0, 0, 0, 0)) ? date(time) : tick(time, length);

/** Where the times on an axis go. Those that only name a day are at its beginning, so that no day is named twice. */
export function axisTicks(from: number, to: number, wanted: number): number[] {
  const ticks = timeTicks(from, to, wanted);
  const days = to - from > 36 * 3_600_000 ? ticks.filter((time) => new Date(time).getHours() === 0) : ticks;
  return days.length ? days : ticks;
}

/** Two ends of a period, without repeating the day. */
export function periodText(from: number, to: number): string {
  return new Intl.DateTimeFormat(undefined, {
    ...(new Date(from).toDateString() !== new Date().toDateString() || new Date(to).toDateString() !== new Date().toDateString() ? { day: "numeric", month: "short" } : {}),
    hour: "2-digit", minute: "2-digit", ...(to - from < 10 * 60_000 ? { second: "2-digit" } : {}),
  }).formatRange(from, to);
}

const middleOf = (numbers: number[]) => [...numbers].sort((a, b) => a - b)[numbers.length >> 1] ?? 0;

/**
 * Splits points where a value is missing, or where several are. A line across such a gap would invent data. Programs
 * also change how often they write, so a few equal distances in a row are no gaps, however long they are.
 */
export function splitAtGaps(points: Point[]): { parts: Lines; step: number } {
  const steps = points.slice(1).map((point, index) => point[0] - points[index]![0]);
  const step = middleOf(steps);
  const isSteady = new Array<boolean>(steps.length).fill(false);
  for (let start = 0, end = 1; end <= steps.length; end++) {
    if (end < steps.length && steps[end]! <= steps[start]! * 1.6 && steps[end]! * 1.6 >= steps[start]!) continue;
    if (end - start >= 3) isSteady.fill(true, start, end);
    start = end;
  }
  const parts: Lines = [];
  let wasValue = false;
  points.forEach(([time, value], index) => {
    if (value === null) return void (wasValue = false);
    if (!wasValue || (steps[index - 1]! > step * 2.5 && !isSteady[index - 1])) parts.push([]);
    parts.at(-1)!.push([time, value]);
    wasValue = true;
  });
  return { parts, step };
}

/** The place of what is closest to a time, in a list that is in order. */
function closest<T>(list: readonly T[], time: number, timeOf: (item: T) => number): number {
  let low = 0, high = list.length - 1;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (timeOf(list[middle]!) < time) low = middle + 1;
    else high = middle;
  }
  return low > 0 && time - timeOf(list[low - 1]!) <= timeOf(list[low]!) - time ? low - 1 : low;
}

/** A line as it is drawn: in parts without gaps, and with the lower edge of its area if it stands on others. */
type Layer = { parts: Lines; step: number; floor?: Map<number, number> };

/** Puts lines on top of each other. A line without a value at some time adds nothing there. */
function stack(lines: Line[]): Layer[] {
  const times = [...new Set(lines.flatMap((line) => line.points.map(([time]) => time)))].sort((a, b) => a - b);
  let totals = new Map(times.map((time) => [time, 0]));
  return lines.map((line) => {
    const floor = totals;
    const values = new Map(line.points);
    totals = new Map(times.map((time) => [time, floor.get(time)! + (values.get(time) ?? 0)]));
    return { ...splitAtGaps([...totals]), floor };
  });
}

type Extreme = { time: number; value: number; isHighest: boolean };

/** The highest and the lowest value of some lines, or nothing if they never change. */
function extremesOf(lines: Line[], from: number, to: number): Extreme[] {
  let least: Extreme | undefined, most: Extreme | undefined;
  for (const line of lines) {
    for (const [time, value] of line.band?.low ?? line.points) if (value !== null && time >= from && time <= to && value < (least?.value ?? Infinity)) least = { time, value, isHighest: false };
    for (const [time, value] of line.band?.high ?? line.points) if (value !== null && time >= from && time <= to && value > (most?.value ?? -Infinity)) most = { time, value, isHighest: true };
  }
  return least && most && least.value < most.value ? [most, least] : [];
}

const valueNear = (points: Point[] | undefined, time: number, reach: number) => {
  const point = points?.length ? points[closest(points, time, (point) => point[0])] : undefined;
  return point && point[1] !== null && Math.abs(point[0] - time) <= reach ? point[1] : undefined;
};

type Props = {
  lines: Line[]; from: number; to: number; height?: number; isStale?: boolean; label: string; startsAtZero?: boolean;
  /** The line to look at. The others step back. */
  highlighted?: string;
  /** Lines without names behind the others, for a look at everything there is. */
  others?: Point[][];
  /** Areas on top of each other, for values that can be added up. */
  isStacked?: boolean;
  /** Names the highest and the lowest value. */
  hasMarks?: boolean;
  /** New points keep arriving at the end. */
  isLive?: boolean;
  /** When the dashed lines were, such as "a day earlier". */
  earlierName?: string;
  /** Called with the period that was chosen by dragging, or with Shift and the arrow keys. */
  onZoom?: (from: number, to: number) => void;
};

/** With more lines than this, areas and bands under them would only mix. */
const FEW = 3;
const NONE: Point[][] = [];

/** Lines over time. Pointing anywhere, or the arrow keys, shows every value at that moment. */
export function LineChart({ lines, from, to, height: wanted = 320, isStale, label, startsAtZero, highlighted, others = NONE, isStacked = false, hasMarks, isLive, earlierName, onZoom }: Props) {
  const [ref, width] = useWidth();
  // Times instead of places in a list, so that new points don't move what somebody is reading.
  const [hovered, setHovered] = useState<number | null>(null);
  const [anchor, setAnchor] = useState<number | null>(null);
  const isDragging = useRef(false);
  const scale = useRef<{ key: string; ticks: number[] }>({ key: "", ticks: [] });
  const id = useId();
  const height = width && width < 480 ? Math.min(wanted, hasMarks ? 300 : 260) : wanted;
  // The marks of the highest and lowest values have their numbers above and below them.
  const above = hasMarks ? 24 : SPACE.top, below = SPACE.bottom + (hasMarks ? 14 : 0);
  const hasBand = (line: Line) => !isStacked && Boolean(line.band) && (lines.length <= FEW || line.key === highlighted);

  const { ticks, texts, times, layers, behind, reach } = useMemo(() => {
    const layers: Layer[] = isStacked ? stack(lines) : lines.map((line) => splitAtGaps(line.points));
    const behind = others.map((points) => splitAtGaps(points).parts);
    let least = Infinity, most = -Infinity;
    const cover = (points: readonly (readonly [number, number | null])[] = []) => {
      for (const [time, value] of points) if (value !== null && time <= to && time >= from - (to - from)) (least = Math.min(least, value), most = Math.max(most, value));
    };
    for (const { parts } of layers) parts.forEach(cover);
    behind.forEach((parts) => parts.forEach(cover));
    if (!isStacked) for (const line of lines) {
      cover(line.earlier);
      if (lines.length <= FEW) (cover(line.band?.low), cover(line.band?.high));
    }
    const hasValues = most >= least;
    if (hasValues && (startsAtZero || isStacked)) least = Math.min(0, least);
    // The scale only changes if it has to. Otherwise a live chart would jump with every new extreme.
    const old = scale.current, key = `${label} ${isStacked} ${to - from} ${lines.map((line) => line.key).join()}`;
    const low = old.ticks[0]!, high = old.ticks.at(-1)!;
    const fits = old.key === key && hasValues && least >= low && most <= high && most - least > (high - low) * 0.4;
    const ticks = fits ? old.ticks : hasValues ? niceTicks(least, most, wanted > 360 ? 5 : 4) : [0, 1];
    scale.current = { key, ticks };
    return {
      ticks, texts: axisTexts(ticks), reach: Math.max(middleOf(layers.flatMap(({ step }) => (step ? [step] : []))) * 0.6, 1), layers, behind,
      times: [...new Set(lines.flatMap((line) => line.points.map(([time]) => time)))].filter((time) => time >= from && time <= to).sort((a, b) => a - b),
    };
  }, [lines, others, startsAtZero, isStacked, from, to, label, wanted]);

  const low = ticks[0]!, high = ticks.at(-1)!;
  const left = Math.max(...texts.map((text) => text.length)) * 7.2 + 14;
  const x = (time: number) => left + ((time - from) / (to - from || 1)) * (width - left - SPACE.right);
  const y = (value: number) => above + ((high - value) / (high - low || 1)) * (height - above - below);
  const ground = y(Math.min(Math.max(0, low), high));
  const place = ([time, value]: readonly [number, number]) => `${x(time).toFixed(1)} ${y(value).toFixed(1)}`;
  const pathOf = (part: Lines[number]) => `M${part.map(place).join("L")}`;

  const drawn = useMemo(() => !width ? [] : layers.map(({ parts, floor }, index) => {
    const line = lines[index]!;
    const highs = line.band && !isStacked ? splitAtGaps(line.band.high).parts : [];
    const lows = new Map(line.band?.low);
    return {
      top: Math.min(...parts.flatMap((part) => part.map(([, value]) => y(value)))),
      parts: parts.map((part) => {
        const first = part[0]!, last = part.at(-1)!;
        const under = floor ? part.map(([time]) => place([time, floor.get(time) ?? 0])).reverse().join("L") : `${x(last[0]).toFixed(1)} ${ground}L${x(first[0]).toFixed(1)} ${ground}`;
        return { key: first[0], path: pathOf(part), dot: part.length === 1 ? ([x(first[0]), y(first[1])] as const) : undefined, area: `${pathOf(part)}L${under}Z` };
      }),
      band: highs.filter((part) => part.length > 1).map((part) => `${pathOf(part)}L${part.map(([time, value]) => place([time, lows.get(time) ?? value])).reverse().join("L")}Z`).join(""),
      earlier: line.earlier && !isStacked ? splitAtGaps(line.earlier).parts.filter((part) => part.length > 1).map(pathOf).join("") : "",
    };
  }), [layers, lines, isStacked, width, height, from, to, low, high]);
  const quiet = useMemo(() => (width ? behind.map((parts) => parts.map(pathOf).join("")).join("") : ""), [behind, width, height, from, to, low, high]);

  const timeAt = (event: PointerEvent<SVGSVGElement>) => {
    const box = event.currentTarget.getBoundingClientRect();
    return Math.min(Math.max(from + ((event.clientX - box.left - left) / (width - left - SPACE.right)) * (to - from), from), to);
  };
  const move = (event: PointerEvent<SVGSVGElement>) => {
    const at = timeAt(event);
    setHovered(isDragging.current ? at : times.length ? times[closest(times, at, (time) => time)]! : null);
  };
  const press = (event: PointerEvent<SVGSVGElement>) => {
    move(event);
    if (!onZoom || event.pointerType === "touch" || event.button !== 0) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    isDragging.current = true;
    setAnchor(timeAt(event));
  };
  const leave = () => {
    isDragging.current = false;
    setAnchor(null);
    setHovered(null);
  };
  const zoom = (a: number, b: number) => {
    leave();
    const [from, to] = a < b ? [a, b] : [b, a];
    if (to - from >= 1000) onZoom?.(Math.floor(from), Math.ceil(to));
  };
  const release = (event: PointerEvent<SVGSVGElement>) => {
    if (!isDragging.current || anchor === null) return;
    isDragging.current = false;
    const end = timeAt(event);
    if (Math.abs(x(end) - x(anchor)) > 8) zoom(anchor, end);
    else setAnchor(null);
  };
  const type = (event: KeyboardEvent) => {
    if (event.key === "Escape" && hovered !== null) return (event.stopPropagation(), leave());
    if (event.key === "Enter" && anchor !== null && hovered !== null) return zoom(anchor, hovered);
    const at = hovered === null ? null : closest(times, hovered, (time) => time);
    const next = { ArrowLeft: at === null ? times.length - 1 : at - 1, ArrowRight: at === null ? 0 : at + 1, Home: 0, End: times.length - 1 }[event.key];
    if (next === undefined || !times.length) return;
    event.preventDefault();
    const time = times[Math.min(Math.max(next, 0), times.length - 1)]!;
    if (event.shiftKey && onZoom) setAnchor((anchor) => anchor ?? hovered ?? time);
    else setAnchor(null);
    setHovered(time);
  };

  const time = hovered === null ? undefined : Math.min(Math.max(hovered, from), to);
  const isChoosing = anchor !== null && time !== undefined && Math.abs(x(anchor) - x(time)) > 3;
  const heightAt = (index: number, time: number, value: number) => y(isStacked ? layers[index]!.floor!.get(time)! + value : value);
  const found = time === undefined || isChoosing ? [] : lines
    .flatMap((line, index) => {
      const point = line.points[closest(line.points, time, (point) => point[0])];
      return point && point[1] !== null && Math.abs(point[0] - time) <= reach ? [{ line, time: point[0], value: point[1], y: heightAt(index, point[0], point[1]) }] : [];
    })
    .sort((a, b) => a.y - b.y);
  const total = isStacked && found.length > 1 ? found.reduce((sum, { value }) => sum + value, 0) : undefined;
  const ends = time !== undefined && !isChoosing ? found : lines.flatMap((line, index) => {
    const last = line.points.findLast(([at, value]) => value !== null && at <= to && at >= from);
    return last ? [{ line, time: last[0], value: last[1]!, y: heightAt(index, last[0], last[1]!) }] : [];
  });
  const extremes = useMemo(() => (hasMarks && !isStacked ? extremesOf(highlighted === undefined ? lines.map((line) => (lines.length <= FEW ? line : { ...line, band: undefined })) : lines.filter((line) => line.key === highlighted), from, to) : []), [hasMarks, isStacked, highlighted, lines, from, to]);
  const dim = (line: Line) => (highlighted !== undefined && highlighted !== line.key ? 0.16 : 1);
  const spoken = time === undefined ? "Nothing chosen" : isChoosing ? `${periodText(Math.min(anchor, time), Math.max(anchor, time))}. Press Enter to look closer.` : `${moment(time)}: ${[...found.map(({ line, value }) => `${line.name} ${show(value)}`), ...(total === undefined ? [] : [`together ${show(total)}`])].join(", ") || "no value"}`;
  // One area may be strong enough to see. Several lie on top of each other and have to be lighter.
  const wash = lines.length === 1 ? 0.26 : lines.length <= FEW ? 0.15 : 0;

  return (
    <div className="relative" ref={ref}>
      <svg
        width={width || "100%"} height={height} tabIndex={0} role="slider" aria-label={`${label}. The arrow keys read values${onZoom ? ", and with Shift choose a period" : ""}.`}
        aria-valuemin={0} aria-valuemax={Math.max(times.length - 1, 0)} aria-valuenow={time === undefined ? 0 : closest(times, time, (time) => time)} aria-valuetext={spoken}
        onPointerMove={move} onPointerDown={press} onPointerUp={release} onPointerCancel={leave} onPointerLeave={(event) => event.pointerType !== "touch" && !isDragging.current && anchor === null && setHovered(null)} onBlur={leave} onKeyDown={type}
        className={`block touch-pan-y transition-opacity duration-200 select-none ${onZoom ? "cursor-crosshair" : ""} ${isStale ? "opacity-50 delay-200" : ""}`}
      >
        {width > 0 && (
          <>
            <defs>
              <clipPath id={id}><rect x={left} y={0} width={Math.max(width - left, 0)} height={height - below + 5} /></clipPath>
              {wash > 0 && !isStacked && low >= 0 && drawn.map(({ top }, index) => (
                <linearGradient key={lines[index]!.key} id={`${id}-${index}`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={Number.isFinite(top) ? top : 0} y2={lines.length === 1 ? height - below : Math.min((Number.isFinite(top) ? top : 0) + 110, height - below)}>
                  <stop stopColor={lines[index]!.color} stopOpacity={wash} /><stop offset={1} stopColor={lines[index]!.color} stopOpacity={0} />
                </linearGradient>
              ))}
            </defs>
            {ticks.map((tick, index) => (
              <g key={tick}>
                <line x1={left} x2={width - SPACE.right} y1={y(tick)} y2={y(tick)} stroke={tick === 0 && low < 0 ? "var(--line-strong)" : "var(--line)"} />
                <text x={left - 10} y={y(tick)} dy="0.32em" textAnchor="end" className="figures fill-faint text-[12px]">{texts[index]}</text>
              </g>
            ))}
            {axisTicks(from, to, (width - left) / 110).map((time) => (
              <text key={time} x={x(time)} y={height - 8} textAnchor={x(time) > width - 40 ? "end" : x(time) < left + 24 ? "start" : "middle"} className="figures fill-faint text-[12px]">{axisTime(time, to - from)}</text>
            ))}
            {isChoosing && <rect x={Math.min(x(anchor), x(time))} width={Math.abs(x(anchor) - x(time))} y={above} height={height - above - below} fill="var(--accent)" fillOpacity={0.14} />}
            {isChoosing && [anchor, time].map((edge, index) => <line key={index} x1={x(edge)} x2={x(edge)} y1={above} y2={height - below} stroke="var(--accent)" />)}
            {time !== undefined && !isChoosing && <line x1={x(time)} x2={x(time)} y1={above} y2={height - below} stroke="var(--line-strong)" />}
            <g clipPath={`url(#${id})`}>
              {quiet && <path d={quiet} fill="none" stroke="var(--line-strong)" strokeWidth={1} opacity={highlighted === undefined ? 0.7 : 0.35} />}
              {isStacked && drawn.map(({ parts }, index) => <path key={lines[index]!.key} d={parts.map(({ area }) => area).join("")} fill={lines[index]!.color} fillOpacity={0.34} opacity={dim(lines[index]!)} className="transition-opacity duration-150" />)}
              {drawn.map(({ parts, band, earlier }, index) => {
                const line = lines[index]!;
                return (
                  <g key={line.key} fill="none" stroke={line.color} strokeWidth={2} strokeLinejoin="round" strokeLinecap="round" opacity={dim(line)} className="transition-opacity duration-150">
                    {hasBand(line) && <path d={band} fill={line.color} fillOpacity={0.24} stroke="none" />}
                    {earlier && <path d={earlier} strokeWidth={1.5} strokeDasharray="1 5" opacity={0.75} />}
                    {parts.map(({ key, path, dot, area }) => dot ? <circle key={key} cx={dot[0]} cy={dot[1]} r={3} fill={line.color} stroke="none" /> : (
                      <g key={key}>
                        {isStacked ? <path d={path} stroke="var(--surface)" strokeWidth={6} /> : wash > 0 && <path d={area} fill={low >= 0 ? `url(#${id}-${index})` : line.color} fillOpacity={low >= 0 ? 1 : wash / 2} stroke="none" />}
                        <path d={path} />
                      </g>
                    ))}
                  </g>
                );
              })}
            </g>
            {time === undefined && extremes.map(({ time, value, isHighest }) => (
              <g key={String(isHighest)}>
                <circle cx={x(time)} cy={y(value)} r={3.5} fill="var(--surface)" stroke="var(--ink)" strokeWidth={1.5} />
                <text x={x(time)} y={y(value) + (isHighest ? -10 : 19)} textAnchor={x(time) > width - 60 ? "end" : x(time) < left + 40 ? "start" : "middle"} stroke="var(--surface)" strokeWidth={4} paintOrder="stroke" className="fill-ink text-[12px] font-semibold">{show(value)}</text>
              </g>
            ))}
            {ends.map(({ line, time: at, value, y }) => (
              <g key={line.key} opacity={dim(line)}>
                {isLive && time === undefined && value !== null && <circle cx={x(at)} cy={y} r={8} fill={line.color} opacity={0.28} className="breathing" />}
                <circle cx={x(at)} cy={y} r={4} fill={line.color} stroke="var(--surface)" strokeWidth={2} />
              </g>
            ))}
          </>
        )}
      </svg>
      {time !== undefined && (isChoosing || found.length > 0) && (
        <div className="pointer-events-none absolute top-2 z-10 max-w-[min(24rem,85%)] rounded-lg border border-line bg-surface px-3 py-2 text-[13px] shadow-float" style={x(time) > width / 2 ? { right: width - x(time) + 12 } : { left: x(time) + 12 }}>
          {isChoosing ? <span className="figures font-semibold whitespace-nowrap">{periodText(Math.min(anchor, time), Math.max(anchor, time))}</span> : (
            <>
              <div className="figures mb-1 whitespace-nowrap text-muted">{moment(found[0]!.time)}</div>
              {found.map(({ line, value }) => {
                const before = isStacked ? undefined : valueNear(line.earlier, time, reach);
                const [lowest, highest] = hasBand(line) ? [valueNear(line.band!.low, time, reach), valueNear(line.band!.high, time, reach)] : [];
                return (
                  <div key={line.key} className="flex items-center gap-2" style={{ opacity: highlighted === undefined || highlighted === line.key ? 1 : 0.5 }}>
                    <span className={`w-3.5 shrink-0 rounded-full ${isStacked ? "h-2" : "h-0.5"}`} style={{ background: line.color }} />
                    <span className="figures font-semibold">{show(value)}</span>
                    <span className="min-w-0 truncate text-muted">{line.name}</span>
                    {lowest !== undefined && highest !== undefined && lowest < highest && <span className="figures ml-auto pl-3 whitespace-nowrap text-faint">{show(lowest)} to {show(highest)}</span>}
                    {before !== undefined && <span className={`figures pl-3 whitespace-nowrap text-faint ${lowest === undefined ? "ml-auto" : ""}`}>{show(before)} {earlierName ?? "earlier"}</span>}
                  </div>
                );
              })}
              {total !== undefined && <div className="mt-1 flex items-center gap-2 border-t border-line pt-1"><span className="w-3.5" /><span className="figures font-semibold">{show(total)}</span><span className="text-muted">together</span></div>}
            </>
          )}
        </div>
      )}
    </div>
  );
}

type LegendProps = {
  /** Every line that can be shown, also those that are hidden at the moment. */
  lines: Line[];
  isShown: (key: string) => boolean;
  /** `isAdding` if Shift or the command key was pressed. */
  onToggle: (key: string, isAdding: boolean) => void;
  onPoint: (key: string | undefined) => void;
};

/** The names of the lines with their latest values. */
export function Legend({ lines, isShown, onToggle, onPoint }: LegendProps) {
  if (lines.length < 2) return null;
  return (
    // On a phone many names are a row to swipe, or they would push the chart away.
    <ul className={`-ml-2 flex flex-wrap gap-x-1.5 gap-y-0.5 text-[13px] ${lines.length > 4 ? "max-sm:flex-nowrap max-sm:overflow-x-auto max-sm:[scrollbar-width:none]" : ""}`}>
      {lines.map((line) => {
        const last = line.points.findLast(([, value]) => value !== null)?.[1];
        return (
          <li key={line.key} className={`max-w-full min-w-0 ${lines.length > 4 ? "max-sm:shrink-0" : ""}`}>
            <button type="button" aria-pressed={isShown(line.key)} onClick={(event) => onToggle(line.key, event.shiftKey || event.metaKey || event.ctrlKey)} onPointerEnter={() => onPoint(line.key)} onPointerLeave={() => onPoint(undefined)} onFocus={() => onPoint(line.key)} onBlur={() => onPoint(undefined)} className={`flex h-7 max-w-full items-center gap-2 rounded-md px-2 transition-colors hover:bg-sunken ${isShown(line.key) ? "" : "text-faint"}`}>
              <span className="h-0.5 w-4 shrink-0 rounded-full" style={{ background: isShown(line.key) ? line.color : "var(--line-strong)" }} />
              <span className="truncate">{line.name}</span>
              <span className="figures text-muted">{show(last)}</span>
            </button>
          </li>
        );
      })}
    </ul>
  );
}

type SparkProps = {
  points: Point[]; from: number; to: number; height?: number; at?: number;
  color?: string;
  /** Thinner, for a place among text. */
  isSmall?: boolean;
};

/** The course of one value without any labels, beside text that has them. `at` marks a moment. */
export function Spark({ points, from, to, height = 44, at, color = "var(--series-1)", isSmall }: SparkProps) {
  const [ref, width] = useWidth();
  const { parts } = splitAtGaps(points);
  const values = parts.flat().map(([, value]) => value);
  const low = Math.min(...values), high = Math.max(...values);
  const x = (time: number) => 4 + ((time - from) / (to - from || 1)) * (width - 8);
  const y = (value: number) => (high === low ? height / 2 : 4 + ((high - value) / (high - low)) * (height - 8));
  const marked = at === undefined ? parts.at(-1)?.at(-1) : parts.flat().find(([time]) => time === at);
  return (
    <svg ref={ref} height={height} className="block w-full overflow-visible" aria-hidden>
      {width > 0 && (
        <>
          {at !== undefined && <line x1={x(at)} x2={x(at)} y1={0} y2={height} stroke="var(--line-strong)" />}
          {parts.map((part) => part.length === 1
            ? <circle key={part[0]![0]} cx={x(part[0]![0])} cy={y(part[0]![1])} r={2} fill={color} />
            : <path key={part[0]![0]} d={`M${part.map(([time, value]) => `${x(time).toFixed(1)} ${y(value).toFixed(1)}`).join("L")}`} fill="none" stroke={color} strokeWidth={isSmall ? 1.5 : 2} strokeLinejoin="round" strokeLinecap="round" />)}
          {marked && <circle cx={x(marked[0])} cy={y(marked[1])} r={isSmall ? 2.5 : 4} fill={color} stroke="var(--surface)" strokeWidth={isSmall ? 0 : 2} />}
        </>
      )}
    </svg>
  );
}
