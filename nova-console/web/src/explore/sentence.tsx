import type { ReactNode } from "react";
import { periodText } from "../charts/line-chart.tsx";
import type { Label } from "../lib/api.ts";
import { comparisons, EARLIER, EVERY, everyOf, lengthOf, RANGES, SHOW, withMetric, type Filter, type View } from "./view.ts";

export { RANGES, SHOW, type View };

type Options = (readonly [string, string])[];
type ChoiceProps = { label: string; value: string; options: Options; groups?: { name: string; options: Options }[]; shown?: string; isCode?: boolean; onChange: (value: string) => void };

export function Choice({ label, value, options, groups = [], shown, isCode, onChange }: ChoiceProps) {
  const list = (options: Options) => options.map(([option, name]) => <option key={option} value={option}>{name}</option>);
  return (
    <span className="choice">
      <span className={`truncate ${isCode ? "font-mono text-[0.88em]" : ""}`} aria-hidden>{shown ?? options.find(([option]) => option === value)?.[1] ?? value}</span>
      <select aria-label={label} value={value} onChange={(event) => onChange(event.target.value)}>
        {list(options)}
        {groups.map((group) => <optgroup key={group.name} label={group.name}>{list(group.options)}</optgroup>)}
      </select>
    </span>
  );
}

const GONE = "\u0000", FIXED = "fixed";

type Props = {
  view: View;
  onChange: (view: View) => void;
  metrics: string[];
  labels: Label[];
  /** What can be chosen. Everything, if it is left out. */
  shows?: string[];
  ranges?: string[];
  hasDetails?: boolean;
  children?: ReactNode;
};

/** "Show the average of temperature for each room over the last hour." Every choice is a word of it. */
export function Sentence({ view, onChange, metrics, labels, shows = Object.keys(SHOW), ranges = Object.keys(RANGES), hasDetails }: Props) {
  const set = (change: Partial<View>) => onChange({ ...view, ...change });
  const free = labels.filter((label) => label.values.length && !view.where.some((filter) => filter.label === label.name));
  const length = lengthOf(view), every = everyOf(view);
  const steps = EVERY.filter(([name, , step]) => name === every || (length / step <= 1500 && length / step >= 4));
  const earlier = comparisons(view);
  const groups = [["", "each series"], ...labels.map((label) => [label.name, `each ${label.name}`]), ["*", "everything together"]] as [string, string][];
  const change = (filter: Filter, next?: Partial<Filter>) => set({ where: next ? view.where.map((other) => (other === filter ? { ...other, ...next } : other)) : view.where.filter((other) => other !== filter) });
  return (
    <p className="title flex flex-wrap items-baseline gap-x-[0.32em] gap-y-1.5 font-medium">
      Show the
      <Choice label="What to show" value={view.show} options={shows.map((show) => [show, SHOW[show as keyof typeof SHOW]] as const)} onChange={(show) => set({ show, every: "" })} />
      of
      <Choice label="Metric" value={view.metric} isCode options={(metrics.includes(view.metric) ? metrics : [view.metric, ...metrics]).map((metric) => [metric, metric] as const)} onChange={(metric) => onChange(withMetric(view, metric, shows.includes("rate")))} />
      {labels.length > 0 && <>for <Choice label="Group by" value={view.by} options={groups} onChange={(by) => set({ by })} /></>}
      {hasDetails && view.where.map((filter, index) => {
        const values = [...new Set([filter.value, ...(labels.find((label) => label.name === filter.label)?.values ?? [])])];
        return (
          <span key={filter.label} className="contents">
            {index ? "and" : "where"} <span className="max-w-full truncate" title={filter.label}>{filter.label}</span>
            <Choice label={`How ${filter.label} is compared`} value={filter.isNot ? "not" : "is"} options={[["is", "is"], ["not", "is not"], [GONE, "can be anything"]]} onChange={(how) => change(filter, how === GONE ? undefined : { isNot: how === "not" })} />
            <Choice label={`Value of ${filter.label}`} value={filter.value} isCode options={values.map((value) => [value, value] as const)} onChange={(value) => change(filter, { value })} />
          </span>
        );
      })}
      {hasDetails && free.length > 0 && (
        <Choice label="Add a filter" value="" shown="+ filter" options={[["", "Only where…"]]} groups={free.map((label) => ({ name: label.name, options: label.values.map((value) => [JSON.stringify([label.name, value]), value] as const) }))} onChange={(text) => {
          if (!text) return;
          const [label, value] = JSON.parse(text) as [string, string];
          set({ where: [...view.where, { label, value }] });
        }} />
      )}
      {view.period ? "during" : "over the last"}
      <Choice label="Period" value={view.period ? FIXED : view.range} shown={view.period && periodText(...view.period)} options={[...(view.period ? [[FIXED, periodText(...view.period)] as const] : []), ...ranges.map((range) => [range, view.period ? `the last ${RANGES[range]!.name}` : RANGES[range]!.name] as const)]} onChange={(range) => range !== FIXED && set({ range, every: "", period: undefined })} />
      {hasDetails && <>with a point every <Choice label="Distance between points" value={every} options={steps.map(([step, name]) => [step, name] as const)} onChange={(every) => set({ every })} /></>}
      {hasDetails && earlier.length > 0 && (
        <>
          {view.compare && "beside"}
          <Choice label="Compare with" value={view.compare ?? ""} shown={view.compare ? EARLIER[view.compare]!.name : "+ comparison"} options={[["", view.compare ? "nothing" : "Compare with…"], ...earlier.map(([name, { name: text }]) => [name, text] as const)]} onChange={(compare) => set({ compare: compare || undefined })} />
        </>
      )}
    </p>
  );
}
