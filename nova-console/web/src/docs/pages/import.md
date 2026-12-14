If your numbers are in a spreadsheet or a CSV file, you don't need a program to store them. Drop the file on a page, check what its columns mean, and see the chart.

## Choose a file

Open **Data** and choose **Import a file**. In an empty database, the link is also on the overview. You can:

- drop a file on the page, or choose one: `.csv`, `.tsv`, `.txt`, or `.xlsx`, up to 50 MB
- copy rows in a spreadsheet, and paste them on the page

Old Excel files that end with `.xls` have to be saved as `.xlsx` first.

The file needs a column with the time, and at least one with numbers:

```text name="temperatures.csv"
time,room,temperature
2026-12-14 18:00,kitchen,21.5
2026-12-14 18:00,hall,19.2
2026-12-14 18:05,kitchen,21.7
```

## Check the columns

The console guesses what each column is, and shows the first rows. Change what is wrong:

| Choose | For |
| --- | --- |
| Time | When it was measured. If the date and the time are in two columns, choose this for both |
| Value | A number. Each of these columns becomes a metric, and you can give it a name |
| Label | Text that tells series apart, such as a room. [Choose metrics and labels](naming) |
| Metric name | The name of what was measured, if the file has different things in the same column |
| Leave out | Everything that you don't need |

A column that is different in almost every row, such as a number for each row or a comment, isn't a good label. Each of its values would become a series of its own.

## Check the times

- **Day or month first?** `03/04/2026` can be in March or in April. If no row makes it clear, choose it yourself.
- **Which time zone?** Most files don't say it. Choose yours, or UTC. Files that were [exported here](query-data#export) are in UTC.
- **Too old?** Points are kept for {{limits.retention_ms}}, so older ones are left out. If you only want to try Nova, you can move all times so that the last one is now.

Under the table, you see how many points there are, from when to when, and what can't be stored. Nothing is stored before you choose **Import**.

## While it runs

You can go to other pages, and start an import into another database. The progress stays at the side, and a click on it brings you back. Only keep the tab open, because the file is in your browser. If you close it too early, your browser asks first.

Several parts of the file are sent at the same time. If it has two values for the same series and time, only one of them is kept.

## If something stops it

If the server can't be reached, the console tries again for about two minutes by itself. **Go on** continues where it stopped. You can also import the same file again: a point with the same series and time [replaces the one before](write#one-value-for-each-moment), so nothing is there twice.

Your file isn't sent anywhere. The page reads it in your browser and only sends the points.

For files that are larger, or that come every day, [write the points from a program](write#many-points-at-once).
