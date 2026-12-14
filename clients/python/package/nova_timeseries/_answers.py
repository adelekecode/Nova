"""Names of series, and the texts with which Nova answers."""

from __future__ import annotations

import re
from typing import NamedTuple


class MalformedAnswer(Exception):
    """The server sent something that Nova doesn't answer to this command."""


class Point(NamedTuple):
    """A value at a time, which is in milliseconds since 1970."""

    timestamp: int
    value: float


class Series(NamedTuple):
    """One series in the answer to a query."""

    name: str
    metric: str
    labels: dict[str, str]
    points: list[Point]


class Retention(NamedTuple):
    """How long points are kept. Limits are texts such as ``30d`` or ``forever``."""

    default: str
    rules: dict[str, str]
    """The limit for each selector that has one."""


_METRIC = re.compile(r"[A-Za-z0-9_.:-]{1,255}")
_LABEL_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,63}")
_QUOTED = r'"(?:[^"\\]|\\["\\])*"'
_LABEL = re.compile(rf"[ \t]*([A-Za-z0-9_]+)[ \t]*=[ \t]*({_QUOTED})[ \t]*(,|\}}\Z)")
_ESCAPE = re.compile(r'\\(["\\])')
_CONTROL = re.compile(r"[\x00-\x1f\x7f-\x9f]")
# A space between braces, or between the quotes around a word, doesn't end the word.
_WORD = re.compile(rf'{_QUOTED}|[^ {{"][^ {{]*(?:\{{(?:[^"}}]|{_QUOTED})*\}})?')

_MAX_VALUE_BYTES = 255
_MAX_LABELS = 32


def series_name(metric: str, /, **labels: str) -> str:
    """Returns the name of a series, such as ``temperature{room="kitchen"}``.

    Values can have any characters except control characters. Raises ValueError if this can't be the name of a series.
    """
    name = metric
    if labels:
        name += "{" + ",".join(f"{label}={quoted(value)}" for label, value in sorted(labels.items())) + "}"
    parse_series(name)
    return name


def quoted(text: str) -> str:
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"') + '"'


def unquoted(text: str) -> str:
    return _ESCAPE.sub(r"\1", text[1:-1])


def parse_series(name: str) -> tuple[str, dict[str, str]]:
    """Returns the metric and the labels. Raises ValueError for what the server would refuse."""
    metric, brace, rest = name.partition("{")
    if not _METRIC.fullmatch(metric):
        raise ValueError(f"{metric[:100]!r} is not the name of a metric: 1 to 255 letters, digits, or any of _-.:")
    labels: dict[str, str] = {}
    if not brace or rest == "}":
        return metric, labels
    position, separator = 0, ","
    while separator == ",":
        found = _LABEL.match(rest, position)
        if not found:
            raise ValueError(f'the labels of {name[:100]!r} are not written as {{name="value",...}}')
        label, text, separator = found.groups()
        value = unquoted(text)
        if not _LABEL_NAME.fullmatch(label):
            raise ValueError(f"{label[:100]!r} is not the name of a label")
        if label in labels:
            raise ValueError(f"the label {label!r} is there twice")
        if not 1 <= len(value.encode()) <= _MAX_VALUE_BYTES or _CONTROL.search(value):
            raise ValueError(f"the label {label!r} needs a value of 1 to 255 bytes without control characters")
        labels[label] = value
        position = found.end()
    if len(labels) > _MAX_LABELS:
        raise ValueError(f"a series has at most {_MAX_LABELS} labels")
    return metric, labels


def to_text(answer: object) -> str:
    """Accepts both forms, which depend on ``decode_responses`` of redis-py."""
    if isinstance(answer, bytes):
        return answer.decode()
    if isinstance(answer, str):
        return answer
    raise _malformed(answer)


def parse_points(answer: object) -> list[Point]:
    """Reads the answer to ``RANGE``."""
    text = to_text(answer)
    try:
        kind, count, body = text.split(" ", 2)
        parts = [part.split(" ") for part in body.split(";") if part]
        points = [Point(int(time), float(value)) for time, value in parts]
    except ValueError:
        raise _malformed(text) from None
    if kind != "POINTS" or count != str(len(points)):
        raise _malformed(text)
    return points


def parse_query(answer: object) -> list[Series]:
    """Reads the answer to ``QUERY``."""
    text = to_text(answer)
    words = _words(text)
    result = []
    try:
        if words[0] != "SERIES":
            raise _malformed(text)
        position = 2
        for _ in range(int(words[1])):
            name, end = words[position], position + 2 + 2 * int(words[position + 1])
            times, values = words[position + 2 : end : 2], words[position + 3 : end : 2]
            if len(words) < end:
                raise _malformed(text)
            points = [Point(int(time), float(value)) for time, value in zip(times, values)]
            result.append(Series(name, *parse_series(name), points))
            position = end
    except (ValueError, IndexError):
        raise _malformed(text) from None
    if position != len(words):
        raise _malformed(text)
    return result


def parse_list(answer: object) -> tuple[list[str], bool]:
    """Reads the answer to ``LIST``, and whether there are more names."""
    text = to_text(answer)
    kind, count, state, *names = _words(text) + [""] * 3
    names = names[:-3]
    if kind != "LIST" or state not in ("END", "MORE") or count != str(len(names)):
        raise _malformed(text)
    return [unquoted(name) if name.startswith('"') else name for name in names], state == "MORE"


def parse_retention(answer: object) -> Retention:
    """Reads the answer to ``RETENTION``."""
    text = to_text(answer)
    words = _words(text)
    if len(words) < 3 or words[0] != "RETENTION" or len(words) % 2 == 0 or words[2] != str((len(words) - 3) // 2):
        raise _malformed(text)
    return Retention(words[1], dict(zip(words[3::2], words[4::2])))


def _words(text: str) -> list[str]:
    words = _WORD.findall(text)
    # The search skips what isn't a word.
    if " ".join(words) != text:
        raise _malformed(text)
    return words


def _malformed(answer: object) -> MalformedAnswer:
    return MalformedAnswer(f"unexpected answer: {str(answer)[:100]!r}")
