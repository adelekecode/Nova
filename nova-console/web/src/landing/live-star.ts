import { demo } from "../lib/api.ts";
import { drawnStar, peaksOf, type Star } from "./star.ts";

/** The server is asked this often. */
const EVERY = 2000;
/** Everything is shown this much later, so that it moves evenly between two answers. */
const DELAY = 2600;

export type Status = { state: "waiting" | "drawn" } | { state: "live"; command: string; took: number; count: number };

/** The brightness of the star, read from the server while somebody looks, and made up here if that fails. */
export class LiveStar {
  points: Star["points"] = [];
  peaks: Star["points"] = [];
  source: "none" | "server" | "browser" = "none";
  private offset = -Infinity;
  private failures = 0;
  private timer = 0;
  private isLoading = false;
  private isWanted = false;
  private readonly controller = new AbortController();

  constructor(private readonly onStatus: (status: Status) => void, private readonly onPoints: () => void = () => {}) {}

  /** The moment that is shown now, in the server's time. */
  now = () => Date.now() + (Number.isFinite(this.offset) ? this.offset : 0) - DELAY;

  /** Asks again and again, or stops. Without anything yet, it asks at least once. */
  want(isWanted: boolean) {
    this.isWanted = isWanted;
    if (isWanted || !this.points.length) void this.load(); else clearTimeout(this.timer);
  }

  stop() {
    this.controller.abort();
    clearTimeout(this.timer);
  }

  /** The value at a moment, also between two points. */
  at(time: number): number | null {
    const { points } = this;
    let low = 0, high = points.length - 1;
    if (high < 0 || time < points[0]![0]) return null;
    if (time >= points[high]![0]) return points[high]![1];
    while (high - low > 1) {
      const middle = (low + high) >> 1;
      if (points[middle]![0] <= time) low = middle; else high = middle;
    }
    const [a, from] = points[low]!, [b, to] = points[high]!;
    return from + ((to - from) * (time - a)) / (b - a);
  }

  private async load() {
    clearTimeout(this.timer);
    if (this.isLoading || this.controller.signal.aborted) return;
    this.isLoading = true;
    try {
      const star = await demo<Star>("", this.controller.signal);
      // The clock of this device can be wrong, so the server's is used. The largest difference had the fastest answer.
      const offset = star.now - Date.now();
      this.offset = this.source === "server" ? Math.max(this.offset, offset) : offset;
      this.use(star.points, "server");
      this.failures = 0;
      this.onStatus({ state: "live", command: star.command, took: star.took_us, count: star.points.length });
    } catch {
      if (this.controller.signal.aborted) return;
      this.failures++;
      if (this.source !== "server" || this.failures > 2) {
        this.offset = 0;
        this.use(drawnStar(Date.now() - 180_000, Date.now() + 60_000), "browser");
        this.onStatus({ state: "drawn" });
      }
    } finally {
      this.isLoading = false;
    }
    this.onPoints();
    if (this.isWanted) this.timer = window.setTimeout(() => this.load(), this.failures ? Math.min(EVERY * 2 ** this.failures, 30_000) : EVERY);
  }

  private use(points: Star["points"], source: "server" | "browser") {
    this.points = points;
    this.peaks = peaksOf(points);
    this.source = source;
  }
}
