import { useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import { useSearchParams } from "react-router";
import { Details } from "../data/details.tsx";
import { ExportMenu } from "../data/export.tsx";
import { Grid } from "../data/grid.tsx";
import { MetricTree } from "../data/metric-tree.tsx";
import { arrange, MAX_COLUMNS, sheetOf, usualShape, type Row, type Shape, type Sorting } from "../data/sheet.ts";
import { isReading } from "../dashboards/commands.ts";
import { SaveMenu } from "../dashboards/save.tsx";
import { periodOf, SeriesResult } from "../explore/result.tsx";
import { call, get, messageOf, type Answer, type Metric, type SavedQuery } from "../lib/api.ts";
import { count, duration, plural } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { useSession } from "../lib/session.tsx";
import { Button, IconButton, Problem, Segments } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { Icon } from "../ui/icons.tsx";
import { AssistantPanel, summaryOf, useAssistant, type View } from "./assistant.tsx";
import { Prompt } from "./prompt.tsx";
import { NotRunning, Page, PageHeader, useDatabase } from "./shell.tsx";

/** A command that ran, and what came back. */
type Entry = { id: number; command: string; answer?: Answer; error?: string; view?: View };
type Tab = { id: number; text: string; entry?: Entry };

/** Tabs stay until the page is closed, so that looking at something else doesn't cost their results. */
const kept = new Map<string, { tabs: Tab[]; current: number }>();
let nextId = 1;
const newTab = (text = ""): Tab => ({ id: nextId++, text });
const MOST_TABS = 12;

const load = (key: string): string[] => {
  try {
    const found: unknown = JSON.parse(localStorage.getItem(key) ?? "[]");
    return Array.isArray(found) ? found.filter((entry) => typeof entry === "string") : [];
  } catch { return []; }
};
const store = (key: string, value: string) => {
  try { localStorage.setItem(key, value); } catch { /* Then it isn't kept. */ }
};

/** Questions that make sense for the metrics this database has. */
function examplesFor(metrics: Metric[]): { name: string; command: string; isChange?: boolean }[] {
  const pick = (isTotal: boolean) => metrics.filter((metric) => metric.name.endsWith("_total") === isTotal).sort((a, b) => Number(!a.course?.length) - Number(!b.course?.length) || a.name.length - b.name.length)[0]?.name;
  const gauge = pick(false), total = pick(true);
  return [
    ...(gauge ? [
      { name: "Every point of the last hour", command: `QUERY ${gauge} -1h now` },
      { name: "The newest value of each series", command: `QUERY ${gauge} -1h now LAST 1` },
      { name: "Steps of five minutes, all together", command: `QUERY ${gauge} -6h now AVG EVERY 5m COMBINED` },
    ] : []),
    ...(total ? [{ name: "How fast a total grows, per second", command: `QUERY ${total} -1h now RATE EVERY 2m` }] : []),
    ...(metrics.length ? [{ name: "What has the most series", command: "TOP METRICS" }] : []),
    { name: "Write a point by hand", command: "WRITE test.reading now 42", isChange: true },
    { name: "The state of the server", command: "INFO" },
  ];
}

export function QueryPage() {
  const { database, databases } = useDatabase();
  useTitle(`Query ${database.name}`);
  if (database.state !== "running") return <Page><PageHeader title="Query" /><NotRunning database={database} onStarted={databases.reload} /></Page>;
  return <Workbench />;
}

function Workbench() {
  const { database, metrics } = useDatabase();
  const hasAssistant = useSession().data?.has_assistant ?? false;
  const [parameters, setParameters] = useSearchParams();
  const storage = `nova-history-${database.id}`;
  const [history, setHistory] = useState(() => load(storage));
  const [{ tabs, current }, setState] = useState(() => {
    const before = kept.get(database.id) ?? { tabs: [], current: 0 };
    // A command that came with the address is ready to run, but nothing runs without being asked.
    const asked = parameters.get("command");
    if (!asked && before.tabs.length) return before;
    const tab = newTab(asked ?? "");
    return { tabs: [...before.tabs, tab].slice(-MOST_TABS), current: tab.id };
  });
  const [isBusy, setBusy] = useState(false);
  const [isAsking, setAsking] = useState(() => {
    let isClosed = false;
    try { isClosed = localStorage.getItem("nova-assistant") === "closed"; } catch { /* Then it is open. */ }
    return !isClosed && matchMedia("(min-width: 80rem)").matches;
  });
  const input = useRef<HTMLTextAreaElement>(null);
  const known = useMemo(() => metrics.data?.metrics ?? [], [metrics.data]);
  const tab = tabs.find((tab) => tab.id === current) ?? tabs[0]!;
  const { entry } = tab;

  useEffect(() => void kept.set(database.id, { tabs, current }), [database.id, tabs, current]);
  // Otherwise coming back to this page would open the same command again.
  useEffect(() => { if (parameters.has("command")) setParameters({}, { replace: true }); }, []);
  // On a phone, the keyboard would cover what is below.
  useEffect(() => { if (matchMedia("(hover: hover)").matches) input.current?.focus(); }, [current]);

  const change = (id: number, part: Partial<Tab>) => setState((state) => ({ ...state, tabs: state.tabs.map((tab) => (tab.id === id ? { ...tab, ...part } : tab)) }));
  const open = (text = "") => {
    const tab = newTab(text);
    setState((state) => ({ tabs: [...state.tabs, tab].slice(-MOST_TABS), current: tab.id }));
    return tab.id;
  };
  const close = (id: number) => setState((state) => {
    const at = state.tabs.findIndex((tab) => tab.id === id), tabs = state.tabs.filter((tab) => tab.id !== id);
    if (!tabs.length) tabs.push(newTab());
    return { tabs, current: state.current === id ? tabs[Math.min(at, tabs.length - 1)]!.id : state.current };
  });

  const run = async (command: string, id = tab.id, view?: View) => {
    command = command.trim();
    if (!command || isBusy) return;
    setBusy(true);
    const newer = [command, ...history.filter((old) => old !== command)].slice(0, 50);
    setHistory(newer);
    store(storage, JSON.stringify(newer));
    change(id, { text: command });
    const entry: Entry = { id: nextId++, command, view };
    try { entry.answer = await call<Answer>("POST", `/databases/${database.id}/command`, { command }); } catch (error) { entry.error = messageOf(error); }
    change(id, { entry });
    setBusy(false);
    if (entry.answer) say(spoken(entry.answer));
    if (entry.answer && /^(write|batch)\b/i.test(command)) metrics.reload();
  };
  const fill = (command: string) => {
    change(tab.id, { text: command });
    input.current?.focus();
  };
  /** Runs a command that wasn't typed. What somebody typed and didn't run yet stays in its own tab. */
  const runElsewhere = (command: string, view?: View) => {
    const isFree = !tab.text.trim() || tab.text.trim() === entry?.command;
    void run(command, isFree ? tab.id : open(command), view);
  };

  const assistant = useAssistant(database.id, () => entry && summaryOf(entry.command, entry.answer, entry.error), runElsewhere);
  const showAssistant = (isOpen: boolean) => {
    setAsking(isOpen);
    store("nova-assistant", isOpen ? "open" : "closed");
  };
  const isPanelOpen = hasAssistant && isAsking;

  return (
    <div className="flex min-w-0 flex-col lg:h-svh">
      <h1 className="sr-only">Query</h1>
      <div className="flex h-12 shrink-0 items-stretch border-b border-line bg-surface">
        <div role="group" aria-label="Queries" className="scroll-x flex min-w-0 flex-1 [scrollbar-width:none]">
          {tabs.map((one) => (
            <div key={one.id} className={`group relative flex max-w-60 min-w-28 shrink-0 items-center border-r border-line pr-1 ${one === tab ? "bg-ground shadow-[inset_0_-2px_0_var(--accent)]" : "hover:bg-sunken"}`}>
              <button type="button" aria-current={one === tab || undefined} title={one.text || undefined} onClick={() => setState((state) => ({ ...state, current: one.id }))} className="flex h-full min-w-0 flex-1 items-center pl-4 text-left text-[13px] focus-visible:-outline-offset-2">
                <span className={`truncate ${one.text ? "font-mono" : "text-muted"}`}>{one.text.replace(/^query\s+/i, "") || "New query"}</span>
              </button>
              <button type="button" aria-label={`Close ${one.text || "the new query"}`} onClick={() => (close(one.id), input.current?.focus())} className={`grid size-7 shrink-0 place-items-center rounded-md text-faint hover:bg-line hover:text-ink ${one === tab ? "" : "opacity-0 group-hover:opacity-100 focus-visible:opacity-100"}`}><Icon name="close" size={14} /></button>
            </div>
          ))}
          <IconButton icon="plus" label="New query" onClick={() => open()} className="m-2 shrink-0" />
        </div>
        {hasAssistant && !isPanelOpen && <div data-tour="ask" className="flex items-center border-l border-line px-2"><Button look="quiet" size="small" icon="assistant" onClick={() => showAssistant(true)}>Ask the assistant</Button></div>}
      </div>
      <div className="flex min-h-0 flex-1">
        <MetricTree metrics={known} hasMore={metrics.data?.has_more} onChoose={(metric) => runElsewhere(`QUERY ${metric} -1h now`)} className={isPanelOpen ? "hidden 2xl:flex" : "hidden lg:flex"} />
        <div className="flex min-w-0 flex-1 flex-col">
          <div data-tour="prompt" className="px-4 pt-4 pb-3"><Prompt key={tab.id} input={input} text={tab.text} onChange={(text) => change(tab.id, { text })} onRun={(text) => void run(text)} isBusy={isBusy} history={history} databaseId={database.id} metrics={known} /></div>
          {entry?.answer ? <Result key={entry.id} databaseId={database.id} entry={entry} answer={entry.answer} onRun={(command) => void run(command)} />
            : entry?.error ? (
              <div className="space-y-3 px-4 py-2">
                <Problem>{entry.error}</Problem>
                {hasAssistant && <Button look="quiet" size="small" icon="assistant" disabled={assistant.isBusy} onClick={() => (showAssistant(true), assistant.ask("Why doesn't this command work, and what should it be?"))}>Ask the assistant to fix it</Button>}
              </div>
            ) : <Start databaseId={database.id} examples={examplesFor(known)} history={history.slice(0, 8)} onFill={fill} onRun={(command) => void run(command)} />}
        </div>
        {isPanelOpen && <AssistantPanel assistant={assistant} metrics={known} onCommand={runElsewhere} onClose={() => showAssistant(false)} />}
      </div>
    </div>
  );
}

/** What came back, in a few words. */
const spoken = (answer: Answer): string =>
  answer.kind === "series" ? `Answer: ${count(answer.series.length)} series, ${plural(answer.series.reduce((sum, series) => sum + series.points.length, 0), "point")}`
    : answer.kind === "text" ? answer.text.slice(0, 200)
    : `Answer: ${plural((answer.kind === "names" ? answer.names : answer.kind === "counts" ? answer.rows : answer.facts).length, "row")}`;

/** What can be done with an empty tab. */
function Start({ databaseId, examples, history, onFill, onRun }: { databaseId: string; examples: ReturnType<typeof examplesFor>; history: string[]; onFill: (command: string) => void; onRun: (command: string) => void }) {
  const row = "grid w-full gap-x-6 gap-y-0.5 px-4 py-2.5 text-left transition-colors hover:bg-sunken focus-visible:-outline-offset-2";
  const saved = useResource("saved", (signal) => get<SavedQuery[]>(`/databases/${databaseId}/saved`, signal));
  const [problem, setProblem] = useState<string>();
  const forget = async (id: string) => {
    setProblem(undefined);
    try { await call("DELETE", `/databases/${databaseId}/saved/${id}`); say("Removed"); } catch (error) { setProblem(messageOf(error)); }
    saved.reload();
  };
  return (
    <div className="min-h-0 flex-1 space-y-8 overflow-y-auto px-4 pt-4 pb-10">
      {Boolean(saved.data?.length) && (
        <section className="@container">
          <h2 className="title mb-2.5 px-1 text-[15px]">Saved</h2>
          <ul className="overflow-hidden rounded-xl border border-line bg-surface">
            {saved.data!.map(({ id, name, command }) => (
              <li key={id} className="flex items-center border-t border-line first:border-0">
                <button type="button" onClick={() => onRun(command)} className={`${row} min-w-0 flex-1 @2xl:grid-cols-[16rem_minmax(0,1fr)]`}><span className="truncate text-sm font-semibold">{name}</span><code className="truncate font-mono text-[13px]"><Command>{command}</Command></code></button>
                <IconButton icon="trash" label={`Remove ${name}`} onClick={() => forget(id)} className="mr-2 shrink-0" />
              </li>
            ))}
          </ul>
          {problem && <div className="mt-3"><Problem>{problem}</Problem></div>}
        </section>
      )}
      <section className="@container">
        <h2 className="title mb-2.5 px-1 text-[15px]">Try one</h2>
        <ul className="overflow-hidden rounded-xl border border-line bg-surface">
          {examples.map(({ name, command, isChange }) => (
            <li key={command} className="border-t border-line first:border-0">
              <button type="button" onClick={() => (isChange ? onFill(command) : onRun(command))} className={`${row} @2xl:grid-cols-[16rem_minmax(0,1fr)]`}><span className="text-sm text-muted">{name}</span><code className="truncate font-mono text-[13px]"><Command>{command}</Command></code></button>
            </li>
          ))}
        </ul>
      </section>
      {history.length > 0 && (
        <section>
          <h2 className="title mb-2.5 px-1 text-[15px]">Earlier</h2>
          <ul className="overflow-hidden rounded-xl border border-line bg-surface">
            {history.map((command) => <li key={command} className="border-t border-line first:border-0"><button type="button" onClick={() => onFill(command)} className={row}><code className="truncate font-mono text-[13px]"><Command>{command}</Command></code></button></li>)}
          </ul>
        </section>
      )}
    </div>
  );
}

/** The command for the part of a list after its last name. */
function nextPart(command: string, last: string): string {
  const [, beginning = command, limit = ""] = command.match(/^(.*?)(?:\s+AFTER\s+.*?)?(\s+LIMIT\s+\d+)?$/is) ?? [];
  const name = /^[\w.:-]+(\{.*\})?$/s.test(last) ? last : `"${last.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;
  return `${beginning} AFTER ${name}${limit}`;
}

/** The period to draw: what was asked for, unless it is so much longer that the points would be a dot. */
function periodFor(answer: Extract<Answer, { kind: "series" }>): [number, number] {
  let first = Infinity, last = -Infinity;
  for (const { points } of answer.series) for (const [time] of points) (first = Math.min(first, time), last = Math.max(last, time));
  const asked = periodOf(answer.command);
  return asked && asked[1] - asked[0] <= (last - first) * 8 ? [Math.max(asked[0], 0), asked[1]] : [first, last];
}

function Result({ databaseId, entry, answer, onRun }: { databaseId: string; entry: Entry; answer: Answer; onRun: (command: string) => void }) {
  // One value for each series isn't a course, so there is nothing to draw.
  const canDraw = answer.kind === "series" && answer.series.some((series) => series.points.length > 1);
  const [view, setView] = useState<View>(canDraw && entry.view === "chart" ? "chart" : "table");
  const [shape, setShape] = useState<Shape>(() => usualShape(answer));
  const [filter, setFilter] = useState("");
  const [sorting, setSorting] = useState<Sorting>();
  const [selected, setSelected] = useState<Row>();
  const typed = useDeferredValue(filter);
  const sheet = useMemo(() => sheetOf(answer, shape), [answer, shape]);
  const rows = useMemo(() => arrange(sheet, typed, sorting), [sheet, typed, sorting]);
  const filled = answer.kind === "series" ? answer.series.filter((series) => series.points.length).length : 0;
  const reshape = (shape: Shape) => {
    setShape(shape);
    setSorting(undefined);
    setSelected(undefined);
  };
  if (!sheet.rows.length) return <p className="px-5 py-3 text-sm text-muted">{answer.kind === "series" ? "No points match." : "There are none."} <span className="figures">({duration(answer.took_us)})</span></p>;
  if (answer.kind === "text") return <div className="flex items-baseline gap-4 px-5 py-3"><pre className="min-w-0 flex-1 font-mono text-[13px] break-words whitespace-pre-wrap">{answer.text}</pre><span className="figures text-[13px] text-muted">{duration(answer.took_us)}</span></div>;
  return (
    <section aria-label="Result" className="flex min-h-0 flex-1 flex-col border-t border-line">
      <div className="flex flex-wrap items-center gap-2 bg-surface px-4 py-2">
        {canDraw && <Segments label="Show as" options={[["table", "Table"], ["chart", "Chart"]]} value={view} onChange={setView} />}
        {view === "table" && filled > 1 && <Segments label="Arrange" options={[["long", "Row for each point"], ["wide", "Column for each series"]]} value={shape} onChange={reshape} />}
        <div className="ml-auto flex min-w-0 items-center gap-2">
          {view === "table" && sheet.rows.length > 5 && (
            <label className="relative block min-w-0"><Icon name="search" size={15} className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint" /><input type="search" value={filter} onChange={(event) => setFilter(event.target.value)} aria-label="Find in the rows" placeholder="Find in the rows" className="h-8 w-44 max-w-full rounded-md border border-line-strong bg-surface pr-2 pl-8 text-[13px] outline-offset-0 placeholder:text-faint" /></label>
          )}
          {isReading(entry.command) && <SaveMenu database={databaseId} command={entry.command} />}
          <ExportMenu name={entry.command} sheet={sheet} rows={rows} />
        </div>
      </div>
      {view === "chart" && answer.kind === "series"
        ? <div className="min-h-0 flex-1 overflow-y-auto border-t border-line bg-surface p-4"><Chart answer={answer} subject={entry.command} /></div>
        : <Grid columns={sheet.columns} rows={rows} label={`Result of ${entry.command}`} sorting={sorting} onSort={setSorting} selected={selected} onSelect={setSelected} className="h-[60svh] border-t border-line lg:h-auto lg:min-h-0 lg:flex-1" />}
      {view === "table" && selected && <Details row={selected} columns={sheet.columns} isStored={sheet.isStored} onClose={() => setSelected(undefined)} />}
      <footer className="figures flex min-h-9 shrink-0 flex-wrap items-center gap-x-4 border-t border-line bg-surface px-4 py-1.5 text-[13px] text-muted">
        <span role="status"><b className="font-semibold text-ink">{rows.length === sheet.rows.length ? plural(rows.length, "row") : `${count(rows.length)} of ${plural(sheet.rows.length, "row")}`}</b></span>
        {filled > 0 && <span>{shape === "wide" && filled > MAX_COLUMNS ? `The first ${MAX_COLUMNS} of ${count(filled)} series` : plural(filled, "series", "series")}</span>}
        <span>{duration(answer.took_us)}</span>
        {answer.kind === "names" && answer.has_more && <Button look="bare" size="small" onClick={() => onRun(nextPart(entry.command, answer.names.at(-1)!))}>Show the next ones</Button>}
      </footer>
    </section>
  );
}

function Chart({ answer, subject }: { answer: Extract<Answer, { kind: "series" }>; subject: string }) {
  const [from, to] = useMemo(() => periodFor(answer), [answer]);
  return <SeriesResult answer={answer} from={from} to={to} subject={subject} height={380} label={`Chart of ${subject}`} isChartOnly />;
}
