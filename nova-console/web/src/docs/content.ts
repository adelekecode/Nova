import { build } from "./site.ts";

// Vite reads the options while it builds, so they can't be shared.
const own = import.meta.glob<string>("./pages/*.md", { query: "?raw", import: "default", eager: true });
// Shown from where they are kept, so that there is no second copy that could be wrong.
const files = import.meta.glob<string>([
  "../../../../README.md", "../../../../docs/{COMMANDS,OPERATIONS,REDIS}.md", "../../../../clients/{python,typescript}/package/README.md",
  "../../../../crates/client/README.md",
], { query: "?raw", import: "default", eager: true });

export const site = build((slug) => own[`./pages/${slug}.md`], (path) => files[`../../../../${path}`]);
if (import.meta.env.DEV) for (const problem of site.problems) console.error(`docs: ${problem}`);
