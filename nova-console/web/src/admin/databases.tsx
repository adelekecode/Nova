import { useMemo, useState, type ReactNode } from "react";
import { useSearchParams } from "react-router";
import { get } from "../lib/api.ts";
import { ago, bytes, count, moment } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { states } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { isFaulty, type AdminDatabase, type State } from "./data.ts";
import { Chip, Filter, Loaded, Page, Panel, PanelFoot, Search, TONES } from "./parts.tsx";
import { has, PlanLabel, Shown, Table, type Column } from "./table.tsx";

const columns: Column<AdminDatabase>[] = [
  {
    name: "Database", by: ({ name }) => name,
    cell: ({ name, id }) => <span className="block max-w-80 min-w-32 font-semibold wrap-anywhere" title={id}>{name}</span>,
  },
  { name: "Owner", by: ({ owner }) => owner, cell: ({ owner, plan }) => <span className="flex items-center gap-2 whitespace-nowrap">{owner}{plan === "pro" && <PlanLabel plan={plan} />}</span> },
  { name: "State", by: ({ state }) => state, cell: ({ state }) => <Chip tone={TONES[state]}>{states[state][0]}</Chip> },
  { name: "Points today", isNumber: true, by: ({ points }) => points, cell: ({ points }) => count(points) },
  { name: "Questions today", isNumber: true, by: ({ queries }) => queries, cell: ({ queries }) => count(queries) },
  { name: "Disk", isNumber: true, by: ({ disk_bytes }) => disk_bytes ?? -1, cell: ({ disk_bytes }) => (disk_bytes === null ? "–" : bytes(disk_bytes)) },
  { name: "Memory", isNumber: true, by: ({ memory_bytes }) => memory_bytes ?? -1, cell: ({ memory_bytes }) => (memory_bytes === null ? "–" : bytes(memory_bytes)) },
  {
    name: "Last backup", isNumber: true, by: ({ last_backup }) => last_backup ?? -1,
    cell: ({ last_backup, last_good_backup }) => (last_backup === null ? "–" : (
      <time title={`${moment(last_backup)}. ${last_good_backup === null ? "None is known to be whole" : `The last whole one is of ${moment(last_good_backup)}`}`}>{ago(last_backup)}</time>
    )),
  },
  { name: "Created", isNumber: true, by: ({ created_at }) => created_at, cell: ({ created_at }) => <time title={moment(created_at)}>{ago(created_at)}</time> },
];

/** What is wrong with a database although it may run, and which backup can be restored. */
function faultsOf({ state, failed_since, reason, damaged_since, kept_backup, kept_problem, kept_problem_since, lost_at, restored_from, newer_backup, last_backup, created_at, is_backup_old }: AdminDatabase) {
  if (state !== "failed" && !is_backup_old && [failed_since, reason, damaged_since, kept_backup, kept_problem, lost_at].every((fault) => fault === null)) return null;
  return (
    <>
      {(failed_since !== null || reason) && <Fault tone="danger">Not working{failed_since !== null && ` since ${moment(failed_since)}`}. {reason && <span className="font-mono text-[12px]">{reason}</span>}</Fault>}
      {damaged_since !== null && <Fault>Damaged, noticed on {moment(damaged_since)}. {kept_backup === null && kept_problem === null && "There is no good backup of it."}</Fault>}
      {kept_problem !== null && <Fault>Since {moment(kept_problem_since!)}, its last good backup can't be looked after: <span className="font-mono text-[12px]">{kept_problem}</span></Fault>}
      {is_backup_old && <Fault>{last_backup === null ? `It never had a backup, and is there since ${moment(created_at)}.` : `Its last backup is of ${moment(last_backup)}.`} The nights since then left it out.</Fault>}
      {lost_at !== null && <Fault>Lost its files on {moment(lost_at)}. {restored_from === null ? "It started empty." : `Restored from the backup of ${moment(restored_from)}.`}{newer_backup !== null && ` The newer one of ${moment(newer_backup)} couldn't be read.`}</Fault>}
      {kept_backup !== null && <p className="pl-5.5 text-muted">The last good backup is of {moment(kept_backup)}.</p>}
    </>
  );
}

const Fault = ({ tone = "warning", children }: { tone?: "warning" | "danger"; children: ReactNode }) => (
  <p className="flex items-baseline gap-2">
    <Icon name="warning" size={14} className={`shrink-0 translate-y-0.5 ${tone === "danger" ? "text-danger" : "text-warning"}`} />
    <span className="min-w-0 wrap-anywhere">{children}</span>
  </p>
);

/** Every database: whose it is, whether it runs, and how much it is used. Nobody's points are here. */
export function DatabasesPage() {
  const databases = useResource("databases", (signal) => get<{ total: number; databases: AdminDatabase[] }>("/admin/databases", signal), 10_000);
  const [parameters, setParameters] = useSearchParams();
  const [wanted, setWanted] = useState("");
  const state = parameters.get("state") ?? "all";
  const all = databases.data?.databases;
  const shown = useMemo(() => all?.filter((database) => (state === "all" || (state === "faulty" ? isFaulty(database) : database.state === state)) && has(wanted, database.name, database.owner, database.id)) ?? [], [all, state, wanted]);
  const options = [["all", "All"], ...(state === "faulty" || all?.some((database) => isFaulty(database)) ? [["faulty", "With a fault"] as const] : []), ...(Object.keys(states) as State[]).filter((name) => name === state || all?.some((database) => database.state === name)).map((name) => [name, states[name][0]] as const)] as const;
  return (
    <Page title="Databases" text="Whose they are, whether they run, and how much they are used." resource={databases}>
      <Loaded resource={databases}>
        {({ total, databases }) => (
          <Panel label="Databases">
            <div className="flex flex-wrap items-center gap-2 border-b border-line p-4">
              <Search label="Name, owner or id" value={wanted} onChange={setWanted} />
              <Filter label="State" options={options} value={state} onChange={(state) => setParameters(state === "all" ? {} : { state }, { replace: true })} />
            </div>
            <Table label="Databases" columns={columns} rows={shown} note={faultsOf} empty={total ? "No database fits this." : "Nobody has made a database yet."} />
            <PanelFoot><Shown shown={shown.length} loaded={databases.length} total={total} /><span>Today is the last 24 hours. Sizes are of databases that run.</span></PanelFoot>
          </Panel>
        )}
      </Loaded>
    </Page>
  );
}
