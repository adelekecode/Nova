Two pages show your data as a table. **Query** answers one question at a time, with or without help. **Data** shows the points themselves, also at the moment they arrive.

## Ask in your own words

Open **Query** and choose **Ask the assistant**. Say what you want to know, as you would to a colleague:

> Which room was warmest yesterday?

The assistant writes the query, runs it, and explains the result. The query is an ordinary one: you can change it, run it again, or use it in a program. You can also ask about a result that is already there, or what would be a good way to look at your data.

- **It can be wrong.** Look at the query before you rely on the answer.
- **It only reads.** It can't write, change, or delete anything.
- **It is Claude**, from Anthropic. Claude gets your question, the names of your metrics and labels with some of their values, and a summary of the result on the page. So keep secrets out of names and labels, [as always](naming).
- **There is a limit** of {{limits.assistant_questions}} questions a day for each account, and one for everybody together. Without the assistant, queries work as always.

Not every console has an assistant. If you don't see the button, whoever runs this one hasn't set it up.

## What counts as a question

A question counts when you ask it, also if you don't wait for the answer. That includes one that needs too many steps, or that the assistant declines.

It doesn't count if it fails for another reason, for example because the assistant is busy or can't be reached. If this happens again and again, the assistant stops for the day, because each try costs something. The same limit holds for unusually long questions together.

## Write a query yourself

Type in the line at the top. Suggestions show what can come next: Tab completes, and Enter runs. The arrow up brings back earlier queries. On the left are all metrics, and choosing one shows its last hour.

```nova
QUERY temperature -24h now AVG EVERY 15m BY room
```

**+** opens another query beside this one. Each keeps its result until you close the page. [Run commands](run-commands) explains the language.

To keep a query, choose **Save**: under a name, or as a chart on a [dashboard](dashboards).

## Work with the result

| You want to | Do this |
| --- | --- |
| Sort | Choose the name of a column. Once more turns the order around |
| Find something | Type in **Find in the rows** |
| See everything about a row | Choose the row |
| Compare series side by side | Choose **Column for each series** |
| See how it moves | Choose **Chart** |
| Copy one value | Choose it, and press Ctrl and C, or ⌘ and C on a Mac |

## Export

**Export** saves the rows that you see, with your order and what you searched for:

| Format | Good for |
| --- | --- |
| CSV | Spreadsheets, and most other programs |
| Excel | Excel, with real dates and numbers |
| JSON | Programs that read everything at once |
| JSON Lines | Programs that read line by line |
| Markdown | A table in a document |
| Nova commands | Storing the same points in another database. It's only there if the rows are points as they are stored |

CSV has every name exactly as it is stored, and a spreadsheet can take one that starts with `=` for a formula. If other people choose your names, use the Excel format for spreadsheets.

Times in files are in UTC. On the page, they are in your own time zone.

## See what is stored

**Data** shows every point of a metric, with the newest first. Older ones load while you scroll. Choose a period or **+ filter** to see less, and a row for its details and the command that stores the same point.

Finding and sorting work on the rows that are loaded. To look through everything, use a query.

## Watch points arrive

Choose **View live**. Every new point appears at the top at the moment it is stored, and the bar above shows how many arrive each second. Choose **Pause** to read in peace. New points wait until you go on.

**Everything, live** in the list does the same for all metrics together. It is the quickest way to see whether a new program really sends something.

If points come faster than about 4,000 a second, the page shows only a part of them and says so. All of them are stored.
