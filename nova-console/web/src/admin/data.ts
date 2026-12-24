/** What the server tells the admin site. It has no points of anybody, and no names of metrics. */
import type { Plan } from "../lib/api.ts";

export type AdminSession = { admin: { login: string; avatar_url: string | null } | null; can_sign_in: boolean; website: string | null };
export type State = "running" | "starting" | "stopped" | "restoring" | "failed";
export type Totals = [time: number, value: number][];
export type Report = { at: number; database: string; name: string | null; owner: string | null; is_system: boolean; what: string; reason: string };
export type Server = {
  started_at: number;
  version: string;
  commit: string | null;
  place: "volume" | "machine" | "container" | "memory" | "unknown";
  disk: { total: number; free: number } | null;
  postgres_bytes: number;
  backups: { hour: number; last: { at: number; done: number; failed: number } | null } | null;
  has_github: boolean;
  assistant: { asked: number; limit: number } | null;
  billing: { is_sandbox: boolean; has_discord: boolean } | null;
};
export type Overview = {
  now: number; from: number; to: number; width: number;
  people: { total: number; new: number; seen: number };
  plans: { pro: number; ending: number; past_due: number };
  databases: { total: number; states: Partial<Record<State, number>> };
  usage: { points: Totals; queries: Totals; answer_us: Totals; slowest_us: Totals } | null;
  usage_problem: string | null;
  disk_bytes: number;
  memory_bytes: number;
  server: Server;
  reports: Report[];
};
export type AdminDatabase = {
  id: string; name: string; owner: string; plan: Plan; created_at: number; state: State;
  failed_since: number | null; reason: string | null; points: number; queries: number;
  disk_bytes: number | null; memory_bytes: number | null;
};
export type Person = {
  id: string; login: string; name: string | null; email: string | null; avatar_url: string | null;
  created_at: number; signed_in_at: number; plan: Plan; databases: number; points: number;
  subscription: string | null; is_ending: boolean;
};
export type Entry = { id: number; kind: string; points: number | null; at: number; by: string | null; database: string; owner: string };

export const RANGES = [["24h", "Day"], ["7d", "Week"], ["30d", "Month"]] as const;
export type Range = (typeof RANGES)[number][0];
export const DURING: Record<Range, string> = { "24h": "in the last day", "7d": "in the last week", "30d": "in the last month" };

export type Concern = { level: "danger" | "warning"; title: string; text: string; to?: string };

/** What somebody has to do something about, the worst first. */
export function concernsOf({ databases, server, plans, now }: Pick<Overview, "databases" | "server" | "plans" | "now">): Concern[] {
  const concerns: Concern[] = [];
  const { place, backups, disk } = server, failed = databases.states.failed ?? 0, restoring = databases.states.restoring ?? 0;
  if (place === "container" || place === "memory")
    concerns.push({
      level: "danger", title: "The next deployment deletes every database", to: "/server",
      text: `The databases aren't on a volume. ${backups ? "Only last night's backups would be left." : "There are no backups either."} Add a volume at DATA_DIR.`,
    });
  if (failed)
    concerns.push({ level: "danger", title: failed === 1 ? "A database isn't running" : `${failed} databases aren't running`, text: failed === 1 ? "The server keeps trying to start it. The reason is beside its name." : "The server keeps trying to start them. The reasons are beside their names.", to: "/databases?state=failed" });
  if (backups?.last?.failed)
    concerns.push({ level: "danger", title: `${backups.last.failed === 1 ? "A database wasn't" : `${backups.last.failed} databases weren't`} backed up last night`, text: "The reports below say why.", to: "/server" });
  if (disk && disk.free / disk.total < 0.15)
    concerns.push({ level: disk.free / disk.total < 0.05 ? "danger" : "warning", title: "The disk is nearly full", text: `Only ${Math.round((disk.free / disk.total) * 100)}% is free. Databases can't take points once it is full.`, to: "/server" });
  if (restoring)
    concerns.push({ level: "warning", title: restoring === 1 ? "A database is waiting for its backup" : `${restoring} databases are waiting for their backups`, text: `${restoring === 1 ? "Its" : "Their"} files were missing when the server started.`, to: "/databases?state=restoring" });
  if (!backups && place !== "container" && place !== "memory")
    concerns.push({ level: "warning", title: "Nothing is backed up", text: "This server holds the only copy of every database. The BACKUP_ settings turn on nightly backups.", to: "/server" });
  if (plans.past_due)
    concerns.push({ level: "warning", title: plans.past_due === 1 ? "A payment is late" : `${plans.past_due} payments are late`, text: "Pro goes on while Bachs tries again.", to: "/people?plan=pro" });
  // With a night in between, none of them ran, although the server did.
  if (backups && !backups.last && now - server.started_at > 26 * 3_600_000)
    concerns.push({ level: "warning", title: "There was no backup last night", text: "The server has run for more than a day without finishing one.", to: "/server" });
  return concerns.sort((a, b) => Number(b.level === "danger") - Number(a.level === "danger"));
}
