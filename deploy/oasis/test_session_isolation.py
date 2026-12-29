"""Synthetic replay checks for network and simulated order isolation."""

import json
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .telemetry_store import TelemetryStore
else:
    from telemetry_store import TelemetryStore


class SessionIsolationTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.store = TelemetryStore(":memory:", self.root)
        self.addCleanup(self.store.db.close)

    def write(self, sid, *rows):
        (self.root / f"{sid}.jsonl").write_text(
            "".join(json.dumps(dict(row, session_id=sid)) + "\n" for row in rows), encoding="utf-8")
        self.store.ingest()

    def inventory(self, sid, exchange, network, start, profit):
        # Inject a complete trade pair even for shadow to verify that historical
        # order rows cannot contaminate either book overlays or performance.
        self.write(
            sid,
            {"type": "session", "exchange": exchange, "network": network, "account": 0, "ts_ms": start},
            {"type": "order", "kind": "created", "side": "buy", "client_order_id": 3,
             "price": 99, "size": 1, "ts_ms": start + 1},
            {"type": "order", "kind": "filled", "side": "buy", "client_order_id": 1, "trade_id": 1,
             "fill_price": 100, "fill_size": 1, "fee_source": "explicit_zero", "ts_ms": start + 2},
            {"type": "order", "kind": "filled", "side": "sell", "client_order_id": 2, "trade_id": 2,
             "fill_price": 100 + profit, "fill_size": 1, "fee_source": "explicit_zero", "ts_ms": start + 3},
            {"type": "hedge_fill", "client_order_id": "h", "side": "sell", "price": 101,
             "size": 1, "price_source": "fill", "ts_ms": start + 4},
            {"type": "snapshot", "equity": 200, "available_balance": 100, "exchange_position": 0,
             "quote_position": 1, "active_orders": 1, "orders_placed": 3, "orders_rejected": 1, "fill_count": 2,
             "mid": 101, "spread_bps": 1, "defense_regime": "normal", "dropped": 2, "ts_ms": start + 5},
        )

    def test_shadow_observations_are_inspectable_without_projecting_trades_or_accounts(self):
        for name in ("lighter_shadow", "lighter_robinhood_shadow"):
            self.inventory(name, name, "Mainnet", 1000, 7)
            data = self.store.summary(2000, name)
            session, snap = data["session"], data["snapshot"]
            self.assertEqual(session["execution_source"], "shadow")
            for field in ("account", "hedge_account", "position", "open_orders", "fills", "volume",
                          "net_pnl", "total_pnl", "combined_pnl", "hedge_fills", "equity_change"):
                self.assertIsNone(session[field], field)
            for field in ("equity", "available_balance", "exchange_position", "quote_position", "fill_count"):
                self.assertIsNone(snap[field], field)
            self.assertEqual((snap["mid"], snap["spread_bps"], snap["active_orders"], snap["orders_placed"],
                              snap["orders_rejected"], snap["defense_regime"], snap["dropped"]),
                             (101, 1, 1, 3, 1, "normal", 2))
            for window in data["windows"].values():
                self.assertTrue(all(v is None for v in window.values()))
            self.assertFalse(self.store.orders(status="all", session_id=name))
            self.assertFalse(self.store.fills(session_id=name))
            self.assertFalse(self.store.hedge_fills(session_id=name))
            series = self.store.pnl_series(session_id=name)
            self.assertEqual((series["pnl"], series["equity"], series["equity_session_id"]), ([], [], None))
            self.assertTrue(series["window_ledger_missing"])
        self.assertIsNone(self.store.summary()["session"])
        self.assertNotIn("aleph-tx-live", self.store.unit_summaries())
        self.assertEqual([s["execution_source"] for s in self.store.sessions()], ["shadow", "shadow"])

    def test_default_scope_switches_to_mainnet_and_isolates_cumulative_opening_balance(self):
        self.inventory("test", "lighter", "Testnet", 2_000, 12)
        self.assertEqual(self.store.summary()["session"]["session_id"], "test")
        self.assertEqual(self.store.pnl_series()["network"], "testnet")
        self.assertNotIn("aleph-tx-live", self.store.alert_summary()["unit_sessions"])
        self.inventory("old", "lighter", None, 1_000, 1)  # Legacy header
        self.assertEqual(self.store.summary()["session"]["session_id"], "old")
        self.inventory("live", "lighter_robinhood", "Mainnet", 61_000, 3)
        self.inventory("later", "lighter_robinhood", " testNET ", 62_000, 30)
        self.inventory("sim", "lighter_shadow", "Mainnet", 63_000, 300)
        self.write("basis-test", {"type": "session", "network": "testnet", "exchange": "arcus_lighter_basis",
                                  "systemd_unit": "aleph-tx-arcus-core-mu", "ts_ms": 64_000})
        result = self.store.alert_summary(65_000)
        self.assertEqual(result["session"]["session_id"], "live")
        self.assertEqual(result["unit_sessions"]["aleph-tx-live"]["session"]["session_id"], "live")
        self.assertIsNone(result["unit_sessions"]["aleph-tx-arcus-core-mu"]["session"])
        for window in result["windows"].values():
            self.assertEqual((window["net_pnl"], window["fills"], window["volume"]), (4, 4, 404))
        self.assertEqual([row["session_id"] for row in self.store.orders()], ["live"])
        self.assertEqual([row["session_id"] for row in self.store.fills()], ["live", "live", "old", "old"])
        self.assertEqual([row["session_id"] for row in self.store.hedge_fills()], ["live", "old"])
        series = self.store.pnl_series("1m", since_ms=60_000)
        self.assertEqual((series["network"], series["equity_session_id"]), ("mainnet", "live"))
        self.assertFalse(series["cumulative_ledger_missing"])
        self.assertEqual([(r["net"], r["cumulative"]) for r in series["pnl"]], [(3, 4)])
        self.assertEqual(self.store.summary(65_000, "later")["windows"]["all"]["net_pnl"], 30)
        self.assertEqual(self.store.pnl_series(session_id="later")["pnl"][0]["cumulative"], 30)
        self.assertEqual(len(self.store.orders(session_id="later")), 1)
        self.assertEqual(len(self.store.fills(session_id="later")), 2)
        self.assertEqual(len(self.store.hedge_fills(session_id="later")), 1)

    def test_testnet_successor_cannot_close_an_unstopped_mainnet_ledger_gap(self):
        header = {"type": "session", "exchange": "arcus_lighter_basis", "systemd_unit": "aleph-tx-arcus-core-mu"}
        self.write("live", dict(header, network="Mainnet", ts_ms=1_000))
        self.write("test", dict(header, network="Testnet", ts_ms=2_000))
        self.assertTrue(self.store.pnl_series(since_ms=3_000)["window_ledger_missing"])
        self.assertEqual(self.store.prune_expired(retention_days=1, now_ms=86_403_000)["sessions"], 0)
