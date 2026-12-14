import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { useNavigate } from "react-router";
import { Icon } from "../ui/icons.tsx";
import { site } from "./content.ts";
import type { Section } from "./site.ts";

type Found = { section: Section; score: number };

const wordsOf = (text: string) => text.toLowerCase().split(/[\s,;?]+/).filter(Boolean);

/** A heading counts more than the text below it, and a whole word more than a part of one. */
function scoreOf(section: Section, words: string[]): number {
  const title = section.page.title.toLowerCase(), heading = section.heading.toLowerCase(), text = section.text.toLowerCase();
  let score = 0, missing = 0;
  for (const word of words) {
    const start = new RegExp(`(?<![\\p{L}\\p{N}])${word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`, "u");
    const here = (start.test(heading) ? 12 : heading.includes(word) ? 5 : 0)
      + (start.test(title) ? (section.id ? 3 : 14) : 0)
      + (start.test(text) ? 3 + Math.min(text.split(word).length - 2, 4) * 0.5 : text.includes(word) ? 1 : 0);
    if (!here) missing++;
    score += here;
  }
  // Something is better than nothing, but only after everything that has all the words.
  return missing === words.length ? 0 : score - missing * 100;
}

function find(text: string): Section[] {
  const words = wordsOf(text);
  if (!words.length) return [];
  const all = site.sections.map((section): Found => ({ section, score: scoreOf(section, words) })).filter(({ score }) => score);
  const whole = all.filter(({ score }) => score > 0);
  return (whole.length ? whole : all).sort((a, b) => b.score - a.score).slice(0, 24).map(({ section }) => section);
}

function Marked({ text, words }: { text: string; words: string[] }): ReactNode {
  if (!words.length) return text;
  const pattern = new RegExp(`(${words.map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("|")})`, "gi");
  return text.split(pattern).map((part, index) => (index % 2 ? <mark key={index} className="bg-transparent font-semibold text-accent">{part}</mark> : part));
}

/** The text around the first word that was found. */
function excerpt(text: string, words: string[]): string {
  const at = Math.max(0, Math.min(...words.map((word) => text.toLowerCase().indexOf(word)).map((at) => (at < 0 ? Infinity : at))));
  if (!Number.isFinite(at) || at < 60) return text.slice(0, 160);
  const start = text.indexOf(" ", at - 45) + 1;
  return `… ${text.slice(start, start + 160)}`;
}

const START = ["first-chart", "write", "ask", "naming", "errors", "run"];

/** Finds every heading of the docs. All of it is part of the page already, so it needs no connection. */
export function Search({ isOpen, onClose }: { isOpen: boolean; onClose: () => void }) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const dialog = ref.current;
    if (isOpen && dialog && !dialog.open) dialog.showModal();
    if (!isOpen) dialog?.close();
  }, [isOpen]);
  return (
    <dialog ref={ref} onClose={onClose} aria-label="Search the docs" onClick={(event) => event.target === ref.current && onClose()} className="mx-auto mt-[max(1rem,9vh)] w-[min(42rem,calc(100vw-1.5rem))] overflow-hidden rounded-xl border border-line bg-surface p-0 shadow-float">
      {isOpen && <Finder onClose={onClose} />}
    </dialog>
  );
}

function Finder({ onClose }: { onClose: () => void }) {
  const navigate = useNavigate();
  const [text, setText] = useState("");
  const [index, setIndex] = useState(0);
  const list = useRef<HTMLUListElement>(null);
  const words = useMemo(() => wordsOf(text), [text]);
  const found = useMemo(() => (words.length ? find(text) : START.map((slug) => site.sections.find((section) => section.page.slug === slug && !section.id)!)), [text, words]);
  const active = Math.min(index, found.length - 1);
  useEffect(() => { list.current?.children[active]?.scrollIntoView({ block: "nearest" }); }, [active, found]);

  const choose = (section?: Section) => {
    if (!section) return;
    onClose();
    navigate(`/docs/${section.page.slug}${section.id && `#${section.id}`}`);
  };
  return (
    <>
      <div className="flex items-center gap-3 border-b border-line pr-3 pl-5">
        <Icon name="search" className="shrink-0 text-faint" />
        <input autoFocus value={text} placeholder="Search the docs" aria-label="Search the docs" role="combobox" aria-expanded aria-controls="docs-found" aria-activedescendant={found.length ? `docs-found-${active}` : undefined} autoComplete="off" spellCheck={false} className="h-14 min-w-0 flex-1 bg-transparent text-[17px] outline-none placeholder:text-faint"
          onChange={(event) => { setText(event.target.value); setIndex(0); }}
          onKeyDown={(event) => {
            if (event.key === "Enter") return choose(found[active]);
            const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
            if (step && found.length) (event.preventDefault(), setIndex((active + step + found.length) % found.length));
          }} />
        <button type="button" onClick={onClose} className="rounded-md px-2 py-1 text-[13px] font-semibold text-muted hover:bg-sunken hover:text-ink">Close</button>
      </div>
      <ul ref={list} id="docs-found" role="listbox" aria-label="Found" className="max-h-[min(30rem,62vh)] overflow-y-auto p-2">
        {found.map((section, at) => (
          <li key={`${section.page.slug}#${section.id}`} id={`docs-found-${at}`} role="option" aria-selected={at === active} onPointerMove={() => setIndex(at)} onClick={() => choose(section)} className={`cursor-pointer rounded-md px-3 py-2.5 ${at === active ? "bg-accent-soft" : ""}`}>
            <div className="flex flex-wrap items-baseline gap-x-2 text-[15px]">
              <span className="font-semibold"><Marked text={section.heading || section.page.title} words={words} /></span>
              {section.heading && <span className="text-[13px] text-muted">{section.page.title}</span>}
            </div>
            <div className="mt-0.5 truncate text-[13px] text-muted"><Marked text={excerpt(section.text, words)} words={words} /></div>
          </li>
        ))}
        {!found.length && <li className="px-3 py-8 text-center text-muted">Nothing here has “{text.trim()}” in it.</li>}
      </ul>
    </>
  );
}
