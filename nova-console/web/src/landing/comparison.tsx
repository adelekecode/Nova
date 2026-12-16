import { useState } from "react";
import { OutsideButton } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { REPOSITORY } from "../pages/frame.tsx";

/**
 * Nova next to Redis 8.12.2 with its time series, measured on 16 December 2026 in GitHub Actions run 49687838065
 * (workflow comparison.yml, an ubuntu-24.04 runner, dev at 26c1a07). Both ran in Docker on the same runner, loaded by
 * redis-benchmark with 2 threads, 100,000 random series, and 3 seconds per case after a warm-up of 1 second, in one
 * round. The raw results and how they were taken are in benchmarks/results/2026-12-16-redis-comparison. After a new
 * measurement, change them together.
 */
const RUN = "https://github.com/adelekecode/Nova/actions/runs/49687838065";
const METHOD = `${REPOSITORY}/blob/dev/benchmarks/results/2026-12-16-redis-comparison/README.md`;

/** Clients, writes sent together, then writes per second of Nova and of Redis. */
type Case = readonly [clients: number, together: number, nova: number, redis: number];

const MODES = [
  {
    title: "Up to 1 second may be lost",
    text: "Both write to disk about once a second, so a power failure can take the last second.",
    settings: "Nova --durability fast · Redis appendfsync everysec",
    cases: [
      [1, 1, 29_702, 25_731],
      [50, 1, 169_010, 109_681],
      [500, 1, 144_414, 97_463],
      [1, 16, 260_797, 206_415],
      [50, 16, 442_990, 272_396],
      [500, 16, 401_460, 222_351],
      [1, 100, 397_678, 268_600],
      [50, 100, 518_860, 279_209],
      [500, 100, 379_795, 275_302],
    ],
  },
  {
    title: "Nothing lost",
    text: "Every write is on disk before it is confirmed, so a power failure takes nothing that was confirmed.",
    settings: "Nova --durability group · Redis appendfsync always",
    cases: [
      [1, 1, 2_774, 3_122],
      [50, 1, 66_564, 54_702],
      [500, 1, 126_735, 73_939],
      [1, 16, 38_413, 42_336],
      [50, 16, 333_575, 230_441],
      [500, 16, 358_942, 222_507],
      [1, 100, 105_535, 134_238],
      [50, 100, 467_686, 263_665],
      [500, 100, 379_978, 257_042],
    ],
  },
] satisfies { title: string; text: string; settings: string; cases: Case[] }[];

/** Both charts share one scale, so that their bars can be compared too. */
const MOST = Math.max(...MODES.flatMap((mode) => mode.cases.flatMap(([, , nova, redis]) => [nova, redis])));
const exact = new Intl.NumberFormat("en");
const ratio = (nova: number, redis: number) => `${(nova / redis).toFixed(2)}×`;
const wins = (mode: (typeof MODES)[number]) => mode.cases.filter(([, , nova, redis]) => nova > redis).length;
const describe = (clients: number, together: number) =>
  `${clients === 1 ? "1 client" : `${clients} clients`}, ${together === 1 ? "one write at a time" : `${together} writes sent together`}`;

const FIGURES = [
  ["15 of 18", "cases where Nova stored more writes per second"],
  ["Up to 1.86×", "the writes per second, with 50 clients sending 100 together"],
  ["3.3 µs", "of processor time per write, against 4.8 µs for Redis in that case"],
] as const;

export function Comparison() {
  return (
    <section id="comparison" aria-labelledby="comparison-title" className="relative border-t border-line bg-surface">
      <div className="mx-auto max-w-[1200px] px-5 py-20 sm:px-8 lg:px-12 lg:py-32">
        <div className="grid items-end gap-x-16 gap-y-5 lg:grid-cols-2">
          <div>
            <p className="mb-4 text-sm font-semibold text-accent">Measured on 16 December 2026</p>
            <h2 id="comparison-title" className="display text-[clamp(2.6rem,4.6vw,4rem)]">Writing time series, side by side</h2>
          </div>
          <p className="max-w-[50ch] text-[17px] text-muted">
            Nova and Redis 8.12.2 with its time series, on the same machine and with the same promise about a power failure. In these tests Nova was faster at writing time series in 15 of the 18 cases. With one client in the nothing-lost mode, Redis is a little ahead.
          </p>
        </div>

        <dl className="mt-14 grid divide-y divide-line border-y border-line lg:mt-20 lg:grid-cols-3 lg:divide-x lg:divide-y-0">
          {FIGURES.map(([number, what]) => (
            <div key={number} className="flex flex-col py-7 lg:px-8 lg:first:pl-0 lg:last:pr-0">
              <dt className="order-1 mt-2 max-w-[34ch] text-muted">{what}</dt>
              <dd className="display-small figures text-[2rem]">{number}</dd>
            </div>
          ))}
        </dl>

        <div className="mt-14 flex flex-wrap items-center justify-between gap-x-8 gap-y-3 lg:mt-20">
          <div className="flex flex-wrap gap-x-6 gap-y-1.5 text-sm text-muted">
            <span className="flex items-center gap-2"><i aria-hidden className="size-2.5 rounded-[3px] bg-accent" />Nova</span>
            <span className="flex items-center gap-2"><i aria-hidden className="size-2.5 rounded-[3px] bg-faint" />Redis 8.12.2 with its time series</span>
          </div>
          <p className="text-sm text-muted">Writes per second, longer is better. The number at the end is Nova's divided by Redis's.</p>
        </div>

        <div className="mt-6 grid gap-6 lg:grid-cols-2">
          {MODES.map((mode) => (
            <ModeChart key={mode.title} mode={mode} />
          ))}
        </div>

        <div className="mt-10 grid gap-x-16 gap-y-8 lg:grid-cols-[minmax(0,7fr)_minmax(0,5fr)]">
          <div className="space-y-3 text-sm text-muted">
            <p>
              <b className="font-semibold text-ink">One round on a shared machine.</b> Both ran in Docker on the same GitHub Actions runner (ubuntu-24.04), with Nova from 16 December 2026 (dev at 26c1a07). The load came from redis-benchmark with 2 threads and 100,000 random series, for 3 seconds per case after a warm-up of 1 second. A shared runner varies, so the ratios say more than the absolute numbers. Results from a dedicated server will follow.
            </p>
            <p>
              Only like is compared with like: each mode pairs settings that make the same promise about a power failure. Redis's default setting doesn't write each change to disk, so it isn't compared.
            </p>
          </div>
          <div className="flex flex-wrap content-start gap-3 lg:justify-end">
            <OutsideButton href={METHOD} look="quiet">How we measured<Icon name="arrow" size={16} /></OutsideButton>
            <OutsideButton href={RUN} look="bare">The run on GitHub</OutsideButton>
          </div>
        </div>
      </div>
    </section>
  );
}

function ModeChart({ mode }: { mode: (typeof MODES)[number] }) {
  const [isTable, setTable] = useState(false);
  const titleId = `comparison-${mode.title.replace(/\W+/g, "-").toLowerCase()}`;
  return (
    <figure aria-labelledby={titleId} className="min-w-0 rounded-xl border border-line bg-ground p-5 sm:p-6">
      <div className="flex flex-wrap items-start justify-between gap-x-4 gap-y-2">
        <div className="min-w-0">
          <h3 id={titleId} className="title text-lg">{mode.title}</h3>
          <p className="mt-1 max-w-[46ch] text-sm text-muted">{mode.text}</p>
        </div>
        <span className="rounded-full bg-sunken px-2.5 py-1 text-[12px] font-semibold whitespace-nowrap">
          Nova ahead in <span className="figures">{wins(mode)}</span> of <span className="figures">{mode.cases.length}</span>
        </span>
      </div>
      <p className="mt-3 font-mono text-[12px] text-faint">{mode.settings}</p>

      {isTable ? <CaseTable mode={mode} /> : <Bars mode={mode} />}

      <div className="mt-4 flex justify-end border-t border-line pt-3">
        <button type="button" aria-pressed={isTable} onClick={() => setTable(!isTable)} className="flex items-center gap-1.5 rounded-md px-2 py-1 text-[13px] font-semibold text-muted hover:bg-sunken hover:text-ink">
          <Icon name={isTable ? "bars" : "table"} size={15} />
          {isTable ? "Show as a chart" : "Show as a table"}
        </button>
      </div>
    </figure>
  );
}

function Bars({ mode }: { mode: (typeof MODES)[number] }) {
  return (
    <>
      <div className="mt-5 grid grid-cols-[4.75rem_minmax(0,1fr)_3.25rem] items-end gap-x-3 pb-2 text-[11px] font-semibold tracking-wide text-faint uppercase">
        <span>Clients × together</span>
        <span />
        <span className="text-right">Ratio</span>
      </div>
      {/* The table view says the same for screen readers, with every number. */}
      <ol aria-hidden className="space-y-1">
        {mode.cases.map(([clients, together, nova, redis], index) => {
          const isAhead = nova > redis;
          return (
            <li
              key={`${clients}x${together}`}
              className={`group relative grid grid-cols-[4.75rem_minmax(0,1fr)_3.25rem] items-center gap-x-3 rounded-md py-1.5 hover:bg-sunken ${index % 3 === 0 && index ? "mt-2.5" : ""}`}
            >
              <span className="figures pl-1 text-sm whitespace-nowrap">
                {clients}<span className="text-faint"> × </span>{together}
              </span>
              <span className="flex flex-col gap-[2px]">
                <span className="h-3 min-w-[2px] rounded-r-[4px] bg-accent" style={{ width: `${(nova / MOST) * 100}%` }} />
                <span className="h-3 min-w-[2px] rounded-r-[4px] bg-faint" style={{ width: `${(redis / MOST) * 100}%` }} />
              </span>
              <span className={`figures pr-1 text-right text-sm ${isAhead ? "font-semibold" : "text-muted"}`}>{ratio(nova, redis)}</span>
              <span className="pointer-events-none absolute bottom-full left-[5.25rem] z-10 mb-1 hidden w-max max-w-[16rem] rounded-lg border border-line bg-surface px-3 py-2 text-[13px] shadow-float group-hover:block">
                <span className="block font-semibold">{describe(clients, together)}</span>
                <span className="mt-1 flex items-center gap-2"><i className="size-2 rounded-[2px] bg-accent" />Nova <span className="figures ml-auto pl-4">{exact.format(nova)}</span></span>
                <span className="flex items-center gap-2"><i className="size-2 rounded-[2px] bg-faint" />Redis <span className="figures ml-auto pl-4">{exact.format(redis)}</span></span>
                <span className="mt-1 block text-muted">{isAhead ? `Nova ${ratio(nova, redis)} as many` : `Redis ahead, Nova at ${ratio(nova, redis)}`}</span>
              </span>
            </li>
          );
        })}
      </ol>
      <div className="sr-only">
        <CaseTable mode={mode} />
      </div>
    </>
  );
}

function CaseTable({ mode }: { mode: (typeof MODES)[number] }) {
  return (
    <div className="scroll-x mt-5">
      <table className="w-full text-sm">
        <caption className="sr-only">Writes per second, {mode.title.toLowerCase()}</caption>
        <thead>
          <tr className="border-b border-line text-left text-[12px] text-muted">
            <th scope="col" className="py-2 pr-3 font-semibold">Clients × together</th>
            <th scope="col" className="py-2 pr-3 text-right font-semibold">Nova</th>
            <th scope="col" className="py-2 pr-3 text-right font-semibold">Redis</th>
            <th scope="col" className="py-2 text-right font-semibold">Ratio</th>
          </tr>
        </thead>
        <tbody className="figures">
          {mode.cases.map(([clients, together, nova, redis]) => (
            <tr key={`${clients}x${together}`} className="border-b border-line last:border-0">
              <th scope="row" className="py-1.5 pr-3 text-left font-normal">{clients} × {together}</th>
              <td className="py-1.5 pr-3 text-right">{exact.format(nova)}</td>
              <td className="py-1.5 pr-3 text-right">{exact.format(redis)}</td>
              <td className={`py-1.5 text-right ${nova > redis ? "font-semibold" : "text-muted"}`}>{ratio(nova, redis)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
