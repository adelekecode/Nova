import { useEffect, useRef, useState, type CSSProperties } from "react";
import { messageOf, type Answer, type Metric } from "../lib/api.ts";
import { plural, value as show } from "../lib/format.ts";
import { runJob } from "../lib/jobs.ts";
import { PanelEdge, usePanelWidth } from "../ui/panel.tsx";
import { VoiceButton } from "../ui/voice.tsx";
import { Button, IconButton, Problem } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { Icon } from "../ui/icons.tsx";

export type View = "table" | "chart";
type Turn = {
  isPerson: boolean;
  text: string;
  command?: string | null;
  view?: View;
  next?: string[];
};
type Reply = {
  reply: string;
  command: string | null;
  view: View;
  next: string[];
  left: number;
};

/** Conversations stay until the page is closed. */
const conversations = new Map<string, Turn[]>();
const MOST_TURNS = 15,
  MOST_TEXT = 2000;

const exact = (time: number) => {
  const at = new Date(time);
  return Number.isNaN(at.getTime()) ? String(time) : at.toISOString();
};

/** What somebody is looking at, short enough to send. The figures say more than a few of many points would. */
export function summaryOf(
  command: string,
  answer: Answer | undefined,
  error: string | undefined,
): string {
  const lines = [`Command: ${command}`];
  if (error) lines.push(`It failed: ${error}`);
  else if (answer?.kind === "series") {
    const filled = answer.series.filter((series) => series.points.length);
    lines.push(
      `${plural(filled.length, "series", "series")} with ${plural(
        filled.reduce((sum, series) => sum + series.points.length, 0),
        "point",
      )}.`,
    );
    for (const { key, points } of filled.slice(0, 30)) {
      const values = points.flatMap(([, value]) =>
        value === null ? [] : [value],
      );
      if (!values.length) continue;
      const least = values.reduce((a, b) => Math.min(a, b)),
        most = values.reduce((a, b) => Math.max(a, b));
      const when = (value: number) =>
        exact(points.find((point) => point[1] === value)![0]);
      lines.push(
        values.length === 1
          ? `${key}: ${show(values[0])} at ${when(values[0]!)}`
          : `${key}: ${values.length} values, lowest ${show(least)} at ${when(least)}, highest ${show(most)} at ${when(most)}, average ${show(values.reduce((a, b) => a + b, 0) / values.length)}, first ${show(values[0])}, latest ${show(values.at(-1))} at ${exact(points.at(-1)![0])}`,
      );
    }
  } else if (answer?.kind === "names")
    lines.push(
      `${answer.names.length} names${answer.has_more ? ", and more" : ""}: ${answer.names.slice(0, 100).join(", ")}`,
    );
  else if (answer?.kind === "counts")
    lines.push(
      answer.columns.join(", "),
      ...answer.rows
        .slice(0, 60)
        .map(([name, numbers]) => `${name}: ${numbers.join(", ")}`),
    );
  else if (answer?.kind === "facts")
    lines.push(
      ...answer.facts.slice(0, 60).map(([name, fact]) => `${name}: ${fact}`),
    );
  else if (answer) lines.push(answer.text);
  return lines.join("\n").slice(0, 7500);
}

export type Assistant = ReturnType<typeof useAssistant>;

/** A conversation about one database. `onCommand` gets every command that Claude writes. */
export function useAssistant(
  databaseId: string,
  summary: () => string | undefined,
  onCommand: (command: string, view: View) => void,
) {
  const [turns, setTurns] = useState<Turn[]>(
    () => conversations.get(databaseId) ?? [],
  );
  const [isBusy, setBusy] = useState(false);
  const [step, setStep] = useState<string>();
  const [error, setError] = useState<unknown>();
  const [left, setLeft] = useState<number>();
  const asking = useRef<AbortController>(undefined);
  // An answer takes seconds, and somebody can do much in that time.
  const latest = useRef({ summary, onCommand });
  latest.current = { summary, onCommand };
  useEffect(
    () => void conversations.set(databaseId, turns),
    [databaseId, turns],
  );
  useEffect(() => () => asking.current?.abort(), []);

  const send = async (turns: Turn[]) => {
    asking.current?.abort();
    const { signal } = (asking.current = new AbortController());
    setTurns(turns);
    setError(undefined);
    setStep(undefined);
    setBusy(true);
    try {
      const reply = await runJob<Reply>(
        `/databases/${databaseId}/assistant`,
        {
          turns: turns
            .slice(-MOST_TURNS)
            .map(({ isPerson, text, command }) => ({
              is_person: isPerson,
              text,
              command: command ?? null,
            })),
          result: latest.current.summary() ?? null,
          clock: String(new Date()).slice(0, 100),
        },
        signal,
        setStep,
      );
      if (signal.aborted) return;
      setTurns([
        ...turns,
        {
          isPerson: false,
          text: reply.reply,
          command: reply.command,
          view: reply.view,
          next: reply.next,
        },
      ]);
      setLeft(reply.left);
      if (reply.command) latest.current.onCommand(reply.command, reply.view);
    } catch (error) {
      if (signal.aborted) return;
      setError(error);
    }
    setBusy(false);
  };
  return {
    turns,
    isBusy,
    step,
    error,
    left,
    ask: (text: string) => {
      if (text.trim() && !isBusy)
        void send([
          ...turns,
          { isPerson: true, text: text.trim().slice(0, MOST_TEXT) },
        ]);
    },
    retry: () => void send(turns),
    reset: () => {
      asking.current?.abort();
      setTurns([]);
      setError(undefined);
      setBusy(false);
    },
  };
}

/** Questions that make sense for the metrics this database has. */
function ideasFor(metrics: Metric[]): string[] {
  const gauge = metrics.find((metric) => !metric.name.endsWith("_total"))?.name,
    total = metrics.find((metric) => metric.name.endsWith("_total"))?.name;
  const spoken = (name: string) =>
    name.replace(/_total$/, "").replace(/[._:-]+/g, " ");
  return [
    "What is in this database?",
    ...(gauge
      ? [
          `What is the newest ${spoken(gauge)}?`,
          `How did ${spoken(gauge)} change today, in steps of 15 minutes?`,
        ]
      : []),
    ...(total
      ? [`When did ${spoken(total)} grow fastest in the last 24 hours?`]
      : []),
    ...(gauge ? [] : ["How do I store my first point?"]),
  ];
}

type Props = {
  assistant: Assistant;
  metrics: Metric[];
  onCommand: (command: string, view: View) => void;
  onClose: () => void;
};

export function AssistantPanel({
  assistant,
  metrics,
  onCommand,
  onClose,
}: Props) {
  const { turns, isBusy, step, error, left, ask, retry, reset } = assistant;
  const [text, setText] = useState("");
  const panel = usePanelWidth("nova-assistant-width", 400);
  const log = useRef<HTMLDivElement>(null);
  useEffect(() => {
    log.current?.scrollTo({ top: log.current.scrollHeight });
  }, [turns, isBusy, error]);
  const submit = () => {
    if (isBusy || !text.trim()) return;
    ask(text);
    setText("");
  };
  const suggestion =
    "block w-full rounded-lg border border-line px-3 py-2 text-left text-[13px] transition-colors hover:border-line-strong hover:bg-sunken";
  return (
    <aside
      aria-label="Assistant"
      onKeyDown={(event) => {
        if (event.key === "Escape") onClose();
      }}
      style={{ "--panel": `${panel.width}px` } as CSSProperties}
      className="fixed inset-y-0 right-0 z-40 flex w-full flex-col border-l border-line bg-surface max-xl:shadow-float sm:w-[24rem] xl:relative xl:z-auto xl:w-(--panel) xl:shrink-0"
    >
      <PanelEdge panel={panel} label="Width of the assistant" />
      <header className="flex h-12 shrink-0 items-center gap-2 border-b border-line pr-2 pl-4">
        <Icon name="assistant" className="text-accent" />
        <h2 className="title flex-1 text-[15px]">Assistant</h2>
        {turns.length > 0 && (
          <Button look="bare" size="small" onClick={reset}>
            New conversation
          </Button>
        )}
        <IconButton
          icon="close"
          label="Close the assistant"
          onClick={onClose}
        />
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
            <p className="title text-lg">Ask in your own words</p>
            <p className="mt-1.5 text-sm text-muted">
              Say what you want to know. The assistant writes the query, runs
              it, and explains what you see.
            </p>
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
            <div key={index} className="arrive text-sm">
              <p className="break-words whitespace-pre-wrap">
                <Spoken>{turn.text}</Spoken>
              </p>
              {turn.command && (
                <div className="mt-2.5 rounded-lg border border-line bg-sunken">
                  <code className="block px-3 py-2.5 font-mono text-[13px] leading-relaxed break-words">
                    <Command>{turn.command}</Command>
                  </code>
                  <div className="flex justify-end border-t border-line p-1">
                    <Button
                      look="bare"
                      size="small"
                      icon="play"
                      onClick={() =>
                        onCommand(turn.command!, turn.view ?? "table")
                      }
                    >
                      Run again
                    </Button>
                  </div>
                </div>
              )}
              {index === turns.length - 1 &&
                !isBusy &&
                Boolean(turn.next?.length) && (
                  <ul className="mt-3 space-y-1.5">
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
        )}
        {Boolean(error) && (
          <Problem onRetry={retry}>{messageOf(error)}</Problem>
        )}
        {/* Leaving the page ends a question, but it stays in the conversation. */}
        {!error && !isBusy && turns.at(-1)?.isPerson && (
          <Button look="quiet" size="small" onClick={retry}>
            Ask this again
          </Button>
        )}
      </div>
      <form
        onSubmit={(event) => (event.preventDefault(), submit())}
        className="shrink-0 border-t border-line p-3"
      >
        <div className="flex items-end gap-2 rounded-xl border border-line-strong p-1.5 pl-3 focus-within:border-accent">
          <textarea
            value={text}
            onChange={(event) => setText(event.target.value)}
            rows={2}
            maxLength={MOST_TEXT}
            aria-label="Your question"
            placeholder="Which room was warmest yesterday?"
            onKeyDown={(event) => {
              if (
                event.key === "Enter" &&
                !event.shiftKey &&
                !event.nativeEvent.isComposing
              )
                (event.preventDefault(), submit());
            }}
            className="max-h-40 min-w-0 flex-1 resize-none bg-transparent py-1 text-base [field-sizing:content] outline-none placeholder:text-faint sm:text-sm"
          />
          <VoiceButton text={text} onText={setText} disabled={isBusy} />
          <button
            type="submit"
            aria-label="Ask"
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
                ? `${plural(left, "question")} left today. `
                : "That was the last question for today. "}
            </b>
          )}
          Answers come from Claude and can be wrong. It sees your questions, the
          names in this database, and what its own queries find. It can read,
          but never change anything.
        </p>
      </form>
    </aside>
  );
}

/** Text in which `code` looks like code. */
const Spoken = ({ children }: { children: string }) => (
  <>
    {children.split(/`([^`\n]+)`/).map((part, index) =>
      index % 2 ? (
        <code
          key={index}
          className="rounded bg-sunken px-1 py-0.5 font-mono text-[13px]"
        >
          {part}
        </code>
      ) : (
        part
      ),
    )}
  </>
);
