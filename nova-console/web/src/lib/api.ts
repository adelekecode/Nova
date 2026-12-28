/** A failure that the server explained. The message is written for people. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
}

export async function call<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
): Promise<T> {
  let response: Response;
  try {
    response = await fetch(`/api${path}`, {
      method,
      signal,
      headers:
        body === undefined
          ? undefined
          : {
              "content-type": "application/json",
              ...(body instanceof ArrayBuffer && {
                "content-encoding": "gzip",
              }),
            },
      // Text is JSON already, and bytes are JSON that was compressed.
      body:
        body === undefined ||
        typeof body === "string" ||
        body instanceof ArrayBuffer
          ? body
          : JSON.stringify(body),
    });
  } catch (error) {
    if (signal?.aborted) throw error;
    throw new ApiError(
      0,
      "OFFLINE",
      "Can't reach the console. Check your connection.",
    );
  }
  if (response.ok) {
    // Some answers have no body, such as 204, and 202 when there is nothing to wait for.
    const text = response.status === 204 ? "" : await response.text();
    return (text ? JSON.parse(text) : undefined) as T;
  }
  const error = await response.json().then(
    (body) => body.error,
    () => null,
  );
  throw new ApiError(
    response.status,
    error?.code ?? "UNKNOWN",
    error?.message ?? "Something went wrong. Please try again.",
  );
}

/** Where programs send their requests. */
export const API_URL = __SERVER_URL__;

/**
 * Asks the live demo, which needs no account. This goes to the server directly and not through the website,
 * because it happens every second for each visitor.
 */
export async function demo<T>(path: string, signal?: AbortSignal): Promise<T> {
  const answer = await fetch(`${API_URL}/demo${path}`, { signal }).catch(
    (error: unknown) => {
      if (signal?.aborted) throw error;
      throw new ApiError(
        0,
        "OFFLINE",
        "The live demo can't be reached at the moment.",
      );
    },
  );
  const body = await answer.json().catch(() => null);
  if (!answer.ok)
    throw new ApiError(
      answer.status,
      body?.error?.code ?? "UNKNOWN",
      body?.error?.message ?? "The live demo has a problem.",
    );
  return body as T;
}

export const get = <T>(path: string, signal?: AbortSignal) =>
  call<T>("GET", path, undefined, signal);

export const messageOf = (error: unknown) =>
  error instanceof ApiError
    ? error.message
    : "Something went wrong. Please try again.";

export type Limits = {
  databases: number;
  keys: number;
  memory_bytes: number;
  disk_bytes: number;
  series: number;
  retention_ms: number;
  points_per_request: number;
  points_per_import: number;
  writes_per_second: number;
  reads_per_second: number;
  request_bytes: number;
  query_series: number;
  query_points_read: number;
  query_points_returned: number;
  answer_bytes: number;
  query_ms: number;
  assistant_questions: number;
  saved_queries: number;
  dashboards: number;
  charts: number;
  alerts: number;
};
export type User = {
  id: string;
  login: string;
  name: string | null;
  avatar_url: string | null;
};
export type Session = {
  user: User | null;
  can_sign_in: boolean;
  has_assistant: boolean;
  /** Whether Pro can be bought on this server. */
  can_upgrade: boolean;
  plan: Plan;
  limits: Limits;
};
export type Plan = "free" | "pro";
type Price = { amount: string; currency: string } | null;
/** A person's plan, what Pro costs, and their subscription, as Bachs last told it. */
export type Billing = {
  plan: Plan;
  can_upgrade: boolean;
  prices?: { monthly: Price; yearly: Price };
  subscription?: { status: string; cycle: "monthly" | "yearly"; cancel_at_period_end: boolean; current_period_end: number | null } | null;
  limits?: { free: Limits; pro: Limits };
};

/** What a database would lose when Pro ends, as far as it could be counted. */
export type Lost = { state: "counted"; series: number; points: number; is_complete: boolean } | { state: "stopped" | "failed" };
/** `at` is the end of what was paid for, and points from before `before` are removed then. */
export type Ending = { ending: { at: number | null; before: number; databases: { id: string; name: string; lost: Lost }[] } | null };

export type Stats = {
  points: number;
  series: number;
  metrics: number;
  memory_bytes: number;
  disk_bytes: number;
};
export type Database = {
  id: string;
  name: string;
  created_at: number;
  state: "running" | "starting" | "stopped" | "failed" | "restoring";
  /** While it is restored: what is in the way of its backup. If it failed: what its owner should know. */
  problem: string | null;
  /** Since when it hasn't worked, if it failed. */
  failed_since: number | null;
  /** Its data was lost. `restored_from` is the time of the backup in its place, or null if it started empty.
   * `newer_backup` is the time of a newer one that couldn't be read. */
  loss: { at: number; restored_from: number | null; newer_backup: number | null } | null;
  /** It runs, but points can be missing. `since` is when that was noticed. */
  damage: { since: number } | null;
  /** The time of a backup from before it failed or was damaged, if one is kept. */
  kept_backup: number | null;
  has_sample: boolean;
  stats: Stats | null;
};
export type Metric = { name: string; series: number; course: Point[] | null };
export type Label = { name: string; values: string[]; has_more: boolean };
export type AlertHow = "avg" | "min" | "max" | "sum" | "count" | "rate" | "last";
export type AlertCondition = "above" | "below" | "missing";
export type AlertRule = {
  name: string;
  selector: string;
  function: AlertHow;
  window_ms: number;
  condition: AlertCondition;
  threshold: number;
  for_ms: number;
  channel_ids: string[];
  is_enabled: boolean;
};
/** A series whose condition holds. For a missing series, the value is how long it has been silent, in ms. */
export type AlertState = { series: string; is_firing: boolean; since: number; value: number | null };
export type Alert = { id: string; rule: AlertRule; sentence: string; states: AlertState[] };
/** What became of telling one channel. If something newer of the same series was told instead, it is `replaced`. */
export type AlertTold = {
  channel: string;
  state: "waiting" | "delivered" | "failed" | "replaced";
  attempts: number;
  reason: string | null;
};
export type AlertEvent = {
  alert: string;
  name: string;
  series: string;
  is_firing: boolean;
  value: number | null;
  at: number;
  told: AlertTold[];
};
/** `events_from` is when the history begins, if older entries had to make room. */
export type Alerts = { alerts: Alert[]; events: AlertEvent[]; events_from: number | null };
/** `by` is nobody for what the console did by itself. */
export type ActivityEntry = { id: number; kind: string; name: string | null; points: number | null; at: number; by: string | null };
export type Activity = { entries: ActivityEntry[]; has_more: boolean; kept_days: number };
export type AlertPreview = {
  series: number;
  breached: number;
  readings: { series: string; value: number; is_breached: boolean }[];
  sentence: string;
};
export type Channel = { id: string; kind: "discord" | "slack" | "webhook"; name: string; where: string; secret: string | null };
export type Key = {
  id: string;
  name: string;
  hint: string;
  can_read: boolean;
  can_write: boolean;
  created_at: number;
  last_used_at: number | null;
};

/** Milliseconds since 1970 and a value, which is null if it isn't a number. */
export type Point = [time: number, value: number | null];
export type Series = {
  key: string;
  metric: string;
  labels: [string, string][];
  points: Point[];
};
export type Answer = { command: string; took_us: number } & (
  | { kind: "series"; series: Series[] }
  | { kind: "names"; names: string[]; has_more: boolean }
  | { kind: "counts"; columns: string[]; rows: [string, number[]][] }
  | { kind: "facts"; facts: [string, string][] }
  | { kind: "text"; text: string }
);
/** A query that somebody gave a name. */
export type SavedQuery = { id: string; name: string; command: string };
/** Lines, stacked areas, one bar for each series, the newest value, or a table. */
export type ChartView = "chart" | "area" | "bars" | "number" | "table";
export type Chart = {
  title: string;
  command: string;
  /** More commands shown in the same chart, to compare. */
  also?: string[];
  view: ChartView;
  is_wide: boolean;
};
export type Dashboard = { id: string; name: string; charts: Chart[] };
/** What a chart of a dashboard shows at the moment. The command is the one that was saved. */
export type ChartAnswer = { command: string; answer?: Answer; also?: Answer[]; error?: string };

export type Question = {
  metric: string;
  where?: { label: string; is: string; value: string }[];
  from: string | number;
  to?: string | number;
  show: string;
  count?: number;
  every?: string;
  by?: string[];
};
