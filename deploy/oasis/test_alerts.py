"""Unit tests for alert rules; run with `make test-python`."""

import io
import json
import subprocess
import tempfile
import threading
import time
import unittest
from collections import namedtuple
from contextlib import redirect_stdout
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from unittest import mock

if __package__:
    from . import alerts as alerts_mod
    from . import monitor
    from .alerts import (
        CRITICAL,
        WARNING,
        Alerter,
        DeadManHeartbeat,
        evaluate,
        notify_unit_failure,
        parse_heartbeat_interval,
        redact_url_origin,
    )
    from .alerts import main as alerts_main
    from .telemetry_store import TelemetryStore
else:
    import alerts as alerts_mod
    import monitor
    from alerts import (
        CRITICAL,
        WARNING,
        Alerter,
        DeadManHeartbeat,
        evaluate,
        notify_unit_failure,
        parse_heartbeat_interval,
        redact_url_origin,
    )
    from alerts import main as alerts_main
    from telemetry_store import TelemetryStore

DAY_MS = 86_400_000
DAY_START = 20_000 * DAY_MS
NOW = DAY_START + 10_000_000


def as_of(offset_ms=0):
    return datetime.fromtimestamp((NOW + offset_ms) / 1000, timezone.utc).isoformat()


def status(live="active", feeder="active", markets=None, result="success"):
    return {"services": {"aleph-tx-feeder": {"ActiveState": feeder},
                         "aleph-tx-live": {"ActiveState": live, "Result": result}},
            "markets": markets if markets is not None else
            [{"venue": "Lighter", "symbol": "ETH", "state": "live"}]}


def summary(start=1000.0, equity: float | None = 1000.0, last=NOW, **session):
    return {"session": {"last_ms": last, "stopped_ms": None, "stream_lost": 0, **session},
            "snapshot": {"session_start_equity": start, "equity": equity, "dropped": 0,
                         "daily_loss_day_start_ms": DAY_START,
                         "daily_loss_start_equity": start, "daily_loss_limit_pct": 0.05,
                         "exchange_position": session.pop("lighter_pos", 0.0)}}


def keys(alerts):
    return [a["key"] for a in alerts]


class EvaluateTest(unittest.TestCase):
    def test_healthy_state_has_no_alerts(self):
        self.assertEqual(evaluate(status(), summary(), NOW), [])

    def test_service_failures_are_critical(self):
        alerts = evaluate(status(live="failed", feeder="inactive", result="exit-code"),
                          summary(), NOW)
        self.assertEqual(keys(alerts), ["feeder_down", "live_failed"])
        self.assertTrue(all(a["severity"] == CRITICAL for a in alerts))

    def test_stale_quotes_and_telemetry_only_matter_while_live(self):
        markets = [{"venue": "Hyperliquid", "symbol": "ETH", "state": "stale"}]
        stale = summary(last=NOW - 120_000)
        self.assertEqual(keys(evaluate(status(markets=markets), stale, NOW)),
                         ["quote_Hyperliquid_ETH", "telemetry_stale"])
        self.assertEqual(evaluate(status(live="inactive", markets=markets), stale, NOW), [])

    def test_markets_at_the_same_venue_resolve_independently(self):
        markets = [{"venue": "Hyperliquid", "symbol": "BTC", "state": "waiting"},
                   {"venue": "Hyperliquid", "symbol": "ETH", "state": "stale"}]
        alerter = Alerter()
        self.assertEqual(keys(alerter.update(evaluate(status(markets=markets), summary(), NOW))),
                         ["quote_Hyperliquid_BTC", "quote_Hyperliquid_ETH"])
        markets[0]["state"] = "live"
        self.assertEqual(keys(alerter.update(evaluate(status(markets=markets), summary(), NOW))),
                         ["quote_Hyperliquid_ETH"])

    def test_drawdown_warns_then_goes_critical_near_the_breaker(self):
        warn = evaluate(status(), summary(equity=970.0), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in warn], [("drawdown", WARNING)])
        crit = evaluate(status(), summary(equity=955.0), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in crit], [("drawdown", CRITICAL)])
        self.assertEqual(evaluate(status(), summary(equity=990.0), NOW), [])

    def test_zero_or_negative_equity_alerts_critical_while_missing_does_not(self):
        for eq in (0.0, -25.0):
            alerts = evaluate(status(), summary(equity=eq), NOW)
            self.assertEqual([(a["key"], a["severity"]) for a in alerts], [("drawdown", CRITICAL)])
        missing = summary()
        missing["snapshot"]["equity"] = None
        self.assertEqual(evaluate(status(), missing, NOW), [])

    def test_legacy_snapshot_cannot_supply_the_daily_baseline(self):
        legacy = summary(equity=930.0)
        for key in ("daily_loss_day_start_ms", "daily_loss_start_equity", "daily_loss_limit_pct"):
            legacy["snapshot"].pop(key)
        self.assertEqual(evaluate(status(), legacy, NOW), [])

    def test_hedge_imbalance_and_stream_counters(self):
        balanced = summary(hedge_account="0xabc", hedge_position=-0.1, lighter_pos=0.1)
        self.assertEqual(evaluate(status(), balanced, NOW), [])
        naked = summary(hedge_account="0xabc", hedge_position=0.0, lighter_pos=0.1, stream_lost=2)
        self.assertEqual(keys(evaluate(status(), naked, NOW)), ["hedge_imbalance", "stream_lost"])
        hedge_only = summary(hedge_account="0xabc", hedge_position=-0.1)
        self.assertEqual(keys(evaluate(status(), hedge_only, NOW)), ["hedge_imbalance"])

    def test_private_counters_belong_to_the_running_production_session(self):
        entry = summary(session_id="inventory", stream_lost=1, exchange="lighter")
        entry["snapshot"]["dropped"] = 2
        unit = "aleph-tx-live"
        data = {"unit_sessions": {unit: entry}}
        self.assertEqual(keys(evaluate(status(), data, NOW)), ["stream_lost", "telemetry_dropped"])
        self.assertEqual(evaluate(status(live="inactive"), data, NOW), [])
        self.assertEqual(evaluate(status(live="inactive"), entry, NOW), [])
        arcus_only = status(live="inactive")
        arcus_only["services"]["aleph-tx-arcus-xyz"] = {"ActiveState": "active"}
        self.assertEqual(evaluate(arcus_only, entry, NOW), [])
        for patch in ({"network": "Testnet"}, {"exchange": "lighter_robinhood_shadow"},
                      {"exchange": "lighter_shadow"}, {"stopped_ms": NOW}):
            with self.subTest(patch=patch):
                inactive = {**entry, "session": {**entry["session"], **patch}}
                self.assertEqual(evaluate(status(), inactive, NOW), [])
                self.assertEqual(keys(evaluate(status(), {"unit_sessions": {unit: inactive}}, NOW)),
                                 [f"telemetry_session_missing_{unit}"])
        for missing in ({}, {unit: None}, {unit: {"telemetry_status": "ok", "session": None}},
                        {unit: {"telemetry_status": "awaiting_session"}}):
            self.assertEqual(keys(evaluate(status(), {"unit_sessions": missing}, NOW)),
                             [f"telemetry_session_missing_{unit}"])

    def test_private_order_updates_do_not_extend_first_snapshot_deadline(self):
        entry = summary(session_id="inventory", started_ms=NOW - alerts_mod.SNAPSHOT_STALE_MS)
        entry["snapshot"].clear()
        self.assertEqual(evaluate(status(), entry, NOW), [])
        entry["session"]["last_ms"] = NOW + 1
        self.assertEqual(keys(evaluate(status(), entry, NOW + 1)), ["telemetry_stale"])
        entry["snapshot"] = {"ts_ms": NOW + 1}
        self.assertEqual(evaluate(status(), entry, NOW + 1), [])

    def test_legacy_hedge_fills_or_position_identify_inventory_hedges(self):
        for hedge in ({"hedge_fills": 1, "hedge_position": 0}, {"hedge_position": -2}):
            with self.subTest(hedge=hedge):
                entry = summary(exchange="lighter", lighter_pos=1, **hedge)
                entry["snapshot"]["confirmed_position"] = 0
                self.assertEqual(keys(evaluate(status(), entry, NOW)), ["hedge_imbalance"])
        single = summary(exchange="lighter", lighter_pos=1, hedge_fills=0, hedge_position=0)
        self.assertEqual(evaluate(status(), single, NOW), [])

    def test_single_arcus_uses_same_snapshot_net_with_existing_threshold(self):
        unit = "aleph-tx-arcus-xyz"
        st = {"services": {unit: {"ActiveState": "active"}}}
        entry = summary(session_id="single", exchange="arcus_xyz_basis", lighter_pos=2, hedge_position=0)
        data = {"unit_sessions": {unit: entry}}
        alerter = Alerter()
        # Without a net field the old two-leg calculation remains available.
        warning = ["arcus_hedge_imbalance"]
        self.assertEqual(keys(alerter.update(evaluate(st, data, NOW))), warning)
        for invalid in (None, False, "0", float("nan")):
            entry["snapshot"]["confirmed_position"] = invalid
            self.assertEqual(keys(alerter.update(evaluate(st, data, NOW))), warning)
        for net in (0, 1, -1):
            entry["snapshot"]["confirmed_position"] = net
            self.assertEqual(alerter.update(evaluate(st, data, NOW)), [])
        entry["session"]["hedge_position"] = -2
        entry["snapshot"]["confirmed_position"] = -1.01
        self.assertEqual(keys(alerter.update(evaluate(st, data, NOW))), warning)

    def test_portfolio_hedge_imbalance_uses_confirmed_residual_not_cross_ticker_sum(self):
        # Multi-symbol portfolio holding hedged NBIS (+0.46/-0.46) + RKLB (-0.35/+0.35)
        # has heterogeneous raw hedge sum -0.11, but confirmed cross-venue residual is 0.0.
        st = {**status(live="inactive"), "services": {
            **status(live="inactive")["services"],
            "aleph-tx-arcus-xyz": {"ActiveState": "active", "Result": "success"},
        }}
        hedged_portfolio = {
            "unit_sessions": {
                "aleph-tx-arcus-xyz": {
                    "telemetry_status": "ok",
                    "session": {
                        "exchange": "arcus_xyz_portfolio",
                        "last_ms": NOW - 5_000,
                        "hedge_account": "0xabc",
                        "hedge_position": -0.11,
                    },
                    "snapshot": {
                        "exchange_position": 0.0,
                        "confirmed_position": 0.0,
                    },
                }
            }
        }
        self.assertEqual(evaluate(st, hedged_portfolio, NOW), [])
        unhedged_portfolio = {
            "unit_sessions": {
                "aleph-tx-arcus-xyz": {
                    "telemetry_status": "ok",
                    "session": {
                        "exchange": "arcus_xyz_portfolio",
                        "last_ms": NOW - 5_000,
                        "hedge_account": "0xabc",
                        "hedge_position": -0.11,
                    },
                    "snapshot": {
                        "exchange_position": 0.0,
                        "confirmed_position": 0.23,
                    },
                }
            }
        }
        self.assertEqual(keys(evaluate(st, unhedged_portfolio, NOW)), ["arcus_hedge_imbalance"])

    def test_pair_basis_portfolio_alerts_track_confirmed_residual_and_unit_failure(self):
        st_active = {**status(live="inactive"), "services": {
            **status(live="inactive")["services"],
            "aleph-tx-pair-basis": {"ActiveState": "active", "Result": "success"},
        }}
        hedged = {
            "unit_sessions": {
                "aleph-tx-pair-basis": {
                    "telemetry_status": "ok",
                    "session": {
                        "exchange": "pair_basis_portfolio",
                        "last_ms": NOW - 5_000,
                        "hedge_account": "multi_venue",
                    },
                    "snapshot": {"confirmed_position": 0.0, "defense_regime": "normal"},
                }
            }
        }
        # A legacy session has no invocation-bound SHM consumption manifest.
        self.assertEqual(keys(evaluate(st_active, hedged, NOW)), ["pair_basis_quote_scope"])
        unhedged = {
            "unit_sessions": {
                "aleph-tx-pair-basis": {
                    "telemetry_status": "ok",
                    "session": {
                        "exchange": "pair_basis_portfolio",
                        "last_ms": NOW - 5_000,
                        "hedge_account": "multi_venue",
                    },
                    "snapshot": {"confirmed_position": 0.15, "defense_regime": "halt"},
                }
            }
        }
        self.assertEqual(
            keys(evaluate(st_active, unhedged, NOW)),
            ["pair_basis_defense_regime", "pair_basis_hedge_imbalance", "pair_basis_quote_scope"],
        )
        st_failed = {**status(live="inactive"), "services": {
            **status(live="inactive")["services"],
            "aleph-tx-pair-basis": {"ActiveState": "failed", "Result": "exit-code"},
        }}
        self.assertEqual(keys(evaluate(st_failed, {}, NOW)), ["pair_basis_failed"])

    def test_volume_quota_and_defense_regime_alerts(self):
        warn_q = summary()
        warn_q["snapshot"]["volume_quota_remaining"] = 200
        self.assertEqual(
            [(a["key"], a["severity"]) for a in evaluate(status(), warn_q, NOW)],
            [("volume_quota_low", WARNING)],
        )
        crit_q = summary()
        crit_q["snapshot"]["volume_quota_remaining"] = 25
        crit_q["snapshot"]["defense_regime"] = "halt"
        self.assertEqual(
            [(a["key"], a["severity"]) for a in evaluate(status(), crit_q, NOW)],
            [("defense_regime", CRITICAL), ("volume_quota_low", CRITICAL)],
        )
        ro = summary()
        ro["snapshot"]["defense_regime"] = "reduce_only"
        self.assertEqual(
            [(a["key"], a["severity"]) for a in evaluate(status(), ro, NOW)],
            [("defense_regime", WARNING)],
        )
        # Missing/unknown defense or stopped session produces no alert.
        stopped = summary(stopped_ms=NOW - 1)
        stopped["snapshot"]["volume_quota_remaining"] = 0
        stopped["snapshot"]["defense_regime"] = "halt"
        self.assertEqual(evaluate(status(), stopped, NOW), [])

    def test_disk_space_low_alerts(self):
        self.assertEqual(evaluate({**status(), "disk": {"free_gib": 25.0}}, summary(), NOW), [])
        self.assertEqual(evaluate({**status(), "disk": {"free_gib": float("nan")}}, summary(), NOW), [])
        warn = evaluate({**status(live="inactive"), "disk": {"free_gib": 24.9}}, summary(), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in warn], [("disk_space_low", WARNING)])
        crit = evaluate({**status(live="inactive"), "disk": {"free_gib": 2.1}}, summary(), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in crit], [("disk_space_low", CRITICAL)])

    def test_flywheel_upload_failed_and_backoff_alerts(self):
        self.assertEqual(
            evaluate({**status(), "flywheel": {"upload_failure_count": 0, "backoff_active": False}}, summary(), NOW),
            [],
        )
        failed = evaluate(
            {**status(live="inactive"), "flywheel": {"upload_failure_count": 1, "backoff_active": False}},
            summary(),
            NOW,
        )
        self.assertEqual([(a["key"], a["severity"]) for a in failed], [("flywheel_upload_failed", WARNING)])
        self.assertIn("上传失败 1 项", failed[0]["message"])

        backed = evaluate(
            {
                **status(live="inactive"),
                "flywheel": {
                    "upload_failure_count": 1,
                    "drive_rate_limit_count": 1,
                    "backoff_active": True,
                    "retry_not_before_utc": "2026-12-06T03:00:00Z",
                },
            },
            summary(),
            NOW,
        )
        self.assertEqual([(a["key"], a["severity"]) for a in backed], [("flywheel_upload_failed", WARNING)])
        self.assertIn("Drive 限流 1 次", backed[0]["message"])
        self.assertIn("2026-12-06T03:00:00Z", backed[0]["message"])

    def test_arcus_xyz_service_alerts_and_telemetry_gating(self):
        base_inactive = {
            "services": {
                "aleph-tx-feeder": {"ActiveState": "active"},
                "aleph-tx-live": {"ActiveState": "inactive"},
                "aleph-tx-arcus-xyz": {"ActiveState": "inactive", "Result": "success"},
            },
            "markets": [{"venue": "Lighter", "symbol": "ETH", "state": "stale"}],
        }
        stale = summary(last=NOW - 120_000)
        self.assertEqual(evaluate(base_inactive, stale, NOW), [])

        failed = {
            **base_inactive,
            "services": {
                **base_inactive["services"],
                "aleph-tx-arcus-xyz": {"ActiveState": "failed", "Result": "exit-code"},
            },
        }
        self.assertEqual(
            [(a["key"], a["severity"]) for a in evaluate(failed, stale, NOW)],
            [("arcus_live_failed", CRITICAL)],
        )

        # Active Arcus-XYZ gates telemetry/drawdown/defense alerts without raising SHM Lighter quote alerts.
        active = {
            **base_inactive,
            "services": {
                **base_inactive["services"],
                "aleph-tx-arcus-xyz": {"ActiveState": "active", "Result": "success"},
            },
        }
        self.assertEqual(keys(evaluate(active, stale, NOW)), ["telemetry_stale"])

    def test_unit_sessions_isolate_stopped_strategy_from_active_strategy_alerts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Active Lighter session started earlier. Its risk becomes stale on the second pass.
            (root / "live_sess.jsonl").write_text("\n".join(json.dumps(r) for r in (
                {
                    "type": "session",
                    "ts_ms": NOW - 300_000,
                    "exchange": "lighter",
                    "symbol": "ETH",
                    "account": 1,
                    "hedge_account": "0xhl",
                },
                {
                    "type": "snapshot",
                    "ts_ms": NOW - 120_000,
                    "equity": 950.0,
                    "session_start_equity": 1000.0,
                    "daily_loss_day_start_ms": DAY_START,
                    "daily_loss_start_equity": 1000.0,
                    "daily_loss_limit_pct": 0.05,
                    "exchange_position": 0.5,
                    "defense_regime": "halt",
                    "mid": 2000.0,
                },
            )) + "\n")
            # Newer Arcus session started later and stopped cleanly (`stopped_ms` set).
            (root / "arcus_sess.jsonl").write_text("\n".join(json.dumps(r) for r in (
                {
                    "type": "session",
                    "ts_ms": NOW - 60_000,
                    "exchange": "arcus_xyz_basis",
                    "symbol": "ANT-USD",
                    "account": 0,
                    "hedge_account": "0xxyz",
                },
                {
                    "type": "snapshot",
                    "ts_ms": NOW - 50_000,
                    "equity": 500.0,
                    "session_start_equity": 500.0,
                    "daily_loss_day_start_ms": DAY_START,
                    "daily_loss_start_equity": 500.0,
                    "daily_loss_limit_pct": 0.05,
                    "defense_regime": "normal",
                    "mid": 88.5,
                },
                {"type": "stopped", "ts_ms": NOW - 40_000},
            )) + "\n")

            store = TelemetryStore(":memory:", root)
            try:
                store.ingest()
                st = {
                    "services": {
                        "aleph-tx-feeder": {"ActiveState": "active"},
                        "aleph-tx-live": {"ActiveState": "active"},
                        "aleph-tx-arcus-xyz": {"ActiveState": "inactive", "Result": "success"},
                    },
                    "markets": [{"venue": "Lighter", "symbol": "ETH", "state": "live"}],
                }
                alerter = Alerter()
                earlier = NOW - 120_000
                active = alerter.update(evaluate(st, store.alert_summary(now_ms=earlier), earlier))
                self.assertEqual(keys(active), ["defense_regime", "drawdown", "hedge_imbalance"])
                stale = evaluate(st, store.alert_summary(now_ms=NOW), NOW)
                self.assertEqual(keys(stale), ["telemetry_stale"])
                self.assertEqual(keys(alerter.update(stale)), [*keys(active), "telemetry_stale"])
            finally:
                store.db.close()


class AlerterTest(unittest.TestCase):
    def test_inventory_fill_gap_requires_a_fresh_positive_count_and_proven_recovery(self):
        unit = "aleph-tx-live"
        entry = summary(session_id="inventory", exchange="lighter", fills=1, inventory_fill_gap=2)
        entry["snapshot"].update(ts_ms=NOW, fill_count=3)
        data = {"unit_sessions": {unit: entry}}
        alerter = Alerter()
        raised = alerter.update(evaluate(status(), data, NOW))
        self.assertEqual([(a["key"], a["severity"]) for a in raised], [("inventory_fill_gap", WARNING)])
        self.assertIn("2 笔", raised[0]["message"])
        self.assertEqual(keys(evaluate(status(), data, NOW + alerts_mod.SNAPSHOT_STALE_MS + 1)),
                         ["telemetry_stale"])
        for invalid in (True, -1, "2", 0.5, float("nan")):
            entry["session"]["inventory_fill_gap"] = invalid
            self.assertEqual(alerter.update(evaluate(status(), data, NOW)), raised)
        del entry["session"]["inventory_fill_gap"]
        entry["snapshot"]["fill_count"] = None
        self.assertEqual(alerter.update(evaluate(status(), data, NOW)), raised)
        entry["snapshot"]["fill_count"] = 1
        self.assertEqual(alerter.update(evaluate(status(), data, NOW)), [])

    def test_arcus_legacy_slot_can_raise_but_cannot_clear_portfolio_risk(self):
        unit = "aleph-tx-arcus-xyz"
        st = {"services": {unit: {"ActiveState": "active"}}}
        entry = summary(session_id="portfolio", exchange="arcus_xyz_portfolio")
        alerter = Alerter()

        def observe(residual):
            entry["snapshot"]["confirmed_position"] = residual
            return alerter.update(evaluate(st, {"unit_sessions": {unit: entry}}, NOW))

        self.assertEqual(observe(0), [])
        raised = observe(-0.02)
        self.assertEqual(keys(raised), ["arcus_hedge_imbalance"])
        self.assertIn("单槽", raised[0]["message"])
        self.assertEqual(observe(0), raised)
        entry["session"]["snapshot_scope"] = "portfolio"
        self.assertEqual(observe(-0.01), raised)
        self.assertEqual(observe(0), [])
        self.assertEqual(keys(observe(0.05)), ["arcus_hedge_imbalance"])
        self.assertEqual(observe(0), [])

    def test_stale_or_future_snapshot_cannot_trigger_or_clear_risk(self):
        alerter = Alerter()
        entry = summary(session_id="inventory", equity=910, hedge_account="synthetic",
                        hedge_position=0, lighter_pos=1)
        snap = entry["snapshot"]
        snap.update(ts_ms=NOW, defense_regime="halt", volume_quota_remaining=0)
        raised = alerter.update(evaluate(status(), entry, NOW))
        self.assertEqual(keys(raised), ["defense_regime", "drawdown", "volume_quota_low", "hedge_imbalance"])
        snap.update(equity=1000, defense_regime="normal", volume_quota_remaining=400, exchange_position=0)
        for field, data in (("last_ms", entry["session"]), ("ts_ms", snap)):
            for bad_time in (None, False, "invalid", NOW + 1, NOW - alerts_mod.SNAPSHOT_STALE_MS - 1):
                with self.subTest(field=field, value=bad_time):
                    data[field] = bad_time
                    result = evaluate(status(), entry, NOW)
                    self.assertEqual(keys(result), ["telemetry_stale"])
                    active = alerter.update(result)
                    self.assertEqual([a for a in active if a["key"] != "telemetry_stale"], raised)
                    data[field] = NOW
        snap["ts_ms"] = NOW - alerts_mod.SNAPSHOT_STALE_MS
        self.assertEqual(alerter.update(evaluate(status(), entry, NOW)), [])

    def test_invalid_readings_hold_session_guards_until_valid_recovery_or_restart(self):
        entry = summary(session_id="inventory", stream_lost=1)
        entry["snapshot"].update(dropped=2, volume_quota_remaining=10, defense_regime="reduce_only")
        alerter = Alerter()
        raised = alerter.update(evaluate(status(), entry, NOW))
        self.assertEqual(keys(raised), ["volume_quota_low", "defense_regime", "stream_lost", "telemetry_dropped"])
        for invalid in (None, False, float("inf"), "unknown"):
            entry["session"]["stream_lost"] = invalid
            entry["snapshot"].update(dropped=invalid, volume_quota_remaining=invalid, defense_regime=invalid)
            self.assertEqual(alerter.update(evaluate(status(), entry, NOW)), raised)
        entry["session"]["session_id"] = "next"
        self.assertEqual(alerter.update(evaluate(status(), entry, NOW)), [])

    def test_missing_portfolio_readings_hold_only_existing_alerts_until_recovery(self):
        st = status(live="inactive")
        unit = "aleph-tx-pair-basis"
        st["services"][unit] = {"ActiveState": "active"}
        sent = []
        alerter = Alerter("test-webhook", post=lambda url, body: sent.append(body))
        sid = "synthetic-private-session"

        def observe(equity, residual):
            entry = summary(session_id=sid, exchange="pair_basis_portfolio", hedge_account="multi_venue",
                            equity=equity)
            entry["snapshot"]["confirmed_position"] = residual
            active = alerter.update(evaluate(st, {"unit_sessions": {unit: entry}}, NOW))
            return [a for a in active if a["key"] != "pair_basis_quote_scope"]

        self.assertEqual(observe(None, None), [])
        raised = observe(910, 0.25)
        self.assertEqual(keys(raised), ["pair_basis_drawdown", "pair_basis_hedge_imbalance"])
        notifications = len(sent)
        self.assertEqual(observe(None, None), raised)
        self.assertEqual(observe(float("nan"), False), raised)
        self.assertEqual(len(sent), notifications)
        self.assertEqual(observe(1000, None), raised[1:])
        self.assertEqual(observe(None, 0), [])
        self.assertEqual(len(sent), notifications + 2)
        self.assertNotIn(sid, json.dumps([raised, sent]))

    def test_missing_readings_cannot_carry_alerts_to_another_session_or_day(self):
        def sample(sid="s1", **kwargs):
            return summary(session_id=sid, hedge_account="synthetic", **kwargs)

        for reason in ("inactive", "stopped", "replacement", "next_day"):
            with self.subTest(reason=reason):
                alerter = Alerter()
                first = sample(equity=910, lighter_pos=1, hedge_position=0)
                self.assertEqual(keys(alerter.update(evaluate(status(), first, NOW))),
                                 ["drawdown", "hedge_imbalance"])
                missing = sample(equity=None, lighter_pos=None, hedge_position=None)
                self.assertEqual(keys(alerter.update(evaluate(status(), missing, NOW))),
                                 ["drawdown", "hedge_imbalance"])
                st = status(live="inactive" if reason == "inactive" else "active")
                if reason == "stopped":
                    missing["session"]["stopped_ms"] = NOW
                if reason == "replacement":
                    missing["session"]["session_id"] = "s2"
                now = NOW + DAY_MS if reason == "next_day" else NOW
                missing["session"]["last_ms"] = now
                self.assertEqual(keys(alerter.update(evaluate(st, missing, now))),
                                 ["hedge_imbalance"] if reason == "next_day" else [])

    def test_only_fresh_paired_equity_can_resolve_an_existing_drawdown(self):
        times = iter([10, 20, 30, 40])
        alerter = Alerter(clock=lambda: next(times))
        for sid, since in (("first", 10_000), ("replacement", 20_000)):
            current = summary(session_id=sid, equity=900)
            active, = alerter.update(evaluate(status(), current, NOW))
            self.assertEqual(active["since_ms"], since)
        missing = summary(session_id="replacement", equity=None)
        missing["snapshot"].update(
            paired_equity=1000, paired_equity_ts_ms=NOW - alerts_mod.BASIS_EQUITY_FRESH_MS - 1,
            paired_daily_loss_day_start_ms=DAY_START, paired_daily_loss_start_equity=1000,
            paired_daily_loss_limit_pct=0.05,
        )
        self.assertEqual(keys(alerter.update(evaluate(status(), missing, NOW))), ["drawdown"])
        missing["snapshot"]["paired_equity_ts_ms"] = NOW
        self.assertEqual(alerter.update(evaluate(status(), missing, NOW)), [])

    def test_single_pair_uses_confirmed_residual_in_generic_summary(self):
        entry = summary(session_id="single", exchange="pair_basis", hedge_account="synthetic")
        alerter = Alerter()
        entry["snapshot"]["confirmed_position"] = 0.25
        self.assertEqual(keys(alerter.update(evaluate(status(), entry, NOW))), ["hedge_imbalance"])
        entry["snapshot"] = {}
        self.assertEqual(keys(alerter.update(evaluate(status(), entry, NOW))), ["hedge_imbalance"])
        entry["snapshot"] = {"confirmed_position": 0}
        self.assertEqual(alerter.update(evaluate(status(), entry, NOW)), [])

    def test_drawdown_escalation_refreshes_message_and_notifies_once(self):
        calls = []
        times = iter([10, 20, 30])
        alerter = Alerter("test-webhook", post=lambda url, body: calls.append(body),
                          clock=lambda: next(times))
        alerter.update(evaluate(status(), summary(equity=968.0), NOW))
        critical = alerter.update(evaluate(status(), summary(equity=953.0), NOW))
        self.assertEqual(critical[0]["severity"], CRITICAL)
        self.assertEqual(critical[0]["since_ms"], 10_000)
        self.assertIn("4.70%", critical[0]["message"])
        self.assertIn("[critical]", calls[-1]["text"])
        alerter.update(evaluate(status(), summary(equity=952.0), NOW))
        self.assertIn("4.80%", alerter.snapshot()[0]["message"])
        self.assertEqual(len(calls), 2)

    def test_notifies_only_on_transitions(self):
        sent = []
        alerter = Alerter("https://hooks.example/x", post=lambda url, body: sent.append(body),
                          clock=lambda: 1.0)
        down = [{"key": "feeder_down", "severity": CRITICAL, "message": "Feeder 服务状态 failed"}]
        self.assertEqual(len(alerter.update(down)), 1)
        alerter.update(down)
        self.assertEqual(len(sent), 1)
        self.assertIn("[critical]", sent[0]["text"])
        self.assertEqual(alerter.update([]), [])
        self.assertEqual(len(sent), 2)
        self.assertIn("[resolved]", sent[1]["text"])

    def test_retries_transient_raise_and_resolution_failures(self):
        post = mock.Mock(side_effect=[OSError("down"), None, OSError("down"), None])
        alerter = Alerter("https://hooks.example/x", post=post, clock=lambda: 1.0)
        warning = [{"key": "disk_space_low", "severity": WARNING, "message": "disk low"}]
        alerter.update(warning)
        self.assertEqual(keys(alerter.snapshot()), ["disk_space_low"])
        alerter.update(warning)
        alerter.update(warning)
        self.assertEqual(post.call_count, 2)
        self.assertTrue(all("[warning] disk low" in call.args[1]["text"] for call in post.call_args_list))

        self.assertEqual(alerter.update([]), [])
        alerter.update([])
        alerter.update([])
        self.assertEqual(post.call_count, 4)
        self.assertTrue(all("[resolved] disk low" in call.args[1]["text"] for call in post.call_args_list[2:]))

    def test_resolution_of_undelivered_raise_sends_no_phantom_transition(self):
        post = mock.Mock(side_effect=OSError("down"))
        alerter = Alerter("https://hooks.example/x", post=post, clock=lambda: 1.0)
        alerter.update([{"key": "k", "severity": WARNING, "message": "m"}])
        self.assertEqual(alerter.update([]), [])
        self.assertEqual(post.call_count, 1)

    def test_without_webhook_tracks_state_and_swallows_post_errors(self):
        quiet = Alerter("", post=lambda *_: self.fail("posted without webhook"))
        quiet.update([{"key": "k", "severity": WARNING, "message": "m"}])
        self.assertEqual(keys(quiet.snapshot()), ["k"])

        def boom(*_):
            raise OSError("down")
        noisy = Alerter("https://hooks.example/x", post=boom)
        noisy.update([{"key": "k", "severity": WARNING, "message": "m"}])
        self.assertEqual(keys(noisy.snapshot()), ["k"])

    def test_unavailable_probes_and_foreign_disk_mounts_hold_active_alerts(self):
        sent = []
        alerter = Alerter("https://hooks.example/x", post=lambda _u, body: sent.append(body["text"]), clock=lambda: 1.0)
        cap = "/var/lib/aleph-tx-captures"

        # Raise disk + flywheel alerts against confirmed primary targets.
        s1 = {
            **status(live="inactive"),
            "disk": {"state": "ok", "path": cap, "free_gib": 20.0},
            "flywheel": {"capture_dir": cap, "upload_failure_count": 1, "backoff_active": True,
                         "journal_state": "ok", "backoff_state": "ok"},
        }
        self.assertEqual(
            keys(alerter.update(evaluate(s1, summary(), NOW))),
            ["disk_space_low", "flywheel_upload_failed"],
        )
        self.assertEqual(len(sent), 1)

        # Transient unavailable probes + healthy fallback "/" mount must NOT resolve active alerts.
        s2 = {
            **status(live="inactive"),
            "disk": {"state": "unavailable", "path": cap, "error": "OSError"},
            "flywheel": {"capture_dir": cap, "upload_failure_count": 0, "backoff_active": False,
                         "journal_state": "unavailable", "backoff_state": "unavailable"},
        }
        self.assertEqual(
            keys(alerter.update(evaluate(s2, summary(), NOW))),
            ["disk_space_low", "flywheel_upload_failed"],
        )
        s3_foreign_mount = {
            **status(live="inactive"),
            "disk": {"state": "ok", "path": "/", "free_gib": 50.0},
            "flywheel": {"capture_dir": cap, "upload_failure_count": 0, "backoff_active": None,
                         "journal_state": "ok", "backoff_state": "unavailable"},
        }
        self.assertEqual(keys(alerter.update(evaluate(s3_foreign_mount, summary(), NOW))),
                         ["disk_space_low", "flywheel_upload_failed"])
        self.assertEqual(len(sent), 1)

        # Confirmed healthy reading on SAME target (plus deadline-expired backoff) resolves cleanly once.
        s4_recovered = {
            **status(live="inactive"),
            "disk": {"state": "ok", "path": cap, "free_gib": 42.0},
            "flywheel": {"capture_dir": cap, "upload_failure_count": 0, "backoff_active": False,
                         "journal_state": "ok", "backoff_state": "unavailable",
                         "backoff_expired_by_deadline": True},
        }
        self.assertEqual(alerter.update(evaluate(s4_recovered, summary(), NOW)), [])
        self.assertEqual(len(sent), 2)
        self.assertIn("[resolved]", sent[1])

    def test_probe_to_alerter_holds_all_three_transient_faults(self):
        monitor._reset_flywheel_state_cache()
        try:
            now_sec = 1_800_000_000.0
            failed = subprocess.CompletedProcess(["journalctl"], 0, stdout='{"upload_failure_count":1}\n', stderr="")
            deferred = subprocess.CompletedProcess(
                ["journalctl"], 0, stdout='{"upload_failure_count":0,"drive_deferred_count":2}\n', stderr=""
            )
            recovered = subprocess.CompletedProcess(
                ["journalctl"], 0, stdout='{"upload_failure_count":0,"drive_deferred_count":0}\n', stderr=""
            )
            checkpoint = json.dumps({"until": now_sec + 3_600.0, "consecutive": 2})

            with tempfile.TemporaryDirectory() as tmp:
                cap = Path(tmp) / "capture"
                fallback = Path(tmp) / "fallback"
                cap.mkdir()
                fallback.mkdir()

                def mk_alerter(notices):
                    return Alerter(
                        "https://hooks.example/x",
                        post=lambda _u, body: notices.append(body["text"]),
                        clock=lambda: 1.0,
                    )

                # 1. Journal timeout keeps flywheel_upload_failed active without flapping.
                notices_j = []
                al_j = mk_alerter(notices_j)
                with (
                    mock.patch.object(Path, "read_text", side_effect=FileNotFoundError()),
                    mock.patch.object(
                        monitor.subprocess, "run",
                        side_effect=[failed, subprocess.TimeoutExpired(["journalctl"], 2), failed, recovered],
                    ),
                ):
                    for idx in range(4):
                        obs = monitor.flywheel_status(cap, now=now_sec + idx)
                        base = status(live="inactive")
                        base["flywheel"] = obs
                        al_j.update(evaluate(base, summary(), NOW))
                # Only initial warning + final resolved after explicit recovery.
                self.assertEqual([n.splitlines()[1].split("]", 1)[0][1:] for n in notices_j], ["warning", "resolved"])

                # 2. Unreadable backoff checkpoint keeps confirmed deadline active, then expires at now >= until.
                monitor._reset_flywheel_state_cache()
                notices_b = []
                al_b = mk_alerter(notices_b)
                with (
                    mock.patch.object(
                        Path, "read_text",
                        side_effect=[checkpoint, PermissionError(), checkpoint, PermissionError()],
                    ),
                    mock.patch.object(monitor.subprocess, "run", return_value=deferred),
                ):
                    for t in (now_sec, now_sec + 10.0, now_sec + 20.0, now_sec + 4_000.0):
                        obs = monitor.flywheel_status(cap, now=t)
                        base = status(live="inactive")
                        base["flywheel"] = obs
                        al_b.update(evaluate(base, summary(), NOW))
                self.assertEqual([n.splitlines()[1].split("]", 1)[0][1:] for n in notices_b], ["warning", "resolved"])

                # 3. Capture disk OSError does not fall back to "/" and holds alert until capture recovers.
                disk_usage = namedtuple("DiskUsage", "total used free")
                gib = 1 << 30
                low = disk_usage(100 * gib, 80 * gib, 20 * gib)
                large = disk_usage(100 * gib, 50 * gib, 50 * gib)
                notices_d = []
                al_d = mk_alerter(notices_d)
                with mock.patch.object(monitor.shutil, "disk_usage", side_effect=[low, OSError("io"), low, large]):
                    for _ in range(4):
                        base = status(live="inactive")
                        base["disk"] = monitor.disk_status((cap, fallback))
                        al_d.update(evaluate(base, summary(), NOW))
                self.assertEqual([n.splitlines()[1].split("]", 1)[0][1:] for n in notices_d], ["warning", "resolved"])
        finally:
            monitor._reset_flywheel_state_cache()


class RestartedDrawdownTest(unittest.TestCase):
    def test_reopened_guard_keeps_the_daily_alert_across_sessions_and_monitor_restarts(self):
        # Rust generated these snapshots by reopening the actual guard state.
        fixture = Path(__file__).parent / "fixtures" / "restarted_daily_loss.jsonl"
        session, startup, later, _stopped = map(json.loads, fixture.read_text().splitlines())
        # Replay the synthetic guard snapshots under a production unit's network scope.
        session["network"] = "Mainnet"
        self.assertEqual(startup["daily_loss_day_start_ms"], DAY_START)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first_file = root / "first.jsonl"
            restarted_file = root / "restarted_daily_loss.jsonl"

            def write(path, *records):
                with path.open("a") as output:
                    for record in records:
                        output.write(json.dumps(record) + "\n")

            def alerts_at(now):
                store = TelemetryStore(root / "monitor.sqlite3", root)
                try:
                    store.ingest()
                    return evaluate(status(), store.summary(now_ms=now), now)
                finally:
                    store.db.close()

            write(first_file, {**session, "session_id": "first", "ts_ms": NOW - 2_000},
                  {**startup, "session_start_equity": 1000.0, "ts_ms": NOW - 1_000})
            self.assertEqual(alerts_at(NOW)[0]["severity"], WARNING)
            write(first_file, {"type": "stopped", "ts_ms": NOW})

            # At restart equity equals this session's starting equity, but
            # the account has already lost 3.2% of the persisted daily baseline.
            write(restarted_file, {**session, "ts_ms": NOW + 1_000},
                  {**startup, "ts_ms": NOW + 2_000})
            restarted_alert, = alerts_at(NOW + 2_000)
            self.assertEqual(restarted_alert["severity"], WARNING)
            self.assertIn("当日回撤 3.20%", restarted_alert["message"])

            write(restarted_file, {**later, "ts_ms": NOW + 3_000})
            critical, = alerts_at(NOW + 3_000)
            self.assertEqual(critical["severity"], CRITICAL)
            self.assertIn("当日回撤 4.30%", critical["message"])
            self.assertIn("4.7%", critical["message"])

            next_day = DAY_START + DAY_MS
            self.assertNotIn("drawdown", keys(alerts_at(next_day)))
            write(restarted_file, {**later, "daily_loss_day_start_ms": next_day,
                                   "daily_loss_start_equity": later["equity"], "ts_ms": next_day})
            self.assertEqual(alerts_at(next_day), [])


class NotifyUnitFailureCliTest(unittest.TestCase):
    def test_notify_unit_failure_posts_critical_payload_and_survives_errors(self):
        sent = []
        ok = notify_unit_failure(
            "aleph-tx-arcus-xyz.service",
            webhook="https://hooks.example/alert",
            post=lambda url, body: sent.append((url, body)),
        )
        self.assertTrue(ok)
        self.assertEqual(len(sent), 1)
        self.assertEqual(sent[0][0], "https://hooks.example/alert")
        self.assertIn("[critical]", sent[0][1]["text"])
        self.assertIn("aleph-tx-arcus-xyz.service", sent[0][1]["text"])

        self.assertFalse(notify_unit_failure("aleph-tx-arcus-xyz.service", webhook=""))

        def boom(*_):
            raise OSError("network down")

        self.assertFalse(
            notify_unit_failure(
                "aleph-tx-arcus-xyz.service",
                webhook="https://hooks.example/alert",
                post=boom,
            )
        )
        self.assertEqual(alerts_main(["--notify-unit-failure", "aleph-tx-arcus-xyz.service"]), 0)


class CrossVenueExposureAndNewUnitsTest(unittest.TestCase):
    def test_new_live_units_alert_only_when_failed(self):
        base = {
            "services": {
                "aleph-tx-feeder": {"ActiveState": "active"},
                "aleph-tx-live": {"ActiveState": "inactive"},
                "aleph-tx-arcus-xyz": {"ActiveState": "inactive"},
                "aleph-tx-arcus-core-mu": {"ActiveState": "inactive"},
                "aleph-tx-xyz-lighter": {"ActiveState": "not-found"},
            },
            "markets": [],
        }
        self.assertEqual(evaluate(base, summary(), NOW), [])

        failed = {
            **base,
            "services": {
                **base["services"],
                "aleph-tx-arcus-core-mu": {"ActiveState": "failed", "Result": "exit-code"},
                "aleph-tx-xyz-lighter": {"ActiveState": "failed", "Result": "exit-code"},
            },
        }
        self.assertEqual(
            [(a["key"], a["severity"]) for a in evaluate(failed, summary(), NOW)],
            [("arcus_core_mu_failed", CRITICAL), ("xyz_lighter_failed", CRITICAL)],
        )

    def test_unwired_telemetry_is_visible_only_for_active_units(self):
        unit = "aleph-tx-xyz-lighter"
        data = {**summary(), "unit_sessions": {unit: {"telemetry_status": "unwired", "session": None}}}
        st = {"services": {unit: {"ActiveState": "active"}}}
        self.assertEqual(keys(evaluate(st, data, NOW)), [f"telemetry_unwired_{unit}"])
        st["services"][unit]["ActiveState"] = "inactive"
        self.assertEqual(evaluate(st, data, NOW), [])

    def test_cross_venue_naked_exposure_alert_and_delta_neutral_suppression(self):
        st = {
            "services": {"aleph-tx-feeder": {"ActiveState": "active"}},
            "markets": [],
            "accounts": {
                "Arcus": {"state": "ready", "as_of": as_of(), "positions": [{"symbol": "MU-USD", "size": "0.02"}]},
                "Lighter": {"state": "ready", "as_of": as_of(), "positions": [{"symbol": "NVDA", "size": "-0.384"}]},
                "TradeXYZ": {"state": "ready", "as_of": as_of(),
                             "positions": [{"symbol": "xyz:NVDA", "size": "0.384"}]},
                "BULK": {"state": "unconfigured"},
            },
        }
        got = evaluate(st, summary(), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in got], [("naked_exposure_MU", CRITICAL)])
        self.assertIn("+0.02", got[0]["message"])

        degraded = {
            **st,
            "accounts": {
                **st["accounts"],
                "Lighter": {"state": "error", "error": "HTTP 405"},
            },
        }
        res_deg = evaluate(degraded, summary(), NOW)
        self.assertEqual({(a["key"], a["severity"], a["coverage"]) for a in res_deg},
                         {("naked_exposure_MU", WARNING, "partial"), ("naked_exposure_NVDA", WARNING, "partial")})
        self.assertIn("Lighter", res_deg[0]["message"])
        self.assertIn("naked_exposure_MU", res_deg.hold_keys)
        self.assertIn("naked_exposure_", res_deg.hold_prefixes)

        # Alerter must still hold naked_exposure_MU if the venue holding MU errors out.
        sent = []
        alerter = Alerter("https://hooks.example/x", post=lambda _, body: sent.append(body), clock=lambda: 1.0)
        alerter.update(got)
        arcus_down = {
            **st,
            "accounts": {
                "Arcus": {"state": "error", "error": "timeout"},
                "Lighter": {"state": "ready", "as_of": as_of(), "positions": [{"symbol": "NVDA", "size": "-0.384"}]},
                "TradeXYZ": {"state": "ready", "as_of": as_of(),
                             "positions": [{"symbol": "xyz:NVDA", "size": "0.384"}]},
            },
        }
        held = alerter.update(evaluate(arcus_down, summary(), NOW))
        self.assertEqual([a["key"] for a in held], ["naked_exposure_MU"])
        self.assertEqual(len(sent), 1)
        self.assertEqual(held[0]["coverage"], "held")
        unconfigured = {**st, "accounts": {"Arcus": {"state": "unconfigured"}}}
        self.assertEqual(alerter.update(evaluate(unconfigured, summary(), NOW)), held)
        flat = {
            **st,
            "accounts": {
                "Arcus": {"state": "ready", "as_of": as_of(), "positions": []},
                "Lighter": {"state": "ready", "as_of": as_of(), "positions": [{"symbol": "NVDA", "size": "-0.384"}]},
                "TradeXYZ": {"state": "ready", "as_of": as_of(),
                             "positions": [{"symbol": "xyz:NVDA", "size": "0.384"}]},
            },
        }
        self.assertEqual(alerter.update(evaluate(flat, summary(), NOW)), [])
        self.assertEqual(len(sent), 2)
        self.assertIn("[resolved]", sent[1]["text"])

    def test_untrusted_hedge_never_resolves_confirmed_exposure(self):
        for invalid in (as_of(-60_001), as_of(1_001), None, "not-a-date", "2026-01-01T00:00:00", 0):
            with self.subTest(invalid=invalid):
                post = mock.Mock()
                clock = mock.Mock(return_value=NOW / 1000)
                alerter = Alerter("https://hooks.example/x", post=post, clock=clock)
                other: dict[str, object] = {"state": "ready", "positions": [], "as_of": as_of()}
                st = {"accounts": {
                    "Lighter": dict(state="ready", as_of=as_of(), positions=[dict(symbol="TEST", size="2")]),
                    "Arcus": other,
                }}
                first = alerter.update(evaluate(st, {}, NOW))
                self.assertEqual(keys(first), ["naked_exposure_TEST"])
                other["positions"] = [dict(symbol="TEST", size="-2")]
                if invalid is None:
                    del other["as_of"]
                else:
                    other["as_of"] = invalid
                clock.return_value += 1
                pending = alerter.update(evaluate(st, {}, NOW))
                self.assertEqual(keys(pending), keys(first))
                self.assertEqual(pending[0]["severity"], CRITICAL)
                self.assertEqual(pending[0]["since_ms"], first[0]["since_ms"])
                self.assertEqual(pending[0]["coverage"], "partial")
                self.assertEqual(post.call_count, 1)
                other["as_of"] = as_of()
                self.assertEqual(alerter.update(evaluate(st, {}, NOW)), [])
                self.assertEqual(post.call_count, 2)
                self.assertIn("[resolved]", post.call_args.args[1]["text"])

    def test_stale_position_not_counted_and_stale_flat_holds_previous_alert(self):
        item = dict(state="ready", positions=[dict(symbol="TEST", size="1")], as_of=as_of(-90_000))
        st = {"accounts": {"Lighter": item}}
        self.assertEqual(evaluate(st, {}, NOW), [])
        alerter = Alerter("")
        item["as_of"] = as_of()
        first = alerter.update(evaluate(st, {}, NOW))
        item.update(positions=[], as_of=as_of(-90_000))
        held = alerter.update(evaluate(st, {}, NOW))
        self.assertEqual(keys(held), keys(first))
        self.assertEqual(held[0]["coverage"], "held")
        self.assertEqual(held[0]["severity"], CRITICAL)
        item["as_of"] = as_of()
        self.assertEqual(alerter.update(evaluate(st, {}, NOW)), [])

    def test_freshness_limits_are_inclusive_and_timezone_aware(self):
        for ts in (as_of(-60_000), as_of(1_000), as_of().replace("+00:00", "Z")):
            item = dict(state="ready", positions=[dict(symbol="TEST", size="1")], as_of=ts)
            got = evaluate({"accounts": {"Lighter": item}}, {}, NOW)
            self.assertEqual([(a["key"], a["severity"]) for a in got], [("naked_exposure_TEST", CRITICAL)])

    def test_degraded_poller_not_recovered_by_expired_ready_cache(self):
        alerter = Alerter("")
        item = dict(state="error", consecutive_errors=3, error="timeout")
        st = {"accounts": {"Arcus": item}}
        first = alerter.update(evaluate(st, {}, NOW))
        self.assertEqual(keys(first), ["cross_venue_monitor_degraded"])
        st = {"accounts": {"Arcus": dict(state="ready", as_of=as_of(-60_001), positions=[])}}
        self.assertEqual(alerter.update(evaluate(st, {}, NOW)), first)
        st["accounts"]["Arcus"]["as_of"] = as_of()
        self.assertEqual(alerter.update(evaluate(st, {}, NOW)), [])

    def test_persistent_account_poller_degradation_emits_critical_without_clearing_holds(self):
        base_accounts = {
            "Arcus": {"state": "ready", "as_of": as_of(), "positions": [{"symbol": "MU-USD", "size": "0.02"}]},
            "Lighter": {"state": "ready", "as_of": as_of(), "positions": []},
        }
        st_base = {"services": {"aleph-tx-feeder": {"ActiveState": "active"}}, "markets": [], "accounts": base_accounts}
        alerter = Alerter("")
        first = alerter.update(evaluate(st_base, summary(), NOW))
        self.assertEqual([a["key"] for a in first], ["naked_exposure_MU"])

        # A partial observation cannot downgrade a confirmed critical exposure.
        transient = {
            **st_base,
            "accounts": {
                **base_accounts,
                "Lighter": {"state": "error", "error": "HTTP 405", "consecutive_errors": 2},
            },
        }
        res_transient = alerter.update(evaluate(transient, summary(), NOW))
        self.assertEqual([a["key"] for a in res_transient], ["naked_exposure_MU"])

        # >= 3 consecutive failures emit CRITICAL degraded alert while STILL holding naked_exposure_MU.
        persistent = {
            **st_base,
            "accounts": {
                **base_accounts,
                "Lighter": {"state": "error", "error": "HTTP 405", "consecutive_errors": 3},
            },
        }
        res_pers = alerter.update(evaluate(persistent, summary(), NOW))
        keys_sev = {(a["key"], a["severity"]) for a in res_pers}
        self.assertIn(("naked_exposure_MU", CRITICAL), keys_sev)
        self.assertIn(("cross_venue_monitor_degraded", CRITICAL), keys_sev)

        # Staggered recovery: Lighter recovers to ready while Arcus has 1 transient error;
        # cross_venue_monitor_degraded MUST clear (not held by naked_exposure_), while naked_exposure_MU stays held.
        staggered = {
            **st_base,
            "accounts": {
                "Arcus": {"state": "error", "error": "timeout", "consecutive_errors": 1},
                "Lighter": {"state": "ready", "as_of": as_of(), "positions": []},
            },
        }
        res_stag = alerter.update(evaluate(staggered, summary(), NOW))
        self.assertEqual([(a["key"], a["severity"]) for a in res_stag], [("naked_exposure_MU", CRITICAL)])

        # Once both venues recover cleanly with flat net positions, all alerts clear.
        recovered = {
            **st_base,
            "accounts": {
                "Arcus": {"state": "ready", "as_of": as_of(), "positions": []},
                "Lighter": {"state": "ready", "as_of": as_of(), "positions": []},
            },
        }
        self.assertEqual(alerter.update(evaluate(recovered, summary(), NOW)), [])

    def test_flywheel_seal_failure_journal_fallback_raises_holds_and_clears(self):
        alerter = Alerter("")
        cap = "/var/lib/aleph-tx-captures"
        failed = {
            **status(live="inactive"),
            "flywheel": {
                "capture_dir": cap,
                "upload_failure_count": 0,
                "seal_failure_count": 2,
                "journal_state": "ok",
                "backoff_active": False,
                "backoff_state": "ok",
            },
        }
        raised = alerter.update(evaluate(failed, summary(), NOW))
        self.assertEqual([(a["key"], a["severity"]) for a in raised], [("flywheel_seal_failed", WARNING)])
        self.assertIn("2 份", raised[0]["message"])

        # Unavailable journal holds the warning rather than flapping.
        unavailable = {
            **status(live="inactive"),
            "flywheel": {
                "capture_dir": cap,
                "upload_failure_count": 0,
                "journal_state": "unavailable",
                "backoff_active": False,
                "backoff_state": "ok",
            },
        }
        self.assertEqual(
            [(a["key"], a["severity"]) for a in alerter.update(evaluate(unavailable, summary(), NOW))],
            [("flywheel_seal_failed", WARNING)],
        )

        # Confirmed clean summary clears the alert cleanly.
        recovered = {
            **status(live="inactive"),
            "flywheel": {
                "capture_dir": cap,
                "upload_failure_count": 0,
                "seal_failure_count": 0,
                "journal_state": "ok",
                "backoff_active": False,
                "backoff_state": "ok",
            },
        }
        self.assertEqual(alerter.update(evaluate(recovered, summary(), NOW)), [])


class SystemdOnFailureAndHeartbeatTest(unittest.TestCase):
    def test_live_and_monitor_systemd_units_wire_onfailure_alert_hook(self):
        oasis_dir = Path(__file__).resolve().parent
        for unit in (
            "aleph-tx-live.service",
            "aleph-tx-monitor.service",
            "aleph-tx-arcus-xyz.service",
            "aleph-tx-pair-basis.service",
            "aleph-tx-feeder.service",
            "aleph-tx-flywheel.service",
        ):
            src = (oasis_dir / unit).read_text(encoding="utf-8")
            self.assertIn("OnFailure=aleph-tx-alert@%n.service", src, msg=unit)

    def test_heartbeat_interval_parsing_and_url_redaction(self):
        self.assertEqual(parse_heartbeat_interval(None), 60.0)
        self.assertEqual(parse_heartbeat_interval(""), 60.0)
        self.assertEqual(parse_heartbeat_interval("not-a-number"), 60.0)
        self.assertEqual(parse_heartbeat_interval("nan"), 60.0)
        self.assertEqual(parse_heartbeat_interval("inf"), 60.0)
        self.assertEqual(parse_heartbeat_interval(True), 60.0)
        self.assertEqual(parse_heartbeat_interval("0"), 15.0)
        self.assertEqual(parse_heartbeat_interval("-10"), 15.0)
        self.assertEqual(parse_heartbeat_interval("5"), 15.0)
        self.assertEqual(parse_heartbeat_interval("14.9"), 15.0)
        self.assertEqual(parse_heartbeat_interval("15"), 15.0)
        self.assertEqual(parse_heartbeat_interval("120"), 120.0)

        self.assertIsNone(redact_url_origin(""))
        self.assertEqual(
            redact_url_origin("https://user:pass@hc-ping.com/SECRET-UUID?token=TOP_SECRET#frag"),
            "https://hc-ping.com",
        )
        self.assertEqual(
            redact_url_origin("http://127.0.0.1:9999/ping/SECRET?k=v"),
            "http://127.0.0.1:9999",
        )
        self.assertEqual(redact_url_origin("not-a-url"), "<redacted>")
        self.assertEqual(redact_url_origin("javascript://secret-token"), "<redacted>")
        self.assertEqual(redact_url_origin("file:///etc/passwd"), "<redacted>")
        self.assertEqual(redact_url_origin("ftp://user:pass@ftp.example.com/secret"), "<redacted>")

    def test_heartbeat_rejects_non_http_schemes_and_clears_inflight_in_finally(self):
        for bad_url in ("file:///etc/hosts", "ftp://example.com/ping", "javascript://secret-token"):
            with mock.patch.object(alerts_mod, "urlopen") as mock_urlopen:
                with self.assertRaisesRegex(ValueError, "unsupported heartbeat scheme"):
                    DeadManHeartbeat._send(bad_url, 1.0)
                mock_urlopen.assert_not_called()

            hb_bad = DeadManHeartbeat(bad_url)
            self.assertEqual(hb_bad.target, "<redacted>")
            with redirect_stdout(io.StringIO()):
                self.assertFalse(hb_bad.ping_once())
            self.assertEqual(hb_bad.status()["last_error"], "ValueError")
            self.assertFalse(hb_bad._inflight)

        # Even if wall_clock or sender raises BaseException, _inflight resets via finally.
        calls = [0]

        def flaky_wall_clock():
            calls[0] += 1
            if calls[0] == 1:
                raise RuntimeError("clock glitch")
            return 1_796_525_100.0

        hb = DeadManHeartbeat(
            "https://hc-ping.com/secret-id",
            sender=lambda _u, _t: None,
            wall_clock=flaky_wall_clock,
        )
        with self.assertRaises(RuntimeError):
            hb.ping_once()
        self.assertFalse(hb._inflight)
        self.assertTrue(hb.ping_once())
        self.assertEqual(hb.status()["ok_count"], 1)

        class _HardInterrupt(BaseException):
            pass

        hb_interrupt = DeadManHeartbeat(
            "https://hc-ping.com/secret-id",
            sender=lambda _u, _t: (_ for _ in ()).throw(_HardInterrupt()),
        )
        with self.assertRaises(_HardInterrupt):
            hb_interrupt.ping_once()
        self.assertFalse(hb_interrupt._inflight)

    def test_heartbeat_disabled_when_url_unset_is_noop(self):
        calls = []
        hb = DeadManHeartbeat("", sender=lambda url, timeout: calls.append((url, timeout)))
        self.assertFalse(hb.enabled)
        self.assertFalse(hb.maybe_ping(async_send=False))
        self.assertFalse(hb.ping_once())
        self.assertEqual(calls, [])
        st = hb.status()
        self.assertEqual(st["state"], "disabled")
        self.assertFalse(st["enabled"])
        self.assertIsNone(st["target"])

    def test_heartbeat_loopback_server_success_interval_error_and_redaction(self):
        received = []
        mode = {"status": 200, "delay": 0.0}
        gate = threading.Event()

        class _Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                received.append((self.command, self.path, self.headers.get("User-Agent")))
                if mode["delay"] > 0:
                    gate.wait(timeout=mode["delay"])
                self.send_response(mode["status"])
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, format, *args):  # noqa: A002
                pass

        server = HTTPServer(("127.0.0.1", 0), _Handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            secret_path = "/ping/SUPER_SECRET_HEARTBEAT_PATH"
            secret_query = "token=ULTRA_SECRET_QUERY"
            url = f"http://127.0.0.1:{port}{secret_path}?{secret_query}"
            now_mono = [100.0]
            now_wall = [1_796_525_000.0]
            hb = DeadManHeartbeat(
                url,
                interval_sec=30.0,
                timeout_sec=2.0,
                clock=lambda: now_mono[0],
                wall_clock=lambda: now_wall[0],
            )
            self.assertEqual(hb.target, f"http://127.0.0.1:{port}")
            self.assertEqual(hb.status()["state"], "waiting")

            # First ping succeeds against loopback server.
            self.assertTrue(hb.maybe_ping(async_send=False))
            self.assertEqual(len(received), 1)
            self.assertEqual(received[0][0], "GET")
            self.assertEqual(received[0][1], f"{secret_path}?{secret_query}")
            st_ok = hb.status()
            self.assertEqual(st_ok["state"], "ok")
            self.assertEqual(st_ok["ok_count"], 1)
            self.assertEqual(st_ok["consecutive_failures"], 0)
            self.assertEqual(st_ok["target"], f"http://127.0.0.1:{port}")
            self.assertNotIn("SUPER_SECRET", json.dumps(st_ok))
            self.assertNotIn("ULTRA_SECRET", json.dumps(st_ok))

            # Before interval elapses, maybe_ping skips.
            now_mono[0] = 129.9
            self.assertFalse(hb.maybe_ping(async_send=False))
            self.assertEqual(len(received), 1)

            # After interval elapses, 500 error is caught, redacted in logs & status, and never raises.
            mode["status"] = 500
            now_mono[0] = 130.0
            now_wall[0] = 1_796_525_030.0
            buf = io.StringIO()
            with redirect_stdout(buf):
                self.assertTrue(hb.maybe_ping(async_send=False))
            log_out = buf.getvalue()
            self.assertIn(f"http://127.0.0.1:{port}", log_out)
            self.assertIn("HTTP 500", log_out)
            self.assertNotIn("SUPER_SECRET", log_out)
            self.assertNotIn("ULTRA_SECRET", log_out)
            st_err = hb.status()
            self.assertEqual(st_err["state"], "error")
            self.assertEqual(st_err["consecutive_failures"], 1)
            self.assertEqual(st_err["last_error"], "HTTP 500")
            self.assertNotIn("SUPER_SECRET", json.dumps(st_err))
            self.assertNotIn("ULTRA_SECRET", json.dumps(st_err))

            # Non-blocking async_send returns immediately even when server delays.
            mode["status"] = 200
            mode["delay"] = 0.5
            now_mono[0] = 165.0
            t0 = time.monotonic()
            self.assertTrue(hb.maybe_ping(async_send=True))
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 0.15)
            # While inflight, a second ping is skipped cleanly.
            now_mono[0] = 250.0
            self.assertFalse(hb.maybe_ping(async_send=True))
            gate.set()
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and hb.status()["state"] != "ok":
                time.sleep(0.01)
            self.assertEqual(hb.status()["state"], "ok")
            self.assertEqual(hb.status()["ok_count"], 2)
        finally:
            gate.set()
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_alert_loop_triggers_heartbeat_only_on_clean_pass(self):
        pings = []
        hb = mock.Mock()
        hb.maybe_ping.side_effect = lambda: pings.append("ping")

        class _StopLoop(BaseException):
            pass

        passes = [0]

        def fake_pass(*_args, **_kwargs):
            passes[0] += 1
            if passes[0] == 1:
                raise RuntimeError("transient error")
            return []

        sleeps = [0]

        def fake_sleep(_sec):
            sleeps[0] += 1
            if sleeps[0] >= 2:
                raise _StopLoop()

        with (
            mock.patch.object(monitor, "run_alert_pass", side_effect=fake_pass),
            mock.patch.object(monitor.time, "sleep", side_effect=fake_sleep),
            redirect_stdout(io.StringIO()),
        ):
            with self.assertRaises(_StopLoop):
                monitor.alert_loop(mock.Mock(), Alerter(""), None, hb)
        self.assertEqual(passes[0], 2)
        self.assertEqual(pings, ["ping"])

    def test_missing_session_for_active_basis_units_and_unreadable_telemetry_alert(self):
        st = {
            "services": {
                "aleph-tx-feeder": {"ActiveState": "active"},
                "aleph-tx-pair-basis": {"ActiveState": "active"},
                "aleph-tx-arcus-xyz": {"ActiveState": "active"},
            },
            "markets": [],
            "ingest_health": {"corrupt_lines": 0, "truncated_files": 0, "unreadable_files": 2},
        }
        got = keys(evaluate(st, {"unit_sessions": {}}, NOW))
        self.assertIn("telemetry_session_missing_aleph-tx-pair-basis", got)
        self.assertIn("telemetry_session_missing_aleph-tx-arcus-xyz", got)
        self.assertIn("telemetry_unreadable_files", got)

    def test_eight_trading_units_match_across_polkit_scripts_monitor_and_telemetry(self):
        import telemetry_store

        oasis_dir = Path(__file__).resolve().parent
        expected = {
            "aleph-tx-live.service",
            "aleph-tx-arcus-xyz.service",
            "aleph-tx-pair-basis.service",
            "aleph-tx-entropy-lighter.service",
            "aleph-tx-arcus-rh.service",
            "aleph-tx-arcus-core-mu.service",
            "aleph-tx-xyz-lighter.service",
            "aleph-tx-lighter-queue-mm.service",
        }
        polkit_src = (oasis_dir / "50-aleph-tx-monitor.rules").read_text(encoding="utf-8")
        for unit in expected:
            self.assertIn(f'"{unit}": true', polkit_src)
        self.assertEqual(set(monitor.LIVE_UNITS), expected)
        bare = {u.removesuffix(".service") for u in expected}
        self.assertEqual(set(monitor.LIVE_LABELS), bare)
        self.assertTrue(bare.issubset(set(monitor.SERVICES)))
        self.assertEqual(set(telemetry_store.UNIT_EXCHANGE_FILTERS), bare)

    def test_lean_trading_only_host_disk_override_and_disabled_flywheel_alerts(self):
        import alerts as alerts_mod

        # parse_disk_warn_free_gib enforces finite >= 4.0 GiB (strictly above 3 GiB crit).
        self.assertEqual(alerts_mod.parse_disk_warn_free_gib("8"), 8.0)
        self.assertEqual(alerts_mod.parse_disk_warn_free_gib(10.5), 10.5)
        self.assertEqual(alerts_mod.parse_disk_warn_free_gib(4.0), 4.0)
        for bad in (None, "", "  ", True, False, "abc", 3.99, 0, -5, float("nan"), float("inf")):
            self.assertIsNone(alerts_mod.parse_disk_warn_free_gib(bad), f"expected None for {bad!r}")

        gib = 1 << 30
        base_st = status(live="inactive")
        base_st["flywheel"] = {"enabled": False, "state": "disabled"}

        # 19 GiB free on a 30 GB lean trading-only VM with warn_free_gib=8.0 -> clean (0 alerts, 0 flywheel holds).
        base_st["disk"] = {
            "state": "ok",
            "path": "/var/lib/aleph-tx-telemetry",
            "free_gib": 19.0,
            "free_bytes": 19 * gib,
            "warn_free_gib": 8.0,
        }
        ev_ok = evaluate(base_st, summary(), NOW)
        self.assertEqual(keys(ev_ok), [])
        self.assertNotIn("flywheel_upload_failed", ev_ok.hold_keys)
        self.assertNotIn("flywheel_seal_failed", ev_ok.hold_keys)
        self.assertNotIn("flywheel_stalled_", ev_ok.hold_prefixes)

        # Dropping below 8 GiB triggers warning; dropping below 3 GiB triggers critical regardless of override.
        base_st["disk"]["free_gib"] = 7.99
        base_st["disk"]["free_bytes"] = 8 * gib - 1
        ev_warn = evaluate(base_st, summary(), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in ev_warn], [("disk_space_low", "warning")])
        self.assertIn("< 8 GiB", ev_warn[0]["message"])

        base_st["disk"]["free_gib"] = 2.99
        base_st["disk"]["free_bytes"] = 3 * gib - 1
        ev_crit = evaluate(base_st, summary(), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in ev_crit], [("disk_space_low", "critical")])

        # Invalid/too-low warn_free_gib in payload fails closed back to default 25 GiB threshold.
        base_st["disk"]["free_gib"] = 19.0
        base_st["disk"]["free_bytes"] = 19 * gib
        base_st["disk"]["warn_free_gib"] = 1.0
        ev_fc = evaluate(base_st, summary(), NOW)
        self.assertEqual([(a["key"], a["severity"]) for a in ev_fc], [("disk_space_low", "warning")])
        self.assertIn("< 25 GiB", ev_fc[0]["message"])

    def test_m50_critical_realert_reminder_disable_downgrade_and_env_preservation(self):
        import sync_monitor_env
        from alerts import parse_critical_realert_sec

        self.assertEqual(parse_critical_realert_sec(None), 900.0)
        self.assertEqual(parse_critical_realert_sec("0"), 0.0)
        self.assertEqual(parse_critical_realert_sec("300"), 300.0)
        self.assertEqual(parse_critical_realert_sec("-5"), 900.0)
        self.assertEqual(parse_critical_realert_sec("nan"), 900.0)
        self.assertEqual(parse_critical_realert_sec(True), 900.0)

        sent = []
        now_s = [1_000.0]
        alerter = Alerter(
            "https://hooks.example/x",
            post=lambda _u, body: sent.append(body["text"]),
            clock=lambda: now_s[0],
            critical_realert_sec=60.0,
        )
        crit = [{"key": "naked_exposure_WDC", "severity": "critical", "message": "WDC naked"}]
        warn = [{"key": "naked_exposure_WDC", "severity": "warning", "message": "WDC partial"}]

        alerter.update(crit)
        self.assertEqual(len(sent), 1)
        self.assertIn("[critical] WDC naked", sent[-1])

        # Before 60s -> no reminder.
        now_s[0] = 1_059.0
        alerter.update(crit)
        self.assertEqual(len(sent), 1)

        # At 60s -> emits [critical:reminder].
        now_s[0] = 1_060.0
        alerter.update(crit)
        self.assertEqual(len(sent), 2)
        self.assertIn("[critical:reminder] WDC naked", sent[-1])

        # Downgrade CRITICAL -> WARNING clears critical timestamp.
        now_s[0] = 1_070.0
        alerter.update(warn)
        self.assertEqual(len(sent), 3)
        self.assertNotIn("naked_exposure_WDC", alerter._last_critical_sent_at)

        # Re-escalation sends fresh [critical] and starts a fresh 60s reminder window.
        now_s[0] = 1_080.0
        alerter.update(crit)
        self.assertEqual(len(sent), 4)
        now_s[0] = 1_130.0
        alerter.update(crit)
        self.assertEqual(len(sent), 4)
        now_s[0] = 1_140.0
        alerter.update(crit)
        self.assertEqual(len(sent), 5)

        # critical_realert_sec=0 disables periodic reminders cleanly.
        quiet_sent = []
        t2 = [1_000.0]
        quiet = Alerter(
            "https://hooks.example/x",
            post=lambda _u, body: quiet_sent.append(body["text"]),
            clock=lambda: t2[0],
            critical_realert_sec=0,
        )
        quiet.update(crit)
        t2[0] = 9_999.0
        quiet.update(crit)
        self.assertEqual(len(quiet_sent), 1)

        # sync_monitor_env preserves ALEPH_MONITOR_CRITICAL_REALERT_SEC unredacted.
        pairs = sync_monitor_env.build_monitor_env(
            {"HYPERLIQUID_ACCOUNT_ADDRESS": "0x" + "a" * 40},
            {"ALEPH_MONITOR_CRITICAL_REALERT_SEC": "600", "ALEPH_MONITOR_ALERT_WEBHOOK": "https://secret"},
        )
        rendered = sync_monitor_env.render_monitor_env(pairs, redact_sensitive=True)
        self.assertIn("ALEPH_MONITOR_CRITICAL_REALERT_SEC=600", rendered)
        self.assertIn("ALEPH_MONITOR_ALERT_WEBHOOK=<redacted>", rendered)

    def test_m50_liquidation_distance_uses_live_mark_only_never_entry(self):
        as_of = datetime.fromtimestamp(NOW / 1000, timezone.utc).isoformat()
        # 1. Position with entry + liquidation ONLY (no mark, no live market) -> MUST NOT alert!
        st_no_mark = {
            "services": {"aleph-tx-feeder": {"ActiveState": "active"}},
            "markets": [],
            "accounts": {
                "TradeXYZ": {
                    "state": "ready",
                    "as_of": as_of,
                    "positions": [
                        {
                            "symbol": "xyz:WDC",
                            "size": "-0.1",
                            "entry": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation": "102.0",
                        }
                    ],
                },
                "Arcus": {
                    "state": "ready",
                    "as_of": as_of,
                    "positions": [
                        {
                            "symbol": "WDC-USD",
                            "size": "0.1",
                            "entry": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation": None,
                        }
                    ],
                },
            },
        }
        ev0 = evaluate(st_no_mark, summary(), NOW)
        self.assertEqual([a["key"] for a in ev0 if a["key"].startswith("liq_distance_")], [])

        # 2. Live SHM market gives mark=100.0 -> short liq=106.0 => 6% (< 8% critical)!
        st_crit = {
            **st_no_mark,
            "markets": [
                {"venue": "TradeXYZ", "symbol": "WDC", "state": "live", "bid": 99.9, "ask": 100.1, "age_ms": 50}
            ],
            "accounts": {
                "TradeXYZ": {
                    "state": "ready",
                    "as_of": as_of,
                    "positions": [
                        {
                            "symbol": "xyz:WDC",
                            "size": "-0.1",
                            "entry": "300.0",
                            "unrealized_pnl": "0",
                            "liquidation": "106.0",
                        }
                    ],
                },
                "Arcus": {
                    "state": "ready",
                    "as_of": as_of,
                    "positions": [
                        {
                            "symbol": "WDC-USD",
                            "size": "0.1",
                            "entry": "300.0",
                            "unrealized_pnl": "0",
                            "liquidation": None,
                        }
                    ],
                },
            },
        }
        ev_crit = [a for a in evaluate(st_crit, summary(), NOW) if a["key"].startswith("liq_distance_")]
        self.assertEqual([(a["key"], a["severity"]) for a in ev_crit], [("liq_distance_tradexyz_WDC", "critical")])

        # 3. Direct pos["mark"]=100.0 with long liq=88.0 => 12% (< 15% warning), healthy liq=60.0 => OK!
        st_warn = {
            "services": {"aleph-tx-feeder": {"ActiveState": "active"}},
            "markets": [],
            "accounts": {
                "TradeXYZ": {
                    "state": "ready",
                    "as_of": as_of,
                    "positions": [
                        {
                            "symbol": "xyz:NVDA",
                            "size": "0.2",
                            "entry": "50.0",
                            "mark": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation": "88.0",
                        },
                        {
                            "symbol": "xyz:MU",
                            "size": "0.2",
                            "entry": "100.0",
                            "mark": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation": "60.0",
                        },
                    ],
                },
                "Entropy": {
                    "state": "ready",
                    "as_of": as_of,
                    "positions": [
                        {
                            "symbol": "io:NVDA",
                            "size": "-0.2",
                            "entry": "50.0",
                            "mark": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation": None,
                        },
                        {
                            "symbol": "io:MU",
                            "size": "-0.2",
                            "entry": "100.0",
                            "mark": "100.0",
                            "unrealized_pnl": "0",
                            "liquidation": None,
                        },
                    ],
                },
            },
        }
        ev_warn = [a for a in evaluate(st_warn, summary(), NOW) if a["key"].startswith("liq_distance_")]
        self.assertEqual([(a["key"], a["severity"]) for a in ev_warn], [("liq_distance_tradexyz_NVDA", "warning")])

        # 4. monitor.hyperliquid_positions extracts live mark from positionValue / |szi| when present.
        hl_payload = {
            "assetPositions": [
                {
                    "position": {
                        "coin": "xyz:WDC",
                        "szi": "-0.5",
                        "entryPx": "345.0",
                        "positionValue": "170.0",
                        "unrealizedPnl": "2.5",
                        "liquidationPx": "510.0",
                    }
                }
            ]
        }
        with mock.patch.object(monitor, "request_json", return_value=hl_payload):
            rows = monitor.hyperliquid_positions("0x" + "1" * 40, dex="xyz")
        self.assertEqual(rows[0]["mark"], "340")

    def test_m50_feeder_delta_tracker_sliding_window_and_restart_reset(self):
        from alerts import FeederDeltaTracker

        tracker = FeederDeltaTracker(window_ms=60_000)
        # Baseline observation produces 0 deltas (no false startup alert on existing uptime counters).
        d0 = tracker.observe(
            {
                "available": True,
                "venues": {
                    "arcus": {
                        "alephtx_feeder_venue_reconnects_total": 50.0,
                        "alephtx_feeder_venue_bad_frames_total": 100.0,
                    }
                },
            },
            NOW,
        )
        self.assertEqual(d0["arcus"]["reconnects_delta"], 0)
        self.assertEqual(d0["arcus"]["bad_frames_delta"], 0)

        # +4 reconnects and +12 bad frames -> WARNING on both!
        d1 = tracker.observe(
            {
                "available": True,
                "venues": {
                    "arcus": {
                        "alephtx_feeder_venue_reconnects_total": 54.0,
                        "alephtx_feeder_venue_bad_frames_total": 112.0,
                    }
                },
            },
            NOW + 10_000,
        )
        st = {
            "services": {"aleph-tx-feeder": {"ActiveState": "active"}},
            "markets": [],
            "feeder_health": d1,
        }
        ev1 = [(a["key"], a["severity"]) for a in evaluate(st, summary(), NOW + 10_000)]
        self.assertIn(("feeder_reconnect_spike_arcus", "warning"), ev1)
        self.assertIn(("feeder_bad_frames_spike_arcus", "warning"), ev1)

        # Feeder restarts (counters reset below previous: 7 reconnects, 45 bad frames) -> delta = curr!
        # Cumulative in 60s window: 4 + 7 = 11 reconnects (CRIT), 12 + 45 = 57 bad frames (CRIT)!
        d2 = tracker.observe(
            {
                "available": True,
                "venues": {
                    "arcus": {
                        "alephtx_feeder_venue_reconnects_total": 7.0,
                        "alephtx_feeder_venue_bad_frames_total": 45.0,
                    }
                },
            },
            NOW + 20_000,
        )
        self.assertEqual(d2["arcus"]["reconnects_delta"], 11)
        self.assertEqual(d2["arcus"]["bad_frames_delta"], 57)
        ev2 = [(a["key"], a["severity"]) for a in evaluate({**st, "feeder_health": d2}, summary(), NOW + 20_000)]
        self.assertIn(("feeder_reconnect_spike_arcus", "critical"), ev2)
        self.assertIn(("feeder_bad_frames_spike_arcus", "critical"), ev2)

        # Carbon P2-2: Transient /metrics scrape failure retains active window sums (no flap!).
        d_unavail = tracker.observe({"available": False, "error": "TimeoutError"}, NOW + 25_000)
        self.assertEqual(d_unavail["arcus"]["reconnects_delta"], 11)
        self.assertEqual(d_unavail["arcus"]["bad_frames_delta"], 57)

        # After 60s window expires with no new events -> deltas return to 0 (even when unavailable)!
        d3 = tracker.observe(
            {
                "available": True,
                "venues": {
                    "arcus": {
                        "alephtx_feeder_venue_reconnects_total": 7.0,
                        "alephtx_feeder_venue_bad_frames_total": 45.0,
                    }
                },
            },
            NOW + 90_000,
        )
        self.assertEqual(d3["arcus"]["reconnects_delta"], 0)
        self.assertEqual(d3["arcus"]["bad_frames_delta"], 0)

    def test_m51_usd_residual_three_state_halt_orphan_surge_and_webhook_health(self):
        from email.message import Message
        from urllib.error import HTTPError

        st_active = {
            **status(live="inactive"),
            "services": {
                **status(live="inactive")["services"],
                "aleph-tx-pair-basis": {"ActiveState": "active", "Result": "success"},
            },
        }

        def pb_summary(snapshot, cycles=None):
            sess = {
                "session_id": "pb-m51",
                "exchange": "pair_basis_portfolio",
                "started_ms": NOW - 60_000,
                "last_ms": NOW - 2_000,
                "hedge_account": "multi_venue",
            }
            if cycles is not None:
                sess["pair_basis_cycles"] = cycles
            return {
                "unit_sessions": {
                    "aleph-tx-pair-basis": {
                        "telemetry_status": "ok",
                        "session": sess,
                        "snapshot": {"ts_ms": NOW - 2_000, **snapshot},
                    }
                }
            }

        # 1. USD unhedged residual uses unhedged_residual_usd + worst_residual_pair_id (WARN < $50, CRIT >= $50).
        warn_res = evaluate(
            st_active,
            pb_summary({
                "confirmed_position": 0.05,
                "unhedged_residual_usd": 18.5,
                "worst_residual_pair_id": "arcus_xyz_wdc",
                "halt_state": "running",
                "defense_regime": "normal",
                "orders_rejected": 0,
            }),
            NOW,
        )
        imb_warn = [a for a in warn_res if a["key"] == "pair_basis_hedge_imbalance"]
        self.assertEqual(len(imb_warn), 1)
        self.assertEqual(imb_warn[0]["severity"], WARNING)
        self.assertIn("$18.50", imb_warn[0]["message"])
        self.assertIn("arcus_xyz_wdc", imb_warn[0]["message"])

        crit_res = evaluate(
            st_active,
            pb_summary({
                "confirmed_position": 0.2,
                "unhedged_residual_usd": 75.0,
                "worst_residual_pair_id": "xyz_io_nvda",
                "halt_state": "running",
                "defense_regime": "normal",
                "orders_rejected": 0,
            }),
            NOW,
        )
        imb_crit = [a for a in crit_res if a["key"] == "pair_basis_hedge_imbalance"]
        self.assertEqual(len(imb_crit), 1)
        self.assertEqual(imb_crit[0]["severity"], CRITICAL)
        self.assertIn("$75.00", imb_crit[0]["message"])
        self.assertIn("xyz_io_nvda", imb_crit[0]["message"])

        # Missing unhedged_residual_usd (e.g. unpriced mid) falls back to legacy confirmed_position + pair id.
        fb_res = evaluate(
            st_active,
            pb_summary({
                "confirmed_position": 0.3,
                "unhedged_residual_usd": None,
                "worst_residual_pair_id": "xyz_io_nomid",
                "halt_state": "running",
                "defense_regime": "normal",
            }),
            NOW,
        )
        imb_fb = [a for a in fb_res if a["key"] == "pair_basis_hedge_imbalance"]
        self.assertEqual(len(imb_fb), 1)
        self.assertEqual(imb_fb[0]["severity"], WARNING)
        self.assertIn("xyz_io_nomid", imb_fb[0]["message"])

        # 2. 3-state HaltState: risk_flatten_allowed -> WARNING; uncertain_fail_closed -> CRITICAL (distinct keys!).
        risk_halt = evaluate(
            st_active,
            pb_summary({
                "confirmed_position": 0.0,
                "unhedged_residual_usd": 0.0,
                "halt_state": "risk_flatten_allowed",
                "defense_regime": "halt",
            }),
            NOW,
        )
        risk_pairs = [(a["key"], a["severity"]) for a in risk_halt if a["key"] != "pair_basis_quote_scope"]
        self.assertEqual(risk_pairs, [("pair_basis_halt_risk_flatten", WARNING)])

        unc_halt = evaluate(
            st_active,
            pb_summary({
                "confirmed_position": 0.0,
                "unhedged_residual_usd": 0.0,
                "halt_state": "uncertain_fail_closed",
                "defense_regime": "halt",
            }),
            NOW,
        )
        unc_pairs = [(a["key"], a["severity"]) for a in unc_halt if a["key"] != "pair_basis_quote_scope"]
        self.assertEqual(unc_pairs, [("pair_basis_halt_uncertain", CRITICAL)])

        # 3. Orphan unwind surge (WARN >= 3, CRIT >= 10 or recent >= 5) + step_size drift warning.
        surge_warn = evaluate(
            st_active,
            pb_summary(
                {
                    "confirmed_position": 0.0,
                    "unhedged_residual_usd": 0.0,
                    "halt_state": "running",
                    "defense_regime": "normal",
                    "orders_rejected": 4,
                    "step_size_drift_count": 1,
                    "step_size_drift_warning": "arcus_xyz_wdc:primary 0.001->0.0000001",
                },
                cycles={"recent_orphan_unwinds": 3, "orphan_unwind_cycles": 4},
            ),
            NOW,
        )
        surge_map = {a["key"]: a for a in surge_warn}
        self.assertEqual(surge_map["pair_basis_orphan_unwind_surge"]["severity"], WARNING)
        self.assertEqual(surge_map["pair_basis_step_size_drift"]["severity"], WARNING)
        self.assertIn("arcus_xyz_wdc:primary", surge_map["pair_basis_step_size_drift"]["message"])

        surge_crit = evaluate(
            st_active,
            pb_summary(
                {
                    "confirmed_position": 0.0,
                    "unhedged_residual_usd": 0.0,
                    "halt_state": "running",
                    "defense_regime": "normal",
                    "orders_rejected": 6,
                },
                cycles={"recent_orphan_unwinds": 5, "orphan_unwind_cycles": 6},
            ),
            NOW,
        )
        self.assertEqual(
            {a["key"]: a["severity"] for a in surge_crit}.get("pair_basis_orphan_unwind_surge"),
            CRITICAL,
        )

        # 4. Alerter.webhook_health tracks failures and recovery without ever leaking secret URL tokens.
        secret_url = "https://hooks.example.invalid/services/SUPER_SECRET_TOKEN_999"
        disabled_alerter = Alerter("")
        self.assertEqual(disabled_alerter.webhook_health()["state"], "disabled")
        self.assertIsNone(disabled_alerter.webhook_health()["target"])

        should_fail = [True]
        now_clock = [1000.0]

        def flaky_post(_url, _body):
            if should_fail[0]:
                raise HTTPError(secret_url, 502, "Bad Gateway", Message(), None)

        alerter = Alerter(secret_url, post=flaky_post, clock=lambda: now_clock[0])
        h0 = alerter.webhook_health()
        self.assertEqual(h0["state"], "idle")
        self.assertEqual(h0["target"], "https://hooks.example.invalid")
        self.assertNotIn("SUPER_SECRET_TOKEN_999", json.dumps(h0))

        alerter.update(unc_halt)
        h1 = alerter.webhook_health()
        self.assertEqual(h1["state"], "error")
        self.assertEqual(h1["consecutive_failures"], 1)
        self.assertEqual(h1["failure_count"], 1)
        self.assertEqual(h1["last_error"], "HTTP 502")
        self.assertEqual(h1["last_attempt_ms"], 1_000_000)
        self.assertEqual(h1["last_failure_ms"], 1_000_000)
        self.assertIsNone(h1["last_success_ms"])
        self.assertNotIn("SUPER_SECRET_TOKEN_999", json.dumps(h1))

        should_fail[0] = False
        now_clock[0] = 1005.0
        alerter.update(unc_halt)
        h2 = alerter.webhook_health()
        self.assertEqual(h2["state"], "ok")
        self.assertEqual(h2["consecutive_failures"], 0)
        self.assertEqual(h2["success_count"], 1)
        self.assertEqual(h2["failure_count"], 1)
        self.assertIsNone(h2["last_error"])
        self.assertEqual(h2["last_success_ms"], 1_005_000)


if __name__ == "__main__":
    unittest.main()
