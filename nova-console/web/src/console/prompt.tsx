import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { get, type Label, type Metric } from "../lib/api.ts";
import { Button } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { complete, metricIn } from "./complete.ts";

type PromptProps = {
  input: React.RefObject<HTMLTextAreaElement | null>;
  text: string;
  onChange: (text: string) => void;
  onRun: (text: string) => void;
  isBusy: boolean;
  history: string[];
  databaseId: string;
  metrics: Metric[];
};

/** The line to type in, with colors, earlier commands, and what can come next. */
export function Prompt({
  input,
  text,
  onChange,
  onRun,
  isBusy,
  history,
  databaseId,
  metrics,
}: PromptProps) {
  const [cursor, setCursor] = useState(text.length);
  const [back, setBack] = useState(-1);
  const [isOpen, setOpen] = useState(false);
  /** The offer that the arrow keys went to. Until then, Enter runs the command. */
  const [chosen, setChosen] = useState(-1);
  const [labels, setLabels] = useState<Record<string, Label[]>>({});
  const asked = useRef(new Set<string>()),
    moved = useRef<number>(undefined);
  const mark = useRef<HTMLSpanElement>(null),
    list = useRef<HTMLUListElement>(null);
  const [place, setPlace] = useState({ left: 0, top: 0 });

  const names = useMemo(() => metrics.map((metric) => metric.name), [metrics]);
  const before = text.slice(0, cursor);
  const { start, offers, hint } = useMemo(
    () =>
      complete(before, {
        metrics: names,
        labelsOf: (metric) => labels[metric] ?? [],
      }),
    [before, names, labels],
  );
  const isOffering = isOpen && offers.length > 0;
  const active = Math.min(Math.max(chosen, 0), offers.length - 1);

  // The labels of a metric are asked for once, as soon as it is clear which one is meant.
  const metric = metricIn(before, names);
  useEffect(() => {
    if (!metric || asked.current.has(metric)) return;
    asked.current.add(metric);
    get<Label[]>(
      `/databases/${databaseId}/metrics/${encodeURIComponent(metric)}/labels`,
    ).then(
      (found) => setLabels((labels) => ({ ...labels, [metric]: found })),
      () => asked.current.delete(metric),
    );
  }, [metric, databaseId]);

  useLayoutEffect(() => {
    if (isOffering && mark.current)
      setPlace({
        left: mark.current.offsetLeft,
        top: mark.current.offsetTop + mark.current.offsetHeight,
      });
  }, [isOffering, start, text]);
  useEffect(() => {
    if (isOffering)
      list.current?.children[active]?.scrollIntoView({ block: "nearest" });
  }, [isOffering, active]);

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
    if (moved.current !== undefined)
      input.current?.setSelectionRange(moved.current, moved.current);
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
    } else if (
      event.key === "Tab" &&
      !event.shiftKey &&
      text &&
      offers.length
    ) {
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
      setChosen(
        chosen < 0
          ? step > 0
            ? 0
            : offers.length - 1
          : (active + step + offers.length) % offers.length,
      );
    } else if (step && history.length && (step < 0 || back >= 0)) {
      event.preventDefault();
      const at = Math.min(Math.max(back - step, -1), history.length - 1);
      setBack(at);
      const old = history[at] ?? "";
      replace(old, old.length, false);
    }
  };

  const layer =
    "col-start-1 row-start-1 w-full whitespace-pre-wrap [overflow-wrap:anywhere] font-mono text-[16px] leading-[1.6] sm:text-[15px]";
  return (
    <div>
      <form
        onSubmit={(event) => (event.preventDefault(), run())}
        className="relative z-10 flex items-start gap-3 rounded-xl border border-line-strong bg-surface p-3 pl-5 focus-within:border-accent"
      >
        <span
          aria-hidden
          className="py-1.5 font-mono text-[16px] leading-[1.6] text-accent select-none sm:text-[15px]"
        >
          &gt;
        </span>
        <div className="relative grid min-w-0 flex-1 py-1.5">
          <pre
            aria-hidden
            className={`${layer} pointer-events-none min-h-[1.6em]`}
          >
            <Command>{`${text} `}</Command>
          </pre>
          <pre aria-hidden className={`${layer} pointer-events-none invisible`}>
            {text.slice(0, start)}
            <span ref={mark}>{"​"}</span>
          </pre>
          <textarea
            ref={input}
            value={text}
            rows={1}
            spellCheck={false}
            autoCapitalize="off"
            autoCorrect="off"
            autoComplete="off"
            aria-label="Command"
            placeholder="QUERY temperature -1h now AVG EVERY 5m"
            role="combobox"
            aria-expanded={isOffering}
            aria-controls="offers"
            aria-autocomplete="list"
            aria-activedescendant={
              isOffering && chosen >= 0 ? `offer-${active}` : undefined
            }
            aria-describedby="command-hint"
            onChange={(event) => {
              const text = event.target.value.replaceAll(/\s*\n\s*/g, " ");
              change(
                text,
                event.target.value === text
                  ? event.target.selectionStart
                  : text.length,
                Boolean(text),
              );
              setBack(-1);
            }}
            onSelect={(event) => setCursor(event.currentTarget.selectionEnd)}
            onKeyDown={press}
            onBlur={() => setOpen(false)}
            className={`${layer} resize-none overflow-hidden bg-transparent text-transparent caret-[var(--ink)] outline-none placeholder:text-faint`}
          />
          {isOffering && (
            <div
              className="absolute z-30 -ml-2 w-max max-w-full min-w-60 overflow-hidden rounded-lg border border-line bg-surface shadow-float"
              style={{
                top: place.top + 4,
                left: `min(${place.left}px, max(0px, 100% - 24rem))`,
              }}
            >
              <ul
                ref={list}
                id="offers"
                role="listbox"
                aria-label="What can come next"
                className="max-h-64 overflow-y-auto p-1"
              >
                {offers.map((offer, index) => (
                  // The text keeps the focus, so nothing closes before the click arrives.
                  <li
                    key={offer.text}
                    id={`offer-${index}`}
                    role="option"
                    aria-selected={index === active}
                    onPointerDown={(event) => event.preventDefault()}
                    onClick={() => accept(index)}
                    className={`flex cursor-pointer items-baseline justify-between gap-8 rounded-md px-2 py-1 ${index === active ? "bg-accent-soft" : "hover:bg-sunken"}`}
                  >
                    <span className="truncate font-mono text-[13px]">
                      {offer.text}
                    </span>
                    {offer.note && (
                      <span className="text-[13px] whitespace-nowrap text-muted">
                        {offer.note}
                      </span>
                    )}
                  </li>
                ))}
              </ul>
              <p
                aria-hidden
                className="max-w-96 border-t border-line px-3 py-2 text-[13px] text-muted"
              >
                {hint}.
                <span className="max-sm:hidden">
                  {" "}
                  Tab completes, Enter {chosen < 0 ? "runs" : "chooses"}.
                </span>
              </p>
            </div>
          )}
        </div>
        <Button type="submit" isBusy={isBusy} disabled={!text.trim()}>
          Run
        </Button>
      </form>
      <p
        id="command-hint"
        className={`mt-2.5 px-1 text-[13px] text-muted ${isOffering ? "opacity-0" : ""}`}
      >
        {hint}.
      </p>
    </div>
  );
}
