import { useMemo, useState, type ReactNode } from "react";
import { Icon } from "../ui/icons.tsx";

export type Column<T> = {
  name: string;
  /** What the rows are sorted by. Without it, they can't be. */
  by?: (row: T) => string | number;
  isNumber?: boolean;
  cell: (row: T) => ReactNode;
};

/** Rows that can be sorted by every column. The first click on a number shows the largest first. */
export function Table<T extends { id: string }>({ label, columns, rows, empty }: { label: string; columns: Column<T>[]; rows: T[]; empty: string }) {
  const [sorting, setSorting] = useState<{ name: string; isDown: boolean }>();
  const sorted = useMemo(() => {
    const by = columns.find(({ name }) => name === sorting?.name)?.by;
    if (!by || !sorting) return rows;
    const sign = sorting.isDown ? -1 : 1;
    return rows.toSorted((a, b) => {
      const [one, other] = [by(a), by(b)];
      return sign * (typeof one === "string" ? one.localeCompare(String(other)) : one - Number(other));
    });
  }, [columns, rows, sorting]);
  if (!rows.length) return <p className="rounded-xl border border-line bg-surface px-5 py-8 text-center text-sm text-muted">{empty}</p>;
  return (
    <div className="scroll-x rounded-xl border border-line bg-surface" tabIndex={0} role="region" aria-label={label}>
      <table className="w-full text-left text-sm">
        <thead>
          <tr className="border-b border-line text-[13px] text-muted">
            {columns.map(({ name, by, isNumber }) => {
              const isSorted = sorting?.name === name;
              return (
                <th key={name} scope="col" aria-sort={isSorted ? (sorting.isDown ? "descending" : "ascending") : undefined} className={`px-4 py-2.5 font-semibold whitespace-nowrap ${isNumber ? "text-right" : ""}`}>
                  {by ? (
                    <button type="button" className={`inline-flex items-center gap-1 hover:text-ink ${isSorted ? "text-ink" : ""}`} onClick={() => setSorting({ name, isDown: isSorted ? !sorting.isDown : Boolean(isNumber) })}>
                      {name}
                      {isSorted && <Icon name="down" size={14} className={sorting.isDown ? "" : "rotate-180"} />}
                    </button>
                  ) : name}
                </th>
              );
            })}
          </tr>
        </thead>
        <tbody className="divide-y divide-line">
          {sorted.map((row) => (
            <tr key={row.id} className="hover:bg-ground/60">
              {columns.map(({ name, isNumber, cell }) => <td key={name} className={`px-4 py-2.5 align-top ${isNumber ? "figures text-right whitespace-nowrap" : ""}`}>{cell(row)}</td>)}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export function Search({ label, value, onChange }: { label: string; value: string; onChange: (value: string) => void }) {
  return (
    <label className="relative block w-full sm:w-72">
      <span className="sr-only">{label}</span>
      <Icon name="search" size={16} className="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-faint" />
      <input type="search" value={value} onChange={(event) => onChange(event.target.value)} placeholder={label} className="h-9 w-full rounded-md border border-line-strong bg-surface pr-3 pl-9 text-sm placeholder:text-faint" />
    </label>
  );
}

export const PlanLabel = ({ plan }: { plan: "free" | "pro" }) => (
  <span className={`rounded-full px-2 py-0.5 text-[11px] font-semibold tracking-wide uppercase ${plan === "pro" ? "bg-accent text-ground" : "bg-sunken text-muted"}`}>{plan}</span>
);

/** Whether any of these texts has what somebody is looking for. */
export const has = (wanted: string, ...texts: (string | null)[]) => texts.some((text) => text?.toLowerCase().includes(wanted.trim().toLowerCase()));
