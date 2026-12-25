import { useEffect, useRef, useState, type ReactNode } from "react";
import { Link, NavLink, Outlet, useLocation, useSearchParams } from "react-router";
import { ApiError, call, get, messageOf } from "../lib/api.ts";
import { useResource, useTheme } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { IconButton, Menu, menuItem, OutsideButton, Problem, useModal } from "../ui/basics.tsx";
import { GithubMark, Icon, Logo, Wordmark, type IconName } from "../ui/icons.tsx";
import { concernsOf, type AdminSession, type Overview } from "./data.ts";

const PAGES: [path: string, name: string, icon: IconName][] = [
  ["/", "Overview", "overview"],
  ["/databases", "Databases", "data"],
  ["/people", "People", "people"],
  ["/activity", "Activity", "clock"],
  ["/server", "Server", "settings"],
];

/** Who is signed in to the admin site. That has nothing to do with who is signed in to the console. */
export function AdminShell() {
  const { data, error, reload } = useResource("session", (signal) => get<AdminSession>("/admin/session", signal), 60_000);
  if (data?.admin) return <Dashboard admin={data.admin} website={data.website} />;
  if (data) return <SignIn canSignIn={data.can_sign_in} />;
  if (!error) return null;
  return (
    <Door>
      {error instanceof ApiError && error.status === 404 ? (
        <Problem>This server has no admin site. Set <code className="font-mono text-[13px]">ADMIN_GITHUB_IDS</code> and <code className="font-mono text-[13px]">ADMIN_URL</code>, and start it again.</Problem>
      ) : (
        <Problem onRetry={reload}>{messageOf(error)}</Problem>
      )}
    </Door>
  );
}

type Admin = NonNullable<AdminSession["admin"]>;
type SideProps = { admin: Admin; website: string | null; concerns: number | undefined };

const SMALL = "nova-admin-sidebar";
const wasSmall = () => {
  try { return localStorage.getItem(SMALL) === "small"; } catch { return false; }
};

function Dashboard({ admin, website }: { admin: Admin; website: string | null }) {
  const { pathname } = useLocation();
  const [isSmall, setSmall] = useState(wasSmall);
  const [isOpen, setOpen] = useState(false);
  const drawer = useRef<HTMLDialogElement>(null);
  useModal(drawer, isOpen);
  useEffect(() => (scrollTo(0, 0), setOpen(false)), [pathname]);
  // Shows on every page that something needs a look.
  const overview = useResource("concerns", (signal) => get<Overview>("/admin/overview?range=24h", signal), 60_000);
  const side = { admin, website, concerns: overview.data && concernsOf(overview.data).length };
  const toggle = () => {
    setSmall(!isSmall);
    try { localStorage.setItem(SMALL, isSmall ? "wide" : "small"); } catch { /* The choice then lasts until the page is closed. */ }
  };
  return (
    // Everything here is rounder than at the console, also the buttons and fields that both have.
    <div className="min-h-svh [--radius-md:0.75rem] lg:flex">
      <a href="#content" className="sr-only z-40 rounded-md bg-button text-on-button focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:px-4 focus:py-2">Skip to the page</a>
      <aside aria-label="Admin" className={`sticky top-0 z-20 hidden h-svh shrink-0 border-r border-line bg-surface transition-[width] duration-200 lg:block ${isSmall ? "w-20" : "w-76"}`}>
        <Side {...side} isSmall={isSmall} button={<IconButton icon="sidebar" label={isSmall ? "Wide menu" : "Narrow menu"} aria-expanded={!isSmall} onClick={toggle} />} />
      </aside>
      <header className="sticky top-0 z-20 flex h-16 items-center gap-3 border-b border-line bg-surface/95 px-4 backdrop-blur lg:hidden">
        <IconButton icon="menu" label="Menu" onClick={() => setOpen(true)} />
        <Link to="/" aria-label="Nova Admin"><Wordmark /></Link>
      </header>
      <dialog ref={drawer} aria-label="Menu" onClose={() => setOpen(false)} onClick={(event) => event.target === drawer.current && setOpen(false)} className="m-0 h-svh max-h-none w-76 max-w-[85vw] border-r border-line bg-surface p-0">
        {isOpen && <Side {...side} isSmall={false} button={<IconButton icon="close" label="Close the menu" onClick={() => setOpen(false)} />} />}
      </dialog>
      <main id="content" tabIndex={-1} className="min-w-0 flex-1 outline-none"><Outlet /></main>
    </div>
  );
}

const itemShape = (isSmall: boolean) => `relative flex h-11 items-center gap-3 rounded-2xl text-sm font-semibold transition-colors ${isSmall ? "w-11 justify-center" : "px-4"}`;
const quietItem = "text-muted hover:bg-sunken hover:text-ink";

function Side({ admin: { login, avatar_url }, website, concerns, isSmall, button }: SideProps & { isSmall: boolean; button: ReactNode }) {
  const hidden = isSmall ? "sr-only" : "";
  return (
    <div className="flex h-full flex-col">
      <div className={`flex shrink-0 flex-col gap-4 py-4 ${isSmall ? "items-center px-4" : "px-6"}`}>
        <div className={`flex items-center justify-between gap-4 ${isSmall ? "flex-col gap-3" : ""}`}>
          <Link to="/" aria-label="Nova Admin" className="py-1.5">{isSmall ? <Logo size={20} /> : <Wordmark />}</Link>
          {button}
        </div>
        {!isSmall && (
          <div className="rounded-2xl border border-line bg-ground px-3.5 py-3 text-xs">
            <p className="flex items-center gap-2 font-bold"><span className={`size-2 rounded-full ${concerns === undefined ? "bg-faint" : concerns ? "bg-warning" : "bg-good"}`} />Admin</p>
            <p className="mt-1 font-semibold text-muted">{concerns === undefined ? "Everything on this server" : concerns ? `${concerns} ${concerns === 1 ? "thing needs" : "things need"} you` : "Nothing needs you"}</p>
          </div>
        )}
      </div>
      <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
        <nav aria-label="Pages" className={`flex flex-col gap-1.5 px-3 py-3 ${isSmall ? "items-center" : ""}`}>
          {PAGES.map(([path, name, icon]) => (
            <NavLink key={path} end={path === "/"} to={path} title={isSmall ? name : undefined} className={({ isActive }) => `${itemShape(isSmall)} ${isActive ? "bg-accent-soft text-accent" : quietItem}`}>
              <Icon name={icon} /><span className={hidden}>{name}</span>
              {path === "/" && Boolean(concerns) && (
                <span className={isSmall ? "absolute top-2 right-2 size-2 rounded-full bg-warning" : "figures ml-auto min-w-5 rounded-full bg-button px-1.5 py-0.5 text-center text-[11px] leading-4 font-bold text-on-button"}><span className={hidden}>{concerns}<span className="sr-only"> need you</span></span></span>
              )}
            </NavLink>
          ))}
        </nav>
        {website && (
          <nav aria-label="Elsewhere" className={`mt-auto flex flex-col gap-1.5 border-t border-line px-3 py-3 ${isSmall ? "items-center" : ""}`}>
            <p className={`px-4 text-xs font-bold text-faint ${hidden}`}>Elsewhere</p>
            {([["app", "Console", "data"], ["docs", "Docs", "book"]] as const).map(([path, name, icon]) => (
              <a key={path} href={`${website}/${path}`} target="_blank" rel="noreferrer" title={isSmall ? name : undefined} className={`${itemShape(isSmall)} ${quietItem}`}>
                <Icon name={icon} /><span className={hidden}>{name}</span>{!isSmall && <Icon name="outside" size={14} className="ml-auto text-faint" />}
              </a>
            ))}
          </nav>
        )}
      </div>
      <div className="shrink-0 p-3">
        <Menu label={`${login}, account`} side="above" button={
          <span className={`flex items-center gap-3 rounded-2xl border border-line bg-ground transition-colors hover:bg-sunken ${isSmall ? "justify-center p-1.5" : "p-3"}`}>
            {avatar_url ? <img src={avatar_url} alt="" className="size-10 shrink-0 rounded-full bg-sunken" /> : <span className="grid size-10 shrink-0 place-items-center rounded-full bg-button text-sm font-bold text-on-button uppercase">{login[0]}</span>}
            {!isSmall && <span className="min-w-0 flex-1 leading-tight"><span className="block truncate text-sm font-semibold">{login}</span><span className="mt-1 block truncate text-xs text-muted">Signed in with GitHub</span></span>}
          </span>
        }>
          <AccountMenu />
        </Menu>
      </div>
    </div>
  );
}

function AccountMenu() {
  const [theme, toggleTheme] = useTheme();
  const other = theme === "dark" ? "Light colors" : "Dark colors";
  const signOut = async () => {
    await call("DELETE", "/admin/session").catch(() => {});
    location.href = "/";
  };
  return (
    <>
      <button type="button" className={menuItem} onClick={() => (toggleTheme(), say(other))}><Icon name={theme === "dark" ? "sun" : "moon"} />{other}</button>
      <button type="button" className={`${menuItem} text-danger!`} onClick={signOut}><Icon name="out" />Sign out</button>
    </>
  );
}

const Door = ({ children }: { children: ReactNode }) => (
  <main className="grid min-h-svh place-items-center px-5 py-10 [--radius-md:0.75rem]">
    <div className="w-full max-w-[27rem] rounded-[28px] border border-line bg-surface p-7 shadow-[0_14px_36px_rgb(17_20_43/0.04)] sm:p-9">
      <span className="flex items-center gap-2.5"><Wordmark /><span className="rounded-full bg-sunken px-2.5 py-1 text-xs font-bold text-muted">Admin</span></span>
      <div className="mt-8 space-y-4">{children}</div>
    </div>
  </main>
);

const problems = new Map([
  ["not-an-admin", "This GitHub account isn't an admin of this server. Sign in to the right one at GitHub first."],
  ["cancelled", "You cancelled signing in at GitHub."],
  ["expired", "That took too long, or was started in another window. Please try again."],
  ["failed", "GitHub didn't confirm who you are. Please try again."],
  ["not-set-up", "Signing in with GitHub isn't set up on this server yet."],
]);

function SignIn({ canSignIn }: { canSignIn: boolean }) {
  const [parameters] = useSearchParams();
  const problem = problems.get(canSignIn ? (parameters.get("error") ?? "") : "not-set-up");
  return (
    <Door>
      <h1 className="text-3xl font-bold tracking-tight">Sign in</h1>
      <p className="text-sm leading-6 font-medium text-muted">Only for the people who run this server.</p>
      {problem && <Problem>{problem}</Problem>}
      {canSignIn && <OutsideButton href="/auth/admin" size="large" className="w-full"><GithubMark size={20} />Continue with GitHub</OutsideButton>}
    </Door>
  );
}
