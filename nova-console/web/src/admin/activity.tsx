import { useState } from "react";
import { get, messageOf } from "../lib/api.ts";
import { ago, moment, plural } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Problem } from "../ui/basics.tsx";
import type { Entry } from "./data.ts";
import { Loaded, More, Page } from "./shell.tsx";

/** What somebody did, with the database after it. A newer server can send others. */
const KINDS: Record<string, string> = {
  created: "created", renamed: "renamed", started: "started", stopped: "stopped", restored: "restored from its backup",
  started_empty: "started without its old points", sample_added: "started sample points in", key_created: "created a key for",
  key_deleted: "deleted a key of", alert_created: "added an alert to", alert_changed: "changed an alert of", alert_deleted: "deleted an alert of", imported: "imported into",
};
/** These say it of the database, as nobody did them. */
const BY_ITSELF = new Set(["restored", "started_empty"]);

type Part = { entries: Entry[]; has_more: boolean };

/** What everybody does with their databases in the console. */
export function ActivityPage() {
  const newest = useResource("activity", (signal) => get<Part>("/admin/activity", signal));
  const [older, setOlder] = useState<Part[]>([]);
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const showOlder = async (before: number) => {
    setBusy(true);
    setError(undefined);
    try {
      const part = await get<Part>(`/admin/activity?before=${before}`);
      setOlder((older) => [...older, part]);
    } catch (error) {
      setError(error);
    }
    setBusy(false);
  };
  return (
    <Page title="Activity">
      <Loaded resource={newest}>
        {(first) => {
          const parts = [first, ...older], entries = parts.flatMap((part) => part.entries);
          if (!entries.length) return <p className="rounded-xl border border-line bg-surface px-5 py-8 text-center text-sm text-muted">Nobody has done anything in the console yet.</p>;
          return (
            <>
              <p className="-mt-3 mb-5 max-w-[62ch] text-sm text-muted">What people did in the console in the last 90 days. The names of keys and alerts, and what is in a database, stay with their owners.</p>
              <ol className="divide-y divide-line rounded-xl border border-line bg-surface">
                {entries.map((entry) => (
                  <li key={entry.id} className="flex items-baseline gap-4 px-5 py-2.5 text-sm">
                    <p className="min-w-0 flex-1 wrap-anywhere">
                      {BY_ITSELF.has(entry.kind) ? (
                        <><b className="font-semibold">{entry.database}</b> of {entry.owner} was {KINDS[entry.kind]}</>
                      ) : (
                        <><b className="font-semibold">{entry.by ?? "The console"}</b> {KINDS[entry.kind] ?? entry.kind.replaceAll("_", " ")} <b className="font-semibold">{entry.database}</b></>
                      )}
                      {entry.points !== null && <span className="text-muted">, {plural(entry.points, "point")}</span>}
                    </p>
                    <time dateTime={new Date(entry.at).toISOString()} title={moment(entry.at)} className="shrink-0 text-[13px] text-faint">{ago(entry.at)}</time>
                  </li>
                ))}
              </ol>
              {Boolean(error) && <div className="mt-5"><Problem>{messageOf(error)}</Problem></div>}
              {parts.at(-1)!.has_more && <More isBusy={isBusy} onClick={() => showOlder(entries.at(-1)!.id)} />}
            </>
          );
        }}
      </Loaded>
    </Page>
  );
}
