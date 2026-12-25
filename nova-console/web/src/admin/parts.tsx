/** What the pages of the admin site are made of. */
import { useEffect, useMemo, type ReactNode } from "react";
import { Link } from "react-router";
import { ApiError, messageOf } from "../lib/api.ts";
import type { Resource } from "../lib/hooks.ts";
import { Button, IconButton, Problem } from "../ui/basics.tsx";
import { Icon, type IconName } from "../ui/icons.tsx";
import type { State } from "./data.ts";

type PageProps = { title: string; text: string; resource: Resource<unknown>; actions?: ReactNode; children: ReactNode };

export function Page({ title, text, resource: { data, isLoading, reload }, actions, children }: PageProps) {
  useEffect(() => void (document.title = `${title} · Nova Admin`), [title]);
  const loadedAt = useMemo(() => data !== undefined && new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" }), [data]);
  return (
    <div className="mx-auto flex max-w-[1680px] flex-col gap-6 p-5 lg:p-8">
      <header className="flex flex-col gap-4 py-1 lg:flex-row lg:items-start lg:justify-between">
        <div className="min-w-0 lg:max-w-3xl lg:flex-1">
          <h1 className="text-3xl font-bold tracking-tight">{title}</h1>
          <p className="mt-2 text-sm leading-6 font-medium text-muted">{text}</p>
          <p className="figures mt-2 h-4 text-xs font-medium text-faint">{loadedAt && `Updated ${loadedAt}`}</p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {actions}
          <Button look="quiet" onClick={reload}><Icon name="refresh" size={16} className={isLoading ? "animate-spin" : ""} />Refresh</Button>
        </div>
      </header>
      {children}
    </div>
  );
}

/** Something that was loaded, or why it wasn't. Old data stays when a later attempt fails, and that is said. */
export function Loaded<T>({ resource, children }: { resource: Resource<T>; children: (data: T) => ReactNode }) {
  const { data, error, reload } = resource;
  // The session ended, or this account was taken off the list. Loading the page again shows how to sign in.
  const isOut = error instanceof ApiError && error.status === 401;
  useEffect(() => void (isOut && location.reload()), [isOut]);
  return (
    <>
      {Boolean(error) && !isOut && <Problem onRetry={reload}>{messageOf(error)}{data !== undefined && " What you see may be old."}</Problem>}
      {data !== undefined ? children(data) : !error && <Panel label="Loading"><p role="status" className="py-20 text-center text-sm font-medium text-muted">Loading…</p></Panel>}
    </>
  );
}

export const Panel = ({ label, className = "", children }: { label: string; className?: string; children: ReactNode }) => (
  <section aria-label={label} className={`min-w-0 overflow-hidden rounded-[28px] border border-line bg-surface shadow-[0_14px_36px_rgb(17_20_43/0.04)] ${className}`}>{children}</section>
);

export const PanelHead = ({ title, text, link }: { title: string; text: string; link?: { to: string; name: string } }) => (
  <div className="flex items-start justify-between gap-4 border-b border-line px-5 py-4">
    <div className="min-w-0">
      <h2 className="text-xl font-bold tracking-tight">{title}</h2>
      <p className="mt-1 text-sm text-muted">{text}</p>
    </div>
    {link && <Link to={link.to} className="flex shrink-0 items-center gap-0.5 pt-1 text-sm font-bold whitespace-nowrap text-muted hover:text-ink">{link.name}<Icon name="right" size={16} /></Link>}
  </div>
);

export const PanelFoot = ({ children }: { children: ReactNode }) => (
  <div className="flex flex-wrap items-center justify-between gap-x-6 gap-y-1 border-t border-line px-5 py-3 text-xs font-medium text-muted">{children}</div>
);

export const Empty = ({ icon, children }: { icon: IconName; children: ReactNode }) => (
  <div className="flex flex-col items-center gap-3 px-5 py-12 text-center text-sm font-medium text-muted">
    <span className="grid size-10 place-items-center rounded-xl bg-sunken"><Icon name={icon} /></span>
    <p>{children}</p>
  </div>
);

export type Tone = "good" | "warning" | "danger" | "plain";
const tones: Record<Tone, string> = {
  good: "bg-good/12 text-good", warning: "bg-warning/12 text-warning", danger: "bg-danger/12 text-danger", plain: "bg-sunken text-muted",
};
export const TONES: Record<State, Tone> = { running: "good", starting: "warning", restoring: "warning", stopped: "plain", failed: "danger" };

export const Chip = ({ tone, children }: { tone: Tone; children: ReactNode }) => (
  <span className={`inline-block rounded-full px-2.5 py-1 text-xs font-bold whitespace-nowrap ${tones[tone]}`}>{children}</span>
);

/** One number, and what it means. */
export function Metric({ icon, name, value, note, to }: { icon: IconName; name: string; value: string; note: string; to?: string }) {
  return (
    <article className={`relative rounded-[28px] border border-line bg-surface p-4 shadow-[0_14px_36px_rgb(17_20_43/0.04)] transition-colors sm:p-5 ${to ? "hover:border-line-strong" : ""}`}>
      <div className="flex items-center justify-between gap-2 text-sm font-bold text-muted">
        <h2>{to ? <Link to={to} className="after:absolute after:inset-0 after:rounded-[28px]">{name}</Link> : name}</h2>
        <Icon name={icon} className="shrink-0 text-faint" />
      </div>
      <p className="mt-3 text-2xl font-bold tracking-tight">{value}</p>
      <p className="mt-1 text-[13px] font-medium text-muted">{note}</p>
    </article>
  );
}

export function Search({ label, value, onChange }: { label: string; value: string; onChange: (value: string) => void }) {
  return (
    <div className="relative min-w-0 flex-1 basis-56">
      <Icon name="search" size={16} className="pointer-events-none absolute top-1/2 left-3.5 -translate-y-1/2 text-faint" />
      <input type="text" aria-label={label} value={value} onChange={(event) => onChange(event.target.value)} placeholder={label} className="h-10 w-full rounded-md border border-line bg-surface pr-10 pl-10 text-sm outline-offset-0 placeholder:text-faint" />
      {value && <IconButton icon="close" label="Clear the search" onClick={() => onChange("")} className="absolute top-1 right-1" />}
    </div>
  );
}

export function Filter({ label, options, value, onChange }: { label: string; options: readonly (readonly [string, string])[]; value: string; onChange: (value: string) => void }) {
  return (
    <label className="relative inline-flex h-10 items-center rounded-md border border-line bg-surface text-[13px] font-bold hover:border-line-strong">
      <span className="pl-3.5 text-muted">{label}:</span>
      <select value={value} onChange={(event) => onChange(event.target.value)} className="h-full appearance-none rounded-md bg-transparent pr-9 pl-1.5 outline-offset-0">
        {options.map(([option, name]) => <option key={option} value={option}>{name}</option>)}
      </select>
      <Icon name="down" size={14} className="pointer-events-none absolute right-3 text-faint" />
    </label>
  );
}
