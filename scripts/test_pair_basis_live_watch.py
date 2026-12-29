"""Synthetic, local-only guardrails for the stopped-runner observer."""

import datetime
import json
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_live_watch as watch

NOW = 1_800_000_000


def stamp(offset=0):
    return datetime.datetime.fromtimestamp(NOW + offset, datetime.timezone.utc).isoformat()


def cache() -> dict:
    return {
        "checked_at": stamp(-2), "release": {"id": "test"},
        "accounts": {venue: dict(state="ready", positions=[], as_of=stamp(-20)) for venue in watch.SOURCES},
        "live_units": [dict(unit=u, label="display") for u in watch.TRADING],
        "services": {
            **{unit: dict(Id=unit+".service", LoadState="loaded", ActiveState="inactive", SubState="dead",
                          MainPID="0", Result="success", NRestarts="0")
               for unit in watch.TRADING},
            **{unit: dict(Id=unit+".service", LoadState="loaded", ActiveState="active", SubState="running",
                          MainPID="42", NRestarts="0")
               for unit in ("aleph-tx-monitor", "aleph-tx-feeder")},
        },
        "alerts": [], "ingest_health": dict(corrupt_lines=0, truncated_files=0),
    }


def read(data: dict, previous: dict | None = None, heartbeat: dict | None = None, *,
         second: dict | Exception | None = None) -> dict:
    notification = dict(heartbeat=heartbeat or {"enabled": False}, webhook=False, alerts=data["alerts"])
    with (
        patch.object(watch, "_get", side_effect=[data, notification if second is None else second]),
        patch.object(watch.time, "time", return_value=NOW),
    ):
        return watch.snapshot("test", {} if previous is None else previous)


class WatchTests(unittest.TestCase):
    def test_clean_cache_cannot_certify_flatness(self):
        result = read(cache())
        self.assertEqual(result["state"], "observed")
        self.assertEqual((result["fresh"], result["oldest_s"]), (7, 20))
        self.assertFalse(result["orders_verified"] or result["live_authorized"])

    def test_single_stale_future_or_error_source_cannot_disappear(self):
        for offset in (-61, 5):
            data = cache()
            data["accounts"]["Arcus"]["as_of"] = stamp(offset)
            self.assertIn("account_stale", read(data)["reasons"])
        data = cache()
        data["accounts"]["Arcus"] = dict(state="error", error="HTTP 429")
        out = read(data)
        self.assertEqual(out["throttled"], ["Arcus"])
        self.assertEqual(out["fresh"], 6)
        del data["accounts"]["Lighter"]
        self.assertIn("coverage_change", read(data)["reasons"])

    def test_stopped_unit_gate_release_and_heartbeat(self):
        for unit in watch.TRADING:
            data = cache()
            data["services"][unit]["MainPID"] = "1"
            self.assertIn("trading_not_stopped", read(data)["reasons"])
        data = cache()
        data["release"]["id"] = "other"
        data["ingest_health"]["unreadable_files"] = 1
        out = read(data, heartbeat=dict(enabled=True, state="ok", interval_sec=30, last_ok_ms=(NOW-120)*1000))
        self.assertTrue({"heartbeat_fault", "release_change", "telemetry_unreadable"} <= set(out["reasons"]))

    def test_critical_held_and_source_identity_do_not_leak_details(self):
        data = cache()
        data["accounts"]["Lighter"]["positions"] = [dict(symbol="secret-market", size="91543")]
        data["alerts"] = [dict(severity="critical", key="naked_exposure_secret-market",
                               coverage="held", message="private-text")]
        out = read(data)
        self.assertEqual(out["exposed"], ["Lighter"])
        self.assertTrue({"critical", "exposure_alert", "outside_pair_positions", "incomplete_alert"}
                        <= set(out["reasons"]))
        self.assertNotIn("pair_positions", out["reasons"])
        for token in ("secret-market", "private-text", "91543"):
            self.assertNotIn(token, json.dumps(out))

    def test_change_across_a_gap_keeps_last_fresh_baseline(self):
        previous = {}
        data = cache()
        records = data["accounts"]["Entropy"]
        records["positions"] = [dict(symbol="X", size="1")]
        self.assertEqual(read(data, previous)["position_changes"], [])
        records["positions"][0]["size"] = "1.00"
        self.assertEqual(read(data, previous)["position_changes"], [])
        records["as_of"] = stamp(-75)
        records["positions"][0]["size"] = "-1.00"
        self.assertEqual(read(data, previous)["position_changes"], [])
        records["as_of"] = stamp(-1)
        self.assertEqual(read(data, previous)["position_changes"], ["Entropy"])
        records["as_of"] = stamp()
        records["positions"] = []
        self.assertIn("position_change", read(data, previous)["reasons"])
        self.assertEqual(read(data, previous)["state"], "observed")

    def test_alert_transition_uses_both_reads_and_distinct_identities(self):
        prev, data = {}, cache()
        first = dict(key="warning-private-A", severity="warning", since_ms=10)
        second = dict(key="warning-private-B", severity="warning", since_ms=10)
        data["alerts"] = [first]
        self.assertNotIn("alert_transition", read(data, prev)["reasons"])
        data["alerts"] = [second]
        self.assertIn("alert_transition", read(data, prev)["reasons"])
        transition = dict(alerts=[first], heartbeat=dict(enabled=False), webhook=False)
        out = read(data, prev, second=transition)
        self.assertIn("alert_transition", out["reasons"])
        self.assertEqual(out["alert_count"], 2)
        data["alerts"] = [first]
        self.assertNotIn("alert_transition", read(data, prev)["reasons"])
        changed = dict(first, since_ms=20)
        data["alerts"] = [changed]
        self.assertIn("alert_transition", read(data, prev)["reasons"])
        data["alerts"] = [changed, second]
        transition["alerts"] = [second, changed]
        self.assertNotIn("alert_transition", read(data, second=transition)["reasons"])
        self.assertNotIn("private", json.dumps(out))

    def test_new_or_clearing_critical_is_never_hidden_by_other_read(self):
        critical = dict(severity="critical", key="naked_exposure_private", coverage="held")
        warning = dict(critical, severity="warning", coverage="partial")
        for before, after in (([], [critical]), ([critical], []), ([critical], [warning]), ([warning], [critical])):
            data = cache()
            data["alerts"] = before
            out = read(data, second=dict(alerts=after, heartbeat=dict(enabled=False), webhook=False))
            self.assertEqual((out["critical"], out["alert_count"]), (1, 1))
            self.assertTrue({"critical", "incomplete_alert", "exposure_alert", "alert_transition"}
                            <= set(out["reasons"]))
            self.assertNotIn("private", json.dumps(out))

    def test_failed_second_read_preserves_status_findings(self):
        for second in (TimeoutError("private"), {}, {"alerts": None}, {"alerts": [], "heartbeat": None}):
            data = cache()
            data["services"][watch.TRADING[0]]["MainPID"] = "1"
            data["alerts"] = [dict(key="private", severity="critical")]
            out = read(data, second=second)
            self.assertEqual(out["state"], "attention")
            self.assertTrue({"trading_not_stopped", "critical", "alerts_unavailable"} <= set(out["reasons"]))
            self.assertNotIn("private", json.dumps(out))

    def test_status_failure_still_checks_alert_endpoint(self):
        prev = {}
        good = read(cache(), prev)
        before = prev.copy()
        second = dict(alerts=[dict(key="naked_exposure_private", severity="critical")],
                      heartbeat=dict(enabled=False), webhook=False)
        for failure in (TimeoutError("private"), None, [], {}):
            with patch.object(watch, "_get", side_effect=[failure, second]) as fetch:
                out = watch.snapshot("test", prev)
            self.assertEqual([c.args[0] for c in fetch.call_args_list], ["/api/status", "/api/alerts"])
            self.assertEqual(set(out), set(good))
            self.assertEqual((out["state"], out["fresh"], out["critical"]), ("attention", 0, 1))
            self.assertTrue({"monitor_unavailable", "critical", "exposure_alert"} <= set(out["reasons"]))
            self.assertNotIn("trading_not_stopped", out["reasons"])
            self.assertNotIn("private", json.dumps(out))
            self.assertEqual(prev, before)

    def test_malformed_rows_preserve_other_observed_risks_without_updating_baselines(self):
        prev = {}
        good = read(cache(), prev)
        before = prev.copy()
        data = cache()
        data["services"][watch.TRADING[0]]["MainPID"] = "900081"
        data["alerts"] = [None, dict(key="broken", severity="warning", since_ms=[]),
                          dict(key="naked_exposure_private", severity="critical")]
        data["accounts"]["Lighter"] = dict(state="error", error="HTTP 429")
        data["accounts"]["Hyperliquid"].update(positions=[dict(symbol="private", size="1")], as_of=stamp(-5))
        data["accounts"]["BULK"]["positions"] = [dict(symbol="private", size="bad")]
        out = read(data, prev)
        self.assertEqual(set(out), set(good))
        self.assertEqual((out["state"], out["fresh"], out["critical"]), ("attention", 0, 1))
        self.assertTrue({"monitor_unavailable", "alerts_unavailable", "critical", "trading_not_stopped",
                         "http_429", "pair_positions"} <= set(out["reasons"]))
        self.assertEqual(prev, before)
        for token in ("private", "900081"):
            self.assertNotIn(token, json.dumps(out))

    def test_bad_alert_list_cannot_hide_valid_alerts_or_commit_partial_sample(self):
        for broken in (None, [None], [{}], [dict(key="bad", severity="other")]):
            prev, data = {}, cache()
            read(data, prev)
            before = prev.copy()
            data["services"][watch.TRADING[0]]["NRestarts"] = "7"
            data["alerts"] = broken
            out = read(data, prev, second=dict(alerts=[dict(key="private", severity="critical"), None],
                                               heartbeat=dict(enabled=False), webhook=False))
            self.assertTrue({"critical", "alerts_unavailable", "service_change"} <= set(out["reasons"]))
            self.assertEqual(prev, before)
            self.assertNotIn("private", json.dumps(out))

    def test_live_roster_and_service_identity_are_checked_without_leaking_names(self):
        extra = "private-unit"
        data = cache()
        data["live_units"].reverse()
        self.assertEqual(read(data)["state"], "observed")
        for roster in (None, [], data["live_units"][:-1], data["live_units"] + [data["live_units"][0]],
                       [None], [dict(unit=[])], [dict(unit=extra)]):
            out = read(dict(data, live_units=roster))
            self.assertIn("service_coverage_change", out["reasons"])
            self.assertNotIn(extra, json.dumps(out))
        data["services"][extra] = dict(ActiveState="active", MainPID="903453")
        self.assertIn("service_coverage_change", read(data)["reasons"])
        data["live_units"].append(dict(unit=extra))
        out = read(data)
        self.assertTrue({"service_coverage_change", "trading_not_stopped"} <= set(out["reasons"]))
        for token in (extra, "903453"):
            self.assertNotIn(token, json.dumps(out))
        for field, value in (("Id", "other.service"), ("LoadState", "error"), ("LoadState", "not-found")):
            data = cache()
            data["services"][watch.TRADING[0]][field] = value
            self.assertIn("service_coverage_change", read(data)["reasons"])

    def test_absent_optional_unit_is_quiet_only_while_inactive(self):
        prev, data = {}, cache()
        unit = data["services"]["aleph-tx-xyz-lighter"]
        unit["LoadState"] = "not-found"
        self.assertEqual(read(data, prev)["state"], "observed")
        unit["LoadState"] = "loaded"
        self.assertIn("service_change", read(data, prev)["reasons"])
        unit.update(LoadState="not-found", ActiveState="active")
        self.assertIn("trading_not_stopped", read(data, prev)["reasons"])

    def test_transient_unreadable_and_counter_reset_are_visible(self):
        prev, data = {}, cache()
        read(data, prev)
        health = data["ingest_health"]
        health.update(unreadable_files=0, unreadable_errors=1)
        self.assertIn("telemetry_unreadable", read(data, prev)["reasons"])
        self.assertEqual(read(data, prev)["state"], "observed")
        del health["unreadable_errors"]
        self.assertIn("telemetry_reset", read(data, prev)["reasons"])
        health["unreadable_errors"] = False
        self.assertIn("telemetry_unreadable", read(data, prev)["reasons"])

    def test_old_or_conflicting_snapshot_cannot_replace_baseline(self):
        for offset, reason in ((-34, "account_clock_regression"), (-20, "account_snapshot_conflict")):
            prev, data = {}, cache()
            item = data["accounts"]["Arcus"]
            item["positions"] = [dict(symbol="private", size="1")]
            read(data, prev)
            item.update(positions=[], as_of=stamp(offset))
            for _ in range(2):
                out = read(data, prev)
                self.assertIn(reason, out["reasons"])
                self.assertEqual((out["fresh"], out["position_changes"]), (6, []))
            item.update(positions=[dict(symbol="private", size="1")], as_of=stamp(-20))
            self.assertIn(reason, read(data, prev)["reasons"])
            item["positions"] = []
            item["as_of"] = stamp(-1)
            out = read(data, prev)
            self.assertEqual(out["position_changes"], ["Arcus"])
            self.assertNotIn("private", json.dumps(out))

    def test_error_timestamp_prevents_recovery_by_a_cached_older_success(self):
        prev, data = {}, cache()
        read(data, prev)
        data["accounts"]["Entropy"] = dict(state="error", error="HTTP 429", as_of=stamp(-5))
        self.assertIn("http_429", read(data, prev)["reasons"])
        data["accounts"]["Entropy"] = dict(state="ready", as_of=stamp(-10), positions=[])
        self.assertIn("account_clock_regression", read(data, prev)["reasons"])
        data["accounts"]["Entropy"]["as_of"] = stamp(-1)
        self.assertEqual(read(data, prev)["state"], "observed")

    def test_stale_release_or_malformed_last_source_cannot_overwrite_an_earlier_source(self):
        for failure in ("release", "clock", "malformed"):
            prev, data = {}, cache()
            read(data, prev)
            data["accounts"]["Hyperliquid"].update(positions=[dict(symbol="private", size="2")], as_of=stamp(-5))
            if failure == "release":
                data["release"]["id"] = "other"
            elif failure == "clock":
                data["checked_at"] = stamp(-30)
            else:
                data["accounts"]["BULK"]["positions"] = [dict(symbol="private", size="bad")]
            self.assertNotEqual(read(data, prev)["state"], "observed")
            self.assertEqual(read(cache(), prev)["state"], "observed")

    def test_service_turnover_and_ingest_counter_deltas(self):
        prev, data = {}, cache()
        read(data, prev)
        data["services"]["aleph-tx-live"]["NRestarts"] = "1"
        data["ingest_health"].update(corrupt_lines=1, truncated_files=2)
        out = read(data, prev)
        self.assertTrue({"service_change", "telemetry_corrupt", "telemetry_truncated"} <= set(out["reasons"]))
        self.assertEqual(read(data, prev)["state"], "observed")
        data["services"]["aleph-tx-monitor"]["MainPID"] = "1234567"
        data["ingest_health"]["corrupt_lines"] = 0
        out = read(data, prev)
        self.assertTrue({"service_change", "telemetry_reset"} <= set(out["reasons"]))
        self.assertNotIn("1234567", json.dumps(out))

    def test_masked_service_does_not_hide_position_changes_or_clear_hold(self):
        data, prev = cache(), {}
        data["services"][watch.TRADING[2]]["LoadState"] = "masked"
        acc = data["accounts"]["Lighter"]
        acc["positions"] = [dict(symbol="SYNTHETIC", size="1")]
        first = read(data, prev)
        acc["positions"][0]["size"] = "2"
        acc["as_of"] = stamp(-1)
        second = read(data, prev)
        for item in (first, second):
            self.assertIn("service_coverage_change", item["reasons"])
            self.assertFalse(item["orders_verified"] or item["live_authorized"])
            self.assertEqual(item["state"], "attention")
        self.assertEqual(first["position_changes"], [])
        self.assertEqual(second["position_changes"], ["Lighter"])
        self.assertNotIn("SYNTHETIC", json.dumps(second))
        acc["as_of"] = stamp(-5)
        self.assertIn("account_clock_regression", read(data, prev)["reasons"])

    def test_bad_release_or_partial_account_set_cannot_seed_diagnostics(self):
        for fault in ("release", "account", "time", "second"):
            data, prev = cache(), {}
            data["services"][watch.TRADING[2]]["LoadState"] = "masked"
            if fault == "release":
                data["release"]["id"] = "other"
            if fault == "account":
                del data["accounts"]["Arcus"]
            if fault == "time":
                data["checked_at"] = stamp(-120)
            read(data, prev, second=TimeoutError() if fault == "second" else None)
            self.assertFalse(set(watch.SOURCES).intersection(prev))

    def test_observe_requires_all_sources_to_advance_after_connection(self):
        items = []
        times = [0, 15, 30, 45, 60]
        for t in times:
            if t == 15:
                items.extend([TimeoutError(), TimeoutError()])
                continue
            data = cache()
            data["checked_at"] = stamp(t)
            for source, row in data["accounts"].items():
                row["as_of"] = stamp((-20 if t == 0 else -5) if source == "Arcus" and t <= 30 else t - 5)
            items.extend([data, dict(alerts=[], heartbeat=dict(enabled=False), webhook=False)])
        clock = [0.0]
        with (
            patch.object(watch, "_get", side_effect=items),
            patch.object(watch.time, "time", side_effect=lambda: NOW + clock[0]),
            patch.object(watch.time, "monotonic", side_effect=lambda: clock[0]),
            patch.object(watch.time, "sleep", side_effect=lambda sec: clock.__setitem__(0, clock[0] + sec)),
            patch("builtins.print") as emit,
        ):
            watch.observe("test", 61)
        rows = [json.loads(call.args[0]) for call in emit.call_args_list]
        self.assertEqual([r["state"] for r in rows], ["attention", "unknown", "attention", "observed", "observed"])
        for index in (0, 2):
            self.assertIn("baseline_pending", rows[index]["reasons"])

    def test_upstream_errors_and_bad_quantities_never_mark_clean(self):
        for value in ("0", "bad", "NaN"):
            data = cache()
            data["accounts"]["Arcus"]["positions"] = [dict(symbol="X", size=value)]
            self.assertEqual(read(data)["state"], "unknown")
        with patch.object(watch, "_get", side_effect=TimeoutError("private-text")):
            result = watch.snapshot("test", {})
            self.assertEqual(result["state"], "unknown")
            self.assertNotIn("private-text", json.dumps(result))

    def test_control_and_arbitrary_url_rejected_before_http(self):
        with patch.object(watch, "HTTPConnection") as client:
            for target in ("/api/control/stop", "https://example.com", "/api/orders"):
                with self.assertRaises(ValueError):
                    watch._get(target)
            client.assert_not_called()

