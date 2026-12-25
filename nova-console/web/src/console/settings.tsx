import { useState, type FormEvent, type ReactNode } from "react";
import { useNavigate } from "react-router";
import { call, messageOf } from "../lib/api.ts";
import { count, date } from "../lib/format.ts";
import { useTitle } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { useSession } from "../lib/session.tsx";
import {
  Button,
  CopyButton,
  Dialog,
  Field,
  Problem,
  StateLabel,
} from "../ui/basics.tsx";
import { Page, PageHeader, useDatabase } from "./shell.tsx";

const Row = ({
  title,
  text,
  children,
}: {
  title: string;
  text: ReactNode;
  children: ReactNode;
}) => (
  <section className="grid items-start gap-x-12 gap-y-4 border-t border-line p-6 first:border-0 sm:p-7 md:grid-cols-[minmax(0,5fr)_minmax(0,6fr)]">
    <div>
      <h2 className="title text-lg">{title}</h2>
      <p className="mt-1 text-sm text-muted">{text}</p>
    </div>
    <div className="md:justify-self-end">{children}</div>
  </section>
);

export function SettingsPage() {
  const { database, databases } = useDatabase();
  const { data: session } = useSession();
  useTitle(`Settings of ${database.name}`);
  const [name, setName] = useState(database.name);
  const [busy, setBusy] = useState<"name" | "state">();
  const [error, setError] = useState<unknown>();
  const [isDeleting, setDeleting] = useState(false);
  const isOn = database.state === "running" || database.state === "starting";

  const act = async (what: "name" | "state", work: () => Promise<unknown>) => {
    setBusy(what);
    setError(undefined);
    try {
      await work();
      if (what === "name") say("Name saved");
    } catch (error) {
      setError(error);
    }
    databases.reload();
    setBusy(undefined);
  };
  const rename = (event: FormEvent) => {
    event.preventDefault();
    act("name", () => call("PATCH", `/databases/${database.id}`, { name }));
  };
  return (
    <Page className="max-w-[56rem]">
      <PageHeader title="Settings" />
      {Boolean(error) && (
        <div className="mb-5">
          <Problem>{messageOf(error)}</Problem>
        </div>
      )}
      <div className="rounded-xl border border-line bg-surface">
        <Row title="Name" text="Only for you. Programs don't use it.">
          <form onSubmit={rename} className="flex items-center gap-2">
            <input
              aria-label="Name"
              value={name}
              onChange={(event) => setName(event.target.value)}
              maxLength={60}
              required
              className="h-9.5 w-full min-w-0 rounded-md border border-line-strong bg-surface px-3 text-base sm:text-[15px] md:w-60"
            />
            <Button
              type="submit"
              look="quiet"
              isBusy={busy === "name"}
              disabled={!name.trim() || name.trim() === database.name}
            >
              Save
            </Button>
          </form>
        </Row>
        <Row
          title="State"
          text={
            isOn
              ? "A stopped database keeps its data, but programs can't write or ask."
              : database.state === "restoring"
                ? (database.problem ??
                  "Its backup is on the way. It starts by itself afterwards.")
                : (database.problem ??
                  "Its data is kept. Start it to write and ask again.")
          }
        >
          <div className="flex items-center gap-4">
            <StateLabel state={database.state} />
            {database.state !== "restoring" && <Button
              look="quiet"
              icon={isOn ? "stop" : "play"}
              isBusy={busy === "state"}
              onClick={() =>
                act("state", () =>
                  call(
                    "POST",
                    `/databases/${database.id}/${isOn ? "stop" : "start"}`,
                  ),
                )
              }
            >
              {isOn ? "Stop" : "Start"}
            </Button>}
          </div>
        </Row>
        <Row title="History" text="Older points are removed by themselves.">
          <span className="figures text-sm font-semibold">
            {session!.limits.retention_ms / 86_400_000} days
          </span>
        </Row>
        <Row title="About" text={`Created on ${date(database.created_at)}.`}>
          <div className="flex items-center gap-1">
            <code className="font-mono text-[12px] break-all text-muted">
              {database.id}
            </code>
            <CopyButton look="icon" label="Copy the ID" text={database.id} />
          </div>
        </Row>
        <Row
          title="Delete"
          text="Removes the database with all of its points and keys. Nobody can undo that here. Backups of it, if there are any, are deleted after about 8 days."
        >
          <Button look="danger" icon="trash" onClick={() => setDeleting(true)}>
            Delete database
          </Button>
        </Row>
      </div>
      <Dialog
        title="Delete database"
        isOpen={isDeleting}
        onClose={() => setDeleting(false)}
      >
        <DeleteForm onCancel={() => setDeleting(false)} />
      </Dialog>
    </Page>
  );
}

function DeleteForm({ onCancel }: { onCancel: () => void }) {
  const { database, databases } = useDatabase();
  const [typed, setTyped] = useState("");
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const navigate = useNavigate();
  const remove = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    try {
      await call("DELETE", `/databases/${database.id}`);
      say(`${database.name} is deleted`);
      navigate("/app");
      databases.reload();
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };
  return (
    <form onSubmit={remove}>
      <p className="mb-5 text-muted">
        All points and keys of{" "}
        <b className="font-semibold text-ink">{database.name}</b> are removed
        for good
        {database.stats &&
          `: ${count(database.stats.points)} points in ${count(database.stats.series)} series at this moment`}
        . This can't be undone.
      </p>
      <Field
        label={`Type "${database.name}" to confirm`}
        value={typed}
        onChange={(event) => setTyped(event.target.value)}
        autoFocus
        autoComplete="off"
        spellCheck={false}
      />
      {Boolean(error) && (
        <div className="mt-4">
          <Problem>{messageOf(error)}</Problem>
        </div>
      )}
      <div className="mt-6 flex justify-end gap-2">
        <Button look="quiet" onClick={onCancel}>
          Keep it
        </Button>
        <Button
          type="submit"
          look="danger"
          isBusy={isBusy}
          disabled={typed !== database.name}
        >
          Delete for good
        </Button>
      </div>
    </form>
  );
}
