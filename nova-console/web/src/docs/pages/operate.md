How to see whether a server that [you run yourself](run) is well, how to upgrade it, who deleted something, what happens when its disk is full, and what to do if a file is damaged.

## Find out what is wrong

Start the server with `--status-listen 127.0.0.1:7423`, and ask it:

```bash
curl -s http://127.0.0.1:7423/status
```

If something is wrong, a line starts with `problem:` and names a page that helps. [Every problem has one](https://github.com/adelekecode/Nova/blob/main/docs/guides/problems/README.md), which says whether data is at risk, what to do first, and when it is over. [Monitoring](#monitoring) has the rest.

## Upgrade to a new version

1. [Make a backup](https://github.com/adelekecode/Nova/blob/main/docs/OPERATIONS.md#backups). Until version 1.0, it is the only way back to the old version.
2. Stop the server.
3. Install the new version and start it. It opens the files that are there, and nothing has to be converted.

With replicas, upgrade them first and the primary last. [The guide to upgrades](https://github.com/adelekecode/Nova/blob/main/docs/guides/upgrades.md) has every step, also for going back.

## See who deleted something

`AUDIT` shows the newest administrative commands, with the time, the user, and the address of each. Deleted points, changed rules, backups, and logins that failed are among them. `nova-cli` shows a table:

```text
AUDIT 20
```

The record is in memory and starts again with the server, unless you [keep it in a file](https://github.com/adelekecode/Nova/blob/main/docs/OPERATIONS.md#who-did-what). [Who did what](commands#who-did-what) lists everything that it has.

@include docs/OPERATIONS.md#monitoring

@include docs/OPERATIONS.md#a-damaged-log

@include docs/OPERATIONS.md#repairing-damaged-segments

@include docs/OPERATIONS.md#listing-segments
