import type { Cell, Column, Row } from "./sheet.ts";

// What is shown, written as text for files and for pasting.

/** Programs read times in this form everywhere, and it says its time zone. */
const exact = (cell: Cell | undefined, column: Column): Cell => {
  if (cell === null || cell === undefined) return null;
  if (column.kind !== "time") return cell;
  const at = new Date(Number(cell));
  return Number.isNaN(at.getTime()) ? cell : at.toISOString();
};
/** The whole name of a series, also where the page shows only what is different. */
const headings = (columns: Column[]) =>
  columns.map(
    (column) => (column.kind === "number" && column.title) || column.name,
  );

export function delimited(
  columns: Column[],
  rows: Row[],
  mark: string,
  isPasted = false,
): string {
  const quoted = (cell: Cell) => {
    // Spreadsheets run a pasted text that starts like a formula, unless a ' comes first, which they don't show.
    const start =
      isPasted && typeof cell === "string" && /^[=+\-@]/.test(cell) ? "'" : "";
    const text = cell === null ? "" : start + String(cell);
    return text.includes(mark) || /["\r\n]|^\s|\s$/.test(text)
      ? `"${text.replaceAll('"', '""')}"`
      : text;
  };
  return [
    headings(columns),
    ...rows.map((row) =>
      columns.map((column, index) => exact(row.cells[index], column)),
    ),
  ]
    .map((cells) => cells.map(quoted).join(mark))
    .join("\n");
}

export const objects = (columns: Column[], rows: Row[]) => {
  const names = headings(columns);
  return rows.map((row) =>
    Object.fromEntries(
      columns.map((column, index) => [
        names[index]!,
        exact(row.cells[index], column),
      ]),
    ),
  );
};

export const markdown = (columns: Column[], rows: Row[]) => {
  const line = (cells: Cell[]) =>
    `| ${cells
      .map((cell) =>
        cell === null
          ? ""
          : String(cell)
              .replace(/[\\|<[`]/g, "\\$&")
              .replace(/\s*[\r\n]\s*/g, " "),
      )
      .join(" | ")} |`;
  return [
    line(headings(columns)),
    line(columns.map((column) => (column.kind === "number" ? "---:" : "---"))),
    ...rows.map((row) =>
      line(columns.map((column, index) => exact(row.cells[index], column))),
    ),
  ].join("\n");
};

/** Commands that store the same points again, in this database or another. */
export const commands = (rows: Row[]) =>
  rows
    .flatMap(({ point }) =>
      point && point.value !== null
        ? [`WRITE ${point.key} ${point.time} ${point.value}`]
        : [],
    )
    .join("\n");
