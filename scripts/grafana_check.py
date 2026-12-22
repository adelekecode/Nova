#!/usr/bin/env python3
"""Checks that every panel of the dashboards in deploy/grafana shows data in a running Grafana.

Start deploy/grafana/compose.yaml first. This waits until Grafana has loaded the dashboards and Nova has some minutes
of data, then asks Grafana for every query of every panel, as a browser would. It fails if Grafana didn't load a
dashboard, if a query returns an error, or if it returns no values.

    python3 scripts/grafana_check.py [--grafana http://127.0.0.1:3000]

It signs in as `admin` with GRAFANA_ADMIN_PASSWORD, which compose.yaml requires too.
"""

import argparse
import base64
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

DASHBOARDS = Path(__file__).resolve().parent.parent / "deploy" / "grafana" / "dashboards"
DATASOURCE = "nova"
# Rates need two points in their window. Prometheus sends every 10 seconds, and $__rate_interval is at least 40.
SETTLE_SECONDS = 50


class Grafana:
    def __init__(self, address: str, password: str):
        self.address = address.rstrip("/")
        login = base64.b64encode(f"admin:{password}".encode()).decode()
        self.headers = {"Authorization": f"Basic {login}", "Content-Type": "application/json"}

    def call(self, path: str, body: dict | None = None) -> tuple[int, dict]:
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(self.address + path, data=data, headers=self.headers)
        try:
            with urllib.request.urlopen(request, timeout=60) as answer:
                return answer.status, json.loads(answer.read() or b"{}")
        except urllib.error.HTTPError as error:
            text = error.read()
            try:
                return error.code, json.loads(text)
            except ValueError:
                return error.code, {"message": text.decode(errors="replace")[:500]}

    def query(self, target: dict, expr: str) -> dict:
        """Runs one target over the last 15 minutes and returns its result: status, frames, and maybe an error."""
        query = {
            "refId": "A",
            "datasource": {"type": "prometheus", "uid": DATASOURCE},
            "expr": expr,
            "range": target.get("range", True),
            "instant": target.get("instant", False),
            "format": target.get("format", "time_series"),
            "legendFormat": target.get("legendFormat", ""),
            "intervalMs": 15000,
            "maxDataPoints": 300,
        }
        status, answer = self.call("/api/ds/query", {"from": "now-15m", "to": "now", "queries": [query]})
        result = answer.get("results", {}).get("A")
        if result is None:
            return {"status": status, "error": answer.get("message") or json.dumps(answer)[:500]}
        return result


def wait(what: str, seconds: int, check):
    """Calls `check` until it returns something true, and returns that."""
    deadline = time.monotonic() + seconds
    last = None
    while time.monotonic() < deadline:
        try:
            found = check()
            if found:
                return found
        except (urllib.error.URLError, ConnectionError, TimeoutError) as error:
            last = error
        time.sleep(3)
    sys.exit(f"Gave up waiting for {what} after {seconds} seconds{f': {last}' if last else ''}")


def values_in(result: dict) -> int:
    """How many values that aren't empty the frames of a result have, besides their times."""
    count = 0
    for frame in result.get("frames") or []:
        columns = (frame.get("data") or {}).get("values") or []
        fields = (frame.get("schema") or {}).get("fields") or []
        for index, column in enumerate(columns):
            kind = fields[index].get("type") if index < len(fields) else None
            if kind == "number":
                count += sum(1 for value in column if value is not None)
    return count


def resolve(grafana: Grafana, variable: dict) -> str:
    """Picks the first value of a variable, sorted, as Grafana does when nothing is chosen."""
    if variable["type"] == "datasource":
        return DATASOURCE
    definition = variable.get("definition") or variable.get("query")
    if isinstance(definition, dict):
        definition = definition.get("query", "")
    found = re.fullmatch(r"label_values\(\s*(?:(.+?)\s*,\s*)?([A-Za-z_][A-Za-z0-9_]*)\s*\)", definition or "")
    if not found:
        sys.exit(f"Can't check the variable {variable['name']}: {definition!r} isn't label_values(...)")
    selector, label = found.groups()
    path = f"/api/datasources/uid/{DATASOURCE}/resources/api/v1/label/{label}/values"
    if selector:
        path += "?" + urllib.parse.urlencode({"match[]": selector})
    status, answer = grafana.call(path)
    values = sorted(answer.get("data") or [])
    if status != 200 or not values:
        sys.exit(f"The variable {variable['name']} has no values ({status}): {json.dumps(answer)[:300]}")
    return values[0]


def interpolate(expr: str, values: dict[str, str]) -> str:
    # Longer names first, so that $metric doesn't take the start of $metrics.
    for name in sorted(values, key=len, reverse=True):
        value = values[name].replace("\\", "\\\\").replace('"', '\\"')
        expr = expr.replace("${" + name + "}", value).replace("$" + name, value)
    return expr


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--grafana", default="http://127.0.0.1:3000")
    arguments = parser.parse_args()
    password = os.environ.get("GRAFANA_ADMIN_PASSWORD")
    if not password:
        sys.exit("GRAFANA_ADMIN_PASSWORD is missing. It is in deploy/grafana/.env")
    grafana = Grafana(arguments.grafana, password)

    wait("Grafana", 300, lambda: grafana.call("/api/health")[1].get("database") == "ok")
    boards = [json.loads(path.read_text()) for path in sorted(DASHBOARDS.glob("*.json"))]
    if not boards:
        sys.exit(f"No dashboards in {DASHBOARDS}")
    for board in boards:
        loaded = wait(f"Grafana to load {board['uid']}", 120,
                      lambda: grafana.call(f"/api/dashboards/uid/{board['uid']}")[1].get("dashboard"))
        if len(loaded.get("panels", [])) != len(board["panels"]):
            sys.exit(f"Grafana loaded {board['uid']} with {len(loaded.get('panels', []))} panels, not {len(board['panels'])}")

    first = wait("Nova's own metrics to arrive", 240,
                 lambda: values_in(grafana.query({}, "nova_ready")) > 0)
    print(f"Data arrived ({first} values). Waiting {SETTLE_SECONDS} seconds more, so that rates have two points.")
    time.sleep(SETTLE_SECONDS)

    failures = []
    checked = 0
    for board in boards:
        values = {variable["name"]: resolve(grafana, variable) for variable in board["templating"]["list"]}
        print(f"{board['title']}: " + ", ".join(f"{name} = {value}" for name, value in values.items()))
        for panel in board["panels"]:
            targets = panel.get("targets") or []
            if not targets:
                failures.append(f"{board['uid']}: the panel {panel['title']!r} has no query")
            for target in targets:
                checked += 1
                expr = interpolate(target["expr"], values)
                result = grafana.query(target, expr)
                count = values_in(result)
                where = f"{board['uid']} / {panel['title']} / {target['refId']}: {expr}"
                if result.get("error") or result.get("status", 200) >= 400:
                    failures.append(f"{where}\n    error {result.get('status')}: {result.get('error')}")
                elif count == 0:
                    failures.append(f"{where}\n    no values")
                else:
                    print(f"  ok  {count:>6} values  {panel['title']} / {target['refId']}")

    if failures:
        print(f"\n{len(failures)} of {checked} queries failed:", file=sys.stderr)
        for failure in failures:
            print(f"  {failure}", file=sys.stderr)
        return 1
    print(f"\nAll {checked} queries of {len(boards)} dashboards returned data.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
