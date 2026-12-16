import { PanelEdge, usePanelWidth } from "../ui/panel.tsx";
import { useState, type ReactNode } from "react";
import type { Metric } from "../lib/api.ts";
import { count, plural } from "../lib/format.ts";
import { Icon, type IconName } from "../ui/icons.tsx";

type Props = { metrics: Metric[]; hasMore?: boolean; current?: string; onChoose: (metric: string) => void; first?: { value: string; name: string; icon: IconName }; last?: ReactNode; className?: string };

/** What a database holds, as a list beside the data. */
export function MetricTree({ metrics, hasMore, current, onChoose, first, last, className = "" }: Props) {
  const [text, setText] = useState("");
  const panel = usePanelWidth("nova-metrics-width", 224, 180, 480);
  const words = text.toLowerCase().split(/\s+/).filter(Boolean);
  const found = metrics.filter((metric) => words.every((word) => metric.name.toLowerCase().includes(word)));
  const row = (isCurrent: boolean) => `flex h-8 w-full items-center gap-2 rounded-md px-2.5 text-left text-[13px] transition-colors focus-visible:-outline-offset-2 ${isCurrent ? "bg-accent-soft text-accent" : "hover:bg-sunken"}`;
  return (
    <nav aria-label="Metrics" data-tour="metrics" style={{ width: panel.width }} className={`relative shrink-0 flex-col border-r border-line bg-surface ${className}`}>
      <PanelEdge panel={panel} label="Width of the metrics" isLeft shownFrom="lg:block" />
      <label className="relative block border-b border-line p-2">
        <Icon name="search" size={15} className="pointer-events-none absolute top-1/2 left-4 -translate-y-1/2 text-faint" />
        <input type="search" value={text} onChange={(event) => setText(event.target.value)} aria-label="Find a metric" placeholder={`Find in ${plural(metrics.length, "metric")}`}
          onKeyDown={(event) => { if (event.key === "Enter" && found[0]) (onChoose(found[0].name), setText("")); }}
          className="h-8 w-full rounded-md bg-sunken pr-2 pl-7 text-[13px] outline-offset-0 placeholder:text-faint" />
      </label>
      <ul className="min-h-0 flex-1 overflow-y-auto p-2">
        {first && !words.length && (
          <li className="mb-1.5 border-b border-line pb-1.5"><button type="button" aria-current={current === first.value || undefined} onClick={() => onChoose(first.value)} className={`${row(current === first.value)} font-semibold`}><Icon name={first.icon} size={16} />{first.name}</button></li>
        )}
        {found.map((metric) => (
          <li key={metric.name}>
            <button type="button" aria-current={current === metric.name || undefined} title={`${metric.name}, ${plural(metric.series, "series", "series")}`} onClick={() => onChoose(metric.name)} className={row(current === metric.name)}>
              <span className="min-w-0 flex-1 truncate font-mono">{metric.name}</span>
              <span className="figures text-[12px] text-faint">{count(metric.series)}</span>
            </button>
          </li>
        ))}
        {!found.length && <li className="px-2.5 py-2 text-[13px] text-muted">{metrics.length ? "No metric is called that." : "There are no metrics yet."}</li>}
        {hasMore && <li className="px-2.5 py-2 text-[13px] text-muted">These are the first {metrics.length}.</li>}
      </ul>
      {last && <div className="border-t border-line p-2">{last}</div>}
    </nav>
  );
}
