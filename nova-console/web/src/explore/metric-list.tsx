import { useEffect, useMemo, useRef, useState } from "react";
import { Spark } from "../charts/line-chart.tsx";
import type { Metric, Point } from "../lib/api.ts";
import { plural, value as show } from "../lib/format.ts";
import { Icon } from "../ui/icons.tsx";
import { isCounter } from "./view.ts";

/** A total that only grows says little by itself, so its growth per second is shown, without the minute that isn't over. */
function growthOf({ course, series }: Metric): Point[] {
  return (course ?? []).slice(0, -1).flatMap(([time, now], index, all): Point[] => {
    const before = all[index - 1];
    return before && now !== null && before[1] !== null && now >= before[1] ? [[time, ((now - before[1]) * series * 1000) / (time - before[0])]] : [];
  });
}

type Props = { metrics: Metric[]; hasMore: boolean; current: string; onChoose: (metric: string) => void };

/** Everything that can be shown, with what it did in the last hour. A column beside the chart, or a row to swipe where there is no room. */
export function MetricList({ metrics, hasMore, current, onChoose }: Props) {
  const [text, setText] = useState("");
  const input = useRef<HTMLInputElement>(null), list = useRef<HTMLUListElement>(null);
  const rows = useMemo(() => metrics.map((metric) => ({ ...metric, isTotal: isCounter(metric.name), points: isCounter(metric.name) ? growthOf(metric) : metric.course ?? [] })), [metrics]);
  const words = text.toLowerCase().split(/\s+/).filter(Boolean);
  const found = rows.filter((metric) => words.every((word) => metric.name.toLowerCase().includes(word)));
  const to = Math.max(...rows.map((row) => row.points.at(-1)?.[0] ?? 0)), from = to - 3_600_000;

  // The slash is the usual key for this.
  useEffect(() => {
    const press = (event: KeyboardEvent) => {
      if (event.key !== "/" || event.metaKey || event.ctrlKey || (event.target as HTMLElement).closest("input, textarea, select, dialog")) return;
      event.preventDefault();
      input.current?.focus();
    };
    addEventListener("keydown", press);
    return () => removeEventListener("keydown", press);
  }, []);
  // The chosen one may be outside of the visible part, for example after opening a link.
  const isThere = rows.some((row) => row.name === current);
  useEffect(() => {
    const box = list.current, row = box?.querySelector<HTMLElement>("[aria-current]");
    if (!box || !row) return;
    if (row.offsetLeft < box.scrollLeft || row.offsetLeft + row.offsetWidth > box.scrollLeft + box.clientWidth) box.scrollLeft = row.offsetLeft - 20;
    if (row.offsetTop < box.scrollTop || row.offsetTop + row.offsetHeight > box.scrollTop + box.clientHeight) box.scrollTop = row.offsetTop - 60;
  }, [current, isThere]);

  return (
    <nav aria-label="Metrics" className="min-w-0 @4xl:sticky @4xl:top-5">
      <label className={`relative mb-2 block max-w-sm @4xl:max-w-none ${metrics.length > 8 ? "" : "@max-4xl:hidden"}`}>
        <Icon name="search" size={16} className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint" />
        <input ref={input} value={text} onChange={(event) => setText(event.target.value)} placeholder={`Find in ${plural(metrics.length, "metric")}`} aria-label="Find a metric" aria-keyshortcuts="/" type="search"
          onKeyDown={(event) => {
            if (event.key === "Escape" && text) (event.stopPropagation(), setText(""));
            if (event.key === "Enter" && found[0]) (onChoose(found[0].name), setText(""));
            if (event.key === "ArrowDown") (event.preventDefault(), list.current?.querySelector("button")?.focus());
          }}
          className="h-9 w-full rounded-md border border-line-strong bg-surface pr-3 pl-8.5 text-base outline-offset-0 placeholder:text-faint sm:text-sm" />
      </label>
      <ul ref={list} className="relative flex gap-1.5 overflow-x-auto [scrollbar-width:none] @max-4xl:-mx-5 @max-4xl:px-5 @max-4xl:py-0.5 sm:@max-4xl:-mx-8 sm:@max-4xl:px-8 @4xl:max-h-[46rem] @4xl:flex-col @4xl:gap-0.5 @4xl:overflow-x-hidden @4xl:overflow-y-auto"
        onKeyDown={(event) => {
          const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[event.key];
          if (!step) return;
          event.preventDefault();
          const buttons = [...event.currentTarget.querySelectorAll("button")];
          const next = buttons[buttons.indexOf(document.activeElement as HTMLButtonElement) + step];
          if (next) next.focus();
          else if (step < 0) input.current?.focus();
        }}>
        {found.map(({ name, series, isTotal, points }) => (
          <li key={name} className="shrink-0 @max-4xl:w-44">
            <button type="button" aria-current={name === current || undefined} onClick={() => onChoose(name)} className={`block w-full rounded-lg px-3 py-2 text-left outline-offset-[-2px] transition-colors ${name === current ? "bg-accent-soft" : "hover:bg-sunken @max-4xl:bg-surface"}`}>
              <span className="flex items-baseline justify-between gap-3">
                <span className="truncate font-mono text-[13px]" title={name}>{name}</span>
                <span className="figures text-[13px] font-semibold">{points.length ? show(points.at(-1)![1]) : ""}{isTotal && points.length > 0 && <span className="font-normal text-muted">/s</span>}</span>
              </span>
              <span className="mt-1 flex items-center justify-between gap-3">
                <span className="text-[12px] whitespace-nowrap text-muted">{plural(series, "series", "series")}</span>
                <span className="h-5 w-24">{points.length > 1 && <Spark points={points} from={from} to={to} height={20} color={name === current ? "var(--accent)" : "var(--faint)"} isSmall />}</span>
              </span>
            </button>
          </li>
        ))}
        {!found.length && (
          <li className="px-3 py-2 text-[13px] text-muted">
            {hasMore ? <>Not among the first {metrics.length}. <button type="button" className="font-semibold text-accent underline underline-offset-2" onClick={() => onChoose(text.trim())}>Look for “{text.trim()}”</button></> : "No metric is called that."}
          </li>
        )}
      </ul>
    </nav>
  );
}
