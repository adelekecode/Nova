import { useEffect, useRef, useState, type ButtonHTMLAttributes, type InputHTMLAttributes, type ReactNode, type SelectHTMLAttributes } from "react";
import { Link, type LinkProps } from "react-router";
import type { Database } from "../lib/api.ts";
import { Icon, type IconName } from "./icons.tsx";

type Look = "main" | "quiet" | "bare" | "danger";

const looks: Record<Look, string> = {
  main: "bg-button text-on-button hover:bg-button-hover",
  quiet: "border border-line-strong bg-surface text-ink hover:border-faint hover:bg-sunken",
  bare: "text-muted hover:bg-sunken hover:text-ink",
  danger: "border border-danger text-danger hover:bg-danger-soft",
};
const shape = (look: Look, size: "small" | "normal" | "large") =>
  `inline-flex items-center justify-center gap-2 rounded-md font-semibold whitespace-nowrap transition-colors duration-100 select-none disabled:opacity-50 disabled:pointer-events-none ${looks[look]} ${
    { small: "h-8 px-2.5 text-[13px]", normal: "h-9.5 px-3.5 text-sm", large: "h-12 px-5 text-base" }[size]
  }`;

type ButtonProps = { look?: Look; size?: "small" | "normal" | "large"; icon?: IconName; isBusy?: boolean };

export function Button({ look = "main", size = "normal", icon, isBusy, children, className = "", ...rest }: ButtonProps & ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <button type="button" className={`${shape(look, size)} ${className}`} aria-busy={isBusy} disabled={isBusy || rest.disabled} {...rest}>
      {icon && <Icon name={icon} size={16} />}
      {children}
    </button>
  );
}

export const LinkButton = ({ look = "main", size = "normal", icon, children, className = "", ...rest }: ButtonProps & LinkProps) => (
  <Link className={`${shape(look, size)} ${className}`} {...rest}>
    {icon && <Icon name={icon} size={16} />}
    {children}
  </Link>
);

/** A link that leaves the website's own pages, such as the one to GitHub. */
export const OutsideButton = ({ look = "main", size = "normal", children, className = "", href }: ButtonProps & { href: string; children: ReactNode; className?: string }) => (
  <a href={href} className={`${shape(look, size)} ${className}`}>{children}</a>
);

export function IconButton({ icon, label, className = "", ...rest }: { icon: IconName; label: string } & ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <button type="button" aria-label={label} title={label} className={`inline-grid size-8 place-items-center rounded-md text-muted transition-colors hover:bg-sunken hover:text-ink disabled:opacity-40 ${className}`} {...rest}>
      <Icon name={icon} />
    </button>
  );
}

export function Field({ label, hint, error, ...rest }: { label: string; hint?: string; error?: string } & InputHTMLAttributes<HTMLInputElement>) {
  return (
    <label className="block">
      <span className="text-sm font-semibold">{label}</span>
      <input className="mt-1.5 block h-10 w-full rounded-md border border-line-strong bg-surface px-3 text-[15px] outline-offset-0 placeholder:text-faint" aria-invalid={Boolean(error)} {...rest} />
      {(error || hint) && <span className={`mt-1.5 block text-[13px] ${error ? "text-danger" : "text-muted"}`}>{error ?? hint}</span>}
    </label>
  );
}

const states = {
  running: ["Running", "bg-good", "text-good"],
  starting: ["Starting", "bg-warning breathing", "text-warning"],
  stopped: ["Stopped", "bg-faint", "text-muted"],
  restoring: ["Restoring", "bg-warning breathing", "text-warning"],
  failed: ["Not working", "bg-danger", "text-danger"],
} as const;

export function StateLabel({ state }: { state: Database["state"] }) {
  const [name, dot, text] = states[state];
  return (
    <span className={`inline-flex items-center gap-1.5 text-[13px] font-semibold ${text}`}>
      <span className={`size-2 rounded-full ${dot}`} />{name}
    </span>
  );
}

/** How much of a limit is used. The color changes when it becomes a problem, and so does the text. */
export function Meter({ label, used, limit, show }: { label: string; used: number; limit: number; show: (value: number) => string }) {
  const share = Math.min(used / limit, 1);
  const [color, note] = share >= 1 ? ["var(--danger)", "Full"] : share >= 0.8 ? ["var(--warning)", "Nearly full"] : ["var(--accent)", null];
  return (
    <div>
      <div className="flex items-baseline justify-between gap-3 text-[13px]">
        <span className="font-semibold">{label}</span>
        <span className="figures text-muted">{note && <b className="mr-1.5" style={{ color }}>{note}</b>}{show(used)} of {show(limit)}</span>
      </div>
      <div className="mt-2 h-1.5 overflow-hidden rounded-full" style={{ background: `color-mix(in oklab, ${color} 18%, var(--surface))` }} role="meter" aria-label={label} aria-valuenow={used} aria-valuemin={0} aria-valuemax={limit} aria-valuetext={`${show(used)} of ${show(limit)}`}>
        <div className="h-full rounded-full transition-[width] duration-500" style={{ width: used ? `max(${share * 100}%, 4px)` : 0, background: color }} />
      </div>
    </div>
  );
}

export function Problem({ children, onRetry }: { children: ReactNode; onRetry?: () => void }) {
  return (
    <div role="alert" className="flex items-start gap-3 rounded-md bg-danger-soft px-4 py-3 text-sm">
      <Icon name="warning" className="mt-0.5 shrink-0 text-danger" />
      <div className="min-w-0 flex-1 break-words">{children}</div>
      {onRetry && <button type="button" className="font-semibold underline underline-offset-2" onClick={onRetry}>Try again</button>}
    </div>
  );
}

/** A choice between a few things that are all visible. */
export function Segments<T extends string>({ label, options, value, onChange }: { label: string; options: readonly (readonly [T, string])[]; value: T; onChange: (value: T) => void }) {
  return (
    <div role="group" aria-label={label} className="inline-flex rounded-md bg-sunken p-0.5">
      {options.map(([option, name]) => (
        <button key={option} type="button" aria-pressed={option === value} onClick={() => onChange(option)} className={`min-h-7 rounded-[5px] px-2.5 py-1 text-[13px] leading-tight font-semibold transition-colors ${option === value ? "bg-surface text-ink shadow-[0_0_0_1px_var(--line)]" : "text-muted hover:text-ink"}`}>
          {name}
        </button>
      ))}
    </div>
  );
}

export function CopyButton({ text, label = "Copy", look }: { text: string; label?: string; look?: "icon" }) {
  const [result, setResult] = useState<"copied" | "failed">();
  const timer = useRef(0);
  useEffect(() => () => clearTimeout(timer.current), []);
  const copy = async () => {
    // Browsers can refuse this, for example in a page without HTTPS.
    const next = await navigator.clipboard.writeText(text).then(() => "copied" as const, () => "failed" as const);
    setResult(next);
    clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setResult(undefined), next === "copied" ? 1600 : 4000);
  };
  const icon = result === "copied" ? "check" : "copy";
  const shown = result === "copied" ? "Copied" : result === "failed" ? "Select and copy it yourself" : label;
  return look === "icon"
    ? <IconButton icon={icon} label={shown} onClick={copy} />
    : <Button look="quiet" size="small" icon={icon} onClick={copy}>{shown}</Button>;
}

export function Dialog({ title, isOpen, onClose, isWide, children }: { title: string; isOpen: boolean; onClose: () => void; isWide?: boolean; children: ReactNode }) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const dialog = ref.current;
    if (isOpen && dialog && !dialog.open) {
      dialog.showModal();
      // Opening gives the focus to the first button, which is the one that closes it.
      dialog.querySelector<HTMLElement>("form input, form textarea")?.focus();
    }
    if (!isOpen) dialog?.close();
  }, [isOpen]);
  return (
    <dialog ref={ref} onClose={onClose} aria-label={title} className={`m-auto ${isWide ? "w-[min(46rem,calc(100vw-2rem))]" : "w-[min(30rem,calc(100vw-2rem))]"} rounded-xl border border-line bg-surface p-0 shadow-float`} onClick={(event) => event.target === ref.current && onClose()}>
      {isOpen && (
        <div className="p-6">
          <div className="mb-5 flex items-center justify-between">
            <h2 className="title text-xl">{title}</h2>
            <IconButton icon="close" label="Close" onClick={onClose} className="-mr-2" />
          </div>
          {children}
        </div>
      )}
    </dialog>
  );
}

/** A list to choose from, with the look of a field. */
export function Select({ label, hint, className = "", children, ...rest }: { label: string; hint?: string } & SelectHTMLAttributes<HTMLSelectElement>) {
  return (
    <label className={`block min-w-0 ${className}`}>
      <span className="text-sm font-semibold">{label}</span>
      <span className="relative mt-1.5 block">
        <select className="block h-10 w-full appearance-none truncate rounded-md border border-line-strong bg-surface pr-9 pl-3 text-[15px] outline-offset-0" {...rest}>{children}</select>
        <Icon name="down" size={16} className="pointer-events-none absolute top-1/2 right-3 -translate-y-1/2 text-faint" />
      </span>
      {hint && <span className="mt-1.5 block text-[13px] text-muted">{hint}</span>}
    </label>
  );
}

/** A button with a list below it. Escape, a click elsewhere, and a choice close it. */
export function Menu({ label, button, children, align = "left", side = "below" }: { label: string; button: ReactNode; children: ReactNode; align?: "left" | "right"; side?: "below" | "above" }) {
  const ref = useRef<HTMLDetailsElement>(null);
  const list = useRef<HTMLDivElement>(null);
  // On a phone, a button can stand so that its list would begin or end beside the page.
  const keepOnPage = () => {
    const element = list.current;
    if (!element || !ref.current?.open) return;
    element.style.translate = "";
    const { left, right } = element.getBoundingClientRect();
    const most = document.documentElement.clientWidth - 8;
    const by = left < 8 ? 8 - left : right > most ? Math.max(most - right, 8 - left) : 0;
    if (by) element.style.translate = `${by}px`;
  };
  useEffect(() => {
    const close = (event: Event) => {
      if (event instanceof KeyboardEvent ? event.key === "Escape" : !ref.current?.contains(event.target as Node)) ref.current?.removeAttribute("open");
    };
    document.addEventListener("pointerdown", close);
    document.addEventListener("keydown", close);
    return () => (document.removeEventListener("pointerdown", close), document.removeEventListener("keydown", close));
  }, []);
  return (
    <details ref={ref} className="relative" onToggle={keepOnPage}>
      <summary aria-label={label} className="list-none rounded-md [&::-webkit-details-marker]:hidden">{button}</summary>
      <div ref={list} className={`arrive absolute z-30 max-w-[calc(100vw-16px)] min-w-56 rounded-lg border border-line bg-surface p-1 shadow-float ${align === "left" ? "left-0" : "right-0"} ${side === "below" ? "top-full mt-1.5" : "bottom-full mb-1.5"}`} onClick={() => ref.current?.removeAttribute("open")}>
        {children}
      </div>
    </details>
  );
}

export const menuItem = "flex h-9 w-full items-center gap-2.5 rounded-md px-2.5 text-left text-sm font-medium text-ink hover:bg-sunken";
