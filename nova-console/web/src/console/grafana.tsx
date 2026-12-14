import { Link } from "react-router";
import { API_URL } from "../lib/api.ts";
import { dashboardFor } from "../lib/grafana.ts";
import { Button, CopyButton } from "../ui/basics.tsx";
import { useDatabase } from "./shell.tsx";

const Copied = ({ label, text }: { label: string; text: string }) => (
  <div className="flex items-center gap-3 border-t border-line py-1 pr-1 pl-3 first:border-0">
    <span className="w-24 shrink-0 text-[13px] text-muted">{label}</span>
    <code className="min-w-0 flex-1 truncate font-mono text-[13px]" title={text}>{text}</code>
    <CopyButton look="icon" label={`Copy: ${label}`} text={text} />
  </div>
);

/** Shows a database in Grafana, for people who have it already. */
export function Grafana() {
  const { database, metrics } = useDatabase();
  const known = metrics.data?.metrics ?? [];
  const download = () => {
    const url = URL.createObjectURL(new Blob([dashboardFor(database.name, known)], { type: "application/json" }));
    const link = Object.assign(document.createElement("a"), { href: url, download: "nova-grafana.json" });
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 10_000);
  };
  const number = "grid size-6 shrink-0 place-items-center rounded-full bg-accent-soft text-[13px] font-bold text-accent";
  return (
    <section className="mt-6 grid gap-x-12 gap-y-6 rounded-xl border border-line bg-surface p-5 sm:p-7 lg:grid-cols-[minmax(0,4fr)_minmax(0,7fr)]">
      <div>
        <h2 className="title text-lg">Use it in Grafana</h2>
        <p className="mt-2 text-sm text-muted">If your charts are in Grafana already, Nova can be beside them. Nothing has to be installed here.</p>
        <Link to="/docs/grafana" className="mt-5 inline-block text-sm font-semibold text-accent underline underline-offset-2">Every step, and your own charts</Link>
      </div>
      <ol className="min-w-0 space-y-5 text-sm">
        <li className="flex gap-3.5"><span className={number}>1</span><p className="pt-0.5">In Grafana, install the data source <b className="font-semibold">Infinity</b> and add one.</p></li>
        <li className="flex gap-3.5">
          <span className={number}>2</span>
          <div className="min-w-0 flex-1 pt-0.5">
            <p>Choose <b className="font-semibold">Bearer token</b> for its authentication, with a key that can only read. Then fill in:</p>
            <div className="mt-2.5 rounded-md border border-line bg-sunken"><Copied label="Base URL" text={API_URL} /><Copied label="Allowed hosts" text={API_URL} /></div>
          </div>
        </li>
        <li className="flex gap-3.5">
          <span className={number}>3</span>
          <div className="min-w-0 flex-1 pt-0.5">
            <p>Import this dashboard. It has a chart for {known.length > 12 ? "12 of your metrics" : "each of your metrics"}, and Grafana asks for the data source.</p>
            <Button className="mt-3" look="quiet" size="small" icon="file" disabled={!known.length} onClick={download}>Download the dashboard</Button>
            {!known.length && metrics.data && <span className="ml-3 text-[13px] text-muted">There are no metrics yet.</span>}
          </div>
        </li>
      </ol>
    </section>
  );
}
