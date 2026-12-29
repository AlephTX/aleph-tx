"""Synthetic SHM, session ingestion, alert transitions. No live service, account or webhook."""

import copy
import itertools
import json
import tempfile
import unittest
from pathlib import Path
from unittest import mock

if __package__:
    from . import alerts, monitor
    from .quote_consumption import PAIR_ROUTE, PAIR_UNIT, SCOPE_KEY, invocation_digest, source_digest, valid_manifest
    from .telemetry_store import TelemetryStore
else:
    import alerts
    import monitor
    from quote_consumption import PAIR_ROUTE, PAIR_UNIT, SCOPE_KEY, invocation_digest, source_digest, valid_manifest
    from telemetry_store import TelemetryStore

NOW = 2_000_000
SOURCE = source_digest(monitor.MATRIX, monitor.DEPTH)
RUN = "1234567890abcdef1234567890abcdef"
KEY = "quote_shm_7_123"
LIVE = "aleph-tx-live"


def manifest():
    return {
        "version": 1, "invocation": invocation_digest(RUN), "legs": 76, "rest_legs": 0, "invalid_legs": 0,
        "markets": [{"source": SOURCE, "exchange_id": exch, "symbol_id": 123, "connected": 38, "unavailable": 0}
                    for exch in (7, 9)],
    }


def market(exchange, state="live", optional=True):
    return {"venue": f"Venue{exchange}", "symbol": "TEST", "state": state, "optional": optional,
            "exchange_id": exchange, "symbol_id": 123}


def inputs(*, pair="active", live="inactive", state="stale", optional=True):
    services = {PAIR_UNIT: {"ActiveState": pair, "invocation": invocation_digest(RUN)}, LIVE: {"ActiveState": live}}
    status = {"services": services, "markets": [market(7, state, optional), market(9)], "quote_source": SOURCE}
    entry = {
        "telemetry_status": "ok",
        "session": {"exchange": PAIR_ROUTE, "last_ms": NOW, "stopped_ms": None},
        "snapshot": {"confirmed_position": 0.0}, "quote_consumption": manifest(),
    }
    units = {PAIR_UNIT: entry}
    if live == "active":
        units[LIVE] = {"telemetry_status": "ok", "session": {"exchange": "lighter", "last_ms": NOW},
                       "snapshot": {"ts_ms": NOW}}
    return status, {"unit_sessions": units}


def warning_keys(status, summary):
    return {a["key"] for a in alerts.evaluate(status, summary, NOW)}


class CoverageTests(unittest.TestCase):
    def test_rust_v1_digest_vectors_and_invalid_invocation(self):
        self.assertEqual(SOURCE, "46aea8cc4333f16e61cfcda9170aa403ef93be7e657839278693a61e112cb86f")
        self.assertEqual(invocation_digest(RUN), "cc75443d8979fe5cdbdf2de55b822ec8b63bc55348c2e451b46b19f4746885ca")
        for invalid in ("0" * 32, None, "xyz"):
            self.assertIsNone(invocation_digest(invalid))

    def test_twelve_case_pair_and_original_live_matrix(self):
        for pair, optional, state in itertools.product((True, False), (True, False), ("stale", "waiting", "live")):
            with self.subTest(pair=pair, optional=optional, state=state):
                status, summary = inputs(pair="active" if pair else "inactive",
                                         live="inactive" if pair else "active", state=state, optional=optional)
                expected = {KEY} if state != "live" and (pair or not optional) else set()
                self.assertEqual(warning_keys(status, summary), expected)

    def test_connected_legs_missing_key_optional_nonconsumer_and_failed_attachment(self):
        status, summary = inputs(state="live")
        status["markets"].append(market(11, "waiting"))
        self.assertEqual(warning_keys(status, summary), set())
        # Same display text cannot fill a missing subscription from another exchange.
        status["markets"][0]["exchange_id"] = 3
        self.assertEqual(warning_keys(status, summary), {KEY})
        status["markets"][0]["exchange_id"] = 7
        m = summary["unit_sessions"][PAIR_UNIT]["quote_consumption"]
        m["markets"][0].update(connected=37, unavailable=1)
        a = alerts.evaluate(status, summary, NOW)
        self.assertEqual(len(a), 1)
        self.assertIn("1 腿未接入", a[0]["message"])
        self.assertIn("38 腿", a[0]["message"])
        status["markets"][0]["state"] = "stale"
        self.assertEqual(warning_keys(status, summary), {KEY})
        m.update(rest_legs=76, markets=[])
        status["markets"] = []
        self.assertEqual(warning_keys(status, summary), set())
        m.update(rest_legs=74, invalid_legs=2)
        self.assertEqual(warning_keys(status, summary), {SCOPE_KEY})

    def test_invalid_manifest_never_proves_healthy_consumption(self):
        for mutation in ({"version": True}, {"version": 2}, {"legs": 78}, {"legs": -1}, {"markets": None},
                         {"invalid_legs": False}, {"unknown": "field"}, {"invocation": "bad"}):
            with self.subTest(mutation=mutation):
                self.assertFalse(valid_manifest({**manifest(), **mutation}))
        data = manifest()
        data["markets"][1] = copy.deepcopy(data["markets"][0])
        self.assertFalse(valid_manifest(data))
        data = manifest()
        data["markets"][0]["symbol_id"] = True
        self.assertFalse(valid_manifest(data))

    def test_stale_session_unknown_mapping_and_missing_source_hold_previous_until_fresh(self):
        status, summary = inputs()
        posts = []
        alerter = alerts.Alerter("unused", post=lambda _, payload: posts.append(payload["text"]))
        alerter.update(alerts.evaluate(status, summary, NOW))
        self.assertEqual(len(posts), 1)
        for reason in ("restart", "absent", "legacy", "conflict", "different_source", "source_lost"):
            with self.subTest(reason=reason):
                current, data = inputs(state="live")
                entry = data["unit_sessions"][PAIR_UNIT]
                if reason == "restart":
                    current["services"][PAIR_UNIT]["invocation"] = invocation_digest("a" * 32)
                elif reason == "absent":
                    data = {}
                elif reason == "legacy":
                    entry.pop("quote_consumption")
                elif reason == "conflict":
                    entry["quote_consumption"]["markets"] = []
                elif reason == "different_source":
                    current["quote_source"] = "d" * 64
                else:
                    current["markets"] = []
                active = alerter.update(alerts.evaluate(current, data, NOW))
                self.assertEqual({a["key"] for a in active}, {KEY, SCOPE_KEY})
                self.assertFalse(any("[resolved]" in msg for msg in posts))
        self.assertEqual(len(posts), 2)
        status["markets"][0]["state"] = "live"
        for _ in range(2):
            self.assertEqual(alerter.update(alerts.evaluate(status, summary, NOW)), [])
        self.assertEqual(len(posts), 3)
        self.assertEqual(posts[-1].count("[resolved]"), 2)

    def test_stopped_session_keeps_existing_telemetry_alert(self):
        status, summary = inputs()
        summary["unit_sessions"][PAIR_UNIT]["session"]["stopped_ms"] = NOW
        self.assertEqual(warning_keys(status, summary), {SCOPE_KEY, f"telemetry_session_missing_{PAIR_UNIT}"})

    def test_shared_market_one_transition_until_last_consumer_retires(self):
        posts = []
        alerter = alerts.Alerter("unused", post=lambda _, payload: posts.append(payload["text"]))
        for live, pair in (("active", "active"), ("active", "inactive"), ("active", "active"),
                           ("inactive", "active"), ("inactive", "activating")):
            status, summary = inputs(pair=pair, live=live, optional=False)
            active = alerter.update(alerts.evaluate(status, summary, NOW))
            self.assertEqual([a["key"] for a in active], [KEY])
            self.assertEqual(len(posts), 1)
        status, summary = inputs(pair="inactive")
        self.assertEqual(alerter.update(alerts.evaluate(status, summary, NOW)), [])
        self.assertIn("[retired]", posts[-1])
        self.assertNotIn("[resolved]", posts[-1])


class ConsumptionStoreTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.path = self.root / "synthetic.jsonl"
        self.store = TelemetryStore(":memory:", self.root)
        self.addCleanup(self.store.db.close)
        self.header = {"type": "session", "ts_ms": NOW, "session_id": self.path.stem,
                       "exchange": PAIR_ROUTE, "quote_consumption": manifest()}

    def append(self, *records):
        with self.path.open("a") as fp:
            for record in records:
                fp.write(json.dumps(record) + "\n")
        self.store.ingest()

    def test_ingestion_idempotency_privacy_conflict_and_pruning(self):
        self.append(self.header, self.header)
        self.store.ingest()
        self.assertEqual(self.store.alert_summary(NOW)["unit_sessions"][PAIR_UNIT]["quote_consumption"], manifest())
        self.assertNotIn("quote_consumption", json.dumps(self.store.summary(now_ms=NOW)))
        self.assertNotIn("quote_consumption", json.dumps(self.store.unit_summaries(now_ms=NOW)))
        conflict = copy.deepcopy(self.header)
        conflict["quote_consumption"]["markets"][0]["symbol_id"] = 124
        self.append(conflict, self.header)
        self.assertEqual(warning_keys(inputs()[0], self.store.alert_summary(NOW)), {SCOPE_KEY})
        self.assertEqual(self.store.db.execute("SELECT count(*) FROM quote_consumption").fetchone()[0], 1)
        self.append({"type": "stopped", "ts_ms": NOW + 100})
        self.store.prune_expired(1, now_ms=NOW + 2 * 86_400_000)
        self.assertEqual(self.store.db.execute("SELECT count(*) FROM quote_consumption").fetchone()[0], 0)

    def test_rejects_misbound_header(self):
        self.append({**self.header, "session_id": "other"})
        self.assertEqual(warning_keys(inputs()[0], self.store.alert_summary(NOW)), {SCOPE_KEY})

    def test_private_market_projection_and_full_alert_pass(self):
        cfg = self.root / "feed.toml"
        cfg.write_text("[symbols]\nTEST = 123\n[arcus]\nfeeder_enabled = true\n[arcus.feeder_symbols]\nTEST='TEST'\n")
        matrix = self.root / "bbo"
        with matrix.open("wb") as fp:
            fp.truncate(monitor.NUM_SYMBOLS * (8 + monitor.NUM_EXCHANGES * monitor.BBO.size))
            fp.seek(monitor.NUM_SYMBOLS * 8 + (123 * monitor.NUM_EXCHANGES + 7) * monitor.BBO.size)
            fp.write(monitor.BBO.pack(2, 1, 7, 123, NOW * 10**6, 1.0, 1.0, 2.0, 1.0))
        data = self.header["quote_consumption"]
        data["markets"] = [{**data["markets"][0], "source": source_digest(matrix, monitor.DEPTH)}]
        data["rest_legs"] = 38
        self.append(self.header)
        svc = (f"Id={PAIR_UNIT}.service\nActiveState=active\nInvocationID={RUN}\n\n"
               f"Id={LIVE}.service\nActiveState=inactive")
        with (
            mock.patch.object(monitor, "FEEDER_CONFIG", cfg),
            mock.patch.object(monitor, "MATRIX", str(matrix)),
            mock.patch.object(monitor, "disk_status", return_value={}),
            mock.patch.object(monitor, "flywheel_status", return_value={}),
            mock.patch.object(monitor.subprocess, "run", return_value=mock.Mock(stdout=svc)),
        ):
            self.assertNotIn("invocation", monitor.services()[PAIR_UNIT])
            self.assertNotIn("exchange_id", monitor.markets()[0])
            alerter = alerts.Alerter("")
            for offset in (-1, 0, 1):
                ts = NOW + alerts.QUOTE_STALE_MS + offset
                with mock.patch.object(monitor.time, "time_ns", return_value=ts * 10**6):
                    active = monitor.run_alert_pass(self.store, alerter, now_ms=ts)
                    self.assertEqual({a["key"] for a in active if a["key"].startswith("quote_")},
                                     {KEY} if offset > 0 else set())
            cfg.write_text("broken")
            ts = NOW + alerts.QUOTE_STALE_MS + 2
            active = monitor.run_alert_pass(self.store, alerter, now_ms=ts)
            self.assertTrue({KEY, SCOPE_KEY}.issubset(a["key"] for a in active))
            matrix.unlink()
            active = monitor.run_alert_pass(self.store, alerter, now_ms=ts)
            self.assertTrue({KEY, SCOPE_KEY}.issubset(a["key"] for a in active))
