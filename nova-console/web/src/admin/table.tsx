import { useMemo, useState, type ReactNode } from "react";
import { count } from "../lib/format.ts";
import { Icon } from "../ui/icons.tsx";
import { Empty } from "./parts.tsx";

export type Column<T> = {
  name: string;
  /** What the rows are sorted by. Without it, they can't be. */
  by?: (row: T) => string | number;
  isNumber?: boolean;
  cell: (row: T) => ReactNode;
};

/** Rows that can be sorted by every column. The first click on a number shows the largest first. A `note` is below its row. */
export function Table<T extends { id: string }>({ label, columns, rows, note, empty }: { label: string; columns: Column<T>[]; rows: T[]; note?: (row: T) => ReactNode; empty: string }) {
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
  if (!rows.length) return <Empty icon="search">{empty}</Empty>;
  return (
    <div className="scroll-x outline-offset-[-3px]" tabIndex={0} role="region" aria-label={label}>
      <table className="w-full text-left text-sm">
        <thead>
          <tr className="text-xs text-faint">
            {columns.map(({ name, by, isNumber }) => {
              const isSorted = sorting?.name === name;
              return (
                <th key={name} scope="col" aria-sort={isSorted ? (sorting.isDown ? "descending" : "ascending") : undefined} className={`px-5 py-3 font-bold whitespace-nowrap ${isNumber ? "text-right" : ""}`}>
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
        {sorted.map((row) => {
          const text = note?.(row);
          return (
            <tbody key={row.id} className="border-t border-line transition-colors hover:bg-ground/60">
              <tr>{columns.map(({ name, isNumber, cell }) => <td key={name} className={`px-5 py-4 align-middle ${isNumber ? "figures text-right whitespace-nowrap" : ""}`}>{cell(row)}</td>)}</tr>
              {/* It stays where it is while the row is moved to the side. */}
              {text && <tr><td colSpan={columns.length} className="px-5 pb-4"><div className="sticky left-5 w-fit max-w-[min(64rem,calc(100vw-5.5rem))] space-y-1.5 rounded-xl bg-sunken/60 px-4 py-3 text-[13px]">{text}</div></td></tr>}
            </tbody>
          );
        })}
      </table>
    </div>
  );
}

/** How many of all the rows a table shows. */
export const Shown = ({ shown, loaded, total }: { shown: number; loaded: number; total: number }) => (
  <span role="status">{shown === total ? `${count(total)} in all` : `Showing ${count(shown)} of ${count(total)}`}{loaded < total && `. Only the newest ${count(loaded)} are here`}</span>
);

export const PlanLabel = ({ plan }: { plan: "free" | "pro" }) => (
  <span className={`rounded-full px-2 py-0.5 text-[11px] font-semibold tracking-wide uppercase ${plan === "pro" ? "bg-accent text-ground" : "bg-sunken text-muted"}`}>{plan}</span>
);

/** Whether any of these texts has what somebody is looking for. */
export const has = (wanted: string, ...texts: (string | null)[]) => texts.some((text) => text?.toLowerCase().includes(wanted.trim().toLowerCase()));
