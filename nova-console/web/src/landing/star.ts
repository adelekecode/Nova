/** What the server answers about the star. */
export type Star = { command: string; took_us: number; now: number; points: [time: number, value: number][] };

const STEP = 200, CYCLE = 75_000;

/** From -1 to 1. It looks random, but the same numbers always give the same result. */
function noise(index: number, kind: number): number {
  let bits = Math.imul(index | 0, 0x9e3779b1) ^ Math.imul(kind, 0x85ebca6b);
  bits = Math.imul(bits ^ (bits >>> 15), 0x2c1b3c6d);
  bits = Math.imul(bits ^ (bits >>> 12), 0x297a2d39);
  return ((bits ^ (bits >>> 15)) >>> 0) / 2 ** 31 - 1;
}

/** Quiet, an eruption within two seconds, and a slow fall, like `brightness` in the server's `demo.rs`. */
function brightness(time: number): number {
  const cycle = Math.floor(time / CYCLE), step = Math.round(time / STEP);
  let light = 9 + 1.6 * noise(step, 1);
  for (const start of [cycle, cycle - 1]) {
    const height = 72 + 18 * noise(start, 2);
    const age = (time - start * CYCLE) / 1000 - 14 - 5 * noise(start, 3);
    if (age < 0) continue;
    if (age < 2) { light += height * (age / 2) ** 2; continue; }
    const fading = height * Math.exp(-(age - 2) / (13 + 3 * noise(start, 4)));
    light += fading * (1 + 0.05 * Math.sin(age * 1.7) + 0.06 * noise(step, 5));
  }
  return light;
}

/** The same star without a server, so that the page has its curve when Nova can't be reached. */
export function drawnStar(from: number, to: number): Star["points"] {
  const points: Star["points"] = [];
  for (let step = Math.ceil(from / STEP); step * STEP <= to; step++) points.push([step * STEP, brightness(step * STEP)]);
  return points;
}

/** The highest moment of each eruption. */
export function peaksOf(points: Star["points"]): Star["points"] {
  const peaks: Star["points"] = [];
  for (const point of points) {
    if (point[1] < 45) continue;
    const last = peaks.at(-1);
    if (!last || point[0] - last[0] > 30_000) peaks.push(point);
    else if (point[1] > last[1]) peaks[peaks.length - 1] = point;
  }
  return peaks;
}
