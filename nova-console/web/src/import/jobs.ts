import { useSyncExternalStore } from "react";
import { ApiError, call, messageOf, type Limits } from "../lib/api.ts";
import { requestsOf, type Known, type Plan, type Summary, type Window } from "./plan.ts";
import type { Opened, Table } from "./read.ts";

/**
 * Most of the time goes into waiting for the way to the server and back, so several requests are on it at once. Each
 * database has eight connections, and some have to be left for the rest of the console.
 */
const UPLOADS = 6;

export type Loaded = {
  file: Opened;
  sheet: number;
  table: Table;
  known: Known;
};
/** Everything that decides what is stored. */
type Task = {
  database: { id: string; name: string };
  loaded: Loaded;
  plan: Plan;
  isShifted: boolean;
  now: number;
  window: Window;
  shift: number;
  summary: Summary;
};
export type Job = Omit<Task, "loaded"> & {
  name: string;
  /** Large files take a lot of memory, so a finished job doesn't keep its own. */
  loaded?: Loaded;
  state: "sending" | "stopped" | "done";
  sent: number;
  /** The server can't be reached, or has too much to do. */
  isWaiting: boolean;
  error?: string;
};

/**
 * Imports by their database. They are here and not in a page, so that they go on while somebody looks at other pages.
 * They end with the tab, because the file is only in the browser.
 */
let jobs: ReadonlyMap<string, Job> = new Map();
const listeners = new Set<() => void>();
/** For each job, how to stop it, and how many points each request had that is stored already. */
const runs = new Map<
  string,
  { controller: AbortController; stored: Map<number, number>; limits: Limits }
>();

export const useJobs = () =>
  useSyncExternalStore(
    (listener) => (listeners.add(listener), () => listeners.delete(listener)),
    () => jobs,
  );
export const isImporting = () =>
  [...jobs.values()].some((job) => job.state === "sending");

const warn = (event: BeforeUnloadEvent) => event.preventDefault();

function set(id: string, job: Job | undefined) {
  const next = new Map(jobs);
  if (job) next.set(id, job);
  else next.delete(id);
  jobs = next;
  if (isImporting()) addEventListener("beforeunload", warn);
  else removeEventListener("beforeunload", warn);
  for (const listener of listeners) listener();
}

const change = (id: string, part: Partial<Job>) => {
  const job = jobs.get(id);
  if (job) set(id, { ...job, ...part });
};

export function start(task: Task, limits: Limits) {
  const { id } = task.database;
  forget(id);
  runs.set(id, {
    controller: new AbortController(),
    stored: new Map(),
    limits,
  });
  set(id, {
    ...task,
    name: task.loaded.file.name,
    state: "sending",
    sent: 0,
    isWaiting: false,
  });
  void run(id);
}

export const stop = (id: string) => runs.get(id)?.controller.abort();
export const stopAll = () => [...runs.keys()].forEach(forget);

export function forget(id: string) {
  stop(id);
  runs.delete(id);
  if (jobs.has(id)) set(id, undefined);
}

/** Continues with the requests that weren't answered. One that was stored without an answer is stored again, which changes nothing. */
export function goOn(id: string) {
  const before = runs.get(id);
  if (!before || jobs.get(id)?.state !== "stopped") return;
  runs.set(id, { ...before, controller: new AbortController() });
  change(id, { state: "sending", error: undefined });
  void run(id);
}

async function run(id: string) {
  const own = runs.get(id)!,
    {
      controller: { signal },
      stored,
      limits,
    } = own;
  const { loaded, plan, window, shift } = jobs.get(id)!;
  // Another one can have taken its place, which a late answer must not change.
  const tell = (part: Partial<Job>) => {
    if (runs.get(id) === own) change(id, part);
  };
  const requests = requestsOf(loaded!.table, plan, window, shift, {
    points: limits.points_per_import,
    bytes: limits.request_bytes,
  });
  let place = 0;
  const next = () => {
    for (;;) {
      const { value } = requests.next();
      if (!value) return undefined;
      if (!stored.has(place++)) return { ...value, place: place - 1 };
    }
  };
  const upload = async () => {
    for (let request = next(); request; request = next()) {
      await deliver(`/databases/${id}/points`, request.body, signal, () =>
        tell({ isWaiting: true }),
      );
      signal.throwIfAborted();
      stored.set(request.place, request.points);
      tell({
        sent: [...stored.values()].reduce((all, points) => all + points, 0),
        isWaiting: false,
      });
    }
  };
  try {
    await Promise.all(Array.from({ length: UPLOADS }, upload));
    tell({ state: "done", loaded: undefined, isWaiting: false });
  } catch (error) {
    const isWanted = signal.aborted;
    // The other uploads would go on without this one.
    own.controller.abort();
    tell({
      state: "stopped",
      isWaiting: false,
      error: isWanted ? undefined : messageOf(error),
    });
  }
}

let canCompress = "CompressionStream" in globalThis;
const compress = (text: string) =>
  new Response(
    new Blob([text]).stream().pipeThrough(new CompressionStream("gzip")),
  ).arrayBuffer();

/** Sends one part. It waits about two minutes for a server that starts again, or that has too much to do. */
async function deliver(
  path: string,
  text: string,
  signal: AbortSignal,
  onWaiting: () => void,
) {
  let body = canCompress ? await compress(text) : text;
  for (let attempt = 1; ; attempt++) {
    try {
      return await call("POST", path, body, signal);
    } catch (error) {
      if (signal.aborted || !(error instanceof ApiError)) throw error;
      // Something on the way may have changed the compressed body. Without compression it only takes longer.
      if (body !== text && (error.status === 400 || error.status === 415)) {
        body = text;
        canCompress = false;
        continue;
      }
      const isPassing =
        (error.status === 429 || error.status === 0 || error.status >= 502) &&
        error.code !== "DATABASE_FULL";
      if (!isPassing || attempt >= 16) throw error;
      if (attempt > 2) onWaiting();
      await pause(Math.min(400 * 2 ** (attempt - 1), 10_000), signal);
    }
  }
}

const pause = (length: number, signal: AbortSignal) =>
  new Promise<void>((resolve, reject) => {
    const stop = () => (clearTimeout(timer), reject(signal.reason));
    const timer = setTimeout(
      () => (signal.removeEventListener("abort", stop), resolve()),
      length,
    );
    signal.addEventListener("abort", stop, { once: true });
  });
