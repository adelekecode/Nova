import { Link, Navigate, useSearchParams } from "react-router";
import { LightCurve } from "../charts/light-curve.tsx";
import { ApiError } from "../lib/api.ts";
import { useTitle } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { OutsideButton, Problem } from "../ui/basics.tsx";
import { GithubMark, Wordmark } from "../ui/icons.tsx";
import { REPOSITORY } from "./frame.tsx";

const problems = new Map([
  ["cancelled", "You cancelled signing in at GitHub. Nothing was shared."],
  ["expired", "That took too long, or was started in another window. Please try again."],
  ["failed", "GitHub didn't confirm who you are. Please try again."],
  ["not-set-up", "Signing in isn't set up on this server yet."],
]);

export function SignIn() {
  useTitle("Sign in");
  const [parameters] = useSearchParams();
  const { data: session, error, reload } = useSession();
  if (session?.user) return <Navigate to="/app" replace />;
  const isSetUp = session?.can_sign_in !== false;
  const reason = parameters.get("error") ?? "";
  // If signing in isn't set up, this is already explained in the place of the button.
  const problem = isSetUp || reason !== "not-set-up" ? problems.get(reason) : undefined;
  return (
    <div className="grid min-h-svh grid-rows-[minmax(0,1fr)_15rem] lg:grid-cols-[minmax(28rem,5fr)_7fr] lg:grid-rows-1">
      <main className="flex flex-col px-5 py-4 sm:px-8 lg:px-12">
        <Link to="/" aria-label="Nova, first page" className="self-start rounded"><Wordmark /></Link>
        <div className="m-auto w-full max-w-[24rem] py-14">
          <h1 className="display text-[clamp(2.6rem,4vw,3.5rem)]">Sign in to Nova</h1>
          <p className="mt-4 text-[17px] text-muted">You need a GitHub account, and nothing else. Your first visit creates your account here.</p>
          <div className="mt-8 space-y-4">
            {parameters.has("deleted") && (
              <div role="status" className="rounded-md bg-sunken px-4 py-3.5 text-sm">
                <p className="font-semibold">Your account was deleted</p>
                <p className="mt-1 text-muted">Its databases, keys and subscription are gone, and Nova can no longer read your GitHub account. Encrypted backups, if there are any, are deleted after about 8 days. Thank you for trying Nova.</p>
              </div>
            )}
            {problem && <Problem>{problem}</Problem>}
            {Boolean(error) && <Problem onRetry={reload}>{error instanceof ApiError && error.code !== "UNKNOWN" ? error.message : "Nova can't be reached at the moment, so signing in may not work."}</Problem>}
            {isSetUp ? (
              <OutsideButton href="/auth/github" size="large" className="w-full"><GithubMark size={20} />Continue with GitHub</OutsideButton>
            ) : (
              <div className="rounded-md bg-sunken px-4 py-3.5">
                <p className="font-semibold">Nobody can sign in here yet</p>
                <p className="mt-1 text-sm text-muted">This server doesn't have its GitHub keys. If it is yours, add them to <code className="font-mono text-[13px] text-ink">nova-console/.env</code> and start it again. <a className="underline underline-offset-2 hover:text-ink" href={`${REPOSITORY}/tree/main/nova-console#readme`}>The steps</a></p>
              </div>
            )}
          </div>
          <dl className="mt-10 space-y-3 border-t border-line pt-6 text-sm [&_dd]:text-muted [&_dt]:font-semibold">
            <div><dt>What Nova reads from GitHub</dt><dd>Your name, your picture, and your email address.</dd></div>
            <div><dt>What it can't do</dt><dd>See your private code, or change anything at GitHub.</dd></div>
          </dl>
        </div>
      </main>
      <aside aria-label="Live demo" data-theme="dark" className="relative flex min-w-0 flex-col justify-end overflow-hidden bg-ground">
        <LightCurve isShort className="h-full max-h-[46rem]" />
      </aside>
    </div>
  );
}
