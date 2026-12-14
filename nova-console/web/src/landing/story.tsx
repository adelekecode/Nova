import { useRef, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { LightCurve } from "../charts/light-curve.tsx";
import { count, duration } from "../lib/format.ts";
import { EnterButton, REPOSITORY } from "../pages/frame.tsx";
import { LinkButton } from "../ui/basics.tsx";
import { Command } from "../ui/code.tsx";
import { Backdrop, hasWebGL, type Control } from "./backdrop.tsx";
import { Bytes, SIZES } from "./bytes.tsx";
import type { Status } from "./live-star.ts";
import { clear, TryIt } from "./try-it.tsx";

const side = "px-5 sm:px-8 lg:px-12";
/** Where the text is in front of the scene, the scene is darker behind it. */
const shade = "relative max-lg:before:absolute max-lg:before:-inset-x-5 sm:max-lg:before:-inset-x-8 max-lg:before:-top-24 max-lg:before:-bottom-40 max-lg:before:-z-10 max-lg:before:bg-[linear-gradient(transparent,rgb(11_13_26/82%)_7rem,rgb(11_13_26/82%)_calc(100%-9rem),transparent)]";
const heading = "display text-[clamp(min(12.9vw,2.75rem),5.2vw,5rem)] sm:max-lg:text-[3.5rem]";
const text = "mt-5 text-[clamp(1.05rem,1.35vw,1.2rem)] leading-normal text-muted";

/** The refs of the parts of the page that the scene follows, and whether it can be shown at all. */
export function useStory() {
  const chapters = useRef<(HTMLElement | null)[]>([]);
  const [isFlat, setFlat] = useState(() => !hasWebGL());
  const fail = () => {
    // Without the scene the chapters are shorter, but the reader stays at the same one.
    const part = [...document.querySelectorAll<HTMLElement>("main section")].find((section) => section.getBoundingClientRect().bottom > innerHeight / 2);
    const before = part?.getBoundingClientRect().top ?? 0, isLong = chapters.current.slice(0, 4).includes(part ?? null), isRead = scrollY > 0;
    flushSync(() => setFlat(true));
    if (part && isRead) scrollBy({ top: part.getBoundingClientRect().top - (isLong ? Math.max(before, 0) : before), behavior: "instant" });
  };
  return { chapters, isFlat, fail, chapter: (index: number) => (element: HTMLElement | null) => { chapters.current[index] = element; } };
}
type StoryState = ReturnType<typeof useStory>;

/**
 * The first part of the page: how readings from all over the world become series, a small block, and an answer. The text
 * is complete without the scene behind it, so it also works if that can't be shown.
 */
export function Story({ story }: { story: StoryState }) {
  const { chapters, isFlat, fail, chapter } = story;
  const control = useRef<Control>(undefined);
  const [status, setStatus] = useState<Status>({ state: "waiting" });
  const [isPaused, setPaused] = useState(false);
  const [step, setStep] = useState(-1);
  const isCalm = matchMedia("(prefers-reduced-motion: reduce)").matches;

  return (
    <>
      {!isFlat && <Backdrop chapters={chapters} control={control} onStatus={setStatus} onStep={setStep} onFailure={fail} />}

      <section ref={chapter(0)} data-theme="dark" className={`relative flex min-h-svh flex-col pt-16 ${isFlat ? "overflow-hidden bg-ground" : ""}`}>
        <div className={`relative z-10 pt-[clamp(1.5rem,7vh,5rem)] ${side}`}>
          <h1 className="display max-w-[13ch] text-[clamp(min(13.9vw,3.3rem),7.2vw,7.6rem)] leading-[0.95] sm:max-lg:text-[5rem]">A database for numbers that never stop</h1>
          <p className="mt-6 max-w-[40ch] text-[clamp(1.05rem,1.45vw,1.3rem)] leading-normal text-muted lg:mt-8">
            Temperatures, requests, prices, power. Nova keeps every reading with its time, and answers questions about them in milliseconds.
          </p>
          <div className="mt-8 flex flex-wrap gap-3">
            <EnterButton size="large">Create a free database</EnterButton>
            <LinkButton to="/#ask" look="quiet" size="large">Try it without an account</LinkButton>
          </div>
        </div>
        {isFlat ? <LightCurve className="mt-8 min-h-[19rem] flex-1" /> : (
          <div className={`mt-auto flex flex-wrap items-center gap-x-5 gap-y-0.5 py-4 font-mono text-[12px] text-muted ${side}`}>
            {status.state === "live" ? (
              <>
                <code className="scroll-x whitespace-nowrap text-ink max-lg:hidden"><Command>{status.command}</Command></code>
                <span className="figures whitespace-nowrap"><span className="text-ink">{count(status.count)} points</span> in {duration(status.took)}</span>
                <span>Simulated star, real Nova database</span>
              </>
            ) : <span>{status.state === "waiting" ? "Asking Nova…" : "The live demo can't be reached, so your browser makes this star up."}</span>}
            {!isCalm && (
              <button type="button" onClick={() => (control.current?.setPaused(!isPaused), setPaused(!isPaused))} className="-mr-2 ml-auto w-13 rounded py-1 text-center font-semibold text-ink hover:bg-surface">
                {isPaused ? "Play" : "Pause"}
              </button>
            )}
          </div>
        )}
      </section>

      <Chapter at={chapter(1)} isFlat={isFlat} length="h-[170svh]" isHigh>
        <h2 className={`${heading} max-w-[10ch]`}>Everything is a reading</h2>
        <p className={`${text} max-w-[36ch]`}>A thermometer, a web page, an oven. All over the world, things report a number again and again.</p>
      </Chapter>

      <Chapter at={chapter(2)} isFlat={isFlat} length="h-[260svh]" isHigh>
        <h2 className={`${heading} max-w-[12ch]`}>Each one has its time</h2>
        <p className={`${text} max-w-[40ch]`}>Nova lines them up. Everything that is measured gets a series of its own, and each new reading goes to its end.</p>
      </Chapter>

      <Chapter at={chapter(3)} isFlat={isFlat} length="h-[340svh]">
        <h2 className={`${heading} max-w-[12ch]`}>Years of history in a small space</h2>
        <p className={`${text} max-w-[44ch]`}>Readings that follow each other are alike, so Nova only stores what changed. This is the size of one time and value on disk:</p>
        {isFlat ? <div className="mt-12"><Bytes /></div> : (
          <dl className="mt-7 max-w-[25rem] space-y-1 sm:mt-9 sm:space-y-2">
            {SIZES.map(([name, size], index) => (
              <div key={name} className={`flex items-baseline justify-between gap-6 transition-[opacity,color] duration-500 ${step < 0 || isCalm || step === index ? "text-ink" : "text-faint"}`}>
                <dt>{name}</dt>
                <dd className="figures"><span className="title text-[clamp(1.5rem,2.6vw,2.2rem)]">{size}</span> <span className="text-sm">bytes</span></dd>
              </div>
            ))}
          </dl>
        )}
        <p className="mt-5 max-w-[46ch] text-sm text-muted sm:mt-7">
          Two thousand sensors that report every ten seconds need about 26 GB a year instead of 101. The numbers are from generated data, and yours will differ. <a className="underline underline-offset-2 hover:text-ink" href={`${REPOSITORY}#storing`}>How they were measured</a>
        </p>
      </Chapter>

      <section id="ask" ref={chapter(4)} data-theme="dark" className={`relative min-h-svh ${isFlat ? "border-t border-line bg-ground" : ""}`}>
        <div className="mx-auto max-w-[1200px] px-5 pt-16 pb-24 sm:px-8 lg:px-12 lg:pt-20 lg:pb-32">
          <div className="flex flex-wrap items-baseline justify-between gap-x-12 gap-y-2">
            <h2 className="title text-2xl">Ask by finishing a sentence</h2>
            <p className={`max-w-[52ch] text-muted ${clear}`}>Change any underlined word. The numbers are those of a café that we made up.</p>
          </div>
          <TryIt />
        </div>
      </section>
    </>
  );
}

/** Text that stays on the screen while the scene behind it changes. */
function Chapter({ at, isFlat, length, isHigh, children }: { at: (element: HTMLElement | null) => void; isFlat: boolean; length: string; isHigh?: boolean; children: ReactNode }) {
  if (isFlat) return <section ref={at} data-theme="dark" className={`border-t border-line bg-ground py-20 lg:py-28 ${side}`}>{children}</section>;
  return (
    <section ref={at} data-theme="dark" className={`relative ${length} motion-reduce:h-svh`}>
      <div className={`sticky top-0 flex h-svh flex-col justify-end pb-[clamp(1.5rem,7vh,5rem)] ${isHigh ? "lg:justify-start lg:pt-[clamp(3rem,11vh,7rem)]" : "lg:justify-center lg:pb-0"} ${side}`}>
        <div className={shade}>{children}</div>
      </div>
    </section>
  );
}

/** The last part of the page, where everything becomes the star again. */
export function Finale({ story: { chapter, isFlat } }: { story: StoryState }) {
  return (
    <section ref={chapter(5)} data-theme="dark" className={`relative flex flex-col justify-center ${side} ${isFlat ? "border-t border-line bg-ground py-24 lg:py-32" : "min-h-svh max-lg:justify-end max-lg:pb-14"}`}>
      <div className={isFlat ? "" : shade}>
        <h2 className="display max-w-[9ch] text-[clamp(min(13.9vw,3.3rem),7.2vw,7.6rem)] leading-[0.95] sm:max-lg:text-[5rem]">Start with one number</h2>
        <p className={`${text} max-w-[36ch]`}>Send it now, and the next one in a second. From then on, you can ask.</p>
        <div className="mt-8 flex flex-wrap gap-3">
          <EnterButton size="large">Create a free database</EnterButton>
          <LinkButton to="/docs" look="quiet" size="large">Read the docs</LinkButton>
        </div>
      </div>
    </section>
  );
}
