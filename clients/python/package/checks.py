"""The checks in checks.txt against a real server. Run them with ../../check.py."""

import itertools
import math
import secrets
import sys
import time

import redis

from nova_timeseries import Backup, MissingFeature, NewPoint, NotStored, Nova, Point, Retention, series_name
from nova_timeseries._answers import parse_series

port, protocol = int(sys.argv[1]), int(sys.argv[2])
# Both forms of answers have to work.
connections = redis.Redis(host="127.0.0.1", port=port, protocol=protocol, decode_responses=protocol == 3)
nova = Nova(connections)

run = "p" + secrets.token_hex(4)  # So that names are new in every run.
kitchen = series_name(f"{run}.temperature", room="kitchen")
cellar = series_name(f"{run}.temperature", room='the "old" {cellar}, \\ é')
start = (int(time.time()) // 60 - 30) * 60_000  # A full minute, half an hour ago.
END = 2**63 - 1
failed = False


def check(name, test):
    global failed
    try:
        test()
        print(f"ok {name}", flush=True)
    except MissingFeature as error:
        # Only accepted from a server that is older than this. See --older-server in check.py.
        print(f"lacks {name}: {error}", flush=True)
    except Exception as error:
        failed = True
        print(f"FAILED {name}: {type(error).__name__}: {str(error)!r}", flush=True)


def equal(found, expected):
    assert found == expected, f"expected {expected!r}, got {found!r}"


def stores_nothing_before():
    writer = nova.writer(max_delay=1000)
    writer.write(f"{run}.early", start, 1)
    time.sleep(0.2)
    equal(nova.range(f"{run}.early", 0, END), [])
    writer.close()
    equal(nova.range(f"{run}.early", 0, END), [(start, 1)])


def stores_when_flush_returns():
    with nova.writer() as writer:
        for minute, value in enumerate((20, 22.5, 25)):
            writer.write(kitchen, start + minute * 60_000, value)
        writer.flush()
        equal(len(nova.range(kitchen, 0, END)), 3)
        writer.write(cellar, start, 12)
    equal(nova.range(cellar, 0, END), [(start, 12)])


def writes_many():
    names = [f"{run}.many", series_name(f"{run}.many", text="é" * 100)]
    with nova.writer() as writer:
        for index in range(10_000):
            writer.write(names[index % 2], start + index, index / 3)
    equal(nova.range(names[0], 0, END), [(start + index, index / 3) for index in range(0, 10_000, 2)])
    equal([len(series.points) for series in nova.query(f"{run}.many", 0, END)], [5000, 5000])
    # Each of these takes most of a batch.
    labels = {f"{label:_<64}": "x" * 255 for label in "abcdefghijklmnopqrstuvwxyz"}
    large = [series_name(f"{run}.large", id=number, **labels) for number in "123"]
    with nova.writer() as writer:
        for name in large:
            writer.write(name, start, 1)
    equal(nova.series(f"{run}.large"), large)
    values = [0.1, -0.0, 1e300, 5e-324, 2**53, math.inf, -math.inf]
    with nova.writer() as writer:
        for index, value in enumerate(values):
            writer.write(f"{run}.values", -index, value)
        writer.write(f"{run}.values", 1, math.nan)
    found = [str(point.value) for point in nova.range(f"{run}.values", -10, 1)]
    equal(found, [str(float(value)) for value in reversed(values)] + ["nan"])


def accepts_names():
    names = [f"{run}.names{{}}", f'{run}.names{{ b = "1" ,\ta="2"}}']
    for characters in itertools.product('a "\\{},=é\u2028', repeat=3):
        names.append(series_name(f"{run}.names", value="".join(characters)))
    # The longest series that a client may write, and names of labels with any text.
    longest = 12_288 - len(f"{run}.names") - len("value") - 2
    names.append(series_name(f"{run}.names", value="x" * longest))
    names.append(series_name(f"{run}.names", **{"http route": "a\nb", "service.name": "\x1b", "a,b": "1"}))
    with nova.writer() as writer:
        for name in names:
            writer.write(name, start, 1)
    found = {tuple(sorted(series.labels.items())) for series in nova.query(f"{run}.names", 0, END)}
    equal(found, {tuple(sorted(parse_series(name)[1].items())) for name in names})


def refuses_names():
    """If only the server refused a name, it would refuse the other points of the batch too."""
    pieces = ["cpu", "{", "}", "a", "=", '"', ",", " ", "\\", "1", "\n"]
    accepted = refused = 0
    commands = connections.pipeline(transaction=False)
    names = [f"{run}.odd{{{''.join(parts)}" for parts in itertools.product(pieces, repeat=4)]
    names += [f'{run}.odd{{a="1"{"".join(parts)}' for parts in itertools.product(pieces, repeat=3)]
    names += [f'{run}.odd{{a="{character}"}}' for character in map(chr, range(0xA1))]
    names += [f'{run}.odd{{{character}a="1"}}' for character in map(chr, range(0xA1))]
    for name in names:
        commands.execute_command("BATCH", name, start, 1)
    for name, answer in zip(names, commands.execute(raise_on_error=False)):
        try:
            parse_series(name)
            accepted += 1
            assert not isinstance(answer, Exception), f"the server refused {name!r}: {answer}"
        except ValueError:
            refused += 1
    assert accepted > 100 and refused > 1000, (accepted, refused)
    # This one is only refused for writing.
    reserved = series_name(f"{run}.odd", __name__="a")
    equal(nova.query(reserved, 0, END), [])
    with nova.writer() as writer:
        for refuse in (
            lambda: writer.write(reserved, start, 1),
            lambda: connections.execute_command("BATCH", reserved, start, 1),
        ):
            try:
                refuse()
            except (ValueError, redis.ResponseError) as error:
                assert "__name__" in str(error), error
            else:
                raise AssertionError(f"{reserved} was not refused")


def replaces_a_value():
    with nova.writer() as writer:
        writer.write(kitchen, start, 19)
        writer.write(kitchen, start, 21)
    equal(nova.range(kitchen, start, start), [Point(start, 21)])


def runs_queries():
    temperatures = f"{run}.temperature"
    found = nova.query(temperatures, start, END, "LAST", 1)
    equal({series.labels["room"]: series.points for series in found},
          {"kitchen": [(start + 120_000, 25)], 'the "old" {cellar}, \\ é': [(start, 12)]})
    equal({series.name for series in found}, {kitchen, cellar})
    combined = nova.query(temperatures, start, END, "MAX", "EVERY", 60_000, "COMBINED")
    equal([(series.name, series.metric, series.labels) for series in combined], [(temperatures, temperatures, {})])
    equal([value for _, value in combined[0].points], [21, 22.5, 25])
    equal(nova.query(f'{temperatures}{{room="attic"}}', start, END), [])


def lists_names():
    with nova.writer() as writer:
        for number in range(1200):  # More than one part of a list.
            writer.write(series_name(f"{run}.sensor", id=f"sensor {number:04}"), start, number)
    ids = [f"sensor {number:04}" for number in range(1200)]
    equal(nova.values("id", f"{run}.sensor"), ids)
    equal(nova.series(f"{run}.sensor"), [series_name(f"{run}.sensor", id=id_) for id_ in ids])
    equal(nova.labels(f"{run}.temperature"), ["room"])
    equal(nova.series(f'{run}.temperature{{room="kitchen"}}'), [kitchen])
    assert {f"{run}.sensor", f"{run}.temperature"} <= set(nova.metrics())
    assert {"id", "room"} <= set(nova.labels()) and "kitchen" in nova.values("room")


def shows_the_retention():
    selector = f'{run}.rule{{room="a b"}}'
    connections.execute_command("RETENTION", "SET", selector, "30d")
    found = nova.retention()
    equal((type(found), found.default, found.rules[selector]), (Retention, "forever", "30d"))


def keeps_rollups():
    selector, name = f'{run}.rolled{{room="a b"}}', f"{run}.rolled:1m"
    # The second time changes nothing, as when redis-py sends it again.
    for _ in range(2):
        nova.set_rollup(selector, "1m", functions=["MAX", "COUNT"], keep="1y", name=name)
    found = [rollup for rollup in nova.rollups() if rollup.name == name]
    equal([(rollup.selector, rollup.width, rollup.functions, rollup.limit) for rollup in found],
          [(selector, "1m", ["MAX", "COUNT"], "365d")])  # fmt: skip
    nova.remove_rollup(name)
    equal([rollup for rollup in nova.rollups() if rollup.name == name], [])


def makes_backups():
    # The server of these checks has a directory for backups. See check.py.
    backup = nova.backup(f"{run}-backup")
    equal((type(backup), backup.name, backup.damaged_blocks, backup.unusable_segments), (Backup, f"{run}-backup", 0, 0))
    assert backup.points > 0, backup
    status = nova.backup_status()
    equal((status["running"], status["last"], status["last_result"]), ("none", f"{run}-backup", "complete"))


def says_what_it_can_do():
    hello = nova.hello()
    assert hello.version, hello
    equal(hello.protocol, 1)
    assert {"batch", "query", "rollups"} <= hello.features, hello
    # The connection still speaks the same version of the Redis protocol.
    equal(nova.range(kitchen, start, start), [Point(start, 21)])


def reports_refused_points():
    # The server of these checks allows 2,000 series for a metric. See check.py.
    points = {(series_name(f"{run}.limit", id=str(number)), start, number) for number in range(2100)}
    writer = nova.writer(max_points=100)
    for point in points:
        writer.write(*point)
    try:
        writer.close()
    except NotStored as error:
        refused = set(error.points)
        equal(error.still_waiting, False)
        assert "METRIC_SERIES_LIMIT" in str(error.__cause__), error.__cause__
    else:
        raise AssertionError("expected an error")
    # Each point is either stored or in the error.
    stored = {(series.name, *series.points[0]) for series in nova.query(f"{run}.limit", 0, END)}
    assert len(stored) <= 2000 and len(refused) < 300, (len(stored), len(refused))
    equal((stored | refused, stored & refused), (points, set()))


def hands_back_points():
    away = redis.Redis(host="127.0.0.1", port=1)
    writer = Nova(away).writer(timeout=0.5)
    writer.write(kitchen, start, 1)
    try:
        writer.close()
    except NotStored as error:
        equal((error.points, error.still_waiting), ([NewPoint(kitchen, start, 1.0)], False))
    else:
        raise AssertionError("expected an error")


def works_during_a_restart():
    name = f"{run}.restart"
    with nova.writer(max_delay=0.01, timeout=60) as writer:
        writer.write(name, start, 0)
        writer.flush()
        print("restart", flush=True)
        # The server stops, stays away for a second, and starts. All of that happens while this writes.
        for index in range(1, 301):
            writer.write(name, start + index, index)
            time.sleep(0.01)
        input()
        writer.flush()
    equal(nova.range(name, 0, END), [(start + index, index) for index in range(301)])
    equal(len(nova.range(kitchen, 0, END)), 3)


check("stores nothing before a batch is written", stores_nothing_before)
check("stores points when flush returns", stores_when_flush_returns)
check("writes 10,000 points of two series", writes_many)
check("accepts every name that it makes, and the server does too", accepts_names)
check("refuses the names that the server refuses", refuses_names)
check("replaces a value that is written again", replaces_a_value)
check("reads a range", lambda: equal(nova.range(kitchen, start, start + 60_000), [(start, 21), (start + 60_000, 22.5)]))
check("runs queries of Nova", runs_queries)
check("lists metrics, labels, values, and series", lists_names)
check("shows the retention", shows_the_retention)
check("keeps rollups", keeps_rollups)
check("makes backups", makes_backups)
check("says what the server can do", says_what_it_can_do)
check("reports points that the server refuses", reports_refused_points)
check("hands back points when the server is away", hands_back_points)
check("stores points that were written while the server restarted", works_during_a_restart)
sys.exit(failed)
