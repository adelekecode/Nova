import { useState } from "react";
import { Link } from "react-router";
import { LineChart } from "../charts/line-chart.tsx";
import { get } from "../lib/api.ts";
import { ago, bytes, count, duration, moment, plural } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Problem, Segments, states } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { concernsOf, DURING, RANGES, type Overview, type Range, type Report, type State, type Totals } from "./data.ts";
import { Loaded, Page } from "./shell.tsx";

const sum = (totals: Totals) => totals.reduce((sum, [, value]) => sum + value, 0);

/** Is everything all right, how much is going on, and what went wrong lately. */
export function OverviewPage() {
  const [range, setRange] = useState<Range>("24h");
  const overview = useResource(`overview ${range}`, (signal) => get<Overview>(`/admin/overview?range=${range}`, signal), 10_000);
  return (
    <Page title="Overview" aside={<Segments label="Time" options={RANGES} value={range} onChange={setRange} />}>
      <Loaded resource={overview}>
        {(data) => (
          <div className="space-y-6">
            <Concerns data={data} />
            <Figures data={data} range={range} />
            {data.usage ? (
              <div className="grid gap-6 lg:grid-cols-2">
                <Chart title="Points arriving" unit="points" color="var(--series-1)" data={data} totals={data.usage.points} />
                <Chart title="Questions asked" unit="questions" color="var(--series-7)" data={data} totals={data.usage.queries} />
              </div>
            ) : (
              <Problem>{data.usage_problem}</Problem>
            )}
            <Reports reports={data.reports} since={data.server.started_at} />
          </div>
        )}
      </Loaded>
    </Page>
  );
}

function Concerns({ data }: { data: Overview }) {
  const concerns = concernsOf(data);
  if (!concerns.length)
    return (
      <p className="flex items-center gap-2.5 rounded-xl border border-line bg-surface px-5 py-3.5 text-sm font-semibold">
        <Icon name="check" className="text-good" />Nothing needs you at the moment
      </p>
    );
  return (
    <ul aria-label="What needs you" className="divide-y divide-line overflow-hidden rounded-xl border border-line bg-surface">
      {concerns.map(({ level, title, text, to }) => (
        <li key={title} className="flex items-start gap-3 px-5 py-3.5 text-sm">
          <Icon name="warning" className={`mt-0.5 shrink-0 ${level === "danger" ? "text-danger" : "text-warning"}`} />
          <p className="min-w-0 flex-1"><b className="font-semibold">{title}</b><span className="block text-muted">{text}</span></p>
          {to && <Link to={to} className="shrink-0 font-semibold text-accent hover:underline">Look<span className="sr-only"> at: {title}</span></Link>}
        </li>
      ))}
    </ul>
  );
}

function Figures({ data, range }: { data: Overview; range: Range }) {
  const { people, plans, databases, usage } = data;
  const asked = usage ? sum(usage.queries) : 0;
  const slowest = usage ? Math.max(0, ...usage.slowest_us.map(([, value]) => value)) : 0;
  const inStates = (Object.keys(states) as State[]).filter((state) => databases.states[state]).map((state) => `${databases.states[state]} ${states[state][0].toLowerCase()}`);
  const figures: [name: string, figure: string, note: string, to?: string][] = [
    ["People", count(people.total), `${count(people.new)} new and ${count(people.seen)} seen ${DURING[range]}`, "/people"],
    ["Pro", count(plans.pro), plans.ending ? `${plural(plans.ending, "subscription")} ending` : "None is ending", "/people?plan=pro"],
    ["Databases", count(databases.total), inStates.join(", ") || "None yet", "/databases"],
    ["Points", usage ? count(sum(usage.points)) : "–", `arrived ${DURING[range]}`],
    ["Time to answer", asked && usage ? duration(Math.round(sum(usage.answer_us) / asked)) : "–", asked ? `on average, at most ${duration(slowest)}` : "No questions in this time"],
    ["Storage", bytes(data.disk_bytes), `and ${bytes(data.memory_bytes)} of memory in databases that run`, "/server"],
  ];
  return (
    <dl className="grid grid-cols-2 gap-px overflow-hidden rounded-xl border border-line bg-line lg:grid-cols-3">
      {figures.map(([name, figure, note, to]) => (
        <div key={name} className="relative bg-surface px-5 py-4">
          <dt className="text-[13px] text-muted">{to ? <Link to={to} className="after:absolute after:inset-0 hover:text-ink">{name}</Link> : name}</dt>
          <dd><span className="display-small figures mt-1 block text-[28px]">{figure}</span><span className="mt-1 block text-[13px] text-muted">{note}</span></dd>
        </div>
      ))}
    </dl>
  );
}

function Chart({ title, unit, color, data, totals }: { title: string; unit: string; color: string; data: Overview; totals: Totals }) {
  // Nothing is stored while nobody uses anything. That is a zero here and not a gap.
  const found = new Map(totals), periods = Math.ceil((data.to - data.from) / data.width);
  const points = Array.from({ length: periods }, (_, index): [number, number] => {
    const time = data.from + index * data.width;
    return [time, found.get(time) ?? 0];
  });
  return (
    <section aria-label={title} className="min-w-0 rounded-xl border border-line bg-surface px-4 pt-4 pb-2">
      <h2 className="px-1 text-sm font-semibold">{title} <span className="font-normal text-muted">every {data.width >= 3_600_000 ? plural(data.width / 3_600_000, "hour") : plural(data.width / 60_000, "minute")}</span></h2>
      <LineChart label={`${title}, in ${unit}`} height={220} startsAtZero from={data.from} to={data.to} lines={[{ key: unit, name: title, color, points }]} />
    </section>
  );
}

function Reports({ reports, since }: { reports: Report[]; since: number }) {
  return (
    <section aria-label="What went wrong">
      <h2 className="title mb-1 text-lg">What went wrong</h2>
      <p className="mb-3 text-[13px] text-muted">Since the server started, {moment(since)}. Its log goes back further.</p>
      {reports.length === 0 ? (
        <p className="rounded-xl border border-line bg-surface px-5 py-6 text-sm text-muted">Nothing so far.</p>
      ) : (
        <ol className="divide-y divide-line rounded-xl border border-line bg-surface">
          {reports.map((report, index) => (
            <li key={`${report.at} ${index}`} className="px-5 py-3 text-sm">
              <p className="flex flex-wrap items-baseline gap-x-2">
                <b className="font-semibold">{report.is_system ? "The console's own database" : (report.name ?? "A deleted database")}</b>
                {report.owner && <span className="text-muted">of {report.owner}</span>}
                <time dateTime={new Date(report.at).toISOString()} title={moment(report.at)} className="ml-auto text-[13px] text-faint">{ago(report.at)}</time>
              </p>
              <p className="text-muted">{report.what[0]!.toUpperCase() + report.what.slice(1)}</p>
              <p className="mt-1 font-mono text-[12.5px] wrap-anywhere">{report.reason}</p>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}
