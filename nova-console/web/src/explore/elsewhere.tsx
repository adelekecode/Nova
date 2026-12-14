import { useMemo, useState, type ReactNode } from "react";
import { API_URL, type Answer, type Question, type Series } from "../lib/api.ts";
import { newKeys } from "../lib/session.tsx";
import { Button, LinkButton } from "../ui/basics.tsx";
import { requestSnippets, Snippets } from "../ui/code.tsx";
import { ExportMenu } from "../data/export.tsx";
import { sheetOfSeries } from "../data/sheet.ts";
import { CommandLine, inOrder } from "./result.tsx";

/** A question with each part on a line of its own, as somebody would write it. */
const bodyOf = (question: Question) =>
  `{\n${Object.entries(question).map(([name, value]) => `  "${name}": ${JSON.stringify(value).replaceAll('":', '": ').replaceAll(',"', ', "').replaceAll("},{", "}, {")}`).join(",\n")}\n}`;

type Props = { database: string; answer: Answer; question: Question; series: Series[]; children?: ReactNode };

/** The same question as a command, as code, and as a file. */
export function Elsewhere({ database, answer, question, series, children }: Props) {
  const [isOpen, setOpen] = useState(false);
  const sheet = useMemo(() => sheetOfSeries(inOrder(series), "wide"), [series]);
  return (
    <div className="border-t border-line p-4 sm:p-5">
      <CommandLine answer={answer} actions={<LinkButton look="bare" size="small" to={`../query?command=${encodeURIComponent(answer.command)}`} relative="path">Open in Query</LinkButton>} />
      <div className="mt-2 -ml-2.5 flex flex-wrap items-center gap-1">
        <Button look="bare" size="small" aria-expanded={isOpen} onClick={() => setOpen(!isOpen)}>{isOpen ? "Hide the code" : "Ask this from a program"}</Button>
        {children}
        {series.length > 0 && <div className="ml-auto"><ExportMenu name={question.metric} sheet={sheet} side="above" /></div>}
      </div>
      {isOpen && <Snippets className="arrive mt-2" snippets={requestSnippets("query", bodyOf(question), API_URL, newKeys.get(database) ?? "nova_your_key")} />}
    </div>
  );
}
