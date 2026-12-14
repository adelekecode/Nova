import { isCounter } from "../explore/view.ts";
import type { Metric } from "./api.ts";

/** The data source that asks Nova. It is made by Grafana itself, and Grafana calls it Infinity. */
const PLUGIN = "yesoreyeram-infinity-datasource";

/** A question that Grafana fills with the period on its page. */
export const questionFor = (metric: string, isTotal = isCounter(metric)) =>
  `{\n  "metric": ${JSON.stringify(metric)},\n  "from": \${__timeFrom},\n  "to": \${__timeTo},\n  "show": "${isTotal ? "rate" : "avg"}",\n  "every": "auto",\n  "format": "table"\n}`;

/** Enough for a first look, and few enough to load quickly. */
const MOST_PANELS = 12;

/** A dashboard for Grafana with a chart for each metric. Grafana asks which data source it belongs to. */
export function dashboardFor(database: string, metrics: Metric[]): string {
  const datasource = { type: PLUGIN, uid: "${DS_NOVA}" };
  const panels = metrics.slice(0, MOST_PANELS).map(({ name }, index) => ({
    id: index + 1,
    type: "timeseries",
    title: isCounter(name) ? `${name}, per second` : name,
    gridPos: { x: (index % 2) * 12, y: Math.floor(index / 2) * 8, w: 12, h: 8 },
    datasource,
    fieldConfig: { defaults: { displayName: "${__field.labels.series}" }, overrides: [] },
    targets: [{
      refId: "A",
      datasource,
      type: "json",
      source: "url",
      parser: "backend",
      format: "timeseries",
      url: "/v1/query",
      url_options: { method: "POST", body_type: "raw", body_content_type: "application/json", data: questionFor(name) },
      root_selector: "",
      columns: [
        { selector: "time", text: "time", type: "timestamp_epoch" },
        { selector: "series", text: "series", type: "string" },
        { selector: "value", text: "value", type: "number" },
      ],
      filters: [],
    }],
  }));
  return JSON.stringify({
    __inputs: [{ name: "DS_NOVA", label: "Nova", type: "datasource", pluginId: PLUGIN, pluginName: "Infinity" }],
    title: `${database} (Nova)`,
    tags: ["nova"],
    timezone: "browser",
    schemaVersion: 39,
    time: { from: "now-1h", to: "now" },
    refresh: "30s",
    panels,
  }, null, 2);
}
