import unittest

import redis

from nova_timeseries import Hello, MalformedAnswer, MissingFeature, Nova
from nova_timeseries._answers import parse_hello

UNKNOWN = "unknown command 'ROLLUP'. Nova only stores time series, and docs/REDIS.md lists its commands"
OLDER = {"server": "nova", "version": "0.2.0", "proto": 3, "modules": [], "nova_protocol": 1, "nova_features": "batch,query"}
BEFORE = {"server": "nova", "version": "0.1.0", "proto": 3, "modules": []}


class FakeServer:
    """Takes the place of a ``redis.Redis``. It knows no command but ``HELLO``."""

    def __init__(self, hello, error=redis.ResponseError(UNKNOWN)):
        self.hello, self.error = hello, error
        self.commands = []

    def execute_command(self, *words):
        self.commands.append(words)
        if words != ("HELLO",):
            raise self.error
        if isinstance(self.hello, Exception):
            raise self.hello
        return self.hello


class Features(unittest.TestCase):
    def test_what_an_older_server_lacks_is_named(self):
        server = FakeServer(OLDER)
        with self.assertRaises(MissingFeature) as caught:
            Nova(server).rollups()
        self.assertEqual(str(caught.exception), "this needs a server with rollups; this one has version 0.2.0")
        self.assertEqual((caught.exception.feature, caught.exception.version), ("rollups", "0.2.0"))
        self.assertIsInstance(caught.exception, redis.ResponseError)
        self.assertEqual(server.commands, [("ROLLUP",), ("HELLO",)])

    def test_the_error_of_the_server_stays_otherwise(self):
        for hello in (BEFORE, "OK", redis.ConnectionError("lost"), redis.ResponseError("NOAUTH")):
            with self.assertRaises(redis.ResponseError) as caught:
                Nova(FakeServer(hello)).rollups()
            self.assertEqual(str(caught.exception), UNKNOWN)
        # The server says that it knows this.
        with self.assertRaises(redis.ResponseError) as caught:
            Nova(FakeServer(OLDER)).query("cpu", 0, 9)
        self.assertNotIsInstance(caught.exception, MissingFeature)

    def test_other_errors_ask_for_nothing(self):
        server = FakeServer(OLDER, redis.ResponseError("SCAN_LIMIT too much"))
        with self.assertRaises(redis.ResponseError):
            Nova(server).rollups()
        self.assertEqual(server.commands, [("ROLLUP",)])

    def test_every_form_of_the_answer_is_read(self):
        expected = Hello("0.2.0", 1, frozenset({"batch", "query"}))
        entries = [entry for pair in OLDER.items() for entry in pair]
        as_bytes = [entry.encode() if isinstance(entry, str) else entry for entry in entries]
        for answer in (OLDER, entries, as_bytes, dict(zip(as_bytes[::2], as_bytes[1::2]))):
            self.assertEqual(parse_hello(answer), expected)
        self.assertIsNone(parse_hello(BEFORE))
        for wrong in ("OK", None, {"nova_features": "batch"}, {**OLDER, "nova_protocol": "x"}):
            with self.assertRaises(MalformedAnswer):
                parse_hello(wrong)


if __name__ == "__main__":
    unittest.main()
