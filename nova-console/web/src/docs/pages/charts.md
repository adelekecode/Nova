The console has two pages with charts. **Overview** shows how the whole database is doing, and **Explore** answers one question at a time.

## See how a database is doing

**Overview** opens when you choose a database. Choose *Hour*, *Day*, or *Week* at the top, and everything on the page follows.

| Part | What it tells you |
| --- | --- |
| The first sentence | Whether all series still report, or which one has gone silent, and when |
| The four figures | Points that arrive, questions, how long answers take, and storage. Choose one to draw it below |
| **Metrics** | Every series as a line of its own. With more than six, you see the average and the range around it |
| **What arrived, and when** | One row for each metric. An empty frame is a gap |
| **Room and access** | How much of each limit is used, and when your keys were last used |

Point at any moment, and all charts show their value for it. That helps to find out what else happened at the same time.

### When is a series silent?

Nova compares each series with itself. If it usually reports every 10 minutes, nobody needs to worry after 12. It counts as silent after five times its usual distance, and never before 3 minutes. The sentence at the top names it for a day. After that, somebody has probably taken the device away.

A hole in one row of **What arrived, and when** is one thing that stopped. A hole across all rows is usually your program or the network.

## Ask about one metric

In **Explore**, the question is a sentence. Every underlined word can be changed, and the chart follows at once:

> Show the **average** of **temperature** for **each series** over the last **hour** with a point every **30 seconds**

**+ filter** keeps only some series, such as one room. **+ comparison** draws the same time an hour, a day, or a week earlier as a dotted line, so you see whether today is unusual.

### Choose how to draw it

| Choice | Good for |
| --- | --- |
| **Lines** | A few series, and how they move |
| **Stacked** | Parts of a whole, such as requests of each server. It's only offered where adding up means something |
| **Heat map** | Many series. The one that is different stands out |
| **Table** | Exact values |

### Look closer

- **Move through time** with the strip below the chart. Drag its window, or make it wider or narrower.
- **See one series alone** by choosing its name. Choose it again to bring the others back.
- **Compare the figures** in the table: latest, lowest, average, and highest. Choose a column to sort by it.
- **See what is normal** in *How the values are spread*. It shows which values are common, and which are rare.

### Take it with you

- **Copy link** gives the address of exactly this view. Only your account can open it.
- **Export** saves the values of the chart as a file, one for each step. [All formats](query-data#export)
- **Ask this from a program** shows the same question as code.
- **Open in Query** takes the command to the page where you can change every part of it.

[Ranges and steps](time) and [Combine series](combine) explain what the words of the sentence do.
