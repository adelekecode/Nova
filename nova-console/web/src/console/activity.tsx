import { useState } from "react";
import { get, messageOf, type Activity, type ActivityEntry } from "../lib/api.ts";
import { clockTime, date, moment, plural } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { Button, Problem } from "../ui/basics.tsx";
import { Icon, type IconName } from "../ui/icons.tsx";
import { Page, PageHeader, useDatabase, Waiting } from "./shell.tsx";

/** What happened. A name or a number of points comes after it. A newer server can send others. */
const KINDS: Record<string, [icon: IconName, text: string]> = {
  created: ["plus", "Created this database"],
  renamed: ["settings", "Renamed this database to"],
  started: ["play", "Started this database"],
  stopped: ["stop", "Stopped this database"],
  restored: ["data", "Restored this database from its backup, as the server had lost its data"],
  started_empty: ["warning", "Started this database without its old points, as the server had lost them"],
  sample_added: ["explore", "Started sending sample points"],
  key_created: ["key", "Created the key"],
  key_deleted: ["trash", "Deleted the key"],
  alert_created: ["bell", "Added the alert"],
  alert_changed: ["bell", "Changed the alert"],
  alert_deleted: ["trash", "Deleted the alert"],
  imported: ["up", "Imported"],
};

/** Who did what with a database in the console, and when. */
export function ActivityPage() {
  const { database } = useDatabase();
  useTitle(`Activity · ${database.name}`);
  const path = `/databases/${database.id}/activity`;
  const newest = useResource(path, (signal) => get<Activity>(path, signal));
  const [older, setOlder] = useState<Activity[]>([]);
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();

  if (!newest.data)
    return (
      <Page className="max-w-[860px]!">
        {newest.error ? <Problem onRetry={newest.reload}>{messageOf(newest.error)}</Problem> : <Waiting />}
      </Page>
    );

  const parts = [newest.data, ...older];
  const entries = parts.flatMap((part) => part.entries);
  const showOlder = async () => {
    setBusy(true);
    setError(undefined);
    try {
      const part = await get<Activity>(`${path}?before=${entries.at(-1)!.id}`);
      setOlder((older) => [...older, part]);
    } catch (error) {
      setError(error);
    }
    setBusy(false);
  };

  return (
    <Page className="max-w-[860px]!">
      <PageHeader title="Activity" />
      <p className="-mt-3 mb-7 max-w-[62ch] text-muted">
        What was done with this database in the console in the last {newest.data.kept_days} days. Points that programs write with a key aren't listed.
      </p>
      {entries.length === 0 ? (
        <p className="rounded-xl border border-line bg-surface px-5 py-6 text-sm text-muted">
          Nothing yet. When somebody creates a key, imports a file or changes an alert, it shows here.
        </p>
      ) : (
        <div className="space-y-6">
          {byDay(entries).map(([day, entries]) => (
            <section key={day} aria-label={day}>
              <h2 className="mb-2 text-[13px] font-semibold text-muted">{day}</h2>
              <ol className="divide-y divide-line rounded-xl border border-line bg-surface">
                {entries.map((entry) => (
                  <Entry key={entry.id} entry={entry} />
                ))}
              </ol>
            </section>
          ))}
        </div>
      )}
      {Boolean(error) && (
        <div className="mt-5">
          <Problem>{messageOf(error)}</Problem>
        </div>
      )}
      {parts.at(-1)!.has_more && (
        <div className="mt-6">
          <Button look="quiet" isBusy={isBusy} onClick={showOlder}>
            {isBusy ? "Loading…" : "Show older"}
          </Button>
        </div>
      )}
    </Page>
  );
}

function Entry({ entry }: { entry: ActivityEntry }) {
  const [icon, text] = KINDS[entry.kind] ?? ["more", entry.kind.replaceAll("_", " ")];
  return (
    <li className="flex items-start gap-3 px-4 py-3 text-sm sm:px-5">
      <Icon name={icon} size={16} className="mt-0.5 shrink-0 text-faint" />
      <p className="min-w-0 flex-1 wrap-anywhere">
        {text}
        {entry.name !== null && <> <b className="font-semibold">{entry.name}</b></>}
        {entry.points !== null && <> {plural(entry.points, "point")}</>}
        <span className="block text-[13px] text-muted">{entry.by ?? "Nova Console, by itself"}</span>
      </p>
      <time dateTime={new Date(entry.at).toISOString()} title={moment(entry.at)} className="shrink-0 text-[13px] text-faint tabular-nums">
        {clockTime(entry.at)}
      </time>
    </li>
  );
}

/** The entries of each day of the person who looks, which are in order already. */
function byDay(entries: ActivityEntry[]) {
  const today = new Date().toDateString();
  const yesterday = new Date();
  yesterday.setDate(yesterday.getDate() - 1);
  const days = new Map<string, ActivityEntry[]>();
  for (const entry of entries) {
    const day = new Date(entry.at).toDateString();
    const name = day === today ? "Today" : day === yesterday.toDateString() ? "Yesterday" : date(entry.at);
    days.set(name, [...(days.get(name) ?? []), entry]);
  }
  return [...days];
}
