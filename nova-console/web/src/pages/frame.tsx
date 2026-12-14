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

export function PublicFooter() {
  const [theme, toggle] = useTheme();
  const link = "hover:text-ink";
  return (
    <footer className="border-t border-line text-sm text-muted">
      <div className="mx-auto flex max-w-[1200px] flex-wrap items-center gap-x-8 gap-y-5 px-5 py-9 sm:px-8 lg:px-12">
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
