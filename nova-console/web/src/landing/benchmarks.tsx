import { Link } from "react-router";
import { count } from "../lib/format.ts";
import { Icon } from "../ui/icons.tsx";
import { LinkButton } from "../ui/basics.tsx";

/**
 * Measured by the project itself on 13 December 2026, for versions of Nova from that day. How is in
 * benchmarks/results/2026-12-13-durability-modes and docs/rfcs/0005-serving-queries.md. After a new measurement, change
 * these together with docs/pages/benchmarks.md and the repository's README.md.
 */
const WRITES = [[1, 204, 218], [16, 216, 2_016], [64, 219, 7_846]] as const;
const MOST = 7_846;

const OTHERS = [
  ["0.06 ms", "to find the newest value of a series, among 8 million readings"],
  ["244 ms", "to turn all 8 million readings into hourly averages for each region"],
  ["270,000", "readings stored per second, 37 in each write, if every one is on disk before the answer"],
] as const;

/** Writes per second with a different number of programs, next to a database that saves every write by itself. */
export function WritesChart() {
  return (
    <div>
      <div className="flex flex-wrap gap-x-6 gap-y-1.5 text-sm text-muted">
        <span className="flex items-center gap-2"><i aria-hidden className="size-2.5 rounded-[3px] bg-accent" />Nova</span>
        <span className="flex items-center gap-2"><i aria-hidden className="size-2.5 rounded-[3px] bg-faint" />Nova, if it saved every write by itself</span>
      </div>
      <dl className="mt-7 space-y-7">
        {WRITES.map(([programs, alone, together]) => (
          <div key={programs}>
            <dt className="text-sm font-semibold">{programs === 1 ? "1 program writes" : `${programs} programs write at once`}</dt>
            <Bar value={together} color="bg-accent" name="Nova" isMain />
            <Bar value={alone} color="bg-faint" name="Every write by itself" />
          </div>
        ))}
      </dl>
    </div>
  );
}

const Bar = ({ value, color, name, isMain }: { value: number; color: string; name: string; isMain?: boolean }) => (
  <dd className="mt-2 flex items-center gap-3">
    <span className="sr-only">{name}: </span>
    {/* The longest bar leaves room for its number. */}
    <span aria-hidden className={`${isMain ? "h-6" : "h-2.5"} min-w-[3px] shrink-0 rounded-r-[4px] ${color}`} style={{ width: `calc((100% - 5.5rem) * ${value / MOST})` }} />
    <span className={`figures leading-none ${isMain ? "title text-lg" : "text-sm text-muted"}`}>{count(value)}<span className="sr-only"> writes per second</span></span>
  </dd>
);

export function Benchmarks() {
  return (
    <section id="benchmarks" className="relative bg-ground">
      <div className="mx-auto max-w-[1200px] px-5 py-20 sm:px-8 lg:px-12 lg:py-32">
        <div className="grid gap-x-20 gap-y-16 lg:grid-cols-2">
          <div>
            <h2 className="display text-[clamp(2.6rem,4.6vw,4rem)]">Fast, and safe from a crash</h2>
            <p className="mt-5 max-w-[46ch] text-[17px] text-muted">
              When Nova says that a reading is stored, it survives a crash or a restart. Readings reach the disk about once a second, so only if the whole machine fails at once, as when its power goes, can the last second be lost.
            </p>
            <p className="mt-12 lg:mt-16">
              <span className="display figures block text-[clamp(3.3rem,7vw,5.8rem)] text-accent">3.3 million</span>
              <span className="mt-4 block max-w-[38ch] text-[17px]">readings stored per second on a laptop, when 64 programs there send 37 at a time.</span>
            </p>
          </div>
          <div className="self-end">
            <h3 className="title text-lg">Writes per second, each on disk before the answer</h3>
            <p className="mt-1.5 mb-5 max-w-[52ch] text-sm text-muted">If you run Nova yourself, you can choose that not even a power failure takes a reading. Writes that arrive together then share the wait for the disk. Here, each has one reading.</p>
            <WritesChart />
          </div>
        </div>

        <dl className="mt-16 grid divide-y divide-line border-y border-line lg:mt-24 lg:grid-cols-3 lg:divide-x lg:divide-y-0">
          {OTHERS.map(([number, what]) => (
            <div key={number} className="flex flex-col py-7 lg:px-8 lg:first:pl-0 lg:last:pr-0">
              <dt className="order-1 mt-2 max-w-[34ch] text-muted">{what}</dt>
              <dd className="display-small figures text-[2rem]">{number}</dd>
            </div>
          ))}
        </dl>

        <div className="mt-8 flex flex-wrap items-center justify-between gap-x-12 gap-y-6">
          <p className="max-w-[68ch] text-sm text-muted">
            We measured this on an Apple M4 laptop that ran both Nova and the programs. The free databases here are smaller, have <Link to="/docs/limits" className="underline underline-offset-2 hover:text-ink">limits</Link>, and are reached over the internet, so they are slower.
          </p>
          <LinkButton to="/docs/benchmarks" look="quiet">How we measured<Icon name="arrow" size={16} /></LinkButton>
        </div>
      </div>
    </section>
  );
}
