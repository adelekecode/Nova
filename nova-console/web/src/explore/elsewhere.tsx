import { useState, type ReactNode } from "react";
import { API_URL, type Answer, type Question, type Series } from "../lib/api.ts";
import { newKeys } from "../lib/session.tsx";
import { Button, LinkButton } from "../ui/basics.tsx";
import { requestSnippets, Snippets } from "../ui/code.tsx";
import { CommandLine, csvOf, inOrder } from "./result.tsx";

/** A question with each part on a line of its own, as somebody would write it. */
const bodyOf = (question: Question) =>
  `{\n${Object.entries(question).map(([name, value]) => `  "${name}": ${JSON.stringify(value).replaceAll('":', '": ').replaceAll(',"', ', "').replaceAll("},{", "}, {")}`).join(",\n")}\n}`;

function download(name: string, text: string) {
  const url = URL.createObjectURL(new Blob([text], { type: "text/csv" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  // The browser still reads it when this returns.
  setTimeout(() => URL.revokeObjectURL(url), 10_000);
}

type Props = { database: string; answer: Answer; question: Question; series: Series[]; children?: ReactNode };

/** The same question as a command, as code, and as a file. */
export function Elsewhere({ database, answer, question, series, children }: Props) {
  const [isOpen, setOpen] = useState(false);
  return (
    <div className="border-t border-line p-4 sm:p-5">
      <CommandLine answer={answer} actions={<LinkButton look="bare" size="small" to={`../query?command=${encodeURIComponent(answer.command)}`} relative="path">Open in Query</LinkButton>} />
      <div className="mt-2 -ml-2.5 flex flex-wrap items-center gap-1">
        <Button look="bare" size="small" aria-expanded={isOpen} onClick={() => setOpen(!isOpen)}>{isOpen ? "Hide the code" : "Ask this from a program"}</Button>
        {series.length > 0 && <Button look="bare" size="small" onClick={() => download(`${question.metric}.csv`, csvOf(inOrder(series)))}>Download as CSV</Button>}
        {children}
      </div>
      {isOpen && <Snippets className="arrive mt-2" snippets={requestSnippets("query", bodyOf(question), API_URL, newKeys.get(database) ?? "nova_your_key")} />}
    </div>
  );
}
