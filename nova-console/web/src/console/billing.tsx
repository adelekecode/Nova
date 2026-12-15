import { useEffect, useState, type FormEvent, type ReactNode } from "react";
import { useSearchParams } from "react-router";
import { ApiError, call, get, messageOf, type Billing, type Limits } from "../lib/api.ts";
import { bytes, count, date } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import { useSession } from "../lib/session.tsx";
import { Button, Field, Problem, Segments } from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { Page, PageHeader, Waiting } from "./shell.tsx";

type Cycle = "monthly" | "yearly";

/** What each plan gives, in the words people compare plans with. */
function featuresOf(limits: Limits): string[] {
  const days = Math.round(limits.retention_ms / 86_400_000);
  return [
    `${count(limits.databases)} databases`,
    `${bytes(limits.disk_bytes)} of storage for each`,
    `${count(limits.series)} series in each`,
    `Points kept for ${days >= 365 ? `${Math.round(days / 365)} year${days >= 730 ? "s" : ""}` : `${days} days`}`,
    `${count(limits.writes_per_second)} writes and ${count(limits.reads_per_second)} queries a second`,
    `${count(limits.assistant_questions)} questions to the AI a day`,
    `${count(limits.dashboards)} dashboards with ${count(limits.charts)} charts each`,
  ];
}

const money = (amount: string, currency: string) => {
  const value = Number(amount);
  try {
    return new Intl.NumberFormat(undefined, { style: "currency", currency, maximumFractionDigits: value % 1 ? 2 : 0 }).format(value);
  } catch {
    return `${amount} ${currency}`;
  }
};

const STATUS: Record<string, [string, "good" | "warning" | "danger"]> = {
  active: ["Active", "good"],
  trialing: ["Free trial", "good"],
  past_due: ["Payment failed", "warning"],
  unpaid: ["Unpaid", "danger"],
  canceled: ["Ended", "danger"],
};

/** The plan of the person who is signed in, and how to change it. */
export function BillingPage() {
  useTitle("Plan and billing");
  const session = useSession();
  const [parameters, setParameters] = useSearchParams();
  const hasPaid = parameters.has("paid");
  const billing = useResource("billing", (signal) => get<Billing>("/billing", signal), hasPaid ? 2000 : undefined);
  const plan = billing.data?.plan;
  // After paying, Bachs tells the server in a moment. Until then the page waits, and then shows the new plan.
  useEffect(() => {
    if (!hasPaid || plan !== "pro") return;
    session.reload();
    setParameters({}, { replace: true });
  }, [hasPaid, plan]);

  if (!billing.data) return <Page><PageHeader title="Plan and billing" />{billing.error ? <Problem onRetry={billing.reload}>{messageOf(billing.error)}</Problem> : <Waiting />}</Page>;
  const data = billing.data;
  const limits = data.limits ?? { free: session.data!.limits, pro: session.data!.limits };
  return (
    <Page>
      <PageHeader title="Plan and billing" />
      {hasPaid && plan !== "pro" && (
        <div role="status" className="breathing mb-6 flex items-center gap-3 rounded-xl border border-accent/40 bg-accent-soft px-4 py-3 text-sm">
          <Icon name="assistant" className="shrink-0 animate-spin text-accent [animation-duration:2.4s]" />
          Thank you. Your payment is being confirmed, and Pro starts in a moment.
        </div>
      )}
      {data.subscription && <Current billing={data} />}
      <Plans billing={data} limits={limits} />
      <p className="mt-8 text-center text-[13px] text-muted">
        Payments are handled by Bachs. Nova Console never sees your card. You can cancel at any time, and keep Pro until the end of the period you paid for.
      </p>
    </Page>
  );
}

function Current({ billing }: { billing: Billing }) {
  const subscription = billing.subscription!;
  const [label, tone] = STATUS[subscription.status] ?? [subscription.status, "warning"];
  const end = subscription.current_period_end;
  const tones = { good: "bg-good/12 text-good", warning: "bg-warning/15 text-warning", danger: "bg-danger-soft text-danger" };
  return (
    <section aria-label="Your subscription" className="mb-8 flex flex-wrap items-center justify-between gap-4 rounded-xl border border-line bg-surface p-5 sm:p-6">
      <div className="min-w-0">
        <div className="flex flex-wrap items-center gap-2.5">
          <h2 className="title text-lg">{billing.plan === "pro" ? "Pro" : "Free"}</h2>
          <span className={`rounded-full px-2.5 py-0.5 text-[12px] font-semibold ${tones[tone]}`}>{label}</span>
          {billing.plan === "pro" && <span className="text-[13px] text-muted">Paid {subscription.cycle === "yearly" ? "yearly" : "monthly"}</span>}
        </div>
        <p className="mt-1 text-sm text-muted">
          {subscription.status === "past_due" ? "Your last payment didn't go through. Update your card to keep Pro."
            : subscription.cancel_at_period_end && end ? `Pro ends on ${date(end)}. Your databases then move to the limits of Free.`
            : billing.plan === "pro" && end ? `Renews on ${date(end)}.`
            : "Your subscription has ended."}
        </p>
      </div>
      <PortalButton look={subscription.status === "past_due" ? "main" : "quiet"} text={subscription.status === "past_due" ? "Update my card" : "Manage billing"} />
    </section>
  );
}

function PortalButton({ look, text }: { look: "main" | "quiet"; text: string }) {
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const open = async () => {
    setBusy(true);
    setError(undefined);
    try {
      const { url } = await call<{ url: string }>("POST", "/billing/portal");
      location.href = url;
    } catch (error) {
      (setError(error), setBusy(false));
    }
  };
  return (
    <div className="flex flex-col items-end gap-2">
      <Button look={look} icon="out" isBusy={isBusy} onClick={open}>{text}</Button>
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
    </div>
  );
}

function Plans({ billing, limits }: { billing: Billing; limits: { free: Limits; pro: Limits } }) {
  const prices = billing.prices;
  const [cycle, setCycle] = useState<Cycle>("monthly");
  const monthly = prices?.monthly, yearly = prices?.yearly;
  const price = cycle === "yearly" ? yearly : monthly;
  const saving = monthly && yearly ? Math.round((1 - Number(yearly.amount) / (12 * Number(monthly.amount))) * 100) : 0;
  const isPro = billing.plan === "pro";
  return (
    <section aria-label="Plans">
      {yearly && !isPro && (
        <div className="mb-5 flex justify-center">
          <Segments label="Pay" options={[["monthly", "Monthly"], ["yearly", saving > 0 ? `Yearly, save ${saving}%` : "Yearly"]]} value={cycle} onChange={setCycle} />
        </div>
      )}
      <div className="grid gap-4 md:grid-cols-2">
        <PlanCard name="Free" text="For trying Nova and small projects." price="Free" features={featuresOf(limits.free)} isCurrent={!isPro}>
          {!isPro && <p className="text-[13px] font-semibold text-muted">Your plan</p>}
        </PlanCard>
        <PlanCard
          name="Pro" text="For apps in production, with room to grow." isHighlighted isCurrent={isPro} features={featuresOf(limits.pro)}
          price={price ? money(price.amount, price.currency) : undefined} per={price ? (cycle === "yearly" ? "a year" : "a month") : undefined}
        >
          {isPro ? <p className="text-[13px] font-semibold text-accent">Your plan</p>
            : billing.can_upgrade ? <Upgrade cycle={cycle} />
            : <p className="text-[13px] text-muted">Pro can be bought here soon.</p>}
        </PlanCard>
      </div>
    </section>
  );
}

type CardProps = { name: string; text: string; price?: string; per?: string; features: string[]; isCurrent: boolean; isHighlighted?: boolean; children: ReactNode };

function PlanCard({ name, text, price, per, features, isCurrent, isHighlighted, children }: CardProps) {
  return (
    <article className={`relative flex flex-col rounded-2xl border bg-surface p-6 sm:p-7 ${isHighlighted ? "border-accent/60 shadow-[0_0_0_1px_var(--accent-soft),0_24px_48px_-24px_rgb(0_0_0/0.25)]" : "border-line"}`}>
      {isHighlighted && !isCurrent && <span className="absolute -top-3 left-6 rounded-full bg-accent px-3 py-1 text-[12px] font-semibold text-ground">Recommended</span>}
      <h2 className="title text-xl">{name}</h2>
      <p className="mt-1 text-sm text-muted">{text}</p>
      <div className="mt-5 flex min-h-12 items-baseline gap-1.5">
        {price ? <><span className="display-small figures text-[2.5rem] leading-none">{price}</span>{per && <span className="text-sm text-muted">{per}</span>}</> : <span className="h-10 w-28 animate-pulse rounded-lg bg-sunken" />}
      </div>
      <ul className="mt-6 flex-1 space-y-2.5">
        {features.map((feature) => (
          <li key={feature} className="flex gap-2.5 text-sm">
            <Icon name="check" size={16} className={`mt-0.5 shrink-0 ${isHighlighted ? "text-accent" : "text-muted"}`} />
            {feature}
          </li>
        ))}
      </ul>
      <div className="mt-7">{children}</div>
    </article>
  );
}

function Upgrade({ cycle }: { cycle: Cycle }) {
  const [isBusy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>();
  const [needsEmail, setNeedsEmail] = useState(false);
  const [email, setEmail] = useState("");
  const buy = async (event?: FormEvent) => {
    event?.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      const { url } = await call<{ url: string }>("POST", "/billing/checkout", { cycle, email: email.trim() || null });
      location.href = url;
    } catch (error) {
      if (error instanceof ApiError && error.code === "NEEDS_EMAIL") setNeedsEmail(true);
      else setError(error);
      setBusy(false);
    }
  };
  return (
    <form onSubmit={buy} className="space-y-3">
      {needsEmail && <Field label="Email for receipts" type="email" value={email} onChange={(event) => setEmail(event.target.value)} required autoComplete="email" autoFocus />}
      <Button type="submit" isBusy={isBusy} className="w-full justify-center">Upgrade to Pro</Button>
      {Boolean(error) && <Problem>{messageOf(error)}</Problem>}
    </form>
  );
}
