// How names and values of labels are written in commands and selectors. The server reads them in the same way.

const PLAIN = /^[A-Za-z_][A-Za-z0-9_.]*$/;
const SHORT: Record<string, string> = { "\n": "n", "\r": "r", "\t": "t" };

/** Any text in quotes, on one line. */
export const quoted = (text: string) =>
  `"${text.replace(/["\\\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, (letter) => {
    if (letter === '"' || letter === "\\") return `\\${letter}`;
    return `\\${SHORT[letter] ?? `u{${letter.charCodeAt(0).toString(16)}}`}`;
  })}"`;

/** The name of a label. In quotes, it can't become another part of a command, whatever it is. */
export const labelText = (name: string) =>
  PLAIN.test(name) ? name : quoted(name);

/** What was put in quotes, without them. Nothing if the server wouldn't understand it. */
export function unquoted(text: string): string | undefined {
  if (!/^"(?:[^"\\]|\\.)*"$/.test(text)) return undefined;
  let isKnown = true;
  const read = text
    .slice(1, -1)
    .replace(
      /\\(?:u\{([0-9a-f]{1,6})\}|(.))/gi,
      (_, code?: string, letter?: string) => {
        if (code !== undefined) {
          const number = parseInt(code, 16);
          if (number <= 0x10ffff && (number < 0xd800 || number > 0xdfff))
            return String.fromCodePoint(number);
        } else if (letter === '"' || letter === "\\") return letter;
        else {
          const found = Object.keys(SHORT).find((key) => SHORT[key] === letter);
          if (found) return found;
        }
        isKnown = false;
        return "";
      },
    );
  return isKnown ? read : undefined;
}

/** The name of a label as it was before `labelText`. */
export const labelOf = (text: string) =>
  text.startsWith('"') ? unquoted(text) : PLAIN.test(text) ? text : undefined;

export type Filter = { name: string; value: string };

const CONDITION =
  /^\s*("(?:[^"\\]|\\.)*"|[A-Za-z_][A-Za-z0-9_.]*)\s*=\s*("(?:[^"\\]|\\.)*")\s*(,|$)/;

/** Splits a selector into a metric and label filters. If it has more than simple ones, all of it is the metric. */
export function splitSelector(selector: string): {
  metric: string;
  filters: Filter[];
} {
  const whole = { metric: selector.trim(), filters: [] };
  const [, metric, inner] = /^([^{]+)\{(.*)\}$/s.exec(whole.metric) ?? [];
  if (metric === undefined || inner === undefined) return whole;
  const filters: Filter[] = [];
  for (let rest = inner, isMore = Boolean(inner.trim()); isMore; ) {
    const match = CONDITION.exec(rest);
    const name = labelOf(match?.[1] ?? ""),
      value = unquoted(match?.[2] ?? "");
    if (!match || !name || !value) return whole;
    filters.push({ name, value });
    rest = rest.slice(match[0].length);
    isMore = match[3] === ",";
  }
  return { metric: metric.trim(), filters };
}

/** Puts together what `splitSelector` split. Filters without a name or a value are left out. */
export function joinSelector(metric: string, filters: Filter[]): string {
  const written = filters
    .filter(({ name, value }) => name && value)
    .map(({ name, value }) => `${labelText(name)}=${quoted(value)}`);
  return metric.trim() + (written.length ? `{${written.join(",")}}` : "");
}

/** The offered value that somebody chose. A field of one line drops the line breaks of a value, and it would match nothing. */
export const asOffered = (text: string, offered: string[]) =>
  offered.includes(text)
    ? text
    : (offered.find((value) => value.replace(/[\r\n]/g, "") === text) ?? text);
