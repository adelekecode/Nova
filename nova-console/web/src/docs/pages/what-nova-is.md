Nova is a database for numbers that change over time: how warm a room is, how busy a server is, what something costs. It keeps every number with the moment it belongs to, and answers questions about thousands of them at once.

## A point is a value with a time

Imagine a notebook next to a thermometer. Now and then, you write down the time and what the thermometer shows. Each line is a **point**: one number, and the moment it belongs to.

@figure notebook

That is everything Nova stores. There are no tables to plan, and no columns to choose.

## A series is the points of one thing

All the points from the thermometer in the kitchen belong together. They are a **series**, which is one line in a chart. A second thermometer in the cellar is a second series.

A series begins with its first point. You never have to create one.

## A metric says what, and labels say which one

Every series has a name with two parts:

@figure name

The **metric** is what you measure. A **label** is a word that tells series of the same metric apart, such as the room. A series can have several labels, or none.

The metric and all labels together are the name. If one label is different, it is another series:

@figure rooms

## A question is about many points

Nobody wants to read ten thousand points. What you want to know sounds more like this:

| In your words | In Nova's |
| --- | --- |
| What is the temperature in each room now? | `QUERY temperature -1h now LAST 1` |
| How warm was each room in every hour of the last day? | `QUERY temperature -24h now AVG EVERY 1h BY room` |
| When was the cellar too warm this week? | `QUERY temperature{room="cellar"} -7d now MAX EVERY 1h` |

You don't have to learn the words on the right. In the console, you choose the parts of a question from lists, and the chart follows. The words are there once you want to put a question into a program.

## When something else fits better

- **Names, addresses, and orders** belong in a database such as Postgres. Nova works well next to one.
- **Texts**, such as the lines of a log, don't fit. Nova stores only numbers.
- **A list of single events** doesn't fit either. A series has [one value for each millisecond](write#one-value-for-each-moment), so events are counted, not listed.
- **Anything you can't afford to lose** shouldn't be in Nova alone yet. [What Nova can't do yet](not-yet) says why.

## Nova and Nova Console

**Nova** is the database itself, a program that is open source. **Nova Console** is this website. It runs a Nova of its own for each of your databases, so that you don't have to. Programs reach it with [web requests](write).

You can also [run Nova yourself](run), on your own computer or server.
