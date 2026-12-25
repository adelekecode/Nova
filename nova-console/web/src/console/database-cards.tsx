import { useId } from "react";
import { Link } from "react-router";
import { get, type Database, type Limits, type Point } from "../lib/api.ts";
import { ago, bytes, count, value } from "../lib/format.ts";
import { useResource, useWidth } from "../lib/hooks.ts";
import { StateLabel } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { curve } from "./overview/data.ts";

type Totals = [time: number, total: number][];
/** The last hour of a database, as the server sees it. */
type Glance = {
  id: string;
  written: Totals;
  asked: Totals;
  /** The metric with the most series, and the next two. Missing while a database is stopped. */
  top: {
    name: string;
    series: number;
    is_rate: boolean;
    course: Point[];
    metrics: [string, number][];
  } | null;
};

const sum = (totals: Totals | undefined) =>
  (totals ?? []).reduce((sum, [, total]) => sum + total, 0);
/** Two-minute columns for the last hour. */
const COLUMNS = 30,
  WIDTH = 120_000;

/** Every database as a card that already tells how it is doing, with a summary of all of them above. */
export function DatabaseCards({
  databases,
  limits,
  canCreate,
  onNew,
}: {
  databases: Database[];
  limits: Limits;
  canCreate: boolean;
  onNew: () => void;
}) {
  const glances = useResource(
    "glance",
    (signal) => get<Glance[]>("/databases/glance", signal),
    30_000,
  );
  const byId = new Map(
    (glances.data ?? []).map((glance) => [glance.id, glance]),
  );
  const points = databases.reduce(
    (sum, { stats }) => sum + (stats?.points ?? 0),
    0,
  );
  const stored = databases.reduce(
    (sum, { stats }) => sum + (stats?.disk_bytes ?? 0),
    0,
  );
  const written = sum((glances.data ?? []).flatMap(({ written }) => written));
  const asked = sum((glances.data ?? []).flatMap(({ asked }) => asked));
  const running = databases.filter(({ state }) => state === "running").length;
  const figures: [string, string, string][] = [
    [
      "Points held",
      count(points),
      `in ${databases.length === 1 ? "one database" : `${databases.length} databases`}`,
    ],
    ["Written", glances.data ? count(written) : "–", "points in the last hour"],
    ["Questions", glances.data ? count(asked) : "–", "asked in the last hour"],
    ["Stored", bytes(stored), `${running} of ${databases.length} running`],
  ];
  return (
    <>
      <section
        aria-label="All databases"
        className="mb-6 grid grid-cols-2 gap-px overflow-hidden rounded-xl border border-line bg-line lg:grid-cols-4"
      >
        {figures.map(([name, figure, note]) => (
          <div key={name} className="bg-surface px-5 py-4 sm:px-6">
            <p className="text-[13px] text-muted">{name}</p>
            <p className="display-small figures mt-1 text-[clamp(1.4rem,2vw,1.75rem)]">
              {figure}
            </p>
            <p className="mt-0.5 text-[13px] text-muted">{note}</p>
          </div>
        ))}
      </section>
      <ul className="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
        {databases.map((database) => (
          <li key={database.id} className="min-w-0">
            <Card
              database={database}
              glance={byId.get(database.id)}
              isLoading={!glances.data}
              limits={limits}
            />
          </li>
        ))}
        {canCreate && (
          <li>
            <button
              type="button"
              onClick={onNew}
              className="group flex h-full min-h-64 w-full flex-col items-center justify-center gap-3 rounded-2xl border border-dashed border-line-strong text-muted transition-colors hover:border-accent hover:bg-accent-soft/40 hover:text-ink"
            >
              <span className="grid size-11 place-items-center rounded-full border border-line-strong transition-colors group-hover:border-accent group-hover:text-accent">
                <Icon name="plus" />
              </span>
              <span className="font-semibold">New database</span>
              <span className="text-[13px]">
                Ready in a second, with sample data if you like
              </span>
            </button>
          </li>
        )}
      </ul>
    </>
  );
}

function Card({
  database,
  glance,
  isLoading,
  limits,
}: {
  database: Database;
  glance: Glance | undefined;
  isLoading: boolean;
  limits: Limits;
}) {
  const { stats } = database;
  const isRunning = database.state === "running";
  const written = sum(glance?.written),
    asked = sum(glance?.asked);
  const disk = stats ? stats.disk_bytes / limits.disk_bytes : 0;
  return (
    <Link
      to={`/app/${database.id}`}
      className="group relative flex h-full flex-col overflow-hidden rounded-2xl border border-line bg-surface transition duration-200 hover:-translate-y-0.5 hover:border-line-strong hover:shadow-float focus-visible:-outline-offset-2"
    >
      {/* A thin line in the logo's colors, brighter when the database is busy. */}
      <span
        aria-hidden
        className={`absolute inset-x-0 top-0 h-0.5 bg-linear-to-r from-[#6f7dff] via-[#e0609b] to-[#ffa24d] transition-opacity ${written ? "opacity-90" : "opacity-25"}`}
      />
      <div className="flex items-start justify-between gap-3 px-5 pt-5">
        <div className="min-w-0">
          <h2 className="title truncate text-lg" title={database.name}>
            {database.name}
          </h2>
          <p className="mt-0.5 text-[13px] text-muted">
            {database.has_sample ? "Sample data · " : ""}Created{" "}
            {ago(database.created_at)}
          </p>
          {database.damage && (
            <p className="mt-1 flex items-center gap-1.5 text-[13px]">
              <Icon name="warning" size={14} className="shrink-0 text-warning" />
              Points may be missing
            </p>
          )}
        </div>
        <StateLabel state={database.state} />
      </div>

      <div className="mt-4 flex items-end justify-between gap-4 px-5">
        <div>
          <p className="display-small figures text-[2rem] leading-none">
            {stats ? count(stats.points) : "–"}
          </p>
          <p className="mt-1 text-[13px] text-muted">
            {stats?.points === 1 ? "point" : "points"}
          </p>
        </div>
        <div className="text-right text-[13px]">
          {isLoading ? (
            <span className="inline-block h-4 w-24 animate-pulse rounded bg-sunken" />
          ) : written ? (
            <span className="inline-flex items-center gap-1 font-semibold text-good">
              <Icon name="up" size={14} />
              {count(written)}{" "}
              <span className="font-normal text-muted">last hour</span>
            </span>
          ) : (
            <span className="text-muted">Nothing new this hour</span>
          )}
          {asked > 0 && (
            <p className="mt-0.5 text-muted">
              {count(asked)} {asked === 1 ? "question" : "questions"}
            </p>
          )}
        </div>
      </div>

      {isRunning && stats && !stats.points ? (
        <div className="mx-5 mt-4 mb-4 flex flex-1 flex-col justify-center gap-1.5 rounded-xl border border-dashed border-line-strong px-4 py-4">
          <p className="flex items-center gap-2 text-sm font-semibold">
            <span className="breathing size-2 rounded-full bg-accent" />
            Waiting for the first point
          </p>
          <p className="text-[13px] text-muted">
            Open it for the code that sends one, or import a file.
          </p>
        </div>
      ) : (
        <>
          <Activity totals={glance?.written ?? []} isQuiet={!isRunning} />

          <div className="border-t border-line px-5 py-3.5">
            {glance?.top ? (
              <Preview top={glance.top} />
            ) : (
              <p className="flex h-[52px] items-center text-[13px] text-muted">
                {database.state === "starting"
                  ? "Ready in a moment."
                  : database.state === "restoring"
                    ? database.problem
                      ? "It waits for its backup. Open it to see why."
                      : "Its backup is on the way."
                    : database.state === "failed"
                    ? "It isn't running. The server keeps trying to start it."
                    : !isRunning
                      ? "Stopped. Open it to start it."
                      : "Reading its metrics…"}
              </p>
            )}
          </div>
        </>
      )}

      <dl className="mt-auto grid grid-cols-4 gap-px border-t border-line bg-line text-[12px]">
        {[
          ["Series", stats ? count(stats.series) : "–"],
          ["Metrics", stats ? count(stats.metrics) : "–"],
          ["Stored", stats ? bytes(stats.disk_bytes) : "–"],
          ["Memory", stats ? bytes(stats.memory_bytes) : "–"],
        ].map(([name, figure]) => (
          <div key={name} className="bg-surface px-3 py-2.5 first:pl-5">
            <dt className="text-faint">{name}</dt>
            <dd className="figures mt-0.5 truncate font-semibold text-ink">
              {figure}
            </dd>
          </div>
        ))}
      </dl>
      {disk >= 0.8 && (
        <p
          className={`border-t border-line px-5 py-2 text-[12px] font-semibold ${disk >= 1 ? "text-danger" : "text-warning"}`}
        >
          Storage is {disk >= 1 ? "full" : "nearly full"}:{" "}
          {bytes(stats!.disk_bytes)} of {bytes(limits.disk_bytes)}
        </p>
      )}
    </Link>
  );
}

/** Points written in each two minutes of the last hour, as small columns. */
function Activity({ totals, isQuiet }: { totals: Totals; isQuiet: boolean }) {
  const [ref, width] = useWidth();
  const paint = useId();
  const now = Date.now(),
    first = Math.floor((now - 3_600_000) / WIDTH) * WIDTH + WIDTH;
  const found = new Map(totals);
  const columns = Array.from(
    { length: COLUMNS },
    (_, index) => found.get(first + index * WIDTH) ?? 0,
  );
  // By the square root, so that one import of a whole file doesn't hide every quieter minute beside it.
  const high = Math.sqrt(Math.max(...columns, 1)),
    height = 44,
    band = width / COLUMNS;
  return (
    <div ref={ref} className="mt-4 px-5" aria-hidden>
      <svg width="100%" height={height} className="block overflow-visible">
        <defs>
          <linearGradient id={paint} x1="0" x2="0" y1="1" y2="0">
            <stop stopColor="#6f7dff" />
            <stop offset=".6" stopColor="#d0649f" />
            <stop offset="1" stopColor="#ffa24d" />
          </linearGradient>
        </defs>
        {width > 0 &&
          columns.map((total, index) => {
            const tall = total
              ? Math.max((Math.sqrt(total) / high) * (height - 4), 4)
              : 2;
            return (
              <rect
                key={index}
                x={index * band + 1}
                width={Math.max(band - 2.5, 1)}
                y={height - tall}
                height={tall}
                rx={1.5}
                fill={total ? `url(#${paint})` : "var(--line-strong)"}
                opacity={total && isQuiet ? 0.4 : 1}
              />
            );
          })}
      </svg>
      <div className="mt-1 flex justify-between text-[11px] text-faint">
        <span>1 hour ago</span>
        <span>now</span>
      </div>
    </div>
  );
}

/** The largest metric's course in the last hour, with its newest value, and the next metrics by name. */
function Preview({ top }: { top: NonNullable<Glance["top"]> }) {
  const [ref, width] = useWidth();
  const known = top.course.filter(
    (point): point is [number, number] => point[1] !== null,
  );
  const latest = known.at(-1)?.[1];
  const values = known.map(([, value]) => value);
  const low = Math.min(...values),
    high = Math.max(...values),
    height = 28;
  const span = high - low || 1,
    from = known[0]?.[0] ?? 0,
    length = (known.at(-1)?.[0] ?? 1) - from || 1;
  const line =
    width > 0 && known.length > 1
      ? curve(
          known.map(([time, value]) => [
            ((time - from) / length) * width,
            height - 3 - ((value - low) / span) * (height - 6),
          ]),
        )
      : "";
  return (
    <div className="h-[52px]">
      <div className="flex items-baseline justify-between gap-3 text-[13px]">
        <span className="min-w-0 truncate">
          <span className="font-mono text-[12px] text-ink">{top.name}</span>
          <span className="ml-2 text-[12px] text-faint">
            {count(top.series)} series
            {top.metrics.length > 1 && `, +${top.metrics.length - 1} more`}
          </span>
        </span>
        <span className="figures shrink-0 font-semibold">
          {latest === undefined
            ? "–"
            : `${value(latest)}${top.is_rate ? "/s" : ""}`}
        </span>
      </div>
      <div ref={ref} className="mt-1.5 flex items-end gap-3">
        <svg
          width="100%"
          height={height}
          className="block min-w-0 flex-1 overflow-visible"
          aria-hidden
        >
          {line && (
            <path
              d={line}
              fill="none"
              stroke="var(--accent)"
              strokeWidth={1.75}
              strokeLinecap="round"
            />
          )}
          {!line && (
            <line
              x1={0}
              x2="100%"
              y1={height - 3}
              y2={height - 3}
              stroke="var(--line-strong)"
              strokeDasharray="3 4"
            />
          )}
        </svg>
      </div>
    </div>
  );
}
