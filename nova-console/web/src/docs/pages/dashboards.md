When you ask the same questions every day, keep them. A dashboard is a page of charts and numbers that update by themselves, and a saved query is a question with a name.

## Make a dashboard

Open **Dashboards** and choose **Make one from my metrics**. You get a chart for up to six of your metrics, and can change everything about them. Or start empty, and add one chart after the other.

Each chart has a menu with three dots:

| Choose | To |
| --- | --- |
| Change | Give it another query, title, form, or width |
| Open in Query | See the numbers behind it, or export them |
| Move forward, Move back | Change the order |
| Remove | Take it off the page. Its points stay in the database |

A chart can also be a **number**, which shows the newest value of each series, or a **table**.

## Add what you are looking at

On the pages **Explore** and **Query**, choose **Save**, and then **Add to a dashboard**. The chart asks the same question from now on.

It asks for times before now, so it moves on. In a query that you write yourself, use `-1h now` and not two fixed times, or the chart will always look the same:

```nova
QUERY temperature -1h now AVG EVERY 1m BY room
```

## Look at a longer time

The period at the top is for all charts together. **As saved** shows each one as you made it. With another choice, the steps of the charts change too if they would be too fine or too coarse. The choice is in the address of the page, so you can bookmark a dashboard for the whole week.

An open dashboard asks again every 10 seconds, and less often for longer periods. It rests while you look at another tab.

## Save a query

Choose **Save**, and then **Save with a name**. Saved queries are at the top of every new tab in **Query**, and in the list when you add a chart. Saving another one with the same name replaces it.

Only queries that read can be saved. The same holds for charts.

## How many there can be

| | |
| --- | --- |
| Dashboards | {{limits.dashboards}} for each database |
| Charts | {{limits.charts}} on each dashboard |
| Saved queries | {{limits.saved_queries}} for each database |

A dashboard belongs to its database. If you delete the database, its dashboards are gone too. Nobody else can see them yet.
