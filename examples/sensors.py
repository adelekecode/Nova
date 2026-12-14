"""Temperatures of two rooms: readings that arrive late, averages per hour, and readings that expire.

This needs a running Nova server and the Python package. README.md in this directory says how to run it.
"""

import math
import os
import sys
import time

import redis
from nova_timeseries import Nova, series_name

MINUTE = 60_000
HOUR = 60 * MINUTE
DAY = 24 * HOUR

READINGS = "example.temperature"
AVERAGES = "example.temperature.hourly"
ROOMS = {"cellar": 12, "kitchen": 20}


def main():
    host, port = (sys.argv[1] if len(sys.argv) > 1 else "127.0.0.1:7422").split(":")
    connections = redis.Redis(host=host, port=int(port), password=os.environ.get("NOVA_PASSWORD"))
    nova = Nova(connections)

    # Times are in milliseconds since 1970. These are three whole days, up to the last full hour.
    now = int(time.time() * 1000)
    end = now // HOUR * HOUR
    start = end - 3 * DAY

    # Only so that you can run this again: the last run has limited the readings to one day.
    connections.execute_command("RETENTION", "SET", READINGS, "forever")

    write_readings(nova, start)
    store_averages(nova, start, end)

    # Readings need much space and are soon of no interest. Averages need little.
    connections.execute_command("RETENTION", "SET", READINGS, "1d")
    connections.execute_command("RETENTION", "SET", AVERAGES, "5y")

    for room in ROOMS:
        # What Redis clients know about time series works too.
        _, newest = connections.ts().get(series_name(READINGS, room=room))
        days = nova.query(series_name(AVERAGES, room=room), start, end - 1, "LAST", 72)[0].points
        averages = [sum(point.value for point in days[day : day + 24]) / 24 for day in range(0, 72, 24)]
        print(f"{room}: newest {newest:.1f} °C, each day", *(f"{average:.1f}" for average in averages))
    for name, metric in (("readings", READINGS), ("averages", AVERAGES)):
        oldest = nova.query(metric, start, end, "FIRST", 1)[0].points[0].timestamp
        print(f"days with {name}: {round((now - oldest) / DAY)}")


def write_readings(nova, start):
    """Writes a made-up reading per minute for each room. Each day is one degree warmer."""

    def write(writer, room, minutes):
        series = series_name(READINGS, room=room)
        for minute in minutes:
            wave = 2 * math.sin(2 * math.pi * minute / 1440)
            writer.write(series, start + minute * MINUTE, ROOMS[room] + minute // 1440 + wave)

    # The sensor in the cellar had no network for five hours, and sends these readings at the end.
    offline = range(1500, 1800)
    with nova.writer() as writer:
        write(writer, "kitchen", range(3 * 1440))
        write(writer, "cellar", (minute for minute in range(3 * 1440) if minute not in offline))
        write(writer, "cellar", offline)


def store_averages(nova, start, end):
    """Stores the average of each hour as a series of its own.

    A real system would run this every hour, for the last day. Readings that were late are then included the
    next time, because a point replaces an older one of the same time.
    """
    with nova.writer() as writer:
        for room in nova.query(READINGS, start, end - 1, "AVG", "EVERY", HOUR):
            series = series_name(AVERAGES, **room.labels)
            for hour, average in room.points:
                writer.write(series, hour, average)


if __name__ == "__main__":
    try:
        main()
    except redis.AuthenticationError as error:
        sys.exit(f"{error}. Is the password in NOVA_PASSWORD?")
    except redis.ConnectionError as error:
        sys.exit(f"{error} Is the server running?")
