"""The checks in ../checks.txt with redis-py. Run them with ../check.py."""

import secrets
import sys
import time

import redis

HOUR = 3_600_000
port, protocol = int(sys.argv[1]), int(sys.argv[2])
client = redis.Redis(host="127.0.0.1", port=port, protocol=protocol, decode_responses=True)
series = client.ts()

run = "r" + secrets.token_hex(4)  # So that names are new in every run.
kitchen, cellar = f"{run}:kitchen", f"{run}:cellar"
start = (int(time.time()) // 60 - 30) * 60_000  # A full minute, half an hour ago.
failed = False


def check(name, test):
    global failed
    try:
        test()
        print(f"ok {name}", flush=True)
    except Exception as error:
        failed = True
        print(f"FAILED {name}: {type(error).__name__}: {str(error)!r}", flush=True)


def equal(found, expected):
    assert found == expected, f"expected {expected!r}, got {found!r}"


def points(answer):
    return [(timestamp, value) for timestamp, value in answer]


def refused(send, message):
    try:
        answer = send()
    except redis.ResponseError as error:
        assert message in str(error), f"expected {message!r} in {str(error)!r}"
    else:
        raise AssertionError(f"expected an error, got {answer!r}")


def by_key(answer):
    """The labels and the points of each series. Their form depends on the version of the protocol."""
    if not isinstance(answer, dict):
        answer = {key: value for row in answer for key, value in row.items()}
    return {key: (value[0], value[-1]) for key, value in answer.items()}


def creates_a_series():
    equal(series.create(kitchen, retention_msecs=HOUR, labels={"run": run, "room": "kitchen"}), True)


def writes_the_time_of_the_server():
    written = series.add(f"{run}:now", "*", 1)
    assert abs(written - time.time() * 1000) < 60_000, written


def writes_many_points_in_one_command():
    series.add(cellar, start, 12, labels={"run": run, "room": "cellar"})
    found = series.madd([(kitchen, start + 1000, 22), (kitchen, start + 60_000, 25), (cellar, start + 60_000, 13)])
    equal(found, [start + 1000, start + 60_000, start + 60_000])


def writes_a_pipeline():
    # MULTI and EXEC, which redis-py would send by default, aren't supported.
    pipeline = series.pipeline(transaction=False)
    for i in range(10_000):
        pipeline.add(f"{run}:pipeline", start + i, i)
    equal(pipeline.execute(), [start + i for i in range(10_000)])
    equal(len(series.range(f"{run}:pipeline", "-", "+")), 10_000)


def reads_ranges_by_label():
    found = by_key(series.mrange(start, start + HOUR, [f"run={run}", "room=cellar"], with_labels=True))
    equal({key: (labels, points(values)) for key, (labels, values) in found.items()},
          {cellar: ({"run": run, "room": "cellar"}, [(start, 12), (start + 60_000, 13)])})


def finds_labels_in_names():
    for room, value in (("hall", 18), ("attic", 30)):
        equal(client.execute_command("WRITE", f'{run}:named{{run="{run}n",room="{room}"}}', start, value), "OK")
    equal(list(by_key(series.mget([f"run={run}n", "room=attic"]))), [f'{run}:named{{room="attic",run="{run}n"}}'])


def replaces_a_value():
    equal(series.add(kitchen, start, 20.5), start)
    equal(points(series.range(kitchen, start, start)), [(start, 20.5)])


def hides_old_points():
    name = f"{run}:old"
    series.create(name, retention_msecs=HOUR)
    for timestamp in (start - 2 * HOUR, start):
        try:
            series.add(name, timestamp, 1)
        except redis.ResponseError:
            pass  # It may be refused at once.
    equal(points(series.range(name, "-", "+")), [(start, 1)])


def sets_a_retention():
    equal(client.execute_command("RETENTION", "SET", f"{run}:rule", "30d"), "OK")
    assert f"{run}:rule 30d" in client.execute_command("RETENTION")


def runs_a_query():
    found = client.execute_command("QUERY", f"{run}:named", start, start, "AVG", "COMBINED")
    equal(found, f"SERIES 1 {run}:named 1 {start} 24")


def one_wrong_command_in_a_pipeline():
    pipeline = client.pipeline(transaction=False)
    pipeline.execute_command("TS.ADD", f"{run}:mixed", start, 1)
    pipeline.execute_command("TS.ADD", f"{run}:mixed", start, "warm")
    pipeline.execute_command("TS.ADD", f"{run}:mixed", start + 1, 2)
    first, second, third = pipeline.execute(raise_on_error=False)
    equal((first, third), (start, start + 1))
    assert isinstance(second, redis.ResponseError), second


def works_after_a_restart():
    print("restart", flush=True)
    input()
    # The first attempts can fail. Writing the same point again is safe.
    for _ in range(50):
        try:
            equal(series.add(kitchen, start + 120_000, 24), start + 120_000)
            return
        except redis.ConnectionError:
            time.sleep(0.2)
    raise AssertionError("no connection after 10 seconds")


check("connects", lambda: equal(client.ping(), True))
check("creates a series with labels and a retention", creates_a_series)
check("writes a point", lambda: equal(series.add(kitchen, start, 20), start))
check("writes a point with the time of the server", writes_the_time_of_the_server)
check("writes many points in one command", writes_many_points_in_one_command)
check("writes 10,000 points in one pipeline", writes_a_pipeline)
check("reads the newest point", lambda: equal(tuple(series.get(kitchen)), (start + 60_000, 25)))
check("reads a range", lambda: equal(points(series.range(kitchen, start, start + 1000)), [(start, 20), (start + 1000, 22)]))
check("reads a limited number of points", lambda: equal(points(series.range(kitchen, "-", "+", count=1)), [(start, 20)]))
check("reads averages per minute", lambda: equal(
    points(series.range(kitchen, "-", "+", aggregation_type="avg", bucket_size_msec=60_000)), [(start, 21), (start + 60_000, 25)]))
check("finds series by label", lambda: equal(sorted(by_key(series.mget([f"run={run}"]))), [cellar, kitchen]))
check("reads ranges by label", reads_ranges_by_label)
check("finds series by the labels in their names", finds_labels_in_names)
check("replaces a value that is written again", replaces_a_value)
check("hides points that are older than the retention", hides_old_points)
check("sets a retention for a metric", sets_a_retention)
check("runs a query of Nova", runs_a_query)
check("reports an unknown command", lambda: refused(lambda: client.get("a"), "unknown command"))
check("reports a wrong value", lambda: refused(lambda: client.execute_command("TS.ADD", kitchen, start, "warm"), "value"))
check("reports one wrong command in a pipeline and carries out the others", one_wrong_command_in_a_pipeline)
check("works again after the server restarted", works_after_a_restart)
check("still has every point after that", lambda: equal(
    points(series.range(kitchen, "-", "+")), [(start, 20.5), (start + 1000, 22), (start + 60_000, 25), (start + 120_000, 24)]))
sys.exit(failed)
