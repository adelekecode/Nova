import { useState } from "react";
import { useTitle } from "../lib/hooks.ts";
import { bytes } from "../lib/format.ts";
import { LinkButton, OutsideButton } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { Icon } from "../ui/icons.tsx";
import {
  DATABASES, HARNESS, MEASURED, PROMISE, QUERIES, READERS, REPORT, SYNC, WRITES, diskPerPoint, query, setup, type Spread,
} from "../benchmarks/results.ts";
import { REDIS_LOADED, REDIS_MEASURED, REDIS_QUERIES, REDIS_REPORT, REDIS_VERSION, REDIS_WRITES, ratio, wins } from "../benchmarks/redis.ts";
import { PublicFooter, PublicHeader } from "./frame.tsx";

const whole = new Intl.NumberFormat("en", { maximumFractionDigits: 0 });
const tenths = new Intl.NumberFormat("en", { maximumFractionDigits: 1, minimumFractionDigits: 1 });
const ms = (value: number) => (value < 10 ? `${value.toFixed(2)} ms` : value < 100 ? `${value.toFixed(1)} ms` : `${whole.format(value)} ms`);
/** Bold for the better of two numbers given larger-is-better, muted for the other, and plain when they are equal. */
const winner = (one: number, other: number) => (one > other ? "font-semibold" : one < other ? "text-muted" : "");
const times = (value: number) => `${tenths.format(value)}×`;

/** One bar: what it is, the median, and the lowest and highest of the rounds when there were several. */
type Bar = { label: string; detail?: string; spread: Spread; isNova: boolean };

const nova = { before: setup("nova.before"), after: setup("nova.after") };
const questdbAfter = setup("questdb.after");
const timescaleAfter = setup("timescaledb.after");

export function Benchmarks() {
  useTitle("Benchmarks");
  return (
    <div className="flex min-h-svh flex-col">
      <PublicHeader />
      <main className="flex-1">
        <Opening />
        <Writes />
        <Reads />
        <Costs />
        <Promises />
        <Method />
        <AgainstRedis />
      </main>
      <PublicFooter />
    </div>
  );
}

function Opening() {
  const figures = [
    [`${(nova.after.points_per_second.median / 1e6).toFixed(2)}M`, "points written per second by Nova with nothing lost on a power failure, the most of the three that can promise it"],
    [times(nova.after.points_per_second.median / questdbAfter.points_per_second.median), `the writes of QuestDB with the same promise, and ${times(nova.after.points_per_second.median / timescaleAfter.points_per_second.median)} those of TimescaleDB`],
    [bytes(nova.before.peak_memory_bytes.median), "the most memory Nova used while taking a day of 1,000 series, the least of the four"],
  ] as const;
  return (
    <section className="border-b border-line">
      <div className="mx-auto max-w-[1200px] px-5 py-16 sm:px-8 lg:px-12 lg:py-24">
        <p className="mb-4 text-sm font-semibold text-accent">Measured on {MEASURED}</p>
        <h1 className="display text-[clamp(2.6rem,5vw,4.4rem)]">Nova next to three time-series databases</h1>
        <div className="mt-6 grid gap-x-16 gap-y-4 lg:grid-cols-2">
          <p className="max-w-[56ch] text-[17px] text-muted">
            Nova, VictoriaMetrics, QuestDB and TimescaleDB took the same day of data on the same machine, and then answered the same three questions about it. Each was set up twice where it can be: once allowed to lose the last second on a power failure, and once promising to lose nothing it confirmed.
          </p>
          <p className="max-w-[56ch] text-[17px] text-muted">
            Nova writes the most, 4% more than VictoriaMetrics when the last second may be lost, and it can also promise to lose nothing, which VictoriaMetrics can't. It stores the least. On reads, Nova answers the hourly averages of one series the fastest, and from 8 clients every point of an hour and the averages of 100 series too. TimescaleDB with columns answers an hour of one series the fastest from 1 client, and VictoriaMetrics the averages of 100 series from 1 client, by a little.
          </p>
        </div>
        <dl className="mt-12 grid divide-y divide-line border-y border-line lg:grid-cols-3 lg:divide-x lg:divide-y-0">
          {figures.map(([number, what]) => (
            <div key={what} className="flex flex-col py-7 lg:px-8 lg:first:pl-0 lg:last:pr-0">
              <dt className="order-1 mt-2 max-w-[36ch] text-muted">{what}</dt>
              <dd className="display-small figures text-[2rem]">{number}</dd>
            </div>
          ))}
        </dl>
        <nav aria-label="On this page" className="mt-10 flex flex-wrap gap-x-6 gap-y-2 text-sm font-semibold text-muted">
          {[["writes", "Writes"], ["reads", "Reads"], ["costs", "Memory, processor and disk"], ["promises", "What each promise costs"], ["method", "How it was measured"], ["redis", "Nova and Redis"]].map(([id, name]) => (
            <a key={id} href={`#${id}`} className="hover:text-ink">{name}</a>
          ))}
        </nav>
      </div>
    </section>
  );
}

function Section({ id, title, text, children, tinted }: { id: string; title: string; text: string; children: React.ReactNode; tinted?: boolean }) {
  return (
    <section id={id} aria-labelledby={`${id}-title`} className={`scroll-mt-20 border-b border-line ${tinted ? "bg-surface" : ""}`}>
      <div className="mx-auto max-w-[1200px] px-5 py-16 sm:px-8 lg:px-12 lg:py-20">
        <h2 id={`${id}-title`} className="display text-[clamp(2rem,3.6vw,3rem)]">{title}</h2>
        <p className="mt-4 max-w-[64ch] text-[17px] text-muted">{text}</p>
        {children}
      </div>
    </section>
  );
}

function Writes() {
  const before: Bar[] = WRITES.before.map((one) => ({ label: DATABASES[one.key].name, spread: one.points_per_second, isNova: one.key === "nova" }));
  const after: Bar[] = WRITES.after.map((one) => ({ label: DATABASES[one.key].name, spread: one.points_per_second, isNova: one.key === "nova" }));
  const most = Math.max(...[...before, ...after].map((bar) => bar.spread.max));
  return (
    <Section id="writes" title="Writes" tinted text="Points stored per second while 8 clients sent a day of 1,000 series, 1,000 points to a request, as fast as each database took them. The bar is the median of three rounds, and the thin line runs from the slowest round to the fastest.">
      <div className="mt-10 grid gap-6 lg:grid-cols-2">
        <Chart title="A second may be lost" text="Writes reach the disk about once a second, so a power failure can take the last second." bars={before} most={most} format={(value) => `${whole.format(value)}/s`} better="more" />
        <Chart title="Nothing lost" text="Every write is on disk before it is confirmed. VictoriaMetrics has no setting for this, so it isn't in this chart." bars={after} most={most} format={(value) => `${whole.format(value)}/s`} better="more" />
      </div>
      <div className="scroll-x mt-8">
        <table className="w-full min-w-[40rem] text-sm">
          <caption className="sr-only">Write latency per request of 1,000 points, a second may be lost</caption>
          <thead>
            <tr className="border-b border-line text-left text-[12px] text-muted">
              <th className="py-2 font-semibold">Each request of 1,000 points, a second may be lost</th>
              <th className="py-2 text-right font-semibold">Typical (p50)</th>
              <th className="py-2 text-right font-semibold">Slowest 1 in 100 (p99)</th>
            </tr>
          </thead>
          <tbody>
            {WRITES.before.map((one) => (
              <tr key={one.key} className="border-b border-line">
                <td className={`py-2 ${one.key === "nova" ? "font-semibold" : ""}`}>{DATABASES[one.key].name}</td>
                <td className="figures py-2 text-right">{ms(one.request_p50_ms.median)}</td>
                <td className="figures py-2 text-right">{ms(one.request_p99_ms.median)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Section>
  );
}

function Reads() {
  return (
    <Section id="reads" title="Reads" text="After the data had settled, each database answered three questions. One client asked them one after another, which shows how long one answer takes, and then 8 clients asked together, which shows how many answers a second each can give. TimescaleDB is shown twice: as it stores rows by default, and after its chunks were turned into columns.">
      <div className="mt-10 space-y-6">
        {QUERIES.map((one) => (
          <ReadQuery key={one.id} id={one.id} title={one.title} text={one.text} />
        ))}
      </div>
    </Section>
  );
}

function ReadQuery({ id, title, text }: { id: string; title: string; text: string }) {
  const bars: Bar[] = READERS.map((reader) => ({ label: reader.label, spread: query(reader, id, 8).queries_per_second, isNova: reader.key === "nova" }));
  const most = Math.max(...bars.map((bar) => bar.spread.max));
  return (
    <figure aria-labelledby={`read-${id}`} className="grid min-w-0 gap-6 rounded-xl border border-line bg-ground p-5 sm:p-6 lg:grid-cols-2">
      <div className="min-w-0">
        <h3 id={`read-${id}`} className="title text-lg">{title}</h3>
        <p className="mt-1 max-w-[46ch] text-sm text-muted">{text}</p>
        <div className="scroll-x mt-5">
          <table className="w-full text-sm">
            <caption className="sr-only">Time for one answer with one client: {title}</caption>
            <thead>
              <tr className="border-b border-line text-left text-[12px] text-muted">
                <th className="py-2 font-semibold">One client</th>
                <th className="py-2 text-right font-semibold">Typical</th>
                <th className="py-2 text-right font-semibold">Slowest 1 in 100</th>
              </tr>
            </thead>
            <tbody>
              {READERS.map((reader) => {
                const one = query(reader, id, 1);
                return (
                  <tr key={reader.label} className="border-b border-line last:border-0">
                    <td className={`py-2 ${reader.key === "nova" ? "font-semibold" : ""}`}>{reader.label}</td>
                    <td className="figures py-2 text-right">{ms(one.p50_ms.median)}</td>
                    <td className="figures py-2 text-right">{ms(one.p99_ms.median)}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </div>
      <Bars title="Answers per second, 8 clients" bars={bars} most={most} format={(value) => `${whole.format(value)}/s`} better="more" />
    </figure>
  );
}

function Costs() {
  const four = WRITES.before;
  const cpu: Bar[] = four.map((one) => ({ label: DATABASES[one.key].name, spread: one.server_cpu_us_per_point, isNova: one.key === "nova" }));
  const memory: Bar[] = four.map((one) => ({ label: DATABASES[one.key].name, spread: one.peak_memory_bytes, isNova: one.key === "nova" }));
  const once = (median: number): Spread => ({ median, min: median, max: median, runs: 1 });
  const disk: Bar[] = [
    ...four.map((one) => ({ label: DATABASES[one.key].name, spread: once(diskPerPoint(`${one.key}.before`)), isNova: one.key === "nova" })),
    { label: "TimescaleDB, columnstore", spread: once(diskPerPoint("timescaledb.columnstore")), isNova: false },
  ];
  return (
    <Section id="costs" title="Memory, processor and disk" tinted text="What each database used while taking the day of data with a second allowed to be lost. Shorter is better in all three.">
      <div className="mt-10 grid gap-6 lg:grid-cols-3">
        <Chart title="Processor time per point" text="Of the database's own processes, summed over both of its cores." bars={cpu} most={Math.max(...cpu.map((bar) => bar.spread.max))} format={(value) => `${value.toFixed(2)} µs`} better="less" />
        <Chart title="Most memory used" text="The highest proportional memory of its processes, read twice a second." bars={memory} most={Math.max(...memory.map((bar) => bar.spread.max))} format={bytes} better="less" />
        <Chart title="Disk per point" text="The whole data folder a minute after the load, logs included, in one more round of its own. TimescaleDB is also shown after its chunks were turned into columns." bars={disk} most={Math.max(...disk.map((bar) => bar.spread.max))} format={(value) => `${value.toFixed(1)} B`} better="less" />
      </div>
    </Section>
  );
}

function Promises() {
  const rows = [
    ["nova.before", "Nova", "--durability fast"],
    ["nova.after", "Nova", "--durability group"],
    ["victoriametrics.before", "VictoriaMetrics", "-inmemoryDataFlushInterval=1s"],
    ["questdb.before", "QuestDB", "cairo.commit.mode=adaptive"],
    ["questdb.after", "QuestDB", "adaptive, group window 0"],
    ["timescaledb.before", "TimescaleDB", "synchronous_commit off"],
    ["timescaledb.after", "TimescaleDB", "synchronous_commit on, the default"],
  ] as const;
  const syncs = (key: string) => Object.values(PROMISE[key]?.syncs ?? {}).reduce((sum, count) => sum + count, 0);
  return (
    <Section id="promises" title="What each promise costs" text={`Each setup took 1,000 writes of one point, one at a time, while every call that pushes data to the disk was counted. A database that keeps the promise to lose nothing makes about one such call per write. On this machine one call took ${SYNC.median_ms.toFixed(2)} ms, far less than on a laptop, so keeping the promise cost little here. On slower disks it costs more.`}>
      <div className="scroll-x mt-10">
        <table className="w-full min-w-[40rem] text-sm">
          <caption className="sr-only">Calls that push data to the disk during 1,000 single writes</caption>
          <thead>
            <tr className="border-b border-line text-left text-[12px] text-muted">
              <th className="py-2 font-semibold">Database</th>
              <th className="py-2 font-semibold">Setting</th>
              <th className="py-2 text-right font-semibold">Calls to the disk for 1,000 writes</th>
            </tr>
          </thead>
          <tbody>
            {rows.map(([key, name, setting]) => (
              <tr key={key} className="border-b border-line">
                <td className={`py-2 ${name === "Nova" ? "font-semibold" : ""}`}>{name}</td>
                <td className="py-2 font-mono text-[13px] text-muted">{setting}</td>
                <td className="figures py-2 text-right">{whole.format(syncs(key))}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="mt-4 max-w-[64ch] text-sm text-muted">
        QuestDB maps its files into memory and pushes them out in its own way, so it makes many calls even when it may lose data. With a group window of 0 it adds about two more per write.
      </p>
    </Section>
  );
}

function Method() {
  const versions = Object.values(DATABASES).map((one) => `${one.name} ${one.version}`).join(", ");
  return (
    <Section id="method" title="How it was measured" tinted text="Everything needed to check or repeat these numbers is in the repository: the load tool, the script that starts each database, the raw results of every round, and a report of the run.">
      <div className="mt-10 grid gap-x-16 gap-y-10 lg:grid-cols-2">
        <dl className="space-y-5 text-sm">
          {[
            ["Machine", "A shared cloud machine with 4 cores of an Intel Xeon at 2.3 GHz, 15.7 GB of memory, Ubuntu 24.04 and ext4 on a virtual disk. Each database ran on 2 of the cores and the load tool on the other 2."],
            ["Versions", `${versions}. Each ran from its own release build, not in a container.`],
            ["Data", "1,000 series of one metric, each with a host and one of 10 regions, with a point every 10 seconds for one day: 8,640,000 points. The values follow a random walk, so they compress the way real readings do."],
            ["Rounds", "Three rounds per setup, in alternating order, each on a fresh database. The numbers are medians, and the charts show the lowest and the highest. Reads had a warm-up before they were timed."],
            ["Answers checked", "In every round, before timing, the database answered 50 sample questions and each answer was compared with the expected one. Every answer in every round was correct."],
          ].map(([term, text]) => (
            <div key={term}>
              <dt className="font-semibold">{term}</dt>
              <dd className="mt-1 text-muted">{text}</dd>
            </div>
          ))}
        </dl>
        <div className="space-y-5 text-sm">
          <div>
            <h3 className="font-semibold">What these numbers don't show</h3>
            <ul className="mt-2 list-disc space-y-1.5 pl-5 text-muted">
              <li>The machine is shared and small, and the load tool ran on it too. A dedicated server will give other numbers, and the differences between the databases say more than the numbers themselves.</li>
              <li>The data fits in memory. Larger data, more series or longer ranges may change the order.</li>
              <li>Disk space is the whole data folder, logs included. QuestDB and TimescaleDB keep write-ahead logs and space set aside in advance, which a server running for longer trims or reuses, so their data alone takes less.</li>
              <li>Each database ran with its recommended settings for this machine, not tuned further. TimescaleDB was set up with timescaledb-tune.</li>
              <li>InfluxDB isn't included, because its download was blocked from this machine.</li>
            </ul>
          </div>
          <div>
            <h3 className="font-semibold">Repeat it</h3>
            <p className="mt-1 text-muted">With the four databases installed and the load tool built:</p>
            <div className="mt-3"><Command>python3 benchmarks/comparison/http_compare.py run --dbs ~/dbs --results results</Command></div>
          </div>
          <div className="flex flex-wrap gap-3 pt-2">
            <OutsideButton href={REPORT} look="quiet">The full report<Icon name="arrow" size={16} /></OutsideButton>
            <OutsideButton href={HARNESS} look="bare">The load tool and script</OutsideButton>
            <LinkButton to="/docs/benchmarks" look="bare">Nova on its own</LinkButton>
          </div>
        </div>
      </div>
    </Section>
  );
}

/** Writes with TS.ADD and the six queries, Nova and Redis only, from their own run on the same machine. */
function AgainstRedis() {
  const modes = [
    { key: "before", title: "A second may be lost", settings: "Nova --durability fast · Redis appendfsync everysec", cases: REDIS_WRITES.before },
    { key: "after", title: "Nothing lost", settings: "Nova --durability group · Redis appendfsync always", cases: REDIS_WRITES.after },
  ] as const;
  const loaded = [["Nova", REDIS_LOADED.nova], [`Redis ${REDIS_VERSION}`, REDIS_LOADED.redis]] as const;
  const fasterReads = REDIS_QUERIES.filter((one) => one.nova.queries_per_second.median > one.redis.queries_per_second.median).length;
  const best = Math.max(...REDIS_WRITES.before.map((one) => one.nova.points_per_second.median));
  return (
    <Section id="redis" title="Nova and Redis" text={`Nova and Redis ${REDIS_VERSION} with its time series, measured on their own on ${REDIS_MEASURED}: the same machine, the same load and the same promise about a power failure. Both speak the protocol of Redis, so the same tool, redis-benchmark, sent the same commands to both. Nova wrote more in ${wins(REDIS_WRITES.before)} of 9 cases when a second may be lost, at up to ${whole.format(best)} points a second, and in ${wins(REDIS_WRITES.after)} of 9 when nothing may be lost. It answered more queries a second in ${fasterReads} of 6.`}>
      <div className="mt-10 grid gap-6 lg:grid-cols-2">
        {modes.map((mode) => (
          <figure key={mode.key} aria-labelledby={`redis-${mode.key}`} className="min-w-0 rounded-xl border border-line bg-ground p-5 sm:p-6">
            <h3 id={`redis-${mode.key}`} className="title text-lg">Writes, {mode.title.toLowerCase()}</h3>
            <p className="mt-1 font-mono text-[12px] text-muted">{mode.settings}</p>
            <div className="scroll-x mt-5">
              <table className="w-full text-sm">
                <caption className="sr-only">Points written per second with TS.ADD, {mode.title.toLowerCase()}</caption>
                <thead>
                  <tr className="border-b border-line text-left text-[12px] text-muted">
                    <th scope="col" className="py-2 pr-3 font-semibold">Clients × together</th>
                    <th scope="col" className="py-2 pr-3 text-right font-semibold">Nova/s</th>
                    <th scope="col" className="py-2 pr-3 text-right font-semibold">Redis/s</th>
                    <th scope="col" className="py-2 text-right font-semibold">Nova ÷ Redis</th>
                  </tr>
                </thead>
                <tbody>
                  {mode.cases.map((one) => (
                    <tr key={`${one.clients}.${one.batch}`} className="border-b border-line last:border-0">
                      <th scope="row" className="figures py-1.5 pr-3 text-left font-normal whitespace-nowrap">{one.clients} × {one.batch}</th>
                      <td className={`figures py-1.5 pr-3 text-right ${winner(one.nova.points_per_second.median, one.redis.points_per_second.median)}`}>{whole.format(one.nova.points_per_second.median)}</td>
                      <td className={`figures py-1.5 pr-3 text-right ${winner(one.redis.points_per_second.median, one.nova.points_per_second.median)}`}>{whole.format(one.redis.points_per_second.median)}</td>
                      <td className="figures py-1.5 text-right text-muted">{ratio(one).toFixed(2)}×</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </figure>
        ))}
      </div>
      <div className="mt-6 rounded-xl border border-line bg-ground p-5 sm:p-6">
        <h3 className="title text-lg">Reads of a day of 2,000 series</h3>
        <p className="mt-1 max-w-[64ch] text-sm text-muted">Both took the same 8,640,000 points with TS.MADD, and every answer was checked against the data before it was timed. One client shows how long an answer takes, and 50 clients how many answers a second each gives.</p>
        <table className="mt-5 hidden w-full text-sm md:table">
          <caption className="sr-only">Six queries in Nova and in Redis</caption>
          <thead>
            <tr className="border-b border-line text-left text-[12px] text-muted">
              <th className="py-2 font-semibold">Query</th>
              <th className="py-2 text-right font-semibold">Typical, 1 client: Nova</th>
              <th className="py-2 text-right font-semibold">Redis</th>
              <th className="py-2 text-right font-semibold">Answers/s, 50 clients: Nova</th>
              <th className="py-2 text-right font-semibold">Redis</th>
            </tr>
          </thead>
          <tbody>
            {REDIS_QUERIES.map((one) => (
              <tr key={one.name} className="border-b border-line last:border-0">
                <td className="py-2">{one.about}</td>
                <td className={`figures py-2 text-right ${winner(one.redis.p50_ms.median, one.nova.p50_ms.median)}`}>{ms(one.nova.p50_ms.median)}</td>
                <td className={`figures py-2 text-right ${winner(one.nova.p50_ms.median, one.redis.p50_ms.median)}`}>{ms(one.redis.p50_ms.median)}</td>
                <td className={`figures py-2 text-right ${winner(one.nova.queries_per_second.median, one.redis.queries_per_second.median)}`}>{whole.format(one.nova.queries_per_second.median)}</td>
                <td className={`figures py-2 text-right ${winner(one.redis.queries_per_second.median, one.nova.queries_per_second.median)}`}>{whole.format(one.redis.queries_per_second.median)}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <ul className="mt-4 divide-y divide-line text-sm md:hidden">
          {REDIS_QUERIES.map((one) => (
            <li key={one.name} className="py-3">
              <p className="font-semibold">{one.about}</p>
              <dl className="mt-2 grid grid-cols-[minmax(0,1fr)_auto_auto] gap-x-4 gap-y-1">
                <dt className="text-muted">Typical, 1 client</dt>
                <dd className={`figures text-right ${winner(one.redis.p50_ms.median, one.nova.p50_ms.median)}`}>Nova {ms(one.nova.p50_ms.median)}</dd>
                <dd className={`figures text-right ${winner(one.nova.p50_ms.median, one.redis.p50_ms.median)}`}>Redis {ms(one.redis.p50_ms.median)}</dd>
                <dt className="text-muted">Answers/s, 50 clients</dt>
                <dd className={`figures text-right ${winner(one.nova.queries_per_second.median, one.redis.queries_per_second.median)}`}>Nova {whole.format(one.nova.queries_per_second.median)}</dd>
                <dd className={`figures text-right ${winner(one.redis.queries_per_second.median, one.nova.queries_per_second.median)}`}>Redis {whole.format(one.redis.queries_per_second.median)}</dd>
              </dl>
            </li>
          ))}
        </ul>
      </div>
      <dl className="mt-6 grid gap-6 sm:grid-cols-2">
        {loaded.map(([name, one]) => (
          <div key={name} className="rounded-xl border border-line bg-ground p-5 sm:p-6">
            <dt className="title text-lg">{name}, with the day of data</dt>
            <dd className="mt-2 text-sm text-muted">
              <span className="figures">{bytes(one.memory_bytes.median)}</span> of memory and <span className="figures">{bytes(one.disk_bytes.median)}</span> on disk, after loading at <span className="figures">{whole.format(one.points_per_second.median)}</span> points a second.
            </dd>
          </div>
        ))}
      </dl>
      <div className="mt-8 grid gap-x-16 gap-y-5 lg:grid-cols-[minmax(0,7fr)_minmax(0,5fr)]">
        <p className="text-sm text-muted">
          Both ran in Docker on a shared cloud machine of the same kind as above, on 2 of its 4 cores, with redis-benchmark on the same machine, in three rounds. The tables show medians. Writes go to 100,000 random series for 3 seconds per case, and queries run for 10 seconds each. Only settings with the same promise are compared. Redis's default keeps no log, so it isn't.
        </p>
        <div className="flex flex-wrap content-start gap-3 lg:justify-end">
          <OutsideButton href={REDIS_REPORT} look="quiet">The full report<Icon name="arrow" size={16} /></OutsideButton>
        </div>
      </div>
    </Section>
  );
}

function Chart({ title, text, bars, most, format, better }: { title: string; text: string; bars: Bar[]; most: number; format: (value: number) => string; better: "more" | "less" }) {
  return (
    <figure aria-label={title} className="min-w-0 rounded-xl border border-line bg-ground p-5 sm:p-6">
      <h3 className="title text-lg">{title}</h3>
      <p className="mt-1 max-w-[46ch] text-sm text-muted">{text}</p>
      <div className="mt-5"><Bars bars={bars} most={most} format={format} better={better} /></div>
    </figure>
  );
}

/** Bars sorted best first, with a table behind a button for every number. */
function Bars({ title, bars, most, format, better }: { title?: string; bars: Bar[]; most: number; format: (value: number) => string; better: "more" | "less" }) {
  const [isTable, setTable] = useState(false);
  const sorted = [...bars].sort((a, b) => (better === "more" ? b.spread.median - a.spread.median : a.spread.median - b.spread.median));
  const percent = (value: number) => `${Math.max(0.6, (value / most) * 100)}%`;
  return (
    <div className="min-w-0">
      {title && <p className="mb-3 text-[12px] font-semibold tracking-wide text-faint uppercase">{title}</p>}
      {isTable ? (
        <table className="w-full text-sm">
          <thead>
            <tr className="border-b border-line text-left text-[12px] text-muted">
              <th className="py-2 font-semibold">Database</th>
              <th className="py-2 text-right font-semibold">Median</th>
              <th className="py-2 text-right font-semibold">Lowest to highest</th>
            </tr>
          </thead>
          <tbody>
            {sorted.map((bar) => (
              <tr key={bar.label} className="border-b border-line last:border-0">
                <td className={`py-2 ${bar.isNova ? "font-semibold" : ""}`}>{bar.label}</td>
                <td className="figures py-2 text-right">{format(bar.spread.median)}</td>
                <td className="figures py-2 text-right text-muted">{bar.spread.runs > 1 ? `${format(bar.spread.min)} to ${format(bar.spread.max)}` : "one round"}</td>
              </tr>
            ))}
          </tbody>
        </table>
      ) : (
        <ol className="space-y-3">
          {sorted.map((bar) => (
            <li key={bar.label}>
              <div className="flex items-baseline justify-between gap-3 text-sm">
                <span className={bar.isNova ? "font-semibold" : "text-muted"}>{bar.label}</span>
                <span className={`figures ${bar.isNova ? "font-semibold" : ""}`}>{format(bar.spread.median)}</span>
              </div>
              <div className="relative mt-1.5 h-3">
                <span className={`absolute inset-y-0 left-0 rounded-r-[4px] ${bar.isNova ? "bg-accent" : "bg-faint"}`} style={{ width: percent(bar.spread.median) }} />
                {bar.spread.runs > 1 && (
                  <span aria-hidden className="absolute top-1/2 h-px -translate-y-1/2 bg-ink" style={{ left: percent(bar.spread.min), width: `calc(${percent(bar.spread.max)} - ${percent(bar.spread.min)})` }} />
                )}
              </div>
            </li>
          ))}
        </ol>
      )}
      <div className="mt-4 flex justify-end border-t border-line pt-3">
        <button type="button" aria-pressed={isTable} onClick={() => setTable(!isTable)} className="flex items-center gap-1.5 rounded-md px-2 py-1 text-[13px] font-semibold text-muted hover:bg-sunken hover:text-ink">
          <Icon name={isTable ? "bars" : "table"} size={15} />
          {isTable ? "Show as a chart" : "Show as a table"}
        </button>
      </div>
    </div>
  );
}

