import { useEffect, useRef, useState } from "react";
import {
  Link,
  NavLink,
  Outlet,
  useLocation,
  useNavigate,
  useOutletContext,
  useParams,
} from "react-router";
import {
  call,
  get,
  messageOf,
  type Database,
  type Metric,
  type User,
} from "../lib/api.ts";
import { moment } from "../lib/format.ts";
import { say } from "../lib/say.ts";
import { useResource, useTheme, type Resource } from "../lib/hooks.ts";
import {
  Button,
  Dialog,
  IconButton,
  Menu,
  menuItem,
  Problem,
  StateLabel,
  states,
} from "../ui/basics.tsx";
import { Icon, Logo, Wordmark, type IconName } from "../ui/icons.tsx";
import { NotFound } from "../pages/not-found.tsx";
import { isImporting, stopAll } from "../import/jobs.ts";
import { NewDatabaseDialog } from "./new-database.tsx";
import { Palette } from "./palette.tsx";
import { RunningImports } from "./running-imports.tsx";
import { TourButton, TourGuide } from "../ui/tour.tsx";
import { useSession } from "../lib/session.tsx";

export const PAGES: [path: string, name: string, icon: IconName][] = [
  ["", "Overview", "overview"],
  ["explore", "Explore", "explore"],
  ["dashboards", "Dashboards", "dashboards"],
  ["alerts", "Alerts", "bell"],
  ["data", "Data", "data"],
  ["query", "Query", "query"],
  ["connect", "Connect", "connect"],
  ["activity", "Activity", "clock"],
  ["settings", "Settings", "settings"],
];

type ShellContext = { databases: Resource<Database[]>; openNew: () => void };
export const useShell = () => useOutletContext<ShellContext>();

/** The sidebar, and everything that can be reached from anywhere. */
export function Shell({ user }: { user: User }) {
  const { id } = useParams();
  const databases = useResource(
    "databases",
    (signal) => get<Database[]>("/databases", signal),
    4000,
  );
  const [isNewOpen, setNewOpen] = useState(false);
  const [isPaletteOpen, setPaletteOpen] = useState(false);
  const [theme, toggleTheme] = useTheme();
  const current = databases.data?.find((database) => database.id === id);

  useEffect(() => {
    const press = (event: KeyboardEvent) => {
      if (event.key.toLowerCase() === "k" && (event.metaKey || event.ctrlKey))
        (event.preventDefault(), setPaletteOpen((isOpen) => !isOpen));
    };
    addEventListener("keydown", press);
    return () => removeEventListener("keydown", press);
  }, []);

  // On a phone, the pages are a row that is wider than the screen. The one that is open should be in it.
  const pages = useRef<HTMLElement>(null);
  const { pathname } = useLocation();
  const isLoaded = Boolean(current);
  useEffect(() => {
    const row = pages.current, open = row?.querySelector<HTMLElement>("[aria-current=page]");
    if (row && open) row.scrollLeft = open.offsetLeft - row.offsetLeft - (row.clientWidth - open.offsetWidth) / 2;
  }, [pathname, isLoaded]);

  // Another page comes without the browser loading one, so that nothing says it.
  const last = useRef(pathname);
  useEffect(() => {
    if (last.current === pathname) return;
    last.current = pathname;
    const timer = setTimeout(() => say(document.title), 300);
    return () => clearTimeout(timer);
  }, [pathname]);

  const switchTheme = () => {
    toggleTheme();
    say(theme === "dark" ? "Light colors" : "Dark colors");
  };
  const openNew = () => setNewOpen(true);
  const signOut = async () => {
    if (
      isImporting() &&
      !confirm("An import is still running. Sign out and stop it?")
    )
      return;
    stopAll();
    await call("DELETE", "/session").catch(() => {});
    location.href = "/";
  };

  return (
    <TourGuide>
      <a
        href="#content"
        className="sr-only z-40 rounded-md bg-button text-on-button focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:px-4 focus:py-2"
      >
        Skip to the page
      </a>
      <div className="min-h-svh lg:grid lg:grid-cols-[15.5rem_minmax(0,1fr)]">
        <aside aria-label="Console" className="z-20 grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-2 border-b border-line bg-surface px-3 pt-2.5 lg:sticky lg:top-0 lg:h-svh lg:grid-cols-[minmax(0,1fr)_auto] lg:grid-rows-[auto_auto_minmax(0,1fr)_auto_auto] lg:gap-y-3 lg:border-r lg:border-b-0 lg:pt-4">
          <Link
            to="/app"
            aria-label="All databases"
            className="justify-self-start rounded-md lg:px-2"
          >
            <span className="max-lg:hidden">
              <Wordmark />
            </span>
            <span className="lg:hidden">
              <Logo size={20} />
            </span>
          </Link>
          <div className="min-w-0 lg:col-span-full lg:row-start-2">
            <Menu
              label="Choose a database"
              button={
                <span className="flex h-10 items-center gap-2.5 rounded-md border border-line-strong px-3 hover:bg-sunken lg:h-11">
                  <span
                    className={`size-2 shrink-0 rounded-full ${current ? { running: "bg-good", starting: "bg-warning breathing", restoring: "bg-warning breathing", stopped: "bg-faint", failed: "bg-danger" }[current.state] : "bg-line-strong"}`}
                  />
                  <span className="min-w-0 flex-1 truncate text-sm font-semibold">
                    {current?.name ?? "All databases"}
                  </span>
                  <Icon name="down" size={16} className="shrink-0 text-faint" />
                </span>
              }
            >
              <div className="w-64 max-w-[70vw]">
                {databases.data?.map((database) => (
                  <Link
                    key={database.id}
                    to={`/app/${database.id}`}
                    aria-current={database.id === id || undefined}
                    className={menuItem}
                  >
                    <span className="min-w-0 flex-1 truncate">
                      {database.name}
                    </span>
                    {database.id === id && (
                      <Icon
                        name="check"
                        size={16}
                        className="shrink-0 text-accent"
                      />
                    )}
                  </Link>
                ))}
                {Boolean(databases.data?.length) && (
                  <div className="my-1 border-t border-line" />
                )}
                <Link to="/app" className={menuItem}>
                  All databases
                </Link>
                <button type="button" className={menuItem} onClick={openNew}>
                  <Icon name="plus" size={16} />
                  New database
                </button>
              </div>
            </Menu>
          </div>
          <div className="flex items-center lg:col-start-2 lg:row-start-1">
            <IconButton
              icon="search"
              label={`Search and jump (${/Mac|iPhone|iPad/.test(navigator.platform) ? "⌘" : "Ctrl "}K)`}
              onClick={() => setPaletteOpen(true)}
            />
            <span className="lg:hidden">
              <Account
                user={user}
                theme={theme}
                toggleTheme={switchTheme}
                signOut={signOut}
                side="below"
              />
            </span>
          </div>

          <nav
            ref={pages}
            aria-label="Database"
            className="scroll-x col-span-full flex min-h-2.5 gap-0.5 py-2 lg:row-start-3 lg:flex-col lg:self-start lg:py-0"
          >
            {id &&
              current &&
              PAGES.map(([path, name, icon]) => (
                <NavLink
                  key={path}
                  end={!path}
                  to={`/app/${id}${path && `/${path}`}`}
                  className={({ isActive }) =>
                    `flex h-9 shrink-0 items-center gap-2.5 rounded-md px-2 text-[13px] font-semibold transition-colors max-lg:flex-1 max-lg:justify-center lg:px-2.5 lg:text-sm ${isActive ? "bg-accent-soft text-accent" : "text-muted hover:bg-sunken hover:text-ink"}`
                  }
                >
                  <Icon name={icon} className="shrink-0 max-sm:hidden" />
                  {name}
                </NavLink>
              ))}
          </nav>

          <RunningImports current={id} />

          <div className="col-span-full -mx-3 hidden border-t border-line p-3 lg:row-start-5 lg:block">
            <TourButton className={`${menuItem} text-muted`} />
            <Link to="/docs" className={`${menuItem} text-muted`}>
              <Icon name="book" />
              Docs
            </Link>
            <Account
              user={user}
              theme={theme}
              toggleTheme={switchTheme}
              signOut={signOut}
              side="above"
            />
          </div>
        </aside>

        <main id="content" tabIndex={-1} className="min-w-0 outline-none">
          {Boolean(databases.error) && databases.data && (
            <div className="px-5 pt-5 sm:px-8">
              <Problem>
                {messageOf(databases.error)} What you see may be old.
              </Problem>
            </div>
          )}
          <Outlet context={{ databases, openNew } satisfies ShellContext} />
        </main>
        <NewDatabaseDialog
          isOpen={isNewOpen}
          onClose={() => setNewOpen(false)}
          onCreated={databases.reload}
        />
        <Palette
          isOpen={isPaletteOpen}
          onClose={() => setPaletteOpen(false)}
          databases={databases.data ?? []}
          current={current}
          openNew={openNew}
          toggleTheme={switchTheme}
        />
      </div>
    </TourGuide>
  );
}

/** Which plan somebody has, small, beside their name. */
function PlanBadge() {
  const plan = useSession().data?.plan;
  if (!plan) return null;
  return (
    <span className={`rounded-full px-2 py-0.5 text-[11px] font-semibold tracking-wide uppercase ${plan === "pro" ? "bg-accent text-ground" : "bg-sunken text-muted"}`}>
      {plan}
    </span>
  );
}

function Account({
  user,
  theme,
  toggleTheme,
  signOut,
  side,
}: {
  user: User;
  theme: "light" | "dark";
  toggleTheme: () => void;
  signOut: () => void;
  side: "above" | "below";
}) {
  return (
    <Menu
      label="Your account"
      side={side}
      align={side === "above" ? "left" : "right"}
      button={
        <span
          className={
            side === "above"
              ? `${menuItem} h-11`
              : "grid size-9 place-items-center"
          }
        >
          {user.avatar_url ? (
            <img
              src={user.avatar_url}
              alt=""
              className="size-6 shrink-0 rounded-full bg-sunken"
            />
          ) : (
            <span className="grid size-6 shrink-0 place-items-center rounded-full bg-accent-soft text-[11px] font-bold text-accent uppercase">
              {user.login[0]}
            </span>
          )}
          {side === "above" && (
            <span className="min-w-0 flex-1 truncate">
              {user.name ?? user.login}
            </span>
          )}
        </span>
      }
    >
      <div className="px-2.5 py-2 text-[13px] text-muted">
        Signed in as <b className="font-semibold text-ink">{user.login}</b>
      </div>
      <Link to="/app/account" className={menuItem}>
        <Icon name="settings" />
        Account
      </Link>
      <Link to="/app/billing" className={menuItem}>
        <Icon name="key" />
        <span className="flex-1">Plan and billing</span>
        <PlanBadge />
      </Link>
      <button type="button" className={menuItem} onClick={toggleTheme}>
        <Icon name={theme === "dark" ? "sun" : "moon"} />
        {theme === "dark" ? "Light colors" : "Dark colors"}
      </button>
      {side === "below" && <TourButton className={menuItem} />}
      {side === "below" && (
        <Link to="/docs" className={menuItem}>
          <Icon name="book" />
          Docs
        </Link>
      )}
      <button type="button" className={menuItem} onClick={signOut}>
        <Icon name="out" />
        Sign out
      </button>
    </Menu>
  );
}

type Found = { metrics: Metric[]; has_more: boolean };
type FrameContext = ShellContext & {
  database: Database;
  metrics: Resource<Found>;
};
export const useDatabase = () => useOutletContext<FrameContext>();

/** Loads what all pages of a database need. A new database starts with nothing from the one before. */
export function DatabaseFrame() {
  const shell = useShell();
  const { id } = useParams();
  const database = shell.databases.data?.find((database) => database.id === id);
  if (!database) {
    if (!shell.databases.data)
      return shell.databases.error ? (
        <div className="p-8">
          <Problem onRetry={shell.databases.reload}>
            {messageOf(shell.databases.error)}
          </Problem>
        </div>
      ) : (
        <Page>
          <Waiting />
        </Page>
      );
    return <NotFound home="/app" name="list of databases" />;
  }
  return <Loaded key={database.id} shell={shell} database={database} />;
}

function Loaded({
  shell,
  database,
}: {
  shell: ShellContext;
  database: Database;
}) {
  const metrics = useResource(
    database.state === "running" ? "metrics" : null,
    (signal) => get<Found>(`/databases/${database.id}/metrics`, signal),
    10_000,
  );
  // The first points of an empty database should appear at once, not with the next full look.
  const count = database.stats?.metrics;
  useEffect(() => {
    if (count) metrics.reload();
  }, [count, metrics.reload]);
  const state = useRef(database.state);
  useEffect(() => {
    if (state.current === database.state) return;
    state.current = database.state;
    say(`${database.name}: ${states[database.state][0]}`);
  }, [database.name, database.state]);
  return (
    <>
      {database.loss && database.state !== "restoring" && (
        <LossNote database={database} onClosed={shell.databases.reload} />
      )}
      <Outlet
        context={{ ...shell, database, metrics } satisfies FrameContext}
      />
    </>
  );
}

/** Says once that points are missing, until its owner closes it. */
function LossNote({
  database: { id, loss },
  onClosed,
}: {
  database: Database;
  onClosed: () => void;
}) {
  const [error, setError] = useState<unknown>();
  const close = () =>
    call("POST", `/databases/${id}/loss-seen`).then(() => (say("Closed"), onClosed()), setError);
  return (
    <div className="mx-auto max-w-[1180px] px-5 pt-5 sm:px-8">
      <div
        role="status"
        className="flex items-start gap-3 rounded-md border border-line bg-surface px-4 py-3 text-sm"
      >
        <Icon name="warning" className="mt-0.5 shrink-0 text-warning" />
        <p className="min-w-0 flex-1">
          The server lost the data of this database, and noticed it on{" "}
          {moment(loss!.at)}.{" "}
          {loss!.restored_from === null
            ? "It started again without its old points. New ones are stored as always."
            : `It was restored from its backup of ${moment(loss!.restored_from)}. Points that were written after that are missing, and those that were deleted after it are back.`}
          {loss!.newer_backup !== null &&
            ` There is a newer backup, of ${moment(loss!.newer_backup)}, but it couldn't be read.`}
          {Boolean(error) && ` ${messageOf(error)}`}
        </p>
        <button
          type="button"
          className="shrink-0 font-semibold underline underline-offset-2"
          onClick={close}
        >
          Close
        </button>
      </div>
    </div>
  );
}

/** What can be said about the backup from before something went wrong. Nobody but the people who run it can restore it. */
const keptBackup = (at: number) =>
  `Its backup of ${moment(at)}, from before that, is kept until the database is whole again. The people who run this console can put it back, but everything written after it would be gone then.`;

/** Says that points of a running database can be missing, for as long as that is so. */
export function DamageNote({ database: { damage, kept_backup } }: { database: Database }) {
  if (!damage) return null;
  return (
    <section
      aria-labelledby="damage"
      className="mb-6 max-w-3xl rounded-xl border border-line bg-surface p-5 text-sm sm:p-6"
    >
      <h2 id="damage" className="title flex items-center gap-2.5 text-base">
        <Icon name="warning" className="shrink-0 text-warning" />
        Points may be missing
      </h2>
      <p className="mt-2 text-muted">
        Some of what this database stored can't be read anymore. That was
        noticed on {moment(damage.since)}. Programs can write and ask as
        always, and answers have every point that is left.
      </p>
      {kept_backup !== null && (
        <p className="mt-2 text-muted">{keptBackup(kept_backup)}</p>
      )}
    </section>
  );
}

/** The top of a page, with the name of the page and what can be done on it. */
export function PageHeader({
  title,
  children,
}: {
  title: React.ReactNode;
  children?: React.ReactNode;
}) {
  return (
    <header className="mb-7 flex min-h-9.5 flex-wrap items-center justify-between gap-x-6 gap-y-3">
      <h1 className="display-small text-[1.75rem]">{title}</h1>
      {children && (
        <div className="flex flex-wrap items-center gap-2">{children}</div>
      )}
    </header>
  );
}

export const Page = ({
  children,
  className = "",
}: {
  children: React.ReactNode;
  className?: string;
}) => (
  <div
    className={`mx-auto w-full max-w-[1180px] px-5 pt-7 pb-16 sm:px-8 lg:pt-9 ${className}`}
  >
    {children}
  </div>
);

/** Stands where something will be. It only appears if that takes a while, so fast answers don't flicker. */
export const Waiting = ({ rows = 3 }: { rows?: number }) => (
  <div
    role="status"
    aria-label="Loading"
    className="arrive"
    style={{ animationDelay: "300ms" }}
  >
    <div className="breathing mb-9 h-8 w-52 rounded-md bg-line" />
    <div className="breathing divide-y divide-line rounded-xl border border-line bg-surface">
      {Array.from({ length: rows }, (_, row) => (
        <div key={row} className="flex h-[5.25rem] items-center px-6">
          <div
            className="h-4 rounded bg-line"
            style={{ width: `${44 - row * 9}%` }}
          />
        </div>
      ))}
    </div>
  </div>
);

/** The lines of a chart that isn't there yet, as high as the chart will be. */
export const ChartSpace = ({ height }: { height: number }) => (
  <div
    role="status"
    aria-label="Loading"
    className="arrive"
    style={{ height, animationDelay: "300ms" }}
  >
    <div className="breathing flex h-full flex-col justify-between pt-14 pb-8">
      {Array.from({ length: 5 }, (_, line) => (
        <div key={line} className="border-t border-line" />
      ))}
    </div>
  </div>
);

/** Its files are missing, and it waits for its backup. */
function Restoring({
  database,
  onStarted,
}: {
  database: Database;
  onStarted: () => void;
}) {
  const [isAsking, setAsking] = useState(false);
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const startEmpty = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await call("POST", `/databases/${database.id}/start-empty`);
      setAsking(false);
    } catch (error) {
      setError(error);
    }
    onStarted();
    setBusy(false);
  };
  return (
    <section className="max-w-xl rounded-xl border border-line bg-surface p-7">
      <StateLabel state={database.state} />
      <h2 className="title mt-3 text-xl">
        {database.problem
          ? "The database waits for its backup"
          : "The database is being restored"}
      </h2>
      <p className="mt-2 text-muted">
        The server lost its data, so its last backup is put in its place.
        Programs can't write or ask until then.
      </p>
      <p className="mt-2 text-muted">
        {database.problem ?? "It starts by itself as soon as that is done."}
      </p>
      {database.problem && (
        <Button look="quiet" className="mt-6" onClick={() => setAsking(true)}>
          Start empty…
        </Button>
      )}
      <Dialog
        title="Start without the old data?"
        isOpen={isAsking}
        onClose={() => setAsking(false)}
      >
        <p className="text-muted">
          <b className="text-ink">{database.name}</b> starts at once, without
          any of its old points. Programs can write and ask again.
        </p>
        <p className="mt-3 text-muted">
          The console stops waiting for the backup. It isn't deleted now, but
          backups are only kept for about a week. The people who run this
          console can put it back until then, and it would replace what you
          write from now on.
        </p>
        {Boolean(error) && (
          <div className="mt-4">
            <Problem>{messageOf(error)}</Problem>
          </div>
        )}
        <div className="mt-6 flex justify-end gap-2">
          <Button look="quiet" onClick={() => setAsking(false)}>
            Keep waiting
          </Button>
          <Button isBusy={isBusy} onClick={startEmpty}>
            {isBusy ? "Starting…" : "Start empty"}
          </Button>
        </div>
      </Dialog>
    </section>
  );
}

/** Shown instead of a page that needs a running database. */
export function NotRunning({
  database,
  onStarted,
}: {
  database: Database;
  onStarted: () => void;
}) {
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const navigate = useNavigate();
  if (database.state === "restoring")
    return <Restoring database={database} onStarted={onStarted} />;
  const start = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await call("POST", `/databases/${database.id}/start`);
    } catch (error) {
      setError(error);
    }
    onStarted();
    setBusy(false);
  };
  return (
    <section className="max-w-xl rounded-xl border border-line bg-surface p-7">
      <StateLabel state={database.state} />
      <h2 className="title mt-3 text-xl">
        {database.state === "starting"
          ? "The database is starting"
          : database.state === "failed"
            ? "The database isn't running"
            : "The database is stopped"}
      </h2>
      <p className="mt-2 text-muted">
        {database.state === "starting"
          ? "This takes a moment."
          : (database.problem ??
            "Its data is kept. Programs can't write or ask until it is started again.")}
      </p>
      {database.state === "failed" && (
        <p className="mt-2 text-muted">
          {database.failed_since !== null &&
            `It hasn't worked since ${moment(database.failed_since)}. `}
          Programs get an error until it runs again. What they send meanwhile
          isn't kept, so they have to send it again.
        </p>
      )}
      {database.state === "failed" && database.kept_backup !== null && (
        <p className="mt-2 text-muted">{keptBackup(database.kept_backup)}</p>
      )}
      {Boolean(error) && (
        <div className="mt-4">
          <Problem>{messageOf(error)}</Problem>
        </div>
      )}
      {database.state !== "starting" && (
        <div className="mt-6 flex gap-2">
          <Button icon="play" isBusy={isBusy} onClick={start}>
            {isBusy
              ? "Starting…"
              : database.state === "failed"
                ? "Try now"
                : "Start it"}
          </Button>
          <Button
            look="quiet"
            onClick={() => navigate(`/app/${database.id}/settings`)}
          >
            Settings
          </Button>
        </div>
      )}
    </section>
  );
}
