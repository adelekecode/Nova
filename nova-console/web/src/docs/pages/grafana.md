If your team has Grafana, it can show the points of Nova beside everything else. Grafana asks Nova over HTTPS, like any other program.

> [!NOTE]
> This uses the questions of [Nova's own API](ask). Dashboards that are written in PromQL, the language of Prometheus, don't work with the console. They do with [a Nova of your own](https://github.com/adelekecode/Nova/blob/main/docs/PROMQL.md), and two of them [are ready to use](https://github.com/adelekecode/Nova/blob/main/deploy/grafana/README.md).

## Add Nova to Grafana

You need Grafana 11.6 or newer, or Grafana Cloud, and the right to add a data source there.

1. Make a key that can [only read](keys#what-a-key-can-do), on the page **Connect**.
2. In Grafana, open **Connections**, search for **Infinity**, and install it. It is a data source by Grafana itself that asks any web address.
3. Add a new data source of this kind, and name it `Nova`.
4. As authentication, choose **Bearer token**, and paste the key.
5. Enter `{{url}}` as the **Base URL**, and once more under **Allowed hosts**.
6. Save it.

The names and places of these fields can be a bit different in your version.

## Import a dashboard

The page **Connect** has a file for this: choose **Download the dashboard**. It has a chart for up to 12 of your metrics.

In Grafana, open **Dashboards**, choose **New** and **Import**, and drop the file there. Grafana asks which data source it belongs to. Choose the one you just made.

## Make a chart yourself

Add a panel with the data source, and set these fields:

| Field | Value |
| --- | --- |
| Type | JSON |
| Parser | Backend. Newer versions call it JSONata |
| Source | URL |
| Format | Time series |
| Method | POST |
| URL | `/v1/query` |
| Body | Raw, with the content type JSON |

This is the body:

```text name="Body"
{
  "metric": "temperature",
  "from": ${__timeFrom},
  "to": ${__timeTo},
  "show": "avg",
  "every": "auto",
  "by": ["room"],
  "format": "table"
}
```

Grafana puts the period of its page in the place of `${__timeFrom}` and `${__timeTo}`. With `"every": "auto"`, Nova chooses steps that fit this period. [Every part of a question](ask) works here too.

Then add three columns, with exactly these names:

| Selector | Type |
| --- | --- |
| `time` | Time (UNIX ms) |
| `series` | String |
| `value` | Number |

Grafana draws one line for each `series`. To see only its name in the legend, set the **Display name** of the panel to `${__field.labels.series}`.

## Keep within the limits

Each chart is a request, every time the dashboard refreshes. A database answers {{limits.reads_per_second}} in a second, for all programs together. If charts show [`TOO_MANY_REQUESTS`](errors), let the dashboard refresh less often.

You can set this up from a file as well. This is a data source for Grafana's own provisioning:

```yaml name="nova.yaml"
apiVersion: 1
datasources:
  - name: Nova
    type: yesoreyeram-infinity-datasource
    url: {{url}}
    jsonData:
      auth_method: bearerToken
      allowedHosts:
        - {{url}}
    secureJsonData:
      bearerToken: {{key}}
```
