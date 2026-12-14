import { axisTicks, axisTime, periodText } from "../../charts/line-chart.tsx";
import { ago, count } from "../../lib/format.ts";
import { useWidth } from "../../lib/hooks.ts";
import { middleOf, periodsOf, type Summary } from "./data.ts";

const GAP = 2;

/**
 * When each metric reported. A chart of values hides what is missing, and here it is what people see first: a hole in
 * a row is one thing that stopped, and a hole across all rows is the program or the network.
 */
export function Arrivals({ summary, at, onAt }: { summary: Summary; at: number | undefined; onAt: (time: number | undefined) => void }) {
  const [ref, width] = useWidth();
  const { from, to, width: period, metrics } = summary;
  const periods = periodsOf(summary), band = width / periods.length, end = from + periods.length * period;
  const rows = metrics.map(({ name, counts, health }) => {
    const found = new Map(counts), usual = middleOf(counts.map(([, count]) => count));
    // Something that reports every ten minutes isn't missing for nine of them.
    const times = counts.map(([time]) => time), distance = middleOf(times.slice(1).map((time, index) => time - times[index]!)) || period;
    const gaps = new Set<number>();
    for (const [index, time] of [...times, Math.floor(to / period) * period].entries()) {
      const before = times[index - 1];
      if (before !== undefined && time - before > distance * 1.6) for (let missing = before + distance; missing < time; missing += period) gaps.add(missing);
    }
    return { name, found, usual, gaps, last: health?.newest ?? counts.at(-1)?.[0] ?? 0 };
  });
  // A few rows are taller, to be as high as what stands beside them.
  const ROW = Math.min(Math.max(Math.round(225 / metrics.length), 26), 45);
  const columns = "grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-5 sm:grid-cols-[9.5rem_minmax(0,1fr)_5.5rem]";
  return (
    <div className="flex-1 rounded-xl border border-line bg-surface p-5 sm:p-6">
      <ul className="grid gap-1 max-sm:gap-3" onPointerLeave={() => onAt(undefined)}>
        {rows.map(({ name, found, usual, gaps, last }, row) => (
          <li key={name} className={columns}>
            <span className="truncate font-mono text-[13px]" title={name}>{name}</span>
            <svg
              ref={row ? undefined : ref} height={ROW} className="block w-full touch-pan-y max-sm:order-last max-sm:col-span-full" role="img"
              aria-label={`${name}: points in ${found.size} of ${periods.length} periods`}
              onPointerMove={(event) => { const box = event.currentTarget.getBoundingClientRect(); onAt(periods[Math.floor(((event.clientX - box.left) / box.width) * periods.length)]); }}
            >
              {width > 0 && periods.map((time, index) => {
                const points = found.get(time) ?? 0;
                if (!points && !gaps.has(time)) return <rect key={time} x={index * band} y={ROW / 2 - 1} width={Math.max(band - GAP, 1)} height={2} fill="var(--line)" />;
                const strength = Math.min(0.35 + 0.65 * (points / Math.max(usual, 1)), 1);
                return <rect key={time} x={index * band} y={2} width={Math.max(band - GAP, 1)} height={ROW - 4} rx={2} fill={points ? "var(--accent)" : "none"} fillOpacity={strength} stroke={points ? "none" : "var(--danger)"} strokeOpacity={0.7} strokeDasharray="2 2" />;
              })}
              {at !== undefined && width > 0 && <rect x={periods.indexOf(at) * band - 1} y={0.5} width={Math.max(band, 3)} height={ROW - 1} rx={3} fill="none" stroke="var(--ink)" strokeWidth={1.5} />}
            </svg>
            <span className="figures text-right text-[13px] text-muted">{at === undefined ? (last ? ago(last) : "never") : `${count(found.get(at) ?? 0)} ${found.get(at) === 1 ? "point" : "points"}`}</span>
          </li>
        ))}
      </ul>
      <div className={`${columns} mt-2 max-sm:block`}>
        <span className="max-sm:hidden" />
        <div className="figures relative h-5 text-[12px] text-faint">
          {at === undefined ? axisTicks(from, end, width / 110).map((time) => {
            const place = ((time - from) / (end - from)) * 100;
            return place > 4 && place < 96 && <span key={time} className="absolute -translate-x-1/2" style={{ left: `${place}%` }}>{axisTime(time, end - from)}</span>;
          }) : <span className="absolute -translate-x-1/2 whitespace-nowrap text-ink" style={{ left: `${Math.min(Math.max(((at + period / 2 - from) / (end - from)) * 100, 10), 90)}%` }}>{periodText(at, Math.min(at + period, to))}</span>}
        </div>
      </div>
    </div>
  );
}
