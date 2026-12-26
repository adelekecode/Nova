import { useEffect, useRef, useState, type FormEvent } from "react";
import { useNavigate } from "react-router";
import { call, messageOf, type Database } from "../lib/api.ts";
import { newKeys } from "../lib/session.tsx";
import { Button, CopyButton, Dialog, Field, Problem } from "../ui/basics.tsx";

type Created = { database: Database; key: string };

const starts = [
  [
    true,
    "With sample data",
    "A simulated café, with a day of history and new readings every two seconds.",
  ],
  [false, "Empty", "For your own data. The next page shows how to send it."],
] as const;

/** Name, what to start with, and then the key, which is shown only here. */
export function NewDatabaseForm({
  suggestion = "",
  onKey,
  onCreated,
  onDone,
}: {
  suggestion?: string;
  onKey?: () => void;
  onCreated: () => void;
  onDone?: () => void;
}) {
  const [name, setName] = useState(suggestion);
  const [withSample, setWithSample] = useState(true);
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [created, setCreated] = useState<Created>();
  const navigate = useNavigate();

  const create = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      const created = await call<Created>("POST", "/databases", {
        name,
        with_sample: withSample,
      });
      newKeys.set(created.database.id, created.key);
      setCreated(created);
      onKey?.();
    } catch (error) {
      setError(error);
    }
    setBusy(false);
  };

  if (created) {
    const open = (page: string) => {
      onCreated();
      onDone?.();
      navigate(`/app/${created.database.id}${page}`);
    };
    return (
      <div>
        <p className="text-muted">
          <b className="font-semibold break-words text-ink">
            {created.database.name}
          </b>{" "}
          {created.database.state === "running"
            ? "is running."
            : "isn't running yet. The server keeps trying to start it, so you don't have to do anything."}{" "}
          This is its key. A program needs it to write and to ask.
        </p>
        <NewKey value={created.key} />
        {withSample ? (
          <Button
            className="mt-6 w-full"
            onClick={() => open("/explore?metric=temperature&by=room&range=5m")}
          >
            See the data arrive
          </Button>
        ) : (
          <Button className="mt-6 w-full" onClick={() => open("")}>
            Send the first reading
          </Button>
        )}
      </div>
    );
  }
  return (
    <form onSubmit={create} className="space-y-5">
      <Field
        label="Name"
        value={name}
        onChange={(event) => setName(event.target.value)}
        onFocus={(event) => event.target.select()}
        placeholder="greenhouse"
        maxLength={60}
        required
        autoFocus
        autoComplete="off"
      />
      <fieldset>
        <legend className="text-sm font-semibold">Start</legend>
        <div className="mt-1.5 divide-y divide-line overflow-hidden rounded-md border border-line-strong">
          {starts.map(([value, title, text]) => (
            <label
              key={title}
              className={`flex cursor-pointer gap-3 p-3.5 ${withSample === value ? "bg-accent-soft" : "hover:bg-sunken"}`}
            >
              <input
                type="radio"
                name="start"
                checked={withSample === value}
                onChange={() => setWithSample(value)}
                className="mt-1 size-4 shrink-0 accent-[var(--accent)]"
              />
              <span>
                <span className="block text-sm font-semibold">{title}</span>
                <span className="block text-[13px] text-muted">{text}</span>
              </span>
            </label>
          ))}
        </div>
      </fieldset>
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
      <Button
        type="submit"
        className="w-full"
        isBusy={isBusy}
        disabled={!name.trim()}
      >
        {isBusy ? "Creating…" : "Create database"}
      </Button>
    </form>
  );
}

/** A key, the only time that it can be seen. It gets the focus, so that it is read aloud and the next Tab copies it. */
export function NewKey({ value }: { value: string }) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => ref.current?.focus(), []);
  return (
    <div
      ref={ref}
      tabIndex={-1}
      role="group"
      aria-label="The new key"
      className="mt-5 rounded-lg border-2 border-accent bg-accent-soft p-4 outline-none"
    >
      <code className="block font-mono text-[15px] leading-relaxed font-semibold break-all select-all">
        {value}
      </code>
      <div className="mt-3 flex flex-wrap items-center justify-between gap-x-4 gap-y-3">
        <p className="text-[13px]">
          <b className="font-semibold">It is shown only now.</b> If you lose it,
          make a new one under Connect.
        </p>
        <CopyButton text={value} label="Copy key" />
      </div>
    </div>
  );
}

export const NewDatabaseDialog = ({
  isOpen,
  onClose,
  onCreated,
}: {
  isOpen: boolean;
  onClose: () => void;
  onCreated: () => void;
}) => (
  <Dialog
    title="New database"
    isOpen={isOpen}
    onClose={() => {
      onCreated();
      onClose();
    }}
  >
    <NewDatabaseForm onCreated={onCreated} onDone={onClose} />
  </Dialog>
);
