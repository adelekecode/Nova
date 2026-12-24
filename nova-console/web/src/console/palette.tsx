import { useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router";
import { get, type Database, type Metric } from "../lib/api.ts";
import { plural } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { useModal } from "../ui/basics.tsx";
import { Icon, type IconName } from "../ui/icons.tsx";
import { PAGES } from "./shell.tsx";

type Entry = { name: string; kind: string; icon: IconName; run: () => void };
type Props = {
  isOpen: boolean;
  onClose: () => void;
  databases: Database[];
  current?: Database;
  openNew: () => void;
  toggleTheme: () => void;
};

/** Goes anywhere by typing a few letters. */
export function Palette(props: Props) {
  const ref = useRef<HTMLDialogElement>(null);
  useModal(ref, props.isOpen);
  return (
    <dialog
      ref={ref}
      onClose={props.onClose}
      aria-label="Search and jump"
      onClick={(event) => event.target === ref.current && props.onClose()}
      className="mx-auto mt-[12vh] w-[min(36rem,calc(100vw-2rem))] overflow-hidden rounded-xl border border-line bg-surface p-0 shadow-float"
    >
      {props.isOpen && <Search {...props} />}
    </dialog>
  );
}

function Search({ onClose, databases, current, openNew, toggleTheme }: Props) {
  const navigate = useNavigate();
  const [text, setText] = useState("");
  const [index, setIndex] = useState(0);
  const list = useRef<HTMLUListElement>(null);
  const metrics = useResource(
    current?.state === "running" ? current.id : null,
    (signal) =>
      get<{ metrics: Metric[] }>(`/databases/${current!.id}/metrics`, signal),
  );

  const entries = useMemo<Entry[]>(
    () => [
      ...(current
        ? PAGES.map(([path, name, icon]) => ({
            name,
            kind: current.name,
            icon,
            run: () => navigate(`/app/${current.id}${path && `/${path}`}`),
          }))
        : []),
      ...(current ? (metrics.data?.metrics ?? []) : []).map((metric) => ({
        name: metric.name,
        kind: "Metric",
        icon: "explore" as const,
        run: () =>
          navigate(
            `/app/${current!.id}/explore?metric=${encodeURIComponent(metric.name)}`,
          ),
      })),
      ...databases
        .filter((database) => database !== current)
        .map((database) => ({
          name: database.name,
          kind: "Database",
          icon: "overview" as const,
          run: () => navigate(`/app/${database.id}`),
        })),
      {
        name: "All databases",
        kind: "Page",
        icon: "table",
        run: () => navigate("/app"),
      },
      ...(current
        ? [
            {
              name: "Import a file",
              kind: "Action",
              icon: "file" as const,
              run: () => navigate(`/app/${current.id}/import`),
            },
          ]
        : []),
      { name: "New database", kind: "Action", icon: "plus", run: openNew },
      {
        name: "Switch between light and dark",
        kind: "Action",
        icon: "moon",
        run: toggleTheme,
      },
      {
        name: "Docs",
        kind: "Page",
        icon: "book",
        run: () => navigate("/docs"),
      },
    ],
    [current, databases, metrics.data, navigate, openNew, toggleTheme],
  );

  const words = text.toLowerCase().split(/\s+/).filter(Boolean);
  const found = entries
    .filter((entry) =>
      words.every((word) =>
        `${entry.name} ${entry.kind}`.toLowerCase().includes(word),
      ),
    )
    .slice(0, 50);
  const active = Math.min(index, found.length - 1);
  useEffect(() => {
    list.current?.children[active]?.scrollIntoView({ block: "nearest" });
  }, [active]);

  const choose = (entry?: Entry) => {
    if (entry) (onClose(), entry.run());
  };
  return (
    <>
      <div className="flex items-center gap-3 border-b border-line px-4">
        <Icon name="search" className="shrink-0 text-faint" />
        <input
          autoFocus
          value={text}
          placeholder="Go to a page, metric, or database"
          aria-label="Search"
          role="combobox"
          aria-expanded
          aria-controls="found"
          aria-activedescendant={found.length ? `found-${active}` : undefined}
          className="h-13 min-w-0 flex-1 bg-transparent text-base outline-none placeholder:text-faint"
          onChange={(event) => {
            setText(event.target.value);
            setIndex(0);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter") choose(found[active]);
            const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
            if (step && found.length)
              (event.preventDefault(),
                setIndex((active + step + found.length) % found.length));
          }}
        />
      </div>
      <ul
        ref={list}
        id="found"
        role="listbox"
        aria-label="Places to go"
        className={`max-h-[min(24rem,55vh)] overflow-y-auto ${found.length ? "p-1.5" : ""}`}
      >
        {found.map((entry, at) => (
          <li
            key={`${entry.kind} ${entry.name} ${at}`}
            id={`found-${at}`}
            role="option"
            aria-selected={at === active}
            onPointerMove={() => setIndex(at)}
            onClick={() => choose(entry)}
            className={`flex h-10 cursor-pointer items-center gap-3 rounded-md px-3 text-sm ${at === active ? "bg-accent-soft" : ""}`}
          >
            <Icon
              name={entry.icon}
              className={`shrink-0 ${at === active ? "text-accent" : "text-faint"}`}
            />
            <span className="min-w-0 flex-1 truncate font-medium">
              {entry.name}
            </span>
            <span className="max-w-[40%] truncate text-[13px] text-muted">
              {entry.kind}
            </span>
          </li>
        ))}
      </ul>
      <p
        role="status"
        className={
          found.length ? "sr-only" : "px-3 py-7.5 text-center text-sm text-muted"
        }
      >
        {!found.length
          ? "Nothing is called that."
          : words.length > 0 && plural(found.length, "place")}
      </p>
    </>
  );
}
