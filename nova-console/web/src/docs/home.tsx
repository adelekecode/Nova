import { useMemo, type ReactNode } from "react";
import { Link } from "react-router";
import { useTitle, useWidth } from "../lib/hooks.ts";
import { API_URL } from "../lib/api.ts";
import { Icon } from "../ui/icons.tsx";
import { OUTLINE } from "./outline.ts";

const COUNT = 240;

/** Readings of a star that erupts once, in the colors of the logo. */
function Star({ height = 150, className = "mt-10 block w-full" }: { height?: number; className?: string }) {
  const [ref, width] = useWidth();
  const dots = useMemo(() => Array.from({ length: COUNT }, (_, index) => {
    const share = index / (COUNT - 1), age = (share - 0.27) * 60, random = Math.sin(index * 91.7) * 43_758.5;
    const light = 0.07 + (age < 0 ? 0 : age < 2.2 ? 0.85 * (age / 2.2) ** 2 : 0.85 * Math.exp(-(age - 2.2) / 11));
    return { share, light: light + (random - Math.floor(random) - 0.5) * (0.035 + light * 0.05) };
  }), []);
  return (
    <svg ref={ref} height={height} className={className} aria-hidden>
      <defs><linearGradient id="light" gradientUnits="userSpaceOnUse" x1="0" x2="0" y1={height - 10} y2="10"><stop stopColor="#6f7dff" /><stop offset=".55" stopColor="#e0609b" /><stop offset="1" stopColor="#ffa24d" /></linearGradient></defs>
      <g fill="url(#light)">{width > 0 && dots.map(({ share, light }, index) => (width > 560 || index % 2 === 0) && <circle key={index} cx={4 + share * (width - 8)} cy={height - 8 - light * (height - 14)} r={1.5 + light * 1.4} />)}</g>
    </svg>
  );
}

const WAYS = [
  ["what-nova-is", "I've never used a database for this", "Start with what it is. No code."],
  ["first-chart", "I want to see something now", "A chart of your own numbers in a few minutes."],
  ["write", "I know what I'm doing", "The two requests that do everything."],
] as const;

/** A small window in the hero, like a part of the console. */
function Pane({ title, className = "", children }: { title: string; className?: string; children: ReactNode }) {
  return (
    <div className={`overflow-hidden rounded-xl border border-white/15 bg-[#12142b]/80 text-white shadow-[0_30px_60px_-20px_rgb(0_0_0/0.6)] backdrop-blur-md ${className}`}>
      <div className="flex items-center gap-1.5 border-b border-white/10 px-3 py-2">
        <span className="size-2 rounded-full bg-white/25" /><span className="size-2 rounded-full bg-white/25" /><span className="size-2 rounded-full bg-white/25" />
        <span className="ml-2 truncate font-mono text-[11px] text-white/55">{title}</span>
      </div>
      {children}
    </div>
  );
}

/** The top of the docs: what Nova is, where to start, and a glimpse of it working. */
function Hero({ openSearch }: { openSearch: () => void }) {
  const host = API_URL.replace(/^https?:\/\//, "");
  return (
    <section aria-labelledby="docs-title" className="@container relative isolate overflow-hidden rounded-[1.75rem] bg-[#0b0c1d] px-6 py-12 text-white sm:px-10 sm:py-14 lg:px-14 lg:py-16">
      {/* Light from the colors of the logo, over a fine grid. */}
      <div aria-hidden className="absolute inset-0 -z-10">
        <div className="absolute -top-40 -left-24 size-[34rem] rounded-full bg-[#6f7dff] opacity-45 blur-[110px]" />
        <div className="absolute top-10 left-1/2 size-[26rem] rounded-full bg-[#e0609b] opacity-30 blur-[120px]" />
        <div className="absolute -right-24 -bottom-48 size-[30rem] rounded-full bg-[#ffa24d] opacity-30 blur-[120px]" />
        <div className="absolute inset-0 opacity-[0.18] [background-image:linear-gradient(rgb(255_255_255/0.14)_1px,transparent_1px),linear-gradient(90deg,rgb(255_255_255/0.14)_1px,transparent_1px)] [background-size:44px_44px] [mask-image:radial-gradient(ellipse_at_30%_40%,black,transparent_75%)]" />
      </div>
      <div className="grid grid-cols-[minmax(0,1fr)] items-center gap-12 @4xl:grid-cols-[minmax(0,1.1fr)_minmax(0,1fr)]">
        <div>
          <p className="text-[12px] font-semibold tracking-[0.18em] text-white/60 uppercase">Nova documentation</p>
          <h1 id="docs-title" className="display mt-4 max-w-[16ch] text-[clamp(2.25rem,7cqi,4rem)] @4xl:text-[clamp(2.5rem,5.2cqi,4rem)]">
            Keep numbers, and <span className="bg-gradient-to-r from-[#9aa4ff] via-[#f08ab8] to-[#ffc07a] bg-clip-text text-transparent">ask them things</span>
          </h1>
          <p className="mt-5 max-w-[46ch] text-[1.125rem] leading-relaxed text-white/70">
            Guides, references and working code for every part of Nova, from your first point to running a server of your own.
          </p>
          <div className="mt-8 flex flex-wrap gap-3">
            <Link to="/docs/first-chart" className="inline-flex h-11 items-center gap-2 rounded-lg bg-white px-5 text-[15px] font-semibold text-[#0b0c1d] transition hover:bg-white/90">
              Make your first chart<Icon name="arrow" size={16} />
            </Link>
            <Link to="/docs/what-nova-is" className="inline-flex h-11 items-center rounded-lg border border-white/20 bg-white/5 px-5 text-[15px] font-semibold backdrop-blur transition hover:bg-white/12">
              How Nova works
            </Link>
          </div>
          <button type="button" onClick={openSearch} className="mt-6 flex h-11 w-full max-w-[26rem] items-center gap-3 rounded-lg border border-white/12 bg-white/5 px-4 text-left text-[15px] text-white/55 transition hover:border-white/25 hover:text-white">
            <Icon name="search" />What are you looking for?
            <kbd className="ml-auto rounded border border-white/15 px-1.5 font-sans text-[11px] text-white/50">/</kbd>
          </button>
        </div>
        <div aria-hidden className="relative mx-auto w-full max-w-[32rem] select-none @4xl:mx-0">
          <Pane title={`POST ${host}/v1/write`} className="relative z-10 w-[86%]">
            <pre className="overflow-hidden px-4 py-3.5 font-mono text-[12px] leading-relaxed text-white/80">
              <span className="text-[#9aa4ff]">{"{"}</span>{"\n"}
              {"  "}<span className="text-[#f08ab8]">"metric"</span>: <span className="text-[#ffc07a]">"temperature"</span>,{"\n"}
              {"  "}<span className="text-[#f08ab8]">"labels"</span>: {"{ "}<span className="text-[#f08ab8]">"room"</span>: <span className="text-[#ffc07a]">"kitchen"</span>{" }"},{"\n"}
              {"  "}<span className="text-[#f08ab8]">"value"</span>: <span className="text-[#7ee0c3]">21.5</span>{"\n"}
              <span className="text-[#9aa4ff]">{"}"}</span>
            </pre>
          </Pane>
          <Pane title="QUERY temperature -24h now AVG EVERY 1h" className="relative -mt-6 ml-auto w-[88%]">
            <div className="px-4 pt-3 pb-2">
              <div className="flex items-baseline justify-between">
                <span className="text-[12px] text-white/55">kitchen · average</span>
                <span className="figures text-[1.5rem] font-semibold">21.5°</span>
              </div>
              <Star height={96} className="mt-1 block w-full" />
            </div>
          </Pane>
          <div className="absolute -bottom-5 left-2 z-20 flex items-center gap-2 rounded-full border border-white/15 bg-[#12142b]/90 px-3.5 py-2 text-[12px] text-white/80 shadow-lg backdrop-blur">
            <span className="size-2 rounded-full bg-[#7ee0c3] shadow-[0_0_10px_#7ee0c3]" />Answers in milliseconds
          </div>
        </div>
      </div>
    </section>
  );
}

export function Home({ openSearch }: { openSearch: () => void }) {
  useTitle("Docs");
  return (
    <main id="content" className="mx-auto w-full max-w-[72rem] px-4 pt-6 pb-24 sm:px-6 lg:px-10 lg:pt-8">
      <Hero openSearch={openSearch} />
      <ul className="mx-auto mt-14 max-w-[64rem] border-t border-line">
        {WAYS.map(([slug, who, what]) => (
          <li key={slug} className="border-b border-line">
            <Link to={`/docs/${slug}`} className="group grid items-baseline gap-x-8 gap-y-1 py-5 md:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto]">
              <span className="title text-[1.3125rem] group-hover:text-accent">{who}</span><span className="text-muted">{what}</span>
              <Icon name="arrow" className="hidden self-center text-faint transition-transform group-hover:translate-x-1 group-hover:text-accent md:block" />
            </Link>
          </li>
        ))}
      </ul>
      <div className="mx-auto mt-20 max-w-[64rem] space-y-14">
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
