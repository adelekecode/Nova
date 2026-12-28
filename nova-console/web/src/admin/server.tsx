import type { ReactNode } from "react";
import { get } from "../lib/api.ts";
import { ago, bytes, count, moment, plural } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Meter } from "../ui/basics.tsx";
import type { Overview, Server } from "./data.ts";
import { Loaded, Page, Panel, PanelHead } from "./parts.tsx";

const PLACES: Record<Server["place"], [text: string, isSafe: boolean]> = {
  volume: ["On a volume, so they outlive every deployment", true],
  machine: ["On the disk of this machine", true],
  container: ["Inside of the container. The next deployment deletes them", false],
  memory: ["In memory. The next start deletes them", false],
  unknown: ["This system doesn't say, as only Linux does", true],
};

type Row = [name: string, value: ReactNode, tone?: "good" | "warning" | "danger"];

/** Where the databases are, whether they are backed up, and what is set up. */
export function ServerPage() {
  // The same key as the first page, which has everything of this one.
  const overview = useResource("overview 24h", (signal) => get<Overview>("/admin/overview?range=24h", signal), 10_000);
  return (
    <Page title="Server" text="Where the databases are, whether they are backed up, and what is set up." resource={overview}>
      <Loaded resource={overview}>
        {({ server, disk_bytes, memory_bytes }) => {
          const [place, isSafe] = PLACES[server.place], { backups, assistant, billing, disk } = server;
          const last = backups?.last;
          return (
            <div className="grid items-start gap-4 xl:grid-cols-2">
              <Card title="Databases" text="Where they are kept, and how much room is left." rows={[
                ["Where they are", place, isSafe ? undefined : "danger"],
                ["Their size", `${bytes(disk_bytes)} on disk, ${bytes(memory_bytes)} in memory`],
                ["Postgres", `${bytes(server.postgres_bytes)}, with accounts, keys and dashboards`],
              ]}>
                {disk && <div className="px-5 py-4"><Meter label="Disk they are on" used={disk.total - disk.free} limit={disk.total} show={bytes} /></div>}
              </Card>
              <Card title="Backups" text="A copy of every database, away from this server." rows={backups ? [
                ["Every night", `At ${String(backups.hour).padStart(2, "0")}:00 UTC, encrypted`, "good"],
                ["The last ones", last ? `${ago(last.at)}: ${plural(last.done, "database")}${last.failed ? `, ${last.failed} failed` : ", none failed"}` : "None yet", last?.failed ? "danger" : undefined],
              ] : [["Every night", "Off. This server has the only copy. Set BACKUP_URL and the other BACKUP_ settings", "warning"]]} />
              <Card title="This server" text="What runs at the moment." rows={[
                ["Running since", <time title={ago(server.started_at)}>{moment(server.started_at)}</time>],
                ["Version", <span className="font-mono text-[13px]">{server.version}{server.commit && ` (${server.commit.slice(0, 8)})`}</span>],
              ]} />
              <Card title="What is set up" text="Each of these is turned on by its settings." rows={[
                ["Sign-in with GitHub", server.has_github ? "On" : "Off, so nobody can sign in", server.has_github ? "good" : "danger"],
                ["Assistant", assistant ? `On. ${count(assistant.asked)} questions today, with ${count(assistant.requests)} of ${count(assistant.limit)} requests to Claude` : "Off", assistant ? "good" : undefined],
                ["Payments", billing ? (billing.is_sandbox ? "On, in Bachs' sandbox. Nobody pays real money" : "On") : "Off, so everybody has Free", billing ? (billing.is_sandbox ? "warning" : "good") : undefined],
                ["Billing news on Discord", billing?.has_discord ? "On" : "Off", billing?.has_discord ? "good" : undefined],
              ]} />
            </div>
          );
        }}
      </Loaded>
    </Page>
  );
}

const dots = { good: "bg-good", warning: "bg-warning", danger: "bg-danger" };

function Card({ title, text, rows, children }: { title: string; text: string; rows: Row[]; children?: ReactNode }) {
  return (
    <Panel label={title}>
      <PanelHead title={title} text={text} />
      <dl className="divide-y divide-line">
        {rows.map(([name, value, tone]) => (
          <div key={name} className="grid gap-x-4 px-5 py-3.5 text-sm sm:grid-cols-[11rem_minmax(0,1fr)]">
            <dt className="text-muted">{name}</dt>
            <dd className="flex items-baseline gap-2">{tone && <span aria-hidden className={`size-2 shrink-0 rounded-full ${dots[tone]}`} />}<span>{value}</span></dd>
          </div>
        ))}
      </dl>
      {children && <div className="border-t border-line">{children}</div>}
    </Panel>
  );
}
