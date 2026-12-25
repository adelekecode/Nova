import { useRef, useState, type ReactNode } from "react";
import { Link } from "react-router";
import {
  API_URL,
  call,
  get,
  messageOf,
  type Database,
  type Key,
  type Limits,
  type Stats,
} from "../lib/api.ts";
import { ago, bytes, count, plural } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { joinSelector } from "../lib/selector.ts";
import { say } from "../lib/say.ts";
import { newKeys, useSession } from "../lib/session.tsx";
import {
  Button,
  LinkButton,
  Meter,
  Problem,
  Segments,
  StateLabel,
} from "../ui/basics.tsx";
import { Snippets, writeSnippets } from "../ui/code.tsx";
import { Arrivals } from "./overview/arrivals.tsx";
import { Courses } from "./overview/courses.tsx";
import {
  healthOf,
  livingPart,
  paceOf,
  RANGES,
  type Range,
  type Summary,
} from "./overview/data.ts";
import { Pulse } from "./overview/pulse.tsx";
import {
  DamageNote,
  NotRunning,
  Page,
  PageHeader,
  useDatabase,
  Waiting,
} from "./shell.tsx";

export function Overview() {
  const { database, databases } = useDatabase();
  useTitle(database.name);
  if (database.state !== "running")
    return (
      <Page>
        <PageHeader title={database.name} />
        <NotRunning database={database} onStarted={databases.reload} />
      </Page>
    );
  if (!database.stats)
    return (
      <Page>
        <Waiting />
      </Page>
    );
  return database.stats.points ? (
    <Contents database={database} stats={database.stats} />
  ) : (
    <Empty />
  );
}

function Contents({ database, stats }: { database: Database; stats: Stats }) {
  const limits = useSession().data!.limits;
  const [range, setRange] = useState<Range>("1h");
  // The moment that somebody points at, in whichever chart.
  const [at, setAt] = useState<number>();
  const { data, error, reload } = useResource(
    range,
    (signal) =>
      get<Summary>(`/databases/${database.id}/overview?range=${range}`, signal),
    range === "1h" ? 10_000 : 60_000,
  );
  // While another period loads, the old one stays.
  const summary = useRef(data);
  const isStale = !data && Boolean(summary.current);
  if (data) summary.current = data;
  const current = summary.current,
    shared = { at, onAt: setAt };
  return (
    <Page className="max-w-[1320px]!">
      <PageHeader
        title={
          <span className="flex items-center gap-3.5">
            {database.name}
            <StateLabel state={database.state} />
          </span>
        }
      >
        <Segments
          label="Period"
          options={RANGES}
          value={range}
          onChange={(range) => {
            setAt(undefined);
            setRange(range);
          }}
        />
        {/* On a phone the tabs for both are right above. */}
        <LinkButton
          to="connect"
          look="quiet"
          icon="connect"
          className="max-sm:hidden"
        >
          Connect
        </LinkButton>
        <LinkButton to="explore" icon="explore" className="max-sm:hidden">
          Explore
        </LinkButton>
      </PageHeader>
      <DamageNote database={database} />
      {Boolean(error) && (
        <div className="mb-6">
          <Problem onRetry={reload}>{messageOf(error)}</Problem>
        </div>
      )}
      {!current ? (
        !error && <Waiting rows={4} />
      ) : (
        <div
          className={`transition-opacity duration-200 ${isStale ? "opacity-50" : ""}`}
        >
          <State
            summary={current}
            stats={stats}
            limits={limits}
            hasSample={database.has_sample}
          />
          <Pulse
            summary={livingPart(current, database.created_at)}
            range={range}
            stats={stats}
            limits={limits}
            {...shared}
          />
          <Section
            title="Metrics"
            note="Point at a moment to see it in every chart"
          >
            <Courses summary={current} {...shared} />
          </Section>
          <div className="grid gap-x-8 xl:grid-cols-[minmax(0,1fr)_21rem]">
            <Section
              title="What arrived, and when"
              note="Stronger is more. An empty frame is a gap."
            >
              <Arrivals summary={current} {...shared} />
            </Section>
            <Section title="Room and access">
              <Room
                id={database.id}
                stats={stats}
                limits={limits}
                summary={current}
              />
            </Section>
          </div>
        </div>
      )}
    </Page>
  );
}

const Section = ({
  title,
  note,
  children,
}: {
  title: string;
  note?: string;
  children: ReactNode;
}) => (
  <section className="mt-10 flex min-w-0 flex-col">
    <div className="mb-3 flex flex-wrap items-baseline justify-between gap-x-6 px-1">
      <h2 className="title text-lg">{title}</h2>
      {note && <p className="text-[13px] text-muted max-sm:hidden">{note}</p>}
    </div>
    {children}
  </section>
);

const Fact = ({ children }: { children: ReactNode }) => (
  <span className="text-ink">{children}</span>
);

/** What somebody would say if they were asked how the database is doing, with the worst first. */
function State({
  summary,
  stats,
  limits,
  hasSample,
}: {
  summary: Summary;
  stats: Stats;
  limits: Limits;
  hasSample: boolean;
}) {
  const {
    isComplete,
    reporting,
    stopped,
    named: [first],
    newest,
  } = healthOf(summary);
  const shares = [
    ["storage", stats.disk_bytes / limits.disk_bytes],
    ["memory", stats.memory_bytes / limits.memory_bytes],
    ["number of series", stats.series / limits.series],
  ] as const;
  const [tightest, share] = shares.reduce((a, b) => (b[1] > a[1] ? b : a));
  return (
    <div className="mb-7">
      <p className="title max-w-[62ch] text-[clamp(1.15rem,1.7vw,1.45rem)] font-medium text-balance text-muted">
        {isComplete && stopped > 0 && !reporting ? (
          <>
            <span className="text-warning">Nothing is arriving.</span> The last
            point came {ago(newest)}.
          </>
        ) : first ? (
          <>
            <span className="text-warning">
              {stopped === 1
                ? "One series has gone silent"
                : `${count(stopped)} series have gone silent`}
            </span>
            , {stopped > 1 && "last "}
            <Link
              to={`explore?metric=${encodeURIComponent(first.metric)}`}
              className="font-mono text-[0.86em] wrap-anywhere text-ink underline decoration-line-strong underline-offset-4 hover:decoration-ink"
            >
              {joinSelector(
                first.metric,
                first.labels.map(([name, value]) => ({ name, value })),
              )}
            </Link>{" "}
            {ago(first.since)}.
          </>
        ) : !isComplete ? (
          <>
            <Fact>{plural(stats.series, "series", "series")}</Fact> in{" "}
            <Fact>{plural(stats.metrics, "metric")}</Fact>.
          </>
        ) : reporting >= stats.series ? (
          <>
            {stats.series === 1 ? (
              "The only series"
            ) : (
              <>
                All <Fact>{count(stats.series)} series</Fact>
              </>
            )}{" "}
            {stats.series === 1 ? "is" : "are"} reporting.
          </>
        ) : (
          <>
            <Fact>
              {count(reporting)} of {plural(stats.series, "series", "series")}
            </Fact>{" "}
            {reporting === 1 ? "has" : "have"} reported lately.
          </>
        )}{" "}
        The database holds <Fact>{plural(stats.points, "point")}</Fact>.{" "}
        {share >= 0.8 && (
          <span className={share >= 1 ? "text-danger" : "text-warning"}>
            The {tightest} is{" "}
            {share >= 1 ? "at its limit" : "nearly at its limit"}.
          </span>
        )}
      </p>
      {share >= 0.8 ? (
        <p className="mt-2 max-w-[68ch] text-sm text-muted">
          {tightest === "number of series"
            ? "Series that exist can still be written, but new ones are refused. A label that is different each time, such as an order number, is often the reason."
            : `${share >= 1 ? "New points are refused" : "At the limit, new points are refused"} until old ones are removed, which happens by itself after ${limits.retention_ms / 86_400_000} days. Fewer series or fewer points per minute need less.`}
        </p>
      ) : (
        hasSample && (
          <p className="mt-2 text-sm text-muted">
            These are simulated readings of a small café. They arrive for an
            hour.
          </p>
        )
      )}
    </div>
  );
}

/** What is left of the limits, where the present pace leads, and who uses the database. */
function Room({
  id,
  stats,
  limits,
  summary,
}: {
  id: string;
  stats: Stats;
  limits: Limits;
  summary: Summary;
}) {
  const keys = useResource(
    "keys",
    (signal) => get<Key[]>(`/databases/${id}/keys`, signal),
    30_000,
  );
  const days = limits.retention_ms / 86_400_000,
    pace = paceOf(summary);
  const used = [...(keys.data ?? [])].sort(
    (a, b) => (b.last_used_at ?? 0) - (a.last_used_at ?? 0),
  );
  return (
    <div className="flex flex-1 flex-col rounded-xl border border-line bg-surface">
      <div className="grid gap-4 p-5 sm:p-6">
        <Meter
          label="Storage"
          used={stats.disk_bytes}
          limit={limits.disk_bytes}
          show={bytes}
        />
        <Meter
          label="Memory"
          used={stats.memory_bytes}
          limit={limits.memory_bytes}
          show={bytes}
        />
        <Meter
          label="Series"
          used={stats.series}
          limit={limits.series}
          show={count}
        />
        <p className="text-[13px] text-muted">
          {pace ? (
            <>
              At this pace,{" "}
              <span className="figures font-semibold text-ink">
                {count(pace * 1440 * days)}
              </span>{" "}
              points arrive in {days} days, after which the oldest are removed.
            </>
          ) : (
            <>Points are kept for {days} days.</>
          )}
        </p>
      </div>
      <div className="mt-auto border-t border-line p-5 sm:px-6">
        <div className="flex items-baseline justify-between text-[13px]">
          <h3 className="font-semibold">Keys</h3>
          <Link
            to="connect"
            className="font-semibold text-accent hover:underline"
          >
            Manage
          </Link>
        </div>
        {keys.data && !used.length && (
          <p className="mt-2 text-[13px] text-muted">
            There are none, so no program can reach this database.
          </p>
        )}
        <ul className="mt-2 grid gap-1.5 text-[13px]">
          {used.slice(0, 3).map((key) => (
            <li key={key.id} className="flex min-w-0 justify-between gap-4">
              <span className="min-w-0 truncate">{key.name}</span>
              <span className="whitespace-nowrap text-muted">
                {key.last_used_at
                  ? `used ${ago(key.last_used_at)}`
                  : "never used"}
              </span>
            </li>
          ))}
        </ul>
        {used.length > 3 && (
          <p className="mt-1.5 text-[13px] text-muted">
            and {used.length - 3} more
          </p>
        )}
      </div>
    </div>
  );
}

/** A database without points: how to send the first one, and a shortcut for those who only want to look. */
function Empty() {
  const { database, databases } = useDatabase();
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const key = newKeys.get(database.id);
  // Somebody is looking at this page while they send their first reading, so it asks more often than others.
  useResource(
    "first",
    async (signal) => {
      if (
        (await get<Database>(`/databases/${database.id}`, signal)).stats?.points
      )
        databases.reload();
    },
    1200,
  );
  const fill = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await call("POST", `/databases/${database.id}/sample`);
      say("It is being filled. The page changes by itself.");
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };
  return (
    <Page>
      <DamageNote database={database} />
      <PageHeader title={database.name}>
        <StateLabel state={database.state} />
      </PageHeader>
      <section className="grid gap-x-14 gap-y-8 rounded-xl border border-line bg-surface p-6 sm:p-9 lg:grid-cols-[minmax(0,4fr)_minmax(0,6fr)]">
        <div>
          <h2 className="display-small text-3xl">Send the first reading</h2>
          <p className="mt-4 text-muted">
            Run this in a terminal, or put it into your program. This page
            changes as soon as the reading arrives.
          </p>
          <p className="mt-3 text-sm text-muted">
            {key ? (
              "Your key is already in the code."
            ) : (
              <>
                Put your key in the place of{" "}
                <code className="font-mono text-[13px]">nova_your_key</code>. If
                you don't have it any more,{" "}
                <Link
                  to="connect"
                  className="font-semibold text-accent underline underline-offset-2"
                >
                  make a new one
                </Link>
                .
              </>
            )}
          </p>
          <p
            role="status"
            className="mt-6 flex items-center gap-2.5 text-sm font-semibold"
          >
            <span className="breathing size-2 rounded-full bg-accent" />
            Waiting for data
          </p>
        </div>
        <Snippets
          className="min-w-0 self-start"
          snippets={writeSnippets(API_URL, key ?? "nova_your_key")}
        />
      </section>
      <div className="mt-6 flex flex-wrap items-center gap-x-4 gap-y-3 px-1">
        <p className="text-sm text-muted">Have a CSV or Excel file?</p>
        <LinkButton look="quiet" size="small" icon="file" to="import">
          Import it
        </LinkButton>
        <p className="text-sm text-muted sm:ml-4">Only looking around?</p>
        <Button look="quiet" size="small" isBusy={isBusy} onClick={fill}>
          {isBusy ? "Filling…" : "Fill it with sample data"}
        </Button>
        {Boolean(error) && (
          <div className="basis-full">
            <Problem>{messageOf(error)}</Problem>
          </div>
        )}
      </div>
    </Page>
  );
}
