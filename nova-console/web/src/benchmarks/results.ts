/**
 * Nova next to VictoriaMetrics, QuestDB, and TimescaleDB, measured again on 17 December 2026 after Nova's writes got
 * faster once more. The numbers come from benchmarks/results/2026-12-17-reading-lines/summary.json, which benchmarks/comparison/http_compare.py writes, and
 * the README.md next to it says how they were taken. Only this file reads it, so the pages stay as they are if it
 * changes shape.
 */
import summary from "../../../../benchmarks/results/2026-12-17-reading-lines/summary.json";

export const MEASURED = "17 December 2026";
export const REPORT = "https://github.com/adelekecode/Nova/blob/dev/benchmarks/results/2026-12-17-reading-lines/README.md";
export const HARNESS = "https://github.com/adelekecode/Nova/tree/dev/benchmarks/comparison";

/** The median of three rounds, with the lowest and the highest. */
export type Spread = { median: number; min: number; max: number; runs: number };

type Query = { p50_ms: Spread; p99_ms: Spread; queries_per_second: Spread; server_cpu_ms_per_query: Spread };

type Setup = {
  database: string; setup: string; version: string; settings: string[];
  points_per_second: Spread; request_p50_ms: Spread; request_p99_ms: Spread; server_cpu_us_per_point: Spread;
  peak_memory_bytes: Spread; bytes_per_point: Spread;
  queries?: Record<string, Query>;
};

const all = summary as unknown as Record<string, Setup> & {
  disk: { median_ms: number; p99_ms: number };
  promise: Record<string, { writes: number; syncs: Record<string, number> }>;
  size: Record<string, { disk_bytes: number; points: number }>;
};

export const setup = (key: string) => {
  const found = all[key];
  if (!found) throw new Error(`benchmarks: no results for ${key}`);
  return found;
};

/** Nova's version is the commit the results name, so it can't fall behind them. */
export const DATABASES = {
  nova: { name: "Nova", version: setup("nova.before").version },
  victoriametrics: { name: "VictoriaMetrics", version: "1.158.0" },
  questdb: { name: "QuestDB", version: "10.3.0" },
  timescaledb: { name: "TimescaleDB", version: "2.32.3, on PostgreSQL 16" },
} as const;
export type Key = keyof typeof DATABASES;

/** Writes in the two promises about a power failure. VictoriaMetrics has no setting that syncs every write. */
export const WRITES = {
  before: (["nova", "victoriametrics", "questdb", "timescaledb"] as const).map((key) => ({ key, ...setup(`${key}.before`) })),
  after: (["nova", "questdb", "timescaledb"] as const).map((key) => ({ key, ...setup(`${key}.after`) })),
};

/** Reads come from the setup `before`, and from TimescaleDB once more after its chunks became columns. */
export const READERS = [
  { key: "nova", label: "Nova", ...setup("nova.before") },
  { key: "victoriametrics", label: "VictoriaMetrics", ...setup("victoriametrics.before") },
  { key: "questdb", label: "QuestDB", ...setup("questdb.before") },
  { key: "timescaledb", label: "TimescaleDB", ...setup("timescaledb.before") },
  { key: "timescaledb", label: "TimescaleDB, columnstore", ...setup("timescaledb.columnstore") },
] as const;

export const QUERIES = [
  { id: "raw", title: "One series, one hour", text: "Every point of one series over one hour: 360 points." },
  { id: "avg", title: "One series, hourly averages", text: "The average of each hour of one series over the whole day: 24 values from 8,640 points." },
  { id: "region", title: "100 series, hourly averages", text: "The same for each of the 100 series of one region: 2,400 values from 864,000 points." },
] as const;

export const query = (reader: (typeof READERS)[number], id: string, clients: 1 | 8) => {
  const found = reader.queries?.[`${id}.c${clients}`];
  if (!found) throw new Error(`benchmarks: no ${id} queries for ${reader.label}`);
  return found;
};

/** Bytes on disk for each point of a setup such as `nova.before`, from the separate pass a minute after the data settled. */
export const diskPerPoint = (key: string) => {
  const found = all.size[key];
  if (!found) throw new Error(`benchmarks: no size for ${key}`);
  return found.disk_bytes / found.points;
};

export const SYNC = all.disk;
export const PROMISE = all.promise;
