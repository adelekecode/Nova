import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react";
import { useLocation } from "react-router";
import { Button, useModal } from "./basics.tsx";
import { Icon } from "./icons.tsx";

/** One stop of a tour. Without a place, or when the place isn't on the page, it stands in the middle. */
type Stop = { at?: string; title: string; text: string };

const pages = 'nav[aria-label="Database"]';
const key = /Mac|iPhone|iPad/.test(navigator.platform) ? "⌘K" : "Ctrl K";

/** What each page can do, for people who are new to it. */
const TOURS: Record<string, Stop[]> = {
  databases: [
    {
      title: "Welcome to Nova Console",
      text: "Nova is a database for measurements over time: temperatures, prices, requests, anything with a time and a number. Here you create databases, send data, ask questions, and watch it all in charts.",
    },
    {
      at: '[data-tour="new-database"]',
      title: "Create a database",
      text: "Each database runs on its own, with its own keys. It starts in seconds, and you can add sample data to try everything at once.",
    },
    {
      title: "Go anywhere quickly",
      text: `Press ${key} at any time to open a database, jump to a page, or run a command.`,
    },
  ],
  overview: [
    {
      title: "The overview of your database",
      text: "How much it holds, how fast points arrive, and what it stores most. The numbers update by themselves.",
    },
    {
      at: pages,
      title: "Everything a database can do",
      text: "Explore metrics without writing queries, keep charts on dashboards, browse and edit points, write queries, connect your apps, and change settings.",
    },
    {
      at: `${pages} a[href$="/connect"]`,
      title: "Send your data",
      text: "Connect shows your keys, the code for your language, and how to use Grafana. On Data, you can also import a file.",
    },
    {
      title: "Ask in your own words",
      text: "On Query and Dashboards, Claude can answer questions about your data and build charts from what you describe, typed or spoken.",
    },
  ],
  explore: [
    {
      title: "Explore without writing a query",
      text: "Choose a metric, filter it by its labels, and choose a period and steps. The chart shows the answer at once.",
    },
    {
      at: 'section[aria-label="Chart"]',
      title: "Read the chart",
      text: "Point at a line to see its values, drag across the chart to zoom in, and click a name to show one series alone.",
    },
    {
      at: `${pages} a[href$="/dashboards"]`,
      title: "Keep what you find",
      text: "Save opens a chart on a dashboard, or keeps the query to run again later.",
    },
  ],
  dashboards: [
    {
      title: "Charts that stay up to date",
      text: "A dashboard is a page of charts and numbers that refresh by themselves. Make one for each part of what you measure.",
    },
    {
      at: '[data-tour="designer"], [data-tour="dashboards-start"]',
      title: "Describe it, and Claude builds it",
      text: 'Say what you want to see, such as "compare the memory of web and database servers this week, as bars". Claude looks at your data, tries every chart, and shows them before you keep them. The microphone lets you speak instead of typing.',
    },
    {
      at: '[data-tour="add-chart"]',
      title: "Or build a chart yourself",
      text: "Choose a metric or write a query, and show it as lines, areas, bars, a number, or a table.",
    },
    {
      at: '[data-tour="period"]',
      title: "Change the period",
      text: "See every chart for the last hour, day, week, or month at once.",
    },
    {
      at: '[data-tour="charts"]',
      title: "Arrange the charts",
      text: "The menu of each chart changes it, makes it wider, moves it, or opens its query.",
    },
  ],
  data: [
    {
      title: "Your points, as a table",
      text: "Browse every point of a metric, sort it, and filter it by its labels.",
    },
    {
      at: '[data-tour="metrics"]',
      title: "Choose a metric",
      text: "Find a metric by typing part of its name. Drag the edge to make this list wider.",
    },
    {
      at: 'a[href$="/import"]',
      title: "Import a file",
      text: "Bring in points from a file. Large files are sent in parts in the background, and you can go on working meanwhile.",
    },
  ],
  query: [
    {
      title: "Ask anything with a query",
      text: "Write commands in Nova's language, with suggestions as you type. Each tab keeps its own query.",
    },
    {
      at: '[data-tour="prompt"]',
      title: "Write and run",
      text: "Type a command such as QUERY temperature -1h now, and press Enter. The answer shows as a chart or a table.",
    },
    {
      at: '[data-tour="metrics"]',
      title: "Start from a metric",
      text: "Click a metric to query its last hour. Drag the edge to make this list wider.",
    },
    {
      at: '[data-tour="ask"], aside[aria-label="Assistant"]',
      title: "Or just ask",
      text: "The assistant turns your question into a query, looks at the data itself, and explains what it found. Speak or type, and drag its edge to make it wider.",
    },
  ],
  connect: [
    {
      title: "Connect your apps",
      text: "Create keys, copy the code that sends points from your language, and connect Grafana to see your data there.",
    },
    {
      at: pages,
      title: "Then watch it arrive",
      text: "Points show on Overview and Explore within seconds.",
    },
  ],
  settings: [
    {
      title: "Settings of this database",
      text: "Rename it, stop or start it, see how long points are kept, and delete it when you no longer need it.",
    },
  ],
};

/** Which tour belongs to a path such as /app/<id>/query. */
function tourOf(path: string): string | undefined {
  const parts = path.split("/").filter(Boolean);
  if (parts[0] !== "app") return undefined;
  if (parts.length === 1) return "databases";
  const page = parts[2] ?? "overview";
  return page in TOURS ? page : undefined;
}

/** The only tour that opens by itself. */
const FIRST = "databases";
const SEEN = "nova-tours-seen";
function seen(): string[] {
  try {
    return JSON.parse(localStorage.getItem(SEEN) ?? "[]") as string[];
  } catch {
    return [];
  }
}
function markSeen(tour: string) {
  try {
    localStorage.setItem(SEEN, JSON.stringify([...new Set([...seen(), tour])]));
  } catch {
    /* Then it shows again next time. */
  }
}

const Context = createContext<{ start: () => void; hasTour: boolean }>({
  start: () => {},
  hasTour: false,
});

/** Starts the tour of the page that is open. */
export const useTour = () => useContext(Context);

/**
 * Shows the tour of the page that is open whenever somebody asks, with "Show me around". Only the first page opens its
 * tour by itself, once, for somebody who has never seen a tour. No other page interrupts anyone.
 */
export function TourGuide({ children }: { children: ReactNode }) {
  const { pathname } = useLocation();
  const tour = tourOf(pathname);
  const [running, setRunning] = useState<{ tour: string; stops: Stop[] }>();
  const start = useCallback(() => {
    if (!tour) return;
    // Places that aren't on the page are left out, so that no stop points at nothing.
    const stops = TOURS[tour]!.filter(
      (stop) => !stop.at || document.querySelector(stop.at),
    );
    if (stops.length) setRunning({ tour, stops });
  }, [tour]);
  useEffect(() => {
    setRunning(undefined);
    if (tour !== FIRST || seen().length) return;
    // After the page has had time to show what the stops point at. Seen from the moment it opens, so that leaving
    // the page in the middle doesn't bring it back.
    const timer = setTimeout(() => {
      markSeen(tour);
      start();
    }, 1200);
    return () => clearTimeout(timer);
  }, [tour, start]);
  const end = () => {
    if (running) markSeen(running.tour);
    setRunning(undefined);
  };
  return (
    <Context.Provider value={{ start, hasTour: Boolean(tour) }}>
      {children}
      {running && <Walk key={running.tour} stops={running.stops} onEnd={end} />}
    </Context.Provider>
  );
}

type Box = { top: number; left: number; width: number; height: number };
const PAD = 6,
  GAP = 12,
  CARD = 340;

function Walk({ stops, onEnd }: { stops: Stop[]; onEnd: () => void }) {
  const [index, setIndex] = useState(0);
  const [box, setBox] = useState<Box>();
  const over = useRef<HTMLDialogElement>(null);
  const card = useRef<HTMLDivElement>(null);
  useModal(over, true);
  const stop = stops[index]!;
  const isLast = index === stops.length - 1;
  const go = (by: number) =>
    isLast && by > 0
      ? onEnd()
      : setIndex((now) => Math.min(Math.max(now + by, 0), stops.length - 1));

  // The place is followed while the page scrolls or changes size.
  useLayoutEffect(() => {
    const element = stop.at ? document.querySelector(stop.at) : null;
    element?.scrollIntoView({ block: "nearest", behavior: "smooth" });
    let frame = 0,
      last = "";
    const follow = () => {
      const rect = element?.getBoundingClientRect();
      const next =
        rect && rect.width
          ? {
              top: rect.top - PAD,
              left: rect.left - PAD,
              width: rect.width + 2 * PAD,
              height: rect.height + 2 * PAD,
            }
          : undefined;
      const text = JSON.stringify(next ?? null);
      if (text !== last) ((last = text), setBox(next));
      frame = requestAnimationFrame(follow);
    };
    follow();
    return () => cancelAnimationFrame(frame);
  }, [stop.at]);
  useEffect(() => card.current?.focus(), [index]);
  useEffect(() => {
    const press = (event: KeyboardEvent) => {
      if (event.key === "ArrowRight") go(1);
      else if (event.key === "ArrowLeft") go(-1);
    };
    addEventListener("keydown", press);
    return () => removeEventListener("keydown", press);
  });

  const width = Math.min(CARD, innerWidth - 24);
  let place: CSSProperties;
  if (!box)
    place = { top: "50%", left: "50%", transform: "translate(-50%, -50%)" };
  else {
    const below = innerHeight - (box.top + box.height),
      right = innerWidth - (box.left + box.width);
    const clampLeft = (left: number) =>
      Math.min(Math.max(left, 12), innerWidth - width - 12);
    // Beside a tall place such as a side panel, otherwise below or above it.
    if (
      box.height > innerHeight * 0.5 &&
      Math.max(box.left, right) > width + 2 * GAP
    )
      place = {
        top: Math.min(Math.max(box.top + 24, 12), innerHeight - 260),
        left:
          right > box.left
            ? box.left + box.width + GAP
            : box.left - width - GAP,
      };
    else if (below > 240 || below > box.top)
      place = { top: box.top + box.height + GAP, left: clampLeft(box.left) };
    else
      place = {
        bottom: innerHeight - box.top + GAP,
        left: clampLeft(box.left),
      };
  }

  return (
    <dialog
      ref={over}
      onClose={onEnd}
      aria-labelledby="tour-title"
      className="fixed inset-0 m-0 h-full max-h-none w-full max-w-none overflow-hidden bg-transparent p-0 backdrop:bg-transparent"
    >
      {/* Clicks outside the card end the tour, as nothing else can be used meanwhile. */}
      <div className="absolute inset-0" onClick={onEnd} />
      <div
        aria-hidden
        className="pointer-events-none absolute rounded-xl transition-all duration-300 ease-out"
        style={
          box
            ? {
                ...box,
                boxShadow:
                  "0 0 0 2px var(--accent), 0 0 0 9999px rgb(0 0 0 / 0.5)",
              }
            : {
                top: "50%",
                left: "50%",
                width: 0,
                height: 0,
                boxShadow: "0 0 0 9999px rgb(0 0 0 / 0.5)",
              }
        }
      />
      <div
        ref={card}
        role="group"
        aria-labelledby="tour-title"
        aria-describedby="tour-text"
        tabIndex={-1}
        style={{ ...place, width }}
        className="arrive absolute rounded-xl border border-line bg-surface p-5 shadow-float outline-none"
      >
        <div className="mb-2 flex items-center gap-2 text-[12px] font-semibold text-accent">
          <Icon name="help" size={14} />
          <span className="figures">
            {index + 1} of {stops.length}
          </span>
        </div>
        <h2 id="tour-title" className="title text-[17px]">
          {stop.title}
        </h2>
        <p id="tour-text" className="mt-1.5 text-sm text-muted">
          {stop.text}
        </p>
        <div className="mt-5 flex items-center gap-2">
          <div className="mr-auto flex gap-1" aria-hidden>
            {stops.map((_, at) => (
              <span
                key={at}
                className={`h-1.5 rounded-full transition-all ${at === index ? "w-4 bg-accent" : "w-1.5 bg-line-strong"}`}
              />
            ))}
          </div>
          {!isLast && (
            <Button look="bare" size="small" onClick={onEnd}>
              Skip
            </Button>
          )}
          {index > 0 && (
            <Button look="quiet" size="small" onClick={() => go(-1)}>
              Back
            </Button>
          )}
          <Button size="small" onClick={() => go(1)}>
            {isLast ? "Done" : "Next"}
          </Button>
        </div>
      </div>
    </dialog>
  );
}

/** Starts the tour of the open page again. It isn't there on pages without one. */
export function TourButton({ className }: { className: string }) {
  const { start, hasTour } = useTour();
  if (!hasTour) return null;
  return (
    <button type="button" className={className} onClick={start}>
      <Icon name="help" />
      Show me around
    </button>
  );
}
