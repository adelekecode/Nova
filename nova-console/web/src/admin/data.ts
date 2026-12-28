/** What the server tells the admin site. It has no points of anybody, and no names of metrics. */
import type { Plan } from "../lib/api.ts";
import { moment } from "../lib/format.ts";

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
  backups: { hour: number; since: number | null; last: { at: number; done: number; failed: number } | null } | null;
  has_github: boolean;
  assistant: { asked: number; requests: number; limit: number } | null;
  billing: { is_sandbox: boolean; has_discord: boolean } | null;
};
/** How many databases somebody has to look at, although they may run. Losses are those of the last week. */
export type Faults = {
  damaged: number; damaged_since: number | null; damaged_kept: number; damaged_without_backup: number;
  unkept: number; unkept_since: number | null; restored: number; emptied: number;
  /** Those that the last nights left out, whatever the reason, and since when the first of them has none. */
  old_backups: number; oldest_backup: number | null;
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
  faults: Faults;
  reports: Report[];
};
export type AdminDatabase = {
  id: string; name: string; owner: string; plan: Plan; created_at: number; state: State;
  failed_since: number | null; reason: string | null;
  /** Of any kind, and of one that was whole. */
  last_backup: number | null; last_good_backup: number | null; is_backup_old: boolean;
  damaged_since: number | null; kept_backup: number | null; kept_problem: string | null; kept_problem_since: number | null;
  lost_at: number | null; restored_from: number | null; newer_backup: number | null; points: number; queries: number;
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

const FAULTY = "/databases?state=faulty";
export type Concern = { level: "danger" | "warning"; title: string; text: string; to?: string };

/** Longer than from one night to the next, also if one of them takes long. */
const NIGHTS_STOPPED = 36 * 3_600_000;

/** The server's first page counts losses for as long. */
const LOSS_IS_NEWS = 7 * 24 * 3_600_000;

/** Whether somebody has to look at a database, whatever state it is in. */
export const isFaulty = ({ state, damaged_since, kept_problem, lost_at, is_backup_old }: Pick<AdminDatabase, "state" | "damaged_since" | "kept_problem" | "lost_at" | "is_backup_old">, now = Date.now()) =>
  state === "failed" || is_backup_old || damaged_since !== null || kept_problem !== null || (lost_at !== null && now - lost_at < LOSS_IS_NEWS);

/** Which damaged databases can be restored. Without backups, or where the server can't look after them, it says nothing. */
function backupsOf({ damaged, damaged_kept: kept, damaged_without_backup: without }: Faults, areLookedAfter: boolean) {
  const texts = !areLookedAfter ? [] : damaged === 1
    ? [kept && "Its last good backup is kept until it is whole again, so it can be restored.", without && "There is no good backup of it."]
    : [kept && (kept === damaged ? "Their last good backups are kept until they are whole again, so they can be restored." : `The last good backup is kept for ${kept} of them.`), without && `There is no good backup of ${without} of them.`];
  return texts.filter(Boolean).map((text) => ` ${text}`).join("");
}

/** What somebody has to do something about, the worst first. */
export function concernsOf({ databases, server, plans, faults, now }: Pick<Overview, "databases" | "server" | "plans" | "faults" | "now">): Concern[] {
  const concerns: Concern[] = [];
  const { place, backups, disk } = server, failed = databases.states.failed ?? 0, restoring = databases.states.restoring ?? 0;
  if (place === "container" || place === "memory")
    concerns.push({
      level: "danger", title: "The next deployment deletes every database", to: "/server",
      text: `The databases aren't on a volume. ${backups ? "Only last night's backups would be left." : "There are no backups either."} Add a volume at DATA_DIR.`,
    });
  if (failed)
    concerns.push({ level: "danger", title: failed === 1 ? "A database isn't running" : `${failed} databases aren't running`, text: failed === 1 ? "The server keeps trying to start it. The reason is below its name." : "The server keeps trying to start them. The reasons are below their names.", to: "/databases?state=failed" });
  if (faults.damaged)
    concerns.push({
      level: "danger", title: faults.damaged === 1 ? "A database is damaged" : `${faults.damaged} databases are damaged`, to: FAULTY,
      text: `${faults.damaged === 1 ? "It runs, but points may be missing. That was" : "They run, but points may be missing. The first was"} noticed on ${moment(faults.damaged_since!)}.${backupsOf(faults, server.backups !== null)}`,
    });
  if (faults.unkept)
    concerns.push({
      level: "danger", title: faults.unkept === 1 ? "The last good backup of a database can get lost" : `The last good backups of ${faults.unkept} databases can get lost`, to: FAULTY,
      text: `${faults.unkept === 1 ? "It couldn't be looked after since" : "They couldn't be looked after, the first since"} ${moment(faults.unkept_since!)}, and the storage deletes backups after 8 days. The reason is in the list of databases.`,
    });
  const lost = faults.restored + faults.emptied;
  if (lost)
    concerns.push({
      level: "danger", title: lost === 1 ? "A database lost its files" : `${lost} databases lost their files`, to: FAULTY,
      text: `In the last week. ${[faults.restored && `${faults.restored} restored from a backup`, faults.emptied && `${faults.emptied} started empty`].filter(Boolean).join(", ")}.`,
    });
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
  const waitingSince = backups && (backups.last?.at ?? backups.since);
  const haveNightsStopped = Boolean(waitingSince && now - waitingSince > NIGHTS_STOPPED);
  if (backups && faults.old_backups && !haveNightsStopped)
    concerns.push({
      level: "danger", title: faults.old_backups === 1 ? "A database has no new backup" : `${faults.old_backups} databases have no new backups`, to: FAULTY,
      text: `The nights leave ${faults.old_backups === 1 ? "it" : "them"} out, ${faults.old_backups === 1 ? "" : "the first "}since ${moment(faults.oldest_backup!)}. A database needs twice its own size as free space on the disk. The reports on the server's page say why.`,
    });
  if (waitingSince && haveNightsStopped)
    concerns.push({
      level: "danger", title: backups.last ? "The nightly backups have stopped" : "There was no backup yet", to: "/server",
      text: backups.last ? `The last night with backups ended on ${moment(waitingSince)}.` : `The server has the settings for them since ${moment(waitingSince)}.`,
    });
  return concerns.sort((a, b) => Number(b.level === "danger") - Number(a.level === "danger"));
}
