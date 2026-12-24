import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { Link, NavLink } from "react-router";
import { useTheme } from "../lib/hooks.ts";
import { EnterButton, REPOSITORY } from "../pages/frame.tsx";
import { IconButton } from "../ui/basics.tsx";
import { Icon, Wordmark } from "../ui/icons.tsx";
import { OUTLINE } from "./outline.ts";
import { Search } from "./search.tsx";
import type { Heading } from "./site.ts";

const isMac = /Mac|iPhone|iPad/.test(navigator.platform);

function Navigation({ onChoose }: { onChoose?: () => void }) {
  return (
    <nav aria-label="Docs" className="space-y-7">
      {OUTLINE.map(([group, pages]) => (
        <section key={group}>
          <h2 className="px-2.5 text-sm font-semibold">{group}</h2>
          <ul className="mt-1.5">
            {pages.map(([slug, title]) => (
              <li key={slug}>
                <NavLink to={`/docs/${slug}`} onClick={onChoose} className="block rounded-md px-2.5 py-1.5 text-[14.5px] text-muted hover:text-ink aria-[current=page]:bg-accent-soft aria-[current=page]:font-semibold aria-[current=page]:text-accent pointer-coarse:py-2.5">{title}</NavLink>
              </li>
            ))}
          </ul>
        </section>
      ))}
    </nav>
  );
}

/** The list of pages on a narrow screen. */
function Menu({ isOpen, onClose }: { isOpen: boolean; onClose: () => void }) {
  const ref = useRef<HTMLDialogElement>(null);
  const [theme, toggle] = useTheme();
  useEffect(() => {
    if (isOpen && !ref.current?.open) ref.current?.showModal();
    if (!isOpen) ref.current?.close();
  }, [isOpen]);
  return (
    <dialog ref={ref} onClose={onClose} aria-label="Pages" onClick={(event) => event.target === ref.current && onClose()} className="m-0 h-dvh max-h-none w-[min(21rem,calc(100vw-3rem))] border-r border-line bg-surface p-0">
      {isOpen && (
        <div className="px-3 pt-3 pb-8">
          <div className="mb-5 flex items-center justify-between pl-2.5"><Link to="/docs" onClick={onClose} className="font-semibold">All pages</Link><IconButton icon="close" label="Close" onClick={onClose} /></div>
          <Navigation onChoose={onClose} />
          <div className="mt-7 border-t border-line pt-4 text-[14.5px] font-semibold text-muted">
            <button type="button" onClick={toggle} className="block w-full px-2.5 py-2.5 text-left hover:text-ink">{theme === "dark" ? "Light colors" : "Dark colors"}</button>
            <a href={REPOSITORY} className="block px-2.5 py-2.5 hover:text-ink">GitHub</a>
          </div>
        </div>
      )}
    </dialog>
  );
}

export function Shell({ openSearch, isSearching, closeSearch, children }: { openSearch: () => void; isSearching: boolean; closeSearch: () => void; children: ReactNode }) {
  const [isMenuOpen, setMenuOpen] = useState(false);
  const [theme, toggle] = useTheme();
  const side = useRef<HTMLElement>(null);
  // The current page can be far down in the list.
  useEffect(() => { const current = side.current?.querySelector<HTMLElement>("[aria-current=page]"); if (current && side.current) side.current.scrollTop = Math.max(0, current.offsetTop - side.current.clientHeight / 2); }, []);
  return (
    <div className="min-h-svh bg-surface">
      <a href="#content" className="sr-only z-40 rounded-md bg-button text-on-button focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:px-4 focus:py-2">Skip to the text</a>
      <header className="sticky top-0 z-20 border-b border-line bg-surface">
        <div className="mx-auto flex h-14 max-w-[90rem] items-center gap-2 px-3 sm:px-5 lg:px-8">
          <IconButton icon="menu" label="Pages" className="lg:hidden" onClick={() => setMenuOpen(true)} />
          <Link to="/" aria-label="Nova, first page" className="rounded"><Wordmark /></Link>
          <Link to="/docs" className="ml-1 hidden border-l border-line-strong pl-3.5 text-[15px] font-semibold text-muted hover:text-ink sm:block">Docs</Link>
          <button type="button" onClick={openSearch} aria-keyshortcuts={isMac ? "Meta+K" : "Control+K"} className="ml-auto flex h-9 items-center gap-2.5 rounded-md text-sm text-muted hover:text-ink max-md:px-2 md:mx-auto md:w-[min(24rem,36vw)] md:border md:border-line-strong md:px-3 md:hover:border-faint">
            <Icon name="search" size={17} /><span className="max-md:sr-only">Search the docs</span>
            <kbd className="ml-auto hidden font-sans text-[12px] text-faint md:block">{isMac ? "⌘K" : "Ctrl K"}</kbd>
          </button>
          <a href={REPOSITORY} className="hidden rounded-md px-2 py-1.5 text-sm font-semibold text-muted hover:text-ink lg:block">GitHub</a>
          <IconButton icon={theme === "dark" ? "sun" : "moon"} label={theme === "dark" ? "Light colors" : "Dark colors"} onClick={toggle} className="max-sm:hidden" />
          <EnterButton size="small" />
        </div>
      </header>
      <div className="mx-auto max-w-[90rem] lg:grid lg:grid-cols-[16.5rem_minmax(0,1fr)] lg:pl-5">
        <aside ref={side} className="sticky top-14 hidden h-[calc(100svh-3.5rem)] overflow-y-auto overscroll-contain border-r border-line py-8 pr-4 [scrollbar-color:transparent_transparent] [scrollbar-width:thin] hover:[scrollbar-color:var(--line-strong)_transparent] lg:block"><Navigation /></aside>
        {children}
      </div>
      <Menu isOpen={isMenuOpen} onClose={() => setMenuOpen(false)} />
      <Search isOpen={isSearching} onClose={closeSearch} />
    </div>
  );
}

/** Which heading the reader is at. */
function useCurrent(headings: Heading[]): number {
  const [current, setCurrent] = useState(-1);
  useEffect(() => {
    let frame = 0;
    const look = () => {
      frame = 0;
      // The line moves down while the page comes to its end, because the last headings never reach the top.
      const length = document.documentElement.scrollHeight - innerHeight, top = Math.min(innerHeight * 0.28, 260);
      const tail = Math.min(length, innerHeight - top);
      const line = top + (tail > 0 ? Math.max(0, 1 - (length - scrollY) / tail) * (innerHeight - top) : 0);
      setCurrent(headings.findLastIndex(({ id }) => (document.getElementById(id)?.getBoundingClientRect().top ?? Infinity) < line));
    };
    const plan = () => { frame ||= requestAnimationFrame(look); };
    look();
    addEventListener("scroll", plan, { passive: true });
    addEventListener("resize", plan);
    return () => (cancelAnimationFrame(frame), removeEventListener("scroll", plan), removeEventListener("resize", plan));
  }, [headings]);
  return current;
}

const REST = 16;

/** A line that erupts at one place: quiet, a sudden rise, and a slow fall, like the light of a nova over time. */
function curve(at: number | null, height: number): string {
  if (at === null) return `M${REST} 0V${height}`;
  return `M${REST} 0V${at - 11}C${REST} ${at - 4} ${REST - 3} ${at - 5} ${REST - 10} ${at - 3}S${REST - 12} ${at + 2} ${REST - 8} ${at + 5}S${REST} ${at + 17} ${REST} ${at + 34}V${Math.max(height, at + 34)}`;
}

/** The headings of a page. The line beside them is a star, and it is brightest where the reader is. */
export function OnThisPage({ headings }: { headings: Heading[] }) {
  const current = useCurrent(headings);
  const list = useRef<HTMLUListElement>(null);
  const lines = useRef<(SVGPathElement | null)[]>([]);
  const stops = useRef<SVGLinearGradientElement>(null);
  const place = useRef<number | null>(null);

  useLayoutEffect(() => {
    const element = list.current!, item = element.children[Math.max(current, 0)] as HTMLElement | undefined;
    const height = element.offsetHeight, goal = item ? item.offsetTop + 15 : 0;
    const start = place.current, began = performance.now();
    const draw = (at: number) => {
      place.current = at;
      for (const line of lines.current) line?.setAttribute("d", curve(at, height));
      stops.current?.setAttribute("y1", `${at - 16}`);
      stops.current?.setAttribute("y2", `${at + 34}`);
    };
    if (start === null || matchMedia("(prefers-reduced-motion: reduce)").matches) return draw(goal);
    let frame = requestAnimationFrame(function step(now) {
      const share = Math.min(Math.max((now - began) / 260, 0), 1);
      draw(start + (goal - start) * (1 - (1 - share) ** 3));
      if (share < 1) frame = requestAnimationFrame(step);
    });
    return () => cancelAnimationFrame(frame);
  }, [current, headings]);

  return (
    <nav aria-label="On this page" className="text-sm">
      <div className="pl-8 font-semibold">On this page</div>
      <div className="relative mt-2.5">
        <svg width={20} className="pointer-events-none absolute inset-y-0 left-0 h-full overflow-visible" aria-hidden>
          <defs>
            <linearGradient ref={stops} id="star" gradientUnits="userSpaceOnUse" x1="0" x2="0" y1="0" y2="50">
              <stop stopColor="#6f7dff" stopOpacity="0" /><stop offset=".12" stopColor="#6f7dff" /><stop offset=".34" stopColor="#e0609b" /><stop offset=".6" stopColor="#ffa24d" /><stop offset="1" stopColor="#ffa24d" stopOpacity="0" />
            </linearGradient>
          </defs>
          <path ref={(line) => { lines.current[0] = line; }} fill="none" stroke="var(--line-strong)" strokeWidth={1.25} />
          <path ref={(line) => { lines.current[1] = line; }} fill="none" stroke="url(#star)" strokeWidth={2.5} strokeLinecap="round" />
        </svg>
        <ul ref={list}>
          {headings.map(({ id, text, level }, index) => (
            <li key={id}><a href={`#${id}`} aria-current={index === Math.max(current, 0) ? "true" : undefined} className={`block py-1 leading-[1.4] text-muted hover:text-ink aria-[current]:text-ink ${level > 2 ? "pl-11" : "pl-8"}`}>{text}</a></li>
          ))}
        </ul>
      </div>
    </nav>
  );
}
