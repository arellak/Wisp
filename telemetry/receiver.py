"""Accept Wisp v1 reports and expose only a local aggregate query tool."""

import argparse
from collections import Counter, defaultdict
from contextlib import closing
from datetime import datetime, timezone
from http import HTTPStatus
import json
import os
from pathlib import Path
import re
import sqlite3

MAX_BODY = 1024
DAYS = 30
MIN_REPORTS = 10
VERSION = re.compile(r"(?:0|[1-9][0-9]{0,4})(?:\.(?:0|[1-9][0-9]{0,4})){2}")

# Index i means (bounds[i-1], bounds[i]]. The last index is the overflow bin.
BOUNDS = {
    "cores": (2, 4, 8, 16, 32),
    "ram": (4, 8, 16, 32, 64),
    "startup": (500, 1000, 1500, 2000, 3000, 4000, 6000, 10000, 30000),
    "daemon_memory": (5, 10, 15, 20, 30, 50, 100),
    "engine_memory": (100, 200, 300, 500, 1024, 2048, 4096),
    "engine_cpu": (1, 5, 10, 25, 50, 100, 200, 400),
    "containers": (0, 1, 3, 5, 10, 20, 50),
}
CATEGORIES = {
    "arch": ("x64", "arm64", "other"),
    "windows": ("10", "11", "other", "unknown"),
    "wsl": ("1", "2", "3", "other", "unknown"),
    "start": ("cold", "warm", "unknown", "failed"),
}
FIELDS = {"schema", "release", *CATEGORIES, *BOUNDS}
DIMENSIONS = ("arch", "cores", "ram", "windows", "wsl", "containers")
METRICS = ("daemon_memory", "engine_memory", "engine_cpu", "containers")


def unique_keys(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def parse(body, releases):
    report = json.loads(body.decode("utf-8"), object_pairs_hook=unique_keys)
    if type(report) is not dict or report.keys() != FIELDS:
        raise ValueError
    if type(report["schema"]) is not int or report["schema"] != 1:
        raise ValueError
    if report["release"] not in releases:
        raise ValueError
    for field, values in CATEGORIES.items():
        if report[field] not in values:
            raise ValueError
    for field, bounds in BOUNDS.items():
        value = report[field]
        if value is not None and (type(value) is not int or not 0 <= value <= len(bounds)):
            raise ValueError
    return report


def day():
    return datetime.now(timezone.utc).date().toordinal()


def database():
    path = Path(os.environ["WISP_TELEMETRY_DB"])
    if not path.is_absolute():
        raise ValueError("Set WISP_TELEMETRY_DB to an absolute file path")
    return path


def increments(report, today):
    start = report["start"]
    for dimension in DIMENSIONS:
        value = report[dimension]
        group = (today, report["release"], dimension, "unknown" if value is None else str(value))
        yield (*group, "start", CATEGORIES["start"].index(start))
        if start != "failed" and report["startup"] is not None:
            yield (*group, "startup_" + start, report["startup"])
        for metric in METRICS:
            if metric != dimension and report[metric] is not None:
                yield (*group, metric, report[metric])


def store(path, report=None):
    today = day()
    with closing(sqlite3.connect(path, timeout=1)) as db, db:
        db.execute("PRAGMA secure_delete = ON")
        db.execute("PRAGMA max_page_count = 32768")
        db.execute("""CREATE TABLE IF NOT EXISTS counts (
            day INTEGER, release TEXT, dimension TEXT, cohort TEXT,
            metric TEXT, bucket INTEGER, n INTEGER NOT NULL,
            PRIMARY KEY(day, release, dimension, cohort, metric, bucket)
        ) WITHOUT ROWID""")
        db.execute("DELETE FROM counts WHERE day <= ?", (today - DAYS,))
        if report is not None:
            db.executemany(
                """INSERT INTO counts VALUES (?, ?, ?, ?, ?, ?, 1)
                   ON CONFLICT DO UPDATE SET n = n + 1""",
                increments(report, today),
            )


def allowed_releases():
    releases = os.environ.get("WISP_TELEMETRY_RELEASES", "").split(",")
    if len(releases) > 8 or not all(VERSION.fullmatch(v) for v in releases):
        raise ValueError("Invalid WISP_TELEMETRY_RELEASES")
    return releases


def preflight():
    """Validate the deployment and exercise writable storage without adding a report."""
    allowed_releases()
    store(database())


def receive(env):
    if env.get("PATH_INFO") != "/v1/reports" or env.get("QUERY_STRING"):
        return HTTPStatus.NOT_FOUND
    if env.get("REQUEST_METHOD") != "POST":
        return HTTPStatus.METHOD_NOT_ALLOWED
    media = env.get("CONTENT_TYPE", "").lower().replace(" ", "")
    if media not in ("application/json", "application/json;charset=utf-8") or env.get("HTTP_CONTENT_ENCODING"):
        return HTTPStatus.UNSUPPORTED_MEDIA_TYPE
    size = env.get("CONTENT_LENGTH", "")
    if not size or not re.fullmatch("[0-9]+", size):
        return HTTPStatus.LENGTH_REQUIRED
    if len(size) > 4 or int(size) > MAX_BODY:
        return HTTPStatus.REQUEST_ENTITY_TOO_LARGE
    try:
        releases = allowed_releases()
    except ValueError:
        return HTTPStatus.SERVICE_UNAVAILABLE
    try:
        body = env["wsgi.input"].read(int(size))
        if len(body) != int(size):
            return HTTPStatus.BAD_REQUEST
        report = parse(body, releases)
    except (ValueError, RecursionError, OSError):
        return HTTPStatus.BAD_REQUEST
    try:
        store(database(), report)
    except (KeyError, ValueError, sqlite3.Error):
        return HTTPStatus.SERVICE_UNAVAILABLE
    return HTTPStatus.NO_CONTENT


def application(environ, start_response):
    status = receive(environ)
    headers = [("Cache-Control", "no-store")]
    if status == HTTPStatus.METHOD_NOT_ALLOWED:
        headers.append(("Allow", "POST"))
    start_response(f"{status.value} {status.phrase}", headers)
    return []


def interval(field, index):
    bounds = BOUNDS[field]
    if index == len(bounds):
        return f">{bounds[-1]}"
    lower = "0" if index == 0 else f">{bounds[index - 1]}"
    return f"{lower} to {bounds[index]}"


def distribution(metric, counts):
    field = "startup" if metric.startswith("startup_") else metric
    total = sum(counts.values())
    result = {"samples": total}
    cumulative = 0
    for bucket, n in sorted(counts.items()):
        cumulative += n
        for percentile in (50, 95):
            if cumulative * 100 >= total * percentile:
                result.setdefault(f"p{percentile}", interval(field, bucket))
    return result


def summary(path, dimension):
    today = day()
    groups = defaultdict(lambda: defaultdict(Counter))
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        rows = db.execute(
            """SELECT release, cohort, metric, bucket, SUM(n) FROM counts
               WHERE day > ? AND day <= ? AND dimension = ?
               GROUP BY release, cohort, metric, bucket ORDER BY release, cohort""",
            (today - DAYS, today, dimension),
        )
        for release, cohort, metric, bucket, n in rows:
            groups[release, cohort][metric][bucket] = n

    for (release, cohort), metrics in groups.items():
        starts = metrics.pop("start")
        reports = sum(starts.values())
        if reports < MIN_REPORTS:
            continue
        if dimension in BOUNDS and cohort != "unknown":
            cohort = interval(dimension, int(cohort))
        yield {
            "release": release,
            dimension: cohort,
            "reports": reports,
            "failed": starts[CATEGORIES["start"].index("failed")],
            "metrics": {
                key: distribution(key, counts)
                for key, counts in metrics.items()
                if sum(counts.values()) >= MIN_REPORTS
            },
        }


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest="command", required=True)
    commands.add_parser("check", help="Validate the release list and initialize storage")
    commands.add_parser("prune", help="Expire old counters, including when traffic stops")
    query = commands.add_parser("summary", help="Compare Wisp releases by one dimension")
    query.add_argument("--by", choices=DIMENSIONS, default="ram")
    args = cli.parse_args()
    if args.command == "check":
        try:
            preflight()
        except (KeyError, ValueError, sqlite3.Error):
            cli.exit(1, "Receiver configuration or storage unavailable.\n")
    elif args.command == "prune":
        store(database())
    else:
        print(json.dumps(list(summary(database(), args.by)), indent=2))
