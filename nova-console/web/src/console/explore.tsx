import { useEffect, useMemo, useRef, useState } from "react";
import { useSearchParams } from "react-router";
import { MAX_LINES } from "../charts/line-chart.tsx";
import { Board, type Found } from "../explore/board.tsx";
import { Elsewhere } from "../explore/elsewhere.tsx";
import { Example } from "../explore/example.tsx";
import { MetricList } from "../explore/metric-list.tsx";
import { SaveMenu } from "../dashboards/save.tsx";
import { RecentViews, useRecent } from "../explore/recent.tsx";
import { periodOf } from "../explore/result.tsx";
import { Sentence } from "../explore/sentence.tsx";
import { Strip } from "../explore/strip.tsx";
import {
  commandOf,
  EARLIER,
  everyOf,
  fittingEvery,
  isAddable,
  lengthOf,
  longerEvery,
  questionOf,
  RANGES,
  readView,
  stepOf,
  withMetric,
  writeView,
  type View,
} from "../explore/view.ts";
import {
  call,
  get,
  messageOf,
  type Answer,
  type Label,
  type Question,
  type Series,
} from "../lib/api.ts";
import { plural } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { Button, CopyButton, IconButton, Problem } from "../ui/basics.tsx";
import {
  ChartSpace,
  NotRunning,
  Page,
  PageHeader,
  useDatabase,
} from "./shell.tsx";

const HOUR = 3_600_000,
  DAY = 24 * HOUR;
/** More series than this would make the answers with the lowest and highest values long, and nobody could see them. */
const WITH_BAND = 60;

type SeriesAnswer = Extract<Answer, { kind: "series" }>;

/** Leaves out the steps at both ends that the period only has a part of. An average of them is fine, but a sum would look as if the values fell. */
const withoutParts = (
  series: Series[],
  step: number,
  from: number,
  to: number,
) =>
  series.map((one) => ({
    ...one,
    points: one.points.filter(([time]) => time >= from && time + step <= to),
  }));
const later = (series: Series[], by: number) =>
  series.map((one) => ({
    ...one,
    points: one.points.map(([time, value]): [number, number | null] => [
      time + by,
      value,
    ]),
  }));

/** The chart, and what belongs to it, for exactly the same period. */
async function load(database: string, view: View, signal: AbortSignal) {
  const ask = async (question: Question) =>
    await call<SeriesAnswer>(
      "POST",
      `/databases/${database}/query`,
      question,
      signal,
    );
  const question = questionOf(view),
    answer = await ask(question);
  // The clock of this device can be wrong, so the period is the one that the server used.
  const [from, to] = periodOf(answer.command) ??
    view.period ?? [Date.now() - lengthOf(view), Date.now()];
  const step = stepOf(everyOf(view)),
    isWhole = view.show === "sum" || view.show === "count";
  const tidy = (series: Series[], from: number, to: number) =>
    isWhole ? withoutParts(series, step, from, to) : series;
  // What is beside the lines helps, but the lines are still right without it.
  const more = (change: Partial<Question>) =>
    ask({ ...question, from, to, ...change }).then(
      (answer) => answer.series,
      (error: unknown) => {
        if (signal.aborted) throw error;
        return undefined;
      },
    );
  const back = view.compare ? EARLIER[view.compare]!.length : 0;
  const hasBand = view.show === "avg" && answer.series.length <= WITH_BAND;
  const [low, high, earlier] = await Promise.all([
    hasBand ? more({ show: "min" }) : undefined,
    hasBand ? more({ show: "max" }) : undefined,
    back ? more({ from: from - back, to: to - back }) : undefined,
  ]);
  // A point that arrived between two answers would be in one of them only.
  const newest = Math.max(
    ...answer.series.map((one) => one.points.at(-1)?.[0] ?? 0),
  );
  const upTo = (series: Series[]) =>
    series.map((one) => ({
      ...one,
      points: one.points.filter(([time]) => time <= newest),
    }));
  const found: Found = {
    series: tidy(answer.series, from, to),
    ...(low && high && { low: upTo(low), high: upTo(high) }),
    ...(earlier && {
      earlier: later(tidy(earlier, from - back, to - back), back),
    }),
    from,
    to,
  };
  return { answer, found, view };
}

/** The longer periods that can be below the chart. */
const AROUND = [HOUR, 3 * HOUR, DAY, 3 * DAY, 7 * DAY, 30 * DAY];
const around = (length: number) =>
  AROUND.find((longer) => longer >= length * 4) ??
  (length < 20 * DAY ? 30 * DAY : undefined);

export function Explore() {
  const { database, metrics, databases } = useDatabase();
  useTitle(`Explore ${database.name}`);
  const [parameters, setParameters] = useSearchParams();
  const [isFilling, setFilling] = useState(false);
  const isEmpty = metrics.data?.metrics.length === 0;
  // Points that somebody just asked for should appear at once.
  useEffect(() => {
    if (!isEmpty) return;
    const timer = setInterval(metrics.reload, isFilling ? 700 : 2500);
    return () => clearInterval(timer);
  }, [isEmpty, isFilling, metrics.reload]);

  if (database.state !== "running")
    return (
      <Page>
        <PageHeader title="Explore" />
        <NotRunning database={database} onStarted={databases.reload} />
      </Page>
    );
  if (isEmpty)
    return (
      <Page className="max-w-[1400px]!">
        <Example
          database={database.id}
          onFilled={() => {
            // The sample has this metric, and new points arrive every two seconds.
            setParameters({ metric: "temperature", by: "room", range: "5m" });
            setFilling(true);
            databases.reload();
          }}
        />
      </Page>
    );
  // An address with a metric says enough to begin.
  if (!metrics.data && !parameters.get("metric")) {
    return (
      <Page className="max-w-[1800px]!">
        <PageHeader title="Explore" />
        {metrics.error ? (
          <Problem onRetry={metrics.reload}>{messageOf(metrics.error)}</Problem>
        ) : (
          <div className="rounded-xl border border-line bg-surface p-5">
            <ChartSpace height={460} />
          </div>
        )}
      </Page>
    );
  }
  return <Workbench />;
}

function Workbench() {
  const { database, metrics } = useDatabase();
  const known = metrics.data?.metrics ?? [];
  const [parameters, setParameters] = useSearchParams();
  const [isPaused, setPaused] = useState(false);
  const first = known[0]?.name ?? "";
  const view = useMemo(() => readView(parameters, first), [parameters, first]);
  const setView = (view: View, replace = false) =>
    setParameters(writeView(view), { replace });
  const isLive = !view.period && !isPaused;
  // How the answer is drawn makes no difference to it.
  const key = writeView({ ...view, form: undefined }).toString();

  const labels = useResource(view.metric, async (signal) => ({
    metric: view.metric,
    labels: await get<Label[]>(
      `/databases/${database.id}/metrics/${encodeURIComponent(view.metric)}/labels`,
      signal,
    ),
  }));
  const result = useResource(
    key,
    async (signal) => ({ ...(await load(database.id, view, signal)), key }),
    isLive ? RANGES[view.range]!.refresh : 0,
  );
  const { data, error } = result;
  const isStale = data?.key !== key;
  const series =
    data?.found.series.filter((series) => series.points.length) ?? [];
  const knownLabels =
    labels.data?.metric === view.metric ? labels.data.labels : [];
  const recent = useRecent(database.id, view, series.length > 0 && !isStale);

  // Escape leaves a closer look, as the back button does.
  useEffect(() => {
    if (!view.period) return;
    const press = (event: KeyboardEvent) => {
      if (
        event.key === "Escape" &&
        !document.querySelector("dialog[open]") &&
        !(event.target as HTMLElement).closest("input, textarea, details")
      )
        setParameters(writeView({ ...view, every: "", period: undefined }));
    };
    addEventListener("keydown", press);
    return () => removeEventListener("keydown", press);
  }, [view, setParameters]);

  const shift = (by: -1 | 1) => {
    const [from, to] =
      view.period ??
      (data
        ? [data.found.from, data.found.to]
        : [Date.now() - lengthOf(view), Date.now()]);
    setView({
      ...view,
      period: [from + by * (to - from), to + by * (to - from)],
    });
  };
  const goLive = () => {
    setPaused(isLive);
    if (view.period) setView({ ...view, every: "", period: undefined });
  };
  const controls = (
    <TimeControls
      isLive={isLive}
      hasLater={view.period !== undefined && view.period[1] < Date.now()}
      onShift={shift}
      onLive={goLive}
    />
  );
  const grouping =
    !view.by && series.length > MAX_LINES
      ? knownLabels.find(
          (label) =>
            label.values.length > 1 && label.values.length <= MAX_LINES,
        )
      : undefined;
  const advice = series.length > MAX_LINES && !view.form && (
    <p className="mt-3 text-[13px] text-muted">
      {plural(series.length, "line")} are hard to read.{" "}
      <Wish onClick={() => setView({ ...view, form: "heat" })}>
        See them all as a heat map
      </Wish>
      {grouping && (
        <>
          , or{" "}
          <Wish onClick={() => setView({ ...view, by: grouping.name })}>
            show one for each {grouping.name}
          </Wish>
        </>
      )}
      .
    </p>
  );
  return (
    <Page className="max-w-[1800px]! lg:pt-7!">
      <div className="@container">
        <header className="mb-5 flex flex-wrap items-start justify-between gap-x-8 gap-y-3">
          <h1 className="sr-only">Explore</h1>
          <div className="min-w-0 flex-1 basis-[34rem] text-[1.15rem] sm:text-[1.3rem]">
            <Sentence
              hasDetails
              view={view}
              onChange={setView}
              metrics={known.map((metric) => metric.name)}
              labels={knownLabels}
            />
          </div>
          <div className="flex items-center gap-1 @max-4xl:hidden">
            <RecentViews views={recent} />
            <CopyButton text={location.href} label="Copy link" />
            <SaveMenu database={database.id} command={commandOf(view)} />
          </div>
        </header>
        <div className="grid items-start gap-x-6 gap-y-4 @4xl:grid-cols-[14.5rem_minmax(0,1fr)]">
          <MetricList
            metrics={known}
            hasMore={metrics.data?.has_more ?? false}
            current={view.metric}
            onChoose={(metric) => setView(withMetric(view, metric))}
          />
          <section
            aria-label="Chart"
            className="min-w-0 rounded-xl border border-line bg-surface"
          >
            {Boolean(error) && (
              <div className="p-4 pb-0 sm:p-5 sm:pb-0">
                <Problem onRetry={result.reload}>
                  {messageOf(error)}
                  {data && !isStale && " What you see may be old."}
                </Problem>
              </div>
            )}
            {!data ? (
              !error && (
                <div className="p-5">
                  <ChartSpace height={520} />
                </div>
              )
            ) : error && isStale ? (
              <div className="h-5" />
            ) : (
              <>
                {series.length ? (
                  <Board
                    found={data.found}
                    view={{ ...data.view, form: view.form }}
                    subject={`${data.view.metric} ${data.view.by}`}
                    isStale={isStale}
                    isLive={isLive && !isStale}
                    controls={controls}
                    advice={advice}
                    onForm={(form) => setView({ ...view, form }, true)}
                    onZoom={(from, to) =>
                      setView({ ...view, every: "", period: [from, to] })
                    }
                    strip={
                      <Surroundings
                        view={view}
                        now={data.found}
                        onChange={setView}
                      />
                    }
                  />
                ) : (
                  <div className="p-4 sm:p-5">
                    <div className="flex justify-end">{controls}</div>
                    <NoPoints
                      view={view}
                      onChange={setView}
                      isStale={isStale}
                    />
                    <Surroundings
                      view={view}
                      now={data.found}
                      onChange={setView}
                    />
                  </div>
                )}
                <Elsewhere
                  database={database.id}
                  answer={data.answer}
                  question={questionOf(data.view)}
                  series={data.found.series}
                >
                  <span className="flex items-center gap-1 @4xl:hidden">
                    <RecentViews views={recent} align="left" />
                    <CopyButton text={location.href} label="Copy link" />
                    <SaveMenu
                      database={database.id}
                      command={commandOf(view)}
                      side="above"
                      align="left"
                    />
                  </span>
                </Elsewhere>
              </>
            )}
          </section>
        </div>
      </div>
    </Page>
  );
}

const Wish = ({
  children,
  onClick,
}: {
  children: React.ReactNode;
  onClick: () => void;
}) => (
  <button
    type="button"
    className="font-semibold text-accent underline underline-offset-2"
    onClick={onClick}
  >
    {children}
  </button>
);

/** A longer period around the one in the chart, all series together, to see where it is and to go elsewhere. */
function Surroundings({
  view,
  now,
  onChange,
}: {
  view: View;
  now: { from: number; to: number };
  onChange: (view: View, replace?: boolean) => void;
}) {
  const { database } = useDatabase();
  const kept = useRef<[from: number, to: number] | undefined>(undefined);
  const isMoving = useRef(false);
  const length = lengthOf(view);
  let longer = around(length);
  let place: [number, number] | undefined;
  if (view.period) {
    // The surroundings stay while the window moves in them, and change if it leaves them or gets too small to hold.
    const [from, to] = view.period,
      old = kept.current;
    if (
      old &&
      from >= old[0] - 1000 &&
      to <= old[1] + 1000 &&
      length > (old[1] - old[0]) * 0.012
    )
      place = old;
    else if (longer) {
      const end = Math.min(
        Math.max(now.to, Date.now()),
        (from + to) / 2 + longer / 2,
      );
      place = [
        Math.round(Math.max(end, to) - longer),
        Math.round(Math.max(end, to)),
      ];
    }
    if (place) longer = place[1] - place[0];
  } else if (longer) place = [now.to - longer, now.to];
  kept.current = place;

  const question =
    longer && place
      ? {
          ...questionOf({ ...view, every: fittingEvery(longer, view.show) }),
          by: [],
          from: view.period ? place[0] : `-${longer / HOUR}h`,
          to: view.period ? place[1] : "now",
        }
      : undefined;
  const { data } = useResource(
    question ? JSON.stringify(question) : null,
    async (signal) => {
      const answer = await call<SeriesAnswer>(
        "POST",
        `/databases/${database.id}/query`,
        question,
        signal,
      );
      const [from, to] = periodOf(answer.command) ?? place!;
      const series = isAddable(view.show)
        ? withoutParts(answer.series, stepOf(question!.every!), from, to)
        : answer.series;
      return series[0]?.points ?? [];
    },
    view.period ? 0 : 60_000,
  );
  if (!place) return null;

  const change = (period: [number, number], isDone: boolean) => {
    // At the newest end and as long as before means: follow the newest points again.
    const isAtEnd =
      isDone &&
      place![1] >= Date.now() - length / 4 &&
      period[1] >= place![1] - 1000 &&
      Math.abs(period[1] - period[0] - RANGES[view.range]!.length) < 2000;
    const isResized = Math.abs(period[1] - period[0] - length) > 1500;
    onChange(
      {
        ...view,
        ...(isResized && { every: "" }),
        period: isAtEnd ? undefined : period,
      },
      isMoving.current,
    );
    isMoving.current = !isDone;
  };
  return (
    <Strip
      points={data ?? []}
      from={place[0]}
      to={place[1]}
      period={view.period ?? [now.from, now.to]}
      label="A longer period, with the part that the chart shows"
      onChange={change}
    />
  );
}

function TimeControls({
  isLive,
  hasLater,
  onShift,
  onLive,
}: {
  isLive: boolean;
  hasLater: boolean;
  onShift: (by: -1 | 1) => void;
  onLive: () => void;
}) {
  return (
    <div className="flex items-center">
      <IconButton
        icon="right"
        label="Earlier"
        className="rotate-180 max-sm:hidden"
        onClick={() => onShift(-1)}
      />
      <IconButton
        icon="right"
        label="Later"
        className="max-sm:hidden"
        onClick={() => onShift(1)}
        disabled={!hasLater}
      />
      <Button
        look="bare"
        size="small"
        aria-pressed={isLive}
        title={isLive ? "Stop updating" : "Follow the newest points"}
        onClick={onLive}
      >
        <span
          className={`size-2 rounded-full ${isLive ? "breathing bg-good" : "bg-faint"}`}
        />
        {isLive ? "Live" : "Go live"}
      </Button>
    </div>
  );
}

/** Says why a chart is empty, and offers what most likely helps. */
function NoPoints({
  view,
  onChange,
  isStale,
}: {
  view: View;
  onChange: (view: View) => void;
  isStale: boolean;
}) {
  const longer = view.show === "rate" ? longerEvery(view) : undefined;
  const month = { ...view, every: "", range: "30d", period: undefined };
  return (
    <div
      className={`grid min-h-[22rem] place-items-center text-center transition-opacity ${isStale ? "opacity-50 delay-200" : ""}`}
    >
      <div>
        <p className="title text-lg">
          {view.show === "rate"
            ? "No rate in this period"
            : "No points in this period"}
        </p>
        <p className="mt-1 max-w-sm text-sm text-muted">
          {longer
            ? "A rate needs at least two points in each step, so it can help to make the steps longer."
            : view.where.length
              ? "Nothing matches all of the filters here."
              : "Nothing was written for it in this time."}
        </p>
        <div className="mt-5 flex flex-wrap justify-center gap-2">
          {longer && (
            <Button
              look="quiet"
              onClick={() => onChange({ ...view, every: longer[0] })}
            >
              Use a point every {longer[1]}
            </Button>
          )}
          {!longer && view.where.length > 0 && (
            <Button
              look="quiet"
              onClick={() => onChange({ ...view, where: [] })}
            >
              Remove the filters
            </Button>
          )}
          {(view.period || view.range !== "30d") && (
            <Button look="quiet" onClick={() => onChange(month)}>
              Show the last 30 days
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
