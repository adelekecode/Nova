import {
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Link, useSearchParams } from "react-router";
import { Details } from "../data/details.tsx";
import { ExportMenu } from "../data/export.tsx";
import { Grid } from "../data/grid.tsx";
import { useLive, type News } from "../data/live.ts";
import { MetricTree } from "../data/metric-tree.tsx";
import {
  arrange,
  labelsOf,
  pointColumns,
  pointRow,
  type Row,
  type Sorting,
  type StoredPoint,
} from "../data/sheet.ts";
import { call, get, messageOf, type Answer, type Label } from "../lib/api.ts";
import { count, plural } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { Button, Problem } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { NotRunning, Page, PageHeader, useDatabase } from "./shell.tsx";

/** Stands for all metrics. No metric can have this name. */
const EVERYTHING = "*";
const HOUR = 3_600_000,
  DAY = 24 * HOUR;
const PERIODS: [name: string, length: number][] = [
  ["Last hour", HOUR],
  ["Last 24 hours", DAY],
  ["Last 7 days", 7 * DAY],
  ["Everything", 31 * DAY],
];
/** Rows that stay while new ones arrive. Older ones can be loaded again. */
const MOST_ROWS = 20_000;
/** How long a new row stands out. */
const FRESH = 1500;

type Condition = { label: string; value: string };
type SeriesAnswer = Extract<Answer, { kind: "series" }>;

export function DataPage() {
  const { database, databases } = useDatabase();
  useTitle(`Data of ${database.name}`);
  if (database.state !== "running")
    return (
      <Page>
        <PageHeader title="Data" />
        <NotRunning database={database} onStarted={databases.reload} />
      </Page>
    );
  return <Browser />;
}

function Browser() {
  const { metrics } = useDatabase();
  const [parameters, setParameters] = useSearchParams();
  const known = metrics.data?.metrics ?? [];
  // It stays the same when the first metric appears, as somebody may be watching for exactly that.
  const usual = useRef<string>(undefined);
  if (metrics.data) usual.current ??= known[0]?.name ?? EVERYTHING;
  const chosen = parameters.get("metric") ?? usual.current;
  const choose = (metric: string) =>
    setParameters({ metric }, { replace: true });
  return (
    <div className="flex min-w-0 flex-col lg:h-svh lg:flex-row">
      <h1 className="sr-only">Data</h1>
      <MetricTree
        metrics={known}
        hasMore={metrics.data?.has_more}
        current={chosen}
        onChoose={choose}
        first={{
          value: EVERYTHING,
          name: "Everything, live",
          icon: "overview",
        }}
        last={
          <Link
            to="../import"
            relative="path"
            className="flex h-9 items-center gap-2 rounded-md px-2.5 text-[13px] font-semibold text-muted hover:bg-sunken hover:text-ink"
          >
            <Icon name="file" size={16} />
            Import a file
          </Link>
        }
        className="hidden lg:flex"
      />
      <label className="block border-b border-line bg-surface p-3 lg:hidden">
        <span className="sr-only">Metric</span>
        <select
          value={chosen ?? ""}
          onChange={(event) => choose(event.target.value)}
          className="h-10 w-full rounded-md border border-line-strong bg-surface px-3 text-base"
        >
          <option value={EVERYTHING}>Everything, live</option>
          {chosen &&
            chosen !== EVERYTHING &&
            !known.some((metric) => metric.name === chosen) && (
              <option value={chosen}>{chosen}</option>
            )}
          {known.map((metric) => (
            <option key={metric.name} value={metric.name}>
              {metric.name}
            </option>
          ))}
        </select>
      </label>
      {Boolean(metrics.error) && !metrics.data ? (
        <div className="p-5">
          <Problem onRetry={metrics.reload}>{messageOf(metrics.error)}</Problem>
        </div>
      ) : (
        chosen !== undefined && (
          <Points
            key={chosen}
            metric={chosen === EVERYTHING ? undefined : chosen}
            series={
              known.find((metric) => metric.name === chosen)?.series ?? 100
            }
          />
        )
      )}
    </div>
  );
}

const idOf = (point: StoredPoint) => `${point.time} ${point.key}`;

/** Adds points to others that have the newest first. A point with the same time and series replaces the old one. */
function merge(old: StoredPoint[], more: StoredPoint[]): StoredPoint[] {
  if (!more.length) return old;
  const newer = new Map(more.map((point) => [idOf(point), point]));
  const oldest = more.reduce(
    (least, point) => Math.min(least, point.time),
    Infinity,
  );
  const found = old.findIndex((point) => point.time < oldest),
    end = found < 0 ? old.length : found;
  const top = old.slice(0, end).filter((point) => !newer.has(idOf(point)));
  return [...[...newer.values()].reverse(), ...top]
    .sort((a, b) => b.time - a.time)
    .concat(old.slice(end));
}

/**
 * The points of an answer that has up to `most` of each series. Where a series has more, the others may have older
 * points than it shows, so only what is complete for all of them is used. `next` is where the part before ends.
 */
function partOf(
  answer: SeriesAnswer,
  most: number,
): { points: StoredPoint[]; next: number | undefined } {
  let complete = -Infinity;
  for (const { points } of answer.series)
    if (points.length >= most)
      complete = Math.max(
        complete,
        points.reduce((least, [time]) => Math.min(least, time), Infinity),
      );
  const points = answer.series.flatMap((one) =>
    one.points.flatMap(([time, value]) =>
      time >= complete
        ? [
            {
              key: one.key,
              metric: one.metric,
              labels: one.labels,
              time,
              value,
            },
          ]
        : [],
    ),
  );
  return {
    points: points.sort((a, b) => b.time - a.time),
    next: complete === -Infinity ? undefined : complete - 1,
  };
}

type Stored = {
  points: StoredPoint[];
  next: number | undefined;
  added: number;
};
const NOTHING: Stored = { points: [], next: undefined, added: 0 };

/** The points of one metric with the newest first, or those of all metrics as they arrive. */
function Points({
  metric,
  series,
}: {
  metric: string | undefined;
  series: number;
}) {
  const { database } = useDatabase();
  const isEverything = metric === undefined;
  const [length, setLength] = useState(31 * DAY);
  const [where, setWhere] = useState<Condition[]>([]);
  const [stored, setStored] = useState(NOTHING);
  /** How many points there are, and how many had arrived when they were counted. */
  const [total, setTotal] = useState<{ points: number; arrived: number }>();
  const [isLoading, setLoading] = useState(!isEverything);
  const [error, setError] = useState<unknown>();
  const [isLive, setLive] = useState(isEverything);
  const [isPaused, setPaused] = useState(false);
  const [filter, setFilter] = useState("");
  const [sorting, setSorting] = useState<Sorting>();
  const [selected, setSelected] = useState<Row>();
  const typed = useDeferredValue(filter);
  const labels = useResource(isEverything ? null : metric, (signal) =>
    get<Label[]>(
      `/databases/${database.id}/metrics/${encodeURIComponent(metric!)}/labels`,
      signal,
    ),
  );

  // Few of each when there are many series, so that a part is never too large.
  const most = Math.min(
    Math.max(Math.floor(40_000 / Math.max(series, 1)), 1),
    500,
  );
  const round = useRef<AbortController>(undefined);
  const from = useRef(0);
  /** What arrived while the first part was on its way, or while the table was paused. */
  const early = useRef<StoredPoint[]>([]),
    held = useRef<StoredPoint[]>([]);
  const isFirstPart = useRef(false);
  const born = useRef(new WeakMap<StoredPoint, number>());
  const arrivals = useRef<Arrivals>({ all: 0, hasMissed: false, bySecond: new Map() });

  const ask = useCallback(
    (
      to: number,
      signal: AbortSignal,
      question: { show: string; count?: number; by?: string[] },
    ) =>
      call<SeriesAnswer>(
        "POST",
        `/databases/${database.id}/query`,
        {
          metric,
          where: where.map(({ label, value }) => ({ label, is: "=", value })),
          from: from.current,
          to,
          ...question,
        },
        signal,
      ),
    [database.id, metric, where],
  );

  /** Loads the newest points, and forgets what was there. */
  const restart = useCallback(async () => {
    if (isEverything) return;
    round.current?.abort();
    const { signal } = (round.current = new AbortController());
    const now = Date.now();
    from.current = now - length;
    early.current = [];
    isFirstPart.current = true;
    setLoading(true);
    setError(undefined);
    ask(now + DAY, signal, { show: "count", by: [] }).then(
      (answer) => {
        if (!signal.aborted) setTotal({
            points: answer.series[0]?.points[0]?.[1] ?? 0,
            arrived: arrivals.current.all,
          });
      },
      () => {
        if (!signal.aborted) setTotal(undefined);
      },
    );
    try {
      const { points, next } = partOf(
        await ask(now + DAY, signal, { show: "last", count: most }),
        most,
      );
      if (signal.aborted) return;
      const waiting = early.current;
      setStored((old) => ({
        points: merge(points, waiting),
        next,
        added: old.added,
      }));
    } catch (error) {
      if (signal.aborted) return;
      setStored(NOTHING);
      setError(error);
    }
    isFirstPart.current = false;
    setLoading(false);
  }, [isEverything, length, ask, most]);

  useEffect(() => {
    setSelected(undefined);
    void restart();
    return () => round.current?.abort();
    // The number of series changes while points arrive, and that is no reason to start again.
  }, [length, where]);

  const loadOlder = useCallback(async () => {
    const { next } = stored,
      signal = round.current?.signal;
    if (isLoading || next === undefined || !signal || error) return;
    setLoading(true);
    try {
      const part = partOf(
        await ask(next, signal, { show: "last", count: most }),
        most,
      );
      if (signal.aborted) return;
      setStored((old) => {
        // Some of the last moment can be there already.
        const last = new Set<string>();
        for (
          let at = old.points.length - 1;
          at >= 0 && old.points[at]!.time <= next;
          at--
        )
          last.add(idOf(old.points[at]!));
        return {
          ...old,
          points: [
            ...old.points,
            ...part.points.filter((point) => !last.has(idOf(point))),
          ],
          next: part.next,
        };
      });
    } catch (error) {
      if (signal.aborted) return;
      setError(error);
    }
    setLoading(false);
  }, [stored, isLoading, error, ask, most]);

  const add = (points: StoredPoint[]) => {
    if (!points.length) return;
    const now = Date.now();
    for (const point of points) born.current.set(point, now);
    setStored((old) => {
      // Old points belong further down, in a part that isn't loaded yet.
      const fitting = isEverything
        ? points
        : points.filter(
            (point) => old.next === undefined || point.time > old.next,
          );
      let all = isEverything
        ? [...[...fitting].reverse(), ...old.points]
        : merge(old.points, fitting);
      const added = old.added + Math.max(all.length - old.points.length, 0);
      let { next } = old;
      if (all.length > MOST_ROWS) {
        all = all.slice(0, MOST_ROWS);
        if (!isEverything) next = all.at(-1)!.time;
      }
      return { points: all, next, added };
    });
  };
  const receive = ({ points, left_out, is_behind }: News) => {
    const wanted = points.filter((point) =>
      where.every(({ label, value }) =>
        point.labels.some(([name, found]) => name === label && found === value),
      ),
    );
    const second = Math.floor(Date.now() / 1000),
      { current } = arrivals,
      number = wanted.length + (where.length ? 0 : left_out);
    current.all += number;
    current.hasMissed ||= left_out > 0 || is_behind;
    current.bySecond.set(second, (current.bySecond.get(second) ?? 0) + number);
    for (const old of current.bySecond.keys())
      if (old < second - 60) current.bySecond.delete(old);
    if (isFirstPart.current) early.current.push(...wanted);
    if (isPaused) held.current = [...held.current, ...wanted].slice(-MOST_ROWS);
    else if (!isFirstPart.current) add(wanted);
  };
  const path = isLive
    ? `/databases/${database.id}/live${isEverything ? "" : `?metric=${encodeURIComponent(metric)}`}`
    : null;
  const connection = useLive(path, receive, () => void restart());
  const resume = () => {
    setPaused(false);
    add(held.current);
    held.current = [];
  };
  const turnLive = () => {
    if (isPaused) resume();
    if (!isLive) {
      arrivals.current = { all: 0, hasMissed: false, bySecond: new Map() };
      setTotal(undefined);
    }
    setLive(!isLive);
  };

  // New rows stop standing out, and the figures go on, also when nothing arrives.
  const [, setTick] = useState(0);
  useEffect(() => {
    if (!isLive) return;
    const timer = setInterval(() => setTick((tick) => tick + 1), 1000);
    return () => clearInterval(timer);
  }, [isLive]);

  const { points } = stored;
  const found = useMemo(() => labelsOf(points), [points]);
  const names = isEverything
    ? "[]"
    : JSON.stringify(
        [
          ...new Set([
            ...(labels.data ?? []).map((label) => label.name),
            ...found,
          ]),
        ].sort(),
      );
  // A row stays the same object while its point does, so that the chosen one stays chosen.
  const rowOf = useMemo(() => {
    const made = new WeakMap<StoredPoint, Row>(),
      list = JSON.parse(names) as string[];
    return (point: StoredPoint) => {
      let row = made.get(point);
      if (!row)
        made.set(
          point,
          (row = isEverything
            ? {
                cells: [
                  point.time,
                  point.metric,
                  point.labels
                    .map(([name, value]) => `${name}=${value}`)
                    .join("  ") || null,
                  point.value,
                ],
                point,
              }
            : pointRow(point, list, false)),
        );
      return row;
    };
  }, [names, isEverything]);
  const sheet = useMemo(
    () => ({
      columns: isEverything
        ? [
            { name: "time", kind: "time" as const },
            { name: "metric", kind: "text" as const },
            { name: "labels", kind: "text" as const },
            { name: "value", kind: "number" as const },
          ]
        : pointColumns(JSON.parse(names) as string[], false),
      rows: points.map(rowOf),
      isStored: true,
    }),
    [points, rowOf, names, isEverything],
  );
  const rows = useMemo(
    () => arrange(sheet, typed, sorting),
    [sheet, typed, sorting],
  );
  const isArranged = Boolean(typed.trim() || sorting);
  const now = Date.now();
  const isNew = isLive
    ? (row: Row) =>
        row.point !== undefined &&
        now - (born.current.get(row.point) ?? 0) < FRESH
    : undefined;
  const everything =
    total === undefined
      ? undefined
      : Math.max(
          total.points + arrivals.current.all - total.arrived,
          points.length,
        );

  const control =
    "h-8 rounded-md border border-line-strong bg-surface px-2 text-[13px] font-semibold";
  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div className="flex min-h-12 shrink-0 flex-wrap items-center gap-2 border-b border-line bg-surface px-4 py-2">
        <h2
          className={`mr-1 max-w-72 truncate text-[15px] font-semibold ${isEverything ? "" : "font-mono"}`}
        >
          {metric ?? "Everything, live"}
        </h2>
        {!isEverything && (
          <>
            <select
              aria-label="Period"
              value={length}
              onChange={(event) => setLength(Number(event.target.value))}
              className={control}
            >
              {PERIODS.map(([name, length]) => (
                <option key={length} value={length}>
                  {name}
                </option>
              ))}
            </select>
            {where.map((condition) => (
              <button
                key={condition.label}
                type="button"
                title="Remove this filter"
                onClick={() =>
                  setWhere(where.filter((other) => other !== condition))
                }
                className="inline-flex h-8 max-w-60 items-center gap-1.5 rounded-md bg-accent-soft pr-2 pl-2.5 font-mono text-[13px] text-accent"
              >
                <span className="truncate">
                  {condition.label}={condition.value}
                </span>
                <Icon name="close" size={14} />
              </button>
            ))}
            {labels.data?.some(
              (label) =>
                !where.some((condition) => condition.label === label.name),
            ) && (
              <select
                aria-label="Add a filter"
                value=""
                className={`${control} max-w-32`}
                onChange={(event) => {
                  const [label, value] = JSON.parse(event.target.value) as [
                    string,
                    string,
                  ];
                  setWhere([...where, { label, value }]);
                }}
              >
                <option value="">+ filter</option>
                {labels.data
                  .filter(
                    (label) =>
                      !where.some(
                        (condition) => condition.label === label.name,
                      ),
                  )
                  .map((label) => (
                    <optgroup key={label.name} label={label.name}>
                      {label.values.map((value) => (
                        <option
                          key={value}
                          value={JSON.stringify([label.name, value])}
                        >
                          {value}
                        </option>
                      ))}
                    </optgroup>
                  ))}
              </select>
            )}
          </>
        )}
        <div className="ml-auto flex flex-wrap items-center gap-2">
          <label className="relative block">
            <Icon
              name="search"
              size={15}
              className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint"
            />
            <input
              type="search"
              value={filter}
              onChange={(event) => setFilter(event.target.value)}
              aria-label="Find in the rows"
              placeholder="Find in the rows"
              className="h-8 w-40 rounded-md border border-line-strong bg-surface pr-2 pl-8 text-[13px] outline-offset-0 placeholder:text-faint"
            />
          </label>
          <ExportMenu name={metric ?? "nova-live"} sheet={sheet} rows={rows} />
          {isLive && (
            <Button
              look="quiet"
              size="small"
              icon={isPaused ? "play" : "pause"}
              onClick={() => (isPaused ? resume() : setPaused(true))}
            >
              {isPaused ? "Go on" : "Pause"}
            </Button>
          )}
          {!isEverything && (
            <Button
              look={isLive ? "quiet" : "main"}
              size="small"
              icon={isLive ? "stop" : "play"}
              aria-pressed={isLive}
              onClick={turnLive}
            >
              {isLive ? "Stop live" : "View live"}
            </Button>
          )}
        </div>
      </div>
      {isLive && (
        <LiveBar
          state={connection}
          isPaused={isPaused}
          waiting={held.current.length}
          arrivals={arrivals.current}
        />
      )}
      {Boolean(error) && (
        <div className="p-4">
          <Problem onRetry={() => void restart()}>{messageOf(error)}</Problem>
        </div>
      )}
      {points.length > 0 ? (
        <Grid
          columns={sheet.columns}
          rows={rows}
          label={`Points of ${metric ?? "all metrics"}`}
          sorting={sorting}
          onSort={setSorting}
          selected={selected}
          onSelect={setSelected}
          isNew={isNew}
          added={isArranged ? 0 : stored.added}
          onEnd={isArranged ? undefined : loadOlder}
          className="h-[60svh] lg:h-auto lg:min-h-0 lg:flex-1"
        />
      ) : (
        !error && (
          <div className="flex-1 px-5 py-10 text-center text-muted">
            {isLoading ? (
              <p className="breathing">Loading points…</p>
            ) : isLive ? (
              <>
                <p className="title text-lg text-ink">Waiting for points</p>
                <p className="mt-1.5 text-sm">
                  Every point shows up here at the moment it is stored.{" "}
                  <Link
                    to="../connect"
                    relative="path"
                    className="font-semibold text-accent underline underline-offset-2"
                  >
                    Connect a program
                  </Link>{" "}
                  if nothing sends any yet.
                </p>
              </>
            ) : (
              <p>No points match.</p>
            )}
          </div>
        )
      )}
      {selected && points.length > 0 && (
        <Details
          row={selected}
          columns={sheet.columns}
          isStored
          onClose={() => setSelected(undefined)}
        />
      )}
      <footer className="figures flex min-h-9 shrink-0 flex-wrap items-center gap-x-4 border-t border-line bg-surface px-4 py-1.5 text-[13px] text-muted">
        <span role={isLive ? undefined : "status"}>
          <b className="font-semibold text-ink">
            {rows.length === points.length
              ? plural(points.length, "row")
              : `${count(rows.length)} of ${plural(points.length, "row")}`}
          </b>
          {isEverything
            ? " since you opened this page"
            : everything !== undefined && everything > points.length
              ? ` loaded of ${plural(everything, "point")}`
              : ""}
        </span>
        {isArranged && stored.next !== undefined && (
          <span>Finding and sorting only see loaded rows.</span>
        )}
        {stored.next !== undefined && (
          <Button
            look="bare"
            size="small"
            isBusy={isLoading}
            onClick={() => void loadOlder()}
          >
            {isLoading ? "Loading…" : "Load older ones"}
          </Button>
        )}
      </footer>
    </div>
  );
}

type Arrivals = {
  all: number;
  /** Some came too fast to be sent here. They are stored all the same. */
  hasMissed: boolean;
  bySecond: Map<number, number>;
};

/** Whether points arrive, and how many in each of the last 60 seconds. */
function LiveBar({
  state,
  isPaused,
  waiting,
  arrivals,
}: {
  state: ReturnType<typeof useLive>;
  isPaused: boolean;
  waiting: number;
  arrivals: Arrivals;
}) {
  const second = Math.floor(Date.now() / 1000);
  const bars = Array.from(
    { length: 60 },
    (_, index) => arrivals.bySecond.get(second - 60 + index) ?? 0,
  );
  const highest = Math.max(...bars, 1),
    rate = bars.slice(-10).reduce((sum, bar) => sum + bar, 0) / 10;
  const [color, text] =
    state === "lost"
      ? ["bg-warning", "Connecting again…"]
      : state === "connecting"
        ? ["bg-warning breathing", "Connecting…"]
        : isPaused
          ? ["bg-faint", `Paused, ${plural(waiting, "point")} waiting`]
          : ["bg-good breathing", "Live"];
  return (
    <div className="figures flex h-10 shrink-0 items-center gap-x-5 border-b border-line bg-sunken px-4 text-[13px] whitespace-nowrap">
      <span
        role="status"
        className="inline-flex items-center gap-2 font-semibold"
      >
        <span className={`size-2 rounded-full ${color}`} />
        {text}
      </span>
      <span className="text-muted">
        <b className="font-semibold text-ink">
          {rate < 10 ? rate.toFixed(1) : count(Math.round(rate))}
        </b>{" "}
        points a second
      </span>
      <span className="text-muted max-sm:hidden">
        <b className="font-semibold text-ink">{count(arrivals.all)}</b> arrived
      </span>
      {arrivals.hasMissed && (
        <span className="truncate text-muted max-lg:hidden">
          Too fast to show every point here. All of them are stored.
        </span>
      )}
      <span
        aria-hidden
        title="Points in each of the last 60 seconds"
        className="ml-auto flex h-6 items-end gap-px max-md:hidden"
      >
        {bars.map((bar, index) => (
          <span
            key={index}
            className={`w-[3px] rounded-t-[1px] ${bar ? "bg-accent" : "bg-line-strong"}`}
            style={{ height: bar ? `max(${(bar / highest) * 100}%, 3px)` : 1 }}
          />
        ))}
      </span>
    </div>
  );
}
