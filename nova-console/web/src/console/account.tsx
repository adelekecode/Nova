import { useState, type FormEvent } from "react";
import { Link, useSearchParams } from "react-router";
import { call, messageOf } from "../lib/api.ts";
import { count, plural } from "../lib/format.ts";
import { useTitle } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { Button, Dialog, Field, Problem } from "../ui/basics.tsx";
import { GithubMark, Icon, type IconName } from "../ui/icons.tsx";
import { Page, PageHeader, useShell } from "./shell.tsx";

/** What GitHub or the server answered when a deletion didn't happen. */
const REFUSALS: Record<string, string> = {
  expired: "That took too long, or was started in another window. Nothing was deleted. Please try again.",
  cancelled: "You cancelled at GitHub, so nothing was deleted.",
  failed: "GitHub didn't confirm who you are, or something went wrong. Nothing was deleted. Please try again.",
  "other-account": "GitHub confirmed a different account than this one. Nothing was deleted. Sign out of the other account at GitHub, then try again.",
  billing: "Your subscription couldn't be ended, so nothing was deleted and nothing more was charged. Please try again in a few minutes.",
};

/** Who is signed in, their plan, and how to delete everything. */
export function AccountPage() {
  useTitle("Account");
  const session = useSession().data!;
  const user = session.user!;
  const [parameters] = useSearchParams();
  const refusal = REFUSALS[parameters.get("deletion") ?? ""];
  const [isDeleting, setDeleting] = useState(false);
  return (
    <Page className="max-w-[860px]!">
      <PageHeader title="Account" />
      <section className="flex flex-wrap items-center gap-5 rounded-xl border border-line bg-surface p-5 sm:p-6">
        {user.avatar_url ? (
          <img src={user.avatar_url} alt="" className="size-16 rounded-full border border-line" />
        ) : (
          <span className="grid size-16 place-items-center rounded-full bg-sunken text-2xl font-semibold">{user.login[0]?.toUpperCase()}</span>
        )}
        <div className="min-w-0 flex-1">
          <h2 className="title truncate text-xl">{user.name ?? user.login}</h2>
          <p className="mt-1 flex items-center gap-1.5 text-sm text-muted"><GithubMark size={14} />{user.login}</p>
        </div>
        <Link to="/app/billing" className="flex items-center gap-2 rounded-md border border-line px-3.5 py-2 text-sm font-semibold hover:bg-sunken">
          <span className={`rounded-full px-2 py-0.5 text-[11px] tracking-wide uppercase ${session.plan === "pro" ? "bg-accent text-ground" : "bg-sunken text-muted"}`}>{session.plan}</span>
          Plan and billing
        </Link>
      </section>

      {refusal && (
        <div className="mt-6">
          <Problem>{refusal}</Problem>
        </div>
      )}

      <section aria-labelledby="danger" className="mt-10 rounded-xl border border-danger/40">
        <div className="flex flex-wrap items-center justify-between gap-4 p-5 sm:p-6">
          <div className="max-w-[52ch]">
            <h2 id="danger" className="title text-lg">Delete your account</h2>
            <p className="mt-1 text-sm text-muted">
              Removes your account and everything in it, ends your subscription, and takes back Nova's access to your GitHub account. This can't be undone.
            </p>
          </div>
          <Button look="danger" icon="trash" onClick={() => setDeleting(true)}>Delete account</Button>
        </div>
      </section>

      <Dialog title="Delete your account" isOpen={isDeleting} onClose={() => setDeleting(false)} isWide>
        <DeleteAccount login={user.login} isPaying={session.plan === "pro"} onCancel={() => setDeleting(false)} />
      </Dialog>
    </Page>
  );
}

function DeleteAccount({ login, isPaying, onCancel }: { login: string; isPaying: boolean; onCancel: () => void }) {
  const databases = useShell().databases.data ?? [];
  const points = databases.reduce((sum, { stats }) => sum + (stats?.points ?? 0), 0);
  const [typed, setTyped] = useState("");
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const confirm = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      // The server answers with the step at GitHub, which proves that it is you before anything is deleted.
      const { url } = await call<{ url: string }>("POST", "/account/deletion", { login: typed.trim() });
      location.href = url;
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };
  const gone: [IconName, string][] = [
    [
      "data",
      databases.length
        ? `${plural(databases.length, "database")} with ${count(points)} ${points === 1 ? "point" : "points"}, and their keys, dashboards and saved queries. Programs that write to them stop working at once.`
        : "Your account. You have no databases.",
    ],
    ["key", isPaying ? "Your Pro subscription ends now. Nothing more is charged, and the rest of this period isn't refunded." : "No subscription to end: you're on Free, so nothing is charged."],
    ["out", "Nova's access to your GitHub account. GitHub asks you to confirm, then forgets that Nova may read your name and email."],
    ["pause", "Backups of your databases, if there are any, are encrypted, and are deleted by themselves after about 8 days."],
  ];
  return (
    <form onSubmit={confirm}>
      <p className="text-muted">This is what happens, all at once:</p>
      <ul className="mt-4 space-y-3">
        {gone.map(([icon, text]) => (
          <li key={icon} className="flex gap-3 text-sm">
            <Icon name={icon} size={16} className="mt-0.5 shrink-0 text-danger" />
            <span>{text}</span>
          </li>
        ))}
      </ul>
      <div className="mt-6">
        <Field
          label={`Type your GitHub name, "${login}", to confirm`}
          value={typed}
          onChange={(event) => setTyped(event.target.value)}
          autoFocus
          autoComplete="off"
          spellCheck={false}
        />
      </div>
      {Boolean(error) && (
        <div className="mt-4">
          <Problem>{messageOf(error)}</Problem>
        </div>
      )}
      <div className="mt-6 flex flex-wrap items-center justify-end gap-2">
        <Button look="quiet" onClick={onCancel}>Keep my account</Button>
        <Button type="submit" look="danger" isBusy={isBusy} disabled={typed.trim().toLowerCase() !== login.toLowerCase()}>
          <GithubMark size={16} />Confirm with GitHub and delete
        </Button>
      </div>
    </form>
  );
}
