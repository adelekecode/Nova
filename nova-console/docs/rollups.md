# Rollups in the console

A design to choose from. Nothing of it is built: the console refuses `ROLLUP` today.

**What people get.** A page Rollups for each database: choose a metric, a width such as one hour, and which of the smallest, largest, sum and count to keep. The page shows how far each rollup is and its warnings, and removes one. Queries, dashboards and alerts read `cpu:1h` like any metric.

**What decides the design:**

- **Each function is a series for each series it is made from.** With all four, 1,000 series become 5,000. Redis does the same: every rule of `TS.CREATERULE` writes to a series of its own. Free has 10,000 series for a database and Pro 50,000.
- **The time of a plan doesn't apply to rollups.** Nova deletes points after the 30 or 365 days that the console starts it with, but keeps rollups as long as their own `KEEP`, or forever. So the console has to set `KEEP` itself, and shorten it when Pro ends.
- **`ROLLUP REMOVE` keeps the values** as ordinary series, which still count. The console has to offer to delete them.

**How the series could count:**

| | How | For | Against |
| --- | --- | --- | --- |
| **A. Like all others** | They count towards the series of the plan | No change in Nova, and one number to understand. Nova already refuses a rollup that doesn't fit | Somebody with 2,500 series on Free can't have a rollup with all functions |
| **B. Apart** | A plan has a second number, such as as many series again for rollups | A rollup never takes room from the points | Nova has one limit for all series, so it needs a second one. More memory for the same price |
| **C. By number of rollups** | Free has 1 and Pro 10, and their series don't count | The easiest to explain | One rollup of 10,000 series costs far more than one of 10. It needs the same change as B, and a limit on memory anyway |

**How long values are kept** is the second choice: as long as the points of the plan, which only makes long charts faster, or longer, such as a year on Free and forever on Pro. The second is what rollups are for, and changes what a plan promises.

**Recommended: A,** with the hour as the usual width and only the largest value and the average (which needs the sum and the count) chosen at first, so that 1,000 series become 4,000. Before a rollup is made, the page shows how many series it adds: those of its selector, times the functions. Nova has no preview for that, so the console counts them, and Nova still refuses what doesn't fit.
