import { useMemo } from "react";
import { Link } from "react-router";
import { useTitle, useWidth } from "../lib/hooks.ts";
import { Icon } from "../ui/icons.tsx";
import { OUTLINE } from "./outline.ts";

const COUNT = 240;

/** Readings of a star that erupts once, in the colors of the logo. */
function Star() {
  const [ref, width] = useWidth();
  const dots = useMemo(() => Array.from({ length: COUNT }, (_, index) => {
    const share = index / (COUNT - 1), age = (share - 0.27) * 60, random = Math.sin(index * 91.7) * 43_758.5;
    const light = 0.07 + (age < 0 ? 0 : age < 2.2 ? 0.85 * (age / 2.2) ** 2 : 0.85 * Math.exp(-(age - 2.2) / 11));
    return { share, light: light + (random - Math.floor(random) - 0.5) * (0.035 + light * 0.05) };
  }), []);
  return (
    <svg ref={ref} height={150} className="mt-10 block w-full" aria-hidden>
      <defs><linearGradient id="light" gradientUnits="userSpaceOnUse" x1="0" x2="0" y1="140" y2="10"><stop stopColor="#6f7dff" /><stop offset=".55" stopColor="#e0609b" /><stop offset="1" stopColor="#ffa24d" /></linearGradient></defs>
      <g fill="url(#light)">{width > 0 && dots.map(({ share, light }, index) => (width > 560 || index % 2 === 0) && <circle key={index} cx={4 + share * (width - 8)} cy={142 - light * 136} r={1.5 + light * 1.4} />)}</g>
    </svg>
  );
}

const WAYS = [
  ["what-nova-is", "I've never used a database for this", "Start with what it is. No code."],
  ["first-chart", "I want to see something now", "A chart of your own numbers in a few minutes."],
  ["write", "I know what I'm doing", "The two requests that do everything."],
] as const;

export function Home({ openSearch }: { openSearch: () => void }) {
  useTitle("Docs");
  return (
    <main id="content" className="mx-auto w-full max-w-[64rem] px-5 pt-10 pb-24 sm:px-8 lg:px-14 lg:pt-16">
      <h1 className="display max-w-[16ch] text-[clamp(2.4rem,6vw,4rem)]">Keep numbers, and ask them things</h1>
      <p className="mt-5 max-w-[52ch] text-[1.1875rem] leading-relaxed text-muted">Everything about Nova: from your first point to running a server of your own.</p>
      <button type="button" onClick={openSearch} className="mt-7 flex h-12 w-full max-w-[30rem] items-center gap-3 rounded-md border border-line-strong px-4 text-left text-muted hover:border-faint hover:text-ink">
        <Icon name="search" />What are you looking for?
      </button>
      <Star />
      <ul className="border-t border-line">
        {WAYS.map(([slug, who, what]) => (
          <li key={slug} className="border-b border-line">
            <Link to={`/docs/${slug}`} className="group grid items-baseline gap-x-8 gap-y-1 py-5 md:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto]">
              <span className="title text-[1.3125rem] group-hover:text-accent">{who}</span><span className="text-muted">{what}</span>
              <Icon name="arrow" className="hidden self-center text-faint transition-transform group-hover:translate-x-1 group-hover:text-accent md:block" />
            </Link>
          </li>
        ))}
      </ul>
      <div className="mt-20 space-y-14">
        {OUTLINE.map(([group, pages]) => (
          <section key={group} className="grid gap-x-8 gap-y-4 md:grid-cols-[13rem_minmax(0,1fr)]">
            <h2 className="title text-lg md:sticky md:top-20 md:self-start">{group}</h2>
            <ul>
              {pages.map(([slug, title, note]) => (
                <li key={slug}>
                  <Link to={`/docs/${slug}`} className="group grid gap-x-6 py-2 sm:grid-cols-[15rem_minmax(0,1fr)] md:first:pt-0">
                    <span className="font-semibold group-hover:text-accent">{title}</span><span className="text-[15px] text-muted">{note}</span>
                  </Link>
                </li>
              ))}
            </ul>
          </section>
        ))}
      </div>
    </main>
  );
}
