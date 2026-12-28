# Test a program with a server of its own

Tests should use a real Nova, because it starts in moments, and an imitation behaves differently. **Never point tests at
a server with real data:** many of them delete points.

## Start one for the tests

It needs a directory and a port of its own, so that it can't meet your other server. A new directory for each run means
that no test sees the points of the last one:

```bash
nova-server --data-dir ./test-data --listen 127.0.0.1:7432
```

It is ready once it answers. In a script, wait for that and not for a number of seconds:

```bash
until nova-cli -p 7432 PING; do sleep 0.1; done
```

With `--listen 127.0.0.1:0`, the system chooses a free port, so several runs can't disturb each other. The line `Nova is
ready` in the output says which one, as in `address=127.0.0.1:49674`.

## Write tests that always give the same result

- **Use fixed times,** such as 1700000000000, and not the present. A query from `0` to `1800000000000` finds them.
  `nova-cli` also knows `now`, which a program has to replace by the time in milliseconds.
- Use names that belong to one test, such as `test_orders_1`, if several share the server.
- A point can be read as soon as its write has the answer `OK`. You don't have to wait.

```text
$ nova-cli -p 7432 BATCH test_orders 1700000000000 3 test_orders 1700000060000 4
OK
$ nova-cli -p 7432 QUERY test_orders 0 now SUM
test_orders
timestamp  value
0          7

(1 series, 1 points)
```

## Test what happens when something fails

These are the cases that programs forget most often:

| Case | How to cause it |
| --- | --- |
| The server is gone, and comes back | Stop it with Ctrl-C, write, and start it again with the same directory. Your program has to keep the points and send them again |
| A write is refused | Start the server with `--max-series 1`, and write two series. The second gets `SERIES_LIMIT`, which sending again doesn't help |
| The password is wrong | Start it with `--password-file`, and use another password |
| The points are older than the limit | Start it with `--retention 1h`, and write a point of yesterday. The answer is `OK`, but the point can't be read |

[Errors](../COMMANDS.md#errors) says for each code whether to send points again.

## Clean up

Stop the server, and delete its directory. On GitHub and similar services, start it with
[Docker](installing.md#with-docker), or build it once and keep the program.
