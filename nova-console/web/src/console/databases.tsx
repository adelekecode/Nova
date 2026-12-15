import { useRef, useState } from "react";
import { messageOf } from "../lib/api.ts";
import { useTitle } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { Button, LinkButton, Problem } from "../ui/basics.tsx";
import { DatabaseCards } from "./database-cards.tsx";
import { NewDatabaseForm } from "./new-database.tsx";
import { Page, PageHeader, useShell, Waiting } from "./shell.tsx";

export function Databases() {
  useTitle("Databases");
  const { databases, openNew } = useShell();
  const { data: session } = useSession();
  const { data, error, reload } = databases;
  // Stays until somebody leaves the page. The list is loaded again and again, and would otherwise replace the new key
  // as soon as the first database exists.
  const isFirst = useRef(false);
  const [hasKey, setHasKey] = useState(false);
  if (data && !data.length) isFirst.current = true;
  if (!data)
    return error ? (
      <Page>
        <Problem onRetry={reload}>{messageOf(error)}</Problem>
      </Page>
    ) : (
      <Page>
        <Waiting />
      </Page>
    );

  if (isFirst.current) {
    return (
      <Page className="grid items-start gap-x-16 gap-y-8 lg:grid-cols-[minmax(0,1fr)_26rem] lg:pt-[12vh]">
        <div>
          <h1 className="display max-w-[12ch] text-[clamp(2.25rem,4.5vw,3.5rem)]">
            {hasKey ? "Now keep its key" : "Create your first database"}
          </h1>
          <p className="mt-5 max-w-[46ch] text-[17px] text-muted">
            {hasKey
              ? "Copy it to your password manager, or to the program that will use it. Then look at your data."
              : "It is ready in a second. With sample data you see a chart move right away. You can send your own data to it as well."}
          </p>
        </div>
        <div className="rounded-xl border border-line bg-surface p-5 sm:p-6">
          <NewDatabaseForm
            suggestion="sandbox"
            onKey={() => setHasKey(true)}
            onCreated={reload}
          />
        </div>
      </Page>
    );
  }

  const limit = session?.limits.databases ?? Infinity,
    isFull = data.length >= limit;
  return (
    <Page>
      <PageHeader title="Databases">
        <span className="mr-1 text-sm text-muted">
          {isFull
            ? `All ${limit} are in use. Delete one to make room.`
            : `${data.length} of ${limit}`}
        </span>
        {isFull && session?.plan === "free" && session.can_upgrade && (
          <LinkButton look="quiet" to="/app/billing">Upgrade for more</LinkButton>
        )}
        <Button icon="plus" data-tour="new-database" onClick={openNew} disabled={isFull}>
          New database
        </Button>
      </PageHeader>
      <DatabaseCards databases={data} limits={session!.limits} canCreate={!isFull} onNew={openNew} />
    </Page>
  );
}
