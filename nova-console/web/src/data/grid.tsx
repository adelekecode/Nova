import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
} from "react";
import { count } from "../lib/format.ts";
import { Icon } from "../ui/icons.tsx";
import {
  cellText,
  type Cell,
  type Column,
  type Row,
  type Sorting,
} from "./sheet.ts";

const HEIGHT = 30;
/** Rows above and below what is visible, so that scrolling doesn't show empty space. */
const SPARE = 12;

/** Wide enough for what is in the first rows. */
function widthOf(column: Column, index: number, rows: Row[]): number {
  if (column.kind === "time") return 208;
  let longest = column.name.length + 3;
  for (const row of rows.slice(0, 200))
    longest = Math.max(longest, cellText(row.cells[index], column).length);
  return Math.min(Math.max(longest * 7.9 + 26, 84), 440);
}

const keys = new WeakMap<Row, number>();
let nextKey = 1;
/** A row keeps its place in the page while others come above it. */
function keyOf(row: Row): number {
  let key = keys.get(row);
  if (!key) keys.set(row, (key = nextKey++));
  return key;
}

type Props = {
  columns: Column[];
  rows: Row[];
  label: string;
  sorting?: Sorting;
  onSort?: (sorting: Sorting | undefined) => void;
  selected?: Row;
  onSelect: (row: Row | undefined) => void;
  /** Rows that came a moment ago. */
  isNew?: (row: Row) => boolean;
  /** How many rows were ever added at the top. With it, what somebody reads stays where it is. */
  added?: number;
  /** Called when the last rows come into view. */
  onEnd?: () => void;
  className?: string;
};

/** A table of any length. Only the rows that can be seen exist in the page. */
export function Grid({
  columns,
  rows,
  label,
  sorting,
  onSort,
  selected,
  onSelect,
  isNew,
  added = 0,
  onEnd,
  className = "",
}: Props) {
  const box = useRef<HTMLDivElement>(null);
  const [view, setView] = useState({ top: 0, height: 600 });
  const [active, setActive] = useState(0);
  const [widths, setWidths] = useState<Record<string, number>>({});
  const names = columns.map((column) => column.name).join("\n");
  // Columns keep their width while rows come and go.
  const usual = useMemo(
    () => columns.map((column, index) => widthOf(column, index, rows)),
    [names, rows.length > 0],
  );
  const width = columns.map(
    (column, index) => widths[column.name] ?? usual[index]!,
  );
  const numbers = Math.max(String(rows.length).length * 8 + 24, 48);
  const template = `${numbers}px ${width.map((one) => `${one}px`).join(" ")} minmax(0, 1fr)`;
  const whole = numbers + width.reduce((sum, one) => sum + one, 0);

  useEffect(() => {
    const element = box.current!;
    const observer = new ResizeObserver(() =>
      setView((view) => ({ ...view, height: element.clientHeight })),
    );
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const before = useRef(added);
  useLayoutEffect(() => {
    const element = box.current!,
      more = added - before.current;
    before.current = added;
    if (more > 0 && element.scrollTop > HEIGHT)
      element.scrollTop += more * HEIGHT;
  }, [added]);

  const first = Math.max(Math.floor(view.top / HEIGHT) - SPARE, 0);
  const last = Math.min(
    Math.ceil((view.top + view.height) / HEIGHT) + SPARE,
    rows.length,
  );
  useEffect(() => {
    if (rows.length && last >= rows.length) onEnd?.();
  }, [last, rows.length, onEnd]);

  const at = selected ? rows.indexOf(selected) : -1;
  const go = (index: number) => {
    const row = rows[Math.min(Math.max(index, 0), rows.length - 1)],
      element = box.current!;
    if (!row) return;
    onSelect(row);
    const top = rows.indexOf(row) * HEIGHT;
    if (top < element.scrollTop) element.scrollTop = top;
    else if (top + 2 * HEIGHT > element.scrollTop + element.clientHeight)
      element.scrollTop = top + 2 * HEIGHT - element.clientHeight;
  };
  const press = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.target !== event.currentTarget) return;
    const page = Math.max(Math.floor(view.height / HEIGHT) - 2, 1);
    const next = {
      ArrowDown: at + 1,
      ArrowUp: at < 0 ? 0 : at - 1,
      PageDown: at + page,
      PageUp: at - page,
      Home: 0,
      End: rows.length - 1,
    }[event.key];
    if (next !== undefined) (event.preventDefault(), go(next));
    else if (event.key === "ArrowRight" || event.key === "ArrowLeft")
      (event.preventDefault(),
        setActive(
          Math.min(
            Math.max(active + (event.key === "ArrowRight" ? 1 : -1), 0),
            columns.length - 1,
          ),
        ));
    else if (event.key === "Escape" && selected) onSelect(undefined);
    else if (
      event.key.toLowerCase() === "c" &&
      (event.metaKey || event.ctrlKey) &&
      selected &&
      !String(getSelection())
    )
      (event.preventDefault(),
        void navigator.clipboard
          .writeText(cellText(selected.cells[active], columns[active]!))
          .catch(() => {}));
  };
  const turn = (column: number) =>
    onSort?.(
      sorting?.column !== column
        ? { column, isDown: columns[column]!.kind !== "text" }
        : sorting.isDown === (columns[column]!.kind !== "text")
          ? { column, isDown: !sorting.isDown }
          : undefined,
    );
  const pull = (event: PointerEvent<HTMLSpanElement>, index: number) => {
    event.preventDefault();
    const handle = event.currentTarget,
      start = event.clientX - width[index]!;
    handle.setPointerCapture(event.pointerId);
    const move = (event: globalThis.PointerEvent) =>
      setWidths((widths) => ({
        ...widths,
        [columns[index]!.name]: Math.max(event.clientX - start, 56),
      }));
    const end = () => (
      handle.removeEventListener("pointermove", move),
      handle.removeEventListener("lostpointercapture", end)
    );
    handle.addEventListener("pointermove", move);
    handle.addEventListener("lostpointercapture", end);
  };

  const align = (column: Column) =>
    column.kind === "number" ? "text-right" : "text-left";
  return (
    <div
      ref={box}
      tabIndex={0}
      role="grid"
      aria-label={label}
      aria-rowcount={rows.length + 1}
      aria-colcount={columns.length + 1}
      aria-activedescendant={at >= first && at < last ? `row-${at}` : undefined}
      onKeyDown={press}
      onScroll={(event) => {
        const top = event.currentTarget.scrollTop;
        setView((view) => ({ ...view, top }));
      }}
      className={`relative isolate overflow-auto bg-surface [overflow-anchor:none] focus-visible:-outline-offset-2 ${className}`}
    >
      <div
        className="relative"
        style={{ minWidth: whole, height: HEIGHT * (rows.length + 1) }}
      >
        <div
          role="row"
          aria-rowindex={1}
          className="sticky top-0 z-10 grid border-b border-line-strong bg-sunken text-[13px]"
          style={{ gridTemplateColumns: template, height: HEIGHT }}
        >
          <span
            role="columnheader"
            className="border-r border-line"
          >
            <span className="sr-only">Row</span>
          </span>
          {columns.map((column, index) => (
            <span
              key={index}
              role="columnheader"
              aria-sort={
                sorting?.column === index
                  ? sorting.isDown
                    ? "descending"
                    : "ascending"
                  : undefined
              }
              className="relative border-r border-line"
            >
              <button
                type="button"
                title={column.title ?? column.name}
                disabled={!onSort}
                onClick={() => turn(index)}
                className={`flex h-full w-full items-center gap-1 px-3 font-semibold hover:text-accent focus-visible:-outline-offset-2 disabled:hover:text-ink ${column.kind === "number" ? "flex-row-reverse" : ""}`}
              >
                <span className="truncate">{column.name}</span>
                {sorting?.column === index && (
                  <Icon
                    name="down"
                    size={14}
                    className={`shrink-0 text-accent ${sorting.isDown ? "" : "rotate-180"}`}
                  />
                )}
              </button>
              <span
                aria-hidden
                onPointerDown={(event) => pull(event, index)}
                className="absolute inset-y-0 -right-1 z-10 w-2 cursor-col-resize touch-none hover:bg-accent/40"
              />
            </span>
          ))}
          <span aria-hidden />
        </div>
        {rows.slice(first, last).map((row, offset) => {
          const index = first + offset,
            isSelected = row === selected;
          return (
            <div
              key={keyOf(row)}
              id={`row-${index}`}
              role="row"
              aria-rowindex={index + 2}
              aria-selected={isSelected}
              className={`absolute inset-x-0 grid cursor-default border-b border-line font-mono text-[13px] transition-colors duration-700 ${isSelected ? "bg-accent-soft duration-0" : isNew?.(row) ? "bg-accent-soft/70 duration-0" : "hover:bg-sunken/60"}`}
              style={{
                gridTemplateColumns: template,
                height: HEIGHT,
                top: HEIGHT * (index + 1),
                minWidth: whole,
              }}
            >
              <span
                role="rowheader"
                className="figures truncate border-r border-line px-2 text-right text-[12px] leading-[30px] text-faint select-none"
                onClick={() => onSelect(isSelected ? undefined : row)}
              >
                {count(index + 1)}
              </span>
              {columns.map((column, cell) => (
                <span
                  key={cell}
                  role="gridcell"
                  onClick={() => (setActive(cell), onSelect(row))}
                  className={`truncate border-r border-line px-3 leading-[30px] ${align(column)} ${column.kind === "number" ? "figures text-[var(--code-number)]" : column.kind === "time" ? "figures text-muted" : ""} ${isSelected && cell === active ? "shadow-[inset_0_0_0_2px_var(--accent)]" : ""}`}
                >
                  <Shown cell={row.cells[cell]} column={column} />
                </span>
              ))}
              <span aria-hidden />
            </div>
          );
        })}
      </div>
    </div>
  );
}

const Shown = ({ cell, column }: { cell: Cell | undefined; column: Column }) =>
  cell === null || cell === undefined ? (
    <span className="text-faint">–</span>
  ) : (
    <>{cellText(cell, column)}</>
  );
