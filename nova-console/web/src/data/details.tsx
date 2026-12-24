import { Command } from "../ui/code.tsx";
import { CopyButton, IconButton, LinkButton } from "../ui/basics.tsx";
import { ago } from "../lib/format.ts";
import { cellText, type Column, type Row } from "./sheet.ts";

/** Everything about one row, with nothing cut off. */
export function Details({
  row,
  columns,
  isStored,
  onClose,
}: {
  row: Row;
  columns: Column[];
  isStored?: boolean;
  onClose: () => void;
}) {
  const { point } = row;
  const command =
    isStored && point && point.value !== null
      ? `WRITE ${point.key} ${point.time} ${point.value}`
      : undefined;
  const time =
    point?.time ??
    (columns[0]?.kind === "time" ? Number(row.cells[0]) : undefined);
  return (
    <section
      aria-label="The chosen row"
      className="max-h-64 shrink-0 overflow-y-auto border-t border-line-strong bg-surface px-4 py-3"
    >
      <div className="flex items-start gap-4">
        <dl className="flex min-w-0 flex-1 flex-wrap gap-x-8 gap-y-2.5">
          {columns.map((column, index) => (
            <div key={index} className="max-w-full min-w-0">
              <dt className="text-[12px] break-words text-muted">
                {column.name}
              </dt>
              <dd className="font-mono text-[13px] break-words">
                {cellText(row.cells[index], column) || "–"}
              </dd>
            </div>
          ))}
          {time !== undefined && Number.isFinite(time) && (
            <>
              <div>
                <dt className="text-[12px] text-muted">milliseconds</dt>
                <dd className="figures font-mono text-[13px]">{time}</dd>
              </div>
              <div>
                <dt className="text-[12px] text-muted">age</dt>
                <dd className="text-[13px]">
                  {time > Date.now() + 1000 ? "in the future" : ago(time)}
                </dd>
              </div>
            </>
          )}
        </dl>
        <IconButton
          icon="close"
          label="Close"
          onClick={onClose}
          className="-mt-1 -mr-2 shrink-0"
        />
      </div>
      {point && (
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <code className="scroll-x max-w-full min-w-0 rounded-md bg-sunken px-3 py-1.5 font-mono text-[13px] whitespace-nowrap">
            <Command>{command ?? point.key}</Command>
          </code>
          <CopyButton
            text={command ?? point.key}
            label={command ? "Copy the command" : "Copy the series"}
          />
          <LinkButton
            look="quiet"
            size="small"
            to={`../explore?metric=${encodeURIComponent(point.metric)}`}
            relative="path"
          >
            See it in Explore
          </LinkButton>
        </div>
      )}
    </section>
  );
}
