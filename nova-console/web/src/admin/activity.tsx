import { useState } from "react";
import { get, messageOf } from "../lib/api.ts";
import { ago, moment, plural } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Button, Problem } from "../ui/basics.tsx";
import { Icon, type IconName } from "../ui/icons.tsx";
import type { Entry } from "./data.ts";
import { Empty, Loaded, Page, Panel, PanelFoot } from "./parts.tsx";

/** What somebody did, with the database after it. A newer server can send others. */
const KINDS: Record<string, string> = {
  created: "created", renamed: "renamed", started: "started", stopped: "stopped", restored: "restored from its backup",
  started_empty: "started without its old points", sample_added: "started sample points in", key_created: "created a key for",
  key_deleted: "deleted a key of", alert_created: "added an alert to", alert_changed: "changed an alert of", alert_deleted: "deleted an alert of", imported: "imported into",
};
const ICONS: Record<string, IconName> = {
  created: "plus", renamed: "file", started: "play", stopped: "stop", restored: "save", started_empty: "warning", sample_added: "bars",
  key_created: "key", key_deleted: "key", alert_created: "bell", alert_changed: "bell", alert_deleted: "bell", imported: "up",
};
/** These say it of the database, as nobody did them. */
const BY_ITSELF = new Set(["restored", "started_empty"]);

export type Part = { entries: Entry[]; has_more: boolean };

/** Some of what happened, the newest first. */
export const Entries = ({ entries }: { entries: Entry[] }) => (
  <ol className="divide-y divide-line">
    {entries.map((entry) => (
      <li key={entry.id} className="flex items-start gap-3 px-5 py-3.5 text-sm">
        <span className="grid size-8 shrink-0 place-items-center rounded-lg bg-sunken text-muted"><Icon name={ICONS[entry.kind] ?? "data"} size={16} /></span>
        <p className="min-w-0 flex-1 pt-1 wrap-anywhere">
          {BY_ITSELF.has(entry.kind) ? (
            <><b className="font-semibold">{entry.database}</b> of {entry.owner} was {KINDS[entry.kind]}</>
          ) : (
            <><b className="font-semibold">{entry.by ?? "The console"}</b> {KINDS[entry.kind] ?? entry.kind.replaceAll("_", " ")} <b className="font-semibold">{entry.database}</b></>
          )}
          {entry.points !== null && <span className="text-muted">, {plural(entry.points, "point")}</span>}
        </p>
        <time dateTime={new Date(entry.at).toISOString()} title={moment(entry.at)} className="shrink-0 pt-1 text-[13px] whitespace-nowrap text-faint">{ago(entry.at)}</time>
      </li>
    ))}
  </ol>
);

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
    <Page title="Activity" text="What people did in the console in the last 90 days." resource={newest}>
      <Loaded resource={newest}>
        {(first) => {
          const parts = [first, ...older], entries = parts.flatMap((part) => part.entries);
          return (
            <Panel label="Activity">
              {entries.length ? <Entries entries={entries} /> : <Empty icon="clock">Nobody has done anything in the console yet.</Empty>}
              {Boolean(error) && <div className="p-5 pt-2"><Problem>{messageOf(error)}</Problem></div>}
              {parts.at(-1)!.has_more && (
                <PanelFoot><Button look="quiet" size="small" isBusy={isBusy} onClick={() => showOlder(entries.at(-1)!.id)}>{isBusy ? "Loading…" : "Show older"}</Button></PanelFoot>
              )}
            </Panel>
          );
        }}
      </Loaded>
    </Page>
  );
}
