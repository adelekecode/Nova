const whole = new Intl.NumberFormat("en");
const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

export const count = (value: number) => (Math.abs(value) < 100_000 ? whole.format(value) : compact.format(value));
export const plural = (value: number, one: string, many = `${one}s`) => `${count(value)} ${value === 1 ? one : many}`;

/** A measured value: as many digits as help, and never more. */
export function value(value: number | null | undefined): string {
  if (value === null || value === undefined) return "–";
  const size = Math.abs(value);
  if (size && (size < 1e-6 || size >= 1e15)) return value.toExponential(2);
  if (size >= 1_000_000) return new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 2 }).format(value);
  if (size < 1) return new Intl.NumberFormat("en", { maximumSignificantDigits: 3 }).format(value);
  const digits = size >= 1000 ? 0 : size >= 100 ? 1 : 2;
  return new Intl.NumberFormat("en", { maximumFractionDigits: digits }).format(value);
}

export function bytes(value: number): string {
  if (value < 1024) return `${value} B`;
  const [size, unit] = value < 1024 ** 2 ? [value / 1024, "KB"] : value < 1024 ** 3 ? [value / 1024 ** 2, "MB"] : [value / 1024 ** 3, "GB"];
  return `${size < 10 ? Math.round(size * 10) / 10 : Math.round(size)} ${unit}`;
}

export function duration(microseconds: number): string {
  if (microseconds < 1000) return `${microseconds} µs`;
  const milliseconds = microseconds / 1000;
  return milliseconds < 1000 ? `${milliseconds.toFixed(milliseconds < 10 ? 1 : 0)} ms` : `${(milliseconds / 1000).toFixed(1)} s`;
}

const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit" });
const seconds = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit" });
const day = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short" });
const full = new Intl.DateTimeFormat(undefined, { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit", second: "2-digit" });

/** A time on an axis, with what matters for its length. */
export const tick = (time: number, length: number) =>
  (length <= 10 * 60_000 ? seconds : length <= 36 * 3_600_000 ? clock : day).format(time);
export const clockTime = (time: number) => clock.format(time);
export const moment = (time: number) => full.format(time);
export const date = (time: number) => day.format(time);

export function ago(time: number): string {
  const past = (Date.now() - time) / 1000;
  if (past < 60) return "just now";
  if (past < 3600) return `${Math.floor(past / 60)} min ago`;
  if (past < 86_400) return plural(Math.floor(past / 3600), "hour") + " ago";
  return past < 30 * 86_400 ? plural(Math.floor(past / 86_400), "day") + " ago" : date(time);
}
