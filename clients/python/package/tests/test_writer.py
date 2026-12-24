import threading
import time
import unittest

import redis

from nova_timeseries import NewPoint, NotStored, Nova, series_name


class FakeServer:
    """Answers like Nova does, or as it is told. It takes the place of a ``redis.Redis``."""

    def __init__(self):
        self.batches = []
        """The points of each batch that was stored."""
        self.pipelines = 0
        self.behave = lambda batch: None
        """Returns or raises an error for a batch, or returns None to store it."""
        self.is_open = threading.Event()
        self.is_open.set()
        self.connection_pool = FakePool()

    def pipeline(self, transaction):
        assert transaction is False
        return FakePipeline(self)

    @property
    def stored(self):
        return {point[:2]: point[2] for batch in self.batches for point in batch}


class FakePool:
    def __init__(self):
        self.disconnects = 0

    def disconnect(self, inuse_connections):
        assert inuse_connections is False
        self.disconnects += 1


class FakePipeline:
    def __init__(self, server):
        self.server = server
        self.commands = []

    def execute_command(self, name, *words):
        assert name == "BATCH" and words and len(words) % 3 == 0
        texts = [word.decode() for word in words]
        self.commands.append([(texts[i], int(texts[i + 1]), float(texts[i + 2])) for i in range(0, len(texts), 3)])

    def execute(self, raise_on_error):
        assert raise_on_error is False
        self.server.is_open.wait(10)
        self.server.pipelines += 1
        answers = []
        for batch in self.commands:
            error = self.server.behave(batch)
            if error is None:
                self.server.batches.append(batch)
            answers.append(error or b"OK")
        return answers


class Writing(unittest.TestCase):
    def setUp(self):
        self.server = FakeServer()

    def writer(self, **settings):
        return Nova(self.server).writer(**{"max_delay": 60, "timeout": 10, **settings})

    def expect_not_stored(self, action):
        with self.assertRaises(NotStored) as caught:
            action()
        return caught.exception

    def test_stored_means_confirmed(self):
        with self.writer() as writer:
            writer.write("cpu", 1, 2)
            time.sleep(0.05)
            self.assertEqual(self.server.batches, [])
            writer.flush()
            self.assertEqual(self.server.batches, [[("cpu", 1, 2.0)]])
            writer.flush()
            writer.write("cpu", 2, 3)
        self.assertEqual(self.server.stored, {("cpu", 1): 2, ("cpu", 2): 3})
        writer.close()
        for action in (writer.flush, lambda: writer.write("cpu", 1, 2)):
            self.assertRaises(ValueError, action)

    def test_points_do_not_wait_longer_than_they_should(self):
        with self.writer(max_delay=0.05) as writer:
            writer.write("cpu", 1, 2)
            self.wait_for(lambda: self.server.stored)
        with self.writer(max_points=3) as writer:
            for time_ in range(10, 13):
                writer.write("cpu", time_, 2)
            self.wait_for(lambda: ("cpu", 12) in self.server.stored)

    def wait_for(self, condition):
        deadline = time.monotonic() + 10
        while not condition():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.001)

    def test_batches_keep_every_limit(self):
        names = ["cpu", series_name("temperature", room='the "big" one', house="é" * 20)]
        points = [(names[index % 2], index, index / 3) for index in range(5000)]
        for max_points, max_request_bytes in ((1000, 256 * 1024), (7, 256 * 1024), (1000, 500)):
            self.server = FakeServer()
            with self.writer(max_points=max_points, max_request_bytes=max_request_bytes) as writer:
                for point in points:
                    writer.write(*point)
            # In order, so that the last value for a time is the newest.
            self.assertEqual([point for batch in self.server.batches for point in batch], points)
            for batch in self.server.batches:
                words = ["BATCH", *(text for name, time_, value in batch for text in (name, str(time_), repr(value)))]
                request = f"*{len(words)}\r\n" + "".join(f"${len(word.encode())}\r\n{word}\r\n" for word in words)
                self.assertLessEqual(len(request.encode()), max_request_bytes)
                self.assertLessEqual(len(batch), max_points)
                labels = {"cpu": 0, names[1]: 4 + len("roomhouse") + 13 + 40}
                metric = {"cpu": 3, names[1]: 11}
                log = 4 + sum(19 + metric[name] + labels[name] for name, _, _ in batch)
                self.assertLessEqual(log, 16 * 1024)

    def test_no_batch_needs_more_than_64_kib(self):
        """A server that is short of memory takes no longer requests. Batches are kept to 16 KiB in its log, and short
        names with the longest times and values need the most per point."""
        with self.writer(max_points=100_000) as writer:
            for index in range(5000):
                writer.write("a", -(2**63) + index, -1.2345678901234567e-308)
        self.assertEqual(sum(len(batch) for batch in self.server.batches), 5000)
        largest = 0
        for batch in self.server.batches:
            words = ["BATCH", *(text for name, time_, value in batch for text in (name, str(time_), repr(value)))]
            request = f"*{len(words)}\r\n" + "".join(f"${len(word.encode())}\r\n{word}\r\n" for word in words)
            largest = max(largest, len(request.encode()))
        self.assertTrue(48 * 1024 < largest <= 64 * 1024, largest)

    def test_what_cannot_be_a_point_is_refused_at_once(self):
        with self.writer(max_request_bytes=100) as writer:
            for error, *point in (
                (ValueError, "a b", 1, 2), (ValueError, "cpu 1 2 mem", 1, 2), (ValueError, "cpu", 2**63, 2),
                (ValueError, "cpu", 1, "warm"), (TypeError, "cpu", 1.5, 2), (TypeError, "cpu", "1", 2),
                (TypeError, "cpu", 1, None), (ValueError, "c" * 100, 1, 2), (ValueError, 'cpu{__name__="a"}', 1, 2),
            ):  # fmt: skip
                with self.subTest(point):
                    self.assertRaises(error, writer.write, *point)
            writer.write("cpu", -(2**63), 1)
        self.assertEqual(self.server.stored, {("cpu", -(2**63)): 1})

    def test_points_are_kept_while_the_server_is_away(self):
        failures = [redis.ConnectionError("gone"), redis.TimeoutError("slow"), OSError("away"), None]

        def behave(batch):
            error = failures.pop(0) if failures else None
            if error:
                raise error

        self.server.behave = behave
        with self.writer() as writer:
            writer.write("cpu", 1, 2)
            writer.flush()
            self.assertEqual(self.server.stored, {("cpu", 1): 2})
            self.assertEqual(failures, [])

    def test_points_are_kept_while_the_server_has_no_room(self):
        for reason in ("DISK_FULL almost full", "MEMORY_LIMIT full", "IO disk"):
            with self.subTest(reason):
                self.server = FakeServer()
                self.server.behave = lambda batch: redis.ResponseError(reason)
                with self.writer(timeout=0.2) as writer:
                    writer.write("cpu", 1, 2)
                    error = self.expect_not_stored(writer.flush)
                    self.assertEqual((error.points, error.still_waiting), ([("cpu", 1, 2.0)], True))
                    self.assertEqual(str(error.__cause__), reason)
                    # Points can be added in the meantime, and all are stored once there is room.
                    writer.write("cpu", 2, 3)
                    self.server.behave = lambda batch: None
                    self.wait_for(lambda: len(self.server.stored) == 2)
                self.assertEqual(self.server.stored, {("cpu", 1): 2, ("cpu", 2): 3})

    def test_points_are_kept_while_another_server_takes_over(self):
        # redis-py leaves the code READONLY out of the message, but not the others.
        failures = [
            redis.ReadOnlyError("this server is a replica; write to 10.0.0.5:7422"),
            redis.ResponseError("REPLACED another server took over: the replica 10.0.0.6:7422"),
            redis.ResponseError("NO_MAJORITY this server can't confirm that it is still the primary"),
        ]
        self.server.behave = lambda batch: failures.pop(0) if failures else None
        with self.writer() as writer:
            writer.write("cpu", 1, 2)
            writer.flush()
        self.assertEqual((self.server.stored, failures), ({("cpu", 1): 2}, []))
        # Each refusal closes the idle connections, so that new ones can reach the server that took over.
        self.assertEqual(self.server.connection_pool.disconnects, 3)

    def test_points_that_got_no_majority_may_have_been_stored(self):
        self.server.behave = lambda batch: redis.ResponseError("NO_MAJORITY may have been stored")
        writer = self.writer(timeout=0.2)
        writer.write("cpu", 1, 2)
        errors = [self.expect_not_stored(writer.flush), self.expect_not_stored(writer.close)]
        for error in errors:
            self.assertTrue(error.may_be_stored)
            self.assertIn("may have been stored", str(error))
            self.assertNotRegex(str(error), "not stored|refused")
            self.assertEqual(error.points, [("cpu", 1, 2.0)])
        # Points stored later don't count any more.
        self.server = FakeServer()
        answers = [redis.ResponseError("NO_MAJORITY may have been stored")]
        self.server.behave = lambda batch: answers.pop() if answers else None
        with self.writer(timeout=0.5) as writer:
            writer.write("cpu", 1, 2)
            writer.flush()
            self.server.behave = lambda batch: redis.ReadOnlyError("this server is a replica")
            writer.write("cpu", 2, 3)
            error = self.expect_not_stored(writer.flush)
            self.assertFalse(error.may_be_stored)
            self.assertEqual(str(error), "1 points still wait to be stored")
            self.server.behave = lambda batch: None

    def test_the_order_stays_after_a_failure(self):
        """Otherwise, an older value could replace a newer one for the same time."""
        points = [("cpu", 1, 0), ("cpu", 1, 1), ("cpu", 2, 2), ("cpu", 1, 3)]
        refusals = [redis.ResponseError("MEMORY_LIMIT full")]

        def behave(batch):
            if batch == [points[0]] and refusals:
                return refusals.pop()

        self.server.behave = behave
        with self.writer(max_points=1) as writer:
            # While this one is on its way, the others gather and are then sent together.
            self.server.is_open.clear()
            writer.write("other", 1, 1)
            time.sleep(0.05)
            for point in points:
                writer.write(*point)
            self.server.is_open.set()
        self.assertEqual(refusals, [])
        stored = [point for batch in self.server.batches for point in batch]
        self.assertEqual(stored[-4:], points)
        self.assertEqual(self.server.stored[("cpu", 1)], 3)

    def test_flush_gives_up_but_the_writer_does_not(self):
        def behave(batch):
            raise redis.ConnectionError("gone")

        self.server.behave = behave
        with self.writer(timeout=0.2) as writer:
            writer.write("cpu", 1, 2)
            error = self.expect_not_stored(writer.flush)
            self.assertEqual((error.points, error.still_waiting), ([NewPoint("cpu", 1, 2.0)], True))
            self.assertIsInstance(error.__cause__, redis.ConnectionError)
            self.server.behave = lambda batch: None
            self.wait_for(lambda: self.server.stored)
            writer.flush()

    def test_close_hands_back_what_is_not_stored(self):
        def behave(batch):
            raise redis.ConnectionError("gone")

        self.server.behave = behave
        writer = self.writer(timeout=0.2)
        writer.write("cpu", 1, 2)
        writer.write("mem", 1, 3)
        error = self.expect_not_stored(writer.close)
        self.assertEqual((error.points, error.still_waiting), ([("cpu", 1, 2.0), ("mem", 1, 3.0)], False))
        writer.close()
        writer._thread.join(10)
        self.assertFalse(writer._thread.is_alive())

    def test_refused_points_are_reported_and_the_others_stored(self):
        def behave(batch):
            if batch[0][0] == "new":
                return redis.ResponseError("SERIES_LIMIT too many")

        self.server.behave = behave
        with self.writer(max_points=1) as writer:
            self.server.is_open.clear()
            for name in ("a", "new", "b"):
                writer.write(name, 1, 2)
            self.server.is_open.set()
            self.wait_for(lambda: ("b", 1) in self.server.stored)
            # Somebody who never calls flush learns about it here.
            self.wait_for(lambda: writer._refused)
            error = self.expect_not_stored(lambda: writer.write("c", 1, 2))
            self.assertEqual((error.points, error.still_waiting), ([("c", 1, 2.0)], False))
            error = self.expect_not_stored(writer.flush)
            self.assertEqual((error.points, error.still_waiting), ([("new", 1, 2.0)], False))
            self.assertIn("SERIES_LIMIT", str(error.__cause__))
            writer.write("c", 1, 2)
        self.assertEqual(self.server.stored, {("a", 1): 2, ("b", 1): 2, ("c", 1): 2})

        writer = self.writer()
        writer.write("new", 1, 2)
        self.assertEqual(self.expect_not_stored(writer.close).points, [("new", 1, 2.0)])

    def test_existing_series_go_on_while_the_server_creates_none(self):
        points = [("a", 1, 2), ("new", 1, 2), ("b", 1, 2)]
        self.server.behave = lambda batch: (
            redis.ResponseError("MEMORY_SHORT for now") if any(name == "new" for name, *_ in batch) else None
        )
        with self.writer(max_points=1) as writer:
            for point in points:
                writer.write(*point)
            error = self.expect_not_stored(writer.flush)
            self.assertEqual((error.points, error.still_waiting), ([("new", 1, 2.0)], False))
            self.assertEqual(self.server.stored, {("a", 1): 2, ("b", 1): 2})
            self.server.behave = lambda batch: None
            for point in error.points:
                writer.write(*point)
        self.assertEqual(len(self.server.stored), 3)

    def test_write_waits_for_a_slow_server_but_not_for_one_that_is_away(self):
        with self.writer(max_waiting=2) as writer:
            self.server.is_open.clear()
            threading.Timer(0.2, self.server.is_open.set).start()
            for time_ in range(10):
                writer.write("cpu", time_, 2)
        self.assertEqual(len(self.server.stored), 10)

        self.server.behave = lambda batch: redis.ResponseError("IO disk")
        writer = self.writer(max_waiting=2, timeout=0.5)
        writer.write("cpu", 1, 2)
        writer.write("cpu", 2, 2)
        error = self.expect_not_stored(lambda: writer.write("cpu", 3, 2))
        self.assertEqual((error.points, error.still_waiting), ([("cpu", 3, 2.0)], False))
        start = time.monotonic()
        self.expect_not_stored(lambda: writer.write("cpu", 3, 2))
        self.assertLess(time.monotonic() - start, 0.4)
        self.assertEqual(len(self.expect_not_stored(writer.close).points), 2)

    def test_a_wrong_password_is_not_tried_again_and_again(self):
        def behave(batch):
            raise redis.AuthenticationError("wrong")

        self.server.behave = behave
        writer = self.writer()
        writer.write("cpu", 1, 2)
        start = time.monotonic()
        self.assertTrue(self.expect_not_stored(writer.flush).still_waiting)
        self.assertFalse(self.expect_not_stored(writer.close).still_waiting)
        self.assertLess(time.monotonic() - start, 5)
        self.assertEqual(self.server.pipelines, 1)

    def test_threads_can_share_a_writer(self):
        with self.writer(max_points=50, max_waiting=100) as writer:

            def write(number):
                for time_ in range(500):
                    writer.write(f"cpu.{number}", time_, number)

            threads = [threading.Thread(target=write, args=(number,)) for number in range(4)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join()
        self.assertEqual(len(self.server.stored), 2000)


class Lists(unittest.TestCase):
    def test_are_read_to_their_end(self):
        sent = []
        answers = [b'LIST 2 MORE a "b c"', b"LIST 1 MORE d", b"LIST 0 END"]

        class Fake:
            def execute_command(self, *words):
                sent.append(words)
                return answers.pop(0)

        self.assertEqual(Nova(Fake()).values("sensor id", "limit"), ["a", "b c", "d"])
        start = ("LIST", "VALUES", '"sensor id"', "limit{}")
        self.assertEqual(sent, [start, (*start, "AFTER", '"b c"'), (*start, "AFTER", '"d"')])
