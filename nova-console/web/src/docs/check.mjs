// Finds mistakes in the docs that a browser wouldn't show: links to nowhere, files that moved, and examples that
// can't be read. From nova-console/web:
//
//   node src/docs/check.mjs
//
// With NOVA_URL and NOVA_KEY, it also sends every example request, so use a database that nobody needs.
import { readdirSync, readFileSync } from "node:fs";
import { build } from "./site.ts";
import { ENTRIES } from "./outline.ts";

const repository = new URL("../../../../", import.meta.url);
const read = (address) => { try { return readFileSync(address, "utf8"); } catch { return undefined; } };
const site = build((slug) => read(new URL(`pages/${slug}.md`, import.meta.url)), (path) => read(new URL(path, repository)));
const problems = [...site.problems];

const figures = new Set([...read(new URL("figures.tsx", import.meta.url)).matchAll(/^  "?([a-z]+)"?: \w+,$/gm)].map((match) => match[1]));
const addresses = new Map(site.pages.map((page) => [`/docs/${page.slug}`, new Set(page.headings.map((heading) => heading.id))]));
for (const file of readdirSync(new URL("pages/", import.meta.url))) if (!ENTRIES.some(({ slug }) => `${slug}.md` === file)) problems.push(`${file} isn't in the outline`);

const requests = [];
const look = (page, part) => {
  if (Array.isArray(part)) return part.forEach((part) => look(page, part));
  if (!part || typeof part !== "object") return;
  if (part.type === "link") {
    const [path, anchor] = part.href.split("#");
    if (path.startsWith("/docs") && path !== "/docs" && !addresses.has(path)) problems.push(`${page.slug} links to ${path}, which doesn't exist`);
    else if (anchor && path.startsWith("/docs/") && !addresses.get(path).has(anchor)) problems.push(`${page.slug} links to ${part.href}, which doesn't exist`);
    else if (part.href.includes("github.com/adelekecode/Nova/blob/main/") && read(new URL(path.split("/blob/main/")[1], repository)) === undefined) problems.push(`${page.slug} links to ${part.href}, which isn't in the repository`);
  }
  if (part.type === "figure" && !figures.has(part.name)) problems.push(`${page.slug} has an unknown figure ${part.name}`);
  if (part.type === "code" && (part.language === "request" || part.language === "json")) {
    try { const body = JSON.parse(part.text); if (part.language === "request") requests.push([page.slug, part.details, body]); } catch (error) { problems.push(`${page.slug}: ${error.message} in ${part.text}`); }
  }
  for (const value of Object.values(part)) if (typeof value === "object") look(page, value);
};
for (const page of site.pages) look(page, page.blocks);

const { NOVA_URL, NOVA_KEY } = process.env;
if (NOVA_URL && NOVA_KEY) {
  for (const [slug, path, body] of requests) {
    const answer = await fetch(`${NOVA_URL}/v1/${path}`, { method: "POST", headers: { authorization: `Bearer ${NOVA_KEY}`, "content-type": "application/json" }, body: JSON.stringify(body) });
    const text = await answer.text();
    if (!answer.ok) problems.push(`${slug}: ${JSON.stringify(body)} was answered with ${answer.status} ${text}`);
    else console.log(`${slug}: ${path} ${JSON.stringify(body)}\n  ${text.slice(0, 300)}`);
    await new Promise((resolve) => setTimeout(resolve, 60));
  }
}
for (const problem of problems) console.error(problem);
console.log(`${site.pages.length} pages, ${site.sections.length} sections, ${requests.length} requests, ${problems.length} problems`);
process.exitCode = problems.length ? 1 : 0;
