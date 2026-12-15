import { call, get } from "./api.ts";

type Started = { job: string };
type State<T> =
  { state: "running"; step: string } | { state: "done"; result: T };

/**
 * Starts work that the server does in the background, such as an answer of Claude, and waits for its result.
 * `onStep` hears what it is doing. Leaving stops the waiting, not the work.
 */
export async function runJob<T>(
  path: string,
  body: unknown,
  signal: AbortSignal,
  onStep: (step: string) => void,
): Promise<T> {
  const { job } = await call<Started>("POST", path, body, signal);
  for (let wait = 400; ; wait = Math.min(wait * 1.4, 1500)) {
    await new Promise((done) => setTimeout(done, wait));
    signal.throwIfAborted();
    const now = await get<State<T>>(`/jobs/${job}`, signal);
    if (now.state === "done") return now.result;
    onStep(now.step);
  }
}
