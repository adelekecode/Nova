import { useEffect, useState, type FormEvent } from "react";
import { call, get, messageOf, type Answer, type Chart, type ChartView, type Metric, type SavedQuery } from "../lib/api.ts";
import { useResource } from "../lib/hooks.ts";
import { Button, Field, Problem, Segments, Select } from "../ui/basics.tsx";
import { AnswerView } from "./chart.tsx";
import { isReading, titleOf, usualCommand } from "./commands.ts";

type Props = { database: string; metrics: Metric[]; chart?: Chart; onSave: (chart: Chart) => Promise<void>; onClose: () => void };
type Tried = { command: string; answer?: Answer; error?: string };

/** A new chart, or changes to one, with a look at what it will show. */
export function ChartForm({ database, metrics, chart, onSave, onClose }: Props) {
  const saved = useResource("saved", (signal) => get<SavedQuery[]>(`/databases/${database}/saved`, signal));
  const first = metrics[0];
  const [command, setCommand] = useState(() => chart?.command ?? (first ? usualCommand(first) : ""));
  // Until somebody types a title, it follows the query.
  const [title, setTitle] = useState(chart?.title);
  const [view, setView] = useState<ChartView>(chart?.view ?? "chart");
  const [width, setWidth] = useState<"half" | "whole">(chart?.is_wide ? "whole" : "half");
  const [tried, setTried] = useState<Tried>();
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const asked = command.trim(), name = title ?? titleOf(asked);

  useEffect(() => {
    if (!asked) return setTried(undefined);
    if (!isReading(asked)) return setTried({ command: asked, error: "A chart needs a command that reads, such as QUERY." });
    const controller = new AbortController();
    // Not for every letter that is typed.
    const timer = setTimeout(async () => {
      try { setTried({ command: asked, answer: await call<Answer>("POST", `/databases/${database}/command`, { command: asked }, controller.signal) }); }
      catch (error) { if (!controller.signal.aborted) setTried({ command: asked, error: messageOf(error) }); }
    }, 500);
    return () => (controller.abort(), clearTimeout(timer));
  }, [asked, database]);

  const choose = (choice: string) => {
    const query = saved.data?.find((query) => query.id === choice), metric = metrics.find((metric) => metric.name === choice);
    if (query) (setCommand(query.command), setTitle(query.name));
    else if (metric) (setCommand(usualCommand(metric)), setTitle(undefined));
  };
  const save = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try { await onSave({ title: name, command: asked, also: chart?.also, view, is_wide: width === "whole" }); } catch (error) { (setError(error), setBusy(false)); }
  };

  return (
    <form onSubmit={save} className="space-y-5">
      <div className="grid gap-5 sm:grid-cols-2">
        <Select label="Start from" value="" onChange={(event) => choose(event.target.value)}>
          <option value="" disabled>Choose a metric or a saved query</option>
          {Boolean(saved.data?.length) && <optgroup label="Saved queries">{saved.data!.map((query) => <option key={query.id} value={query.id}>{query.name}</option>)}</optgroup>}
          <optgroup label="Metrics">{metrics.map((metric) => <option key={metric.name} value={metric.name}>{metric.name}</option>)}</optgroup>
        </Select>
        <Field label="Title" value={name} onChange={(event) => setTitle(event.target.value)} maxLength={60} required autoComplete="off" />
      </div>
      <label className="block">
        <span className="text-sm font-semibold">Query</span>
        <textarea value={command} onChange={(event) => setCommand(event.target.value)} rows={2} required spellCheck={false} autoCapitalize="off" className="mt-1.5 block w-full resize-y rounded-md border border-line-strong bg-surface px-3 py-2 font-mono text-[13px] leading-relaxed outline-offset-0" />
      </label>
      <div className="flex flex-wrap gap-x-8 gap-y-4">
        <div><div className="mb-1.5 text-sm font-semibold">Show as</div><Segments label="Show as" options={[["chart", "Lines"], ["area", "Areas"], ["bars", "Bars"], ["number", "Number"], ["table", "Table"]]} value={view} onChange={setView} /></div>
        <div><div className="mb-1.5 text-sm font-semibold">Width</div><Segments label="Width" options={view === "number" ? [["half", "A quarter"], ["whole", "Half"]] : [["half", "Half"], ["whole", "Whole"]]} value={width} onChange={setWidth} /></div>
      </div>
      <div className={`min-h-64 rounded-lg border border-line p-4 transition-opacity ${tried && tried.command !== asked ? "opacity-50" : ""}`} aria-label="Preview" role="group">
        {tried?.error ? <Problem>{tried.error}</Problem> : tried?.answer ? <AnswerView answer={tried.answer} view={view} title={asked} /> : <p className="grid h-56 place-items-center text-sm text-muted">The chart appears here.</p>}
      </div>
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
      <div className="flex justify-end gap-2"><Button look="quiet" onClick={onClose}>Cancel</Button><Button type="submit" isBusy={isBusy} disabled={!asked || Boolean(tried?.error)}>{chart ? "Save" : "Add the chart"}</Button></div>
    </form>
  );
}
