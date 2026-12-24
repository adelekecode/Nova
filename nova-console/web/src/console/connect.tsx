import { useState, type FormEvent } from "react";
import { Link } from "react-router";
import { API_URL, call, get, messageOf, type Key } from "../lib/api.ts";
import { ago } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { say } from "../lib/say.ts";
import { newKeys, useSession } from "../lib/session.tsx";
import {
  Button,
  CopyButton,
  Dialog,
  Field,
  IconButton,
  Problem,
  Segments,
} from "../ui/basics.tsx";
import {
  batchSnippets,
  querySnippets,
  Snippets,
  writeSnippets,
} from "../ui/code.tsx";
import { Grafana } from "./grafana.tsx";
import { NewKey } from "./new-database.tsx";
import { Page, PageHeader, useDatabase, Waiting } from "./shell.tsx";

export function Connect() {
  const { database } = useDatabase();
  const { data: session } = useSession();
  useTitle(`Connect to ${database.name}`);
  const [action, setAction] = useState<"write" | "many" | "ask">("write");
  const [, showNewKey] = useState<string>();
  const key = newKeys.get(database.id);
  const snippets = {
    write: writeSnippets,
    many: batchSnippets,
    ask: querySnippets,
  }[action];
  return (
    <Page>
      <PageHeader title="Connect" />
      <section className="grid gap-x-12 gap-y-6 rounded-xl border border-line bg-surface p-5 sm:p-7 lg:grid-cols-[minmax(0,4fr)_minmax(0,7fr)]">
        <div className="min-w-0">
          <h2 className="title text-lg">Use it from a program</h2>
          <p className="mt-2 text-sm text-muted">
            Everything that can send a web request works. The key says which
            database is meant, so the address is the same for all of them.
          </p>
          <div className="mt-5 text-sm font-semibold">Address</div>
          <div className="mt-1.5 flex items-center gap-1 rounded-md border border-line bg-sunken py-1 pr-1 pl-3">
            <code
              className="min-w-0 flex-1 truncate font-mono text-[13px]"
              title={`${API_URL}/v1`}
            >
              {API_URL}/v1
            </code>
            <CopyButton
              look="icon"
              label="Copy the address"
              text={`${API_URL}/v1`}
            />
          </div>
          <p className="mt-5 text-sm text-muted">
            {key ? (
              "The key you just made is already in the code. After you close this page, it can't be shown again."
            ) : (
              <>
                Put one of your keys in the place of{" "}
                <code className="font-mono text-[13px] text-ink">
                  nova_your_key
                </code>
                .
              </>
            )}
          </p>
          <Link
            to="/docs"
            className="mt-5 inline-block text-sm font-semibold text-accent underline underline-offset-2"
          >
            Everything a request can have
          </Link>
        </div>
        <div className="min-w-0">
          <Segments
            label="Example"
            options={[
              ["write", "Write"],
              ["many", "Write many"],
              ["ask", "Ask"],
            ]}
            value={action}
            onChange={setAction}
          />
          <Snippets
            className="mt-3"
            snippets={snippets(API_URL, key ?? "nova_your_key")}
          />
        </div>
      </section>
      <Grafana />
      <Keys
        id={database.id}
        limit={session!.limits.keys}
        onNewKey={showNewKey}
      />
    </Page>
  );
}

const access = (key: Key) =>
  key.can_read && key.can_write
    ? "Read and write"
    : key.can_read
      ? "Read only"
      : "Write only";

function Keys({
  id,
  limit,
  onNewKey,
}: {
  id: string;
  limit: number;
  onNewKey: (key: string) => void;
}) {
  const { data, error, reload } = useResource(
    "keys",
    (signal) => get<Key[]>(`/databases/${id}/keys`, signal),
    10_000,
  );
  const [isOpen, setOpen] = useState(false);
  const [deleting, setDeleting] = useState<Key>();
  return (
    <section className="mt-10">
      <div className="mb-4 flex items-center justify-between gap-4">
        <h2 className="title px-1 text-lg">Keys</h2>
        <div className="flex items-center gap-3">
          {(data?.length ?? 0) >= limit && (
            <span className="text-sm text-muted">
              All {limit} are in use. Delete one to make room.
            </span>
          )}
          <Button
            look="quiet"
            size="small"
            icon="plus"
            onClick={() => setOpen(true)}
            disabled={(data?.length ?? 0) >= limit}
          >
            New key
          </Button>
        </div>
      </div>
      {Boolean(error) && !data && (
        <Problem onRetry={reload}>{messageOf(error)}</Problem>
      )}
      {!data && !error && <Waiting rows={2} />}
      {data && !data.length && (
        <p className="rounded-xl border border-line bg-surface p-6 text-sm text-muted">
          There are no keys, so no program can reach this database. The console
          still can.
        </p>
      )}
      {data && data.length > 0 && (
        <ul className="overflow-hidden rounded-xl border border-line bg-surface">
          {data.map((key) => (
            <li
              key={key.id}
              className="flex items-center gap-4 border-t border-line py-3.5 pr-3 pl-5 first:border-0 sm:pl-6"
            >
              <div className="grid min-w-0 flex-1 items-center gap-x-6 gap-y-0.5 text-sm sm:grid-cols-[minmax(0,1fr)_9rem_8rem_9rem]">
                <span className="truncate font-semibold" title={key.name}>
                  {key.name}
                </span>
                <code className="font-mono text-[13px] text-muted">
                  {key.hint}…
                </code>
                <span className="text-muted">{access(key)}</span>
                <span className="text-[13px] text-muted">
                  {key.last_used_at
                    ? `Used ${ago(key.last_used_at)}`
                    : "Never used"}
                </span>
              </div>
              <IconButton
                icon="trash"
                label={`Delete ${key.name}`}
                onClick={() => setDeleting(key)}
              />
            </li>
          ))}
        </ul>
      )}
      <Dialog title="New key" isOpen={isOpen} onClose={() => setOpen(false)}>
        <NewKeyForm
          id={id}
          onCreated={(key) => {
            onNewKey(key);
            reload();
          }}
          onDone={() => setOpen(false)}
        />
      </Dialog>
      <Dialog
        title="Delete key"
        isOpen={Boolean(deleting)}
        onClose={() => setDeleting(undefined)}
      >
        {deleting && (
          <DeleteKey
            id={id}
            given={deleting}
            onDone={() => {
              setDeleting(undefined);
              reload();
            }}
          />
        )}
      </Dialog>
    </section>
  );
}

const RIGHTS = [
  ["both", "Read and write"],
  ["write", "Write only"],
  ["read", "Read only"],
] as const;

function NewKeyForm({
  id,
  onCreated,
  onDone,
}: {
  id: string;
  onCreated: (key: string) => void;
  onDone: () => void;
}) {
  const [name, setName] = useState("");
  const [rights, setRights] = useState<(typeof RIGHTS)[number][0]>("both");
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [created, setCreated] = useState<string>();
  const create = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      const { key } = await call<{ key: string }>(
        "POST",
        `/databases/${id}/keys`,
        { name, can_read: rights !== "write", can_write: rights !== "read" },
      );
      if (rights === "both") newKeys.set(id, key);
      setCreated(key);
      onCreated(key);
    } catch (error) {
      setError(error);
    }
    setBusy(false);
  };
  if (created) {
    return (
      <div>
        <p className="text-muted">
          Copy it to the program that will use it, or to your password manager.
        </p>
        <NewKey value={created} />
        <Button className="mt-6 w-full" onClick={onDone}>
          Done
        </Button>
      </div>
    );
  }
  return (
    <form onSubmit={create} className="space-y-5">
      <Field
        label="Name"
        hint="What will use it, so that you know which one to delete later."
        placeholder="sensor on the roof"
        value={name}
        onChange={(event) => setName(event.target.value)}
        maxLength={60}
        required
        autoFocus
        autoComplete="off"
      />
      <div>
        <div className="mb-1.5 text-sm font-semibold">Allowed to</div>
        <Segments
          label="Allowed to"
          options={RIGHTS}
          value={rights}
          onChange={setRights}
        />
      </div>
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
      <Button
        type="submit"
        className="w-full"
        isBusy={isBusy}
        disabled={!name.trim()}
      >
        Create key
      </Button>
    </form>
  );
}

function DeleteKey({
  id,
  given,
  onDone,
}: {
  id: string;
  given: Key;
  onDone: () => void;
}) {
  const [error, setError] = useState<unknown>();
  const [isBusy, setBusy] = useState(false);
  const remove = async () => {
    setBusy(true);
    try {
      await call("DELETE", `/databases/${id}/keys/${given.id}`);
      say(`${given.name} is deleted`);
      onDone();
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };
  return (
    <div>
      <p className="text-muted">
        Programs that use <b className="font-semibold text-ink">{given.name}</b>{" "}
        lose access at once. This can't be undone.
      </p>
      {Boolean(error) && (
        <div className="mt-4">
          <Problem>{messageOf(error)}</Problem>
        </div>
      )}
      <div className="mt-6 flex justify-end gap-2">
        <Button look="quiet" onClick={onDone}>
          Keep it
        </Button>
        <Button look="danger" isBusy={isBusy} onClick={remove}>
          Delete key
        </Button>
      </div>
    </div>
  );
}
