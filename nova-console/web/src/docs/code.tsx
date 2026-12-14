import type { ReactNode } from "react";
import { API_URL } from "../lib/api.ts";
import { newKeys } from "../lib/session.tsx";
import { CopyButton } from "../ui/basics.tsx";
import { Command, Program, requestSnippets, Snippets } from "../ui/code.tsx";
import type { Block } from "./markdown.ts";

type Code = Extract<Block, { type: "code" }>;

/** Examples have the key of a database that was just created, so that they work as they are. */
const keyOf = () => [...newKeys.values()].at(-1) ?? "nova_your_key";
export const fill = (text: string) => text.replaceAll("{{url}}", API_URL).replaceAll("{{key}}", keyOf());

const detail = (code: Code, name: string) => new RegExp(`${name}="([^"]*)"`).exec(code.details)?.[1];
export const isTab = (block: Block): block is Code => block.type === "code" && detail(block, "tab") !== undefined;

const PROMPT = /^(\$ |nova> |127\.0\.0\.1:7422> )(.*)$/;
const COMMAND = /^(QUERY|RANGE|WRITE|BATCH|LIST|TOP|MEMORY|RETENTION|EXPLAIN|INFO|AUTH|CHART|LIVE|LATENCY|IMPORT|EXPORT|PING)\b/;

/** What people type in a terminal, and what is answered. Only the first has colors. */
const Session = ({ children }: { children: string }) => children.split("\n").map((line, index) => {
  const prompt = PROMPT.exec(line);
  const shown: ReactNode = prompt ? <><span className="text-faint select-none">{prompt[1]}</span><Command>{prompt[2]!}</Command></>
    : COMMAND.test(line) ? <Command>{line}</Command> : <span className="text-muted">{line}</span>;
  return <span key={index}>{shown}{"\n"}</span>;
});

export function CodeBlock({ block }: { block: Code }) {
  const text = fill(block.text), name = detail(block, "name");
  if (block.language === "request") return <Snippets className="my-6" snippets={requestSnippets(block.details, text, API_URL, keyOf())} />;
  const copy = <CopyButton look="icon" label="Copy" text={text.replaceAll(/^(nova> |\$ )/gm, "")} />;
  return (
    <div className="group/code relative my-6 overflow-hidden rounded-lg border border-line bg-sunken">
      {name && <div className="flex h-10 items-center justify-between border-b border-line pr-1.5 pl-4 text-[13px] font-semibold text-muted"><span>{name}</span>{copy}</div>}
      <pre className="scroll-x p-4 font-mono text-[13px] leading-[1.65]" tabIndex={0}>
        <code>{block.language === "nova" ? <Command>{text}</Command> : block.language === "text" ? <Session>{text}</Session> : <Program>{text}</Program>}</code>
      </pre>
      {!name && <div className="absolute top-1.5 right-1.5 rounded-md bg-sunken pointer-fine:opacity-0 pointer-fine:group-focus-within/code:opacity-100 pointer-fine:group-hover/code:opacity-100">{copy}</div>}
    </div>
  );
}

/** The same program in several languages, with the name of its file in the first line. */
export const Tabs = ({ blocks }: { blocks: Code[] }) => (
  <Snippets className="my-6" snippets={blocks.map((block) => {
    const file = detail(block, "name");
    return { name: detail(block, "tab")!, code: (file ? `${block.language === "javascript" ? "//" : "#"} ${file}\n` : "") + fill(block.text) };
  })} />
);
