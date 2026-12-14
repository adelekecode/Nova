import { parse, textOf, type Block, type Inline } from "./markdown.ts";
import { ENTRIES, type Entry } from "./outline.ts";

export type Heading = { id: string; level: number; text: string };
export type Page = Entry & {
  blocks: Block[];
  headings: Heading[];
  /** Files of the repository that are shown on this page. */
  files: string[];
};
/** What the search finds: a heading with everything up to the next one. */
export type Section = { page: Page; id: string; heading: string; text: string };
export type Site = { pages: Page[]; sections: Section[]; problems: string[] };

const REPOSITORY = "https://github.com/adelekecode/Nova/blob/main/";

const walkInline = (parts: Inline[], change: (href: string) => string): Inline[] => parts.map((part) =>
  typeof part === "string" || part.type === "code" || part.type === "limit" ? part
    : part.type === "link" ? { ...part, href: change(part.href), children: walkInline(part.children, change) }
      : { ...part, children: walkInline(part.children, change) });

const withLinks = (blocks: Block[], change: (href: string) => string): Block[] => blocks.map((block) => {
  switch (block.type) {
    case "heading": case "paragraph": return { ...block, children: walkInline(block.children, change) };
    case "list": return { ...block, items: block.items.map((item) => withLinks(item, change)) };
    case "aside": return { ...block, children: withLinks(block.children, change) };
    case "table": return { ...block, head: block.head.map((cell) => walkInline(cell, change)), rows: block.rows.map((row) => row.map((cell) => walkInline(cell, change))) };
    default: return block;
  }
});

const textOfBlock = (block: Block): string => {
  switch (block.type) {
    case "heading": case "paragraph": return textOf(block.children);
    case "code": return block.text;
    case "list": return block.items.flat().map(textOfBlock).join(" ");
    case "aside": return block.children.map(textOfBlock).join(" ");
    case "table": return [block.head, ...block.rows].map((row) => row.map(textOf).join(" ")).join(" ");
    default: return "";
  }
};

/** Resolves `../a.md` as seen from a file of the repository. */
function resolve(from: string, path: string): string {
  const parts = from.split("/").slice(0, -1);
  for (const part of path.split("/")) part === ".." ? parts.pop() : part !== "." && part && parts.push(part);
  return parts.join("/");
}

/** A part of a file: what belongs to one heading, or everything but the title. */
function partOf(blocks: Block[], section: string, isInner: boolean): Block[] | undefined {
  if (!section) return blocks.filter((block) => block.type !== "heading" || block.level > 1);
  const start = blocks.findIndex((block) => block.type === "heading" && block.id === section);
  const heading = blocks[start];
  if (heading?.type !== "heading") return undefined;
  const length = blocks.slice(start + 1).findIndex((block) => block.type === "heading" && block.level <= heading.level);
  const part = blocks.slice(isInner ? start + 1 : start, length < 0 ? undefined : start + 1 + length);
  const lift = heading.level - (isInner ? 1 : 2);
  return part.map((block) => (block.type === "heading" ? { ...block, level: block.level - lift } : block));
}

/** A list of links to the headings below it. Every page of the docs already has one. */
const isContents = (block: Block): boolean => block.type === "list" && block.items.every(([first, ...rest]) =>
  first?.type === "paragraph" && !rest.length && first.children.every((part) => typeof part === "object" && part.type === "link" && part.href.startsWith("#")));

/** Puts all pages together from their texts. `own` are those of the docs, and `files` those of the repository. */
export function build(own: (slug: string) => string | undefined, files: (path: string) => string | undefined): Site {
  const problems: string[] = [];
  const places = new Map<string, string>();
  const drafts = ENTRIES.map((entry) => {
    const used = new Map<string, number>();
    const shown: string[] = [];
    const source = own(entry.slug);
    if (source === undefined) problems.push(`${entry.slug} has no text`);
    const parts = parse(source ?? "").flatMap((block): { blocks: Block[]; file?: string }[] => {
      if (block.type !== "include") return [{ blocks: [block] }];
      const { file, section, isInner } = block, text = files(file);
      const found = text === undefined ? undefined : partOf(parse(text), section, isInner);
      if (!found) return (problems.push(`${entry.slug} includes ${file}#${section}, which doesn't exist`), []);
      if (!shown.includes(file)) shown.push(file);
      if (!section || !places.has(file)) places.set(file, `/docs/${entry.slug}`);
      if (isInner) places.set(`${file}#${section}`, `/docs/${entry.slug}`);
      return [{ blocks: found.filter((block) => !isContents(block)), file }];
    });
    for (const { blocks, file } of parts) {
      for (const block of blocks) {
        if (block.type !== "heading") continue;
        const count = used.get(block.id) ?? 0;
        used.set(block.id, count + 1);
        const id = count ? `${block.id}-${count}` : block.id;
        if (file) places.set(`${file}#${block.id}`, `/docs/${entry.slug}#${id}`);
        block.id = id;
      }
    }
    return { entry, parts, shown };
  });

  const pages = drafts.map(({ entry, parts, shown }): Page => {
    const blocks = parts.flatMap(({ blocks, file }) => withLinks(blocks, (href) => {
      if (/^(https?:|mailto:|\/)/.test(href)) return href;
      const [path = "", anchor = ""] = href.split("#");
      const hash = anchor && `#${anchor}`;
      if (!file) return `/docs/${path || entry.slug}${hash}`;
      const target = path ? resolve(file, path) : file;
      return places.get(target + hash) ?? (anchor ? undefined : places.get(target)) ?? `${REPOSITORY}${target}${hash}`;
    }));
    const headings = blocks.flatMap((block) => (block.type === "heading" && block.level > 1 ? [{ id: block.id, level: block.level, text: textOf(block.children) }] : []));
    return { ...entry, blocks: blocks.filter((block) => block.type !== "heading" || block.level > 1), headings, files: shown };
  });

  const sections = pages.flatMap((page) => {
    const found: Section[] = [{ page, id: "", heading: "", text: page.note }];
    for (const block of page.blocks) {
      if (block.type === "heading") found.push({ page, id: block.id, heading: textOf(block.children), text: "" });
      else found.at(-1)!.text += ` ${textOfBlock(block)}`;
    }
    return found.map((section) => ({ ...section, text: section.text.replace(/\{\{\w+(\.\w+)?\}\}/g, "").replace(/\s+/g, " ").trim() }));
  });
  return { pages, sections, problems };
}
