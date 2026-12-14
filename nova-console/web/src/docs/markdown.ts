/** Reads the Markdown of these docs and of Nova's repository. It knows what they use, and not more. */

export type Inline =
  | string
  | { type: "code"; text: string }
  | { type: "strong" | "em" | "sup"; children: Inline[] }
  | { type: "link"; href: string; children: Inline[] }
  | { type: "limit"; name: string };

export type Block =
  | { type: "heading"; level: number; id: string; children: Inline[] }
  | { type: "paragraph"; children: Inline[] }
  | { type: "code"; language: string; details: string; text: string }
  | { type: "list"; isOrdered: boolean; items: Block[][] }
  | { type: "table"; head: Inline[][]; rows: Inline[][][] }
  | { type: "aside"; kind: "note" | "important" | "careful"; children: Block[] }
  | { type: "figure"; name: string }
  | { type: "include"; file: string; section: string; isInner: boolean };

const KINDS: Record<string, "note" | "important" | "careful"> = {
  NOTE: "note", TIP: "note", IMPORTANT: "important", WARNING: "careful", CAUTION: "careful",
};

const INLINE = new RegExp([
  /\\([\\`*_{}[\]()#+\-.!|<>])/, // 1: an escaped character
  /(`+)(.+?)\2(?!`)/, // 2, 3: code
  /\*\*(.+?)\*\*(?!\*)/, // 4: strong
  /(?<![\w*])\*(?!\s)(.+?)(?<!\s)\*(?![\w*])/, // 5: emphasis
  /!?\[((?:[^[\]`]|`[^`]*`)*)\]\(([^()\s]*(?:\([^()\s]*\))?[^()\s]*)\)/, // 6, 7: a link
  /<(https?:[^>]+)>/, // 8: an address
  /<sup>(.+?)<\/sup>/, // 9
  /\{\{limits\.(\w+)\}\}/, // 10: a limit of the console
].map((part) => part.source).join("|"), "g");

export function parseInline(text: string): Inline[] {
  const parts: Inline[] = [];
  let end = 0;
  // A copy, because an expression remembers where it was, and this function calls itself.
  for (const match of text.matchAll(new RegExp(INLINE))) {
    if (match.index > end) parts.push(text.slice(end, match.index));
    end = match.index + match[0].length;
    const [, escaped, , code, strong, em, linked, href, address, sup, limit] = match;
    if (escaped) parts.push(escaped);
    else if (code !== undefined) parts.push({ type: "code", text: /^ .*\S.* $/.test(code) ? code.slice(1, -1) : code });
    else if (strong) parts.push({ type: "strong", children: parseInline(strong) });
    else if (em) parts.push({ type: "em", children: parseInline(em) });
    else if (href !== undefined) parts.push({ type: "link", href, children: parseInline(linked ?? "") });
    else if (address) parts.push({ type: "link", href: address, children: [address] });
    else if (sup) parts.push({ type: "sup", children: parseInline(sup) });
    else if (limit) parts.push({ type: "limit", name: limit });
  }
  if (end < text.length) parts.push(text.slice(end));
  return parts;
}

export const textOf = (parts: Inline[]): string =>
  parts.map((part) => (typeof part === "string" ? part : part.type === "code" ? part.text : part.type === "limit" ? "" : textOf(part.children))).join("");

/** The same names for headings as GitHub gives them, so that links in the repository work here too. */
export const slug = (text: string) => text.toLowerCase().replace(/[^\p{L}\p{N}\s_-]/gu, "").trim().replace(/\s/g, "-");

const LIST = /^(\s*)([-*]|\d+\.)\s+/;
const startsBlock = (line: string) => /^(#{1,6}\s|```|>|\||@(figure|include)\s)/.test(line) || /^\s*([-*]|1\.)\s/.test(line);
const cells = (line: string) => line.trim().replace(/^\||\|$/g, "").split(/(?<!\\)\|/).map((cell) => parseInline(cell.trim().replaceAll("\\|", "|")));

export function parse(source: string): Block[] {
  const ids = new Map<string, number>();
  const idOf = (text: string) => {
    const id = slug(text), used = ids.get(id) ?? 0;
    ids.set(id, used + 1);
    return used ? `${id}-${used}` : id;
  };
  return parseLines(source.replaceAll("\r", "").split("\n"), idOf);
}

function parseLines(lines: string[], idOf: (text: string) => string): Block[] {
  const blocks: Block[] = [];
  let at = 0;
  const take = (belongs: (line: string) => boolean) => {
    const start = at;
    while (at < lines.length && belongs(lines[at]!)) at++;
    return lines.slice(start, at);
  };
  while (at < lines.length) {
    const line = lines[at]!;
    const heading = /^(#{1,6})\s+(.*)$/.exec(line);
    const fence = /^```\s*(\S*)\s*(.*)$/.exec(line);
    const own = /^@(figure|include)\s+(\S+)(?:\s+(inner))?$/.exec(line);
    const list = LIST.exec(line);
    if (!line.trim() || /^(---+|\*\*\*+)\s*$/.test(line)) at++;
    else if (heading) {
      const children = parseInline(heading[2]!);
      blocks.push({ type: "heading", level: heading[1]!.length, id: idOf(textOf(children)), children });
      at++;
    } else if (fence) {
      at++;
      const text = take((line) => !line.startsWith("```")).join("\n");
      at++;
      blocks.push({ type: "code", language: fence[1]!, details: fence[2]!, text });
    } else if (own) {
      at++;
      const [file = "", section = ""] = own[2]!.split("#");
      blocks.push(own[1] === "figure" ? { type: "figure", name: file } : { type: "include", file, section, isInner: Boolean(own[3]) });
    } else if (line.startsWith(">")) {
      const inside = take((line) => line.startsWith(">")).map((line) => line.replace(/^>\s?/, ""));
      const kind = /^\[!(\w+)\]$/.exec(inside[0]!.trim())?.[1];
      blocks.push({ type: "aside", kind: KINDS[kind ?? ""] ?? "note", children: parseLines(kind ? inside.slice(1) : inside, idOf) });
    } else if (line.startsWith("|") && /^\|[\s:|-]+\|?$/.test(lines[at + 1] ?? "")) {
      const [head, , ...rows] = take((line) => line.startsWith("|"));
      blocks.push({ type: "table", head: cells(head!), rows: rows.map(cells) });
    } else if (list) {
      const indent = list[1]!.length, isOrdered = /\d/.test(list[2]!);
      const items: string[][] = [];
      while (at < lines.length) {
        const next = LIST.exec(lines[at]!);
        if (!next || next[1]!.length !== indent || /\d/.test(next[2]!) !== isOrdered) break;
        const width = next[0].length;
        const first = lines[at++]!.slice(width);
        const rest = take((line) => !line.trim() || line.search(/\S/) > indent);
        // Empty lines at the end belong to what comes after the item.
        while (rest.length && !rest.at(-1)!.trim()) (rest.pop(), at--);
        items.push([first, ...rest.map((line) => line.slice(Math.min(width, Math.max(line.search(/\S/), 0))))]);
        const after = lines.slice(at).findIndex((line) => line.trim());
        if (after > 0 && LIST.exec(lines[at + after]!)?.[1]?.length === indent) at += after;
      }
      blocks.push({ type: "list", isOrdered, items: items.map((item) => parseLines(item, idOf)) });
    } else if (/^<\/?[a-z]/.test(line)) take((line) => Boolean(line.trim()));
    else {
      const start = at++;
      take((line) => Boolean(line.trim()) && !startsBlock(line));
      blocks.push({ type: "paragraph", children: parseInline(lines.slice(start, at).map((line) => line.trim()).join(" ")) });
    }
  }
  return blocks;
}
