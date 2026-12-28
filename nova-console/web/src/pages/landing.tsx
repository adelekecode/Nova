import type { ReactNode } from "react";
import { Benchmarks } from "../landing/benchmarks.tsx";
import { Comparison } from "../landing/comparison.tsx";
import { FourDatabases } from "../landing/four-databases.tsx";
import { Finale, Story, useStory } from "../landing/story.tsx";
import type { Limits } from "../lib/api.ts";
import { bytes, count } from "../lib/format.ts";
import { useTitle } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { CopyButton, LinkButton, OutsideButton } from "../ui/basics.tsx";
import { Command, Program, querySnippets, Snippets, writeSnippets } from "../ui/code.tsx";
import { GithubMark, Icon } from "../ui/icons.tsx";
import { PublicFooter, PublicHeader, REPOSITORY } from "./frame.tsx";

const USES = [
  ["Did the cellar stay cold last night?", `temperature{room="cellar"}`, "Sensors, machines, and buildings"],
  ["Which server is running out of memory?", `memory.used_bytes{host="web-01"}`, "Servers and apps"],
  ["How many tokens did each model use?", `llm.tokens_total{model="small"}`, "AI usage"],
  ["How did gold move during the last hour?", `price{symbol="XAU"}`, "Prices and markets"],
] as const;

/** The examples here are about Nova itself, so they name a Nova on your own computer, never the console. */
const NOVA_URL = "http://localhost:7424";

const START = `git clone ${REPOSITORY}.git\ncd Nova\ncargo run --release -p nova-server`;

const limitsOf = (limits: Limits): [string, string][] => [
  [count(limits.databases), "databases for each account"],
  [bytes(limits.disk_bytes), "of storage for each database"],
  [`${limits.retention_ms / 86_400_000} days`, "until a reading is deleted"],
  [count(limits.series), "series in each database"],
  [count(limits.points_per_request), "readings in one request"],
  [count(limits.writes_per_second), "requests to write each second"],
  [count(limits.reads_per_second), "requests to ask each second"],
];

const wide = "mx-auto max-w-[1200px] px-5 sm:px-8 lg:px-12";
const heading = "display text-[clamp(2.6rem,4.6vw,4rem)]";
const text = "text-[17px] text-muted";

export function Landing() {
  useTitle("Nova");
  const { data: session } = useSession();
  const story = useStory();
  return (
    <div className="relative">
      <div data-theme="dark" className="absolute inset-x-0 top-0 z-20"><PublicHeader /></div>
      <main>
        <Story story={story} />
        <Benchmarks />
        <Comparison />
        <FourDatabases />

        <section className="relative border-y border-line bg-surface">
          <div className={`${wide} py-20 lg:py-28`}>
            <div className="grid items-end gap-x-16 gap-y-5 lg:grid-cols-2">
              <h2 className={heading}>One request to write, one to ask</h2>
              <p className={`${text} max-w-[50ch]`}>
                Anything that can send a web request can use Nova: a script, a server, a sensor on a shelf. There are no tables to plan. A new name starts a new series.
              </p>
            </div>
            <div className="mt-12 grid items-start gap-x-6 gap-y-10 lg:grid-cols-2">
              <Request title="The kitchen sends its temperature" answer={`{"written": 1}`} note="Once you have this answer, the reading is stored and survives a crash. Only if the whole machine fails can the last second be lost."><Snippets snippets={writeSnippets(NOVA_URL, "nova_your_key")} /></Request>
              <Request title="You ask for the average of each room" answer={`{\n  "took_us": 212,\n  "series": [{\n    "labels": [["room", "kitchen"]],\n    "points": [[1797246300000, 21.5]],\n    …\n  }],\n  …\n}`} note="With the points of each room, and how long it took."><Snippets snippets={querySnippets(NOVA_URL, "nova_your_key")} /></Request>
            </div>
            <LinkButton to="/docs" look="quiet" className="mt-10">Read the docs<Icon name="arrow" size={16} /></LinkButton>
          </div>
        </section>

        <section className="relative bg-ground">
          <div className={`${wide} grid gap-x-16 gap-y-12 py-20 lg:grid-cols-[minmax(0,5fr)_minmax(0,7fr)] lg:py-32`}>
            <div className="self-start lg:sticky lg:top-16">
              <h2 className={heading}>If it changes over time, it fits</h2>
              <p className={`${text} mt-5 max-w-[42ch]`}>Names, addresses, and orders belong in a database such as Postgres. Nova works next to it, for the part that never stops growing.</p>
            </div>
            <ul className="divide-y divide-line">
              {USES.map(([question, series, kind]) => (
                <li key={series} className="py-8 first:pt-1 last:pb-0">
                  <h3 className="title text-[clamp(1.3rem,2.4vw,1.75rem)]">{question}</h3>
                  <div className="mt-3 flex flex-wrap items-baseline justify-between gap-x-6 gap-y-1 text-sm text-muted">
                    <code className="scroll-x font-mono text-[13px]"><Command>{series}</Command></code>
                    <span>{kind}</span>
                  </div>
                </li>
              ))}
            </ul>
          </div>
        </section>

        <section data-theme="dark" className="relative border-y border-line bg-sunken [scrollbar-color:var(--line-strong)_transparent]">
          <div className={`${wide} grid items-center gap-x-16 gap-y-10 py-20 lg:grid-cols-2 lg:py-28`}>
            <div>
              <h2 className={heading}>Or run it yourself</h2>
              <p className={`${text} mt-5 max-w-[46ch]`}>
                Nova is open source under the MIT License. Three lines start it on your own computer, without an account and with the limits that you choose. You need Rust 1.90 or newer.
              </p>
              <div className="mt-8 flex flex-wrap gap-3">
                <OutsideButton href={REPOSITORY} look="quiet"><GithubMark size={16} />Read the code</OutsideButton>
                <OutsideButton href={`${REPOSITORY}/blob/main/ROADMAP.md`} look="bare">What comes next</OutsideButton>
              </div>
            </div>
            <div className="relative min-w-0 rounded-lg border border-line bg-ground font-mono text-[13px] leading-[1.8]">
              <div className="absolute top-2.5 right-2.5 rounded-md bg-ground"><CopyButton text={START} look="icon" label="Copy the three lines" /></div>
              <pre className="scroll-x p-5 pr-12" tabIndex={0}><code>{START.split("\n").map((line) => <span key={line} className="block"><span className="text-faint select-none">$ </span>{line}</span>)}</code></pre>
              <pre className="scroll-x border-t border-line p-5" tabIndex={0}><code>
                <span className="text-faint select-none">$ </span>cargo run --release -p nova-cli{"\n"}
                <Prompt>{`WRITE cpu{host="web-01"} 1700000000000 42.5`}</Prompt>
                <span className="text-muted">OK{"\n"}</span>
                <Prompt>{`QUERY cpu{host="web-01"} 0 now AVG`}</Prompt>
                <span className="text-muted">{`cpu{host="web-01"}\ntimestamp  value\n0          42.5\n\n(1 series, 1 points)`}</span>
              </code></pre>
            </div>
          </div>
        </section>

        <section className="relative bg-ground">
          <div className={`${wide} py-20 lg:py-28`}>
            <div className="grid gap-x-16 gap-y-12 lg:grid-cols-2">
              <div>
                <h2 className={heading}>Free, and still early</h2>
                <p className={`${text} mt-5 max-w-[46ch]`}>
                  This is a preview of a young database. Backups are made once a night at most, and you can't make one yourself, so keep another copy of anything you can't lose.
                </p>
              </div>
              {session && (
                <div className="lg:mt-2">
                  <h3 className="title mb-4 text-lg">{session.plan === "pro" ? "What your plan, Pro, has" : "What Free has"}</h3>
                  <dl className="divide-y divide-line border-y border-line">
                    {limitsOf(session.limits).map(([amount, what]) => (
                      <div key={what} className="grid grid-cols-[7.5rem_minmax(0,1fr)] items-baseline gap-4 py-3.5">
                        <dt className="order-1 text-muted">{what}</dt>
                        <dd className="figures title text-lg">{amount}</dd>
                      </div>
                    ))}
                  </dl>
                </div>
              )}
            </div>
          </div>
        </section>

        <Finale story={story} />
      </main>
      <div className="relative bg-ground"><PublicFooter /></div>
    </div>
  );
}

const Request = ({ title, answer, note, children }: { title: string; answer: string; note: string; children: ReactNode }) => (
  <div className="min-w-0">
    <h3 className="title mb-4 text-lg">{title}</h3>
    {children}
    <p className="mt-5 text-sm"><b className="font-semibold">Nova answers.</b> <span className="text-muted">{note}</span></p>
    <pre className="scroll-x mt-2.5 rounded-lg border border-line px-4 py-3 font-mono text-[13px] leading-[1.65]" tabIndex={0}><code><Program>{answer}</Program></code></pre>
  </div>
);

const Prompt = ({ children }: { children: string }) => <><span className="text-faint select-none">nova&gt; </span><Command>{children}</Command>{"\n"}</>;
