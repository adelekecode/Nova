import { useId, useState, type KeyboardEvent } from "react";
import { axisTexts, axisTicks, axisTime, periodText } from "../../charts/line-chart.tsx";
import type { Limits, Stats } from "../../lib/api.ts";
import { bytes, count, duration } from "../../lib/format.ts";
import { useWidth } from "../../lib/hooks.ts";
import { niceTicks } from "../../lib/scale.ts";
import { curve, DURING, heightOf, paceOf, periodsOf, type Range, type Summary } from "./data.ts";

type Key = "written" | "asked" | "answers" | "storage";
type Shared = { at: number | undefined; onAt: (time: number | undefined) => void };

const sum = (totals: [number, number][]) => totals.reduce((sum, [, total]) => sum + total, 0);
const share = (used: number, limit: number) => (used / limit < 0.01 ? "less than 1%" : `${Math.round((used / limit) * 100)}%`);

/** Four figures. The chosen one is drawn large below, so that the page answers "and before?" without leaving it. */
export function Pulse({ summary, range, stats, limits, ...shared }: { summary: Summary; range: Range; stats: Stats; limits: Limits } & Shared) {
  const [chosen, choose] = useState<Key>("written");
  const questions = sum(summary.asked), slowest = Math.max(...summary.slowest_us.map(([, time]) => time), 0);
  // Both are stored together, but the times only since a later version.
  const isTimed = new Map(summary.answer_us), timed = sum(summary.asked.filter(([time]) => isTimed.has(time)));
  const pace = paceOf(summary);
  const figures: [Key, string, string, string, string][] = [
    ["written", "Points arriving", count(pace), "a minute", `${count(sum(summary.written))} ${DURING[range]}`],
    ["asked", "Questions", count(questions), "", `asked ${DURING[range]}`],
    ["answers", "Time to answer", timed ? duration(Math.round(sum(summary.answer_us) / timed)) : "–", "", timed ? `on average, at most ${duration(slowest)}` : "No questions in this time"],
    ["storage", "Storage", bytes(stats.disk_bytes), "", `${share(stats.disk_bytes, limits.disk_bytes)} of ${bytes(limits.disk_bytes)}`],
  ];
  return (
    <section aria-label="Activity" className="overflow-hidden rounded-xl border border-line bg-surface">
      <div role="tablist" aria-label="Figure to draw" className="grid grid-cols-2 gap-px border-b border-line bg-line lg:grid-cols-4">
        {figures.map(([key, name, figure, unit, note]) => (
          <button key={key} type="button" role="tab" aria-selected={chosen === key} aria-controls="pulse" onClick={() => choose(key)} className={`relative px-5 pt-4 pb-4 text-left transition-colors focus-visible:-outline-offset-2 sm:px-6 ${chosen === key ? "bg-surface" : "bg-ground/60 hover:bg-surface"}`}>
            <span className={`block text-[13px] ${chosen === key ? "font-semibold" : "text-muted"}`}>{name}</span>
            <span className="display-small figures mt-1.5 block text-[clamp(1.5rem,2.3vw,2rem)] whitespace-nowrap">{figure}{unit && <span className="ml-1.5 font-sans text-sm tracking-normal text-muted">{unit}</span>}</span>
            <span className="mt-1 block text-[13px] text-muted">{note}</span>
            {chosen === key && <span className="absolute inset-x-0 -bottom-px h-0.5 bg-linear-to-r from-[#6f7dff] via-[#e0609b] to-[#ffa24d]" />}
          </button>
        ))}
      </div>
      <div id="pulse" role="tabpanel" className="px-2 pt-5 pb-3 sm:px-4">
        {chosen === "written" && <Totals summary={summary} label="Points written" totals={summary.written} show={(total) => `${count(total)} points`} {...shared} />}
        {chosen === "asked" && <Totals summary={summary} label="Questions asked" totals={summary.asked} show={(total) => `${count(total)} ${total === 1 ? "question" : "questions"}`} {...shared} />}
        {chosen === "answers" && <Answers summary={summary} {...shared} />}
        {chosen === "storage" && <Sizes summary={summary} current={stats.disk_bytes} {...shared} />}
      </div>
    </section>
  );
}

const HEIGHT = 250, TOP = 22, BOTTOM = 28, LEFT = 58, RIGHT = 12;
const floor = HEIGHT - BOTTOM;

type FrameProps = Shared & {
  summary: Summary; label: string; high: number; texts: (ticks: number[]) => string[]; isWhole?: boolean;
  /** What a period says when it is pointed at. */
  tell: (period: number) => string | undefined;
  children: (place: { x: (time: number) => number; y: (value: number) => number; band: number; paint: string }) => React.ReactNode;
};

/** Lines, times, and reading by pointing or with the arrow keys, for all large charts of this page. */
function Frame({ summary, label, high, texts, isWhole, tell, at, onAt, children }: FrameProps) {
  const [ref, width] = useWidth();
  const paint = useId();
  const periods = periodsOf(summary), end = summary.from + periods.length * summary.width;
  const ticks = niceTicks(0, high || 1, 3).filter((tick) => !isWhole || Number.isInteger(tick)), top = ticks.at(-1)!;
  const names = texts(ticks);
  const x = (time: number) => LEFT + ((time - summary.from) / (end - summary.from)) * (width - LEFT - RIGHT);
  const y = (value: number) => TOP + (1 - value / top) * (floor - TOP);
  const band = (width - LEFT - RIGHT) / periods.length;
  const active = at === undefined ? -1 : periods.indexOf(at);
  const type = (event: KeyboardEvent) => {
    const next = { ArrowLeft: active < 0 ? periods.length - 1 : active - 1, ArrowRight: active + 1, Home: 0, End: periods.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    onAt(periods[Math.min(Math.max(next, 0), periods.length - 1)]);
  };
  const told = active < 0 ? undefined : (tell(at!) ?? "Nothing");
  return (
    <div className="relative" ref={ref}>
      <svg
        width={width || "100%"} height={HEIGHT} tabIndex={0} role="slider" aria-label={`${label}. The arrow keys read values.`} className="block touch-pan-y"
        aria-valuemin={0} aria-valuemax={periods.length - 1} aria-valuenow={Math.max(active, 0)} aria-valuetext={told ? `${told}, ${periodText(at!, at! + summary.width)}` : "Nothing chosen"}
        onPointerMove={(event) => onAt(periods[Math.floor((event.clientX - event.currentTarget.getBoundingClientRect().left - LEFT) / band)])}
        onPointerLeave={() => onAt(undefined)} onBlur={() => onAt(undefined)} onKeyDown={type}
      >
        {width > 0 && (
          <>
            <defs>
              {/* The colours of the light curve, from quiet to bright. */}
              <linearGradient id={paint} gradientUnits="userSpaceOnUse" x1="0" x2="0" y1={floor} y2={TOP}>
                <stop stopColor="#6f7dff" /><stop offset=".55" stopColor="#d0649f" /><stop offset="1" stopColor="#ffa24d" />
              </linearGradient>
            </defs>
            {ticks.map((tick, index) => (
              <g key={tick}>
                <line x1={LEFT} x2={width - RIGHT} y1={y(tick)} y2={y(tick)} stroke="var(--line)" />
                <text x={LEFT - 10} y={y(tick)} dy="0.32em" textAnchor="end" className="figures fill-faint text-[12px]">{names[index]}</text>
              </g>
            ))}
            {active >= 0 && <rect x={x(at!)} y={TOP} width={band} height={floor - TOP} fill="var(--line)" opacity={0.7} rx={2} />}
            {children({ x, y, band, paint: `url(#${paint})` })}
            {axisTicks(summary.from, end, (width - LEFT) / 120).map((time) => (
              <text key={time} x={x(time)} y={HEIGHT - 8} textAnchor={x(time) > width - 40 ? "end" : "middle"} className="figures fill-faint text-[12px]">{axisTime(time, end - summary.from)}</text>
            ))}
          </>
        )}
      </svg>
      {told && (
        <div className="pointer-events-none absolute top-1 z-10 rounded-md border border-line bg-surface px-3 py-1.5 text-[13px] whitespace-nowrap shadow-float" style={x(at!) > width / 2 ? { right: width - x(at!) + 8 } : { left: x(at!) + band + 8 }}>
          <div className="figures font-semibold">{told}</div>
          <div className="figures text-muted">{periodText(at!, Math.min(at! + summary.width, summary.to))}</div>
        </div>
      )}
    </div>
  );
}

/** A column with a round top. Something is never drawn as if it were nothing. */
function Column({ x, band, top, bottom = floor, ...rest }: { x: number; band: number; top: number; bottom?: number } & React.SVGProps<SVGPathElement>) {
  const width = Math.min(Math.max(band - Math.max(3, band * 0.14), 1), 44), left = x + (band - width) / 2;
  const upper = Math.min(top, bottom - 2), round = Math.min(3.5, width / 2, bottom - upper);
  return <path d={`M${left} ${bottom}V${upper + round}q0 ${-round} ${round} ${-round}h${width - 2 * round}q${round} 0 ${round} ${round}V${bottom}Z`} {...rest} />;
}

function Totals({ summary, label, totals, show, ...shared }: { summary: Summary; label: string; totals: [number, number][]; show: (total: number) => string } & Shared) {
  const found = new Map(totals), high = heightOf(totals.map(([, total]) => total));
  return (
    <Frame summary={summary} label={label} high={high} texts={axisTexts} isWhole tell={(time) => (found.has(time) ? show(found.get(time)!) : undefined)} {...shared}>
      {({ x, y, band, paint }) => totals.map(([time, total]) => {
        const isCut = y(total) < TOP - 1;
        // The last period isn't over.
        const isOpen = time + summary.width > summary.to;
        return (
          <g key={time}>
            <Column x={x(time)} band={band} top={isCut ? TOP - 8 : y(total)} fill={paint} opacity={isOpen ? 0.5 : 1} />
            {isCut && <path d={`M${x(time) - 1} ${TOP + 12}l${band + 2} -5v4l${-band - 2} 5z`} fill="var(--surface)" />}
            {isCut && <text x={Math.min(x(time) + band / 2, x(summary.to) - 14)} y={10} textAnchor="middle" className="figures fill-muted text-[12px]">{count(total)}</text>}
          </g>
        );
      })}
    </Frame>
  );
}

function Answers({ summary, ...shared }: { summary: Summary } & Shared) {
  const asked = new Map(summary.asked), slowest = new Map(summary.slowest_us);
  const averages = summary.answer_us.flatMap(([time, total]): [number, number][] => (asked.get(time) ? [[time, total / asked.get(time)!]] : []));
  const found = new Map(averages);
  if (!averages.length) return <Quiet>Nobody asked this database anything in this time. Once somebody does, the time it took to answer shows here.</Quiet>;
  return (
    <Frame
      summary={summary} label="Time to answer" high={heightOf(summary.slowest_us.map(([, time]) => time))} texts={(ticks) => ticks.map((tick) => (tick ? duration(tick) : "0"))}
      tell={(time) => (found.has(time) ? `${duration(Math.round(found.get(time)!))} on average, at most ${duration(slowest.get(time) ?? 0)}` : undefined)} {...shared}
    >
      {({ x, y, band, paint }) => averages.map(([time, average]) => (
        <g key={time} fill={paint}>
          <Column x={x(time)} band={band} top={Math.max(y(slowest.get(time) ?? average), TOP - 8)} opacity={0.28} />
          <Column x={x(time)} band={band} top={Math.max(y(average), TOP - 8)} />
        </g>
      ))}
    </Frame>
  );
}

function Sizes({ summary, current, ...shared }: { summary: Summary; current: number } & Shared) {
  const last = Math.floor(summary.to / summary.width) * summary.width;
  const points: [number, number][] = [...summary.disk_bytes.filter(([time]) => time < last), [last, current]];
  const found = new Map(points);
  const fade = useId();
  if (points.length < 3) return <Quiet>The size is noted every minute from now on. Its course shows here in a few minutes.</Quiet>;
  return (
    <Frame summary={summary} label="Storage" high={Math.max(...points.map(([, size]) => size))} texts={(ticks) => ticks.map((tick) => (tick ? bytes(tick) : "0"))} tell={(time) => (found.has(time) ? bytes(found.get(time)!) : undefined)} {...shared}>
      {({ x, y, band, paint }) => {
        const line = curve(points.map(([time, size]) => [x(time) + band / 2, y(size)]));
        const [from, to] = [x(points[0]![0]) + band / 2, x(last) + band / 2];
        return (
          <>
            <defs><linearGradient id={fade} x1="0" x2="0" y1="0" y2="1"><stop stopColor="white" stopOpacity={0.34} /><stop offset="1" stopColor="white" stopOpacity={0.02} /></linearGradient><mask id={`${fade}m`}><rect x={LEFT} y={TOP - 8} width="100%" height={floor - TOP + 8} fill={`url(#${fade})`} /></mask></defs>
            <path d={`${line}L${to} ${floor}L${from} ${floor}Z`} fill={paint} mask={`url(#${fade}m)`} />
            <path d={line} fill="none" stroke={paint} strokeWidth={2.5} strokeLinecap="round" />
            <circle cx={to} cy={y(current)} r={4.5} fill="var(--ink)" stroke="var(--surface)" strokeWidth={2} />
          </>
        );
      }}
    </Frame>
  );
}

const Quiet = ({ children }: { children: React.ReactNode }) => (
  <div className="grid place-items-center px-6 text-center text-sm text-muted" style={{ height: HEIGHT }}><p className="max-w-[40ch]">{children}</p></div>
);
