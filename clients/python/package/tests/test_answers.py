import random
import unittest

from nova_timeseries import (
    Backup,
    MalformedAnswer,
    Missing,
    Point,
    Retention,
    Rollup,
    Series,
    series_name,
)
from nova_timeseries._answers import (
    parse_backup,
    parse_backup_status,
    parse_list,
    parse_points,
    parse_query,
    parse_retention,
    parse_rollups,
    parse_series,
)


class Names(unittest.TestCase):
    def test_are_written_and_read(self):
        self.assertEqual(series_name("cpu.usage"), "cpu.usage")
        self.assertEqual(series_name("cpu", room="b", host="a"), 'cpu{host="a",room="b"}')
        value = 'a "b" \\ } , é'
        name = series_name("cpu", host=value)
        self.assertEqual(name, 'cpu{host="a \\"b\\" \\\\ } , é"}')
        self.assertEqual(parse_series(name), ("cpu", {"host": value}))
        # The server accepts these too.
        self.assertEqual(parse_series("cpu{}"), ("cpu", {}))
        self.assertEqual(parse_series('cpu{ b = "1" , a="2" }'), ("cpu", {"b": "1", "a": "2"}))
        # Such a series can't be written any more, but still be found.
        self.assertEqual(series_name("cpu", __name__="a"), 'cpu{__name__="a"}')
        self.assertEqual(parse_query('SERIES 1 cpu{__name__="a"} 0')[0].labels, {"__name__": "a"})

    def test_random_values_come_back(self):
        choose = random.Random(1)
        for _ in range(2000):
            labels = {
                f"label_{index}": "".join(choose.choices('ab {}",=\\é\u2028', k=choose.randint(1, 12)))
                for index in range(choose.randint(0, 4))
            }
            name = series_name("cpu", **labels)
            self.assertEqual(parse_series(name), ("cpu", labels))
            text = f"SERIES 2 {name} 1 5 1.5 {name} 0"
            self.assertEqual(
                parse_query(text), [Series(name, "cpu", labels, [Point(5, 1.5)]), Series(name, "cpu", labels, [])]
            )

    def test_what_the_server_would_refuse_is_refused_here(self):
        for name in (
            "", "a b", "a/b", "a" * 12_289, "cpu 1 2 mem", "cpu\n", "cpu{", "cpu}", "cpu{a}", "cpu{a=1}", 'cpu{a="1"',
            'cpu{a="1",}', 'cpu{a="1"} ', 'cpu{a="1"}\n', 'cpu{a="1"}b', 'cpu{a="1" b="2"}', 'cpu{a="\\x"}', 'cpu{a=""}',
            'cpu{1a="1"}', 'cpu{a="1",a="2"}', 'cpu{"a"="1",a="2"}', 'cpu{a="\\u{110000}"}', 'cpu{a="\\u{d800}"}',
            'cpu{a="\\u{}"}', 'cpu{a="\\u{1234567}"}', '{a="1"}', "cpu{{}", 'cpu{\x1ca="1"}', 'cpu{.a="1"}',
            'cpu{""="1"}', 'cpu{a-b="1"}', 'cpu{a="' + "é" * 6142 + '"}',
            "cpu{" + ",".join(f'a{index}="1"' for index in range(257)) + "}",
        ):  # fmt: skip
            with self.subTest(name[:50]), self.assertRaises(ValueError):
                parse_series(name)
        for labels in ({"": "1"}, {"a": ""}, {"a": "x" * 12_284}):
            with self.subTest(labels.keys()), self.assertRaises(ValueError):
                series_name("cpu", **labels)

    def test_names_and_values_can_have_any_text(self):
        for name, labels in (
            ('cpu{a="\n",b="\\n\\r\\t\\u{1b}\\u{85}",c="\x85"}', {"a": "\n", "b": "\n\r\t\x1b\x85", "c": "\x85"}),
            ('cpu{"http route"="/",service.name="x","a\\"b"="1"}', {"http route": "/", "service.name": "x", 'a"b': "1"}),
            ("cpu{" + ",".join(f'a{index}="1"' for index in range(256)) + "}", {f"a{index}": "1" for index in range(256)}),
            ('cpu{a="' + "é" * 6141 + '"}', {"a": "é" * 6141}),
        ):  # fmt: skip
            with self.subTest(name[:50]):
                self.assertEqual(parse_series(name), ("cpu", labels))
        self.assertEqual(series_name("m", **{"a b": "1\n", "x": "\u2028"}), 'm{"a b"="1\\n",x="\\u{2028}"}')
        self.assertEqual(len(series_name("m", a="x" * 12_284)), 12_291)


class Answers(unittest.TestCase):
    def test_points(self):
        self.assertEqual(parse_points(b"POINTS 0 "), [])
        points = parse_points("POINTS 3 -1 2.5;2 inf;3 10000000000000000")
        self.assertEqual(points, [(-1, 2.5), (2, float("inf")), (3, 1e16)])
        self.assertEqual((points[0].timestamp, points[0].value), (-1, 2.5))
        self.assertNotEqual(parse_points("POINTS 1 1 NaN")[0].value, 0)

    def test_queries(self):
        self.assertEqual(parse_query(b"SERIES 0"), [])
        found = parse_query('SERIES 2 cpu 0 cpu{a="é } 2",b="x"} 2 0 20 60000 21.5'.encode())
        self.assertEqual(
            found,
            [
                Series("cpu", "cpu", {}, []),
                Series('cpu{a="é } 2",b="x"}', "cpu", {"a": "é } 2", "b": "x"}, [Point(0, 20), Point(60000, 21.5)]),
            ],
        )

    def test_answers_say_which_points_they_lack(self):
        self.assertEqual(parse_query("SERIES 0").incomplete, [])
        found = parse_query('SERIES 1 cpu 1 5 1.5 INCOMPLETE 2 cpu 1 9 3 mem{a="b c"} -5 -5 -')
        self.assertEqual(found, [Series("cpu", "cpu", {}, [Point(5, 1.5)])])
        self.assertEqual(
            found.incomplete,
            [Missing("cpu", "cpu", {}, 1, 9, 3), Missing('mem{a="b c"}', "mem", {"a": "b c"}, -5, -5, None)],
        )
        many = " ".join(["cpu 1 2 -"] * 101)
        for text in (
            "SERIES 0 INCOMPLETE", "SERIES 0 INCOMPLETE 0", f"SERIES 0 INCOMPLETE 101 {many}", "SERIES 0 INCOMPLETE 1 cpu 1 2",
            "SERIES 0 INCOMPLETE 1 cpu 2 1 -", "SERIES 0 INCOMPLETE 1 cpu 1 2 x", "SERIES 0 INCOMPLETE 1 cpu 1 2 - x",
            "SERIES 0 WARNING 1 cpu 1 2 -", "SERIES 0 INCOMPLETE 1 cpu 1 2 -3",
        ):  # fmt: skip
            with self.subTest(text), self.assertRaises(MalformedAnswer):
                parse_query(text)

    def test_lists(self):
        self.assertEqual(parse_list("LIST 0 END"), ([], False))
        self.assertEqual(parse_list(b"LIST 2 MORE cpu mem"), (["cpu", "mem"], True))
        names = parse_list('LIST 3 END web-1 "a \\"b\\" {" cpu{a="b c"}')
        self.assertEqual(names, (["web-1", 'a "b" {', 'cpu{a="b c"}'], False))

    def test_retention(self):
        self.assertEqual(parse_retention("RETENTION forever 0"), Retention("forever", {}))
        rules = parse_retention('RETENTION 30d 2 cpu 1d cpu{env="a b",!host} 12h')
        self.assertEqual(rules, Retention("30d", {"cpu": "1d", 'cpu{env="a b",!host}': "12h"}))

    def test_rollups(self):
        self.assertEqual(parse_rollups("ROLLUPS 0"), [])
        listed = parse_rollups(
            'ROLLUPS 2 cpu:1m cpu{env="a b"} 1m MIN,MAX 1y 1765800000000 - 0 mem:1h mem 1h COUNT forever - - 3'
        )
        self.assertEqual(
            listed,
            [
                Rollup("cpu:1m", 'cpu{env="a b"}', "1m", ["MIN", "MAX"], "1y", 1765800000000, None, 0),
                Rollup("mem:1h", "mem", "1h", ["COUNT"], "forever", None, None, 3),
            ],
        )
        # Later versions can say more about each.
        self.assertEqual(parse_rollups(b"ROLLUPS 1 a:1s a 1s SUM 1d - - 0 more")[0].name, "a:1s")
        # A user that may only use some metrics isn't told about the files of all of them.
        self.assertIsNone(parse_rollups("ROLLUPS 1 a:1s a 1s SUM 1d - - -")[0].waiting_segments)

    def test_backups(self):
        self.assertEqual(parse_backup("BACKUP first 10 2048 1 0"), Backup("first", 10, 2048, 1, 0))
        self.assertEqual(parse_backup(b"BACKUP first 10 2048 1 0 more").bytes, 2048)
        status = parse_backup_status("BACKUPS running=none last=first last_result=IO message=no room: 0 bytes free")
        expected = {"running": "none", "last": "first", "last_result": "IO", "message": "no room: 0 bytes free"}
        self.assertEqual(status, expected)
        self.assertEqual(parse_backup_status(b"BACKUPS running=none"), {"running": "none"})

    def test_nothing_else_is_accepted(self):
        for parse, texts in {
            parse_points: ["", "POINTS", "POINTS 1 ", "POINTS 2 1 2", "POINTS 1 1", "POINTS 1 a 2", "OK", "POINTS 1 1 2 3"],
            parse_query: [
                "", "SERIES", "SERIES 1", "SERIES 1 cpu 1 1", "SERIES 1 cpu 2 1 2", "SERIES 1 cpu 1 1 2 3", "SERIES 0 cpu",
                "SERIES 1 cpu -1", 'SERIES 1 cpu{a="} 0', "SERIES  0", "SERIES 1 a/b 0", "OK",
            ],
            parse_list: ["", "LIST", "LIST 0", "LIST 1 END", "LIST 0 END a", 'LIST 1 END "a', "LIST 0 end"],
            parse_retention: ["", "RETENTION", "RETENTION 1d", "RETENTION 1d 1 cpu", "RETENTION 1d 0 cpu 1d"],
            parse_rollups: [
                "", "ROLLUPS", "ROLLUPS 1", "ROLLUPS 0 a", "ROLLUPS 1 a:1s a 1s SUM 1d - - x",
                "ROLLUPS 2 a:1s a 1s SUM 1d - - 0",
            ],
            parse_backup: ["", "BACKUP", "BACKUP a 1 2 3", "BACKUP a 1 2 x 0", "OK"],
            parse_backup_status: ["", "BACKUP running=none", "BACKUPS running"],
        }.items():  # fmt: skip
            for answer in [*texts, None, 1, [b"a"]]:
                with self.subTest(parse=parse.__name__, answer=answer), self.assertRaises(MalformedAnswer):
                    parse(answer)
