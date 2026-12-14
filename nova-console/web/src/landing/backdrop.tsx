import { useEffect, useRef, type RefObject } from "react";
import { LiveStar, type Status } from "./live-star.ts";
import type { Label, View, World } from "./world/scene.ts";

export type Control = { setPaused: (isPaused: boolean) => void };
type Props = {
  /** The parts of the page that the story follows: four chapters, the part with the chart, and the end. */
  chapters: RefObject<(HTMLElement | null)[]>;
  control: RefObject<Control | undefined>;
  onStatus: (status: Status) => void;
  onStep: (step: number) => void;
  onFailure: () => void;
};

const READINGS = [`temperature{room="cellar"}`, `web.latency_ms{page="menu"}`, `power_watts{device="oven"}`];
/** Where each chapter is at rest, for people who don't want movement. */
const STILLS = [0, 1.2, 2.46, 3.3, 4.6];

export const hasWebGL = () => {
  try { return Boolean(document.createElement("canvas").getContext("webgl2")); } catch { return false; }
};

type Chart = { left: number; top: number; right: number; bottom: number; heights: number[]; color: [number, number, number] };

/** The line of the temperature in the chart of the page. Its place is in pixels, from the corner of the chart. */
function chartOf(chart: SVGSVGElement): Chart | null {
  let best: { points: [number, number][]; extent: number; path: SVGPathElement } | null = null;
  for (const path of chart.querySelectorAll<SVGPathElement>("path:not([fill-opacity])")) {
    const points = [...(path.getAttribute("d") ?? "").matchAll(/(-?[\d.]+)[ ,](-?[\d.]+)/g)].map((match) => [Number(match[1]), Number(match[2])] as [number, number]);
    if (points.length < 12) continue;
    const heights = points.map(([, y]) => y), extent = Math.max(...heights) - Math.min(...heights);
    if (!best || extent > best.extent) best = { points, extent, path };
  }
  if (!best) return null;
  const { points } = best;
  const xs = points.map(([x]) => x), ys = points.map(([, y]) => y);
  const [left, right, top, bottom] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)];
  let index = 0;
  const heights = Array.from({ length: 128 }, (_, sample) => {
    const x = left + ((right - left) * sample) / 127;
    while (index < points.length - 2 && points[index + 1]![0] < x) index++;
    const [a, from] = points[index]!, [b, to] = points[index + 1]!;
    const y = from + ((to - from) * Math.min(Math.max((x - a) / (b - a || 1), 0), 1));
    return 1 - (y - top) / (bottom - top || 1);
  });
  const parts = getComputedStyle(best.path).stroke.match(/[\d.]+/g)?.map(Number) ?? [];
  return {
    left, right, top, bottom, heights,
    color: parts.length >= 3 ? [parts[0]! / 255, parts[1]! / 255, parts[2]! / 255] : [0.5, 0.6, 1],
  };
}

/**
 * The scene behind the story, which stays where it is while the page scrolls over it. Everything that it shows is
 * also in the text of the page, so it is hidden from screen readers.
 */
export function Backdrop({ chapters, control, onStatus, onStep, onFailure }: Props) {
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const element = box.current!;
    const canvas = document.createElement("canvas");
    canvas.className = "absolute inset-0 size-full opacity-0 transition-opacity duration-1000";
    element.prepend(canvas);
    const isCalm = matchMedia("(prefers-reduced-motion: reduce)").matches;
    const stopping = new AbortController(), { signal } = stopping;
    let world: World | undefined, frame = 0, last = 0, frozen = isCalm ? -1 : 0, drawn = "";
    let chart: { svg: SVGSVGElement; line: Chart | null } | null = null, chartAt = 0, still = 0;
    let isLost = false, losses = 0, patience: ReturnType<typeof setTimeout> | undefined;
    const live = new LiveStar(onStatus, () => { if (isCalm) (frozen = live.now()), draw(0); });

    /** What can be seen now, or nothing if the scene is hidden behind other parts of the page. */
    const look = (): View | null => {
      const height = innerHeight, parts = chapters.current!;
      const end = parts[5]?.getBoundingClientRect();
      const isNarrow = innerWidth < height;
      if (end && end.top < height) {
        // On a phone the star is above the text, and it leaves the screen with it.
        const lift = isNarrow ? Math.max(element.clientHeight * 0.2 + 100 - parts[5]!.firstElementChild!.getBoundingClientRect().top, 0) : 0;
        return end.bottom > 0 ? { place: isCalm ? 7 : 6 + Math.min((height - end.top) / Math.min(end.height, height), 1), chart: null, landed: 0, lift } : null;
      }
      const ask = parts[4]!.getBoundingClientRect();
      if (ask.bottom < 0) return null;
      let index = 4;
      while (index > 0 && parts[index]!.getBoundingClientRect().top > (isCalm ? height / 2 : 0)) index--;
      const part = parts[index]!.getBoundingClientRect();
      const place = isCalm ? STILLS[index]! : index + Math.min(Math.max(-part.top / (index === 4 ? height : part.height), 0), 0.9999);
      // There the planet begins below the text of the first part.
      const first = isNarrow && place < 0.6 ? parts[0]!.querySelector("p")!.getBoundingClientRect().bottom - parts[0]!.getBoundingClientRect().top : 0;
      const lift = Math.min(element.clientHeight * 0.51 - first - 24, 0) * (1 - Math.min(place / 0.6, 1));
      const svg = !isCalm && ask.top < height ? parts[4]!.querySelector("[data-answer] clipPath")?.closest("svg") : null;
      if (!svg) return { place, chart: null, landed: 0, lift };
      // The shape of the line is read from time to time, but its place has to be right in each picture.
      if (performance.now() - chartAt > 250 || chart?.svg !== svg) (chart = { svg, line: chartOf(svg) }), (chartAt = performance.now());
      const { line } = chart!, box = svg.getBoundingClientRect();
      if (!line) return { place, chart: null, landed: 0, lift };
      const { clientWidth: wide, clientHeight: high } = element;
      // The light arrives while the chart comes up. It is there at the latest when this part fills the screen, if the chart can be seen then.
      const middle = (box.top + box.height / 2) / height, atRest = middle - ask.top / height;
      const last = atRest < 1.05 ? Math.max(atRest + 0.05, 0.76) : 0.76;
      return {
        place, lift, landed: Math.min(Math.max((1.5 - middle) / (1.5 - last), 0), 1),
        chart: { heights: line.heights, color: line.color, left: (box.left + line.left) / wide, right: (box.left + line.right) / wide, top: (box.top + line.top) / high, bottom: (box.top + line.bottom) / high },
      };
    };

    const draw = (elapsed: number) => {
      const view = world && !isLost && look();
      if (!world || !view) return;
      const now = frozen > 0 ? frozen : live.now();
      // While it is paused, only scrolling changes the picture.
      const state = frozen ? `${view.place.toFixed(4)} ${view.landed.toFixed(3)} ${view.lift.toFixed()} ${innerWidth} ${innerHeight}` : "";
      if (frozen && !isCalm && state === drawn && elapsed > 0 && ++still > 60) return;
      if (state !== drawn) still = 0;
      drawn = state;
      world.draw(view, elapsed, now);
      // The real line takes the place of the light.
      if (chart) chart.svg.style.opacity = !chart.line || world.landed > 0.995 ? "" : Math.max((world.landed - 0.86) / 0.14, 0).toFixed(2);
    };

    const animate = (time: number) => {
      frame = requestAnimationFrame(animate);
      draw(last ? Math.max(time - last, 1) : 16);
      last = time;
    };
    const update = () => {
      const isSeen = !document.hidden && look() !== null;
      live.want(isSeen && !frozen);
      if (isCalm) return void (isSeen && draw(0));
      if (isSeen && !frame && world) (last = 0), (frame = requestAnimationFrame(animate));
      if (!isSeen && frame) cancelAnimationFrame(frame), (frame = 0);
    };
    const resize = () => {
      world?.resize(element.clientWidth, element.clientHeight);
      if (isCalm || frozen) draw(0);
    };
    let wasSeen: boolean | null = null;
    const scroll = () => {
      const isSeen = look() !== null;
      if (isCalm) draw(0);
      if (isSeen !== wasSeen) (wasSeen = isSeen), update();
    };

    const start = async () => {
      try {
        const { World, loadLand } = await import("./world/scene.ts");
        const land = await loadLand(signal);
        if (signal.aborted) return;
        const labels: Label[] = [...element.querySelectorAll<HTMLElement>("[data-label]")].map((label) => ({ element: label, value: label.querySelector("b")! }));
        world = new World({ canvas, labels, ticks: [...element.querySelectorAll<HTMLElement>("[data-tick]")], onStep }, land, live);
        world.resize(element.clientWidth, element.clientHeight);
        canvas.classList.replace("opacity-0", "opacity-100");
        update();
      } catch (error) {
        if (signal.aborted) return;
        console.warn("The scene can't be shown.", error);
        onFailure();
      }
    };
    control.current = {
      setPaused(isPaused) {
        frozen = isPaused ? live.now() : 0;
        update();
      },
    };
    addEventListener("scroll", scroll, { passive: true, signal });
    document.addEventListener("visibilitychange", update, { signal });
    if (!isCalm && matchMedia("(pointer: fine)").matches) addEventListener("pointermove", (event) => world?.point((event.clientX / innerWidth) * 2 - 1, 1 - (event.clientY / innerHeight) * 2), { passive: true, signal });
    // A browser can take the graphics away, for example when memory is short. Mostly it gives them back soon.
    const wait = () => {
      patience = setTimeout(() => (document.hidden ? wait() : onFailure()), 6000);
    };
    canvas.addEventListener("webglcontextlost", (event) => {
      event.preventDefault();
      if (++losses > 2) return onFailure();
      isLost = true;
      canvas.classList.replace("opacity-100", "opacity-0");
      if (chart) chart.svg.style.opacity = "";
      wait();
    }, { signal });
    const restore = () => {
      isLost = false;
      drawn = "";
      world?.restore();
      canvas.classList.replace("opacity-0", "opacity-100");
      update();
    };
    // The renderer listens to this too, and it has to be ready first.
    canvas.addEventListener("webglcontextrestored", () => (clearTimeout(patience), (patience = setTimeout(restore))), { signal });
    const size = new ResizeObserver(resize);
    size.observe(element);
    live.want(!isCalm);
    // The text and the buttons come first.
    const waiting = setTimeout(start, 60);
    return () => {
      stopping.abort();
      if (chart) chart.svg.style.opacity = "";
      clearTimeout(waiting);
      clearTimeout(patience);
      cancelAnimationFrame(frame);
      size.disconnect();
      live.stop();
      world?.stop();
      canvas.remove();
    };
  }, []);

  return (
    <div ref={box} aria-hidden data-theme="dark" className="pointer-events-none fixed inset-x-0 top-0 h-lvh overflow-hidden bg-ground font-mono text-[12px]">
      {READINGS.map((name) => (
        <div key={name} data-label className="invisible absolute top-0 left-0 will-change-transform">
          <div className="absolute bottom-0 left-0 whitespace-nowrap">
            <div className="translate-x-[calc(var(--push)-0.75rem)] rounded-md bg-[rgb(11_13_26/82%)] px-3 py-1.5"><span className="text-muted">{name}</span> <b className="figures ml-1.5 font-semibold text-ink" /></div>
            <div className="w-px bg-linear-to-b from-[#ffc078] to-[#e0609b]" style={{ height: "var(--stalk)" }} />
          </div>
          <span className="absolute -top-[3px] -left-[3px] size-[7px] rounded-full bg-[#ffe2b2]" />
        </div>
      ))}
      {Array.from({ length: 6 }, (_, index) => <span key={index} data-tick className="figures absolute top-0 left-0 text-[11px] text-faint opacity-0" />)}
    </div>
  );
}
