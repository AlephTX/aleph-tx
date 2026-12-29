import json
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock

if __package__:
    from .alerts import evaluate
    from .monitor import Handler
    from .telemetry_store import SCHEMA, TelemetryStore
else:
    from alerts import evaluate
    from monitor import Handler
    from telemetry_store import SCHEMA, TelemetryStore


class BasisTelemetryTest(unittest.TestCase):
    def test_lighter_queue_counters_are_per_stop_not_trade_counts_and_survive_replay(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "telemetry.sqlite3"
            gaps = {"pending_orders": 2, "expired_orders": 3, "queue_overflow_attempts": 5,
                    "conflicting_orders": 1}
            zero = dict.fromkeys(gaps, 0)
            routes = ("arcus_lighter_basis", "trade_xyz_lighter_basis", "entropy_lighter_basis")
            for route in routes:
                rows = [
                    {"type": "session", "session_id": route, "ts_ms": 100, "exchange": route,
                     "network": "Testnet", "hedge_account": "42", "hedge_market_id": "9"},
                    {"type": "stopped", "ts_ms": 105, "session_id": "other", "lighter_fill_gaps": zero},
                    {"type": "stopped", "ts_ms": 110, "lighter_fill_gaps": {**gaps, "unexpected": "ignore"}},
                    {"type": "stopped", "ts_ms": 120, "lighter_fill_gaps": zero},
                ]
                (root / f"{route}.jsonl").write_text("\n".join(map(json.dumps, rows)) + "\n", encoding="utf-8")
            store = TelemetryStore(path, root)
            store.ingest()
            store.db.execute("UPDATE ingest_offsets SET offset=0")
            store.ingest()
            store.db.close()
            for db in (path, ":memory:"):
                store = TelemetryStore(db, root)
                self.addCleanup(store.db.close)
                store.ingest()
                handler = object.__new__(Handler)
                handler.server = Mock(store=store)
                for route in routes:
                    page = handler.api("/api/basis_fills", {"session": route})
                    assert isinstance(page, dict)
                    session = store.summary(200, route)["session"]
                    self.assertEqual(session["stopped_ms"], 110)
                    self.assertNotIn("lighter_pending_orders", session)
                    self.assertEqual(session["basis_fill_coverage"], page["coverage"])
                    self.assertEqual(page["fills"], [])
                    self.assertNotIn("lighter_fill_gaps", page["coverage"]["primary"])
                    hedge = page["coverage"]["hedge"]
                    self.assertEqual(hedge["lighter_fill_gaps"], gaps)
                    self.assertEqual((hedge["observed_count"], hedge["conflicted_count"]), (0, 0))
                    self.assertEqual(hedge["coverage"], "partial")
                    self.assertIsNone(session["combined_pnl"])

    def test_lighter_queue_unknown_is_distinct_from_zero_after_upgrade_and_invalid_input(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "legacy.sqlite3"
            old = sqlite3.connect(path)
            old.executescript(SCHEMA)
            old.execute("INSERT INTO sessions(session_id,exchange,started_ms,last_ms,stopped_ms)"
                        " VALUES ('old','arcus_lighter_basis',100,110,110)")
            old.commit()
            old.close()
            store = TelemetryStore(path, root)
            self.addCleanup(store.db.close)
            self.assertIsNone(store.basis_fills("old")["coverage"]["hedge"]["lighter_fill_gaps"])
            zero = {"pending_orders": 0, "expired_orders": 0, "queue_overflow_attempts": 0,
                    "conflicting_orders": 0}
            malformed = [None, [], {"pending_orders": 0}]
            malformed.extend({**zero, "pending_orders": bad} for bad in (-1, 1.5, True, "1", 2**53))
            for i, counts in enumerate([zero, *malformed]):
                sid = f"test-{i}"
                rows = [
                    {"type": "session", "session_id": sid, "exchange": "entropy_lighter_basis", "ts_ms": 100},
                    {"type": "stopped", "ts_ms": 120, "lighter_fill_gaps": counts},
                ]
                (root / f"{sid}.jsonl").write_text("\n".join(map(json.dumps, rows)) + "\n", encoding="utf-8")
            store.ingest()
            self.assertEqual(store.basis_fills("test-0")["coverage"]["hedge"]["lighter_fill_gaps"], zero)
            for i in range(1, len(malformed) + 1):
                self.assertIsNone(store.basis_fills(f"test-{i}")["coverage"]["hedge"]["lighter_fill_gaps"])

    def test_owned_trades_are_idempotent_partial_evidence_with_currency_and_stable_paging(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "synthetic-a.jsonl"
            sid = path.stem
            header = {"type": "session", "session_id": sid, "ts_ms": 100, "network": "Testnet",
                      "exchange": "arcus_lighter_basis", "primary_account_id": "0", "primary_market_id": "8",
                      "hedge_account": "42", "hedge_market_id": "9"}
            fill = {"type": "basis_fill", "session_id": sid, "ts_ms": 200, "exchange_ts_ms": 150,
                    "leg": "primary", "venue": "arcus", "account_id": "0", "market_id": "8",
                    "evidence_source": "arcus_order_fills", "order_id": "0x001f", "trade_id": "00001",
                    "client_order_id": "session-owned-01", "side": "buy", "price": "12.5", "size": "2",
                    "quote_asset": "USD", "fee_asset": "USD", "fee_usd": "-0.2", "fee_amount": "-0.2",
                    "fee_source": "reported"}
            other = {**fill, "trade_id": "00002", "fee_asset": "USDC", "quote_asset": "USDC",
                     "fee_amount": "0.50000000000000000001", "price": "12.50000000000000000001"}
            missing = {**fill, "trade_id": "00003", "fee_usd": None, "fee_amount": None}
            invalid = [{**fill, "trade_id": "rejected", **patch} for patch in (
                {"session_id": "foreign"}, {"account_id": "1"}, {"market_id": "9"}, {"account_id": "00"},
                {"leg": "hedge"}, {"venue": "lighter"}, {"evidence_source": "submit_ack"}, {"order_id": ""},
                {"trade_id": 123}, {"size": False}, {"price": "nan"})]
            path.write_text("\n".join(map(json.dumps, (header, *invalid, fill, other, missing, fill))) + "\n")
            store = TelemetryStore(":memory:", root)
            self.addCleanup(store.db.close)
            store.ingest()
            with path.open("a") as stream:
                stream.write(json.dumps(other) + "\n")
            store.ingest()
            first = store.basis_fills(sid, limit=2)
            self.assertEqual([r["trade_id"] for r in first["fills"]], ["00003", "00002"])
            self.assertIsNone(first["fills"][0]["fee_amount"])
            self.assertIsNone(first["fills"][0]["fee_usd"])
            self.assertEqual((first["fills"][1]["fee_amount"], first["fills"][1]["fee_usd"]),
                             ("0.50000000000000000001", None))
            self.assertEqual(first["fills"][1]["notional"], "25.00000000000000000002")
            second = store.basis_fills(sid, before_offset=first["fills"][-1]["offset"])
            self.assertEqual([(r["trade_id"], r["fee_usd"], r["exchange_ts_ms"]) for r in second["fills"]],
                             [("00001", "-0.2", 150)])
            self.assertEqual(first["coverage"]["primary"], {"coverage": "partial", "observed_count": 3,
                             "conflicted_count": 0, "history_recheck_pending": False,
                             "observed_notional_usd_exact": "50", "observed_fees_usd_exact": "-0.2",
                             "usd_count": 2, "observed_notional_usd": 50.0, "usd_fee_count": 1,
                             "observed_fees_usd": -0.2})
            self.assertEqual(first["coverage"]["hedge"]["coverage"], "partial")
            summary = store.summary(300, sid)
            self.assertEqual(summary["session"]["basis_fill_coverage"], first["coverage"])
            self.assertIn("arcus_fill_ledger_incomplete", summary["session"]["valuation"]["missing"])
            self.assertIn("lighter_hedge_fill_ledger_incomplete", summary["session"]["valuation"]["missing"])
            self.assertIsNone(summary["windows"]["all"]["volume"])
            self.assertIsNone(summary["session"]["combined_pnl"])
            handler = object.__new__(Handler)
            handler.server = Mock(store=store)
            self.assertEqual(handler.api("/api/basis_fills", {"session": sid, "limit": "2"}), first)
            cursor = str(first["fills"][-1]["offset"])
            self.assertEqual(handler.api("/api/basis_fills", {"session": sid, "before_offset": cursor}), second)

            # A compatible redelivery may supply a previously unknown, explicit zero.
            with path.open("a") as stream:
                stream.write(json.dumps({**missing, "fee_amount": 0, "fee_usd": 0}) + "\n")
            store.ingest()
            updated = store.basis_fills(sid)["coverage"]["primary"]
            self.assertEqual((updated["observed_count"], updated["usd_fee_count"], updated["observed_fees_usd"]),
                             (3, 2, -0.2))

            # Verified Lighter hedge WS fills preserve estimated rate_derived fees without populating reported fee_usd.
            hedge_fill = {"type": "basis_fill", "session_id": sid, "ts_ms": 250, "exchange_ts_ms": 240,
                          "leg": "hedge", "venue": "lighter", "account_id": "42", "market_id": "9",
                          "evidence_source": "lighter_ws_fills", "order_id": "tx-hedge-1", "trade_id": "701",
                          "client_order_id": "h-001", "side": "sell", "price": "12.5", "size": "2",
                          "quote_asset": "USD", "fee_asset": "USD", "fee_usd": "0.005", "fee_amount": "0.005",
                          "fee_source": "rate_derived"}
            with path.open("a") as stream:
                stream.write(json.dumps(hedge_fill) + "\n")
                stream.write(json.dumps(hedge_fill) + "\n")
                stream.write(json.dumps({**hedge_fill, "trade_id": "rejected", "market_id": "8"}) + "\n")
            store.ingest()
            hedge_view = store.basis_fills(sid)
            self.assertEqual(hedge_view["fills"][0]["trade_id"], "701")
            self.assertEqual(hedge_view["fills"][0]["fee_amount"], "0.005")
            self.assertIsNone(hedge_view["fills"][0]["fee_usd"])
            self.assertEqual(hedge_view["coverage"]["hedge"], {
                "coverage": "partial", "observed_count": 1, "usd_count": 1,
                "conflicted_count": 0, "history_recheck_pending": False,
                "observed_notional_usd_exact": "25", "observed_fees_usd_exact": None,
                "observed_notional_usd": 25.0, "usd_fee_count": 0, "observed_fees_usd": None,
            })

            routes = ("arcus_lighter_basis", "trade_xyz_lighter_basis", "entropy_lighter_basis")
            for route in routes:
                rows = [{**header, "session_id": route, "exchange": route}, fill]
                if route != "arcus_lighter_basis":
                    rows.append({**fill, "session_id": route})
                (root / f"{route}.jsonl").write_text("\n".join(map(json.dumps, rows)) + "\n")
            store.ingest()
            for route in routes:
                self.assertEqual(store.basis_fills(route)["fills"], [])
                if route != "arcus_lighter_basis":
                    with (root / f"{route}.jsonl").open("a") as stream:
                        stream.write(json.dumps({**hedge_fill, "session_id": route,
                                                 "trade_id": str(702 + routes.index(route))}) + "\n")
            store.ingest()
            for route in ("trade_xyz_lighter_basis", "entropy_lighter_basis"):
                view = store.basis_fills(route)
                self.assertEqual(view["coverage"]["primary"]["coverage"], "unavailable")
                self.assertEqual(view["coverage"]["hedge"]["coverage"], "partial")
                self.assertEqual(len(view["fills"]), 1)
                self.assertEqual((view["fills"][0]["fee_source"], view["fills"][0]["fee_usd"]),
                                 ("rate_derived", None))
            with self.assertRaises(ValueError):
                store.basis_fills(None)
            with path.open("a") as stream:
                stream.write(json.dumps({"type": "stopped", "ts_ms": 300}) + "\n")
            store.ingest()
            self.assertEqual(store.prune_expired(1, 100_000_000)["basis_fills"], 4)
            self.assertEqual(store.db.execute("SELECT count(*) FROM basis_fills").fetchone()[0], 2)

    def test_route_owner_and_account_observations_survive_ingestion_without_creating_trades(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            units = {"arcus_lighter_basis": "aleph-tx-arcus-core-mu", "trade_xyz_lighter_basis": "aleph-tx-xyz-lighter"}
            store = TelemetryStore(":memory:", root)
            self.addCleanup(store.db.close)
            session = {"type": "session", "ts_ms": 1000, "hedge_account": "42", "symbol": "SYNTH"}
            observation = {"type": "basis_snapshot", "ts_ms": 9000, "observed_ms": 2000, "exchange_position": 2,
                           "hedge_exchange_position": -2, "confirmed_position": 0, "primary_equity": 100,
                           "hedge_equity": 40, "equity": 140, "session_start_equity": 150}
            for route in (*units, "entropy_lighter_basis"):
                metadata = {**session, "exchange": route, "systemd_unit": units.get(route)}
                (root / f"{route}.jsonl").write_text("\n".join(map(json.dumps, (metadata, observation))) + "\n")
            # A newer interactive run of the same route cannot claim a systemd session.
            (root / "interactive.jsonl").write_text(json.dumps(
                {**session, "ts_ms": 3000, "exchange": "trade_xyz_lighter_basis", "systemd_unit": None}) + "\n")
            store.ingest()
            summaries = store.unit_summaries(4000)
            self.assertNotIn("aleph-tx-live", summaries)
            for route, unit in units.items():
                self.assertEqual(summaries[unit]["session"]["session_id"], route)
            self.assertEqual(summaries["aleph-tx-xyz-lighter"]["telemetry_status"], "ok")
            for route in (*units, "entropy_lighter_basis"):
                summary = store.summary(4000, route)
                s, snap = summary["session"], summary["snapshot"]
                self.assertEqual((snap["ts_ms"], s["last_ms"]), (2000, 2000))
                self.assertEqual((s["position"], s["hedge_position"], s["equity_change"]), (2, -2, -10))
                self.assertEqual((snap["primary_equity"], snap["hedge_equity"]), (100, 40))
                for field in ("fills", "volume", "hedge_volume", "hedge_fills", "net_pnl", "hedge_net_pnl",
                              "combined_pnl", "open_orders"):
                    self.assertIsNone(s[field], field)
                self.assertIn("lighter_hedge_fill_ledger", s["valuation"]["missing"])
                self.assertIsNone(summary["windows"]["all"]["fills"])
                self.assertTrue(store.pnl_series(session_id=route)["window_ledger_missing"])

            visible_unit = "aleph-tx-xyz-lighter"
            status = {"services": {visible_unit: {"ActiveState": "active"}}}
            self.assertEqual(evaluate(status, {"unit_sessions": summaries}, 4000), [])
            owned = root / "trade_xyz_lighter_basis.jsonl"
            with owned.open("a") as stream:
                stream.write(json.dumps({**observation, "observed_ms": 5000, "ts_ms": 9999, "equity": None,
                                         "hedge_equity": None, "hedge_exchange_position": 0, "confirmed_position": 2})
                             + "\n")
            store.ingest()
            new = store.summary(6000, "trade_xyz_lighter_basis")
            self.assertIsNone(new["session"]["equity_change"])
            self.assertIsNone(new["snapshot"]["hedge_equity"])
            self.assertEqual([a["key"] for a in evaluate(status, store.alert_summary(6000), 6000)],
                             ["xyz_lighter_hedge_imbalance"])
            with owned.open("a") as stream:
                stream.write('{"type":"stopped","ts_ms":7000}\n')
            store.ingest()
            self.assertEqual([a["key"] for a in evaluate(status, store.alert_summary(8000), 8000)],
                             ["telemetry_session_missing_aleph-tx-xyz-lighter"])

    def test_paired_equity_preserves_drawdown_alert_only_while_fresh(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            day_start = 1_763_164_800_000
            store = TelemetryStore(":memory:", root)
            self.addCleanup(store.db.close)
            live = {"type": "session", "ts_ms": day_start + 1_000, "hedge_account": "42",
                    "symbol": "NVDA", "exchange": "trade_xyz_lighter_basis",
                    "systemd_unit": "aleph-tx-xyz-lighter"}
            pair = {"type": "basis_snapshot", "ts_ms": day_start + 10_000, "observed_ms": day_start + 10_000,
                    "exchange_position": 1, "hedge_exchange_position": -1, "confirmed_position": 0,
                    "primary_equity": 90, "hedge_equity": 45, "equity": 135, "session_start_equity": 150,
                    "daily_loss_day_start_ms": day_start, "daily_loss_start_equity": 150,
                    "daily_loss_limit_pct": 0.1}
            null_eq = {**pair, "observed_ms": day_start + 50_000, "ts_ms": day_start + 50_000,
                       "equity": None, "hedge_equity": None}
            (root / "live.jsonl").write_text("\n".join(map(json.dumps, (live, pair, null_eq))) + "\n")
            store.ingest()
            # 40s after pair: summary carries honest equity=None while attaching paired_equity for drawdown alert.
            at_50s = day_start + 55_000
            alert_payload = store.alert_summary(now_ms=at_50s)
            xyz_snap = alert_payload["unit_sessions"]["aleph-tx-xyz-lighter"]["snapshot"]
            self.assertIsNone(xyz_snap["equity"])
            self.assertEqual(xyz_snap["paired_equity"], 135)
            status = {"services": {"aleph-tx-xyz-lighter": {"ActiveState": "active"}}}
            keys_at_50s = [a["key"] for a in evaluate(status, alert_payload, at_50s)]
            self.assertIn("xyz_lighter_drawdown", keys_at_50s)
            for patch in ({"paired_daily_loss_day_start_ms": None}, {"paired_equity_ts_ms": day_start - 1}):
                altered = dict(xyz_snap, **patch)
                unit = {**alert_payload["unit_sessions"]["aleph-tx-xyz-lighter"], "snapshot": altered}
                evidence = {"unit_sessions": {"aleph-tx-xyz-lighter": unit}}
                self.assertNotIn("xyz_lighter_drawdown", [a["key"] for a in evaluate(status, evidence, at_50s)])
            # Past 120s paired freshness: paired_equity is omitted and drawdown no longer fires on stale equity.
            at_stale = day_start + 150_000
            stale_payload = store.alert_summary(now_ms=at_stale)
            self.assertNotIn("paired_equity", stale_payload["unit_sessions"]["aleph-tx-xyz-lighter"]["snapshot"])
            self.assertNotIn("xyz_lighter_drawdown", [a["key"] for a in evaluate(status, stale_payload, at_stale)])

    def test_only_a_proven_end_bounds_an_unstopped_sessions_missing_ledger(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            day = 86_400_000
            today = day * 20_000
            store = TelemetryStore(":memory:", root)
            self.addCleanup(store.db.close)

            def write(sid, *records):
                (root / f"{sid}.jsonl").write_text("\n".join(map(json.dumps, records)) + "\n")
                store.ingest()

            old = {"type": "session", "ts_ms": today - 3 * day, "exchange": "arcus_lighter_basis",
                   "systemd_unit": "aleph-tx-arcus-core-mu", "hedge_account": "42"}
            next_time = today - 2 * day
            end = {"type": "stopped", "ts_ms": next_time + 2000}
            write("unclosed", old)
            trade = {"type": "order", "kind": "filled", "side": "buy", "fill_price": 100, "fill_size": 1,
                     "trade_id": 1, "client_order_id": 1, "ts_ms": today + 1000, "fee_source": "explicit_zero"}
            write("legacy", {"type": "session", "ts_ms": today + 500, "exchange": "lighter"}, trade,
                  {**trade, "side": "sell", "trade_id": 2, "client_order_id": 2,
                   "fill_price": 101.25, "ts_ms": today + 2000})
            now = today + 400_000
            scoped = store.summary(now, "legacy")["windows"]["today"]
            self.assertEqual((scoped["fills"], scoped["net_pnl"]), (2, 1.25))
            for sid, override in (("interactive", {"systemd_unit": None}),
                                  ("foreign-unit", {"systemd_unit": "aleph-tx-xyz-lighter"}),
                                  ("foreign-route", {"exchange": "trade_xyz_lighter_basis"})):
                write(sid, {**old, "ts_ms": next_time, **override}, end)
            self.assertIsNone(store.summary(now)["windows"]["today"]["fills"])
            self.assertTrue(store.pnl_series(since_ms=today)["window_ledger_missing"])
            store.prune_expired(1, now)
            self.assertIsNotNone(store.session("unclosed"))

            write("verified-restart", {**old, "ts_ms": next_time}, end)
            # A quarantined header is not evidence that the previous runner stopped.
            store.db.execute("INSERT INTO held_history VALUES ('verified-restart')")
            self.assertTrue(store.pnl_series(since_ms=today)["window_ledger_missing"])
            self.assertIsNone(store.summary(now)["windows"]["today"]["net_pnl"])
            store.prune_expired(1, now)
            self.assertIsNotNone(store.session("unclosed"))
            store.db.execute("DELETE FROM held_history WHERE session_id='verified-restart'")
            known = store.summary(now)["windows"]["today"]
            self.assertEqual((known["fills"], known["net_pnl"]), (2, 1.25))
            series = store.pnl_series(since_ms=today)
            self.assertFalse(series["window_ledger_missing"])
            self.assertTrue(series["cumulative_ledger_missing"])

            # A later delivery of the same trade proves that the old writer was still active after the restart.
            report = {"type": "basis_fill", "session_id": "overlap", "ts_ms": old["ts_ms"] + 100,
                      "market_id": "8", "account_id": "7", "leg": "primary", "venue": "arcus",
                      "evidence_source": "arcus_order_fills", "order_id": "o1", "trade_id": "t1",
                      "size": "2", "price": "10", "side": "buy", "quote_asset": "USD"}
            write("overlap", {**old, "session_id": "overlap", "network": "Testnet", "primary_account_id": "7",
                              "primary_market_id": "8"}, report, {**report, "ts_ms": next_time + 1000})
            self.assertIsNone(store.summary(now, "overlap")["windows"]["today"]["fills"])
            write("old-interactive", {**old, "systemd_unit": None})
            write("old-interactive-restart", {**old, "systemd_unit": None, "ts_ms": next_time}, end)
            self.assertIsNone(store.summary(now)["windows"]["today"]["net_pnl"])
            write("verified-restart-later", {**old, "ts_ms": next_time + 5_000}, end)
            store.prune_expired(1, now)
            self.assertIsNotNone(store.session("old-interactive"))
            self.assertIsNotNone(store.session("overlap"))
            self.assertIsNone(store.session("unclosed"))

    def test_phantom_basis_snapshot_stopped_negative_zero_and_paired_primary_equity(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            (root / "mismatched.jsonl").write_text("\n".join([
                json.dumps({"type": "session", "session_id": "real-id", "ts_ms": 1000,
                            "exchange": "arcus_lighter_basis", "primary_account_id": 7}),
                json.dumps({"type": "basis_snapshot", "ts_ms": 2000, "observed_ms": 2000, "equity": 50.0}),
                json.dumps({"type": "stopped", "ts_ms": 2500}),
            ]) + "\n", encoding="utf-8")
            (root / "valid.jsonl").write_text("\n".join([
                json.dumps({"type": "session", "session_id": "valid", "ts_ms": 1000, "network": "Testnet",
                            "exchange": "arcus_lighter_basis", "systemd_unit": "aleph-tx-arcus-core-mu",
                            "primary_account_id": "7", "primary_market_id": "8"}),
                json.dumps({"type": "basis_fill", "session_id": "valid", "ts_ms": 1100, "market_id": "8",
                            "account_id": "7", "leg": "primary", "venue": "arcus",
                            "evidence_source": "arcus_order_fills", "order_id": "o1", "trade_id": "t1",
                            "size": "1", "price": "10", "side": "buy", "quote_asset": "USD",
                            "fee_amount": "-0.00", "fee_asset": "USD", "fee_source": "missing"}),
                json.dumps({"type": "basis_fill", "session_id": "valid", "ts_ms": 1200, "market_id": "8",
                            "account_id": "7", "leg": "primary", "venue": "arcus",
                            "evidence_source": "arcus_order_fills", "order_id": "o1", "trade_id": "t1",
                            "size": "1", "price": "10", "side": "buy", "quote_asset": "USD",
                            "fee_amount": "0", "fee_asset": "USD", "fee_usd": "0", "fee_source": "reported"}),
                json.dumps({"type": "basis_snapshot", "ts_ms": 5000, "observed_ms": 5000, "equity": 100.0,
                            "primary_equity": 60.0, "hedge_equity": 40.0}),
                json.dumps({"type": "basis_snapshot", "ts_ms": 6000, "observed_ms": 6000, "equity": None,
                            "primary_equity": 65.0, "hedge_equity": None}),
            ]) + "\n", encoding="utf-8")
            store = TelemetryStore(str(root / "telemetry.sqlite3"), str(root))
            store.ingest()
            self.assertIsNone(store.session("mismatched"))
            fills = store.basis_fills("valid", limit=10)["fills"]
            self.assertEqual((fills[0]["fee_amount"], fills[0]["fee_usd"]), ("0", "0"))
            summary = store.summary(7000, "valid")
            self.assertEqual(summary["snapshot"]["paired_equity"], 100.0)
            self.assertEqual(summary["snapshot"]["paired_primary_equity"], 60.0)
            self.assertEqual(summary["snapshot"]["paired_hedge_equity"], 40.0)

    def test_basis_fill_fee_source_preserves_rate_derived_invariants(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            store = TelemetryStore(":memory:", root)
            self.addCleanup(store.db.close)
            session = {"type": "session", "session_id": "s1", "ts_ms": 1000, "network": "Mainnet",
                       "exchange": "arcus_lighter_basis", "hedge_account": "42", "hedge_market_id": "9"}
            base = {"type": "basis_fill", "session_id": "s1", "leg": "hedge", "venue": "lighter",
                    "evidence_source": "lighter_ws_fills", "account_id": "42", "market_id": "9",
                    "order_id": "tx-1", "side": "sell", "price": "10", "size": "2",
                    "quote_asset": "USD", "fee_asset": "USD", "fee_usd": None}
            rows = [
                session,
                # Claims rate_derived without a derived fee_amount -> stored as unknown.
                {**base, "ts_ms": 1100, "trade_id": "t-no-amt", "fee_amount": None, "fee_asset": None,
                 "fee_source": "rate_derived"},
                # Existing rate_derived fill keeps its fee_source on late missing redelivery.
                {**base, "ts_ms": 1200, "trade_id": "t-keep-rate", "fee_amount": "0.005", "fee_source": "rate_derived"},
                {**base, "ts_ms": 1300, "trade_id": "t-keep-rate", "fee_amount": None, "fee_asset": None,
                 "fee_source": "missing"},
                # Starts missing with None, then receives derived fee_amount -> upgrades to rate_derived.
                {**base, "ts_ms": 1400, "trade_id": "t-upgrade", "fee_amount": None, "fee_asset": None,
                 "fee_source": "missing"},
                {**base, "ts_ms": 1500, "trade_id": "t-upgrade", "fee_amount": "0.004", "fee_source": "rate_derived"},
                # Unknown upgrades to rate_derived or missing cleanly regardless of arrival order.
                {**base, "ts_ms": 1600, "trade_id": "t-unk-rate", "fee_amount": "0.005", "fee_source": "unknown"},
                {**base, "ts_ms": 1700, "trade_id": "t-unk-rate", "fee_amount": "0.005", "fee_source": "rate_derived"},
                {**base, "ts_ms": 1800, "trade_id": "t-unk-miss", "fee_amount": None, "fee_asset": None,
                 "fee_source": "unknown"},
                {**base, "ts_ms": 1900, "trade_id": "t-unk-miss", "fee_amount": None, "fee_asset": None,
                 "fee_source": "missing"},
                # Non-arcus_order_fills (lighter_ws_fills) cannot claim reported fee_usd.
                {**base, "ts_ms": 2000, "trade_id": "t-ws-reported", "fee_amount": "0.005", "fee_usd": "0.005",
                 "fee_source": "reported"},
            ]
            (root / "s1.jsonl").write_text("\n".join(map(json.dumps, rows)) + "\n", encoding="utf-8")
            store.ingest()
            res = store.basis_fills("s1", limit=10)
            by_tid = {row["trade_id"]: row for row in res["fills"]}
            self.assertEqual(by_tid["t-no-amt"]["fee_source"], "unknown")
            self.assertEqual((by_tid["t-keep-rate"]["fee_amount"], by_tid["t-keep-rate"]["fee_source"]),
                             ("0.005", "rate_derived"))
            self.assertEqual((by_tid["t-upgrade"]["fee_amount"], by_tid["t-upgrade"]["fee_source"],
                              by_tid["t-upgrade"]["fee_usd"]),
                             ("0.004", "rate_derived", None))
            self.assertEqual((by_tid["t-unk-rate"]["fee_amount"], by_tid["t-unk-rate"]["fee_source"],
                              by_tid["t-unk-rate"]["fee_usd"]),
                             ("0.005", "rate_derived", None))
            self.assertEqual(by_tid["t-unk-miss"]["fee_source"], "missing")
            self.assertEqual((by_tid["t-ws-reported"]["fee_amount"], by_tid["t-ws-reported"]["fee_usd"],
                              by_tid["t-ws-reported"]["fee_source"]),
                             ("0.005", None, "unknown"))
            cov = res["coverage"]["hedge"]
            self.assertEqual((cov["usd_fee_count"], cov["observed_fees_usd"]), (0, None))

    def test_hl_primary_fills_require_canonical_hex_and_preserve_native_fee_tokens(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            store = TelemetryStore(":memory:", root)
            self.addCleanup(store.db.close)
            acct = "0xabcdef0123456789abcdef0123456789abcdef01"
            for route, venue in (
                ("entropy_lighter_basis", "entropy"),
                ("trade_xyz_lighter_basis", "trade_xyz"),
            ):
                bad_sid = f"{route}-bad"
                bad_rows = [
                    {"type": "session", "session_id": bad_sid, "ts_ms": 1000, "network": "Mainnet",
                     "exchange": route, "primary_account_id": acct.upper(), "primary_market_id": "110001"},
                    {"type": "basis_fill", "session_id": bad_sid, "ts_ms": 1100, "leg": "primary", "venue": venue,
                     "evidence_source": "hl_user_fills", "account_id": acct.upper(), "market_id": "110001",
                     "order_id": "501", "trade_id": "10", "side": "buy", "price": "100", "size": "1",
                     "quote_asset": None, "fee_amount": "-0.015", "fee_asset": "USDC", "fee_source": "unknown"},
                ]
                (root / f"{bad_sid}.jsonl").write_text("\n".join(map(json.dumps, bad_rows)) + "\n")
                good_sid = f"{route}-ok"
                good_rows = [
                    {"type": "session", "session_id": good_sid, "ts_ms": 1000, "network": "Mainnet",
                     "exchange": route, "primary_account_id": acct, "primary_market_id": "110001",
                     "hedge_account": "42", "hedge_market_id": "37"},
                    {"type": "basis_fill", "session_id": good_sid, "ts_ms": 1200, "exchange_ts_ms": 1150,
                     "leg": "primary", "venue": venue, "evidence_source": "hl_user_fills", "account_id": acct,
                     "market_id": "110001", "order_id": "502", "trade_id": "21", "client_order_id": "0x02",
                     "side": "buy", "price": "100.25", "size": "0.6", "quote_asset": None,
                     "fee_amount": "-0.015", "fee_asset": "USDC", "fee_usd": "0.015", "fee_source": "reported"},
                ]
                (root / f"{good_sid}.jsonl").write_text("\n".join(map(json.dumps, good_rows)) + "\n")
            store.ingest()
            for route, venue, label in (
                ("entropy_lighter_basis", "entropy", "entropy_fill_ledger"),
                ("trade_xyz_lighter_basis", "trade_xyz", "trade_xyz_fill_ledger"),
            ):
                bad_view = store.basis_fills(f"{route}-bad", limit=10)
                self.assertEqual(bad_view["fills"], [])
                self.assertEqual(bad_view["coverage"]["primary"]["coverage"], "unavailable")
                self.assertIn(label, store.summary(2000, f"{route}-bad")["session"]["valuation"]["missing"])
                good_view = store.basis_fills(f"{route}-ok", limit=10)
                self.assertEqual(good_view["coverage"]["primary"], {
                    "coverage": "partial", "observed_count": 1, "usd_count": 0,
                    "conflicted_count": 0, "history_recheck_pending": False,
                    "observed_notional_usd_exact": None, "observed_fees_usd_exact": None,
                    "observed_notional_usd": None, "usd_fee_count": 0, "observed_fees_usd": None,
                })
                fill = good_view["fills"][0]
                self.assertEqual((fill["venue"], fill["evidence_source"], fill["quote_asset"],
                                  fill["fee_amount"], fill["fee_asset"], fill["fee_usd"], fill["fee_source"]),
                                 (venue, "hl_user_fills", None, "-0.015", "USDC", None, "unknown"))
                missing = store.summary(2000, f"{route}-ok")["session"]["valuation"]["missing"]
                self.assertIn(f"{label}_incomplete", missing)
