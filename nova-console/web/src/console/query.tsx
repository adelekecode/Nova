import { useEffect, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router";
import { nameOf, periodOf, SeriesResult } from "../explore/result.tsx";
import { call, get, messageOf, type Answer, type Label, type Metric } from "../lib/api.ts";
import { bytes, count, duration, moment, value } from "../lib/format.ts";
import { useTitle } from "../lib/hooks.ts";
import { Button, CopyButton, IconButton, Problem } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { complete, metricIn } from "./complete.ts";
import { NotRunning, Page, PageHeader, useDatabase } from "./shell.tsx";

type Entry = { id: number; command: string; answer?: Answer; error?: string };

/** Answers stay until the page is closed, so that looking at something else doesn't cost them. */
const kept = new Map<string, Entry[]>();
let nextId = 1;

const load = (key: string): string[] => {
  try {
    const found: unknown = JSON.parse(localStorage.getItem(key) ?? "[]");
    return Array.isArray(found) ? found.filter((entry) => typeof entry === "string") : [];
  } catch { return []; }
};

/** Questions that make sense for the metrics this database has. */
function examplesFor(metrics: Metric[]): { name: string; command: string; isChange?: boolean }[] {
  const pick = (isTotal: boolean) => metrics.filter((metric) => metric.name.endsWith("_total") === isTotal).sort((a, b) => Number(!a.course?.length) - Number(!b.course?.length) || a.name.length - b.name.length)[0]?.name;
  const gauge = pick(false), total = pick(true);
  return [
    ...(gauge ? [
      { name: "The newest value of each series", command: `QUERY ${gauge} -1h now LAST 1` },
      { name: "Steps of five minutes, all together", command: `QUERY ${gauge} -6h now AVG EVERY 5m COMBINED` },
    ] : []),
    ...(total ? [{ name: "How fast a total grows, per second", command: `QUERY ${total} -1h now RATE EVERY 2m` }] : []),
    ...(metrics.length ? [{ name: "All metrics", command: "LIST METRICS" }, { name: "What has the most series", command: "TOP METRICS" }] : []),
    ...(gauge ? [{ name: "What a query costs", command: `EXPLAIN QUERY ${gauge} -1h now AVG` }] : []),
    { name: "Write a point by hand", command: "WRITE test.reading now 42", isChange: true },
    { name: "The state of the server", command: "INFO" },
  ];
}

export function QueryPage() {
  const { database, databases } = useDatabase();
  useTitle(`Query ${database.name}`);
  if (database.state !== "running") return <Page><PageHeader title="Query" /><NotRunning database={database} onStarted={databases.reload} /></Page>;
  return <Terminal />;
}

function Terminal() {
  const { database, metrics } = useDatabase();
  const [parameters] = useSearchParams();
  const storage = `nova-history-${database.id}`;
  const [history, setHistory] = useState(() => load(storage));
  // A command that came with the address is ready to run, but nothing runs without being asked.
  const [text, setText] = useState(parameters.get("command") ?? "");
  const [entries, setEntries] = useState<Entry[]>(() => kept.get(database.id) ?? []);
  const [isBusy, setBusy] = useState(false);
  const input = useRef<HTMLTextAreaElement>(null);
  const known = useMemo(() => metrics.data?.metrics ?? [], [metrics.data]);
  // On a phone, the keyboard would cover what is below.
  useEffect(() => { if (matchMedia("(hover: hover)").matches) input.current?.focus(); }, []);
  useEffect(() => void kept.set(database.id, entries), [database.id, entries]);

  const run = async (command: string) => {
    command = command.trim();
    if (!command || isBusy) return;
    setBusy(true);
    setText(command);
    const newer = [command, ...history.filter((old) => old !== command)].slice(0, 50);
    setHistory(newer);
    try { localStorage.setItem(storage, JSON.stringify(newer)); } catch { /* Then it isn't kept. */ }
    const entry: Entry = { id: nextId++, command };
    try { entry.answer = await call<Answer>("POST", `/databases/${database.id}/command`, { command }); } catch (error) { entry.error = messageOf(error); }
    setEntries((entries) => [entry, ...entries].slice(0, 20));
    setBusy(false);
    if (entry.answer && /^(write|batch)\b/i.test(command)) metrics.reload();
    input.current?.select();
  };
  const fill = (command: string) => {
    setText(command);
    input.current?.focus();
  };

  const row = "grid w-full gap-x-6 gap-y-1 px-5 py-3 text-left transition-colors hover:bg-sunken focus-visible:-outline-offset-2";
  const earlier = history.filter((command) => !entries.some((entry) => entry.command === command)).slice(0, 5);
  return (
    <Page>
      <PageHeader title="Query" />
      <Prompt input={input} text={text} onChange={setText} onRun={run} isBusy={isBusy} history={history} databaseId={database.id} metrics={known} />

      <div className="mt-7 space-y-4" aria-live="polite">
        {entries.map((entry) => (
          <article key={entry.id} aria-label={entry.command} className="arrive rounded-xl border border-line bg-surface">
            <header className="flex items-center gap-1 border-b border-line py-2 pr-2 pl-5">
              <code className="scroll-x mr-2 min-w-0 flex-1 py-1 font-mono text-[13px] whitespace-nowrap"><Command>{entry.command}</Command></code>
              {entry.answer && <span className="figures mr-1 text-[13px] whitespace-nowrap text-muted max-sm:hidden">{duration(entry.answer.took_us)}</span>}
              <IconButton icon="play" label="Run again" disabled={isBusy} onClick={() => run(entry.command)} />
              <span className="max-sm:hidden"><CopyButton text={entry.command} look="icon" label="Copy the command" /></span>
              <IconButton icon="close" label="Remove" onClick={() => setEntries((entries) => entries.filter((other) => other !== entry))} />
            </header>
            <div className="p-5">{entry.error ? <Problem>{entry.error}</Problem> : entry.answer && <Result answer={entry.answer} typed={entry.command} onRun={run} />}</div>
          </article>
        ))}
      </div>

      {earlier.length > 0 && (
        <section className={entries.length ? "mt-10" : ""}>
          <h2 className="title mb-3 px-1 text-lg">Earlier</h2>
          <ul className="overflow-hidden rounded-xl border border-line bg-surface">
            {earlier.map((command) => (
              <li key={command} className="border-t border-line first:border-0">
                <button type="button" onClick={() => fill(command)} className={row}><code className="truncate font-mono text-[13px]"><Command>{command}</Command></code></button>
              </li>
            ))}
          </ul>
        </section>
      )}
      <section className={entries.length || earlier.length ? "mt-10" : ""}>
        <h2 className="title mb-3 px-1 text-lg">Try one</h2>
        <ul className="overflow-hidden rounded-xl border border-line bg-surface">
          {examplesFor(known).map(({ name, command, isChange }) => (
            <li key={command} className="border-t border-line first:border-0">
              <button type="button" onClick={() => (isChange ? fill(command) : run(command))} className={`${row} md:grid-cols-[17rem_minmax(0,1fr)]`}>
                <span className="text-sm text-muted">{name}</span>
                <code className="truncate font-mono text-[13px]"><Command>{command}</Command></code>
              </button>
            </li>
          ))}
        </ul>
      </section>
    </Page>
  );
}

type PromptProps = { input: React.RefObject<HTMLTextAreaElement | null>; text: string; onChange: (text: string) => void; onRun: (text: string) => void; isBusy: boolean; history: string[]; databaseId: string; metrics: Metric[] };

/** The line to type in, with colors, earlier commands, and what can come next. */
function Prompt({ input, text, onChange, onRun, isBusy, history, databaseId, metrics }: PromptProps) {
  const [cursor, setCursor] = useState(text.length);
  const [back, setBack] = useState(-1);
  const [isOpen, setOpen] = useState(false);
  /** The offer that the arrow keys went to. Until then, Enter runs the command. */
  const [chosen, setChosen] = useState(-1);
  const [labels, setLabels] = useState<Record<string, Label[]>>({});
  const asked = useRef(new Set<string>()), moved = useRef<number>(undefined);
  const mark = useRef<HTMLSpanElement>(null), list = useRef<HTMLUListElement>(null);
  const [place, setPlace] = useState({ left: 0, top: 0 });

  const names = useMemo(() => metrics.map((metric) => metric.name), [metrics]);
  const before = text.slice(0, cursor);
  const { start, offers, hint } = useMemo(() => complete(before, { metrics: names, labelsOf: (metric) => labels[metric] ?? [] }), [before, names, labels]);
  const isOffering = isOpen && offers.length > 0;
  const active = Math.min(Math.max(chosen, 0), offers.length - 1);

  // The labels of a metric are asked for once, as soon as it is clear which one is meant.
  const metric = metricIn(before, names);
  useEffect(() => {
    if (!metric || asked.current.has(metric)) return;
    asked.current.add(metric);
    get<Label[]>(`/databases/${databaseId}/metrics/${encodeURIComponent(metric)}/labels`).then((found) => setLabels((labels) => ({ ...labels, [metric]: found })), () => asked.current.delete(metric));
  }, [metric, databaseId]);

  useLayoutEffect(() => {
    if (isOffering && mark.current) setPlace({ left: mark.current.offsetLeft, top: mark.current.offsetTop + mark.current.offsetHeight });
  }, [isOffering, start, text]);
  useEffect(() => { if (isOffering) list.current?.children[active]?.scrollIntoView({ block: "nearest" }); }, [isOffering, active]);

  const change = (text: string, cursor: number, isOpen: boolean) => {
    onChange(text);
    setCursor(cursor);
    setOpen(isOpen);
    setChosen(-1);
  };
  /** Replaces what is typed. Then the cursor has to be put where it belongs. */
  const replace = (text: string, cursor: number, isOpen: boolean) => {
    moved.current = cursor;
    change(text, cursor, isOpen);
  };
  useLayoutEffect(() => {
    if (moved.current !== undefined) input.current?.setSelectionRange(moved.current, moved.current);
    moved.current = undefined;
  }, [text, input]);
  const accept = (index: number) => {
    const offer = offers[index];
    if (!offer) return;
    // Names can go on with conditions, and everything else is a whole word.
    const isWord = !names.includes(offer.text) && /[\w]$/.test(offer.text);
    const end = text.slice(cursor);
    const added = offer.text + (isWord && !end.startsWith(" ") ? " " : "");
    replace(text.slice(0, start) + added + end, start + added.length, true);
    setBack(-1);
    input.current?.focus();
  };
  const run = () => {
    setOpen(false);
    setBack(-1);
    onRun(text);
  };

  const press = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.nativeEvent.isComposing) return;
    const step = { ArrowUp: -1, ArrowDown: 1 }[event.key];
    if (event.key === "Enter") {
      event.preventDefault();
      if (isOffering && chosen >= 0) accept(active);
      else run();
    } else if (event.key === "Tab" && !event.shiftKey && text && offers.length) {
      event.preventDefault();
      if (isOffering) accept(active);
      else setOpen(true);
    } else if (event.key === "Escape" && isOffering) {
      event.stopPropagation();
      setOpen(false);
    } else if (event.key === " " && event.ctrlKey) {
      event.preventDefault();
      setOpen(true);
    } else if (step && isOffering) {
      event.preventDefault();
      setChosen(chosen < 0 ? (step > 0 ? 0 : offers.length - 1) : (active + step + offers.length) % offers.length);
    } else if (step && history.length && (step < 0 || back >= 0)) {
      event.preventDefault();
      const at = Math.min(Math.max(back - step, -1), history.length - 1);
      setBack(at);
      const old = history[at] ?? "";
      replace(old, old.length, false);
    }
  };

  const layer = "col-start-1 row-start-1 w-full whitespace-pre-wrap [overflow-wrap:anywhere] font-mono text-[16px] leading-[1.6] sm:text-[15px]";
  return (
    <div>
      <form onSubmit={(event) => (event.preventDefault(), run())} className="relative z-10 flex items-start gap-3 rounded-xl border border-line-strong bg-surface p-3 pl-5 focus-within:border-accent">
        <span aria-hidden className="py-1.5 font-mono text-[16px] leading-[1.6] text-accent select-none sm:text-[15px]">&gt;</span>
        <div className="relative grid min-w-0 flex-1 py-1.5">
          <pre aria-hidden className={`${layer} pointer-events-none min-h-[1.6em]`}><Command>{`${text} `}</Command></pre>
          <pre aria-hidden className={`${layer} pointer-events-none invisible`}>{text.slice(0, start)}<span ref={mark}>{"​"}</span></pre>
          <textarea
            ref={input} value={text} rows={1} spellCheck={false} autoCapitalize="off" autoCorrect="off" autoComplete="off" aria-label="Command" placeholder="QUERY temperature -1h now AVG EVERY 5m"
            role="combobox" aria-expanded={isOffering} aria-controls="offers" aria-autocomplete="list" aria-activedescendant={isOffering && chosen >= 0 ? `offer-${active}` : undefined} aria-describedby="command-hint"
            onChange={(event) => {
              const text = event.target.value.replaceAll(/\s*\n\s*/g, " ");
              change(text, event.target.value === text ? event.target.selectionStart : text.length, Boolean(text));
              setBack(-1);
            }}
            onSelect={(event) => setCursor(event.currentTarget.selectionEnd)} onKeyDown={press} onBlur={() => setOpen(false)}
            className={`${layer} resize-none overflow-hidden bg-transparent text-transparent caret-[var(--ink)] outline-none placeholder:text-faint`}
          />
          {isOffering && (
            <div className="absolute z-30 -ml-2 w-max max-w-full min-w-60 overflow-hidden rounded-lg border border-line bg-surface shadow-float" style={{ top: place.top + 4, left: `min(${place.left}px, max(0px, 100% - 24rem))` }}>
              <ul ref={list} id="offers" role="listbox" aria-label="What can come next" className="max-h-64 overflow-y-auto p-1">
                {offers.map((offer, index) => (
                  // The text keeps the focus, so nothing closes before the click arrives.
                  <li key={offer.text} id={`offer-${index}`} role="option" aria-selected={index === active} onPointerDown={(event) => event.preventDefault()} onClick={() => accept(index)} className={`flex cursor-pointer items-baseline justify-between gap-8 rounded-md px-2 py-1 ${index === active ? "bg-accent-soft" : "hover:bg-sunken"}`}>
                    <span className="truncate font-mono text-[13px]">{offer.text}</span>
                    {offer.note && <span className="text-[13px] whitespace-nowrap text-muted">{offer.note}</span>}
                  </li>
                ))}
              </ul>
              <p aria-hidden className="max-w-96 border-t border-line px-3 py-2 text-[13px] text-muted">{hint}.<span className="max-sm:hidden"> Tab completes, Enter {chosen < 0 ? "runs" : "chooses"}.</span></p>
            </div>
          )}
        </div>
        <Button type="submit" isBusy={isBusy} disabled={!text.trim()}>Run</Button>
      </form>
      <p id="command-hint" className={`mt-2.5 px-1 text-[13px] text-muted ${isOffering ? "opacity-0" : ""}`}>{hint}.</p>
    </div>
  );
}

/** The command for the part of a list after its last name. */
function nextPart(command: string, last: string): string {
  const [, beginning = command, limit = ""] = command.match(/^(.*?)(?:\s+AFTER\s+.*?)?(\s+LIMIT\s+\d+)?$/is) ?? [];
  const name = /^[\w.:-]+(\{.*\})?$/s.test(last) ? last : `"${last.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;
  return `${beginning} AFTER ${name}${limit}`;
}

const cell = "px-3 py-1.5";
const heading = `${cell} font-semibold`;

/** Shows each kind of answer in the form that fits it. */
function Result({ answer, typed, onRun }: { answer: Answer; typed: string; onRun: (command: string) => void }) {
  const areMetrics = /^\s*(list|top)\s+metrics\b/i.test(typed);
  const named = (name: string) => (areMetrics ? <Link to={`../explore?metric=${encodeURIComponent(name)}`} relative="path" className="underline decoration-line-strong underline-offset-4 hover:decoration-accent">{name}</Link> : name);
  if (answer.kind === "text") return <pre className="font-mono text-[13px] whitespace-pre-wrap">{answer.text}</pre>;
  if (answer.kind === "facts") {
    return (
      <dl className="max-w-xl text-[13px]">
        {answer.facts.map(([name, fact]) => (
          <div key={name} className="flex items-baseline justify-between gap-6 border-t border-line py-1.5 first:border-0">
            <dt className="font-mono text-muted">{name}</dt>
            <dd className="min-w-0 truncate text-right font-mono" title={fact}>{/^\d{4,15}$/.test(fact) ? Number(fact).toLocaleString("en") : fact}{name.endsWith("bytes") && Number(fact) >= 1024 && <span className="ml-2 font-sans text-muted">{bytes(Number(fact))}</span>}</dd>
          </div>
        ))}
      </dl>
    );
  }
  if (answer.kind === "names") {
    if (!answer.names.length) return <Nothing>There are none.</Nothing>;
    const isLong = answer.names.some((name) => name.length > 32);
    return (
      <>
        <ul className={`font-mono text-[13px] leading-7 ${isLong ? "scroll-x" : "columns-[16rem] gap-8"}`}>{answer.names.map((name) => <li key={name} className={isLong ? "whitespace-nowrap" : "truncate"}>{named(name)}</li>)}</ul>
        {answer.has_more && <Button look="quiet" size="small" className="mt-4" onClick={() => onRun(nextPart(typed, answer.names.at(-1)!))}>Show the next ones</Button>}
      </>
    );
  }
  if (answer.kind === "counts") {
    if (!answer.rows.length) return <Nothing>There are none.</Nothing>;
    const most = Math.max(...answer.rows.map(([, numbers]) => numbers[0] ?? 0), 1);
    return (
      <div className="scroll-x">
        <table className="figures w-full text-[13px]">
          <thead><tr className="text-left text-muted">
            <th scope="col" className={`${heading} pl-0`}>{answer.columns[0]}</th><th scope="col" className={`${heading} w-2/5 max-sm:hidden`}><span className="sr-only">Compared</span></th>
            {answer.columns.slice(1).map((column) => <th key={column} scope="col" className={`${heading} text-right last:pr-0`}>{column}</th>)}
          </tr></thead>
          <tbody>{answer.rows.map(([name, numbers]) => (
            <tr key={name} className="border-t border-line">
              <td className={`${cell} pl-0 font-mono`}>{named(name)}</td>
              <td className={`${cell} max-sm:hidden`}><span className="block h-2 rounded-r-[4px] bg-[var(--series-1)]" style={{ width: `max(${((numbers[0] ?? 0) / most) * 100}%, 2px)` }} /></td>
              {numbers.map((number, index) => <td key={index} className={`${cell} text-right last:pr-0`}>{count(number)}</td>)}
            </tr>
          ))}</tbody>
        </table>
      </div>
    );
  }
  const times = answer.series.flatMap((series) => series.points.map(([time]) => time));
  if (!times.length) return <Nothing>No points match.</Nothing>;
  // One value for each series isn't a course, so a table says more than dots.
  if (answer.series.every((series) => series.points.length <= 1)) {
    return (
      <div className="scroll-x max-h-96 overflow-y-auto" tabIndex={0} role="region" aria-label="Values">
        <table className="figures w-full text-[13px]">
          <thead className="sticky top-0 bg-surface"><tr className="text-left text-muted"><th scope="col" className={`${heading} pl-0`}>Series</th><th scope="col" className={`${heading} text-right`}>Value</th><th scope="col" className={`${heading} pr-0 text-right`}>Time</th></tr></thead>
          <tbody>
            {answer.series.map((series) => (
              <tr key={series.key} className="border-t border-line"><td className={`${cell} pl-0 font-mono`}>{series.labels.length ? series.key : nameOf(series)}</td><td className={`${cell} text-right font-semibold`}>{value(series.points[0]?.[1])}</td><td className={`${cell} pr-0 text-right whitespace-nowrap text-muted`}>{series.points[0] && moment(series.points[0][0])}</td></tr>
            ))}
          </tbody>
        </table>
      </div>
    );
  }
  const first = times.reduce((a, b) => Math.min(a, b)), last = times.reduce((a, b) => Math.max(a, b));
  // The asked period shows where nothing is, unless it is so much longer that the points would be a dot.
  const asked = periodOf(answer.command);
  const [from, to] = asked && asked[1] - asked[0] <= (last - first) * 8 ? [Math.max(asked[0], 0), asked[1]] : [first, last];
  return <SeriesResult answer={answer} from={from} to={to} subject={typed} height={280} label={`Chart of ${typed}`} />;
}

const Nothing = ({ children }: { children: ReactNode }) => <p className="text-sm text-muted">{children}</p>;
