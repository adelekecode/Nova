import { useEffect, useRef, useState, type CSSProperties } from "react";
import {
  messageOf,
  type Chart,
  type ChartAnswer,
  type ChartView,
  type Metric,
} from "../lib/api.ts";
import { plural } from "../lib/format.ts";
import { runJob } from "../lib/jobs.ts";
import { Button, IconButton, Problem } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { Icon, type IconName } from "../ui/icons.tsx";
import { PanelEdge, usePanelWidth } from "../ui/panel.tsx";
import { VoiceButton } from "../ui/voice.tsx";
import { AnswerView } from "./chart.tsx";

type Proposal = { chart: Chart; answer: ChartAnswer };
type Turn = {
  isPerson: boolean;
  text: string;
  name?: string;
  charts?: Proposal[];
  next?: string[];
};
type Design = {
  reply: string;
  name: string;
  charts: Proposal[];
  next: string[];
  left: number;
};

/** Conversations stay until the page is closed. */
const conversations = new Map<string, Turn[]>();
const MOST_TURNS = 15,
  MOST_TEXT = 2000;

const VIEWS: Record<ChartView, [string, IconName]> = {
  chart: ["Lines", "explore"],
  area: ["Areas", "overview"],
  bars: ["Bars", "bars"],
  number: ["Number", "data"],
  table: ["Table", "table"],
};

/** Requests that make sense for the metrics this database has. */
function ideasFor(metrics: Metric[]): string[] {
  const spoken = (name: string) =>
    name.replace(/_total$/, "").replace(/[._:-]+/g, " ");
  const [first, second] = metrics.filter(
      (metric) => !metric.name.endsWith("_total"),
    ),
    total = metrics.find((metric) => metric.name.endsWith("_total"));
  return [
    "Give me an overview of everything that matters in this database",
    ...(first && second
      ? [
          `Compare ${spoken(first.name)} with ${spoken(second.name)} over the last day`,
        ]
      : []),
    ...(first
      ? [`Show ${spoken(first.name)} for each label as bars, largest first`]
      : []),
    ...(total
      ? [`How fast is ${spoken(total.name)} growing, hour by hour this week?`]
      : []),
  ].slice(0, 4);
}

type Props = {
  database: string;
  metrics: Metric[];
  /** The charts of the open dashboard, which Claude builds on. None for a new dashboard. */
  charts?: Chart[];
  /** How many charts can still be added. */
  room: number;
  onAdd: (charts: Chart[], name: string) => Promise<void>;
  onClose: () => void;
};

/** A conversation with Claude about what somebody wants to see, which ends in charts that they can keep. */
export function Designer({
  database,
  metrics,
  charts,
  room,
  onAdd,
  onClose,
}: Props) {
  const [turns, setTurns] = useState<Turn[]>(
    () => conversations.get(database) ?? [],
  );
  const [text, setText] = useState("");
  const [isBusy, setBusy] = useState(false);
  const [step, setStep] = useState<string>();
  const [error, setError] = useState<unknown>();
  const [left, setLeft] = useState<number>();
  // What is left out of the newest proposal, by place.
  const [skipped, setSkipped] = useState<Set<number>>(new Set());
  const [adding, setAdding] = useState<{
    isBusy: boolean;
    error?: unknown;
    added?: number;
  }>({ isBusy: false });
  const asking = useRef<AbortController>(undefined);
  const log = useRef<HTMLDivElement>(null);
  const panel = usePanelWidth("nova-designer-width", 460, 340);
  useEffect(() => void conversations.set(database, turns), [database, turns]);
  useEffect(() => () => asking.current?.abort(), []);
  // Newer browsers return a promise from scrollTo, which React would take for a cleanup, so nothing is returned.
  useEffect(() => {
    log.current?.scrollTo({ top: log.current.scrollHeight, behavior: "smooth" });
  }, [turns, isBusy, error]);

  const send = async (next: Turn[]) => {
    asking.current?.abort();
    const { signal } = (asking.current = new AbortController());
    setTurns(next);
    setError(undefined);
    setStep(undefined);
    setAdding({ isBusy: false });
    setBusy(true);
    try {
      const design = await runJob<Design>(
        `/databases/${database}/design`,
        {
          turns: next
            .slice(-MOST_TURNS)
            .map((turn) => ({
              is_person: turn.isPerson,
              text: turn.text,
              charts: turn.charts?.map((proposal) => proposal.chart) ?? [],
            })),
          dashboard: charts ?? [],
          clock: String(new Date()).slice(0, 100),
        },
        signal,
        setStep,
      );
      setTurns([
        ...next,
        {
          isPerson: false,
          text: design.reply,
          name: design.name,
          charts: design.charts,
          next: design.next,
        },
      ]);
      setSkipped(new Set());
      setLeft(design.left);
    } catch (error) {
      if (signal.aborted) return;
      setError(error);
    }
    setBusy(false);
  };
  const ask = (said: string) => {
    if (!said.trim() || isBusy) return;
    void send([
      ...turns,
      { isPerson: true, text: said.trim().slice(0, MOST_TEXT) },
    ]);
    setText("");
  };
  const reset = () => (
    asking.current?.abort(),
    setTurns([]),
    setError(undefined),
    setBusy(false),
    setAdding({ isBusy: false })
  );

  let newest = turns.length - 1;
  while (
    newest >= 0 &&
    (turns[newest]!.isPerson || !turns[newest]!.charts?.length)
  )
    newest--;
  const chosen =
    newest < 0
      ? []
      : turns[newest]!.charts!.filter((_, index) => !skipped.has(index)).map(
          (proposal) => proposal.chart,
        );
  const add = async () => {
    setAdding({ isBusy: true });
    try {
      await onAdd(chosen.slice(0, room), turns[newest]?.name || "My dashboard");
      setAdding({ isBusy: false, added: Math.min(chosen.length, room) });
    } catch (error) {
      setAdding({ isBusy: false, error });
    }
  };
  const suggestion =
    "block w-full rounded-lg border border-line px-3 py-2 text-left text-[13px] transition-colors hover:border-line-strong hover:bg-sunken";

  return (
    <aside
      aria-label="Design with AI"
      onKeyDown={(event) => {
        if (event.key === "Escape") onClose();
      }}
      style={{ "--panel": `${panel.width}px` } as CSSProperties}
      className="fixed inset-y-0 right-0 z-40 flex w-full flex-col border-l border-line bg-surface max-xl:shadow-float sm:w-[30rem] xl:sticky xl:top-0 xl:z-auto xl:h-svh xl:w-(--panel) xl:shrink-0"
    >
      <PanelEdge panel={panel} label="Width of the designer" />
      <header className="flex h-12 shrink-0 items-center gap-2 border-b border-line pr-2 pl-4">
        <Icon name="assistant" className="text-accent" />
        <h2 className="title flex-1 text-[15px]">Design with AI</h2>
        {turns.length > 0 && (
          <Button look="bare" size="small" onClick={reset}>
            New conversation
          </Button>
        )}
        <IconButton icon="close" label="Close the designer" onClick={onClose} />
      </header>

      <div
        ref={log}
        role="log"
        aria-live="polite"
        aria-busy={isBusy}
        className="min-h-0 flex-1 space-y-5 overflow-y-auto p-4"
      >
        {!turns.length && (
          <div>
            <p className="title text-lg">Say what you want to see</p>
            <p className="mt-1.5 text-sm text-muted">
              Describe it in your own words, typed or spoken: what to compare,
              over which time, and how. Claude looks at your data, builds the
              charts, tries each one, and shows them to you before anything is
              kept.
            </p>
            {metrics.length > 0 && (
              <ul className="mt-5 space-y-2">
                {ideasFor(metrics).map((idea) => (
                  <li key={idea}>
                    <button
                      type="button"
                      className={suggestion}
                      onClick={() => ask(idea)}
                    >
                      {idea}
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </div>
        )}

        {turns.map((turn, index) =>
          turn.isPerson ? (
            <p
              key={index}
              className="ml-auto w-fit max-w-[88%] rounded-xl bg-accent-soft px-3.5 py-2 text-sm break-words whitespace-pre-wrap"
            >
              {turn.text}
            </p>
          ) : (
            <div key={index} className="arrive space-y-3 text-sm">
              <p className="break-words whitespace-pre-wrap">{turn.text}</p>
              {turn.charts?.length ? (
                <ul
                  className={`space-y-2.5 ${index === newest ? "" : "opacity-60"}`}
                >
                  {turn.charts.map((proposal, at) => (
                    <ProposalCard
                      key={at}
                      proposal={proposal}
                      isNewest={index === newest}
                      isChosen={index === newest && !skipped.has(at)}
                      onToggle={() =>
                        setSkipped((now) => {
                          const next = new Set(now);
                          if (!next.delete(at)) next.add(at);
                          return next;
                        })
                      }
                    />
                  ))}
                </ul>
              ) : null}
              {index === newest && !isBusy && (
                <div className="sticky bottom-0 -mx-1 rounded-xl border border-line bg-surface/95 p-2 shadow-float backdrop-blur">
                  {adding.added ? (
                    <p className="flex items-center gap-2 px-1.5 py-1 text-[13px]">
                      <Icon name="check" size={16} className="text-good" />
                      {plural(adding.added, "chart")} added. Ask for changes, or
                      close this.
                    </p>
                  ) : (
                    <div className="flex items-center gap-2">
                      <Button
                        size="small"
                        icon="plus"
                        isBusy={adding.isBusy}
                        disabled={!chosen.length || room <= 0}
                        onClick={add}
                      >
                        {charts
                          ? `Add ${plural(Math.min(chosen.length, room), "chart")}`
                          : `Create a dashboard with ${plural(chosen.length, "chart")}`}
                      </Button>
                      <span className="min-w-0 truncate text-[12px] text-muted">
                        {room <= 0
                          ? "This dashboard is full."
                          : chosen.length > room
                            ? `Only ${room} fit on this dashboard.`
                            : "Or say what to change."}
                      </span>
                    </div>
                  )}
                  {Boolean(adding.error) && (
                    <div className="mt-2">
                      <Problem>{messageOf(adding.error)}</Problem>
                    </div>
                  )}
                </div>
              )}
              {index === turns.length - 1 &&
                !isBusy &&
                Boolean(turn.next?.length) && (
                  <ul className="space-y-1.5">
                    {turn.next!.map((idea) => (
                      <li key={idea}>
                        <button
                          type="button"
                          className={suggestion}
                          onClick={() => ask(idea)}
                        >
                          {idea}
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
            </div>
          ),
        )}

        {isBusy && (
          <div className="space-y-2.5">
            <p className="breathing flex items-center gap-2 text-sm text-muted">
              <Icon
                name="assistant"
                size={14}
                className="shrink-0 animate-spin text-accent [animation-duration:2.4s]"
              />
              <span className="min-w-0 truncate">
                {step ?? "Thinking about your data"}…
              </span>
            </p>
            <div className="h-28 animate-pulse rounded-xl bg-sunken" />
            <div className="h-28 animate-pulse rounded-xl bg-sunken [animation-delay:150ms]" />
          </div>
        )}
        {Boolean(error) && (
          <Problem onRetry={() => void send(turns)}>{messageOf(error)}</Problem>
        )}
        {!error && !isBusy && turns.at(-1)?.isPerson && (
          <Button look="quiet" size="small" onClick={() => void send(turns)}>
            Ask this again
          </Button>
        )}
      </div>

      <form
        onSubmit={(event) => (event.preventDefault(), ask(text))}
        className="shrink-0 border-t border-line p-3"
      >
        <div className="flex items-end gap-1.5 rounded-xl border border-line-strong p-1.5 pl-3 focus-within:border-accent">
          <textarea
            value={text}
            onChange={(event) => setText(event.target.value)}
            rows={2}
            maxLength={MOST_TEXT}
            aria-label="What you want to see"
            placeholder={
              turns.length
                ? "Make the CPU one bars, and add errors…"
                : "Compare the memory of web and database servers this week…"
            }
            onKeyDown={(event) => {
              if (
                event.key === "Enter" &&
                !event.shiftKey &&
                !event.nativeEvent.isComposing
              )
                (event.preventDefault(), ask(text));
            }}
            className="max-h-40 min-w-0 flex-1 resize-none bg-transparent py-1 text-base [field-sizing:content] outline-none placeholder:text-faint sm:text-sm"
          />
          <VoiceButton text={text} onText={setText} disabled={isBusy} />
          <button
            type="submit"
            aria-label="Send"
            disabled={isBusy || !text.trim()}
            className="grid size-8 shrink-0 place-items-center rounded-lg bg-button text-on-button hover:bg-button-hover disabled:opacity-40"
          >
            <Icon name="up" size={16} />
          </button>
        </div>
        <p className="mt-2 px-1 text-[12px] leading-snug text-muted">
          {left !== undefined && left <= 10 && (
            <b className="font-semibold text-ink">
              {left
                ? `${plural(left, "request")} left today. `
                : "That was the last request for today. "}
            </b>
          )}
          Charts come from Claude and can be wrong. It reads your data, but
          never changes it.
        </p>
      </form>
    </aside>
  );
}

function ProposalCard({
  proposal,
  isNewest,
  isChosen,
  onToggle,
}: {
  proposal: Proposal;
  isNewest: boolean;
  isChosen: boolean;
  onToggle: () => void;
}) {
  const { chart, answer } = proposal;
  const [view, icon] = VIEWS[chart.view];
  const [isOpen, setOpen] = useState(false);
  return (
    <li
      className={`rounded-xl border bg-surface p-3 transition-colors ${isChosen ? "border-accent/60 shadow-[0_0_0_1px_var(--accent-soft)]" : "border-line"}`}
    >
      <div className="mb-2 flex items-start gap-2.5">
        {isNewest && (
          <input
            type="checkbox"
            checked={isChosen}
            onChange={onToggle}
            aria-label={`Keep ${chart.title}`}
            className="mt-1 size-4 shrink-0 accent-(--accent)"
          />
        )}
        <div className="min-w-0 flex-1">
          <h3 className="title truncate text-[14px]" title={chart.title}>
            {chart.title}
          </h3>
          <p className="mt-0.5 flex items-center gap-1.5 text-[12px] text-muted">
            <Icon name={icon} size={13} />
            {view}
            {Boolean(chart.also?.length) && (
              <> · compares {chart.also!.length + 1}</>
            )}
            {chart.is_wide && <> · wide</>}
          </p>
        </div>
        <button
          type="button"
          onClick={() => setOpen(!isOpen)}
          aria-expanded={isOpen}
          className="shrink-0 rounded-md px-1.5 py-0.5 text-[12px] text-muted hover:bg-sunken hover:text-ink"
        >
          {isOpen ? "Hide query" : "Query"}
        </button>
      </div>
      {isOpen && (
        <code className="mb-2.5 block rounded-lg bg-sunken px-2.5 py-2 font-mono text-[12px] leading-relaxed break-words">
          {[chart.command, ...(chart.also ?? [])].map((command) => (
            <span key={command} className="block">
              <Command>{command}</Command>
            </span>
          ))}
        </code>
      )}
      <div>
        {answer.answer ? (
          <AnswerView
            answer={answer.answer}
            also={answer.also}
            view={chart.view}
            title={chart.title}
          />
        ) : (
          <Problem>{answer.error ?? "This chart shows nothing."}</Problem>
        )}
      </div>
    </li>
  );
}
