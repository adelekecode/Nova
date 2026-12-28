import { Fragment, type ReactNode } from "react";
import { Link } from "react-router";
import type { Limits } from "../lib/api.ts";
import { bytes, count } from "../lib/format.ts";
import { useSession } from "../lib/session.tsx";
import { CodeBlock, fill, isTab, Tabs } from "./code.tsx";
import { FIGURES } from "./figures.tsx";
import { textOf, type Block, type Inline } from "./markdown.ts";

const FORMATS: Partial<Record<keyof Limits, (value: number) => string>> = {
  memory_bytes: bytes, disk_bytes: bytes, request_bytes: bytes, answer_bytes: bytes,
  retention_ms: (value) => `${count(value / 86_400_000)} days`,
  query_ms: (value) => `${count(value / 1000)} seconds`,
};

/** A limit as the server has it. Without a connection, there is a dash and not a number that could be wrong. */
function LimitValue({ name }: { name: string }) {
  const limits = useSession().data?.limits;
  const value = limits?.[name as keyof Limits];
  return <span className="figures whitespace-nowrap">{value === undefined ? <span title="The console can't be reached, so its limits aren't known">—</span> : (FORMATS[name as keyof Limits] ?? count)(value)}</span>;
}

export const Text = ({ parts }: { parts: Inline[] }): ReactNode => parts.map((part, index) => {
  if (typeof part === "string") return <Fragment key={index}>{part}</Fragment>;
  switch (part.type) {
    case "code": {
      const text = fill(part.text);
      // Code breaks at its spaces, and only if it is long. `--listen` would otherwise break after its hyphens.
      const isWhole = text.length <= (text.includes(" ") ? 24 : 32);
      return <code key={index} className={`rounded-[4px] bg-sunken px-[0.35em] py-[0.12em] font-mono text-[0.86em] ${isWhole ? "whitespace-nowrap" : "[overflow-wrap:anywhere]"}`}>{text}</code>;
    }
    case "strong": return <strong key={index} className="font-semibold text-ink"><Text parts={part.children} /></strong>;
    case "em": return <em key={index}><Text parts={part.children} /></em>;
    case "sup": return <sup key={index}><Text parts={part.children} /></sup>;
    case "limit": return <LimitValue key={index} name={part.name} />;
    case "link": {
      const look = "text-accent underline decoration-1 underline-offset-[0.2em] hover:decoration-2 [&_code]:bg-transparent [&_code]:p-0";
      return part.href.startsWith("/")
        ? <Link key={index} to={part.href} className={look}><Text parts={part.children} /></Link>
        : <a key={index} href={part.href} className={look}><Text parts={part.children} /></a>;
    }
  }
});

const HEADINGS = {
  2: "title mt-16 mb-4 text-[1.625rem]",
  3: "title mt-11 mb-3 text-[1.25rem]",
  4: "title mt-8 mb-2 text-[1.0625rem]",
} as const;

function Heading({ block }: { block: Extract<Block, { type: "heading" }> }) {
  const level = Math.min(Math.max(block.level, 2), 4) as 2 | 3 | 4;
  const Tag = `h${level}` as const;
  return (
    <Tag id={block.id} className={`group scroll-mt-20 ${HEADINGS[level]}`}>
      <Text parts={block.children} />
      <a href={`#${block.id}`} aria-label={`Link to “${textOf(block.children)}”`} className="ml-2 font-normal text-faint opacity-0 transition-opacity group-hover:opacity-100 hover:text-accent focus-visible:opacity-100 pointer-coarse:opacity-60">#</a>
    </Tag>
  );
}

/**
 * On a narrow screen, every row is a paragraph of its own, with the names of the columns where they help. Tables
 * with many columns are always like this, unless they only have short values, because their text would otherwise be
 * squeezed into thin strips.
 */
function Table({ block }: { block: Extract<Block, { type: "table" }> }) {
  const names = block.head.map(textOf);
  const longest = names.map((name, column) => Math.max(name.length, ...block.rows.map((row) => textOf(row[column] ?? []).length)));
  const isList = names.length > 3 && longest.reduce((sum, length) => sum + length) > 60, hasHead = names.some(Boolean);
  const onlyWide = isList ? "hidden" : "hidden sm:table-header-group";
  const row = isList ? "grid" : "grid sm:table-row";
  const cell = isList ? "block" : "block sm:table-cell sm:py-3 sm:pr-6 sm:align-top sm:last:pr-0";
  return (
    <div className="my-7">
      <table className={`w-full border-y border-line text-left text-[0.9375rem] leading-relaxed ${isList ? "block" : "block sm:table"}`}>
        {hasHead && <thead className={onlyWide}><tr className="border-b border-line-strong">{block.head.map((part, index) => <th key={index} scope="col" className="py-2.5 pr-6 font-semibold last:pr-0"><Text parts={part} /></th>)}</tr></thead>}
        <tbody className={isList ? "block" : "block sm:table-row-group"}>
          {block.rows.map((parts, index) => (
            <tr key={index} className={`${row} gap-y-1 border-t border-line py-4 first:border-0 sm:py-3`}>
              {parts.map((part, column) => textOf(part) || part.length ? (
                <td key={column} className={`${cell} ${column === 0 ? `font-medium text-ink ${hasHead && !isList ? "sm:min-w-36" : "sm:w-44"}` : ""}`}>
                  {column > 0 && names.length > 2 && names[column] && <span className={`mr-2 text-faint ${isList ? "" : "sm:hidden"}`}>{names[column]}</span>}
                  <Text parts={part} />
                </td>
              ) : <td key={column} className={isList ? "hidden" : "hidden sm:table-cell"} />)}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

const ASIDES = { note: ["Good to know", "text-accent"], important: ["Important", "text-accent"], careful: ["Careful", "text-warning"] } as const;

function Aside({ block }: { block: Extract<Block, { type: "aside" }> }) {
  const [name, color] = ASIDES[block.kind];
  return (
    <aside className="my-8 grid gap-x-6 gap-y-1 border-y border-line py-5 sm:grid-cols-[7.5rem_minmax(0,1fr)]">
      <div className={`font-semibold ${color}`}>{name}</div>
      <div className="[&>*:first-child]:mt-0 [&>*:last-child]:mb-0"><Blocks blocks={block.children} /></div>
    </aside>
  );
}

export function Blocks({ blocks }: { blocks: Block[] }): ReactNode {
  return blocks.map((block, index) => {
    switch (block.type) {
      case "heading": return <Heading key={index} block={block} />;
      case "paragraph": return <p key={index} className="my-4"><Text parts={block.children} /></p>;
      case "list": {
        const items = block.items.map((item, index) => (
          <li key={index} className="pl-1 [&>p:first-child]:mt-0 [&>p:last-child]:mb-0"><Blocks blocks={item} /></li>
        ));
        const look = "my-4 space-y-2 pl-5 marker:text-faint";
        return block.isOrdered ? <ol key={index} className={`${look} figures list-decimal`}>{items}</ol> : <ul key={index} className={`${look} list-disc`}>{items}</ul>;
      }
      case "table": return <Table key={index} block={block} />;
      case "aside": return <Aside key={index} block={block} />;
      case "figure": { const Figure = FIGURES[block.name]; return Figure && <Figure key={index} />; }
      case "code": {
        if (!isTab(block)) return <CodeBlock key={index} block={block} />;
        // The first one shows the others that follow it.
        if (blocks[index - 1] && isTab(blocks[index - 1]!)) return null;
        const rest = blocks.slice(index), end = rest.findIndex((block) => !isTab(block));
        return <Tabs key={index} blocks={(end < 0 ? rest : rest.slice(0, end)).filter(isTab)} />;
      }
      default: return null;
    }
  });
}
