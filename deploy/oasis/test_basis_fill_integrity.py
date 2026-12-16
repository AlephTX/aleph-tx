"""Synthetic on-disk replays of trade identity, evidence conflicts and monetary subtotals."""

import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .telemetry_store import SCHEMA, SESSION_MIGRATIONS, TelemetryStore
else:
    from telemetry_store import SCHEMA, SESSION_MIGRATIONS, TelemetryStore


class BasisFillIntegrityTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.sid = "synthetic"
        self.header = {"type": "session", "session_id": self.sid, "ts_ms": 100, "network": "Testnet",
                       "exchange": "arcus_lighter_basis", "primary_account_id": "7", "primary_market_id": "5",
                       "hedge_account": "3", "hedge_market_id": "9"}
        self.primary = {"type": "basis_fill", "session_id": self.sid, "ts_ms": 200, "exchange_ts_ms": 190,
                        "leg": "primary", "venue": "arcus", "evidence_source": "arcus_order_fills", "account_id": "7",
                        "market_id": "5", "order_id": "order", "trade_id": "one", "client_order_id": "client",
                        "side": "buy", "size": "1", "price": "10", "quote_asset": "USD", "fee_asset": "USD",
                        "fee_amount": "0.01", "fee_usd": "0.01", "fee_source": "reported"}
        self.hedge = {**self.primary, "leg": "hedge", "venue": "lighter", "evidence_source": "lighter_ws_fills",
                      "account_id": "3", "market_id": "9", "order_id": "tx-old", "trade_id": "101",
                      "fee_source": "rate_derived", "fee_usd": None}

    def append(self, *rows, sid=None):
        with (self.root / ((sid or self.sid) + ".jsonl")).open("a") as stream:
            for row in rows:
                stream.write(json.dumps(row) + "\n")

    def store(self, db: str | Path = ":memory:"):
        store = TelemetryStore(db, self.root)
        self.addCleanup(store.db.close)
        return store

    def test_history_recheck_finishes_large_record_only_within_frozen_end(self):
        store = self.store()
        self.append(self.header, self.primary)
        store.ingest()
        filename = self.sid + ".jsonl"
        end = (self.root / filename).stat().st_size
        first_end = len((json.dumps(self.header) + "\n").encode())
        store.db.execute("INSERT INTO basis_fill_history VALUES (?,0,?)", (self.sid, end - 1))
        store.ingest(max_bytes=16)
        self.assertEqual(store.ingested_offsets()[filename][1], first_end)
        store.ingest(max_bytes=16)
        self.assertEqual(store.ingested_offsets()[filename][1], first_end)
        store.db.execute("UPDATE basis_fill_history SET end_offset=? WHERE session_id=?", (end, self.sid))
        store.ingest(max_bytes=16)
        self.assertEqual(store.ingested_offsets()[filename][1], end)
        self.assertFalse(store.basis_fills(self.sid)["coverage"]["primary"]["history_recheck_pending"])

    def test_conflicts_are_sticky_and_symmetric_while_compatible_missing_values_can_be_supplied(self):
        store = self.store()
        self.append(self.header)
        patches = [{"size": "2"}, {"price": "12"}, {"side": "sell"}, {"exchange_ts_ms": 191},
                   {"fee_asset": "USDC"}, {"fee_amount": "-0.02"}, {"client_order_id": "other"}]
        for index, override in enumerate(patches):
            for reverse in (False, True):
                a = {**self.primary, "trade_id": f"{index}-{reverse}"}
                b = {**a, **override}
                self.append(*(b, a, a) if reverse else (a, b, a))
        valid = {**self.primary, "trade_id": "verified"}
        self.append({**valid, "fee_amount": None, "fee_usd": None, "exchange_ts_ms": None}, valid, valid)
        store.ingest()
        self.assertEqual(store.ingest(), 0)
        report = store.basis_fills(self.sid)
        self.assertEqual([(r["trade_id"], r["exchange_ts_ms"], r["fee_usd"]) for r in report["fills"]],
                         [("verified", 190, "0.01")])
        coverage = report["coverage"]["primary"]
        self.assertEqual((coverage["observed_count"], coverage["conflicted_count"],
                          coverage["observed_notional_usd_exact"]), (1, len(patches) * 2, "10"))
        self.assertIsNone(store.summary(300, self.sid)["session"]["combined_pnl"])

    def test_lighter_native_id_upgrades_legacy_refs_and_quarantines_ambiguous_attribution(self):
        store = self.store()
        self.append(self.header)
        for i, reverse in enumerate((False, True)):
            old = {**self.hedge, "trade_id": str(i + 1)}
            native = {**old, "order_id_source": "venue_order_index", "order_id": "9007199254740993"}
            self.append(*(native, old, old) if reverse else (old, native, native))
        store.ingest()
        view = store.basis_fills(self.sid)
        self.assertEqual([(r["order_id_source"], r["order_id"]) for r in view["fills"]],
                         [("venue_order_index", "9007199254740993")] * 2)
        self.append({**self.hedge, "trade_id": "2", "order_id_source": "venue_order_index",
                     "order_id": "9007199254740994"})
        other = "other-claim"
        self.append({**self.header, "session_id": other}, {**self.hedge, "session_id": other, "trade_id": "1"},
                    sid=other)
        store.ingest()
        for sid, count in ((self.sid, 2), (other, 1)):
            view = store.basis_fills(sid)
            self.assertEqual(view["fills"], [])
            self.assertEqual(view["coverage"]["hedge"]["conflicted_count"], count)

    def test_decimal_sums_preserve_subcent_precision_and_do_not_convert_native_fees(self):
        store = self.store()
        self.append(self.header)
        for i, fee in enumerate(("9007199254740992.01", "-9007199254740992", "-0.00000000000000000001")):
            self.append({**self.primary, "trade_id": str(i), "price": "9007199254740992.01",
                         "fee_amount": fee, "fee_usd": fee})
        self.append({**self.primary, "trade_id": "stable", "quote_asset": "USDC", "fee_asset": "USDC"}, self.hedge)
        store.ingest()
        coverage = store.basis_fills(self.sid)["coverage"]
        self.assertEqual(coverage["primary"]["observed_fees_usd_exact"], "0.00999999999999999999")
        self.assertEqual(coverage["primary"]["observed_notional_usd_exact"], "27021597764222976.03")
        self.assertEqual((coverage["primary"]["usd_fee_count"], coverage["primary"]["observed_count"]), (3, 4))
        self.assertIsNone(coverage["hedge"]["observed_fees_usd_exact"])

    def test_hyperliquid_opposite_orders_of_a_self_match_keep_both_fills(self):
        account = "0x" + "a" * 40
        head = {**self.header, "exchange": "trade_xyz_lighter_basis", "primary_account_id": account}
        fill = {**self.primary, "venue": "trade_xyz", "evidence_source": "hl_user_fills", "account_id": account,
                "quote_asset": None, "fee_asset": "USDC", "fee_usd": None, "fee_source": "unknown"}
        other = {**fill, "order_id": "other-order", "side": "sell"}
        self.append(head, fill, other, fill, other)
        store = self.store()
        store.ingest()
        result = store.basis_fills(self.sid)
        self.assertEqual({f["side"] for f in result["fills"]}, {"buy", "sell"})
        self.assertEqual(result["coverage"]["primary"]["conflicted_count"], 0)

    def test_historical_database_rechecks_retained_bytes_and_keeps_missing_wal_explicit(self):
        db = self.root / "store.sqlite"
        old = sqlite3.connect(db)
        old.executescript(SCHEMA)
        for name, ddl in SESSION_MIGRATIONS:
            old.execute(f"ALTER TABLE sessions ADD COLUMN {name} {ddl}")
        self.append(self.header, self.primary, {**self.primary, "price": "99"})
        file = self.root / f"{self.sid}.jsonl"
        raw = file.read_bytes()
        offset = raw.index(b"\n") + 1
        for sid in (self.sid, "source-missing"):
            old.execute("INSERT INTO sessions (session_id,network,exchange,primary_account_id,primary_market_id)"
                        " VALUES (?,'Testnet','arcus_lighter_basis','7','5')", (sid,))
            old.execute("INSERT INTO ingest_offsets VALUES (?,?,?)", (sid + ".jsonl", file.stat().st_ino, len(raw)))
            old.execute("INSERT INTO basis_fills VALUES (?,?,200,190,'Testnet','primary','arcus','7','5','order',"
                        "'one','client','arcus_order_fills','buy','10','1','10','USD','0.01','USD','0.01','reported')",
                        (sid, offset))
        hedge_sid = "legacy-lighter"
        old_hedge = {**self.hedge, "session_id": hedge_sid}
        hedge_records = [{**self.header, "session_id": hedge_sid}, old_hedge, {**old_hedge, "order_id": "tx-other"}]
        self.append(*hedge_records, sid=hedge_sid)
        hedge_file = self.root / (hedge_sid + ".jsonl")
        old.execute("INSERT INTO sessions (session_id,network,exchange,hedge_account,hedge_market_id)"
                    " VALUES (?,'Testnet','arcus_lighter_basis','3','9')", (hedge_sid,))
        old.execute("INSERT INTO ingest_offsets VALUES (?,?,?)", (hedge_file.name, hedge_file.stat().st_ino,
                                                                  hedge_file.stat().st_size))
        hedge_offset = len(json.dumps(hedge_records[0]) + "\n")
        for row in hedge_records[1:]:
            old.execute("INSERT INTO basis_fills VALUES (?,?,200,190,'Testnet','hedge','lighter','3','9',?,"
                        "'101','client','lighter_ws_fills','buy','10','1','10','USD','0.01','USD',NULL,'rate_derived')",
                        (hedge_sid, hedge_offset, row["order_id"]))
            hedge_offset += len(json.dumps(row) + "\n")
        old.commit()
        old.close()
        store = self.store(db)
        self.assertIsNone(store.basis_fills(self.sid)["coverage"]["primary"]["observed_fees_usd"])
        self.assertEqual(store.ingested_offsets()[file.name][1], 0)
        file.write_bytes(raw.replace(b'"one"', b'"bad"'))
        store.ingest()
        self.assertTrue(store.basis_fills(self.sid)["coverage"]["primary"]["history_recheck_pending"])
        file.write_bytes(raw)
        store.ingest(max_bytes=offset)
        self.assertTrue(store.basis_fills(self.sid)["coverage"]["primary"]["history_recheck_pending"])
        store.ingest()
        pending = store.basis_fills("source-missing")["coverage"]["primary"]
        self.assertTrue(pending["history_recheck_pending"])
        self.assertIsNone(pending["observed_notional_usd_exact"])
        replayed = store.basis_fills(self.sid)
        self.assertEqual(replayed["fills"], [])
        self.assertEqual(replayed["coverage"]["primary"]["conflicted_count"], 1)
        self.assertFalse(replayed["coverage"]["primary"]["history_recheck_pending"])
        self.assertEqual(store.ingested_offsets()[file.name][1], len(raw))
        self.assertEqual(self.store(db).basis_fills(self.sid), replayed)
        self.append({**old_hedge, "order_id": "987", "order_id_source": "venue_order_index"}, sid=hedge_sid)
        store.ingest()
        hedge = store.basis_fills(hedge_sid)
        self.assertEqual([(r["order_id"], r["order_id_source"]) for r in hedge["fills"]],
                         [("987", "venue_order_index")])
        self.assertEqual(hedge["coverage"]["hedge"]["observed_notional_usd_exact"], "10")
        self.assertEqual(store.db.execute("SELECT count(*) FROM basis_fills WHERE session_id=?",
                                          (hedge_sid,)).fetchone()[0], 2)
