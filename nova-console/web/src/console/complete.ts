import type { Label } from "../lib/api.ts";
import { labelOf, labelText, quoted } from "../lib/selector.ts";

/** Something that can be typed next, and what it means. */
export type Offer = { text: string; note?: string };
/** What fits at the end of the typed text: the place where the offers begin, and a sentence about what is expected. */
export type Completion = { start: number; offers: Offer[]; hint: string };
export type Known = {
  metrics: string[];
  labelsOf: (metric: string) => Label[];
};

const offers = (...list: [text: string, note?: string][]): Offer[] =>
  list.map(([text, note]) => ({ text, note }));

const COMMANDS = offers(
  ["QUERY", "Read or combine points"],
  ["LIST", "Names of metrics, labels, and series"],
  ["TOP", "What has the most series"],
  ["WRITE", "Store one point"],
  ["EXPLAIN", "What a query costs"],
  ["MEMORY", "How much memory series use"],
  ["INFO", "State of the server"],
  ["RANGE", "Points of exactly one series"],
  ["RETENTION", "How long points are kept"],
  ["PING", "Check that it answers"],
);
const OPERATIONS = offers(
  ["AVG", "Average"],
  ["MAX", "Highest value"],
  ["MIN", "Lowest value"],
  ["SUM", "Sum"],
  ["COUNT", "Number of points"],
  ["RATE", "Increase per second"],
  ["LAST", "The newest points"],
  ["FIRST", "The oldest points"],
);
const FROM = offers(
  ["-1h", "An hour ago"],
  ["-15m", "15 minutes ago"],
  ["-6h", "6 hours ago"],
  ["-24h", "A day ago"],
  ["-7d", "A week ago"],
  ["-30d", "30 days ago"],
);
const NOW = offers(["now"]);
const LENGTHS = offers(
  ["1m", "A minute"],
  ["10s", "10 seconds"],
  ["5m", "5 minutes"],
  ["15m", "15 minutes"],
  ["1h", "An hour"],
  ["1d", "A day"],
);
const EVERY = offers(["EVERY", "One value for each step"]),
  GROUP = offers(
    ["COMBINED", "All series together"],
    ["BY", "Combine by label"],
  );
const LISTED = offers(
  ["METRICS", "All metrics"],
  ["LABELS", "Labels of a metric"],
  ["VALUES", "Values of a label"],
  ["SERIES", "Series of a metric"],
);

const START =
  "The beginning: a time ago such as -1h, or milliseconds since 1970";
const END = "The end: now, or another time";
const SELECTOR = 'A metric, also with conditions such as {room="kitchen"}';

type Expected = {
  offers?: Offer[];
  takes?: "selector" | "labels";
  hint: string;
};

/** What can follow these complete words. */
function following(words: string[], known: Known): Expected {
  const upper = words.map((word) => word.toUpperCase());
  const [name] = upper,
    rest = upper.slice(1),
    count = rest.length;
  const done: Expected = { hint: "Complete. Enter runs it" };
  const limits = (rest: string[]): Expected =>
    rest.at(-1) === "LIMIT"
      ? { offers: offers(["10"], ["100"]), hint: "How many" }
      : rest.at(-1) === "AFTER"
        ? { hint: "The last name that was shown" }
        : rest.includes("LIMIT")
          ? done
          : {
              offers: offers(
                ["LIMIT", "Show only some"],
                ["AFTER", "Go on after a name"],
              ),
              hint: done.hint,
            };
  const query = (given: string[]): Expected => {
    if (!given.length) return { takes: "selector", hint: SELECTOR };
    if (given.length === 1) return { offers: FROM, hint: START };
    if (given.length === 2) return { offers: NOW, hint: END };
    if (given.length === 3)
      return {
        offers: OPERATIONS,
        hint: "Complete for all points. Or say how to combine them",
      };
    const [operation, ...options] = given.slice(3);
    if (operation === "FIRST" || operation === "LAST")
      return options.length
        ? done
        : {
            offers: offers(["1"], ["10"], ["100"]),
            hint: "How many points of each series",
          };
    if (options.at(-1) === "EVERY")
      return {
        offers: LENGTHS,
        hint: "The length of a step, such as 30s, 5m, or 1h",
      };
    if (options.at(-1) === "BY")
      return {
        takes: "labels",
        hint: "One or more labels, with commas between them",
      };
    if (!options.length)
      return {
        offers: [...EVERY, ...GROUP],
        hint: "Complete for one value of each series. Or add steps",
      };
    return options.includes("BY") || options.includes("COMBINED")
      ? done
      : { offers: GROUP, hint: "Complete for each series. Or combine them" };
  };
  switch (name) {
    case undefined:
      return {
        offers: COMMANDS,
        hint: "Enter runs a command, and the up arrow brings back earlier ones",
      };
    case "QUERY":
      return query(rest);
    case "EXPLAIN":
      return !count
        ? { offers: offers(["QUERY"]), hint: "The query to explain" }
        : query(rest.slice(1));
    case "WRITE":
      return [
        {
          takes: "selector",
          hint: 'What was measured, such as temperature{room="kitchen"}',
        } as const,
        { offers: NOW, hint: "The time: now, or milliseconds since 1970" },
        { hint: "The value, such as 21.5" },
        done,
      ][Math.min(count, 3)]!;
    case "RANGE":
      return [
        {
          takes: "selector",
          hint: "One series with all of its labels",
        } as const,
        { offers: FROM, hint: START },
        { offers: NOW, hint: END },
        done,
      ][Math.min(count, 3)]!;
    case "MEMORY":
      return count
        ? done
        : {
            takes: "selector",
            hint: "Complete for everything. Or name a metric",
          };
    case "TOP":
      if (!count) return { offers: LISTED.slice(0, 3), hint: "What to count" };
      return rest[0] === "VALUES" && count === 1
        ? { takes: "labels", hint: "The label to look at" }
        : limits(rest.slice(1));
    case "LIST": {
      if (!count) return { offers: LISTED, hint: "What to list" };
      const options = rest.slice(1);
      if (
        rest[0] === "METRICS" ||
        options.some((word) => word === "LIMIT" || word === "AFTER")
      )
        return limits(options);
      if (rest[0] === "VALUES" && count === 1)
        return { takes: "labels", hint: "The label to look at" };
      return options.length < (rest[0] === "VALUES" ? 2 : 1)
        ? {
            takes: "selector",
            hint:
              rest[0] === "SERIES"
                ? SELECTOR
                : "Complete for all metrics. Or name one",
          }
        : limits(options);
    }
    default:
      return COMMANDS.some((command) => command.text === name)
        ? done
        : {
            hint: `${words[0]} isn't a command. ${known.metrics.includes(words[0]!) ? `Try QUERY ${words[0]} -1h now` : "Try QUERY, LIST, or TOP"}`,
          };
  }
}

/** Splits into words as the server does: spaces between braces or quotes belong to a word. */
function split(text: string): { words: string[]; start: number } {
  const words: string[] = [];
  let start = 0,
    inBraces = false,
    inQuotes = false;
  for (let at = 0; at < text.length; at++) {
    const letter = text[at];
    if (inQuotes && letter === "\\") at++;
    else if (letter === '"') inQuotes = !inQuotes;
    else if (inQuotes) continue;
    else if (letter === "{") inBraces = true;
    else if (letter === "}") inBraces = false;
    else if (letter === " " && !inBraces) {
      if (start < at) words.push(text.slice(start, at));
      start = at + 1;
    }
  }
  return { words, start };
}

/** What follows the last comma between braces. Commas in values don't separate conditions. */
function lastCondition(inside: string): string {
  let start = 0,
    inQuotes = false;
  for (let at = 0; at < inside.length; at++) {
    if (inQuotes && inside[at] === "\\") at++;
    else if (inside[at] === '"') inQuotes = !inQuotes;
    else if (inside[at] === "," && !inQuotes) start = at + 1;
  }
  return inside.slice(start);
}

/** What was typed first, then what contains it. Nothing is offered that is there already. */
function matching(list: Offer[], typed: string): Offer[] {
  const wanted = typed.toLowerCase();
  const starts = list.filter((offer) =>
    offer.text.toLowerCase().startsWith(wanted),
  );
  const found = wanted
    ? [
        ...starts,
        ...list.filter(
          (offer) =>
            !starts.includes(offer) &&
            offer.text.toLowerCase().includes(wanted),
        ),
      ]
    : list;
  return found.length === 1 && found[0]!.text === typed
    ? []
    : found.slice(0, 50);
}

/** The metric that a command is about, as soon as its name is complete. */
export function metricIn(text: string, metrics: string[]): string | undefined {
  const { words, start } = split(text);
  return metrics.find((metric) =>
    [...words, text.slice(start)].some(
      (word) => word === metric || word.startsWith(`${metric}{`),
    ),
  );
}

/** What can come next after this text. */
export function complete(text: string, known: Known): Completion {
  const { words, start } = split(text);
  const current = text.slice(start);
  const expected = following(words, known);
  const { hint } = expected;
  if (expected.takes === "labels") {
    const from = text.length - lastCondition(current).length;
    const metric = metricIn(text, known.metrics);
    const labels = (metric ? [metric] : known.metrics).flatMap((metric) =>
      known.labelsOf(metric).map((label) => label.name),
    );
    return {
      start: from,
      offers: matching(
        [...new Set(labels)].map((name) => ({ text: labelText(name) })),
        text.slice(from),
      ),
      hint,
    };
  }
  if (expected.takes !== "selector")
    return { start, offers: matching(expected.offers ?? [], current), hint };

  const brace = current.indexOf("{");
  if (brace < 0) {
    const isWhole =
      known.metrics.includes(current) && known.labelsOf(current).length > 0;
    return {
      start,
      offers: [
        ...(isWhole
          ? [{ text: `${current}{`, note: "Only some of its series" }]
          : []),
        ...matching(
          known.metrics.map((text) => ({ text })),
          current,
        ),
      ],
      hint,
    };
  }
  if (current.endsWith("}")) return { start, offers: [], hint };
  const labels = known.labelsOf(current.slice(0, brace));
  const inside = current.slice(brace + 1);
  const last = lastCondition(inside);
  const condition = last.match(/^\s*("(?:[^"\\]|\\.)*"|[\w.]+)(=~|!=|!~|=)(.*)$/s);
  if (!condition) {
    const typed = last.trimStart();
    return {
      start: text.length - typed.length,
      offers: matching(
        labels.map((label) => ({
          text: `${labelText(label.name)}="`,
          note: `${label.values.length} values`,
        })),
        typed,
      ),
      hint: "A label, and = with its value",
    };
  }
  const value = condition[3]!;
  if (/^"(?:[^"\\]|\\.)*"$/.test(value))
    return {
      start: text.length,
      offers: offers(["} ", "That's all"], [",", "Another condition"]),
      hint: "Close the braces, or add another condition",
    };
  const name = labelOf(condition[1]!);
  const values = labels.find((label) => label.name === name)?.values ?? [];
  return {
    start: text.length - value.length,
    offers: matching(
      values.map((value) => ({ text: quoted(value) })),
      value || '"',
    ),
    hint: "The value, in quotes",
  };
}
