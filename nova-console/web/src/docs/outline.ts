/** Every page in its order: the address, the name, and what somebody finds there. */
export const OUTLINE = [
  ["Start", [
    ["what-nova-is", "What Nova is", "Points, series, metrics, and labels, without any code"],
    ["first-chart", "Your first chart", "From nothing to a chart of your own numbers"],
    ["charts", "Read your charts", "What the overview tells you, and how to ask about one metric"],
    ["query-data", "Query and see your data", "Ask in your own words, export, and watch points arrive"],
    ["dashboards", "Dashboards and saved queries", "Keep the charts you look at every day together"],
    ["alerts", "Alerts", "Be told when a value is too high, too low, or missing"],
    ["import", "Import a file", "Numbers from a CSV or Excel file, without any code"],
    ["not-yet", "What Nova can't do yet", "Read this before you rely on it"],
  ]],
  ["Use it over HTTP", [
    ["write", "Write points", "Send one value, or thousands at once"],
    ["ask", "Ask questions", "Every part of a question, and of its answer"],
    ["run-commands", "Run commands", "Nova's own language, in a request or in the console"],
    ["keys", "Keys", "Who can write, who can read, and what to do with a lost key"],
    ["errors", "Errors", "What went wrong, and whether to try again"],
    ["limits", "Limits", "How much fits, and how fast it can go"],
  ]],
  ["Get answers from numbers", [
    ["time", "Ranges and steps", "One value for the whole day, or one for each minute"],
    ["combine", "Combine series", "Each room, each floor, or everything together"],
    ["counters", "Counters and rates", "Numbers that only grow, such as all requests so far"],
    ["filters", "Filters", "Only the series that matter"],
    ["naming", "Choose metrics and labels", "The one decision that is hard to change later"],
  ]],
  ["Build something", [
    ["sensor", "A sensor or a script", "Readings that survive a bad connection"],
    ["servers", "Servers", "Processor, memory, and requests of each machine"],
    ["ai-tokens", "AI tokens and costs", "What each model uses, and what it costs"],
    ["grafana", "Grafana", "Show Nova in the dashboards that you have already"],
    ["prices", "Prices", "Follow a price, and find its highs and lows"],
  ]],
  ["Run Nova yourself", [
    ["run", "Install and start", "From the source, or with Docker"],
    ["kubernetes", "Kubernetes", "One server in a cluster, with or without Helm"],
    ["benchmarks", "Benchmarks", "How fast Nova is, and how that was measured"],
    ["configuration", "Configuration", "Every setting, its default, and what it does"],
    ["passwords", "Passwords and users", "Let other machines connect, and give each program rights and limits"],
    ["retention", "How long points are kept", "Limits for everything, or for some series"],
    ["deleting", "Delete points", "See what would go, and remove a value, a series, or a test"],
    ["rollups", "Rollups", "Keep a value per hour when the points are gone"],
    ["operate", "Watch and repair", "Health, upgrades, a full disk, damaged files, and who did what"],
    ["commands", "All commands", "The complete language, and nova-cli"],
    ["redis", "Redis clients", "Use Nova with a client that you know already"],
    ["python", "Python package", "Batches, retries, and queries"],
    ["node", "Node.js package", "The same for JavaScript and TypeScript"],
    ["rust", "Rust library", "The client that Nova Console itself uses"],
  ]],
] as const;

export type Entry = { slug: string; title: string; note: string; group: string };
export const ENTRIES: Entry[] = OUTLINE.flatMap(([group, pages]) => pages.map(([slug, title, note]) => ({ slug, title, note, group })));
