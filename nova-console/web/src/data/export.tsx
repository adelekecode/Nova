import { useState } from "react";
import { plural } from "../lib/format.ts";
import { Icon } from "../ui/icons.tsx";
import { Menu, menuItem } from "../ui/basics.tsx";
import { fileNameOf, type Column, type Row, type Sheet } from "./sheet.ts";
import { commands, delimited, markdown, objects } from "./texts.ts";
import { workbook } from "./xlsx.ts";

type Format = {
  name: string;
  note: string;
  ending: string;
  type: string;
  write: (columns: Column[], rows: Row[]) => string | Promise<Blob>;
  needsPoints?: boolean;
};
const FORMATS: Format[] = [
  {
    name: "CSV",
    note: "Spreadsheets and most programs",
    ending: "csv",
    type: "text/csv",
    write: (columns, rows) => delimited(columns, rows, ","),
  },
  {
    name: "Excel",
    note: "With real dates and numbers",
    ending: "xlsx",
    type: "",
    write: workbook,
  },
  {
    name: "JSON",
    note: "One list of objects",
    ending: "json",
    type: "application/json",
    write: (columns, rows) => JSON.stringify(objects(columns, rows), null, 2),
  },
  {
    name: "JSON Lines",
    note: "One object on each line",
    ending: "jsonl",
    type: "application/x-ndjson",
    write: (columns, rows) =>
      objects(columns, rows)
        .map((row) => JSON.stringify(row))
        .join("\n"),
  },
  {
    name: "Markdown",
    note: "A table for documents",
    ending: "md",
    type: "text/markdown",
    write: markdown,
  },
  {
    name: "Nova commands",
    note: "To store the points elsewhere",
    ending: "nova",
    type: "text/plain",
    write: (_, rows) => commands(rows),
    needsPoints: true,
  },
];

function download(name: string, content: Blob) {
  const url = URL.createObjectURL(content);
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  // The browser still reads it when this returns.
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

type Props = {
  name: string;
  sheet: Sheet;
  /** What to export, if it isn't everything. */ rows?: Row[];
  side?: "above" | "below";
  align?: "left" | "right";
};

/** Everything that is shown, in the same order, as a file or for pasting. */
export function ExportMenu({
  name,
  sheet,
  rows = sheet.rows,
  side,
  align = "right",
}: Props) {
  const [note, setNote] = useState<string>();
  const say = (text: string) => {
    setNote(text);
    setTimeout(() => setNote(undefined), 2500);
  };
  const save = async (format: Format) => {
    try {
      const written = format.write(sheet.columns, rows);
      const content =
        typeof written === "string"
          ? new Blob([written], { type: format.type })
          : await written;
      download(
        `${fileNameOf(name)}.${format.ending}`,
        content,
      );
    } catch {
      say("That didn't work");
    }
  };
  const copy = () =>
    navigator.clipboard.writeText(delimited(sheet.columns, rows, "\t", true)).then(
      () => say("Copied"),
      () => say("The browser refused"),
    );
  if (!rows.length) return null;
  return (
    <Menu
      label="Export"
      align={align}
      side={side}
      button={
        <span className="inline-flex h-8 items-center gap-1.5 rounded-md border border-line-strong bg-surface px-2.5 text-[13px] font-semibold select-none hover:bg-sunken">
          <Icon name="down" size={16} />
          <span role="status">{note ?? "Export"}</span>
        </span>
      }
    >
      <p className="px-2.5 pt-1.5 pb-1 text-[13px] text-muted">
        {rows.length < sheet.rows.length
          ? `The ${plural(rows.length, "row")} that you filtered`
          : rows.length === 1 ? "The only row" : `All ${plural(rows.length, "row")}`}
      </p>
      {FORMATS.filter((format) => !format.needsPoints || sheet.isStored).map(
        (format) => (
          <button
            key={format.name}
            type="button"
            className={`${menuItem} justify-between gap-6 whitespace-nowrap`}
            onClick={() => save(format)}
          >
            {format.name}
            <span className="text-[13px] font-normal text-muted">
              {format.note}
            </span>
          </button>
        ),
      )}
      <div className="my-1 border-t border-line" />
      <button
        type="button"
        className={`${menuItem} justify-between gap-6 whitespace-nowrap`}
        onClick={copy}
      >
        Copy
        <span className="text-[13px] font-normal text-muted">
          To paste into a spreadsheet
        </span>
      </button>
    </Menu>
  );
}
