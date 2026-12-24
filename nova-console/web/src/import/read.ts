// Reads tables from files that other programs wrote. Everything stays text here, as only the person who imports a
// file can say what its columns mean.

/** Rows of text, and where each one was in the file. `hasDecimalComma` is only a hint. */
export type Table = { rows: string[][]; lines: number[]; hasDecimalComma?: boolean;
  /** Texts with spaces around them, by row and column. `rows` has them without. */
  spaced?: Map<string, string>;
};
/** Where a cell is in `spaced`. */
export const placeOf = (row: number, column: number) => `${row}:${column}`;
export type Opened = { name: string; sheets: { name: string; read: () => Promise<Table> }[] };

/** More would take longer to read here than most people want to wait. */
export const MAX_FILE_BYTES = 50 * 1024 * 1024;
/** A small archive can become huge, also by intention. */
const MAX_UNPACKED_BYTES = 400 * 1024 * 1024;

/** A problem with the file, in words for the person who chose it. */
export class FileProblem extends Error {}

export async function openFile(file: File): Promise<Opened> {
  if (file.size > MAX_FILE_BYTES) throw new FileProblem("This file is larger than 50 MB. Split it into smaller ones, or write its points from a program.");
  if (!file.size) throw new FileProblem("This file is empty.");
  const start = new Uint8Array(await file.slice(0, 4).arrayBuffer());
  const is = (...bytes: number[]) => bytes.every((byte, index) => start[index] === byte);
  if (is(0xd0, 0xcf, 0x11, 0xe0)) throw new FileProblem("This is an old Excel file. Open it in Excel, save it as .xlsx or .csv, and choose the new file.");
  if (is(0x50, 0x4b)) return { name: file.name, sheets: await openWorkbook(await file.arrayBuffer()) };
  const text = decode(await file.arrayBuffer());
  if (text.includes("\u0000")) throw new FileProblem("This doesn't look like a table. Choose a CSV or an Excel file.");
  return openText(file.name, text);
}

export const openText = (name: string, text: string): Opened => ({ name, sheets: [{ name, read: async () => readRows(text) }] });

/** Text is UTF-8 almost always. Older programs on Windows write something else. */
function decode(data: ArrayBuffer): string {
  const [first, second] = new Uint8Array(data, 0, Math.min(2, data.byteLength));
  if (first === 0xff && second === 0xfe) return new TextDecoder("utf-16le").decode(data);
  if (first === 0xfe && second === 0xff) return new TextDecoder("utf-16be").decode(data);
  try { return new TextDecoder("utf-8", { fatal: true }).decode(data); } catch { return new TextDecoder("windows-1252").decode(data); }
}

/** What separates the columns: the character that most of the first lines have most often. */
function separatorOf(text: string): string {
  const lines = text.slice(0, 20_000).replace(/"(?:[^"]|"")*"/g, "").split(/\r\n|\n|\r/).filter((line) => line.trim()).slice(0, 20);
  let best = ",", most = 0;
  for (const separator of ["\t", ";", ",", "|"]) {
    // The middle one, as there can be a title above the table.
    const counts = lines.map((line) => line.split(separator).length - 1).sort((a, b) => a - b);
    const usual = counts[counts.length >> 1] ?? 0;
    if (usual > most) (best = separator, most = usual);
  }
  return best;
}

/** Reads values that are separated by commas, semicolons, or tabs. A value in quotes can have anything in it. */
export function readRows(text: string): Table {
  // Excel itself can say in the first line what separates the columns.
  const told = text.match(/^﻿?sep=(.)\r?\n/i);
  const separator = told?.[1] ?? separatorOf(text);
  const rows: string[][] = [], lines: number[] = [], spaced = new Map<string, string>();
  let at = told ? told[0].length : text.charCodeAt(0) === 0xfeff ? 1 : 0, line = told ? 2 : 1;
  while (at < text.length) {
    const row: string[] = [], start = line;
    for (;;) {
      let value = "";
      if (text[at] === '"') {
        let end = at + 1;
        for (;;) {
          const quote = text.indexOf('"', end);
          if (quote < 0) { value += text.slice(end); end = text.length; break; }
          value += text.slice(end, quote);
          end = quote + 1;
          if (text[end] !== '"') break;
          value += '"';
          end++;
        }
        line += value.split("\n").length - 1;
        at = end;
      }
      let end = at;
      while (end < text.length && text[end] !== separator && text[end] !== "\n" && text[end] !== "\r") end++;
      const whole = value + text.slice(at, end), cell = whole.trim();
      // Only between quotes, spaces can belong to the text.
      if (value && whole !== cell) spaced.set(placeOf(rows.length, row.length), whole);
      row.push(cell);
      at = end;
      if (text[at] !== separator) break;
      at++;
    }
    if (text[at] === "\r") at++;
    if (text[at] === "\n") at++;
    line++;
    if (row.some(Boolean)) (rows.push(row), lines.push(start));
  }
  return { rows, lines, hasDecimalComma: separator === ";", ...(spaced.size && { spaced }) };
}

/** The files in a ZIP archive, unpacked when they are asked for. */
function unzip(data: ArrayBuffer): (name: string) => Promise<string | undefined> {
  const view = new DataView(data), bytes = new Uint8Array(data), names = new TextDecoder();
  const broken = () => new FileProblem("This Excel file is damaged. Open it in Excel, save it again, and choose the new file.");
  let end = data.byteLength - 22;
  while (end >= 0 && view.getUint32(end, true) !== 0x06054b50) end--;
  if (end < 0) throw broken();
  const places = new Map<string, { method: number; size: number; at: number }>();
  let at = view.getUint32(end + 16, true);
  for (let left = view.getUint16(end + 10, true); left > 0; left--) {
    if (at + 46 > data.byteLength || view.getUint32(at, true) !== 0x02014b50) throw broken();
    const length = view.getUint16(at + 28, true);
    places.set(names.decode(bytes.subarray(at + 46, at + 46 + length)), { method: view.getUint16(at + 10, true), size: view.getUint32(at + 20, true), at: view.getUint32(at + 42, true) });
    at += 46 + length + view.getUint16(at + 30, true) + view.getUint16(at + 32, true);
  }
  return async (name) => {
    const place = places.get(name);
    if (!place) return undefined;
    const start = place.at + 30 + view.getUint16(place.at + 26, true) + view.getUint16(place.at + 28, true);
    const packed = bytes.slice(start, start + place.size);
    if (place.method === 0) return names.decode(packed);
    if (place.method !== 8) throw broken();
    const reader = new Blob([packed]).stream().pipeThrough(new DecompressionStream("deflate-raw")).getReader();
    const decoder = new TextDecoder();
    const parts: string[] = [];
    let size = 0;
    for (;;) {
      const { done, value } = await reader.read().catch(() => { throw broken(); });
      if (done) return parts.join("") + decoder.decode();
      size += value.length;
      if (size > MAX_UNPACKED_BYTES) {
        void reader.cancel();
        throw new FileProblem("This Excel file is too large once it is unpacked. Save the sheet as CSV, and choose that file.");
      }
      parts.push(decoder.decode(value, { stream: true }));
    }
  };
}

const ENTITIES: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'" };
const plain = (xml: string) => xml.replace(/&(?:#x([0-9a-f]+)|#(\d+)|(\w+));/gi, (all, hex?: string, decimal?: string, name?: string) => {
  if (name) return ENTITIES[name] ?? all;
  const code = parseInt(hex ?? decimal!, hex ? 16 : 10);
  return code <= 0x10ffff ? String.fromCodePoint(code) : all;
});
const attribute = (tag: string, name: string) => {
  const found = tag.match(new RegExp(`(?:^|\\s)${name}="([^"]*)"`));
  return found ? plain(found[1]!) : undefined;
};
const tags = (xml: string, name: string) => [...xml.matchAll(new RegExp(`<(?:\\w+:)?${name}\\b([^>]*)>`, "g"))].map((match) => match[1]!);
/** The text of a cell, which can be in several parts with different looks. What only says how to read it is left out. */
const textIn = (xml: string) => [...xml.replace(/<(?:\w+:)?rPh\b[\s\S]*?<\/(?:\w+:)?rPh>/g, "").matchAll(/<(?:\w+:)?t\b[^>]*?(?:\/>|>([\s\S]*?)<\/(?:\w+:)?t>)/g)].map((match) => plain(match[1] ?? "")).join("");

/** An Excel file. Its XML is searched and not turned into a tree, because the tree of a large sheet needs gigabytes. */
async function openWorkbook(data: ArrayBuffer): Promise<Opened["sheets"]> {
  const read = unzip(data);
  const book = await read("xl/workbook.xml");
  if (!book) throw new FileProblem("This isn't an Excel file. Choose an .xlsx or a CSV file.");
  const targets = new Map(tags((await read("xl/_rels/workbook.xml.rels")) ?? "", "Relationship").map((tag) => [attribute(tag, "Id"), attribute(tag, "Target")]));
  const is1904 = tags(book, "workbookPr").some((tag) => /^(1|true)$/.test(attribute(tag, "date1904") ?? ""));
  let shared: Promise<[texts: string[], dates: boolean[]]> | undefined;
  const loadShared = async (): Promise<[string[], boolean[]]> => {
    const texts = [...((await read("xl/sharedStrings.xml")) ?? "").matchAll(/<(?:\w+:)?si\b[^>]*?(?:\/>|>([\s\S]*?)<\/(?:\w+:)?si>)/g)].map((match) => textIn(match[1] ?? ""));
    return [texts, dateStyles((await read("xl/styles.xml")) ?? "")];
  };
  return tags(book, "sheet").flatMap((tag) => {
    const target = targets.get([...tag.matchAll(/\s\w+:id="([^"]*)"/g)][0]?.[1]);
    if (!target || attribute(tag, "state") === "veryHidden") return [];
    const path = target.startsWith("/") ? target.slice(1) : `xl/${target}`;
    return [{
      name: attribute(tag, "name") ?? "Sheet",
      read: async () => {
        shared ??= loadShared();
        const [texts, dates] = await shared;
        return readSheet((await read(path)) ?? "", texts, dates, is1904);
      },
    }];
  });
}

/** Which of the looks that cells can have are those of dates. Excel stores dates as numbers, and only the look tells. */
function dateStyles(xml: string): boolean[] {
  const own = new Map(tags(xml, "numFmt").map((tag) => [attribute(tag, "numFmtId"), attribute(tag, "formatCode") ?? ""]));
  const looks = xml.match(/<(?:\w+:)?cellXfs\b[\s\S]*?<\/(?:\w+:)?cellXfs>/)?.[0] ?? "";
  return tags(looks, "xf").map((tag) => {
    const id = attribute(tag, "numFmtId") ?? "0", code = own.get(id), number = Number(id);
    if (code !== undefined) return /[dmyhs]/i.test(code.replace(/"[^"]*"|\\.|\[(?!h+\]|m+\]|s+\])[^\]]*\]/gi, ""));
    return (number >= 14 && number <= 22) || (number >= 27 && number <= 36) || (number >= 45 && number <= 47) || (number >= 50 && number <= 58);
  });
}

const DAY = 86_400_000;
/** A date of Excel as text: days since 1900, in no time zone. */
function dateText(days: number, is1904: boolean): string {
  const time = Math.round((days + (is1904 ? 1462 : 0) - 25_569) * DAY);
  // Without a day, it is a time of day in a column of its own.
  if (days < 1) return new Date(Math.round(days * DAY)).toISOString().slice(11, 19);
  const at = new Date(time);
  if (Number.isNaN(at.getTime())) return String(days);
  const text = at.toISOString();
  return time % DAY === 0 ? text.slice(0, 10) : `${text.slice(0, 10)} ${text.slice(11, time % 1000 ? 23 : 19)}`;
}

/** The place of a column from its letters: A is 0, and AA is 26. */
const columnOf = (reference: string) => [...(reference.match(/^[A-Z]+/)?.[0] ?? "")].reduce((sum, letter) => sum * 26 + letter.charCodeAt(0) - 64, 0) - 1;

function readSheet(xml: string, texts: string[], dates: boolean[], is1904: boolean): Table {
  const rows: string[][] = [], lines: number[] = [], spaced = new Map<string, string>();
  let row: string[] = [], line = 0;
  const finish = () => {
    if (row.some(Boolean)) (rows.push(Array.from(row, (cell) => cell ?? "")), lines.push(line));
    row = [];
  };
  for (const match of xml.matchAll(/<(?:\w+:)?row\b([^>]*)>|<(?:\w+:)?c\b([^>]*?)(?:\/>|>([\s\S]*?)<\/(?:\w+:)?c>)/g)) {
    if (match[1] !== undefined) {
      finish();
      line = Number(attribute(match[1], "r")) || line + 1;
      continue;
    }
    const tag = match[2]!, inside = match[3] ?? "", kind = attribute(tag, "t");
    const stored = plain(inside.match(/<(?:\w+:)?v\b[^>]*>([\s\S]*?)<\/(?:\w+:)?v>/)?.[1] ?? "");
    const named = columnOf(attribute(tag, "r") ?? ""), column = named < 0 ? row.length : named;
    // The last column that Excel has.
    if (column > 16_383) continue;
    const whole = kind === "s" ? texts[Number(stored)] ?? "" : kind === "inlineStr" ? textIn(inside) : kind === "b" ? (stored === "1" ? "true" : "false") : kind === "e" ? ""
      : kind === undefined && stored && dates[Number(attribute(tag, "s") ?? 0)] ? dateText(Number(stored), is1904) : stored;
    row[column] = whole.trim();
    if (whole !== row[column]) spaced.set(placeOf(rows.length, column), whole);
  }
  finish();
  return { rows, lines, ...(spaced.size && { spaced }) };
}
