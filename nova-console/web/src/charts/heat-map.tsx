import { useMemo, useState, type KeyboardEvent, type PointerEvent } from "react";
import type { Point } from "../lib/api.ts";
import { moment, value as show } from "../lib/format.ts";
import { useWidth } from "../lib/hooks.ts";
import { axisTicks, axisTime } from "./line-chart.tsx";

export type Row = { key: string; name: string; points: Point[] };

/** More shades can't be told apart, and each of them is one path, so thousands of cells stay fast. */
const SHADES = 16;
const BOTTOM = 28, RIGHT = 14;
/** One hue. The lowest is close to the surface, but not the same, because that means that there is no value. */
const shade = (level: number) => `color-mix(in oklab, var(--accent) ${Math.round(9 + (91 * level) / (SHADES - 1))}%, var(--surface))`;

type Props = {
  rows: Row[]; from: number; to: number;
  /** The length of time that one cell stands for. */
  step: number;
  height: number; label: string; isStale?: boolean;
  highlighted?: string;
  onPoint: (key: string | undefined) => void;
  onChoose: (key: string) => void;
};

/** Time from left to right, a row for each series, and the darker the more. It shows patterns in many series at once. */
export function HeatMap({ rows, from, to, step, height: wanted, label, isStale, highlighted, onPoint, onChoose }: Props) {
  const [ref, width] = useWidth();
  const [at, setAt] = useState<{ row: number; time: number }>();
  const isNarrow = width < 480;
  const tall = Math.min(Math.max((Math.min(wanted, isNarrow ? 320 : wanted) - BOTTOM) / Math.max(rows.length, 1), 6), 96);
  const height = tall * rows.length + BOTTOM;
  const longest = rows.reduce((longest, row) => Math.max(longest, row.name.length), 0);
  const left = Math.min(longest * 7 + 14, isNarrow ? 96 : 190);
  const x = (time: number) => left + ((Math.min(Math.max(time, from), to) - from) / (to - from || 1)) * (width - left - RIGHT);
  const gap = tall > 14 ? 2 : 1;

  const { low, high, values } = useMemo(() => {
    let low = Infinity, high = -Infinity;
    for (const { points } of rows) for (const [, value] of points) if (value !== null) (low = Math.min(low, value), high = Math.max(high, value));
    return { low, high, values: rows.map(({ points }) => new Map(points)) };
  }, [rows]);

  const paths = useMemo(() => {
    const paths = new Array<string>(SHADES).fill("");
    if (!width) return paths;
    const cell = (step / (to - from || 1)) * (width - left - RIGHT), space = cell > 12 ? 1 : 0;
    rows.forEach(({ points }, row) => {
      for (const [time, value] of points) {
        if (value === null || time + step <= from || time > to) continue;
        const level = high > low ? Math.round(((value - low) / (high - low)) * (SHADES - 1)) : SHADES >> 1;
        const start = x(time), end = Math.max(x(time + step) - space, start + 0.6);
        paths[level] += `M${start.toFixed(1)} ${(row * tall).toFixed(1)}H${end.toFixed(1)}v${(tall - gap).toFixed(1)}H${start.toFixed(1)}Z`;
      }
    });
    return paths;
  }, [rows, width, from, to, step, low, high, tall, left]);

  const choose = (row: number, time: number) => {
    setAt({ row, time });
    if (rows[row]) onPoint(rows[row].key);
  };
  const leave = () => (setAt(undefined), onPoint(undefined));
  const move = (event: PointerEvent<SVGSVGElement>) => {
    const box = event.currentTarget.getBoundingClientRect();
    const row = Math.floor((event.clientY - box.top) / tall);
    if (row < 0 || row >= rows.length) return leave();
    const time = from + ((Math.max(event.clientX - box.left, left) - left) / (width - left - RIGHT)) * (to - from);
    choose(row, Math.floor(Math.min(time, to - 1) / step) * step);
  };
  const type = (event: KeyboardEvent) => {
    if (event.key === "Enter" && at) return onChoose(rows[at.row]!.key);
    const last = Math.floor((to - 1) / step) * step, { row, time } = at ?? { row: 0, time: last };
    const next = { ArrowLeft: [row, time - step], ArrowRight: [row, time + step], ArrowUp: [row - 1, time], ArrowDown: [row + 1, time], Home: [row, Math.ceil(from / step) * step], End: [row, last] }[event.key];
    if (!next) return;
    event.preventDefault();
    if (!at) return choose(row, time);
    choose(Math.min(Math.max(next[0]!, 0), rows.length - 1), Math.min(Math.max(next[1]!, Math.floor(from / step) * step), last));
  };

  const row = at && rows[at.row], value = at && values[at.row]?.get(at.time);
  const each = Math.ceil(13 / tall);
  return (
    <div ref={ref}>
      <div className="relative">
        <svg
          width={width || "100%"} height={height} tabIndex={0} role="slider" aria-label={`${label}, as a heat map. The arrow keys read values, and Enter shows one series alone.`} aria-valuemin={0} aria-valuemax={rows.length - 1} aria-valuenow={at?.row ?? 0}
          aria-valuetext={row ? `${row.name}, ${moment(at.time)}: ${value === undefined ? "no value" : show(value)}` : "Nothing chosen"}
          onPointerMove={move} onPointerDown={move} onPointerLeave={leave} onBlur={leave} onKeyDown={type} onClick={() => row && onChoose(row.key)}
          className={`block cursor-pointer touch-pan-y overflow-visible transition-opacity duration-200 ${isStale ? "opacity-50 delay-200" : ""}`}
        >
          {width > 0 && (
            <>
              {paths.map((path, level) => path && <path key={level} d={path} fill={shade(level)} />)}
              {rows.map(({ key, name }, index) => index % each === 0 && (
                <text key={key} x={left - 10} y={(index + 0.5) * tall - gap / 2} dy="0.33em" textAnchor="end" className={`text-[12px] ${highlighted === key ? "fill-ink font-semibold" : "fill-muted"}`}>{name.length * 7 + 14 > left ? `${name.slice(0, Math.floor(left / 7) - 3)}…` : name}</text>
              ))}
              {axisTicks(from, to, (width - left) / 110).map((time) => (
                <text key={time} x={x(time)} y={height - 8} textAnchor={x(time) > width - 40 ? "end" : x(time) < left + 24 ? "start" : "middle"} className="figures fill-faint text-[12px]">{axisTime(time, to - from)}</text>
              ))}
              {at && row && <rect x={x(at.time) - 1} y={at.row * tall - 1} width={Math.max(x(at.time + step) - x(at.time), 3) + 1} height={tall - gap + 2} fill="none" stroke="var(--ink)" strokeWidth={1.5} rx={1.5} />}
            </>
          )}
        </svg>
        {at && row && (
          <div className="pointer-events-none absolute z-10 rounded-lg border border-line bg-surface px-3 py-2 text-[13px] shadow-float" style={{ ...(x(at.time) > width / 2 ? { right: width - x(at.time) + 10 } : { left: x(at.time + step) + 10 }), top: Math.min(Math.max(at.row * tall - 20, 0), Math.max(height - 90, 0)) }}>
            <div className="figures whitespace-nowrap text-muted">{moment(at.time)}</div>
            <div className="mt-0.5 flex gap-2"><span className="figures font-semibold">{value === undefined ? "No value" : show(value)}</span><span className="max-w-56 truncate text-muted">{row.name}</span></div>
          </div>
        )}
      </div>
      {high >= low && (
        <div className="figures mt-2 flex items-center justify-end gap-2.5 pr-3.5 text-[12px] text-muted">
          {show(low)}<span className="h-2 w-32 rounded-full" style={{ background: `linear-gradient(to right, ${Array.from({ length: 5 }, (_, index) => shade((index * (SHADES - 1)) / 4)).join(", ")})` }} />{show(high)}
        </div>
      )}
    </div>
  );
}
