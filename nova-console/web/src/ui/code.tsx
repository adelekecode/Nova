import { Fragment, useId, useSyncExternalStore, type KeyboardEvent, type ReactNode } from "react";
import { CopyButton } from "./basics.tsx";

// A number inside a name isn't one: `cpu:1h` is a rollup.
const NOVA = /("(?:[^"\\]|\\.)*")|(\b[A-Z]{2,}\b)|([A-Za-z_][\w.]*)(?=\s*(?:=~|!=|!~|=))|((?<![\w:.-])-?\d[\w.]*\b|\bnow\b)/g;
const PROGRAM = /(#.*$|(?<!:)\/\/.*$)|("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`[^`]*`)|\b(import|from|const|await|async|for|of|in|while|print|curl|let|return|if)\b|(\b\d[\d_.]*\b)/gm;

/** Colors what a pattern finds. The classes belong to its groups, in order. */
function colored(text: string, pattern: RegExp, classes: string[]): ReactNode[] {
  const parts: ReactNode[] = [];
  let end = 0;
  for (const match of text.matchAll(pattern)) {
    const group = match.slice(1).findIndex((found) => found !== undefined);
    parts.push(text.slice(end, match.index), <span className={classes[group]}>{match[0]}</span>);
    end = match.index + match[0].length;
  }
  return [...parts, text.slice(end)].map((part, index) => <Fragment key={index}>{part}</Fragment>);
}

const label = "text-[var(--code-label)]", text = "text-[var(--code-text)]", number = "text-[var(--code-number)]";

/** A command of Nova in its colors. */
export const Command = ({ children }: { children: string }) => (
  <>{colored(children, NOVA, [text, `font-semibold ${label}`, label, number])}</>
);

/** Code of any usual language in its colors. */
export const Program = ({ children }: { children: string }) => (
  <>{colored(children, PROGRAM, ["text-faint", text, `font-semibold ${label}`, number])}</>
);

export type Snippet = { name: string; code: string };

// One choice for all code on every page, kept for the next visit.
const languageListeners = new Set<() => void>();
let language: string | null = null;
try { language = localStorage.getItem("nova-language"); } catch { /* Then the first one is shown. */ }

const chooseLanguage = (name: string) => {
  language = name;
  try { localStorage.setItem("nova-language", name); } catch { /* Then it isn't kept. */ }
  languageListeners.forEach((listener) => listener());
};
const listenToLanguage = (listener: () => void) => (languageListeners.add(listener), () => void languageListeners.delete(listener));

/** The same program in several languages. */
export function Snippets({ snippets, className = "" }: { snippets: Snippet[]; className?: string }) {
  const id = useId();
  const name = useSyncExternalStore(listenToLanguage, () => language);
  const at = Math.max(snippets.findIndex((snippet) => snippet.name === name), 0);
  const shown = snippets[at]!;
  const press = (event: KeyboardEvent<HTMLDivElement>) => {
    const next = { ArrowLeft: at - 1, ArrowRight: at + 1, Home: 0, End: snippets.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    const index = (next + snippets.length) % snippets.length;
    chooseLanguage(snippets[index]!.name);
    (event.currentTarget.children[index] as HTMLElement).focus();
  };
  return (
    <div className={`overflow-hidden rounded-lg border border-line bg-sunken ${className}`}>
      <div className="flex items-center justify-between border-b border-line pr-1.5 pl-2">
        <div role="tablist" aria-label="Language" className="flex" onKeyDown={press}>
          {snippets.map((snippet) => (
            <button key={snippet.name} type="button" role="tab" id={`${id}-${snippet.name}`} aria-selected={snippet === shown} aria-controls={id} tabIndex={snippet === shown ? 0 : -1} onClick={() => chooseLanguage(snippet.name)} className={`-mb-px h-10 border-b-2 px-2.5 text-[13px] font-semibold ${snippet === shown ? "border-accent text-ink" : "border-transparent text-muted hover:text-ink"}`}>
              {snippet.name}
            </button>
          ))}
        </div>
        <CopyButton text={shown.code} look="icon" label="Copy the code" />
      </div>
      <pre id={id} role="tabpanel" aria-labelledby={`${id}-${shown.name}`} className="scroll-x p-4 font-mono text-[13px] leading-[1.65]" tabIndex={0}><code><Program>{shown.code}</Program></code></pre>
    </div>
  );
}

/** A request with this body, in each language. */
export const requestSnippets = (path: string, body: string, url: string, key: string): Snippet[] => {
  const indented = (spaces: number) => body.replaceAll("\n", `\n${" ".repeat(spaces)}`);
  return [
    { name: "curl", code: `curl ${url}/v1/${path} \\\n  -H "Authorization: Bearer ${key}" \\\n  -H "Content-Type: application/json" \\\n  -d '${indented(2)}'` },
    { name: "Python", code: `import requests\n\nanswer = requests.post(\n    "${url}/v1/${path}",\n    headers={"Authorization": "Bearer ${key}"},\n    json=${indented(4)},\n)\nprint(answer.json())` },
    { name: "JavaScript", code: `const answer = await fetch("${url}/v1/${path}", {\n  method: "POST",\n  headers: {\n    Authorization: "Bearer ${key}",\n    "Content-Type": "application/json",\n  },\n  body: JSON.stringify(${indented(2)}),\n});\nconsole.log(await answer.json());` },
  ];
};

export const writeSnippets = (url: string, key: string) =>
  requestSnippets("write", `{\n  "metric": "temperature",\n  "labels": {"room": "kitchen"},\n  "value": 21.5\n}`, url, key);
export const querySnippets = (url: string, key: string) =>
  requestSnippets("query", `{\n  "metric": "temperature",\n  "from": "-1h",\n  "show": "avg",\n  "every": "5m",\n  "by": ["room"]\n}`, url, key);
export const batchSnippets = (url: string, key: string) =>
  requestSnippets("write", `{\n  "points": [\n    {"metric": "temperature", "labels": {"room": "kitchen"}, "value": 21.5},\n    {"metric": "visitors", "time": ${Date.now()}, "value": 12}\n  ]\n}`, url, key);
