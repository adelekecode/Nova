import { useState } from "react";
import { Link } from "react-router";
import { LineChart } from "../charts/line-chart.tsx";
import { get } from "../lib/api.ts";
import { ago, bytes, count, duration, moment, plural } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { LinkButton, Problem, Segments, states } from "../ui/basics.tsx";
import { Icon, type IconName } from "../ui/icons.tsx";
import { Entries, type Part } from "./activity.tsx";
import { concernsOf, DURING, RANGES, type Concern, type Overview, type Range, type Report, type State, type Totals } from "./data.ts";
import { Chip, Empty, Loaded, Metric, Page, Panel, PanelHead, type Tone } from "./parts.tsx";

const sum = (totals: Totals) => totals.reduce((sum, [, value]) => sum + value, 0);

/** Is everything all right, how much is going on, and what went wrong lately. */
export function OverviewPage() {
  const [range, setRange] = useState<Range>("24h");
  const overview = useResource(`overview ${range}`, (signal) => get<Overview>(`/admin/overview?range=${range}`, signal), 10_000);
  return (
    <Page title="Overview" text="Whether everything works, how much is going on, and what needs you." resource={overview} actions={<Segments label="Time" options={RANGES} value={range} onChange={setRange} />}>
      <Loaded resource={overview}>
        {(data) => {
          const concerns = concernsOf(data);
          return (
            <div className="flex flex-col gap-4">
              <Status data={data} concerns={concerns} />
              <Figures data={data} range={range} />
              <div className="grid items-start gap-4 xl:grid-cols-[minmax(0,1.4fr)_minmax(300px,0.9fr)]">
                <Concerns concerns={concerns} />
                <Recent />
              </div>
              {data.usage ? (
                <div className="grid gap-4 xl:grid-cols-2">
                  <Chart title="Points arriving" unit="points" color="var(--series-1)" data={data} totals={data.usage.points} />
                  <Chart title="Questions asked" unit="questions" color="var(--series-7)" data={data} totals={data.usage.queries} />
                </div>
              ) : (
                <Problem>{data.usage_problem}</Problem>
              )}
              <Reports reports={data.reports} since={data.server.started_at} />
            </div>
          );
        }}
      </Loaded>
    </Page>
  );
}

function Status({ data: { databases, server, disk_bytes }, concerns }: { data: Overview; concerns: Concern[] }) {
  const { backups, disk, billing } = server, worst = concerns[0]?.level;
  const checks: [name: string, state: string][] = [
    ["Databases", `${count(databases.states.running ?? 0)} of ${count(databases.total)} running`],
    ["Backups", !backups ? "Off" : backups.last ? (backups.last.failed ? `${backups.last.failed} failed` : `Done ${ago(backups.last.at)}`) : "None yet"],
    ["Disk", disk ? `${Math.round((1 - disk.free / disk.total) * 100)}% full` : `${bytes(disk_bytes)} used`],
    ["Payments", !billing ? "Off" : billing.is_sandbox ? "Sandbox" : "On"],
  ];
  return (
    <Panel label="Server status">
      <div className="flex flex-wrap items-center gap-4 p-5">
        <span className={`grid size-10 shrink-0 place-items-center rounded-xl ${worst === "danger" ? "bg-danger/12 text-danger" : worst ? "bg-warning/12 text-warning" : "bg-good/12 text-good"}`}><Icon name={worst ? "warning" : "check"} size={20} /></span>
        <div className="min-w-0 flex-1 basis-40">
          <h2 className="text-lg font-bold tracking-tight">{!worst ? "Everything works" : concerns.length === 1 ? concerns[0]!.title : `${concerns.length} things need you`}</h2>
          <p className="text-sm font-medium text-muted">Running since {moment(server.started_at)}</p>
        </div>
        <LinkButton to="/server" look="quiet">Server<Icon name="right" size={16} /></LinkButton>
      </div>
      <dl className="flex flex-wrap gap-2 border-t border-line px-5 py-3.5 text-xs">
        {checks.map(([name, state]) => <div key={name} className="flex gap-1.5 rounded-lg border border-line px-2.5 py-1.5"><dt className="font-bold">{name}</dt><dd className="font-medium text-muted">{state}</dd></div>)}
      </dl>
    </Panel>
  );
}

const LEVELS: Record<Concern["level"], [Tone, string]> = { danger: ["danger", "Urgent"], warning: ["warning", "Soon"] };

const Concerns = ({ concerns }: { concerns: Concern[] }) => (
  <Panel label="What needs you">
    <PanelHead title="Needs you" text="The most urgent first." />
    {concerns.length ? (
      <ul className="divide-y divide-line">
        {concerns.map(({ level, title, text, to }) => (
          <li key={title} className="relative flex items-start gap-4 px-5 py-4 text-sm transition-colors hover:bg-ground/60">
            <div className="min-w-0 flex-1">
              <h3 className="font-bold">{to ? <Link to={to} className="after:absolute after:inset-0">{title}</Link> : title}</h3>
              <p className="mt-1 text-muted">{text}</p>
            </div>
            <Chip tone={LEVELS[level][0]}>{LEVELS[level][1]}</Chip>
          </li>
        ))}
      </ul>
    ) : <Empty icon="check">Nothing needs you at the moment.</Empty>}
  </Panel>
);

/** The newest of what people did. Without it, the rest of the page is still worth a look. */
function Recent() {
  const { data, error, reload } = useResource("newest activity", (signal) => get<Part>("/admin/activity", signal), 60_000);
  return (
    <Panel label="Recent activity">
      <PanelHead title="Recent activity" text="What people did in the console." link={{ to: "/activity", name: "All" }} />
      {data?.entries.length ? <Entries entries={data.entries.slice(0, 5)} />
        : error ? <div className="p-5"><Problem onRetry={reload}>The activity couldn't be loaded.</Problem></div>
        : <Empty icon="clock">{data ? "Nobody has done anything yet." : "Loading…"}</Empty>}
    </Panel>
  );
}

function Figures({ data, range }: { data: Overview; range: Range }) {
  const { people, plans, databases, usage } = data;
  const asked = usage ? sum(usage.queries) : 0;
  const slowest = usage ? Math.max(0, ...usage.slowest_us.map(([, value]) => value)) : 0;
  const inStates = (Object.keys(states) as State[]).filter((state) => databases.states[state]).map((state) => `${databases.states[state]} ${states[state][0].toLowerCase()}`);
  const figures: [icon: IconName, name: string, value: string, note: string, to?: string][] = [
    ["people", "People", count(people.total), `${count(people.new)} new and ${count(people.seen)} seen ${DURING[range]}`, "/people"],
    ["assistant", "Pro", count(plans.pro), plans.ending ? `${plural(plans.ending, "subscription")} ending` : "None is ending", "/people?plan=pro"],
    ["data", "Databases", count(databases.total), inStates.join(", ") || "None yet", "/databases"],
    ["up", "Points", usage ? count(sum(usage.points)) : "–", `arrived ${DURING[range]}`],
    ["clock", "Time to answer", asked && usage ? duration(Math.round(sum(usage.answer_us) / asked)) : "–", asked ? `on average, at most ${duration(slowest)}` : "No questions in this time"],
    ["bars", "Storage", bytes(data.disk_bytes), `and ${bytes(data.memory_bytes)} of memory in databases that run`, "/server"],
  ];
  return (
    <div className="grid grid-cols-2 gap-3 sm:gap-4 xl:grid-cols-3">
      {figures.map(([icon, name, value, note, to]) => <Metric key={name} icon={icon} name={name} value={value} note={note} to={to} />)}
    </div>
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
    <Panel label={title}>
      <PanelHead title={title} text={`Every ${data.width >= 3_600_000 ? plural(data.width / 3_600_000, "hour") : plural(data.width / 60_000, "minute")}, in all databases together.`} />
      <div className="px-4 pt-4 pb-2"><LineChart label={`${title}, in ${unit}`} height={220} startsAtZero from={data.from} to={data.to} lines={[{ key: unit, name: title, color, points }]} /></div>
    </Panel>
  );
}

const Reports = ({ reports, since }: { reports: Report[]; since: number }) => (
  <Panel label="What went wrong">
    <PanelHead title="What went wrong" text={`Since the server started, ${moment(since)}. Its log goes back further.`} />
    {reports.length === 0 ? <Empty icon="check">Nothing so far.</Empty> : (
      <ol className="divide-y divide-line">
        {reports.map((report, index) => (
          <li key={`${report.at} ${index}`} className="px-5 py-4 text-sm">
            <p className="flex flex-wrap items-baseline gap-x-2">
              <b className="font-bold">{report.is_system ? "The console's own database" : (report.name ?? "A deleted database")}</b>
              {report.owner && <span className="text-muted">of {report.owner}</span>}
              <time dateTime={new Date(report.at).toISOString()} title={moment(report.at)} className="ml-auto text-[13px] text-faint">{ago(report.at)}</time>
            </p>
            <p className="mt-0.5 text-muted">{report.what[0]!.toUpperCase() + report.what.slice(1)}</p>
            <p className="mt-2 rounded-lg bg-ground px-3 py-2 font-mono text-[12.5px] wrap-anywhere">{report.reason}</p>
          </li>
        ))}
      </ol>
    )}
  </Panel>
);
