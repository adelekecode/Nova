Points can be deleted from a Nova that [you run yourself](run): a wrong value, a series, or everything from a test. **This can't be undone**, so look first.

> [!NOTE]
> Points in the console's databases can't be deleted one by one. You can [replace a value](write#one-value-for-each-moment), and everything expires by itself.

## See what would go

Put `EXPLAIN` in front of the command. It counts, and changes nothing. Here, `temperature` has a point for each minute of three hours, and a [rollup](rollups) keeps a value per hour:

```nova
EXPLAIN DELETE temperature{room="kitchen"} 1766534400000 1766539800000
```

```text name="Answer in nova-cli"
series                1
points                91
segments              1
bytes                 0
returning_points      0
rollups               1
blocks_lost           0
periods_removed       1
periods_recalculated  1
```

So 91 points would go. The rollup has a value for each hour: the range covers one hour whole, whose value would go too, and one in part, whose value would be calculated again from the points that are left. [Every number](#every-number-of-the-preview) is explained below.

To delete, send the same command without `EXPLAIN`. For every series that fits, put `MATCHING` in front of the name, as in `DELETE MATCHING temperature{room="kitchen"} ALL`.

## Every detail

@include docs/COMMANDS.md#deleting-points inner

## Every number of the preview

@include docs/COMMANDS.md#seeing-what-a-command-would-remove inner

## When the values leave the disk

@include docs/OPERATIONS.md#deleted-points inner
