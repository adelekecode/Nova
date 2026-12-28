import {
  useEffect,
  useMemo,
  useState,
  type FormEvent,
  type ReactNode,
} from "react";
import { Link } from "react-router";
import {
  call,
  get,
  messageOf,
  type Alert,
  type AlertCondition,
  type AlertEvent,
  type AlertTold,
  type AlertHow,
  type AlertPreview,
  type AlertRule,
  type Alerts,
  type Channel,
  type Label,
} from "../lib/api.ts";
import { ago, moment, plural, value as number } from "../lib/format.ts";
import { useResource, useTitle } from "../lib/hooks.ts";
import {
  asOffered,
  joinSelector,
  splitSelector,
  type Filter,
} from "../lib/selector.ts";
import { say } from "../lib/say.ts";
import { useSession } from "../lib/session.tsx";
import {
  Button,
  CopyButton,
  Dialog,
  Field,
  IconButton,
  Menu,
  Problem,
  Segments,
  Select,
  menuItem,
} from "../ui/basics.tsx";
import { Icon } from "../ui/icons.tsx";
import { Page, PageHeader, Waiting, useDatabase } from "./shell.tsx";

const MINUTE = 60_000;
const WINDOWS: [number, string][] = [
  [MINUTE, "1 minute"],
  [5 * MINUTE, "5 minutes"],
  [15 * MINUTE, "15 minutes"],
  [30 * MINUTE, "30 minutes"],
  [60 * MINUTE, "1 hour"],
  [6 * 60 * MINUTE, "6 hours"],
  [24 * 60 * MINUTE, "1 day"],
];
const HOLDS: [number, string][] = [
  [0, "Right away"],
  [MINUTE, "For 1 minute"],
  [5 * MINUTE, "For 5 minutes"],
  [15 * MINUTE, "For 15 minutes"],
  [30 * MINUTE, "For 30 minutes"],
  [60 * MINUTE, "For 1 hour"],
];
const HOWS: [AlertHow, string][] = [
  ["avg", "Average"],
  ["max", "Highest value"],
  ["min", "Lowest value"],
  ["last", "Newest value"],
  ["sum", "Sum"],
  ["count", "Number of points"],
  ["rate", "Rate per second"],
];
const CONDITIONS = [
  ["above", "Goes above"],
  ["below", "Goes below"],
  ["missing", "Stops reporting"],
] as const;
const KINDS = [
  ["discord", "Discord"],
  ["slack", "Slack"],
  ["webhook", "Webhook"],
] as const;

type Status = "firing" | "pending" | "quiet" | "paused";
const STATUS: Record<Status, [name: string, dot: string, text: string]> = {
  firing: ["Firing", "bg-danger", "text-danger"],
  pending: ["Pending", "bg-warning", "text-warning"],
  quiet: ["Quiet", "bg-good", "text-good"],
  paused: ["Paused", "bg-faint", "text-muted"],
};

const statusOf = (alert: Alert): Status =>
  !alert.rule.is_enabled
    ? "paused"
    : alert.states.some((state) => state.is_firing)
      ? "firing"
      : alert.states.length
        ? "pending"
        : "quiet";

/** A value as the rule means it: for a series that stopped, how long it has been silent. */
const shown = (condition: AlertCondition, value: number | null) =>
  value === null
    ? "no answer"
    : condition === "missing"
      ? `silent ${Math.max(1, Math.round(value / MINUTE))} min`
      : number(value);

/** Conditions on the values of a metric, what fired lately, and where people are told. */
export function AlertsPage() {
  const { database } = useDatabase();
  useTitle(`Alerts · ${database.name}`);
  const limits = useSession().data!.limits;
  const alerts = useResource(
    database.id,
    (signal) => get<Alerts>(`/databases/${database.id}/alerts`, signal),
    30_000,
  );
  const channels = useResource("channels", (signal) =>
    get<Channel[]>("/channels", signal),
  );
  const [editing, setEditing] = useState<{ id?: string; rule: AlertRule }>();
  const [isManaging, setManaging] = useState(false);

  const list = alerts.data?.alerts;
  const counts = useMemo(() => {
    const counts: Record<Status, number> = {
      firing: 0,
      pending: 0,
      quiet: 0,
      paused: 0,
    };
    for (const alert of list ?? []) counts[statusOf(alert)]++;
    return counts;
  }, [list]);
  const open = (rule: Partial<AlertRule> = {}, id?: string) =>
    setEditing({ id, rule: { ...blank(), ...rule } });

  if (!alerts.data)
    return alerts.error ? (
      <Page>
        <PageHeader title="Alerts" />
        <Problem onRetry={alerts.reload}>{messageOf(alerts.error)}</Problem>
      </Page>
    ) : (
      <Page>
        <Waiting />
      </Page>
    );

  const sorted = [...list!].sort(
    (a, b) => order(statusOf(a)) - order(statusOf(b)),
  );
  return (
    <Page>
      <PageHeader title="Alerts">
        <Button look="quiet" icon="bell" onClick={() => setManaging(true)}>
          Channels
          {channels.data && (
            <span className="figures text-faint">{channels.data.length}</span>
          )}
        </Button>
        {list!.length > 0 && (
          <Button icon="plus" onClick={() => open()}>
            New alert
          </Button>
        )}
      </PageHeader>

      {list!.length === 0 ? (
        <Empty onPick={open} />
      ) : (
        <div className="grid grid-cols-1 items-start gap-6 lg:grid-cols-[minmax(0,1fr)_minmax(0,330px)]">
          <div className="min-w-0">
            <Summary
              counts={counts}
              used={list!.length}
              limit={limits.alerts}
            />
            <ul className="mt-4 space-y-3">
              {sorted.map((alert) => (
                <AlertCard
                  key={alert.id}
                  alert={alert}
                  channels={channels.data ?? []}
                  onEdit={() => open(alert.rule, alert.id)}
                  onChanged={alerts.reload}
                />
              ))}
            </ul>
          </div>
          <aside aria-label="Activity and channels" className="space-y-6">
            <Activity
              events={alerts.data.events}
              from={alerts.data.events_from}
              alerts={list!}
            />
            <ChannelsCard
              channels={channels.data}
              onManage={() => setManaging(true)}
            />
          </aside>
        </div>
      )}

      <Dialog
        title={editing?.id ? "Change alert" : "New alert"}
        isOpen={Boolean(editing)}
        onClose={() => setEditing(undefined)}
        isWide
      >
        {editing && (
          <RuleForm
            key={editing.id ?? "new"}
            id={editing.id}
            initial={editing.rule}
            channels={channels.data ?? []}
            onManageChannels={() => setManaging(true)}
            onDone={() => {
              setEditing(undefined);
              alerts.reload();
            }}
            onCancel={() => setEditing(undefined)}
          />
        )}
      </Dialog>
      <Dialog
        title="Where alerts go"
        isOpen={isManaging}
        onClose={() => setManaging(false)}
        isWide
      >
        <ChannelsManager channels={channels.data} onChanged={channels.reload} />
      </Dialog>
    </Page>
  );
}

const order = (status: Status) =>
  ["firing", "pending", "quiet", "paused"].indexOf(status);

const blank = (): AlertRule => ({
  name: "",
  selector: "",
  function: "avg",
  window_ms: 5 * MINUTE,
  condition: "above",
  threshold: 0,
  for_ms: 5 * MINUTE,
  channel_ids: [],
  is_enabled: true,
});

function Summary({
  counts,
  used,
  limit,
}: {
  counts: Record<Status, number>;
  used: number;
  limit: number;
}) {
  return (
    <div className="flex flex-wrap items-center gap-x-6 gap-y-2 rounded-xl border border-line bg-surface px-5 py-3.5">
      {(["firing", "pending", "quiet", "paused"] as const).map((status) => (
        <span
          key={status}
          className={`flex items-center gap-2 text-sm ${counts[status] ? "" : "text-muted"}`}
        >
          <span
            className={`size-2 rounded-full ${counts[status] ? "" : "opacity-40"} ${STATUS[status][1]} ${status === "firing" && counts.firing ? "breathing" : ""}`}
          />
          <span className="figures font-semibold">{counts[status]}</span>
          <span className="text-muted">{STATUS[status][0].toLowerCase()}</span>
        </span>
      ))}
      <span className="ml-auto text-[13px] text-muted">
        <span className="figures">{used}</span> of{" "}
        <span className="figures">{limit}</span> alerts on your plan
      </span>
    </div>
  );
}

function AlertCard({
  alert,
  channels,
  onEdit,
  onChanged,
}: {
  alert: Alert;
  channels: Channel[];
  onEdit: () => void;
  onChanged: () => void;
}) {
  const status = statusOf(alert);
  const [name, dot, text] = STATUS[status];
  const [error, setError] = useState<unknown>();
  const [isBusy, setBusy] = useState(false);
  const { database } = useDatabase();
  const told = channels.filter((channel) =>
    alert.rule.channel_ids.includes(channel.id),
  );
  const act = async (action: () => Promise<unknown>) => {
    setBusy(true);
    setError(undefined);
    try {
      await action();
      onChanged();
    } catch (error) {
      setError(error);
    }
    setBusy(false);
  };
  const path = `/databases/${database.id}/alerts/${alert.id}`;
  const firing = alert.states.filter((state) => state.is_firing);
  const pending = alert.states.filter((state) => !state.is_firing);
  return (
    <li
      className={`relative overflow-hidden rounded-xl border bg-surface ${status === "firing" ? "border-danger/45" : "border-line"}`}
    >
      <span
        aria-hidden
        className={`absolute inset-y-0 left-0 w-1 ${dot} ${status === "quiet" ? "opacity-40" : ""}`}
      />
      <div className="py-4 pr-3 pl-6">
        <div className="flex items-start gap-3">
          <div className="min-w-0 flex-1">
            <p
              className={`flex items-center gap-1.5 text-[12px] font-semibold tracking-wide uppercase ${text}`}
            >
              <span className={`size-1.5 rounded-full ${dot}`} />
              {name}
              {status === "firing" && (
                <span className="font-medium tracking-normal normal-case text-muted">
                  · {plural(firing.length, "series", "series")}
                </span>
              )}
            </p>
            <h2 className="title mt-1 truncate text-[17px]">
              {alert.rule.name}
            </h2>
            <p className="mt-1 text-sm break-words text-muted">
              When {alert.sentence}
              {alert.rule.for_ms > 0 && alert.rule.condition !== "missing" && (
                <>
                  {" "}
                  for{" "}
                  {HOLDS.find(([ms]) => ms === alert.rule.for_ms)?.[1].slice(
                    4,
                  ) ?? `${Math.round(alert.rule.for_ms / MINUTE)} minutes`}
                </>
              )}
            </p>
          </div>
          <Toggle
            label={`Watch for ${alert.rule.name}`}
            title={
              alert.rule.is_enabled ? "Pause this alert" : "Turn this alert on"
            }
            isOn={alert.rule.is_enabled}
            isBusy={isBusy}
            onChange={() =>
              act(() =>
                call("PUT", path, {
                  ...alert.rule,
                  is_enabled: !alert.rule.is_enabled,
                }),
              )
            }
          />
          <Menu
            label={`More about ${alert.rule.name}`}
            align="right"
            button={
              <span className="grid size-8 place-items-center rounded-md text-muted hover:bg-sunken hover:text-ink">
                <Icon name="more" />
              </span>
            }
          >
            <button type="button" className={menuItem} onClick={onEdit}>
              <Icon name="settings" />
              Change
            </button>
            <button
              type="button"
              className={`${menuItem} text-danger!`}
              onClick={() =>
                confirm(
                  `Delete the alert "${alert.rule.name}"? Its history goes too.`,
                ) && act(async () => {
                  await call("DELETE", path);
                  say(`${alert.rule.name} is deleted`);
                })
              }
            >
              <Icon name="trash" />
              Delete
            </button>
          </Menu>
        </div>

        {(firing.length > 0 || pending.length > 0) && (
          <ul className="mt-3 space-y-1">
            {[...firing, ...pending].slice(0, 5).map((state) => (
              <li
                key={state.series}
                className="flex items-center gap-3 rounded-md bg-sunken px-3 py-1.5 text-[13px]"
              >
                <span
                  className={`size-1.5 shrink-0 rounded-full ${state.is_firing ? "bg-danger" : "bg-warning"}`}
                />
                <code className="min-w-0 flex-1 truncate" title={state.series}>
                  {state.series}
                </code>
                <span className="figures font-semibold">
                  {shown(alert.rule.condition, state.value)}
                </span>
                <span className="hidden w-32 shrink-0 text-right text-muted sm:block">
                  {state.is_firing ? "firing " : "pending "}
                  {ago(state.since) === "just now" ? "now" : `for ${ago(state.since).replace(" ago", "")}`}
                </span>
              </li>
            ))}
            {alert.states.length > 5 && (
              <li className="px-3 text-[13px] text-muted">
                and {alert.states.length - 5} more
              </li>
            )}
          </ul>
        )}

        <div className="mt-3 flex flex-wrap items-center gap-2 text-[13px]">
          {told.length ? (
            told.map((channel) => (
              <ChannelChip key={channel.id} channel={channel} />
            ))
          ) : (
            <span className="text-muted">
              Shows here only. Choose a channel to be told elsewhere.
            </span>
          )}
        </div>
        {error !== undefined && (
          <p className="mt-2 text-[13px] text-danger">{messageOf(error)}</p>
        )}
      </div>
    </li>
  );
}

function Toggle({
  label,
  title,
  isOn,
  isBusy,
  onChange,
}: {
  label: string;
  title: string;
  isOn: boolean;
  isBusy?: boolean;
  onChange: () => void;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={isOn}
      aria-label={label}
      title={title}
      aria-busy={isBusy}
      onClick={() => !isBusy && onChange()}
      className={`mt-1 inline-flex h-5 w-9 shrink-0 items-center rounded-full p-0.5 transition-colors aria-busy:opacity-50 ${isOn ? "bg-accent" : "bg-line-strong"}`}
    >
      <span
        className={`size-4 rounded-full bg-white shadow-sm transition-transform ${isOn ? "translate-x-4" : ""}`}
      />
    </button>
  );
}

const KIND_MARK: Record<Channel["kind"], string> = {
  discord: "bg-[#5865f2] text-white",
  slack: "bg-[#4a154b] text-white",
  webhook: "bg-ink text-ground",
};

function ChannelChip({ channel }: { channel: Channel }) {
  return (
    <span className="inline-flex items-center gap-1.5 rounded-full border border-line py-0.5 pr-2.5 pl-0.5">
      <KindMark kind={channel.kind} />
      <span className="font-medium">{channel.name}</span>
    </span>
  );
}

const KindMark = ({
  kind,
  isLarge,
}: {
  kind: Channel["kind"];
  isLarge?: boolean;
}) => (
  <span
    aria-hidden
    className={`grid shrink-0 place-items-center rounded-full font-bold ${isLarge ? "size-8 text-[13px]" : "size-5 text-[10px]"} ${KIND_MARK[kind]}`}
  >
    {kind === "webhook" ? (
      <Icon name="connect" size={isLarge ? 16 : 12} />
    ) : (
      kind.charAt(0).toUpperCase()
    )}
  </span>
);

/** What became of a message, in a sentence. */
function outcome({ channel, state, attempts, reason }: AlertTold) {
  if (state === "delivered") return `Arrived at ${channel}.`;
  if (state === "replaced") return `${channel} gets the newer state instead.`;
  if (state === "failed")
    return `Didn't arrive at ${channel}${reason ? `: ${reason}` : ""}.`;
  return attempts > 0 && reason
    ? `Not at ${channel} yet: ${reason}. Nova tries again.`
    : `On its way to ${channel}.`;
}

function Activity({
  events,
  from,
  alerts,
}: {
  events: AlertEvent[];
  from: number | null;
  alerts: Alert[];
}) {
  const conditions = new Map(
    alerts.map((alert) => [alert.id, alert.rule.condition]),
  );
  return (
    <section className="rounded-xl border border-line bg-surface">
      <h2 className="title border-b border-line px-5 py-3.5 text-[15px]">
        Recent activity
      </h2>
      {events.length === 0 ? (
        <p className="px-5 py-6 text-sm text-muted">
          Nothing has fired yet. When an alert fires or resolves, it shows here.
        </p>
      ) : (
        <ol className="max-h-[420px] overflow-y-auto px-5 py-3">
          {events.slice(0, 40).map((event, index) => (
            <li key={index} className="relative flex gap-3 pb-3 last:pb-0">
              <span className="relative flex w-2 shrink-0 justify-center">
                <span
                  className={`mt-1.5 size-2 rounded-full ${event.is_firing ? "bg-danger" : "bg-good"}`}
                />
                {index < Math.min(events.length, 40) - 1 && (
                  <span className="absolute top-4 -bottom-1.5 w-px bg-line" />
                )}
              </span>
              <div className="min-w-0 flex-1 text-[13px]">
                <p className="truncate">
                  <span className="font-semibold">{event.name}</span>{" "}
                  <span
                    className={event.is_firing ? "text-danger" : "text-good"}
                  >
                    {event.is_firing ? "fired" : "resolved"}
                  </span>
                </p>
                <p className="truncate text-muted">
                  <code>{event.series}</code> ·{" "}
                  {shown(conditions.get(event.alert) ?? "above", event.value)}
                </p>
                {event.told.map((told, index) => (
                  <p
                    key={index}
                    className={`mt-0.5 text-[12px] break-words ${told.state === "failed" ? "text-danger" : "text-faint"}`}
                  >
                    {outcome(told)}
                  </p>
                ))}
              </div>
              <span className="shrink-0 text-[12px] text-faint">
                {ago(event.at)}
              </span>
            </li>
          ))}
        </ol>
      )}
      {from !== null && (
        <p className="border-t border-line px-5 py-3 text-[12px] text-muted">
          Older entries made room for new ones. The history is complete since{" "}
          {moment(from)}.
        </p>
      )}
    </section>
  );
}

function ChannelsCard({
  channels,
  onManage,
}: {
  channels: Channel[] | undefined;
  onManage: () => void;
}) {
  return (
    <section className="rounded-xl border border-line bg-surface">
      <div className="flex items-center justify-between border-b border-line py-2.5 pr-2.5 pl-5">
        <h2 className="title text-[15px]">Channels</h2>
        <Button look="bare" size="small" onClick={onManage}>
          Manage
        </Button>
      </div>
      {channels?.length ? (
        <ul className="space-y-2.5 px-5 py-4">
          {channels.map((channel) => (
            <li key={channel.id} className="flex items-center gap-3 text-sm">
              <KindMark kind={channel.kind} />
              <span className="min-w-0 flex-1 truncate font-medium">
                {channel.name}
              </span>
              <span className="truncate text-[12px] text-faint">
                {channel.where}
              </span>
            </li>
          ))}
        </ul>
      ) : (
        <div className="px-5 py-5 text-sm text-muted">
          <p>Send alerts to Discord, Slack, or your own webhook.</p>
          <Button
            look="quiet"
            size="small"
            icon="plus"
            className="mt-3"
            onClick={onManage}
          >
            Add a channel
          </Button>
        </div>
      )}
    </section>
  );
}

const IDEAS: {
  title: string;
  text: string;
  icon: "up" | "down" | "pause";
  rule: Partial<AlertRule>;
}[] = [
  {
    title: "Too high",
    text: "The average climbs past a limit, such as a hot room or a slow page.",
    icon: "up",
    rule: { condition: "above" },
  },
  {
    title: "Too low",
    text: "A value drops under what it should be, such as free disk or a battery.",
    icon: "down",
    rule: { condition: "below" },
  },
  {
    title: "Stopped reporting",
    text: "A sensor, job, or server has sent nothing for a while.",
    icon: "pause",
    rule: { condition: "missing", window_ms: 15 * MINUTE, for_ms: 0 },
  },
];

function Empty({ onPick }: { onPick: (rule: Partial<AlertRule>) => void }) {
  return (
    <section className="overflow-hidden rounded-xl border border-line bg-surface">
      <div className="relative px-6 py-10 text-center sm:px-10 sm:py-12">
        <div
          aria-hidden
          className="pointer-events-none absolute inset-x-0 top-0 h-40 bg-[radial-gradient(60%_100%_at_50%_0%,var(--accent-soft),transparent)]"
        />
        <span className="relative mx-auto grid size-12 place-items-center rounded-xl border border-line bg-surface text-accent shadow-sm">
          <Icon name="bell" size={22} />
        </span>
        <h2 className="title relative mt-4 text-xl">
          Know when something goes wrong
        </h2>
        <p className="relative mx-auto mt-2 max-w-[50ch] text-sm text-muted">
          An alert watches a metric every minute, for each of its series, and
          tells Discord, Slack, or your webhook when it fires and when it's fine
          again.
        </p>
      </div>
      <div className="grid border-t border-line sm:grid-cols-3">
        {IDEAS.map((idea) => (
          <button
            key={idea.title}
            type="button"
            onClick={() => onPick(idea.rule)}
            className="group border-line p-5 text-left transition-colors not-first:border-t hover:bg-sunken sm:not-first:border-t-0 sm:not-first:border-l"
          >
            <span className="flex items-center gap-2 font-semibold">
              <Icon name={idea.icon} size={16} className="text-accent" />
              {idea.title}
              <Icon
                name="right"
                size={14}
                className="ml-auto text-faint transition-transform group-hover:translate-x-0.5"
              />
            </span>
            <span className="mt-1.5 block text-[13px] text-muted">
              {idea.text}
            </span>
          </button>
        ))}
      </div>
    </section>
  );
}

function RuleForm({
  id,
  initial,
  channels,
  onManageChannels,
  onDone,
  onCancel,
}: {
  id?: string;
  initial: AlertRule;
  channels: Channel[];
  onManageChannels: () => void;
  onDone: () => void;
  onCancel: () => void;
}) {
  const { database, metrics } = useDatabase();
  const [rule, setRule] = useState(initial);
  const first = useMemo(() => splitSelector(initial.selector), [initial.selector]);
  const [metric, setMetric] = useState(first.metric);
  const [filters, setFilters] = useState<Filter[]>(first.filters);
  const [error, setError] = useState<unknown>();
  const [isBusy, setBusy] = useState(false);
  const change = (part: Partial<AlertRule>) =>
    setRule((rule) => ({ ...rule, ...part }));
  const selector = joinSelector(metric, filters);
  const plain = metric.includes("{") ? "" : metric.trim();
  const labels = useResource(
    plain ? `${database.id}/${plain}` : null,
    (signal) =>
      get<Label[]>(
        `/databases/${database.id}/metrics/${encodeURIComponent(plain)}/labels`,
        signal,
      ),
  );
  const isMissing = rule.condition === "missing";

  const save = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    const name = rule.name.trim() || defaultName(metric, rule.condition);
    try {
      const body = { ...rule, name, selector };
      if (id) await call("PUT", `/databases/${database.id}/alerts/${id}`, body);
      else await call("POST", `/databases/${database.id}/alerts`, body);
      say(`${name} is saved`);
      onDone();
    } catch (error) {
      setError(error);
      setBusy(false);
    }
  };

  return (
    <form onSubmit={save} className="space-y-6">
      <Step number={1} title="What to watch">
        <div className="grid gap-4 sm:grid-cols-2">
          <label className="block">
            <span className="text-sm font-semibold">Metric</span>
            <input
              list="alert-metrics"
              required
              value={metric}
              onChange={(event) => setMetric(event.target.value)}
              placeholder="temperature"
              spellCheck={false}
              className="mt-1.5 block h-10 w-full rounded-md border border-line-strong bg-surface px-3 font-mono text-[14px] outline-offset-0 placeholder:text-faint"
            />
            <datalist id="alert-metrics">
              {metrics.data?.metrics.map((metric) => (
                <option key={metric.name} value={metric.name} />
              ))}
            </datalist>
          </label>
          <Field
            label="Name"
            value={rule.name}
            onChange={(event) => change({ name: event.target.value })}
            placeholder={
              defaultName(metric, rule.condition) || "Kitchen too hot"
            }
            maxLength={60}
          />
        </div>
        {!metric.includes("{") && (
          <div className="mt-4">
            <p className="text-sm font-semibold">Only series where</p>
            <div className="mt-1.5 space-y-2">
              {filters.map((filter, index) => {
                const values =
                  labels.data?.find((label) => label.name === filter.name)
                    ?.values ?? [];
                const set = (part: Partial<Filter>) =>
                  setFilters((filters) =>
                    filters.map((other, at) =>
                      at === index ? { ...other, ...part } : other,
                    ),
                  );
                return (
                  <div key={index} className="flex items-center gap-2">
                    <select
                      aria-label="Label"
                      value={filter.name}
                      onChange={(event) =>
                        set({ name: event.target.value, value: "" })
                      }
                      className="h-9 min-w-0 flex-1 rounded-md border border-line-strong bg-surface px-2.5 font-mono text-[13px]"
                    >
                      <option value="">Label…</option>
                      {filter.name &&
                        !labels.data?.some(
                          (label) => label.name === filter.name,
                        ) && <option value={filter.name}>{filter.name}</option>}
                      {labels.data?.map((label) => (
                        <option key={label.name} value={label.name}>
                          {label.name}
                        </option>
                      ))}
                    </select>
                    <span className="text-muted">=</span>
                    <input
                      aria-label="Value"
                      list={`alert-values-${index}`}
                      value={filter.value}
                      onChange={(event) =>
                        set({ value: asOffered(event.target.value, values) })
                      }
                      placeholder="value"
                      className="h-9 min-w-0 flex-1 rounded-md border border-line-strong bg-surface px-2.5 font-mono text-[13px] placeholder:text-faint"
                    />
                    <datalist id={`alert-values-${index}`}>
                      {values.map((value) => (
                        <option key={value} value={value} />
                      ))}
                    </datalist>
                    <IconButton
                      icon="close"
                      label="Remove this filter"
                      onClick={() =>
                        setFilters((filters) =>
                          filters.filter((_, at) => at !== index),
                        )
                      }
                    />
                  </div>
                );
              })}
              <Button
                look="bare"
                size="small"
                icon="plus"
                onClick={() =>
                  setFilters((filters) => [...filters, { name: "", value: "" }])
                }
              >
                {filters.length ? "Add another" : "Add a filter"}
              </Button>
              {!filters.length && (
                <span className="text-[13px] text-faint max-sm:block sm:ml-2">
                  Without one, every series of the metric is watched on its own.
                </span>
              )}
            </div>
          </div>
        )}
      </Step>

      <Step number={2} title="When to fire">
        <Segments
          label="Condition"
          options={CONDITIONS}
          value={rule.condition}
          onChange={(condition) => change({ condition })}
        />
        <div
          className={`mt-4 grid gap-4 ${isMissing ? "sm:grid-cols-2" : "sm:grid-cols-4"}`}
        >
          {!isMissing && (
            <>
              <Select
                label="Of the"
                value={rule.function}
                onChange={(event) =>
                  change({ function: event.target.value as AlertHow })
                }
              >
                {HOWS.map(([how, name]) => (
                  <option key={how} value={how}>
                    {name}
                  </option>
                ))}
              </Select>
              <Field
                label={rule.condition === "above" ? "Above" : "Below"}
                type="number"
                step="any"
                required
                value={
                  Number.isFinite(rule.threshold) ? String(rule.threshold) : ""
                }
                onChange={(event) =>
                  change({ threshold: event.target.valueAsNumber })
                }
              />
            </>
          )}
          <Select
            label={isMissing ? "Silent for" : "Over the last"}
            value={rule.window_ms}
            onChange={(event) =>
              change({ window_ms: Number(event.target.value) })
            }
          >
            {WINDOWS.map(([ms, name]) => (
              <option key={ms} value={ms}>
                {name}
              </option>
            ))}
          </Select>
          {!isMissing && (
            <Select
              label="Fire"
              value={rule.for_ms}
              onChange={(event) =>
                change({ for_ms: Number(event.target.value) })
              }
            >
              {HOLDS.map(([ms, name]) => (
                <option key={ms} value={ms}>
                  {name}
                </option>
              ))}
            </Select>
          )}
        </div>
        <Preview
          rule={{ ...rule, selector }}
          isReady={
            Boolean(metric.trim()) &&
            (isMissing || Number.isFinite(rule.threshold))
          }
        />
      </Step>

      <Step number={3} title="Who to tell">
        {channels.length ? (
          <div className="flex flex-wrap gap-2">
            {channels.map((channel) => {
              const isOn = rule.channel_ids.includes(channel.id);
              return (
                <label
                  key={channel.id}
                  className={`flex cursor-pointer items-center gap-2 rounded-lg border py-1.5 pr-3 pl-1.5 text-sm transition-colors ${isOn ? "border-accent bg-accent-soft" : "border-line hover:bg-sunken"}`}
                >
                  <input
                    type="checkbox"
                    className="sr-only"
                    checked={isOn}
                    onChange={() =>
                      change({
                        channel_ids: isOn
                          ? rule.channel_ids.filter(
                              (other) => other !== channel.id,
                            )
                          : [...rule.channel_ids, channel.id],
                      })
                    }
                  />
                  <KindMark kind={channel.kind} />
                  <span className="font-medium">{channel.name}</span>
                  {isOn && (
                    <Icon name="check" size={14} className="text-accent" />
                  )}
                </label>
              );
            })}
            <Button
              look="bare"
              size="small"
              icon="plus"
              onClick={onManageChannels}
            >
              Add a channel
            </Button>
          </div>
        ) : (
          <p className="text-sm text-muted">
            No channels yet, so this alert shows on this page only.{" "}
            <button
              type="button"
              className="font-semibold text-accent hover:underline"
              onClick={onManageChannels}
            >
              Add Discord, Slack, or a webhook
            </button>
          </p>
        )}
      </Step>

      {error !== undefined && <Problem>{messageOf(error)}</Problem>}
      {isTooMany(error) && (
        <p className="-mt-3 text-sm">
          <Link
            to="/app/billing"
            className="font-semibold text-accent hover:underline"
          >
            See Pro, with room for 25 alerts
          </Link>
        </p>
      )}
      <div className="flex justify-end gap-2 border-t border-line pt-5">
        <Button look="quiet" onClick={onCancel}>
          Cancel
        </Button>
        <Button type="submit" isBusy={isBusy}>
          {id ? "Save changes" : "Create alert"}
        </Button>
      </div>
    </form>
  );
}

const isTooMany = (error: unknown) =>
  error instanceof Error && "code" in error && error.code === "TOO_MANY";

function defaultName(metric: string, condition: AlertCondition) {
  const name = (metric.split("{")[0] ?? "").trim();
  if (!name) return "";
  return `${name} ${condition === "above" ? "too high" : condition === "below" ? "too low" : "stopped"}`;
}

function Step({
  number,
  title,
  children,
}: {
  number: number;
  title: string;
  children: ReactNode;
}) {
  return (
    <section>
      <h3 className="mb-3 flex items-center gap-2.5 text-[15px] font-semibold">
        <span className="figures grid size-6 place-items-center rounded-full bg-sunken text-[12px] text-muted">
          {number}
        </span>
        {title}
      </h3>
      <div className="pl-[34px]">{children}</div>
    </section>
  );
}

/** What the rule would say now, asked again a moment after each change. */
function Preview({ rule, isReady }: { rule: AlertRule; isReady: boolean }) {
  const { database } = useDatabase();
  const [key, setKey] = useState<string | null>(null);
  const wanted = isReady ? JSON.stringify(rule) : null;
  useEffect(() => {
    const timer = setTimeout(() => setKey(wanted), 450);
    return () => clearTimeout(timer);
  }, [wanted]);
  const isRunning = database.state === "running";
  const preview = useResource(isRunning ? key : null, (signal) =>
    call<AlertPreview>(
      "POST",
      `/databases/${database.id}/alerts/preview`,
      JSON.parse(key!),
      signal,
    ),
  );

  let body: ReactNode;
  if (!isRunning)
    body = (
      <p className="text-muted">
        Start the database to see what this alert would say right now.
      </p>
    );
  else if (!wanted)
    body = (
      <p className="text-muted">
        Choose a metric to see what this alert would say right now.
      </p>
    );
  else if (preview.error)
    body = <p className="text-danger">{messageOf(preview.error)}</p>;
  else if (!preview.data)
    body = <p className="breathing text-muted">Asking the database…</p>;
  else if (!preview.data.series)
    body = (
      <p className="text-muted">
        {rule.condition === "missing"
          ? "No series of this metric sent anything in the last day."
          : "No series has points in this window yet."}{" "}
        The alert is saved all the same.
      </p>
    );
  else {
    const data = preview.data;
    body = (
      <>
        <p className="flex items-center gap-2 font-semibold">
          <span
            className={`size-2 rounded-full ${data.breached ? "bg-danger" : "bg-good"}`}
          />
          {data.breached
            ? `${plural(data.breached, "series", "series")} of ${data.series} would ${rule.for_ms && rule.condition !== "missing" ? "be pending" : "fire"} now`
            : `All ${plural(data.series, "series", "series")} are fine now`}
        </p>
        <ul
          className={`mt-2 space-y-1 ${preview.isLoading ? "opacity-60" : ""}`}
        >
          {data.readings.slice(0, 6).map((reading) => (
            <li
              key={reading.series}
              className="flex items-center gap-3 text-[13px]"
            >
              <code className="min-w-0 flex-1 truncate text-muted">
                {reading.series}
              </code>
              <span
                className={`figures font-semibold ${reading.is_breached ? "text-danger" : ""}`}
              >
                {shown(rule.condition, reading.value)}
              </span>
            </li>
          ))}
        </ul>
        {data.series > 6 && (
          <p className="mt-1 text-[12px] text-faint">
            and {data.series - 6} more
          </p>
        )}
      </>
    );
  }
  return (
    <div className="mt-4 rounded-lg border border-line bg-sunken/60 px-4 py-3 text-sm">
      <p className="mb-1.5 text-[11px] font-semibold tracking-wide text-muted uppercase">
        Right now
      </p>
      {body}
    </div>
  );
}

const HELP: Record<Channel["kind"], ReactNode> = {
  discord: (
    <>
      In Discord, open the channel's settings, then Integrations, Webhooks, New
      Webhook, and Copy Webhook URL.
    </>
  ),
  slack: (
    <>
      In Slack, add the Incoming Webhooks app to the channel, and copy its
      Webhook URL.
    </>
  ),
  webhook: (
    <>
      Nova sends JSON to this address, signed with the secret you'll see once
      it's added. Only HTTPS addresses on the public internet.{" "}
      <Link
        to="/docs/alerts#what-a-webhook-gets"
        className="font-semibold text-accent hover:underline"
      >
        What it gets
      </Link>
    </>
  ),
};
const PLACEHOLDER: Record<Channel["kind"], string> = {
  discord: "https://discord.com/api/webhooks/…",
  slack: "https://hooks.slack.com/services/…",
  webhook: "https://example.com/nova-alerts",
};

function ChannelsManager({
  channels,
  onChanged,
}: {
  channels: Channel[] | undefined;
  onChanged: () => void;
}) {
  const [kind, setKind] = useState<Channel["kind"]>("discord");
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [error, setError] = useState<unknown>();
  const [isBusy, setBusy] = useState(false);

  const add = async (event: FormEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(undefined);
    try {
      await call("POST", "/channels", {
        kind,
        name: name.trim() || KINDS.find(([other]) => other === kind)![1],
        url,
      });
      setName("");
      setUrl("");
      say("Channel added");
      onChanged();
    } catch (error) {
      setError(error);
    }
    setBusy(false);
  };

  return (
    <div className="space-y-6">
      {channels && channels.length > 0 && (
        <ul className="divide-y divide-line rounded-lg border border-line">
          {channels.map((channel) => (
            <ChannelRow
              key={channel.id}
              channel={channel}
              onChanged={onChanged}
            />
          ))}
        </ul>
      )}
      <form
        onSubmit={add}
        className="rounded-lg border border-line bg-sunken/50 p-4 sm:p-5"
      >
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h3 className="font-semibold">Add a channel</h3>
          <Segments
            label="Kind"
            options={KINDS}
            value={kind}
            onChange={(kind) => (setKind(kind), setError(undefined))}
          />
        </div>
        <div className="mt-4 grid gap-4 sm:grid-cols-[minmax(0,1fr)_minmax(0,2fr)]">
          <Field
            label="Name"
            value={name}
            onChange={(event) => setName(event.target.value)}
            placeholder={kind === "webhook" ? "On-call" : "#alerts"}
            maxLength={60}
          />
          <Field
            label="Webhook URL"
            type="url"
            required
            value={url}
            onChange={(event) => setUrl(event.target.value)}
            placeholder={PLACEHOLDER[kind]}
            spellCheck={false}
          />
        </div>
        <p className="mt-2 text-[13px] text-muted">{HELP[kind]}</p>
        {error !== undefined && (
          <div className="mt-4">
            <Problem>{messageOf(error)}</Problem>
          </div>
        )}
        <div className="mt-4 flex justify-end">
          <Button type="submit" icon="plus" isBusy={isBusy}>
            Add channel
          </Button>
        </div>
      </form>
    </div>
  );
}

function ChannelRow({
  channel,
  onChanged,
}: {
  channel: Channel;
  onChanged: () => void;
}) {
  const [result, setResult] = useState<{ ok: boolean; text: string }>();
  const [isBusy, setBusy] = useState<"test" | "delete">();
  const test = async () => {
    setBusy("test");
    setResult(undefined);
    try {
      await call("POST", `/channels/${channel.id}/test`);
      const text = "Sent. Look for it in the channel.";
      setResult({ ok: true, text });
      say(text);
    } catch (error) {
      setResult({ ok: false, text: messageOf(error) });
      say(messageOf(error));
    }
    setBusy(undefined);
  };
  const remove = async () => {
    if (
      !confirm(`Delete the channel "${channel.name}"? Alerts stop telling it.`)
    )
      return;
    setBusy("delete");
    try {
      await call("DELETE", `/channels/${channel.id}`);
      say(`${channel.name} is deleted`);
      onChanged();
    } catch (error) {
      setResult({ ok: false, text: messageOf(error) });
      say(messageOf(error));
      setBusy(undefined);
    }
  };
  return (
    <li className="p-4">
      <div className="flex flex-wrap items-center gap-3">
        <KindMark kind={channel.kind} isLarge />
        <div className="min-w-0 flex-1">
          <p className="truncate font-semibold">{channel.name}</p>
          <p className="truncate text-[13px] text-muted">
            {KINDS.find(([kind]) => kind === channel.kind)![1]} ·{" "}
            {channel.where}
          </p>
        </div>
        <Button
          look="quiet"
          size="small"
          isBusy={isBusy === "test"}
          onClick={test}
        >
          Send a test
        </Button>
        <IconButton
          icon="trash"
          label={`Delete ${channel.name}`}
          disabled={Boolean(isBusy)}
          onClick={remove}
        />
      </div>
      {channel.secret && (
        <div className="mt-3 flex items-center gap-2 rounded-md bg-sunken py-1 pr-1 pl-3 text-[13px]">
          <span className="text-muted">Signing secret</span>
          <code className="min-w-0 flex-1 truncate">{channel.secret}</code>
          <CopyButton text={channel.secret} look="icon" />
        </div>
      )}
      {result && (
        <p
          className={`mt-2 text-[13px] ${result.ok ? "text-good" : "text-danger"}`}
        >
          {result.text}
        </p>
      )}
    </li>
  );
}
