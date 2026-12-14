import { useMemo, useState, type ReactNode } from "react";
import type { Point, Series } from "../lib/api.ts";
import { count, value as show } from "../lib/format.ts";
import { nameOf } from "./result.tsx";

export type Figures = { key: string; name: string; latest: number; lowest: number; average: number; highest: number; /** A share, such as 0.1 for a tenth more. */ change: number | undefined };

const valuesOf = (points: Point[] | undefined) => (points ?? []).flatMap(([, value]) => (value === null ? [] : [value]));
const meanOf = (values: number[]) => values.reduce((sum, value) => sum + value, 0) / values.length;
const changeOf = (before: number | undefined, now: number) => (before ? (now - before) / Math.abs(before) : undefined);

type Around = Map<string, Point[]>;

/** What each series did. With an earlier period, the change is the one of the average, and otherwise from the first value to the last. */
export function figuresOf(series: Series[], low?: Around, high?: Around, earlier?: Around): Figures[] {
  return series.flatMap((one) => {
    const values = valuesOf(one.points);
    if (!values.length) return [];
    const average = meanOf(values), before = earlier && valuesOf(earlier.get(one.key));
    return [{
      key: one.key, name: nameOf(one), latest: values.at(-1)!, average,
      lowest: [...values, ...valuesOf(low?.get(one.key))].reduce((a, b) => Math.min(a, b)),
      highest: [...values, ...valuesOf(high?.get(one.key))].reduce((a, b) => Math.max(a, b)),
      change: before ? (before.length ? changeOf(meanOf(before), average) : undefined) : changeOf(values[0], values.at(-1)!),
    }];
  });
}

const percent = new Intl.NumberFormat("en", { style: "percent", maximumFractionDigits: 1, signDisplay: "exceptZero" });
const changeText = (change: number | undefined) => (change === undefined ? "–" : Math.abs(change) >= 100 ? `${change > 0 ? "×" : "−×"}${count(Math.round(Math.abs(change)))}` : percent.format(change));

type Column = "name" | "latest" | "lowest" | "average" | "highest" | "change";
type Sorting = { by: Column; isDown: boolean };

type Props = {
  figures: Figures[];
  colorOf: (key: string) => string | undefined;
  /** Those that are shown alone. Empty for all. */
  only: string[];
  pointed: string | undefined;
  onPoint: (key: string | undefined) => void;
  onToggle: (key: string, isAdding: boolean) => void;
  earlierName?: string;
};

/** A row for each series. Pointing at one shows where it is in the chart, and choosing it shows it alone. */
export function FigureTable({ figures, colorOf, only, pointed, onPoint, onToggle, earlierName }: Props) {
  const LIMIT = 200;
  const [{ by, isDown }, setSorting] = useState<Sorting>({ by: "name", isDown: false });
  const sorted = useMemo(() => {
    const order = figures.map((one, index) => [one, index] as const).sort(([a, at], [b, bt]) => (by === "name" ? at - bt : (a[by] ?? -Infinity) - (b[by] ?? -Infinity)));
    return (isDown ? order.reverse() : order).map(([one]) => one);
  }, [figures, by, isDown]);
  const column = (name: Column, text: ReactNode, title?: string) => (
    <th scope="col" aria-sort={by === name ? (isDown ? "descending" : "ascending") : undefined} className={`px-2 py-2 font-normal whitespace-nowrap first:sticky first:left-0 first:z-10 first:bg-surface first:pl-0 last:pr-0 ${name === "name" ? "text-left" : "text-right"}`}>
      <button type="button" title={title} onClick={() => setSorting({ by: name, isDown: by === name ? !isDown : name !== "name" })} className={`rounded-sm transition-colors hover:text-ink ${by === name ? "font-semibold text-ink" : "text-muted"}`}>
        {text}{by === name && <span aria-hidden className="ml-1 text-[11px]">{isDown ? "↓" : "↑"}</span>}
      </button>
    </th>
  );
  return (
    <div className="scroll-x max-h-[21rem] overflow-y-auto" onPointerLeave={() => onPoint(undefined)}>
      <table className="figures w-full text-[13px]">
        <thead className="sticky top-0 z-20 bg-surface shadow-[0_1px_0_var(--line)]">
          <tr>
            {column("name", "Series")}
            {column("latest", "Latest")}
            <th scope="col" className="px-2 py-2 text-left font-normal"><span className="sr-only">Where the latest lies between the lowest and the highest</span></th>
            {column("lowest", "Lowest")}
            {column("average", "Average")}
            {column("highest", "Highest")}
            {column("change", earlierName ? "Than before" : "Change", earlierName ? `How the average differs from the one ${earlierName}` : "From the first value of this period to the latest")}
          </tr>
        </thead>
        <tbody>
          {sorted.slice(0, LIMIT).map((one) => {
            const isOut = only.length > 0 && !only.includes(one.key), color = colorOf(one.key), isPointed = pointed === one.key;
            const share = one.highest > one.lowest ? (one.latest - one.lowest) / (one.highest - one.lowest) : 0.5;
            return (
              <tr key={one.key} onPointerEnter={() => onPoint(one.key)} onClick={(event) => onToggle(one.key, event.shiftKey || event.metaKey || event.ctrlKey)} className={`cursor-pointer border-t border-line first:border-0 ${isPointed ? "bg-sunken" : ""} ${isOut ? "text-faint" : ""}`}>
                <td className={`sticky left-0 max-w-56 min-w-24 py-2 pr-2 ${isPointed ? "bg-sunken" : "bg-surface"}`}>
                  <button type="button" aria-pressed={only.includes(one.key)} onFocus={() => onPoint(one.key)} onBlur={() => onPoint(undefined)} title={one.key} className="flex w-full items-center gap-2.5 text-left">
                    <span className="h-3 w-1 shrink-0 rounded-full" style={{ background: !isOut && color ? color : "var(--line-strong)" }} />
                    <span className="truncate font-medium">{one.name}</span>
                  </button>
                </td>
                <td className="px-2 text-right font-semibold">{show(one.latest)}</td>
                <td className="w-20 px-2">
                  <span aria-hidden className="relative block h-1 w-16 rounded-full bg-line">
                    <span className="absolute top-1/2 size-2 -translate-x-1/2 -translate-y-1/2 rounded-full shadow-[0_0_0_2px_var(--surface)]" style={{ left: `${5 + share * 90}%`, background: !isOut && color ? color : "var(--faint)" }} />
                  </span>
                </td>
                <td className="px-2 text-right text-muted">{show(one.lowest)}</td>
                <td className="px-2 text-right text-muted">{show(one.average)}</td>
                <td className="px-2 text-right text-muted">{show(one.highest)}</td>
                <td className="pl-2 text-right">{changeText(one.change)}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
      {sorted.length > LIMIT && <p className="py-2 text-[13px] text-muted">The first {LIMIT} of {count(sorted.length)} series. Another order brings others to the top.</p>}
    </div>
  );
}
