"""Names of series, and the texts with which Nova answers."""

from __future__ import annotations

import re
from typing import NamedTuple


class MalformedAnswer(Exception):
    """The server sent something that Nova doesn't answer to this command."""


class Hello(NamedTuple):
    """What a server says about itself."""

    version: str
    """The version of Nova. Look for a feature instead of comparing it."""
    protocol: int
    """The version of Nova's own commands and answers."""
    features: frozenset[str]
    """What the server can do. COMMANDS.md lists the names, and a newer server can have others."""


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


class Missing(NamedTuple):
    """Points of a series that could be in an answer, but can't be read on the server."""

    name: str
    metric: str
    labels: dict[str, str]
    start: int
    """The first time in which points are missing."""
    end: int
    """The last time in which points are missing."""
    points: int | None
    """How many are missing at most, or ``None`` if that isn't known."""


class QueryAnswer(list[Series]):
    """The series of an answer to a query. If points that it needs can't be read on the server, it comes without them,
    and ``incomplete`` says which. A sum or a count over that time can be too small."""

    def __init__(self, series: list[Series] | None = None, incomplete: list[Missing] | None = None) -> None:
        super().__init__(series or [])
        self.incomplete: list[Missing] = incomplete or []


_MAX_INCOMPLETE = 100


class Retention(NamedTuple):
    """How long points are kept. Limits are texts such as ``30d`` or ``forever``."""

    default: str
    rules: dict[str, str]
    """The limit for each selector that has one."""


class Rollup(NamedTuple):
    """A rollup, as ``ROLLUP`` lists it. Times are in milliseconds since 1970, and ``None`` if they aren't set yet."""

    name: str
    selector: str
    width: str
    """Such as ``1m``."""
    functions: list[str]
    """Those of ``MIN``, ``MAX``, ``SUM``, and ``COUNT`` whose values are kept."""
    limit: str
    """How long the values are kept, such as ``365d`` or ``forever``. The server writes years in days."""
    complete: int | None
    """Every point before this time is in the values."""
    frozen: int | None
    """Values before this time can't change anymore."""
    waiting_segments: int | None
    """How many files still have points that may not be in the values. None for a user that may only use some
    metrics."""


class Backup(NamedTuple):
    """A complete backup, as ``BACKUP START`` describes it."""

    name: str
    points: int
    bytes: int
    damaged_blocks: int
    """Blocks of points that were damaged in the database, and so are in the backup."""
    unusable_segments: int
    """Files of the database so damaged that it couldn't be opened again. Only a backup finds them while Nova runs."""


_METRIC = re.compile(r"[A-Za-z0-9_.:-]+")
_PLAIN_LABEL_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_.]*")
_QUOTED = r'"(?:[^"\\]|\\(?:["\\nrt]|u\{[0-9A-Fa-f]{1,6}\}))*"'
_LABEL = re.compile(rf"[ \t]*([A-Za-z0-9_.]+|{_QUOTED})[ \t]*=[ \t]*({_QUOTED})[ \t]*(,|\}}\Z)")
_ESCAPE = re.compile(r'\\(["\\nrt]|u\{([0-9A-Fa-f]{1,6})\})')
# Written as escapes, so that a name stays on one line and doesn't change a terminal.
_NEEDS_ESCAPE = re.compile('["\\\\\x00-\x1f\x7f-\x9f\u2028\u2029]')
_ESCAPES = {'"': '\\"', "\\": "\\\\", "\n": "\\n", "\r": "\\r", "\t": "\\t"}
# A space between braces, or between the quotes around a word, doesn't end the word.
_WORD = re.compile(rf'{_QUOTED}|[^ {{"][^ {{]*(?:\{{(?:[^"}}]|{_QUOTED})*\}})?')

# Names and labels of a series together, where each label counts two more.
_MAX_SERIES_BYTES = 12_288
_MAX_LABELS = 256


def series_name(metric: str, /, **labels: str) -> str:
    """Returns the name of a series, such as ``temperature{room="kitchen"}``.

    Names and values of labels can have any text that isn't empty, as in ``**{"http route": "/cart"}``. Raises
    ValueError if this can't be the name of a series.
    """
    name = metric
    if labels:
        name += "{" + ",".join(f"{label_name(label)}={quoted(value)}" for label, value in sorted(labels.items())) + "}"
    parse_series(name)
    return name


def label_name(name: str) -> str:
    """Returns the name of a label as it is written: in quotes unless it is a letter or _ followed by letters, digits,
    _, or dots."""
    return name if _PLAIN_LABEL_NAME.fullmatch(name) else quoted(name)


def quoted(text: str) -> str:
    return '"' + _NEEDS_ESCAPE.sub(_escape, text) + '"'


def _escape(found: re.Match[str]) -> str:
    character = found[0]
    return _ESCAPES.get(character) or f"\\u{{{ord(character):x}}}"


def unquoted(text: str) -> str:
    return _ESCAPE.sub(_unescape, text[1:-1])


def _unescape(found: re.Match[str]) -> str:
    if found[2] is None:
        return {"n": "\n", "r": "\r", "t": "\t"}.get(found[1], found[1])
    code = int(found[2], 16)
    if code > 0x10FFFF or 0xD800 <= code <= 0xDFFF:
        raise ValueError(f"\\u{{{found[2]}}} is not a character")
    return chr(code)


def parse_series(name: str) -> tuple[str, dict[str, str]]:
    """Returns the metric and the labels. Raises ValueError for what the server would refuse."""
    metric, brace, rest = name.partition("{")
    if not _METRIC.fullmatch(metric):
        raise ValueError(f"{metric[:100]!r} is not the name of a metric: letters, digits, or any of _-.:")
    labels: dict[str, str] = {}
    position, separator = 0, "," if brace and rest != "}" else ""
    while separator == ",":
        found = _LABEL.match(rest, position)
        if not found:
            raise ValueError(f'the labels of {name[:100]!r} are not written as {{name="value",...}}')
        written, text, separator = found.groups()
        label = unquoted(written) if written.startswith('"') else written
        value = unquoted(text)
        if not label or (written == label and not _PLAIN_LABEL_NAME.fullmatch(label)):
            raise ValueError(f"{written[:100]!r} is not the name of a label")
        if label in labels:
            raise ValueError(f"the label {label[:100]!r} is there twice")
        if not value:
            raise ValueError(f"the label {label[:100]!r} needs a value")
        labels[label] = value
        position = found.end()
    if len(labels) > _MAX_LABELS:
        raise ValueError(f"a series has at most {_MAX_LABELS} labels")
    size = len(metric.encode()) + sum(len(label.encode()) + len(value.encode()) + 2 for label, value in labels.items())
    if size > _MAX_SERIES_BYTES:
        raise ValueError(
            f"the series has {size:,} bytes of names and labels, and at most {_MAX_SERIES_BYTES:,} are allowed"
        )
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


def parse_query(answer: object) -> QueryAnswer:
    """Reads the answer to ``QUERY``."""
    text = to_text(answer)
    words = _words(text)
    result = QueryAnswer()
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
        if position < len(words):
            listed = _count(words[position + 1])
            if words[position] != "INCOMPLETE" or not 0 < listed <= _MAX_INCOMPLETE:
                raise _malformed(text)
            position += 2
            for _ in range(listed):
                name, start, end, points = words[position : position + 4]
                times = (int(start), int(end))
                if times[0] > times[1]:
                    raise _malformed(text)
                missing_points = None if points == "-" else _count(points)
                result.incomplete.append(Missing(name, *parse_series(name), *times, missing_points))
                position += 4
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


# How many words describe a rollup. Later versions can add more.
_ROLLUP_WORDS = 8


def parse_rollups(answer: object) -> list[Rollup]:
    """Reads the answer to ``ROLLUP``."""
    text = to_text(answer)
    words = _words(text)
    try:
        if words[0] != "ROLLUPS":
            raise _malformed(text)
        count, rest = int(words[1]), words[2:]
        if count == 0 and not rest:
            return []
        size = len(rest) // count if count > 0 else 0
        if size < _ROLLUP_WORDS or size * count != len(rest):
            raise _malformed(text)
        rollups = []
        for start in range(0, len(rest), size):
            name, selector, width, functions, limit, complete, frozen, waiting = rest[start : start + _ROLLUP_WORDS]
            waiting_segments = None if waiting == "-" else _count(waiting)
            rollups.append(
                Rollup(name, selector, width, functions.split(","), limit, _time(complete), _time(frozen), waiting_segments)
            )
    except (ValueError, IndexError):
        raise _malformed(text) from None
    return rollups


def _time(word: str) -> int | None:
    return None if word == "-" else int(word)


def parse_hello(answer: object) -> Hello | None:
    """Reads the answer to ``HELLO``, or returns ``None`` if the server can't say yet what it can do."""
    if isinstance(answer, dict):
        entries = list(answer.items())
    elif isinstance(answer, (list, tuple)):
        # Version 2 of the Redis protocol has no other form for it.
        entries = list(zip(answer[::2], answer[1::2]))
    else:
        raise _malformed(answer)
    # The other entries are those of Redis, and not all of them are texts.
    fields = {to_text(name): value for name, value in entries if isinstance(name, (bytes, str))}
    if "nova_features" not in fields:
        return None
    try:
        names = to_text(fields["nova_features"]).split(",")
        return Hello(to_text(fields["version"]), int(fields["nova_protocol"]), frozenset(filter(None, names)))
    except (KeyError, TypeError, ValueError):
        raise _malformed(answer) from None


def parse_backup(answer: object) -> Backup:
    """Reads the answer to ``BACKUP START``."""
    text = to_text(answer)
    words = text.split(" ")
    try:
        if words[0] != "BACKUP" or len(words) < 6:
            raise _malformed(text)
        return Backup(words[1], *(int(word) for word in words[2:6]))
    except ValueError:
        raise _malformed(text) from None


def parse_backup_status(answer: object) -> dict[str, str]:
    """Reads the answer to ``BACKUP STATUS``."""
    text = to_text(answer)
    # The message is the last field, and can have spaces.
    head, has_message, message = text.partition(" message=")
    kind, *fields = head.split(" ")
    if kind != "BACKUPS" or not all("=" in field for field in fields):
        raise _malformed(text)
    status = dict(field.split("=", 1) for field in fields)
    if has_message:
        status["message"] = message
    return status


def is_ok(answer: object) -> bool:
    """Whether the server answered ``OK``, which redis-py can turn into ``True``."""
    return answer is True or (isinstance(answer, (bytes, str)) and to_text(answer) == "OK")


def _words(text: str) -> list[str]:
    words = _WORD.findall(text)
    # The search skips what isn't a word.
    if " ".join(words) != text:
        raise _malformed(text)
    return words


def _count(word: str) -> int:
    if not word.isascii() or not word.isdigit():
        raise ValueError(word)
    return int(word)


def _malformed(answer: object) -> MalformedAnswer:
    return MalformedAnswer(f"unexpected answer: {str(answer)[:100]!r}")
