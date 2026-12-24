import { useState, type FormEvent } from "react";
import { call, get, messageOf, type Chart, type Dashboard, type SavedQuery } from "../lib/api.ts";
import { useResource } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { Button, Dialog, Field, LinkButton, Menu, menuItem, Problem, Select } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { Icon } from "../ui/icons.tsx";
import { isMoving, titleOf } from "./commands.ts";

type Props = { database: string; command: string; side?: "above" | "below"; align?: "left" | "right" };

/** Keeps a query: under a name, or as a chart on a dashboard. */
export function SaveMenu({ database, command, side, align = "right" }: Props) {
  const [open, setOpen] = useState<"name" | "dashboard">();
  const close = () => setOpen(undefined);
  return (
    <>
      <Menu label="Save" side={side} align={align} button={
        <span className="inline-flex h-8 items-center gap-2 rounded-md border border-line-strong bg-surface px-2.5 text-[13px] font-semibold hover:border-faint hover:bg-sunken"><Icon name="save" size={16} />Save</span>
      }>
        <button type="button" className={menuItem} onClick={() => setOpen("dashboard")}><Icon name="dashboards" />Add to a dashboard</button>
        <button type="button" className={menuItem} onClick={() => setOpen("name")}><Icon name="save" />Save with a name</button>
      </Menu>
      <Dialog title="Save this query" isOpen={open === "name"} onClose={close}><NameForm database={database} command={command} onClose={close} /></Dialog>
      <Dialog title="Add to a dashboard" isOpen={open === "dashboard"} onClose={close}><PinForm database={database} command={command} onClose={close} /></Dialog>
    </>
  );
}

const Shown = ({ command }: { command: string }) => (
  <code className="scroll-x block rounded-md bg-sunken px-3 py-2 font-mono text-[13px] whitespace-nowrap" tabIndex={0}><Command>{command}</Command></code>
);

function NameForm({ database, command, onClose }: { database: string; command: string; onClose: () => void }) {
  const saved = useResource("saved", (signal) => get<SavedQuery[]>(`/databases/${database}/saved`, signal));
  const [name, setName] = useState(() => titleOf(command));
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const isTaken = saved.data?.some((query) => query.name === name.trim());
  const save = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      await call("POST", `/databases/${database}/saved`, { name, command });
      say(`${name} is saved`);
      onClose();
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };
  return (
    <form onSubmit={save} className="space-y-5">
      <Shown command={command} />
      <Field label="Name" value={name} onChange={(event) => setName(event.target.value)} maxLength={60} required autoComplete="off" hint={isTaken ? "There is one with this name, and it will be replaced." : "It will be in every new tab of the Query page."} />
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
      <div className="flex justify-end gap-2"><Button look="quiet" onClick={onClose}>Cancel</Button><Button type="submit" isBusy={isBusy}>Save</Button></div>
    </form>
  );
}

/** A command of one value for each series is a number, and the others have a course to draw. */
const viewFor = (command: string): Chart["view"] => (!/^\s*(query|range)\b/i.test(command) ? "table" : /\s(last|first)\s+1\s*$/i.test(command) ? "number" : "chart");

function PinForm({ database, command, onClose }: { database: string; command: string; onClose: () => void }) {
  const dashboards = useResource("dashboards", (signal) => get<Dashboard[]>(`/databases/${database}/dashboards`, signal));
  const [title, setTitle] = useState(() => titleOf(command));
  const [choice, setChoice] = useState<string>();
  const [name, setName] = useState("My dashboard");
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [added, setAdded] = useState<{ id: string; name: string }>();
  const list = dashboards.data;
  const target = list?.find((dashboard) => dashboard.id === choice) ?? (choice === "new" ? undefined : list?.[0]);

  const add = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    const chart: Chart = { title, command, view: viewFor(command), is_wide: false };
    try {
      if (target) {
        await call("PUT", `/databases/${database}/dashboards/${target.id}`, { name: target.name, charts: [...target.charts, chart] });
        setAdded(target);
      } else {
        const { id } = await call<{ id: string }>("POST", `/databases/${database}/dashboards`, { name, charts: [chart] });
        setAdded({ id, name });
      }
      say(`It is on ${target?.name ?? name} now`);
    } catch (error) { setError(error); }
    setBusy(false);
  };

  if (added) {
    return (
      <div>
        <p className="flex items-start gap-2.5"><Icon name="check" className="mt-0.5 text-good" /><span>It is on <b className="font-semibold">{added.name}</b> now, and stays up to date there.</span></p>
        <div className="mt-6 flex justify-end gap-2">
          <Button look="quiet" onClick={onClose} autoFocus>Stay here</Button>
          <LinkButton to={`/app/${database}/dashboards/${added.id}`}>Open the dashboard</LinkButton>
        </div>
      </div>
    );
  }
  return (
    <form onSubmit={add} className="space-y-5">
      <Shown command={command} />
      {!isMoving(command) && <p className="text-[13px] text-muted">This query has fixed times, so its chart won't change. Use times such as <code className="font-mono">-1h now</code> for one that does.</p>}
      <Field label="Title" value={title} onChange={(event) => setTitle(event.target.value)} maxLength={60} required autoComplete="off" />
      {list && list.length > 0 && (
        <Select label="Dashboard" value={target?.id ?? "new"} onChange={(event) => setChoice(event.target.value)}>
          {list.map((dashboard) => <option key={dashboard.id} value={dashboard.id}>{dashboard.name}</option>)}
          <option value="new">New dashboard…</option>
        </Select>
      )}
      {list && !target && <Field label="Name of the new dashboard" value={name} onChange={(event) => setName(event.target.value)} maxLength={60} required autoComplete="off" />}
      {Boolean(error ?? dashboards.error) && <Problem>{messageOf(error ?? dashboards.error)}</Problem>}
      <div className="flex justify-end gap-2"><Button look="quiet" onClick={onClose}>Cancel</Button><Button type="submit" isBusy={isBusy} disabled={!list}>Add</Button></div>
    </form>
  );
}
