import type { ReactNode } from "react";
import { Link, NavLink } from "react-router";
import { useTheme } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { LinkButton } from "../ui/basics.tsx";
import { GithubMark, Icon, Logo, Wordmark } from "../ui/icons.tsx";

export const REPOSITORY = "https://github.com/adelekecode/Nova";

/** The way into the console, whoever asks. */
export function EnterButton({ size = "normal", children }: { size?: "small" | "normal" | "large"; children?: ReactNode }) {
  const { data } = useSession();
  return data?.user
    ? <LinkButton to="/app" size={size}>{size === "small" ? "Console" : "Open the console"}</LinkButton>
    : <LinkButton to="/signin" size={size}>{children ?? <><GithubMark size={16} />Sign in</>}</LinkButton>;
}

/** What every public page has at its top. */
export function PublicHeader() {
  const link = "rounded-md px-2 py-1.5 text-sm font-semibold text-muted transition-colors hover:text-ink aria-[current=page]:text-ink sm:px-3";
  return (
    <header className="flex items-center gap-1 px-5 py-4 sm:gap-2 sm:px-8 lg:px-12">
      <Link to="/" aria-label="Nova, first page" className="mr-auto rounded"><Wordmark /></Link>
      <nav aria-label="Pages" className="flex items-center gap-1 sm:gap-2">
        <NavLink to="/docs" className={link}>Docs</NavLink>
        <a href={REPOSITORY} className={`${link} mr-1 sm:mr-2`}>GitHub</a>
        <EnterButton size="small" />
      </nav>
    </header>
  );
}

const LETTERS = ["N", "O", "V", "A"];
/** Layers behind each letter's face, which give it its depth. */
const DEPTH = 14;

/** NOVA in large letters with depth, faintly behind the footer. Only to look at. */
function FooterMark() {
  return (
    <div
      aria-hidden
      className="footer-mark pointer-events-none absolute inset-0 overflow-hidden opacity-[0.26] select-none dark:opacity-[0.09] [mask-image:linear-gradient(to_right,transparent,black_18%,black_82%,transparent)]"
    >
      <div className="footer-mark-tilt absolute inset-x-0 top-1/2 flex -translate-y-1/2 justify-center">
        <div className="footer-mark-sway display flex text-[clamp(8rem,24vw,22rem)] leading-[0.82] tracking-normal">
          {LETTERS.map((letter, index) => (
            <span key={letter} className="footer-mark-letter not-first:-ml-[0.03em]" style={{ animationDelay: `${index * -0.9}s` }}>
              {Array.from({ length: DEPTH }, (_, layer) => (
                <span
                  key={layer}
                  className="absolute inset-0"
                  style={{
                    transform: `translateZ(${-(layer + 1) * 3}px)`,
                    color: `color-mix(in oklab, var(--mark-side) ${Math.round(70 - (layer * 55) / DEPTH)}%, var(--mark-deep))`,
                  }}
                >
                  {letter}
                </span>
              ))}
              <span className="footer-mark-face" style={{ ["--x" as string]: `${index * 33.3}%` }}>{letter}</span>
            </span>
          ))}
        </div>
      </div>
    </div>
  );
}

export function PublicFooter() {
  const [theme, toggle] = useTheme();
  const link = "hover:text-ink";
  return (
    <footer className="relative overflow-hidden border-t border-line text-sm text-muted">
      <FooterMark />
      <div className="relative mx-auto flex max-w-[1200px] flex-wrap items-center gap-x-8 gap-y-5 px-5 py-9 sm:px-8 lg:px-12">
        <span className="flex items-center gap-3"><Logo size={16} />Open source under the MIT License</span>
        <nav aria-label="More pages" className="flex flex-wrap gap-x-6 gap-y-2 font-semibold sm:ml-auto">
          <Link to="/docs" className={link}>Docs</Link>
          <Link to="/docs/benchmarks" className={link}>Benchmarks</Link>
          <a href={REPOSITORY} className={link}>GitHub</a>
          <a href={`${REPOSITORY}/blob/main/ROADMAP.md`} className={link}>Roadmap</a>
          <a href={`${REPOSITORY}/blob/main/SECURITY.md`} className={link}>Security</a>
        </nav>
        <button type="button" onClick={toggle} className="-mx-2 inline-flex items-center gap-2 rounded-md px-2 py-1 font-semibold hover:bg-sunken hover:text-ink">
          <Icon name={theme === "dark" ? "sun" : "moon"} size={16} />{theme === "dark" ? "Light" : "Dark"}
        </button>
      </div>
    </footer>
  );
}
