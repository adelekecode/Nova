/**
 * Nova next to Redis 8.12.2 with its time series, measured again on 17 December 2026 after this week's faster writes.
 * The numbers come from benchmarks/results/2026-12-17-redis-comparison/summary.json, which
 * `benchmarks/comparison/run.py summary` writes, and the README.md next to it says how they were taken. Only this file
 * reads it, so the pages stay as they are if it changes shape.
 */
import summary from "../../../../benchmarks/results/2026-12-17-redis-comparison/summary.json";

export const REDIS_MEASURED = "17 December 2026";
export const REDIS_REPORT = "https://github.com/adelekecode/Nova/blob/dev/benchmarks/results/2026-12-17-redis-comparison/README.md";
export const REDIS_VERSION = "8.12.2";

/** The median of three rounds, with the lowest and the highest. */
export type Spread = { median: number; min: number; max: number; runs: number };

type Write = {
  points_per_second: Spread; cpu_us_per_point: Spread; p50_ms: Spread; p99_ms: Spread; memory_bytes: Spread; disk_bytes: Spread;
};
type Case = { clients: number; batch: number; nova: Write; redis: Write };
type Read = { p50_ms: Spread; p99_ms: Spread; queries_per_second: Spread; cpu_us_per_query: Spread };
type Query = { name: string; about: string; command: string[]; nova: Read; redis: Read };
type Loaded = { points: number; points_per_second: Spread; memory_bytes: Spread; disk_bytes: Spread; answers_checked: boolean };

const all = summary as unknown as {
  writes: { before: Case[]; after: Case[] };
  loaded: { nova: Loaded; redis: Loaded };
  queries: Query[];
};

/** Writes with `TS.ADD`, in the two promises about a power failure, from one client sending one write at a time to 500 sending 100. */
export const REDIS_WRITES = all.writes;
/** Loading the same day of 2,000 series with `TS.MADD`, before the queries. */
export const REDIS_LOADED = all.loaded;
/** Six queries over that data, in the order of the report. */
export const REDIS_QUERIES = all.queries;

/** Nova's writes per second divided by Redis's. */
export const ratio = (one: Case) => one.nova.points_per_second.median / one.redis.points_per_second.median;
export const wins = (cases: Case[]) => cases.filter((one) => ratio(one) > 1).length;
