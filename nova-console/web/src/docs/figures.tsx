import { Fragment, useState, type CSSProperties, type ReactNode } from "react";
import { bytes, count } from "../lib/format.ts";
import { WritesChart } from "../landing/benchmarks.tsx";
import { useWidth } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { Meter, Segments } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";

const HOUR = 3_600_000, MINUTE = 60_000;
type Dot = [time: number, value: number];

const Frame = ({ children, caption }: { children: ReactNode; caption?: ReactNode }) => (
  <figure className="my-8">
    <div className="rounded-lg border border-line bg-ground p-4 sm:p-6">{children}</div>
    {caption && <figcaption className="mt-3 text-sm text-muted">{caption}</figcaption>}
  </figure>
);

const CommandLine = ({ children }: { children: string }) => (
  <pre className="mt-5 border-t border-line pt-4 font-mono text-[13px] leading-[1.65] whitespace-pre-wrap"><code><Command>{children}</Command></code></pre>
);

/** The same noise each time, so that a figure never looks different. */
const noise = (seed: number) => { const x = Math.sin(seed * 127.1) * 43_758.5453; return (x - Math.floor(x)) * 2 - 1; };
const clock = (time: number) => `${String(Math.floor(time / HOUR)).padStart(2, "0")}:${String(Math.floor((time % HOUR) / MINUTE)).padStart(2, "0")}`;

type Plot = { from: number; to: number; low: number; high: number; height?: number; times: number[]; values: number[]; unit?: string; label: string; children: (x: (time: number) => number, y: (value: number) => number) => ReactNode };

/** Axes, and whatever is drawn between them. */
function Plot({ from, to, low, high, height = 220, times, values, unit = "", label, children }: Plot) {
  const [ref, width] = useWidth();
  const left = Math.max(...values.map((value) => `${count(value)}${unit}`.length)) * 7.4 + 12;
  const x = (time: number) => left + ((time - from) / (to - from)) * (width - left - 20);
  const y = (value: number) => 10 + ((high - value) / (high - low)) * (height - 38);
  const step = Math.ceil((times.length * 52) / Math.max(width - left, 1));
  return (
    <svg ref={ref} height={height} className="block w-full" role="img" aria-label={label}>
      {width > 0 && (
        <>
          {values.map((value) => (
            <g key={value}>
              <line x1={left} x2={width - 20} y1={y(value)} y2={y(value)} stroke="var(--line)" />
              <text x={left - 9} y={y(value)} dy="0.32em" textAnchor="end" className="figures fill-faint text-[12px]">{count(value)}{unit}</text>
            </g>
          ))}
          {times.map((time, index) => index % step === 0 && (
            <text key={time} x={x(time)} y={height - 4} textAnchor="middle" className="figures fill-faint text-[12px]">{clock(time)}</text>
          ))}
          {children(x, y)}
        </>
      )}
    </svg>
  );
}

type Scale = (value: number) => number;
const pathOf = (dots: Dot[], x: Scale, y: Scale) => dots.map(([time, value], index) => `${index ? "L" : "M"}${x(time).toFixed(1)} ${y(value).toFixed(1)}`).join("");
const Line = ({ dots, x, y, color, opacity = 1 }: { dots: Dot[]; x: Scale; y: Scale; color: string; opacity?: number }) => (
  <path d={pathOf(dots, x, y)} fill="none" stroke={color} strokeWidth={2} strokeLinejoin="round" strokeLinecap="round" opacity={opacity} className="transition-opacity" />
);

const READINGS: Dot[] = [19.2, 19.6, 20.4, 21.5, 21.9, 22.1].map((value, index) => [9 * HOUR + index * 10 * MINUTE, value]);

/** A page of a notebook, and the same readings in a chart. */
function Notebook() {
  const [at, setAt] = useState(3);
  return (
    <Frame caption="The same six points, as a list and as a chart. Point at a line to find it.">
      <div className="grid items-center gap-x-8 gap-y-6 sm:grid-cols-[11rem_minmax(0,1fr)]">
        <div className="figures font-mono text-[13px]">
          <div className="flex justify-between px-2.5 pb-1.5 font-sans text-faint"><span>Time</span><span>°C</span></div>
          {READINGS.map(([time, value], index) => (
            <button key={time} type="button" aria-pressed={index === at} onClick={() => setAt(index)} onFocus={() => setAt(index)} onPointerEnter={() => setAt(index)} className={`flex w-full justify-between border-t border-line px-2.5 py-1.5 ${index === at ? "bg-accent-soft font-semibold text-accent" : ""}`}>
              <span>{clock(time)}</span><span>{value.toFixed(1)}</span>
            </button>
          ))}
        </div>
        <Plot from={READINGS[0]![0]} to={READINGS.at(-1)![0]} low={19} high={22.5} times={READINGS.map(([time]) => time)} values={[19, 20, 21, 22]} unit="°" label="Six readings from 09:00 to 09:50, which rise from 19.2 to 22.1 degrees">
          {(x, y) => (
            <>
              <Line dots={READINGS} x={x} y={y} color="var(--series-1)" opacity={0.35} />
              {READINGS.map(([time, value], index) => <circle key={time} cx={x(time)} cy={y(value)} r={index === at ? 7 : 4.5} fill="var(--series-1)" stroke="var(--ground)" strokeWidth={2} onPointerEnter={() => setAt(index)} className="transition-[r]" />)}
            </>
          )}
        </Plot>
      </div>
    </Frame>
  );
}

const PARTS = [
  ["temperature", "The metric", "What is measured"],
  [`{room="kitchen",`, "A label", "Which room it is"],
  [`floor="ground"}`, "Another label", "Which floor that room is on"],
] as const;

/** The name of a series, taken apart. */
const Name = () => (
  <Frame>
    <dl className="grid gap-y-5 md:grid-cols-[auto_auto_1fr]">
      {PARTS.map(([code, name, text]) => (
        <div key={name}>
          <dt className="border-b border-line-strong pb-2.5 font-mono text-[15px] whitespace-nowrap md:text-[17px]"><Command>{code}</Command></dt>
          <dd className="pt-2 pr-6 text-sm"><b className="block font-semibold">{name}</b><span className="text-muted">{text}</span></dd>
        </div>
      ))}
    </dl>
  </Frame>
);

/** A day in a room: warmest in the afternoon, with a little that changes all the time. */
const dayOf = (base: number, warmth: number, seed: number, step = 15 * MINUTE): Dot[] =>
  Array.from({ length: (24 * HOUR) / step + 1 }, (_, index) => {
    const time = index * step, hours = time / HOUR;
    return [time, base + warmth * (0.5 - 0.5 * Math.cos(((hours - 3) / 24) * 2 * Math.PI)) + 0.25 * Math.sin(hours * 2.1 + seed) + 0.12 * noise(index + seed * 1000)];
  });
const DAY_TIMES = Array.from({ length: 9 }, (_, index) => index * 3 * HOUR);

const ROOMS = [["kitchen", dayOf(21, 4.5, 1), "var(--series-1)"], ["dining", dayOf(19.5, 2.5, 2), "var(--series-2)"], ["cellar", dayOf(12.3, 0.4, 3), "var(--series-3)"]] as const;

/** Three series of one metric. */
function Rooms() {
  const [chosen, setChosen] = useState<string | null>(null);
  return (
    <Frame caption="One metric, three series. Each has its own name and its own line.">
      <Plot from={0} to={24 * HOUR} low={10} high={27} times={DAY_TIMES} values={[10, 15, 20, 25]} unit="°" label="The temperature of a kitchen, a dining room, and a cellar during a day">
        {(x, y) => ROOMS.map(([room, dots, color]) => <Line key={room} dots={dots} x={x} y={y} color={color} opacity={chosen && chosen !== room ? 0.2 : 1} />)}
      </Plot>
      <ul className="mt-4 flex flex-wrap gap-x-6 gap-y-2">
        {ROOMS.map(([room, , color]) => (
          <li key={room} onPointerEnter={() => setChosen(room)} onPointerLeave={() => setChosen(null)} className="flex items-center gap-2 font-mono text-[13px]">
            <span className="h-0.5 w-4 rounded-full" style={{ background: color }} /><span><Command>{`temperature{room="${room}"}`}</Command></span>
          </li>
        ))}
      </ul>
    </Frame>
  );
}

/** A cold room whose door is opened now and then. */
const COLD: Dot[] = Array.from({ length: 289 }, (_, index) => {
  const time = index * 5 * MINUTE, hours = time / HOUR;
  const door = [6.3, 7.1, 11.4, 12.2, 12.9, 17.6, 18.3, 19.2, 19.8].reduce((sum, at) => sum + (hours >= at ? 3.4 * Math.exp(-(hours - at) * 3.6) : 0), 0);
  return [time, 3.1 + 0.35 * Math.sin(hours * 3.3) + door + 0.18 * noise(index)];
});
const WIDTHS = [["15m", "15 min"], ["1h", "1 hour"], ["3h", "3 hours"], ["6h", "6 hours"]] as const;
const LENGTHS = { "15m": 15 * MINUTE, "1h": HOUR, "3h": 3 * HOUR, "6h": 6 * HOUR };
const FUNCTIONS = [["avg", "Average"], ["max", "Highest"], ["min", "Lowest"]] as const;

/** Steps, computed as Nova does it: from the points in each, and beginning at round times. */
function Steps() {
  const [width, setWidth] = useState<keyof typeof LENGTHS>("1h");
  const [show, setShow] = useState<"avg" | "max" | "min">("avg");
  const length = LENGTHS[width];
  const steps = new Map<number, number[]>();
  for (const [time, value] of COLD.slice(0, -1)) {
    const start = Math.floor(time / length) * length;
    steps.set(start, [...(steps.get(start) ?? []), value]);
  }
  const answer = [...steps].map(([start, values]): Dot => [start, show === "avg" ? values.reduce((a, b) => a + b, 0) / values.length : show === "max" ? Math.max(...values) : Math.min(...values)]);
  return (
    <Frame>
      <div className="mb-5 flex flex-wrap gap-x-6 gap-y-3">
        <Segments label="What to show" options={FUNCTIONS} value={show} onChange={setShow} />
        <Segments label="Length of a step" options={WIDTHS} value={width} onChange={setWidth} />
      </div>
      <Plot from={0} to={24 * HOUR} low={2} high={8} height={260} times={DAY_TIMES} values={[2, 4, 6, 8]} unit="°" label={`${COLD.length - 1} readings of a cold room during a day, and ${answer.length} steps`}>
        {(x, y) => (
          <>
            {COLD.map(([time, value]) => <circle key={time} cx={x(time)} cy={y(value)} r={1.6} fill="var(--faint)" opacity={0.65} />)}
            {answer.map(([time, value]) => <line key={time} x1={x(time) + 1} x2={x(time + length) - 1} y1={y(value)} y2={y(value)} stroke="var(--series-1)" strokeWidth={3} strokeLinecap="butt" />)}
          </>
        )}
      </Plot>
      <p className="figures mt-3 text-sm text-muted"><b className="font-semibold text-ink">{COLD.length - 1} points</b> become <b className="font-semibold text-ink">{answer.length} values</b>.</p>
      <CommandLine>{`QUERY temperature{room="cold"} -24h now ${show.toUpperCase()} EVERY ${width}`}</CommandLine>
    </Frame>
  );
}

const HOUSE = [["kitchen", "ground", dayOf(21.5, 4, 4)], ["hall", "ground", dayOf(18, 2, 5)], ["bedroom", "upper", dayOf(16.5, 3, 6)], ["attic", "upper", dayOf(12, 6, 7)]] as const;
const average = (all: (readonly Dot[])[]): Dot[] => all[0]!.map(([time], index) => [time, all.reduce((sum, dots) => sum + dots[index]![1], 0) / all.length]);
const GROUPS = [["each", "Each room"], ["floor", "Each floor"], ["all", "Together"]] as const;

/** Four series as four lines, two, or one. */
function Combine() {
  const [by, setBy] = useState<"each" | "floor" | "all">("each");
  const lines: [string, Dot[]][] = by === "each" ? HOUSE.map(([room, , dots]) => [room, dots])
    : by === "floor" ? ["ground", "upper"].map((floor) => [floor, average(HOUSE.filter(([, on]) => on === floor).map(([, , dots]) => dots))])
      : [["all rooms", average(HOUSE.map(([, , dots]) => dots))]];
  return (
    <Frame>
      <Segments label="Combine" options={GROUPS} value={by} onChange={setBy} />
      <div className="mt-5">
        <Plot from={0} to={24 * HOUR} low={10} high={27} height={240} times={DAY_TIMES} values={[10, 15, 20, 25]} unit="°" label={`The temperature of ${lines.map(([name]) => name).join(", ")} during a day`}>
          {(x, y) => (
            <>
              {by !== "each" && HOUSE.map(([room, , dots]) => <Line key={room} dots={dots} x={x} y={y} color="var(--line-strong)" opacity={0.7} />)}
              {lines.map(([name, dots], index) => <Line key={name} dots={dots} x={x} y={y} color={`var(--series-${index + 1})`} />)}
            </>
          )}
        </Plot>
      </div>
      <ul className="mt-4 flex min-h-5 flex-wrap gap-x-6 gap-y-1.5 text-[13px]">
        {lines.map(([name], index) => <li key={name} className="flex items-center gap-2"><span className="h-0.5 w-4 rounded-full" style={{ background: `var(--series-${index + 1})` }} />{name}</li>)}
      </ul>
      <CommandLine>{`QUERY temperature -24h now AVG EVERY 15m${{ each: "", floor: " BY floor", all: " COMBINED" }[by]}`}</CommandLine>
    </Frame>
  );
}

const RESTART = 14.5;
/** Requests since a program started, with a point every 10 minutes. It starts again in the afternoon. */
const TOTALS: Dot[] = [];
for (let index = 0, total = 0; index <= 144; index++) {
  const hours = index / 6;
  if (Math.abs(hours - RESTART) < 0.05) total = 0;
  total += 600 * (0.4 + 5 * Math.exp(-(((hours - 9.5) / 2.6) ** 2)) + 7.5 * Math.exp(-(((hours - 19) / 2.2) ** 2)) + 0.25 * noise(index));
  TOTALS.push([index * 10 * MINUTE, total]);
}
const RATES: Dot[] = Array.from({ length: 24 }, (_, hour) => {
  const points = TOTALS.filter(([time]) => time >= hour * HOUR && time < (hour + 1) * HOUR);
  const growth = points.slice(1).reduce((sum, [, value], index) => sum + (value >= points[index]![1] ? value - points[index]![1] : value), 0);
  return [hour * HOUR, growth / ((points.at(-1)![0] - points[0]![0]) / 1000)];
});

/** What a counter holds, and what its rate says about the same day. */
function Counter() {
  const limit = Math.ceil(Math.max(...TOTALS.map(([, value]) => value)) / 20_000) * 20_000;
  return (
    <Frame caption="The same day twice. The total falls when the program starts again, and the rate goes on as if nothing had happened.">
      <div className="text-sm font-semibold">All requests so far</div>
      <div className="mt-2">
        <Plot from={0} to={24 * HOUR} low={0} high={limit} height={170} times={DAY_TIMES} values={[0, limit / 2, limit]} label="A total that grows, falls to zero at 14:30, and grows again">
          {(x, y) => (
            <>
              <line x1={x(RESTART * HOUR)} x2={x(RESTART * HOUR)} y1={y(limit)} y2={y(0)} stroke="var(--line-strong)" strokeDasharray="3 3" />
              <text x={x(RESTART * HOUR) - 7} y={y(0) - 8} textAnchor="end" className="fill-muted text-[12px]">restart</text>
              <Line dots={TOTALS.filter(([time]) => time < RESTART * HOUR - 1)} x={x} y={y} color="var(--series-1)" />
              <Line dots={TOTALS.filter(([time]) => time >= RESTART * HOUR - 1)} x={x} y={y} color="var(--series-1)" />
            </>
          )}
        </Plot>
      </div>
      <div className="mt-6 text-sm font-semibold">Requests per second</div>
      <div className="mt-2">
        <Plot from={0} to={24 * HOUR} low={0} high={9} height={170} times={DAY_TIMES} values={[0, 3, 6, 9]} label="The rate of the same counter: quiet at night, busy in the morning, and busiest in the evening">
          {(x, y) => RATES.map(([time, value]) => <rect key={time} x={x(time) + 1} width={Math.max(x(time + HOUR) - x(time) - 2, 1)} y={y(value)} height={y(0) - y(value)} rx={2} fill="var(--series-1)" />)}
        </Plot>
      </div>
      <CommandLine>QUERY http.requests_total -24h now RATE EVERY 1h</CommandLine>
    </Frame>
  );
}

/** A thin line that is filled up to the handle. The classes for the handle are there twice, because browsers disagree on its name. */
const SLIDER = [
  "h-6 w-full cursor-pointer appearance-none bg-transparent bg-[length:100%_4px] bg-center bg-no-repeat",
  "bg-[linear-gradient(90deg,var(--accent)_var(--at),var(--line-strong)_var(--at))]",
  "[&::-webkit-slider-thumb]:size-4 [&::-webkit-slider-thumb]:appearance-none [&::-webkit-slider-thumb]:rounded-full [&::-webkit-slider-thumb]:bg-accent",
  "[&::-moz-range-thumb]:size-4 [&::-moz-range-thumb]:rounded-full [&::-moz-range-thumb]:border-0 [&::-moz-range-thumb]:bg-accent",
].join(" ");

const Slider = ({ label, value, shown, max, onChange }: { label: string; value: number; shown: string; max: number; onChange: (value: number) => void }) => (
  <label className="grid grid-cols-[minmax(0,1fr)_auto] gap-x-4 gap-y-1 text-sm">
    <span className="text-muted">{label}</span><span className="figures font-semibold">{shown}</span>
    <input type="range" min={0} max={max} step={1} value={value} aria-label={label} aria-valuetext={shown} onChange={(event) => onChange(Number(event.target.value))} className={`col-span-2 ${SLIDER}`}
      style={{ "--at": `calc(8px + (100% - 16px) * ${value / max})` } as CSSProperties} />
  </label>
);

const SIZES = [1, 2, 3, 5, 10, 20, 50, 100, 200, 500, 1000];

/** How labels multiply. */
function Cardinality() {
  const limits = useSession().data?.limits;
  const [hosts, setHosts] = useState(3), [routes, setRoutes] = useState(5), [statuses, setStatuses] = useState(2);
  const [hasId, setHasId] = useState(false);
  const numbers = [SIZES[hosts]!, SIZES[routes]!, SIZES[statuses]!];
  const total = numbers.reduce((a, b) => a * b, 1);
  return (
    <Frame>
      <pre className="font-mono text-[13px] leading-[1.65] whitespace-pre-wrap">
        <code>{['http.requests_total{host="…",', 'route="…",', ...(hasId ? ['status="…",', 'request="…"}'] : ['status="…"}'])].map((part) => <Fragment key={part}><Command>{part}</Command><wbr /></Fragment>)}</code>
      </pre>
      <div className="mt-6 grid gap-x-10 gap-y-7 sm:grid-cols-2">
        <div className="space-y-3">
          <Slider label="Servers" value={hosts} shown={count(numbers[0]!)} max={SIZES.length - 1} onChange={setHosts} />
          <Slider label="Routes" value={routes} shown={count(numbers[1]!)} max={SIZES.length - 1} onChange={setRoutes} />
          <Slider label="Kinds of status" value={statuses} shown={count(numbers[2]!)} max={4} onChange={setStatuses} />
          <label className="flex items-center gap-2.5 pt-1 text-sm"><input type="checkbox" checked={hasId} onChange={(event) => setHasId(event.target.checked)} className="size-4 accent-[var(--accent)]" />Also a label with the ID of each request</label>
        </div>
        <div role="status">
          <div className="figures text-sm text-muted">{numbers.map(count).join(" × ")}{hasId && " × every request"}</div>
          <div className={`display-small mt-2 text-[2.5rem] ${hasId ? "text-danger" : ""}`}>{hasId ? "No limit" : count(total)}</div>
          <div className="mt-1 mb-5 text-sm text-muted">{hasId ? "Each request starts a new series, until the database refuses more." : "series at most"}</div>
          {limits && <Meter label="Series in a database" used={hasId ? limits.series : total} limit={limits.series} show={count} />}
        </div>
      </div>
    </Frame>
  );
}

const SENSORS = [1, 5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 10_000];
const INTERVALS = [["1", "1 s"], ["10", "10 s"], ["60", "1 min"], ["300", "5 min"]] as const;

/** Whether somebody's points fit into a database. */
function Space() {
  const limits = useSession().data?.limits;
  const [sensors, setSensors] = useState(5);
  const [seconds, setSeconds] = useState<(typeof INTERVALS)[number][0]>("10");
  const number = SENSORS[sensors]!, perDay = (number * 86_400) / Number(seconds);
  const days = limits ? limits.retention_ms / 86_400_000 : 30;
  const points = perDay * days;
  return (
    <Frame caption="An estimate. What you need depends on how much your values change.">
      <div className="grid gap-x-10 gap-y-7 sm:grid-cols-2">
        <div className="space-y-4">
          <Slider label="Series" value={sensors} shown={count(number)} max={SENSORS.length - 1} onChange={setSensors} />
          <div><div className="mb-1.5 text-sm text-muted">A point every</div><Segments label="A point every" options={INTERVALS} value={seconds} onChange={setSeconds} /></div>
        </div>
        <div role="status">
          <div className="display-small figures text-[2rem]">{bytes(points * 3)} to {bytes(points * 7)}</div>
          <div className="figures mt-2 mb-5 text-sm text-muted">for {count(points)} points in {days} days</div>
          {limits && <Meter label="Disk, at most" used={points * 7} limit={limits.disk_bytes} show={bytes} />}
        </div>
      </div>
    </Frame>
  );
}

const Writes = () => <Frame caption="Writes per second with one point each, if every one is on disk before it is answered."><WritesChart /></Frame>;

export const FIGURES: Record<string, () => ReactNode> = {
  notebook: Notebook,
  name: Name,
  rooms: Rooms,
  steps: Steps,
  combine: Combine,
  counter: Counter,
  series: Cardinality,
  space: Space,
  writes: Writes,
};
