import { useEffect, type ReactNode } from "react";
import { NavLink, Outlet, useLocation, useSearchParams } from "react-router";
import { ApiError, call, get, messageOf } from "../lib/api.ts";
import { useResource, useTheme, type Resource } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { Button, IconButton, OutsideButton, Problem } from "../ui/basics.tsx";
import { GithubMark, Icon, Wordmark, type IconName } from "../ui/icons.tsx";
import type { AdminSession } from "./data.ts";

const PAGES: [path: string, name: string, icon: IconName][] = [
  ["/", "Overview", "overview"],
  ["/databases", "Databases", "data"],
  ["/people", "People", "people"],
  ["/activity", "Activity", "clock"],
  ["/server", "Server", "settings"],
];

const Mark = () => (
  <span className="flex items-center gap-2.5">
    <Wordmark />
    <span className="rounded-full bg-ink px-2 py-0.5 text-[11px] font-semibold tracking-wide text-ground uppercase">Admin</span>
  </span>
);

/** Who is signed in to the admin site. That has nothing to do with who is signed in to the console. */
export function AdminShell() {
  const session = useResource("session", (signal) => get<AdminSession>("/admin/session", signal), 60_000);
  const { data, error, reload } = session;
  const [theme, toggleTheme] = useTheme();
  const { pathname } = useLocation();
  useEffect(() => void scrollTo(0, 0), [pathname]);

  if (!data)
    return error ? (
      <Door>
        {error instanceof ApiError && error.status === 404 ? (
          <Problem>This server has no admin site. Set <code className="font-mono text-[13px]">ADMIN_GITHUB_IDS</code> and <code className="font-mono text-[13px]">ADMIN_URL</code>, and start it again.</Problem>
        ) : (
          <Problem onRetry={reload}>{messageOf(error)}</Problem>
        )}
      </Door>
    ) : null;
  if (!data.admin) return <SignIn canSignIn={data.can_sign_in} />;

  const signOut = async () => {
    await call("DELETE", "/admin/session").catch(() => {});
    location.href = "/";
  };
  const { login, avatar_url } = data.admin;
  return (
    <div className="min-h-svh lg:grid lg:grid-cols-[14rem_minmax(0,1fr)]">
      <a href="#content" className="sr-only z-40 rounded-md bg-button text-on-button focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:px-4 focus:py-2">Skip to the page</a>
      <aside aria-label="Admin" className="z-20 flex flex-wrap items-center gap-x-2 border-b border-line bg-surface px-3 pt-3 lg:sticky lg:top-0 lg:h-svh lg:flex-col lg:flex-nowrap lg:items-stretch lg:gap-y-5 lg:border-r lg:border-b-0 lg:pt-5">
        <div className="flex-1 lg:flex-none lg:px-2"><Mark /></div>
        <nav aria-label="Pages" className="scroll-x order-last flex w-full gap-0.5 py-2 lg:order-none lg:flex-1 lg:flex-col lg:py-0">
          {PAGES.map(([path, name, icon]) => (
            <NavLink key={path} end={path === "/"} to={path} className={({ isActive }) => `flex h-9 shrink-0 items-center gap-2.5 rounded-md px-2.5 text-[13px] font-semibold transition-colors max-lg:flex-1 max-lg:justify-center lg:text-sm ${isActive ? "bg-accent-soft text-accent" : "text-muted hover:bg-sunken hover:text-ink"}`}>
              <Icon name={icon} className="shrink-0 max-sm:hidden" />
              {name}
            </NavLink>
          ))}
        </nav>
        <div className="flex items-center gap-1 lg:-mx-3 lg:border-t lg:border-line lg:px-4 lg:py-3">
          <span className="flex min-w-0 flex-1 items-center gap-2 text-[13px] font-semibold max-sm:sr-only">
            {avatar_url && <img src={avatar_url} alt="" className="size-6 shrink-0 rounded-full bg-sunken" />}
            <span className="truncate">{login}</span>
          </span>
          <IconButton icon={theme === "dark" ? "sun" : "moon"} label={theme === "dark" ? "Light colors" : "Dark colors"} onClick={() => (toggleTheme(), say(theme === "dark" ? "Light colors" : "Dark colors"))} />
          <IconButton icon="out" label="Sign out of the admin site" onClick={signOut} />
        </div>
      </aside>
      <main id="content" tabIndex={-1} className="min-w-0 outline-none">
        <Outlet />
        {data.website && (
          <p className="px-5 pb-8 text-[13px] text-muted sm:px-8">
            Your own databases are in the <a href={`${data.website}/app`} target="_blank" rel="noreferrer" className="underline underline-offset-2 hover:text-ink">console</a>, where you sign in separately. Signing out of one leaves the other as it is.
          </p>
        )}
      </main>
    </div>
  );
}

const Door = ({ children }: { children: ReactNode }) => (
  <main className="grid min-h-svh place-items-center px-5 py-10">
    <div className="w-full max-w-[24rem]"><Mark /><div className="mt-8 space-y-4">{children}</div></div>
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
      <h1 className="display-small text-4xl">Sign in</h1>
      <p className="text-muted">Only for the people who run this server. If you use the console as well, you stay signed in there.</p>
      {problem && <Problem>{problem}</Problem>}
      {canSignIn && <OutsideButton href="/auth/admin" size="large" className="w-full"><GithubMark size={20} />Continue with GitHub</OutsideButton>}
    </Door>
  );
}

export function Page({ title, aside, children }: { title: string; aside?: ReactNode; children: ReactNode }) {
  useEffect(() => void (document.title = `${title} · Nova Admin`), [title]);
  return (
    <div className="mx-auto max-w-[1240px] px-5 pt-7 pb-10 sm:px-8">
      <div className="mb-6 flex flex-wrap items-center justify-between gap-3">
        <h1 className="display-small text-[28px]">{title}</h1>
        {aside}
      </div>
      {children}
    </div>
  );
}

/** Something that was loaded, or why it wasn't. Old data stays when a later attempt fails, and that is said. */
export function Loaded<T>({ resource, children }: { resource: Resource<T>; children: (data: T) => ReactNode }) {
  const { data, error, reload } = resource;
  // The session ended, or this account was taken off the list. Loading the page again shows how to sign in.
  const isOut = error instanceof ApiError && error.status === 401;
  useEffect(() => void (isOut && location.reload()), [isOut]);
  return (
    <>
      {Boolean(error) && !isOut && <div className="mb-5"><Problem onRetry={reload}>{messageOf(error)}{data !== undefined && " What you see may be old."}</Problem></div>}
      {data !== undefined ? children(data) : !error && <p role="status" className="py-16 text-center text-sm text-muted">Loading…</p>}
    </>
  );
}

export function More({ isBusy, onClick }: { isBusy: boolean; onClick: () => void }) {
  return <div className="mt-6"><Button look="quiet" isBusy={isBusy} onClick={onClick}>{isBusy ? "Loading…" : "Show older"}</Button></div>;
}
