import { useMemo, useState, type ReactNode } from "react";
import { useSearchParams } from "react-router";
import { get } from "../lib/api.ts";
import { ago, bytes, count, moment } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Segments, StateLabel, states } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { isFaulty, type AdminDatabase, type State } from "./data.ts";
import { Loaded, Page } from "./shell.tsx";
import { has, PlanLabel, Search, Table, type Column } from "./table.tsx";

const columns: Column<AdminDatabase>[] = [
  {
    name: "Database", by: ({ name }) => name,
    cell: ({ name, id, reason, failed_since, ...faults }) => (
      <div className="max-w-[34rem] min-w-48 sm:min-w-80">
        <span className="font-semibold wrap-anywhere" title={id}>{name}</span>
        {(failed_since || reason) && (
          <span className="mt-1 block text-[13px] text-danger">
            {failed_since && <>Since {moment(failed_since)}. </>}
            {reason && <span className="font-mono text-[12px] wrap-anywhere">{reason}</span>}
          </span>
        )}
        <Faults {...faults} />
      </div>
    ),
  },
  { name: "Owner", by: ({ owner }) => owner, cell: ({ owner, plan }) => <span className="flex items-center gap-2 whitespace-nowrap">{owner}{plan === "pro" && <PlanLabel plan={plan} />}</span> },
  { name: "State", by: ({ state }) => state, cell: ({ state }) => <span className="whitespace-nowrap"><StateLabel state={state} /></span> },
  { name: "Points today", isNumber: true, by: ({ points }) => points, cell: ({ points }) => count(points) },
  { name: "Questions today", isNumber: true, by: ({ queries }) => queries, cell: ({ queries }) => count(queries) },
  { name: "Disk", isNumber: true, by: ({ disk_bytes }) => disk_bytes ?? -1, cell: ({ disk_bytes }) => (disk_bytes === null ? "–" : bytes(disk_bytes)) },
  { name: "Memory", isNumber: true, by: ({ memory_bytes }) => memory_bytes ?? -1, cell: ({ memory_bytes }) => (memory_bytes === null ? "–" : bytes(memory_bytes)) },
  { name: "Created", isNumber: true, by: ({ created_at }) => created_at, cell: ({ created_at }) => <time title={moment(created_at)}>{ago(created_at)}</time> },
];

type FaultsProps = Pick<AdminDatabase, "damaged_since" | "kept_backup" | "kept_problem" | "kept_problem_since" | "lost_at" | "restored_from">;

/** What is wrong with a database although it may run, and which backup can be restored. */
function Faults({ damaged_since, kept_backup, kept_problem, kept_problem_since, lost_at, restored_from }: FaultsProps) {
  return (
    <>
      {damaged_since !== null && <Fault>Damaged, noticed on {moment(damaged_since)}. {kept_backup === null && kept_problem === null && "There is no good backup of it."}</Fault>}
      {kept_backup !== null && <span className="mt-1 block text-[13px] text-muted">The last good backup is of {moment(kept_backup)}.</span>}
      {kept_problem !== null && (
        <Fault>
          Since {moment(kept_problem_since!)}, its last good backup can't be looked after: <span className="font-mono text-[12px]">{kept_problem}</span>
        </Fault>
      )}
      {lost_at !== null && <Fault>Lost its files on {moment(lost_at)}. {restored_from === null ? "It started empty." : `Restored from the backup of ${moment(restored_from)}.`}</Fault>}
    </>
  );
}

const Fault = ({ children }: { children: ReactNode }) => (
  <span className="mt-1 flex items-baseline gap-1.5 text-[13px]">
    <Icon name="warning" size={13} className="shrink-0 translate-y-0.5 text-warning" />
    <span className="wrap-anywhere">{children}</span>
  </span>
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
    <Page title="Databases" aside={<Search label="Name, owner or id" value={wanted} onChange={setWanted} />}>
      <Loaded resource={databases}>
        {({ total, databases }) => (
          <>
            <div className="mb-4 flex flex-wrap items-center justify-between gap-3">
              <Segments label="State" options={options} value={state} onChange={(state) => setParameters(state === "all" ? {} : { state }, { replace: true })} />
              <p className="text-[13px] text-muted">{shown.length === total ? `${count(total)} in all` : `${count(shown.length)} of ${count(total)}`}{databases.length < total && `. Only the newest ${count(databases.length)} are here`}</p>
            </div>
            <Table label="Databases" columns={columns} rows={shown} empty={total ? "No database fits this." : "Nobody has made a database yet."} />
            <p className="mt-3 text-[13px] text-muted">Today is the last 24 hours. Sizes are of databases that run, measured once a minute.</p>
          </>
        )}
      </Loaded>
    </Page>
  );
}
