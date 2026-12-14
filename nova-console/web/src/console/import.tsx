import { useDeferredValue, useEffect, useMemo, useRef, useState, type DragEvent } from "react";
import { FileProblem, openFile, openText, type Opened, type Table } from "../import/read.ts";
import { FORMS, guess, hasZone, isCounted, isMissing, labelName, metricName, missingIn, requestsOf, summarize, type Column, type Plan, type Role, type Summary, type TimeForm } from "../import/plan.ts";
import { ApiError, call, messageOf } from "../lib/api.ts";
import { count, plural } from "../lib/format.ts";
import { useTitle } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { Button, LinkButton, Problem, Select } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { NotRunning, Page, PageHeader, useDatabase } from "./shell.tsx";

const DAY = 86_400_000;
/** Time for choosing and sending, in which the oldest points come closer to their end. */
const SPARE = 60 * 60_000;
const when = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });

type Loaded = { file: Opened; sheet: number; table: Table };

/** Stores what is in a CSV or an Excel file. The file is read here, and only its points are sent. */
export function ImportPage() {
  const { database, databases } = useDatabase();
  useTitle(`Import into ${database.name}`);
  const [loaded, setLoaded] = useState<Loaded>();
  const [isReading, setReading] = useState(false);
  const [error, setError] = useState<string>();

  const load = async (open: () => Opened | Promise<Opened>, sheet = 0) => {
    setReading(true);
    setError(undefined);
    try {
      const file = await open();
      const table = await file.sheets[sheet]?.read();
      if (!table) throw new FileProblem("There are no sheets in this file.");
      if (!table.rows.length && sheet === 0 && file.sheets.length === 1) throw new FileProblem("There are no rows in this file.");
      setLoaded({ file, sheet, table });
    } catch (error) {
      if (!(error instanceof FileProblem)) console.error(error);
      setError(error instanceof FileProblem ? error.message : "This file can't be read. Save it as CSV, and choose that file.");
    }
    setReading(false);
  };

  if (database.state !== "running") return <Page><PageHeader title="Import a file" /><NotRunning database={database} onStarted={databases.reload} /></Page>;
  return (
    <Page>
      <PageHeader title={loaded ? <span className="break-all">{loaded.file.name}</span> : "Import a file"}>
        {loaded && <Button look="quiet" size="small" onClick={() => setLoaded(undefined)}>Choose another file</Button>}
      </PageHeader>
      {error && <div className="mb-5"><Problem>{error}</Problem></div>}
      {loaded
        ? <Mapping key={`${loaded.file.name} ${loaded.sheet} ${loaded.table.rows.length}`} loaded={loaded} isReading={isReading} onSheet={(sheet) => load(() => loaded.file, sheet)} onAgain={() => setLoaded(undefined)} />
        : <Chooser isReading={isReading} onFile={(file) => load(() => openFile(file))} onText={(text) => load(() => openText("Pasted rows", text))} />}
    </Page>
  );
}

function Chooser({ isReading, onFile, onText }: { isReading: boolean; onFile: (file: File) => void; onText: (text: string) => void }) {
  const input = useRef<HTMLInputElement>(null);
  const [isOver, setOver] = useState(false);
  const drop = (event: DragEvent) => {
    event.preventDefault();
    setOver(false);
    const file = event.dataTransfer.files[0];
    if (file) onFile(file);
  };
  useEffect(() => {
    const paste = (event: ClipboardEvent) => {
      const file = event.clipboardData?.files[0], text = event.clipboardData?.getData("text/plain");
      if (text?.trim()) onText(text);
      else if (file) onFile(file);
    };
    document.addEventListener("paste", paste);
    return () => document.removeEventListener("paste", paste);
  });
  return (
    <>
      <div
        onDragOver={(event) => (event.preventDefault(), setOver(true))} onDragLeave={(event) => !event.currentTarget.contains(event.relatedTarget as Node | null) && setOver(false)} onDrop={drop}
        className={`grid place-items-center rounded-xl border-2 border-dashed px-6 py-16 text-center transition-colors sm:py-24 ${isOver ? "border-accent bg-accent-soft" : "border-line-strong bg-surface"}`}
      >
        <Icon name="file" size={36} className="text-faint" />
        <h2 className="display-small mt-5 text-2xl sm:text-3xl">{isReading ? "Reading the file…" : "Drop a CSV or Excel file here"}</h2>
        <p className="mt-3 max-w-md text-muted">You can also copy rows in a spreadsheet and paste them on this page. Nothing is stored before you have seen it.</p>
        <Button className="mt-7" isBusy={isReading} onClick={() => input.current?.click()}>Choose a file</Button>
        <input ref={input} type="file" hidden accept=".csv,.tsv,.txt,.xlsx,.xlsm,text/csv" onChange={(event) => { const file = event.target.files?.[0]; event.target.value = ""; if (file) onFile(file); }} />
      </div>
      <section className="mt-8 grid gap-x-12 gap-y-4 px-1 text-sm text-muted md:grid-cols-2">
        <p><b className="font-semibold text-ink">What the file needs:</b> one column with the time, and at least one with numbers. Columns with text, such as a room or a host, become labels.</p>
        <pre className="scroll-x rounded-md bg-sunken px-4 py-3 font-mono text-[13px] leading-relaxed text-ink">{"time,room,temperature\n2026-12-14 18:00,kitchen,21.5\n2026-12-14 18:00,hall,19.2"}</pre>
      </section>
    </>
  );
}

const ROLES: [Role, string][] = [["time", "Time"], ["value", "Value"], ["label", "Label"], ["metric", "Metric name"], ["none", "Leave out"]];
const PROBLEMS: Record<Summary["problems"][number]["kind"], [one: string, many: string]> = {
  time: ["row has no time that can be read", "rows have no time that can be read"],
  value: ["value isn't a number", "values aren't numbers"],
  label: ["row has a label that is too long or has odd characters", "rows have a label that is too long or has odd characters"],
  metric: ["row doesn't say what was measured", "rows don't say what was measured"],
};

type Progress = { sent: number; state: "sending" | "stopped" | "done"; error?: string };

function Mapping({ loaded, isReading, onSheet, onAgain }: { loaded: Loaded; isReading: boolean; onSheet: (sheet: number) => void; onAgain: () => void }) {
  const { database, metrics } = useDatabase();
  const limits = useSession().data!.limits;
  const { file, sheet, table } = loaded;
  const [plan, setPlan] = useState<Plan>(() => guess(table, file.sheets.length > 1 ? file.sheets[sheet]!.name : file.name));
  const [isShifted, setShifted] = useState(false);
  const [progress, setProgress] = useState<Progress>();
  const controller = useRef<AbortController>(undefined);
  useEffect(() => () => controller.current?.abort(), []);
  const [now] = useState(Date.now);

  const allowed = useMemo(() => ({ oldest: now - limits.retention_ms + SPARE, newest: now + DAY - SPARE }), [now, limits.retention_ms]);
  const missing = missingIn(plan);
  // Reading a large file again takes a moment, and typing a name shouldn't wait for it.
  const settled = useDeferredValue(plan);
  const asWritten = useMemo(() => (missingIn(settled) ? undefined : summarize(table, settled, allowed)), [table, settled, allowed]);
  const canShift = asWritten !== undefined && asWritten.tooOld + asWritten.tooNew > 0 && asWritten.to - asWritten.from < limits.retention_ms - 2 * SPARE;
  const shift = isShifted && canShift ? now - asWritten.to : 0;
  const summary = useMemo(() => (shift ? summarize(table, settled, allowed, shift) : asWritten), [table, settled, allowed, shift, asWritten]);

  /** With another meaning, a stopped import has to start again. What it stored already is replaced. */
  const edit = (part: Partial<Plan>) => {
    setPlan({ ...plan, ...part });
    setProgress(undefined);
  };
  const change = (index: number, part: Partial<Column>) => edit({ columns: plan.columns.map((column, at) => (at === index ? { ...column, ...part } : column)) });
  const isLocked = progress !== undefined && progress.state !== "stopped";
  const first = plan.hasNames ? 1 : 0;
  const times = plan.columns.flatMap((column, index) => (column.role === "time" ? [index] : []));
  const example = times.map((column) => table.rows[first]?.[column] ?? "").join(" ");

  const send = async () => {
    const { signal } = (controller.current = new AbortController());
    const already = progress?.sent ?? 0;
    let sent = 0;
    setProgress({ sent: already, state: "sending" });
    try {
      for (const { body, points } of requestsOf(table, plan, allowed, shift, { points: limits.points_per_request, bytes: limits.request_bytes })) {
        // After a pause, it goes on where it stopped.
        if (sent >= already) await deliver(`/databases/${database.id}/points`, body, signal);
        sent += points;
        if (sent > already) setProgress({ sent, state: "sending" });
      }
      setProgress({ sent, state: "done" });
      metrics.reload();
    } catch (error) {
      setProgress({ sent, state: "stopped", error: signal.aborted ? undefined : messageOf(error) });
    }
  };

  if (progress?.state === "done" && summary) return <Done summary={summary} sent={progress.sent} onAgain={onAgain} />;
  return (
    <div className="space-y-6">
      <section className="overflow-hidden rounded-xl border border-line bg-surface">
        <div className="flex flex-wrap gap-x-5 gap-y-4 border-b border-line p-4 sm:p-5">
          {file.sheets.length > 1 && <Select label="Sheet" className="w-full sm:w-44" value={sheet} disabled={isLocked || isReading} onChange={(event) => onSheet(Number(event.target.value))}>{file.sheets.map(({ name }, index) => <option key={index} value={index}>{name}</option>)}</Select>}
          <Select label="First row" className="w-full sm:w-44" value={plan.hasNames ? "names" : "data"} disabled={isLocked} onChange={(event) => edit({ hasNames: event.target.value === "names" })}><option value="names">Names of the columns</option><option value="data">Data already</option></Select>
          <Select label="Times are written as" className="w-full sm:w-80" value={plan.form} disabled={isLocked} onChange={(event) => edit({ form: event.target.value as TimeForm })}>{FORMS.map(([form, name]) => <option key={form} value={form}>{name}</option>)}</Select>
          {!isCounted(plan.form) && !hasZone(example) && <Select label="Time zone" className="w-full sm:w-52" value={plan.isUtc ? "utc" : "here"} disabled={isLocked} onChange={(event) => edit({ isUtc: event.target.value === "utc" })}><option value="here">Yours ({Intl.DateTimeFormat().resolvedOptions().timeZone})</option><option value="utc">UTC</option></Select>}
        </div>
        <Preview table={table} plan={plan} isLocked={isLocked} onChange={change} />
      </section>

      <section aria-label="What will be stored" className="rounded-xl border border-line bg-surface p-5 sm:p-6">
        {missing ? <p className="flex items-center gap-2.5 font-semibold"><Icon name="warning" className="text-warning" />{missing}</p> : summary && <Outlook summary={summary} limit={limits.series} days={Math.round(limits.retention_ms / DAY)} isShifted={shift !== 0} />}
        {canShift && !missing && (
          <label className="mt-5 flex cursor-pointer items-start gap-3 rounded-md border border-line p-4 text-sm">
            <input type="checkbox" className="mt-0.5 size-4 accent-[var(--accent)]" checked={isShifted} disabled={isLocked} onChange={(event) => (setShifted(event.target.checked), setProgress(undefined))} />
            <span><b className="font-semibold">Move all times so that the last one is now</b><span className="mt-0.5 block text-muted">Good for trying Nova with older data. The distances between the points stay the same, but the times in the database are no longer the real ones.</span></span>
          </label>
        )}
        {progress?.error && <div className="mt-5"><Problem>{progress.error}</Problem></div>}
        <div className="mt-6 flex flex-wrap items-center gap-x-5 gap-y-3">
          {progress?.state === "sending"
            ? <Button look="quiet" onClick={() => controller.current?.abort()}>Stop</Button>
            : <Button disabled={Boolean(missing) || !summary?.points || settled !== plan || isReading} onClick={send}>{progress ? "Go on" : summary?.points ? `Import ${plural(summary.points, "point")}` : "Import"}</Button>}
          {progress && summary && (
            <div className="min-w-48 flex-1" role="status">
              <div className="figures text-[13px] text-muted">{count(progress.sent)} of {plural(summary.points, "point")} stored</div>
              <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-sunken"><div className="h-full rounded-full bg-accent transition-[width]" style={{ width: `${(progress.sent / Math.max(summary.points, 1)) * 100}%` }} /></div>
            </div>
          )}
        </div>
      </section>
    </div>
  );
}

/** Sends one part, and waits if the database has too much to do. */
async function deliver(path: string, body: string, signal: AbortSignal) {
  for (let attempt = 1; ; attempt++) {
    try { return await call("POST", path, body, signal); }
    catch (error) {
      const isPassing = error instanceof ApiError && (error.status === 429 || error.status === 0 || error.status >= 502) && error.code !== "DATABASE_FULL";
      if (signal.aborted || !isPassing || attempt === 5) throw error;
      await new Promise((resolve) => setTimeout(resolve, attempt * 400));
      if (signal.aborted) throw error;
    }
  }
}

/** The beginning of the file, with the meaning of each column above it. */
function Preview({ table, plan, isLocked, onChange }: { table: Table; plan: Plan; isLocked: boolean; onChange: (index: number, part: Partial<Column>) => void }) {
  const ROWS = 8;
  const first = plan.hasNames ? 1 : 0, rows = table.rows.slice(first, first + ROWS);
  const hasMetric = plan.columns.some((column) => column.role === "metric");
  const tint: Record<Role, string> = { time: "bg-accent-soft", value: "bg-[color-mix(in_oklab,var(--good)_12%,var(--surface))]", label: "", metric: "", none: "opacity-45" };
  const choose = (index: number, role: Role) => {
    const head = (plan.hasNames && table.rows[0]![index]) || "";
    const name = role === "label" ? labelName(head) : role === "value" ? metricName(head) : "";
    onChange(index, { role, ...((role === "label" || role === "value") && { name: name || `column_${index + 1}` }) });
  };
  return (
    <>
      <div className="scroll-x" tabIndex={0} role="region" aria-label="The first rows of the file">
        <table className="figures w-full text-[13px]">
          <thead>
            <tr className="align-top">
              {plan.columns.map((column, index) => {
                const head = (plan.hasNames && table.rows[0]![index]) || `Column ${index + 1}`;
                return (
                  <th key={index} scope="col" className={`min-w-44 border-r border-b border-line p-3 text-left font-normal last:border-r-0 ${tint[column.role]}`}>
                    <div className="truncate font-semibold" title={head}>{head}</div>
                    <select aria-label={`Meaning of ${head}`} value={column.role} disabled={isLocked} onChange={(event) => choose(index, event.target.value as Role)} className="mt-2 h-8 w-full rounded-md border border-line-strong bg-surface px-2 text-[13px] font-semibold">{ROLES.map(([role, name]) => <option key={role} value={role}>{name}</option>)}</select>
                    {((column.role === "value" && !hasMetric) || column.role === "label") && (
                      <label className="mt-2 block"><span className="text-[12px] text-muted">{column.role === "value" ? "Metric" : "Name"}</span><input value={column.name} disabled={isLocked} onChange={(event) => onChange(index, { name: event.target.value })} spellCheck={false} autoCapitalize="off" autoComplete="off" className="mt-0.5 h-8 w-full rounded-md border border-line-strong bg-surface px-2 font-mono text-[13px]" /></label>
                    )}
                  </th>
                );
              })}
            </tr>
          </thead>
          <tbody>
            {rows.map((row, index) => (
              <tr key={index} className="border-t border-line first:border-0">
                {plan.columns.map((column, at) => <td key={at} title={row[at]} className={`max-w-64 truncate border-r border-line px-3 py-1.5 last:border-r-0 ${column.role === "none" ? "opacity-45" : ""} ${isMissing(row[at]) ? "text-faint" : ""}`}>{row[at] || "–"}</td>)}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="border-t border-line px-4 py-2.5 text-[13px] text-muted sm:px-5">{table.rows.length - first > ROWS ? `The first ${ROWS} of ${count(table.rows.length - first)} rows.` : `${plural(table.rows.length - first, "row")}.`}</p>
    </>
  );
}

/** What an import will do, before it does it. */
function Outlook({ summary, limit, days, isShifted }: { summary: Summary; limit: number; days: number; isShifted: boolean }) {
  const { points, series, metrics, from, to, tooOld, tooNew, problems } = summary;
  const notes = [
    ...(tooOld ? [`${plural(tooOld, "point is", "points are")} older than ${days} days. This database doesn't keep points for longer, so they are left out.`] : []),
    ...(tooNew ? [`${plural(tooNew, "point is", "points are")} more than a day in the future, so they are left out.`] : []),
    ...problems.map(({ kind, count: found, line, text }) => `${count(found)} ${PROBLEMS[kind][found === 1 ? 0 : 1]}, first in line ${line}${text ? `: "${text.slice(0, 40)}"` : ""}. ${found === 1 ? "It is" : "They are"} left out.`),
    ...(series > limit ? [`These are ${count(series)} series, and a database can have ${count(limit)}. Leave out a label that is different in almost every row.`] : []),
  ];
  return (
    <div>
      <p className="title text-lg">{points ? <>{plural(points, "point")} in {plural(series, "series", "series")} of {metrics.length === 1 ? <code className="font-mono text-[0.95em] font-medium break-all">{metrics[0]}</code> : plural(metrics.length, "metric")}</> : "There is nothing to store"}</p>
      {from <= to && <p className="mt-1 text-sm text-muted">{isShifted ? "Moved to " : "From "}{when.format(from)} to {when.format(to)}, in your time zone</p>}
      {notes.length > 0 && <ul className="mt-4 space-y-2 text-sm">{notes.map((note) => <li key={note} className="flex items-start gap-2.5"><Icon name="warning" size={16} className="mt-0.5 text-warning" /><span className="min-w-0 break-words">{note}</span></li>)}</ul>}
    </div>
  );
}

function Done({ summary, sent, onAgain }: { summary: Summary; sent: number; onAgain: () => void }) {
  const { database } = useDatabase();
  const { metrics } = summary, [first = ""] = metrics;
  // A chart needs some width, also for a single point.
  const [from, to] = summary.to - summary.from < 60_000 ? [summary.from - 30_000, summary.to + 30_000] : [summary.from, summary.to];
  const address = new URLSearchParams({ metric: first, from: String(Math.max(from, Date.now() - 400 * DAY)), to: String(to) });
  return (
    <section className="rounded-xl border border-line bg-surface p-6 sm:p-9">
      <Icon name="check" size={28} className="text-good" />
      <h2 className="display-small mt-4 text-3xl">{plural(sent, "point")} stored</h2>
      <p className="mt-3 max-w-xl text-muted">They are in {metrics.length === 1 ? <code className="font-mono text-ink">{first}</code> : plural(metrics.length, "metric")}. If you import the same file again, nothing is stored twice.</p>
      <div className="mt-7 flex flex-wrap gap-2">
        <LinkButton icon="explore" to={`/app/${database.id}/explore?${address}`}>See the chart</LinkButton>
        <LinkButton look="quiet" to={`/app/${database.id}/data?metric=${encodeURIComponent(first)}`}>See the rows</LinkButton>
        <Button look="bare" onClick={onAgain}>Import another file</Button>
      </div>
    </section>
  );
}
