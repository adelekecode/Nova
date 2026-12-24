import { useMemo, useState } from "react";
import { useSearchParams } from "react-router";
import { get } from "../lib/api.ts";
import { ago, count, moment } from "../lib/format.ts";
import { useResource } from "../lib/hooks.ts";
import { Segments } from "../ui/basics.tsx";
import type { Person } from "./data.ts";
import { Loaded, Page } from "./shell.tsx";
import { has, PlanLabel, Search, Table, type Column } from "./table.tsx";

const PLANS = [["all", "All"], ["free", "Free"], ["pro", "Pro"]] as const;

const columns: Column<Person>[] = [
  {
    name: "Person", by: ({ login }) => login.toLowerCase(),
    cell: ({ login, name, avatar_url }) => (
      <span className="flex items-center gap-3">
        {avatar_url ? <img src={avatar_url} alt="" className="size-7 shrink-0 rounded-full bg-sunken" /> : <span className="grid size-7 shrink-0 place-items-center rounded-full bg-accent-soft text-xs font-bold text-accent uppercase">{login[0]}</span>}
        <span><a href={`https://github.com/${encodeURIComponent(login)}`} target="_blank" rel="noreferrer" className="font-semibold hover:underline">{login}</a>{name && <span className="block text-[13px] text-muted">{name}</span>}</span>
      </span>
    ),
  },
  { name: "Email", by: ({ email }) => email ?? "", cell: ({ email }) => <span className="wrap-anywhere">{email ?? <span className="text-faint">Not shared</span>}</span> },
  {
    name: "Plan", by: ({ plan }) => plan,
    cell: ({ plan, subscription, is_ending }) => (
      <span><PlanLabel plan={plan} />{plan === "pro" && (subscription === "past_due" || is_ending) && <span className="mt-1 block text-[13px] text-warning">{subscription === "past_due" ? "Payment is late" : "Ending"}</span>}</span>
    ),
  },
  { name: "Databases", isNumber: true, by: ({ databases }) => databases, cell: ({ databases }) => count(databases) },
  { name: "Points today", isNumber: true, by: ({ points }) => points, cell: ({ points }) => count(points) },
  { name: "Joined", isNumber: true, by: ({ created_at }) => created_at, cell: ({ created_at }) => <time title={moment(created_at)}>{ago(created_at)}</time> },
  { name: "Last sign-in", isNumber: true, by: ({ signed_in_at }) => signed_in_at, cell: ({ signed_in_at }) => <time title={moment(signed_in_at)}>{ago(signed_in_at)}</time> },
];

/** Everybody with an account. */
export function PeoplePage() {
  const people = useResource("people", (signal) => get<{ total: number; people: Person[] }>("/admin/people", signal), 30_000);
  const [parameters, setParameters] = useSearchParams();
  const [wanted, setWanted] = useState("");
  const plan = PLANS.find(([plan]) => plan === parameters.get("plan"))?.[0] ?? "all";
  const all = people.data?.people;
  const shown = useMemo(() => all?.filter((person) => (plan === "all" || person.plan === plan) && has(wanted, person.login, person.name, person.email)) ?? [], [all, plan, wanted]);
  return (
    <Page title="People" aside={<Search label="Login, name or email" value={wanted} onChange={setWanted} />}>
      <Loaded resource={people}>
        {({ total, people }) => (
          <>
            <div className="mb-4 flex flex-wrap items-center justify-between gap-3">
              <Segments label="Plan" options={PLANS} value={plan} onChange={(plan) => setParameters(plan === "all" ? {} : { plan }, { replace: true })} />
              <p className="text-[13px] text-muted">{shown.length === total ? `${count(total)} in all` : `${count(shown.length)} of ${count(total)}`}{people.length < total && `. Only the newest ${count(people.length)} are here`}</p>
            </div>
            <Table label="People" columns={columns} rows={shown} empty={total ? "Nobody fits this." : "Nobody has signed in to the console yet."} />
          </>
        )}
      </Loaded>
    </Page>
  );
}
