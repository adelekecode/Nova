import { useEffect, useRef, useState } from "react";
import { count, duration, tick } from "../lib/format.ts";
import { LiveStar, type Status } from "../landing/live-star.ts";
import { Command } from "../ui/code.tsx";

/** The first time, the star draws its curve in this time. */
const ENTRANCE = 1800;
const BELOW = 28, ABOVE = 52;
/** The oldest part, which fades away. */
const FADED = 0.22;

// The figure is always on a dark ground, so its colors are fixed. Cool when faint, and warm when bright.
const COLORS = ["101 116 240", "140 112 232", "224 96 155", "255 160 92", "255 226 178"] as const;
const STOPS = [0, 0.22, 0.5, 0.78, 1] as const;

type Control = { setPaused: (isPaused: boolean) => void; stop: () => void };

/** Keeps the canvas and the star's light up to date. Nothing happens while they can't be seen. */
function watch(plot: HTMLElement, canvas: HTMLCanvasElement, halo: HTMLElement, isPaused: boolean, onStatus: (status: Status) => void): Control {
  const context = canvas.getContext("2d")!;
  const names = new Map<number, string>();
  let source: LiveStar["source"] = "none";
  let width = 0, height = 0, ink: CanvasGradient, light: CanvasGradient, fade: CanvasGradient;
  let isVisible = false, frame = 0, drawn = 0, entered = 0, frozen = 0;
  let pointer: number | null = null;
  const hasEntrance = !isPaused;
  const star = new LiveStar(onStatus, () => {
    if (source !== star.source) (entered = 0), (source = star.source);
    if (frozen) frozen = star.now();
    update();
  });

  const resize = () => {
    const ratio = Math.min(devicePixelRatio, 2);
    (width = plot.clientWidth), (height = plot.clientHeight);
    (canvas.width = Math.round(width * ratio)), (canvas.height = Math.round(height * ratio));
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    ink = context.createLinearGradient(0, height - BELOW, 0, ABOVE);
    light = context.createLinearGradient(0, height - BELOW, 0, ABOVE);
    COLORS.forEach((color, index) => {
      ink.addColorStop(STOPS[index]!, `rgb(${color})`);
      light.addColorStop(STOPS[index]!, `rgb(${color} / ${[0, 0.1, 0.2, 0.28, 0.34][index]})`);
    });
    fade = context.createLinearGradient(0, 0, width * FADED, 0);
    fade.addColorStop(0, "rgb(0 0 0 / 1)");
    fade.addColorStop(1, "rgb(0 0 0 / 0)");
    draw();
  };

  const nameOf = (time: number) => {
    if (names.size > 100) names.clear();
    if (!names.has(time)) names.set(time, tick(time, 0));
    return names.get(time)!;
  };

  const draw = () => {
    const { points, peaks } = star;
    if (!width || !points.length) return;
    const now = frozen || star.now();
    const isSmall = width < 640;
    const edge = isSmall ? width - 62 : width * 0.9;
    const span = Math.min(Math.max(edge / 0.0115, 62_000), 172_000);
    const floor = height - BELOW;
    const x = (time: number) => edge - ((now - time) / span) * edge;
    const y = (value: number) => floor - (Math.min(value, 104) / 100) * (floor - ABOVE);

    if (!entered) entered = performance.now();
    const passed = hasEntrance && !frozen ? Math.min((performance.now() - entered) / ENTRANCE, 1) : 1;
    const head = now - span * (1 - passed) ** 2.2;
    const value = star.at(head) ?? points[0]![1];
    const share = Math.min(Math.max((value - 8) / 84, 0), 1);

    context.clearRect(0, 0, width, height);
    context.lineWidth = 1;
    context.textAlign = "center";

    // The time.
    context.font = '11px "Commit Mono", ui-monospace, monospace';
    context.fillStyle = context.strokeStyle = "rgb(58 65 104)";
    context.beginPath();
    context.moveTo(0, floor + 0.5);
    context.lineTo(width, floor + 0.5);
    for (let time = Math.ceil((now - span) / 10_000) * 10_000; time < now; time += 10_000) {
      const left = Math.round(x(time)) + 0.5;
      context.moveTo(left, floor);
      context.lineTo(left, floor + (time % 20_000 ? 3 : 6));
    }
    context.stroke();
    context.fillStyle = "rgb(133 140 170)";
    for (let time = Math.ceil((now - span) / 20_000) * 20_000; time < now; time += 20_000) context.fillText(nameOf(time), x(time), height - 8);

    // Every point of the database is a dot. The light below them makes the shape easy to see.
    const size = isSmall ? 1.3 : 1.75;
    const area = new Path2D(), line = new Path2D(), dots = new Path2D();
    let first: number | null = null;
    for (const [time, value] of points) {
      const left = x(time);
      if (left < -4) continue;
      if (time > head) break;
      const top = y(value);
      if (first === null) area.moveTo((first = left), floor);
      area.lineTo(left, top);
      line.lineTo(left, top);
      dots.moveTo(left + size, top);
      dots.arc(left, top, size + value * 0.006, 0, 7);
    }
    area.lineTo(x(head), y(value));
    line.lineTo(x(head), y(value));
    area.lineTo(x(head), floor);
    context.fillStyle = light;
    context.fill(area);
    context.strokeStyle = context.fillStyle = ink;
    context.globalAlpha = 0.3;
    context.stroke(line);
    context.globalAlpha = 1;
    context.fill(dots);

    // When it erupted, a moment after the highest point.
    for (const [time, value] of peaks) {
      const alpha = Math.min((head - time - 700) / 500, 1), left = x(time);
      if (alpha <= 0 || left < 0) continue;
      const top = y(value);
      context.globalAlpha = alpha;
      context.strokeStyle = "rgb(133 140 170)";
      context.beginPath();
      context.moveTo(Math.round(left) + 0.5, top - 8);
      context.lineTo(Math.round(left) + 0.5, top - 18);
      context.stroke();
      context.fillStyle = "rgb(238 240 251)";
      context.fillText(`${isSmall ? "" : "Eruption, "}${value.toFixed(1)}`, left, top - 25);
    }
    context.globalAlpha = 1;

    // The past fades away.
    context.globalCompositeOperation = "destination-out";
    context.fillStyle = fade;
    context.fillRect(0, 0, width * FADED, floor - 1);
    context.globalCompositeOperation = "source-over";

    // The star, and its number.
    context.fillStyle = `rgb(255 ${Math.round(214 + share * 30)} ${Math.round(228 - share * 8)})`;
    context.beginPath();
    context.arc(x(head), y(value), 3.2 + share * 3.2, 0, 7);
    context.fill();
    if (passed === 1) {
      context.textAlign = "left";
      context.font = '600 13px "Commit Mono", ui-monospace, monospace';
      context.fillStyle = "rgb(238 240 251)";
      // It changes with each point, and not with each picture.
      context.fillText((star.at(Math.floor(head / 200) * 200) ?? value).toFixed(1), edge + 14 + share * 8, y(value) + 4.5);
    }
    halo.style.transform = `translate3d(${x(head).toFixed(1)}px, ${y(value).toFixed(1)}px, 0) scale(${(0.2 + share * 0.8).toFixed(3)})`;
    halo.style.opacity = (0.62 + share * 0.38).toFixed(3);

    // What was under the pointer at that time.
    if (pointer !== null && pointer < edge - 8 && pointer > 0 && passed === 1) {
      const time = now - ((edge - pointer) / edge) * span, value = star.at(time);
      if (value === null) return;
      const left = Math.round(pointer) + 0.5, top = y(value), isLeft = pointer > width / 2;
      context.strokeStyle = "rgb(133 140 170 / 60%)";
      context.beginPath();
      context.moveTo(left, ABOVE - 30);
      context.lineTo(left, floor);
      context.stroke();
      context.fillStyle = "rgb(11 13 26)";
      context.strokeStyle = context.fillStyle;
      context.beginPath();
      context.arc(left, top, 4.5, 0, 7);
      context.fill();
      context.strokeStyle = "rgb(238 240 251)";
      context.lineWidth = 2;
      context.stroke();
      const text = `${value.toFixed(1)} at ${tick(time, 0)}`;
      context.font = '600 12px "Commit Mono", ui-monospace, monospace';
      const wide = context.measureText(text).width + 16, from = isLeft ? left - wide - 8 : left + 8;
      context.fillStyle = "rgb(30 35 73)";
      context.beginPath();
      context.roundRect(from, ABOVE - 30, wide, 24, 5);
      context.fill();
      context.fillStyle = "rgb(238 240 251)";
      context.textAlign = "left";
      context.fillText(text, from + 8, ABOVE - 14);
    }
  };

  const animate = (time: number) => {
    frame = requestAnimationFrame(animate);
    // The curve moves by a fraction of a pixel each time, so half of the usual pictures are enough.
    if (time - drawn < 30 && performance.now() - entered > ENTRANCE) return;
    drawn = time;
    draw();
  };
  const update = () => {
    const isMoving = isVisible && !frozen;
    if (isMoving && !frame) frame = requestAnimationFrame(animate);
    if (!isMoving) cancelAnimationFrame(frame), (frame = 0), draw();
  };
  const see = () => {
    const wasVisible = isVisible;
    isVisible = isOnScreen && !document.hidden;
    if (isVisible !== wasVisible) star.want(isVisible && !frozen);
    update();
  };
  const point = (event: PointerEvent | null) => {
    pointer = event && event.clientX - plot.getBoundingClientRect().left;
    if (!frame) draw();
  };
  const leave = () => point(null);

  let isOnScreen = false;
  if (isPaused) frozen = 1;
  const size = new ResizeObserver(resize);
  size.observe(plot);
  const sight = new IntersectionObserver(([entry]) => ((isOnScreen = entry!.isIntersecting), see()));
  sight.observe(plot);
  document.addEventListener("visibilitychange", see);
  plot.addEventListener("pointermove", point);
  plot.addEventListener("pointerdown", point);
  plot.addEventListener("pointerleave", leave);

  return {
    setPaused(isPaused) {
      if (isPaused === Boolean(frozen)) return;
      frozen = isPaused ? star.now() : 0;
      star.want(isVisible && !isPaused);
      update();
    },
    stop() {
      star.stop();
      cancelAnimationFrame(frame);
      size.disconnect();
      sight.disconnect();
      document.removeEventListener("visibilitychange", see);
      plot.removeEventListener("pointermove", point);
      plot.removeEventListener("pointerdown", point);
      plot.removeEventListener("pointerleave", leave);
    },
  };
}

/**
 * The brightness of a star, read from a Nova database again and again. Every dot is one point in the database, drawn
 * as astronomers draw such a light curve. It belongs on a dark ground, in a box that cuts off what is too large.
 */
export function LightCurve({ className = "", isShort }: { className?: string; isShort?: boolean }) {
  const plot = useRef<HTMLDivElement>(null), canvas = useRef<HTMLCanvasElement>(null), halo = useRef<HTMLDivElement>(null);
  const control = useRef<Control>(undefined);
  const [status, setStatus] = useState<Status>({ state: "waiting" });
  const [isPaused, setPaused] = useState(() => matchMedia("(prefers-reduced-motion: reduce)").matches);

  // Only the first value of isPaused matters here. Later ones are passed on below.
  useEffect(() => {
    control.current = watch(plot.current!, canvas.current!, halo.current!, isPaused, setStatus);
    return () => control.current?.stop();
  }, []);
  const toggle = () => {
    control.current?.setPaused(!isPaused);
    setPaused(!isPaused);
  };

  return (
    <figure className={`flex flex-col ${className}`}>
      <div ref={plot} className="relative min-h-0 flex-1 touch-pan-y">
        <div ref={halo} aria-hidden className="pointer-events-none absolute -top-[44rem] -left-[44rem] size-[88rem] bg-[radial-gradient(closest-side,rgb(255_220_170/75%),rgb(255_160_100/42%)_6%,rgb(232_104_130/30%)_15%,rgb(200_96_190/18%)_28%,rgb(111_110_240/12%)_48%,rgb(90_80_220/4%)_74%,transparent)] opacity-0 will-change-transform" />
        <canvas ref={canvas} className="absolute inset-0 size-full" role="img" aria-label="A live chart of the brightness of a simulated star. It is quiet, erupts suddenly, and fades slowly, about every 75 seconds." />
      </div>
      <figcaption className={`relative flex flex-wrap content-center items-center gap-x-5 gap-y-0.5 border-t border-line px-5 py-2 font-mono text-[12px] text-muted sm:px-8 lg:px-12 ${isShort ? "min-h-12" : "min-h-[4.5rem] lg:min-h-12"}`}>
        {status.state === "live" ? (
          <>
            {!isShort && <code className="scroll-x whitespace-nowrap text-ink max-lg:w-full"><Command>{status.command}</Command></code>}
            <span className="figures whitespace-nowrap"><span className="text-ink">{count(status.count)} points</span> in {duration(status.took)}</span>
            <span className="ml-auto"><span className="max-md:hidden">The star is simulated. The database is real.</span><span className="md:hidden">Simulated star</span></span>
          </>
        ) : (
          <span className="mr-auto max-w-[calc(100%-5rem)]">{status.state === "waiting" ? "Asking Nova…" : "The live demo can't be reached, so your browser draws this star itself."}</span>
        )}
        <button type="button" onClick={toggle} className="-mr-2 w-13 rounded py-1 text-center font-semibold text-ink hover:bg-sunken">{isPaused ? "Play" : "Pause"}</button>
      </figcaption>
    </figure>
  );
}
