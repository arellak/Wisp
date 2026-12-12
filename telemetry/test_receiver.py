"""Synthetic tests. No network or daemon required."""

from contextlib import closing, redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

import receiver


EXAMPLE = Path(__file__).with_name("report.json").read_bytes()
SAMPLE = json.loads(EXAMPLE)


class ReceiverTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.db = Path(tmp.name).resolve() / "counts.sqlite"
        env = patch.dict(os.environ, {
            "WISP_HOME": tmp.name,
            "WISP_TELEMETRY_DB": str(self.db),
            "WISP_TELEMETRY_RELEASES": "0.1.0,0.2.0",
        })
        env.start()
        self.addCleanup(env.stop)

    def send(self, body=EXAMPLE, **changes):
        env = {
            "REQUEST_METHOD": "POST",
            "PATH_INFO": "/v1/reports",
            "CONTENT_TYPE": "application/json",
            "CONTENT_LENGTH": str(len(body)),
            "wsgi.input": io.BytesIO(body),
            "wsgi.errors": io.StringIO(),
            "REMOTE_ADDR": "192.0.2.1",
            "HTTP_USER_AGENT": "synthetic private name",
            **changes,
        }
        status = []
        output = io.StringIO()
        with redirect_stdout(output), redirect_stderr(output):
            result = receiver.application(env, lambda s, _: status.append(s))
        self.assertEqual(list(result), [])
        self.assertEqual(output.getvalue(), "")
        self.assertEqual(env["wsgi.errors"].getvalue(), "")
        return int(status[0].split()[0])

    def test_preflight_validates_before_opening_storage(self):
        with patch.dict(os.environ, WISP_TELEMETRY_RELEASES="invalid"):
            with self.assertRaises(ValueError):
                receiver.preflight()
        self.assertFalse(self.db.exists())
        with patch.dict(os.environ, WISP_TELEMETRY_DB=str(self.db / "missing.sqlite")):
            with self.assertRaises(sqlite3.OperationalError):
                receiver.preflight()
        receiver.preflight()
        with closing(sqlite3.connect(self.db)) as db:
            self.assertEqual(db.execute("SELECT COUNT(*) FROM counts").fetchone()[0], 0)
        self.assertEqual(self.send(), 204)
        receiver.preflight()
        with closing(sqlite3.connect(self.db)) as db:
            starts = db.execute("SELECT n FROM counts WHERE dimension='ram' AND metric='start'")
            self.assertEqual(starts.fetchall(), [(1,)])

    def test_service_uses_private_storage_and_loopback(self):
        units = Path(__file__).parent / "systemd"
        web = (units / "wisp-telemetry.service").read_text(encoding="utf-8")
        prune = (units / "wisp-telemetry-prune.service").read_text(encoding="utf-8")
        for unit in (web, prune):
            self.assertIn("StateDirectoryMode=0700", unit)
            self.assertIn("EnvironmentFile=/etc/wisp-telemetry.conf", unit)
        command = next(line for line in web.splitlines() if line.startswith("ExecStart=")).split()
        self.assertEqual(int(command[command.index("--umask") + 1], 0), 0o077)
        self.assertEqual(command[command.index("--bind") + 1], "127.0.0.1:8081")

    def test_contract(self):
        self.assertEqual(self.send(), 204)
        self.assertEqual(self.send(CONTENT_TYPE="application/json; charset=utf-8"), 204)
        unavailable = dict.fromkeys(receiver.BOUNDS)
        upper = {key: len(bounds) for key, bounds in receiver.BOUNDS.items()}
        for fields in (unavailable, upper):
            self.assertEqual(self.send(json.dumps(SAMPLE | fields).encode()), 204)
        with closing(sqlite3.connect(self.db)) as db:
            tables = db.execute("SELECT name FROM sqlite_master WHERE type='table'")
            self.assertEqual(tables.fetchall(), [("counts",)])
            labels = db.execute("SELECT DISTINCT dimension FROM counts")
            self.assertEqual({name for name, in labels}, set(receiver.DIMENSIONS))
            fields = db.execute("PRAGMA table_info(counts)")
            self.assertEqual([row[1] for row in fields],
                             ["day", "release", "dimension", "cohort", "metric", "bucket", "n"])
        data = self.db.read_bytes()
        for item in (b"192.0.2.1", b"synthetic private name", EXAMPLE):
            self.assertNotIn(item, data)

    def test_invalid_payloads_leave_no_storage(self):
        for body in (
            b"{", b"[]", b"null", b"\xff", b'{"schema": 1,' + EXAMPLE[1:],
            EXAMPLE.replace(b'"cores": 2', b'"cores": NaN'),
        ):
            self.assertEqual(self.send(body), 400)
        for key in SAMPLE:
            record = SAMPLE.copy()
            del record[key]
            self.assertEqual(self.send(json.dumps(record).encode()), 400)
        for key, values in {
            "path": ["synthetic private name"],
            "schema": [0, 1.0, True, 2],
            "release": [None, "0.1.0+build", "1.2.3", ["0.1.0"]],
            "arch": [None, "x86"],
            "start": ["error text", {}],
            "windows": ["11.1234", 11],
            "wsl": [2, "2.6.1"],
            **{name: [-1, True, 1.0, "0", len(bounds) + 1] for name, bounds in receiver.BOUNDS.items()},
        }.items():
            for value in values:
                with self.subTest(key=key, value=value):
                    body = json.dumps(SAMPLE | {key: value}).encode()
                    self.assertEqual(self.send(body), 400)
        self.assertFalse(self.db.exists())

    def test_http_boundaries(self):
        self.assertEqual(self.send(REQUEST_METHOD="GET"), 405)
        self.assertEqual(self.send(PATH_INFO="/summary"), 404)
        self.assertEqual(self.send(QUERY_STRING="x=y"), 404)
        self.assertEqual(self.send(CONTENT_TYPE="text/plain"), 415)
        self.assertEqual(self.send(HTTP_CONTENT_ENCODING="gzip"), 415)
        self.assertEqual(self.send(CONTENT_LENGTH=""), 411)
        self.assertEqual(self.send(CONTENT_LENGTH=str(len(EXAMPLE) + 1)), 400)
        stream = io.BytesIO(b"x" * (receiver.MAX_BODY + 1))
        self.assertEqual(self.send(CONTENT_LENGTH=str(receiver.MAX_BODY + 1),
                                   **{"wsgi.input": stream}), 413)
        self.assertEqual(stream.tell(), 0)
        self.assertFalse(self.db.exists())

    def test_unavailable_configuration_and_storage(self):
        for releases in ("", "0.1.0,dev", "1.2", "1.2.03", "0.1.0," * 8 + "1.0.0"):
            with patch.dict(os.environ, WISP_TELEMETRY_RELEASES=releases):
                self.assertEqual(self.send(), 503)
        with patch.dict(os.environ, WISP_TELEMETRY_DB="relative.sqlite"):
            self.assertEqual(self.send(), 503)
        with patch.object(receiver, "store", side_effect=sqlite3.OperationalError):
            self.assertEqual(self.send(), 503)
        self.assertFalse(self.db.exists())

    def test_release_and_ram_comparison(self):
        for row, count in (
            ({"ram": 1, "start": "warm", "startup": 1}, 9),
            ({"ram": 1, "start": "warm", "startup": 3}, 1),
            ({"ram": 1, "start": "failed", "startup": 8}, 2),
            ({"ram": 3, "start": "cold", "startup": 9}, 10),
            ({"ram": 4}, 9),
            ({"ram": 1, "release": "0.2.0", "engine_cpu": None}, 10),
        ):
            for _ in range(count):
                self.assertEqual(self.send(json.dumps(SAMPLE | row).encode()), 204)

        low, high, newer = receiver.summary(self.db, "ram")
        self.assertEqual((low["release"], low["ram"], low["reports"], low["failed"]),
                         ("0.1.0", ">4 to 8", 12, 2))
        self.assertEqual(low["metrics"]["startup_warm"], {
            "samples": 10, "p50": ">500 to 1000", "p95": ">1500 to 2000",
        })
        self.assertEqual(high["metrics"]["startup_cold"]["p50"], ">30000")
        self.assertEqual(high["ram"], ">16 to 32")
        self.assertEqual(newer["release"], "0.2.0")
        self.assertNotIn("engine_cpu", newer["metrics"])
        self.assertNotIn("cores", newer)
        self.assertEqual(len(list(receiver.summary(self.db, "cores"))), 2)

    def test_sparse_metric_and_expiry_without_new_reports(self):
        with patch.object(receiver, "day", return_value=100):
            for i in range(10):
                sample = SAMPLE | {"startup": 3 if i else None}
                self.assertEqual(self.send(json.dumps(sample).encode()), 204)
        with patch.object(receiver, "day", return_value=129):
            row, = receiver.summary(self.db, "arch")
            self.assertNotIn("startup_unknown", row["metrics"])
            self.assertEqual(row["reports"], 10)
        with patch.object(receiver, "day", return_value=130):
            self.assertEqual(list(receiver.summary(self.db, "arch")), [])
            receiver.store(self.db)
        with closing(sqlite3.connect(self.db)) as db:
            count, = db.execute("SELECT COUNT(*) FROM counts").fetchone()
            self.assertEqual(count, 0)
