import { useMemo, useState } from "react";
import { API_URL, call, messageOf, type Point, type Series } from "../lib/api.ts";
import { say } from "../lib/say.ts";
import { newKeys } from "../lib/session.tsx";
import { Button, Problem } from "../ui/basics.tsx";
import { Snippets, writeSnippets } from "../ui/code.tsx";
import { Board, type Found } from "./board.tsx";
import { Strip } from "./strip.tsx";
import type { Form, View } from "./view.ts";

const MINUTE = 60_000, DAY = 1440 * MINUTE;
const ROOMS: [name: string, middle: number, swing: number, phase: number][] = [["cellar", 13, 0.4, 0.2], ["dining", 21.5, 1.1, 0.55], ["kitchen", 24.5, 2.6, 0.1]];

/** Between -1 and 1, and the same for the same number. */
const uneven = (seed: number) => {
  const part = Math.sin(seed * 12.9898) * 43758.5453;
  return (part - Math.floor(part)) * 2 - 1;
};

/** A made-up temperature. It is always the same, so nothing on the page looks as if it was measured. */
const readingAt = ([, middle, swing, phase]: (typeof ROOMS)[number], minute: number) =>
  middle + swing * Math.sin((minute / 1440 + phase) * 2 * Math.PI) + swing * 0.22 * Math.sin((minute / 47 + phase) * 2 * Math.PI) + swing * 0.2 * Math.sin((minute / 203 + phase * 3) * 2 * Math.PI) + 0.05 * swing * uneven(minute + phase);

function exampleOf(from: number, to: number): Found {
  const step = Math.max(Math.ceil((to - from) / MINUTE / 180), 1) * MINUTE;
  const times = Array.from({ length: Math.floor((to - from) / step) + 1 }, (_, index) => Math.ceil(from / step) * step + index * step).filter((time) => time <= to);
  const series = (by: number): Series[] => ROOMS.map((room) => {
    const points = times.map((time): Point => [time, readingAt(room, (time % DAY) / MINUTE) + by * room[2] * (0.19 + 0.05 * uneven(time / MINUTE + by + room[3]))]);
    return { key: `temperature{room="${room[0]}"}`, metric: "temperature", labels: [["room", room[0]]], points };
  });
  return { series: series(0), low: series(-1), high: series(1), from, to };
}

type Props = { database: string; onFilled: () => void };

/** Explore before there is any data: two ways to begin, and what it will look like. */
export function Example({ database, onFilled }: Props) {
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [now] = useState(() => Math.floor(Date.now() / MINUTE) * MINUTE);
  const [period, setPeriod] = useState<[number, number]>([now - 360 * MINUTE, now]);
  const [form, setForm] = useState<Form>();
  const found = useMemo(() => exampleOf(...period), [period]);
  const day = useMemo(() => exampleOf(now - DAY, now).series[2]!.points, [now]);
  const view: View = { metric: "temperature", show: "avg", by: "room", range: "6h", every: "2m", where: [], period, form };

  const fill = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await call("POST", `/databases/${database}/sample`);
      say("It is being filled. The page changes by itself.");
      // It takes a moment until the first points are there. The page then changes by itself.
      onFilled();
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };
  return (
    <>
      <section className="grid items-start gap-x-14 gap-y-8 lg:grid-cols-[minmax(0,1fr)_minmax(0,1fr)]">
        <div className="lg:pt-2">
          <h1 className="display-small max-w-[15ch] text-[clamp(1.9rem,3.6vw,2.75rem)]">Ask your data anything, one word at a time</h1>
          <p className="mt-4 max-w-[46ch] text-[17px] text-muted">This database is still empty. Fill it with a simulated café to try everything, or send a first point of your own. The page changes as soon as something arrives.</p>
          <div className="mt-6"><Button size="large" isBusy={isBusy} onClick={fill}>{isBusy ? "Filling it…" : "Fill it with sample data"}</Button></div>
          {Boolean(error) && <div className="mt-4 max-w-md"><Problem>{messageOf(error)}</Problem></div>}
        </div>
        <div className="min-w-0">
          <h2 className="mb-2 text-sm font-semibold">Or send the first point</h2>
          <Snippets snippets={writeSnippets(API_URL, newKeys.get(database) ?? "nova_your_key")} />
        </div>
      </section>
      <section aria-label="Example" className="mt-12">
        <div className="mb-3 flex flex-wrap items-baseline justify-between gap-x-6 gap-y-1">
          <h2 className="title text-lg">What it will look like</h2>
          <p className="text-[13px] text-muted">An example with made-up temperatures. Try it, nothing is saved.</p>
        </div>
        <div className="rounded-xl border border-dashed border-line-strong bg-surface">
          <p className="title border-b border-line px-4 py-4 text-lg font-medium text-muted sm:px-5">Show the <span className="text-ink">average</span> of <span className="font-mono text-[0.88em] text-ink">temperature</span> for <span className="text-ink">each room</span> over the last <span className="text-ink">6 hours</span></p>
          <Board found={found} view={view} subject="example" onForm={setForm} onZoom={(from, to) => setPeriod([from, to])}
            strip={<Strip points={day} from={now - DAY} to={now} period={period} label="The last 24 hours" onChange={(period) => setPeriod(period)} />} />
        </div>
      </section>
    </>
  );
}
