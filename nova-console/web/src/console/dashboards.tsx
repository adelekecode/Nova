import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import {
  Link,
  Navigate,
  useNavigate,
  useParams,
  useSearchParams,
} from "react-router";
import { AnswerView } from "../dashboards/chart.tsx";
import { ChartForm } from "../dashboards/chart-form.tsx";
import { firstCharts } from "../dashboards/commands.ts";
import { Designer } from "../dashboards/designer.tsx";
import {
  call,
  get,
  messageOf,
  type Chart,
  type ChartAnswer,
  type Dashboard,
} from "../lib/api.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { useSession } from "../lib/session.tsx";
import {
  Button,
  Dialog,
  Field,
  Menu,
  menuItem,
  Problem,
  Segments,
} from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import {
  ChartSpace,
  NotRunning,
  Page,
  PageHeader,
  useDatabase,
  Waiting,
} from "./shell.tsx";

/** The periods to choose from, and how often their charts are asked again. */
const PERIODS = [
  ["", "As saved"],
  ["1h", "Hour"],
  ["24h", "Day"],
  ["7d", "Week"],
  ["30d", "Month"],
] as const;
type Period = (typeof PERIODS)[number][0];
const REFRESH: Record<Period, number> = {
  "": 10_000,
  "1h": 10_000,
  "24h": 30_000,
  "7d": 60_000,
  "30d": 60_000,
};

type Dashboards = {
  list: Dashboard[];
  show: (list: Dashboard[]) => void;
  reload: () => void;
  make: (name: string, charts: Chart[]) => Promise<void>;
};

/** Charts that stay together and up to date. */
export function DashboardsPage() {
  const { database, databases } = useDatabase();
  const { dashboard: id } = useParams();
  const navigate = useNavigate();
  const dashboards = useResource("dashboards", (signal) =>
    get<Dashboard[]>(`/databases/${database.id}/dashboards`, signal),
  );
  const storage = `nova-dashboard-${database.id}`;
  // What was just changed is shown at once, until the server has sent the new list.
  const [changed, setChanged] = useState<Dashboard[]>();
  useEffect(() => setChanged(undefined), [dashboards.data]);
  const list = changed ?? dashboards.data,
    current = list?.find((dashboard) => dashboard.id === id);
  useTitle(
    current
      ? `${current.name} · ${database.name}`
      : `Dashboards of ${database.name}`,
  );
  useEffect(() => {
    if (current)
      try {
        localStorage.setItem(storage, current.id);
      } catch {
        /* Then the first one opens next time. */
      }
  }, [current?.id, storage]);

  if (database.state !== "running")
    return (
      <Page>
        <PageHeader title="Dashboards" />
        <NotRunning database={database} onStarted={databases.reload} />
      </Page>
    );
  if (!list)
    return (
      <Page>
        {dashboards.error ? (
          <Problem onRetry={dashboards.reload}>
            {messageOf(dashboards.error)}
          </Problem>
        ) : (
          <Waiting />
        )}
      </Page>
    );
  const all: Dashboards = {
    list,
    show: setChanged,
    reload: dashboards.reload,
    make: async (name, charts) => {
      const { id } = await call<{ id: string }>(
        "POST",
        `/databases/${database.id}/dashboards`,
        { name, charts },
      );
      setChanged([...list, { id, name, charts }]);
      dashboards.reload();
      navigate(`/app/${database.id}/dashboards/${id}`);
    },
  };
  if (current)
    return <Board key={current.id} dashboard={current} dashboards={all} />;
  if (list.length) {
    let last: string | null = null;
    try {
      last = localStorage.getItem(storage);
    } catch {
      /* Then the first one. */
    }
    return (
      <Navigate
        to={`/app/${database.id}/dashboards/${(list.find((dashboard) => dashboard.id === last) ?? list[0]!).id}`}
        replace
      />
    );
  }
  return <Empty dashboards={all} />;
}

function Empty({ dashboards }: { dashboards: Dashboards }) {
  const { database, metrics } = useDatabase();
  const known = metrics.data?.metrics ?? [];
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [isDesigning, setDesigning] = useState(false);
  const session = useSession().data;
  const hasAssistant = session?.has_assistant ?? false;
  const make = async (charts: Chart[]) => {
    setBusy(true);
    setError(undefined);
    try {
      await dashboards.make("My dashboard", charts);
    } catch (error) {
      (setError(error), setBusy(false));
    }
  };
  return (
    <div className="flex min-w-0 items-start">
      <div className="min-w-0 flex-1">
        <Page>
          <PageHeader title="Dashboards" />
          <section
            data-tour="dashboards-start"
            className="rounded-xl border border-line bg-surface p-6 sm:p-9"
          >
            <div className="max-w-xl">
              <h2 className="display-small text-3xl">
                Keep the charts you look at together
              </h2>
              <p className="mt-4 text-muted">
                A dashboard is a page of charts and numbers that update by
                themselves. Start with one for the metrics you have, and change
                it as you like.
              </p>
              <div className="mt-7 flex flex-wrap gap-2">
                {hasAssistant && known.length > 0 && (
                  <Button icon="assistant" onClick={() => setDesigning(true)}>
                    Describe it to the AI
                  </Button>
                )}
                {known.length > 0 && (
                  <Button
                    look={hasAssistant ? "quiet" : "main"}
                    isBusy={isBusy}
                    onClick={() => make(firstCharts(known))}
                  >
                    Make one from my metrics
                  </Button>
                )}
                <Button
                  look={known.length ? "quiet" : "main"}
                  disabled={isBusy}
                  onClick={() => make([])}
                >
                  Start empty
                </Button>
              </div>
              <p className="mt-5 text-[13px] text-muted">
                On the pages Explore and Query, "Save" adds what you see to a
                dashboard.
              </p>
              {Boolean(error) && (
                <div className="mt-5">
                  <Problem>{messageOf(error)}</Problem>
                </div>
              )}
            </div>
          </section>
        </Page>
      </div>
      {isDesigning && (
        <Designer
          database={database.id}
          metrics={known}
          room={session?.limits.charts ?? 0}
          onAdd={(charts, name) => dashboards.make(name, charts)}
          onClose={() => setDesigning(false)}
        />
      )}
    </div>
  );
}

type Editing =
  | { kind: "new" }
  | { kind: "chart"; index: number }
  | { kind: "name" }
  | { kind: "delete" }
  | { kind: "more" };

function Board({
  dashboard,
  dashboards,
}: {
  dashboard: Dashboard;
  dashboards: Dashboards;
}) {
  const { database, metrics } = useDatabase();
  const limits = useSession().data!.limits;
  const navigate = useNavigate();
  const [parameters, setParameters] = useSearchParams();
  const asked = parameters.get("range") ?? "";
  const period = PERIODS.find(([name]) => name === asked)?.[0] ?? "";
  const path = `/databases/${database.id}/dashboards/${dashboard.id}`;
  const { charts } = dashboard;
  const [editing, setEditing] = useState<Editing>();
  const [error, setError] = useState<unknown>();
  const [isDesigning, setDesigning] = useState(false);
  const hasAssistant = useSession().data?.has_assistant ?? false;
  const answers = useResource(
    charts.length
      ? `${charts
          .map((chart) => chart.command)
          .sort()
          .join("\n")}\n${period}`
      : null,
    (signal) =>
      get<ChartAnswer[]>(
        `${path}/answers${period && `?range=${period}`}`,
        signal,
      ),
    REFRESH[period],
  );
  // Charts can move, so an answer is found by its query and not by its place.
  const byCommand = useMemo(
    () => new Map(answers.data?.map((answer) => [answer.command, answer])),
    [answers.data],
  );
  const close = () => setEditing(undefined);
  const board = useRef<HTMLDivElement>(null);

  const show = (next: Partial<Dashboard>) =>
    dashboards.show(
      dashboards.list.map((one) =>
        one.id === dashboard.id ? { ...one, ...next } : one,
      ),
    );
  const change = async (next: Partial<Dashboard>, said = "Saved") => {
    const { name, charts } = { ...dashboard, ...next };
    await call("PUT", path, { name, charts });
    show({ name, charts });
    say(said);
    dashboards.reload();
  };
  /** For changes that have no form which could show a problem. */
  const changeNow = async (charts: Chart[], said?: string) => {
    setError(undefined);
    show({ charts });
    try {
      await change({ charts }, said);
    } catch (error) {
      (setError(error), show(dashboard));
    }
  };
  const move = (index: number, by: -1 | 1) => {
    const next = [...charts];
    const [chart] = next.splice(index, 1);
    next.splice(index + by, 0, chart!);
    void changeNow(
      next,
      `${chart!.title} is chart ${index + by + 1} of ${next.length} now`,
    );
    // Its menu moves with it, and so does whoever uses it.
    setTimeout(() =>
      board.current
        ?.querySelectorAll<HTMLElement>(":scope > section summary")
        [index + by]?.focus(),
    );
  };
  const replace = (index: number, chart: Chart) =>
    charts.map((old, at) => (at === index ? chart : old));
  const remove = async () => {
    await call("DELETE", path);
    say(`${dashboard.name} is deleted`);
    dashboards.show(dashboards.list.filter((one) => one.id !== dashboard.id));
    navigate(`/app/${database.id}/dashboards`, { replace: true });
    dashboards.reload();
  };
  const isFull = charts.length >= limits.charts;

  return (
    <div className="flex min-w-0 items-start">
      <div className="min-w-0 flex-1">
        <Page className="max-w-[1500px]!">
          <header className="mb-6 flex flex-wrap items-center justify-between gap-x-6 gap-y-4">
            <Menu
              label="Choose a dashboard"
              button={
                <span className="-ml-2 flex max-w-[80vw] items-center gap-2 rounded-md px-2 py-1 hover:bg-sunken">
                  <h1 className="display-small truncate text-[1.75rem]">
                    {dashboard.name}
                  </h1>
                  <Icon name="down" className="mt-1 text-faint" />
                </span>
              }
            >
              <div className="w-72 max-w-[80vw]">
                {dashboards.list.map((one) => (
                  <Link
                    key={one.id}
                    to={`/app/${database.id}/dashboards/${one.id}`}
                    className={menuItem}
                    aria-current={one.id === dashboard.id || undefined}
                  >
                    <span className="min-w-0 flex-1 truncate">{one.name}</span>
                    {one.id === dashboard.id && (
                      <Icon name="check" size={16} className="text-accent" />
                    )}
                  </Link>
                ))}
                <div className="my-1 border-t border-line" />
                <button
                  type="button"
                  className={menuItem}
                  onClick={() => setEditing({ kind: "more" })}
                  disabled={dashboards.list.length >= limits.dashboards}
                >
                  <Icon name="plus" size={16} />
                  {dashboards.list.length >= limits.dashboards
                    ? `All ${limits.dashboards} dashboards are in use`
                    : "New dashboard"}
                </button>
              </div>
            </Menu>
            <div className="flex flex-wrap items-center gap-2">
              <span data-tour="period">
                <Segments
                  label="Period"
                  options={PERIODS}
                  value={period}
                  onChange={(range) =>
                    setParameters(range ? { range } : {}, { replace: true })
                  }
                />
              </span>
              {hasAssistant && (
                <Button
                  size="small"
                  look="quiet"
                  icon="assistant"
                  data-tour="designer"
                  onClick={() => setDesigning(true)}
                  disabled={isDesigning}
                >
                  Design with AI
                </Button>
              )}
              <Button
                size="small"
                icon="plus"
                data-tour="add-chart"
                onClick={() => setEditing({ kind: "new" })}
                disabled={isFull}
                title={
                  isFull
                    ? `A dashboard has at most ${limits.charts} charts.`
                    : undefined
                }
              >
                Add a chart
              </Button>
              <Menu
                label="More"
                align="right"
                button={
                  <span
                    title="More"
                    className="grid size-8 place-items-center rounded-md text-muted hover:bg-sunken hover:text-ink"
                  >
                    <Icon name="more" strokeWidth={2.5} />
                  </span>
                }
              >
                <button
                  type="button"
                  className={menuItem}
                  onClick={() => setEditing({ kind: "name" })}
                >
                  <Icon name="settings" />
                  Rename
                </button>
                <button
                  type="button"
                  className={`${menuItem} text-danger`}
                  onClick={() => setEditing({ kind: "delete" })}
                >
                  <Icon name="trash" />
                  Delete the dashboard
                </button>
              </Menu>
            </div>
          </header>

          {Boolean(error ?? answers.error) && (
            <div className="mb-5">
              <Problem onRetry={answers.reload}>
                {messageOf(error ?? answers.error)}
                {!error && answers.data && " What you see may be old."}
              </Problem>
            </div>
          )}

          {charts.length ? (
            <div
              ref={board}
              data-tour="charts"
              className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4"
            >
              {charts.map((chart, index) => (
                <Card
                  key={`${index} ${chart.command}`}
                  chart={chart}
                  found={byCommand.get(chart.command)}
                  isFailing={Boolean(answers.error) && !answers.data}
                  database={database.id}
                  isFirst={!index}
                  isLast={index === charts.length - 1}
                  onEdit={() => setEditing({ kind: "chart", index })}
                  onMove={(by) => move(index, by)}
                  onWidth={() =>
                    changeNow(
                      replace(index, { ...chart, is_wide: !chart.is_wide }),
                    )
                  }
                  onRemove={() =>
                    changeNow(
                      charts.filter((_, at) => at !== index),
                      `${chart.title} is removed`,
                    )
                  }
                />
              ))}
            </div>
          ) : (
            <button
              type="button"
              onClick={() => setEditing({ kind: "new" })}
              className="grid w-full place-items-center gap-3 rounded-xl border border-dashed border-line-strong px-6 py-20 text-center transition-colors hover:bg-surface"
            >
              <Icon name="dashboards" size={28} className="text-faint" />
              <span>
                <b className="title block text-lg">Add the first chart</b>
                <span className="mt-1 block text-sm text-muted">
                  Choose a metric, or write a query.
                </span>
              </span>
            </button>
          )}

          <Dialog
            title={
              editing?.kind === "chart" ? "Change the chart" : "Add a chart"
            }
            isWide
            isOpen={editing?.kind === "new" || editing?.kind === "chart"}
            onClose={close}
          >
            {editing && (
              <ChartForm
                database={database.id}
                metrics={metrics.data?.metrics ?? []}
                chart={
                  editing.kind === "chart" ? charts[editing.index] : undefined
                }
                onClose={close}
                onSave={async (chart) => (
                  await change({
                    charts:
                      editing.kind === "chart"
                        ? replace(editing.index, chart)
                        : [...charts, chart],
                  }),
                  close()
                )}
              />
            )}
          </Dialog>
          <Dialog
            title="Rename the dashboard"
            isOpen={editing?.kind === "name"}
            onClose={close}
          >
            <NameForm
              first={dashboard.name}
              button="Save"
              onClose={close}
              onSave={async (name) => (await change({ name }), close())}
            />
          </Dialog>
          <Dialog
            title="New dashboard"
            isOpen={editing?.kind === "more"}
            onClose={close}
          >
            <NameForm
              first=""
              button="Create"
              onClose={close}
              onSave={(name) => dashboards.make(name, [])}
            />
          </Dialog>
          <Dialog
            title="Delete the dashboard"
            isOpen={editing?.kind === "delete"}
            onClose={close}
          >
            <DeleteForm
              name={dashboard.name}
              onClose={close}
              onDelete={remove}
            />
          </Dialog>
        </Page>
      </div>
      {isDesigning && (
        <Designer
          database={database.id}
          metrics={metrics.data?.metrics ?? []}
          charts={charts}
          room={limits.charts - charts.length}
          onAdd={(added) => change({ charts: [...charts, ...added] })}
          onClose={() => setDesigning(false)}
        />
      )}
    </div>
  );
}

type CardProps = {
  chart: Chart;
  found?: ChartAnswer;
  isFailing: boolean;
  database: string;
  isFirst: boolean;
  isLast: boolean;
  onEdit: () => void;
  onMove: (by: -1 | 1) => void;
  onWidth: () => void;
  onRemove: () => void;
};

function Card({
  chart,
  found,
  isFailing,
  database,
  isFirst,
  isLast,
  onEdit,
  onMove,
  onWidth,
  onRemove,
}: CardProps) {
  const isNumber = chart.view === "number";
  const width = isNumber
    ? chart.is_wide
      ? "sm:col-span-2"
      : ""
    : chart.is_wide
      ? "sm:col-span-2 xl:col-span-4"
      : "sm:col-span-2";
  return (
    <section
      aria-label={chart.title}
      className={`min-w-0 rounded-xl border border-line bg-surface p-4 sm:p-5 ${width}`}
    >
      <div className="mb-3 flex items-start justify-between gap-3">
        <h2
          className="title min-w-0 truncate text-[15px] leading-8"
          title={chart.title}
        >
          {chart.title}
        </h2>
        <Menu
          label={`More about ${chart.title}`}
          align="right"
          button={
            <span className="grid size-8 place-items-center rounded-md text-faint hover:bg-sunken hover:text-ink">
              <Icon name="more" strokeWidth={2.5} />
            </span>
          }
        >
          <button type="button" className={menuItem} onClick={onEdit}>
            <Icon name="settings" />
            Change
          </button>
          <Link
            to={`/app/${database}/query?command=${encodeURIComponent(chart.command)}`}
            className={menuItem}
          >
            <Icon name="query" />
            Open in Query
          </Link>
          <div className="my-1 border-t border-line" />
          <button type="button" className={menuItem} onClick={onWidth}>
            <Icon name="table" />
            {chart.is_wide ? "Make it narrower" : "Make it wider"}
          </button>
          {!isFirst && (
            <button
              type="button"
              className={menuItem}
              onClick={() => onMove(-1)}
            >
              <Icon name="up" />
              Move forward
            </button>
          )}
          {!isLast && (
            <button
              type="button"
              className={menuItem}
              onClick={() => onMove(1)}
            >
              <Icon name="up" className="rotate-180" />
              Move back
            </button>
          )}
          <div className="my-1 border-t border-line" />
          <button
            type="button"
            className={`${menuItem} text-danger`}
            onClick={onRemove}
          >
            <Icon name="trash" />
            Remove
          </button>
        </Menu>
      </div>
      {found?.answer ? (
        <AnswerView
          answer={found.answer}
          also={found.also}
          view={chart.view}
          title={chart.title}
          isWide={chart.is_wide}
        />
      ) : found?.error ? (
        <Problem>{found.error}</Problem>
      ) : (
        !isFailing && <ChartSpace height={isNumber ? 120 : 260} />
      )}
    </section>
  );
}

function NameForm({
  first,
  button,
  onSave,
  onClose,
}: {
  first: string;
  button: string;
  onSave: (name: string) => Promise<void>;
  onClose: () => void;
}) {
  const [name, setName] = useState(first);
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const save = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      await onSave(name.trim());
    } catch (error) {
      (setError(error), setBusy(false));
    }
  };
  return (
    <form onSubmit={save} className="space-y-5">
      <Field
        label="Name"
        value={name}
        onChange={(event) => setName(event.target.value)}
        maxLength={60}
        required
        autoComplete="off"
      />
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
      <div className="flex justify-end gap-2">
        <Button look="quiet" onClick={onClose}>
          Cancel
        </Button>
        <Button type="submit" isBusy={isBusy}>
          {button}
        </Button>
      </div>
    </form>
  );
}

function DeleteForm({
  name,
  onDelete,
  onClose,
}: {
  name: string;
  onDelete: () => Promise<void>;
  onClose: () => void;
}) {
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const remove = async () => {
    setBusy(true);
    try {
      await onDelete();
    } catch (error) {
      (setError(error), setBusy(false));
    }
  };
  return (
    <div className="space-y-5">
      <p className="text-muted">
        <b className="font-semibold text-ink">{name}</b> and its charts are
        removed for good. The points they show stay in the database.
      </p>
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
      <div className="flex justify-end gap-2">
        <Button look="quiet" onClick={onClose}>
          Keep it
        </Button>
        <Button look="danger" isBusy={isBusy} onClick={remove}>
          Delete it
        </Button>
      </div>
    </div>
  );
}
