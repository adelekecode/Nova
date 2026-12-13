#!/usr/bin/env python3
"""Draws the charts in the README from published benchmark results.

Run it from the repository's root after changing the results: python3 scripts/readme_charts.py
"""

import json
import statistics
from pathlib import Path

RESULTS = Path("benchmarks/results/2026-12-13-durability-modes")
IMAGES = Path("docs/images")
THEMES = {
    "light": {"text": "#191919", "muted": "#666666", "grid": "#e6e6e6", "axis": "#b8b8b8",
              "main": "#257de0", "other": "#b3b3b3"},
    "dark": {"text": "#efefef", "muted": "#9c9c9c", "grid": "#30343a", "axis": "#5c626a",
             "main": "#338ced", "other": "#767b82"},
}
FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"


def median(mode, clients, figure):
    """Returns the median over all runs, for writes of one point."""
    runs = [json.loads(path.read_text()) for path in sorted(RESULTS.glob(f"{mode}-run*.json"))]
    return statistics.median(
        result[figure]
        for run in runs
        for result in run["results"]
        if (result["clients"], result["batch_size"]) == (clients, 1)
    )


class Chart:
    def __init__(self, theme, width, height, title):
        self.color = THEMES[theme]
        self.parts = [
            f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" role="img" '
            f'font-family="{FONT}"><title>{title}</title>'
        ]

    def text(self, x, y, text, size=15, color="text", anchor="start", weight=400):
        self.parts.append(
            f'<text x="{x:g}" y="{y:g}" font-size="{size}" font-weight="{weight}" '
            f'text-anchor="{anchor}" fill="{self.color[color]}">{text}</text>'
        )

    def line(self, x, top, bottom, color):
        self.parts.append(
            f'<path d="M{x:g} {top}V{bottom}" stroke="{self.color[color]}" stroke-width="1"/>'
        )

    def bar(self, x, y, width, height, color):
        """Draws a bar whose far end is rounded."""
        radius = min(4, width)
        self.parts.append(
            f'<path fill="{self.color[color]}" d="M{x:g} {y:g}h{width - radius:.2f}'
            f"a{radius:.2f} 4 0 0 1 {radius:.2f} 4v{height - 8}a{radius:.2f} 4 0 0 1 -{radius:.2f} 4"
            f'H{x:g}Z"/>'
        )

    def axis(self, x, width, top, bottom, ticks):
        for tick in ticks:
            position = x + width * tick / ticks[-1]
            self.line(position, top, bottom, "axis" if tick == 0 else "grid")
            self.text(position, bottom + 22, f"{tick:,}", 13, "muted", "middle")

    def save(self, name):
        IMAGES.mkdir(exist_ok=True)
        (IMAGES / name).write_text("\n".join([*self.parts, "</svg>\n"]))


def draw_writes(theme):
    chart = Chart(theme, 960, 400, "Write speed and waiting time for 1, 16, and 64 clients")
    chart.text(0, 24, "More clients, more speed, and the same short wait", 22, weight=650)
    for x, color, label in [(0, "main", "Group (default): waiting writes share a disk sync"),
                            (400, "other", "Always: a disk sync for every write")]:
        chart.parts.append(
            f'<rect x="{x}" y="47" width="13" height="13" rx="3" fill="{chart.color[color]}"/>'
        )
        chart.text(x + 21, 59, label)
    panels = [
        (0, "Writes confirmed per second", "requests_per_second", [0, 2000, 4000, 6000, 8000], "{:,.0f}"),
        (500, "Typical wait in milliseconds", "p50_ms", [0, 100, 200, 300], "{:.0f}"),
    ]
    for left, title, figure, ticks, style in panels:
        x, width = left + 88, 300
        chart.text(left, 104, title, 16, weight=650)
        chart.axis(x, width, 122, 350, ticks)
        for row, clients in enumerate([1, 16, 64]):
            y = 132 + row * 76
            chart.text(x - 12, y + 31, f"{clients} client{'s' if clients > 1 else ''}", anchor="end")
            for offset, mode, color in [(0, "group", "main"), (26, "always", "other")]:
                value = median(mode, clients, figure)
                size = width * value / ticks[-1]
                chart.bar(x, y + offset, size, 24, color)
                weight = 650 if mode == "group" else 400
                chart.text(x + size + 8, y + offset + 17, style.format(value), weight=weight)
    chart.save(f"writes-{theme}.svg")


def draw_storage(theme):
    data = json.loads((RESULTS / "storage.json").read_text())
    rows = [("Plain numbers", 16.0, "other")]
    names = {"infrastructure": "Server metrics", "iot": "Sensor readings", "financial": "Trades"}
    rows += [(names[key], row["segment_file_bytes"] / row["points"], "main") for key, row in data.items()]
    chart = Chart(theme, 960, 260, "Bytes on disk for each point")
    chart.text(0, 24, "Bytes on disk for each point, with its series name and index", 22, weight=650)
    x, width = 150, 720
    chart.axis(x, width, 46, 222, [0, 4, 8, 12, 16])
    for row, (label, value, color) in enumerate(rows):
        y = 56 + row * 41
        chart.text(x - 12, y + 17, label, anchor="end")
        chart.bar(x, y, width * value / 16, 24, color)
        chart.text(x + width * value / 16 + 8, y + 17, f"{value:.1f}", weight=650 if color == "main" else 400)
    chart.save(f"storage-{theme}.svg")


for name in THEMES:
    draw_writes(name)
    draw_storage(name)
