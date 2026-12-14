/** Round numbers that cover the values, for the lines of a chart. */
export function niceTicks(low: number, high: number, wanted: number): number[] {
  if (low === high) (low -= Math.abs(low) * 0.1 || 1), (high += Math.abs(high) * 0.1 || 1);
  const rough = (high - low) / wanted;
  const power = 10 ** Math.floor(Math.log10(rough));
  const step = [1, 2, 2.5, 5, 10].find((factor) => factor * power >= rough)! * power;
  const ticks = [];
  for (let index = Math.floor(low / step); index * step < high + step * 0.999; index++) ticks.push(Number((index * step).toPrecision(12)));
  return ticks;
}

const STEPS = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 10_800, 21_600, 43_200, 86_400, 172_800, 604_800];

/** Full minutes, hours, or days in the time of this place. */
export function timeTicks(from: number, to: number, wanted: number): number[] {
  const rough = (to - from) / 1000 / Math.max(wanted, 1);
  const step = (STEPS.find((step) => step >= rough) ?? 2_592_000) * 1000;
  const offset = new Date(from).getTimezoneOffset() * 60_000;
  const ticks = [];
  for (let time = Math.ceil((from - offset) / step) * step + offset; time <= to; time += step) ticks.push(time);
  return ticks;
}

export type Lines = [time: number, value: number][][];

/** Splits points where a value is missing, or where many are. A line across such a gap would invent data. */
export function withoutGaps(points: [number, number | null][], longest: number): Lines {
  const lines: Lines = [];
  let last = -Infinity;
  for (const [time, value] of points) {
    if (value === null) { last = -Infinity; continue; }
    if (time - last > longest) lines.push([]);
    lines.at(-1)!.push([time, value]);
    last = time;
  }
  return lines;
}

/** The usual distance between points, from all series together. */
export function usualStep(series: [number, number | null][][]): number {
  const steps = series.flatMap((points) => points.slice(1).map((point, index) => point[0] - points[index]![0]));
  return steps.sort((a, b) => a - b)[Math.floor(steps.length / 2)] ?? 0;
}
