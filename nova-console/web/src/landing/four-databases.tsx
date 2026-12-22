import { useState } from "react";
import { bytes } from "../lib/format.ts";
import { LinkButton } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { DATABASES, MEASURED, WRITES, setup } from "../benchmarks/results.ts";

/** A preview of the page /benchmarks: the writes in both promises, and three figures. Both read the same results. */
const whole = new Intl.NumberFormat("en", { maximumFractionDigits: 0 });
const nova = setup("nova.after");
const questdb = setup("questdb.after");
const timescale = setup("timescaledb.after");
const times = (other: { points_per_second: { median: number } }) => `${(nova.points_per_second.median / other.points_per_second.median).toFixed(1)}×`;

const PROMISES = {
  after: {
    label: "Nothing lost",
    title: "Points written per second, nothing lost",
    note: "Every write on disk before it is confirmed. The median of three rounds, 8 clients.",
  },
  before: {
    label: "Up to a second lost",
    title: "Points written per second, up to a second lost",
    note: "Writes reach the disk about once a second. The median of three rounds, 8 clients.",
  },
} as const;
type Shown = keyof typeof PROMISES;

const FIGURES = [
  [`${(nova.points_per_second.median / 1e6).toFixed(2)}M`, "points written per second by Nova with nothing lost, the most of the three that can promise it"],
  [`${times(questdb)} and ${times(timescale)}`, "the writes of QuestDB and of TimescaleDB with that same promise"],
  [bytes(setup("nova.before").peak_memory_bytes.median), "the most memory Nova used for a day of 1,000 series, the least of the four"],
] as const;

export function FourDatabases() {
  const [promise, setPromise] = useState<Shown>("after");
  const bars = [...WRITES[promise]].sort((a, b) => b.points_per_second.median - a.points_per_second.median);
  const most = Math.max(...WRITES.before.map((bar) => bar.points_per_second.median));
  const shown = PROMISES[promise];
  return (
    <section id="four-databases" aria-labelledby="four-databases-title" className="relative border-t border-line bg-ground">
      <div className="mx-auto max-w-[1200px] px-5 py-20 sm:px-8 lg:px-12 lg:py-32">
        <div className="grid items-end gap-x-16 gap-y-5 lg:grid-cols-2">
          <div>
            <p className="mb-4 text-sm font-semibold text-accent">Measured on {MEASURED}</p>
            <h2 id="four-databases-title" className="display text-[clamp(2.6rem,4.6vw,4rem)]">Next to three time-series databases</h2>
          </div>
          <p className="max-w-[50ch] text-[17px] text-muted">
            Nova, VictoriaMetrics, QuestDB and TimescaleDB took the same day of data on the same machine and answered the same questions. Nova writes the most, a little more than VictoriaMetrics when the last second may be lost, and with the promise to lose nothing, which VictoriaMetrics can't make.
          </p>
        </div>

        <div className="mt-14 grid gap-x-16 gap-y-10 lg:mt-20 lg:grid-cols-[minmax(0,7fr)_minmax(0,5fr)]">
          <figure aria-labelledby="four-databases-chart" className="min-w-0 rounded-xl border border-line bg-surface p-5 sm:p-6">
            <div className="flex flex-wrap items-start justify-between gap-3">
              <h3 id="four-databases-chart" className="title text-lg">{shown.title}</h3>
              <div role="group" aria-label="Promise about a power failure" className="flex gap-1 rounded-lg bg-sunken p-1">
                {(Object.keys(PROMISES) as Shown[]).map((key) => (
                  <button
                    key={key}
                    type="button"
                    aria-pressed={promise === key}
                    onClick={() => setPromise(key)}
                    className={`rounded-md px-2.5 py-1 text-[13px] font-semibold ${promise === key ? "bg-surface text-ink" : "text-muted hover:text-ink"}`}
                  >
                    {PROMISES[key].label}
                  </button>
                ))}
              </div>
            </div>
            <p className="mt-1 max-w-[46ch] text-sm text-muted">{shown.note}</p>
            <ol className="mt-6 space-y-4">
              {bars.map((bar) => {
                const isNova = bar.key === "nova";
                return (
                  <li key={bar.key}>
                    <div className="flex items-baseline justify-between gap-3 text-sm">
                      <span className={isNova ? "font-semibold" : "text-muted"}>{DATABASES[bar.key].name}</span>
                      <span className={`figures ${isNova ? "font-semibold" : ""}`}>{whole.format(bar.points_per_second.median)}/s</span>
                    </div>
                    <span className={`mt-1.5 block h-3 rounded-r-[4px] ${isNova ? "bg-accent" : "bg-faint"}`} style={{ width: `${(bar.points_per_second.median / most) * 100}%` }} />
                  </li>
                );
              })}
              {promise === "after" && (
                <li key="victoriametrics">
                  <div className="flex items-baseline justify-between gap-3 text-sm">
                    <span className="text-muted">{DATABASES.victoriametrics.name}</span>
                    <span className="text-muted">No such setting</span>
                  </div>
                  <span className="mt-1.5 block h-3 rounded-r-[4px] border border-dashed border-line" />
                </li>
              )}
            </ol>
          </figure>
          <div className="flex flex-col">
            <dl className="divide-y divide-line border-y border-line">
              {FIGURES.map(([number, what]) => (
                <div key={what} className="flex flex-col py-5">
                  <dt className="order-1 mt-1 max-w-[34ch] text-muted">{what}</dt>
                  <dd className="display-small figures text-[1.75rem]">{number}</dd>
                </div>
              ))}
            </dl>
            <div className="mt-8 flex flex-wrap gap-3">
              <LinkButton to="/benchmarks">See the full results<Icon name="arrow" size={16} /></LinkButton>
            </div>
            <p className="mt-4 text-sm text-muted">Reads, memory, disk, where Nova is behind, and how to repeat it.</p>
          </div>
        </div>
      </div>
    </section>
  );
}
