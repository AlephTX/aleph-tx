"""Synthetic two-venue native ledgers. No exchange connections."""

import hashlib
import json
import sys
import unittest
from copy import deepcopy
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pair_basis_native import reconcile_native
from test_pair_basis_attribution import END, START, add, make_slot, trade


def sample() -> dict:
    slot = make_slot(1)
    trade(slot, True, backfill=True)
    accounts = []
    for i, role in enumerate(("primary", "hedge")):
        spec = slot[role]
        spec["quote"] = "USDC" if i else "USDG"
        order, term = slot["journal"][1 + 2 * i : 3 + 2 * i]
        cid = order["client_id"]
        fill = {
            "trade_id": "trade1",
            "order_id": term["order_id"],
            "market": spec["market"],
            "wire_id": "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32] if i else cid,
            "size": "1",
            "side": order["side"],
            "time_ms": START + 400,
            "fee": "0.02",
            "fee_currency": spec["quote"],
            "price": order["price"],
            "closed_pnl": "0" if i else "-0.02",
            "maker": False,
        }
        accounts.append(
            {
                "scope": spec["scope"],
                "venue": spec["venue"],
                "start_ms": START,
                "cutoff_ms": END,
                "quote": spec["quote"],
                "complete": True,
                "flat_start": True,
                "opening_equity": "200",
                "ending_equity": "200.95" if i else "201.98",
                "net_quote_balance": "99.98",
                "transfers": [],
                "interest": [],
                "open_orders": 0,
                "fills": [fill],
                "funding": [{"time_ms": END - 1, "payment": "-0.03", "market": spec["market"]}],
                "positions": [
                    {
                        "market": spec["market"],
                        "qty": spec["ending_qty"],
                        "signed_value": "-100" if i else "102",
                        "unrealized_pnl": "1" if i else "2",
                        "since_change": "-0.03",
                    }
                ],
            }
        )
    return dict(
        schema="pair_basis_native_v1",
        portfolio_id="demo",
        start_ms=START,
        cutoff_ms=END,
        slots=[slot],
        slot_count=1,
        accounts=accounts,
        opening_verified=True,
        stable_epoch=True,
    )


class NativeLedgerTests(unittest.TestCase):
    def test_multiple_fill_prices_never_turn_display_precision_into_cash(self):
        s = sample()
        a = s["accounts"][1]
        f = a["fills"][0]
        f["size"] = "0.4"
        a["fills"].append(dict(f, size="0.6", price="101.0003", fee="0", trade_id="split"))
        a["ending_equity"] = "200.95018"
        a["positions"][0]["unrealized_pnl"] = "1.00018"
        slot = s["slots"][0]
        for price in ("101.00018", "101.0001", "101.0002", "101.0004"):
            slot["cycles"][0]["second_avg_px"] = slot["journal"][4]["avg_price"] = price
            if price == "101.0004":
                with self.assertRaisesRegex(ValueError, "unverified_vwap"):
                    reconcile_native(s)
                continue
            result = reconcile_native(s)
            self.assertEqual(result["counts"]["cash_balanced"], 2)
            if price == "101.00018":
                self.assertEqual(result["status"], "NATIVE_BALANCED")
            else:
                self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
                self.assertEqual(result["counts"]["matched_legs"], 1)
                self.assertEqual(result["counts"]["trade_xyz_vwap_notional_le_1e-4"], 1)
                self.assertEqual(result["gaps"], ["unverified_vwap"])
                self.assertNotIn(price, json.dumps(result))

    def test_integer_quotient_is_diagnostic_only(self):
        s = sample()
        spec = s["slots"][0]["hedge"]
        spec["sz_decimals"] = 3
        a = s["accounts"][1]
        fill = a["fills"][0]
        fill["size"] = "0.401"
        a["fills"].append(dict(fill, trade_id="other", fee="0", price="101.01", size="0.599"))
        a["ending_equity"] = "200.95599"
        a["positions"][0]["unrealized_pnl"] = "1.00599"
        for price, expected in (("101.005", 1), ("101.006", 0)):
            s["slots"][0]["journal"][4]["avg_price"] = s["slots"][0]["cycles"][0]["second_avg_px"] = price
            result = reconcile_native(s)
            self.assertEqual(result["counts"].get("trade_xyz_receipt_matches_integer_quotient", 0), expected)
            self.assertEqual(result["gaps"], ["unverified_vwap"])
            self.assertEqual(result["counts"]["matched_legs"], 1)
        for invalid in (False, -1, 7, "2"):
            spec["sz_decimals"] = invalid
            with self.assertRaises(ValueError):
                reconcile_native(s)
        spec["sz_decimals"] = 0
        with self.assertRaisesRegex(ValueError, "off_quantum"):
            reconcile_native(s)
        spec["sz_decimals"] = 3
        a["fills"][1]["price"] = "101.001"
        with self.assertRaisesRegex(ValueError, "fill_significant_digits"):
            reconcile_native(s)

    def test_public_matches_never_replace_private_statement(self):
        s = sample()
        a = s["accounts"][0]
        spec = s["slots"][0]["primary"]
        spec.update(step_size="0.0000001", tick_size="0.01")
        fill = a["fills"][0]
        fill["time_us"] = fill["time_ms"] * 1000 + 123
        leg = dict(
            market_id=1,
            trade_id="public-one",
            order_id=fill["order_id"],
            time_us=fill["time_us"],
            scope=a["scope"],
            side="buy",
            maker=False,
            price="100",
            size="0.9999999",
        )
        second = dict(leg, trade_id="public-two", size="0.0000001")
        fill["matches"] = [leg, second]
        self.assertEqual(reconcile_native(s)["status"], "NATIVE_BALANCED")
        del spec["step_size"]
        with self.assertRaisesRegex(ValueError, "missing_match_units"):
            reconcile_native(s)
        spec["step_size"] = "0.0000001"
        fill["matches"] = [dict(leg, size="0.04000005"), dict(second, size="0.95999995")]
        with self.assertRaisesRegex(ValueError, "off_match_grid"):
            reconcile_native(s)
        fill["matches"] = [leg, second]
        second["price"] = "99.99"
        result = reconcile_native(s)
        self.assertEqual(result["gaps"], ["arcus_match_notional"])
        self.assertEqual(result["counts"]["arcus_public_net_le_1e-9"], 1)
        self.assertEqual(result["counts"]["arcus_public_market_bridges"], 0)
        a["positions"][0]["unrealized_pnl"] = "2.000000001"
        a["ending_equity"], a["net_quote_balance"] = "201.980000001", "99.980000001"
        result = reconcile_native(s)
        self.assertEqual(result["counts"]["arcus_public_matches"], 2)
        self.assertEqual(result["counts"]["arcus_public_net_exact"], 1)
        self.assertEqual(result["counts"]["arcus_public_market_bridges"], 1)
        self.assertIn("net_quote_balance", result["gaps"])
        self.assertFalse(result["live_authorized"])
        self.assertNotIn("public-two", json.dumps(result))
        for key, value in (
            ("price", "99.999999999"),
            ("price", "101"),
            ("trade_id", "public-one"),
            ("scope", "other"),
            ("maker", 0),
            ("time_us", fill["time_us"] + 1),
            ("market_id", 2),
            ("side", "sell"),
            ("size", "0.4"),
            ("order_id", "other"),
        ):
            fill["matches"] = [leg, dict(second, **{key: value})]
            with self.subTest(key=key), self.assertRaises(ValueError):
                reconcile_native(s)
        a["fills"].append({})
        with self.assertRaisesRegex(ValueError, "partial_match_evidence"):
            reconcile_native(s)

    def test_funding_signed_inventory_and_borrowed_capital_do_not_override_cash(self):
        s = sample()
        a, b = s["accounts"]
        a["positions"][0]["borrowed_capital"] = "-100"
        a["funding"][0]["size"] = "1"
        b["funding"][0]["size"] = "-1"
        r = reconcile_native(s)
        self.assertEqual(r["status"], "NATIVE_BALANCED")
        self.assertEqual(r["counts"]["funding_size_verified"], 2)
        a["funding"].append(dict(a["funding"][0], time_ms=END - 2, payment="0"))
        del a["funding"][-1]["size"]
        with self.assertRaisesRegex(ValueError, "partial_funding_size"):
            reconcile_native(s)
        a["funding"].pop()
        b["funding"][0]["size"] = "1"
        self.assertEqual(reconcile_native(s)["gaps"], ["wrong_funding_position"])
        a["positions"][0]["borrowed_capital"] = "-100.0000000001"
        r = reconcile_native(s)
        self.assertEqual(r["counts"]["cash_balanced"], 2)
        self.assertEqual(r["counts"]["arcus_capital_trade_le_1e-9"], 1)
        self.assertEqual(
            r["gaps"],
            ["capital_mark_bridge", "capital_settlement_bridge", "capital_trade_bridge", "wrong_funding_position"],
        )
        a["positions"][0]["borrowed_capital"] = "100"
        with self.assertRaisesRegex(ValueError, "wrong_capital_sign"):
            reconcile_native(s)

    def test_locally_cancelled_passive_does_not_count_as_terminal_or_wire_attempt(self):
        s = sample()
        slot = s["slots"][0]
        add(slot, "p", "primary", "sell", 104, 0)
        t = slot["journal"][-1]
        slot["journal"][-1] = dict(
            event="intent_cancelled_locally", journal_ns=t["journal_ns"], client_id=t["client_id"]
        )
        c = reconcile_native(s)["counts"]
        self.assertEqual((c["intents"], c["terminal"], c["local_cancel"]), (3, 2, 1))
        self.assertEqual(c.get("passive_attempts", 0), 0)

    def test_unlogged_reduction_requires_proof_and_unchanged_inventory(self):
        data = sample()
        slot = data["slots"][0]
        row = dict(pair_id=slot["pair_id"], session_epoch=1, decision_seq=2, seq_start=3,
                   seq_end=4, leg="primary", filled="0", inv_primary="1", inv_hedge="-1")
        slot["cycles"].append(row)
        self.assertEqual(reconcile_native(data)["gaps"], ["unverified_sequence_gap"])
        data["sequence_gaps_verified"] = True
        self.assertEqual(reconcile_native(data)["status"], "NATIVE_BALANCED")
        for key in ("inv_primary", "inv_hedge"):
            slot["cycles"][-1] = {**row, key: "999"}
            result = reconcile_native(data)
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
            self.assertEqual(result["gaps"], ["inconsistent_single_reduction"])

    def test_independent_equations_and_privacy(self):
        result = reconcile_native(sample())
        self.assertEqual(result["status"], "NATIVE_BALANCED")
        for metric in ("cash_balanced", "realized_balanced", "matched_legs", "funding_rows"):
            self.assertEqual(result["counts"][metric], 2)
        self.assertEqual(result["counts"]["cycle_vwap"], 1)
        self.assertFalse(result["usd_verified"] or result["live_authorized"])
        self.assertEqual(result["counts"]["open_slots"], 1)
        for private in ("FAKE", "trade1", "pb-", "99.98", "test_1", "200.95"):
            self.assertNotIn(private, json.dumps(result))

    def test_split_trade_and_rebate(self):
        s = sample()
        a = s["accounts"][0]
        fill = a["fills"][0]
        fill.update(size="0.4", fee="-0.01", closed_pnl="0.01")
        a["fills"].append(dict(fill, trade_id="trade2", size="0.6", fee="0.03", closed_pnl="-0.03"))
        result = reconcile_native(s)
        self.assertEqual(result["status"], "NATIVE_BALANCED")
        self.assertEqual(result["counts"]["fill_rows"], 3)
        self.assertEqual(result["counts"]["matched_legs"], 2)

    def test_unverified_and_conflicts(self):
        for key, value in (
            ("wire_id", "wrong"),
            ("maker", True),
            ("side", "sell"),
            ("fee_currency", "USDC"),
            ("size", "0.7"),
            ("order_id", "o9"),
            ("time_ms", START),
            ("price", "99"),
            ("price", "101"),
            ("market", "other"),
        ):
            s = sample()
            s["accounts"][0]["fills"][0][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                reconcile_native(s)
        for top in ("stable_epoch", "opening_verified"):
            s = sample()
            s[top] = False
            with self.assertRaises(ValueError):
                reconcile_native(s)

    def test_no_compensation_across_accounts(self):
        s = sample()
        s["accounts"][0]["ending_equity"] = "201.99"
        s["accounts"][1]["ending_equity"] = "200.94"
        r = reconcile_native(s)
        self.assertEqual(r["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual(r["counts"].get("realized_balanced", 0), 0)

    def test_opening_profit_cannot_offset_wrong_unrealized(self):
        for i in (0, 1):
            s = sample()
            a = s["accounts"][i]
            a["fills"][0]["closed_pnl"] = "10" if i else "9.98"
            a["positions"][0]["unrealized_pnl"] = "-9" if i else "-8"
            self.assertEqual(reconcile_native(s)["gaps"], ["realized_on_open"])

    def test_each_return_to_flat_has_its_own_pnl_bridge(self):
        s = sample()
        slot = s["slots"][0]
        for enter in (False, True, False):
            trade(slot, enter)
        for i, a in enumerate(s["accounts"]):
            initial = a["fills"].pop()
            a.update(positions=[], funding=[], ending_equity="197.92" if i else "205.92", net_quote_balance="205.92")
            for j in range(4):
                n = 2 * j + i
                o, end = slot["journal"][2 * n + 1 : 2 * n + 3]
                cid = o["client_id"]
                wire = "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32] if i else cid
                a["fills"].append(
                    dict(
                        initial,
                        trade_id=f"f{n}",
                        order_id=end["order_id"],
                        time_ms=START + 1000 + n * 10,
                        wire_id=wire,
                        price=o["price"],
                        side=o["side"],
                        maker=bool(j % 2 and not i),
                        closed_pnl=("-1" if i else "2.98") if j % 2 else initial["closed_pnl"],
                    )
                )
        self.assertEqual(reconcile_native(s)["status"], "NATIVE_BALANCED")
        fills = s["accounts"][1]["fills"]
        fills[1]["closed_pnl"], fills[3]["closed_pnl"] = "9", "-11"
        fills.reverse()
        result = reconcile_native(s)
        self.assertEqual(result["gaps"], ["segment_pnl_bridge"])
        self.assertEqual(result["counts"]["trade_xyz_segment_gt_1e-2"], 2)

    def test_flat_proof_and_funding_require_inventory_at_the_event(self):
        s = sample()
        slot = s["slots"][0]
        slot["journal"].append(dict(event="clean_shutdown", journal_ns=END * 1000000, session_epoch=1))
        self.assertIn("inventory_mismatch", reconcile_native(s)["gaps"])
        slot["journal"].pop()
        s["accounts"][1]["funding"][0]["time_ms"] = START + 2
        self.assertEqual(reconcile_native(s)["gaps"], ["funding_while_flat"])
        s["accounts"][1]["funding"][0]["time_ms"] = START + 400
        self.assertEqual(reconcile_native(s)["gaps"], ["ambiguous_funding_time"])

    def test_unposted_funding_needs_independent_market_evidence(self):
        s = sample()
        a = s["accounts"][0]
        # Removing both terms preserves both equations. An explicit same-timestamp
        # funding/fill tie still cannot be assigned to a side of the reset.
        a["funding"][0]["time_ms"] = a["fills"][0]["time_ms"]
        self.assertIn("ambiguous_funding_time", reconcile_native(s)["gaps"])
        a["funding"][0]["time_ms"] -= 1
        self.assertIn("unmatched_accrual", reconcile_native(s)["gaps"])
        a["funding"][0]["time_ms"] = END - 1
        a["funding"][0]["payment"] = "0.01"
        a["net_quote_balance"] = "100.02"
        a["ending_equity"] = "202.02"
        self.assertEqual(reconcile_native(s)["gaps"], ["unmatched_accrual"])

    def test_independent_failures(self):
        for field in ("closed_pnl", "signed_value", "net_quote_balance", "since_change"):
            s = sample()
            a = s["accounts"][0]
            if field == "closed_pnl":
                a["fills"][0][field] = "0"
            elif field == "net_quote_balance":
                a[field] = "100"
            else:
                a["positions"][0][field] = "0.01"
            with self.subTest(field=field):
                self.assertEqual(reconcile_native(s)["status"], "INCOMPLETE_EVIDENCE")

    def test_no_silent_drop_or_duplicate(self):
        for key in ("accounts", "slots", "funding", "fills", "positions", "interest", "transfers"):
            s = sample()
            rows = s[key] if key in s else s["accounts"][0][key]
            rows.append(deepcopy(rows[0]) if rows else {})
            with self.subTest(key=key), self.assertRaises(ValueError):
                reconcile_native(s)
        s = sample()
        s["accounts"][1]["complete"] = False
        with self.assertRaises(ValueError):
            reconcile_native(s)

    def test_hl_identical_print_cannot_balance_two_same_side_orders(self):
        data = sample()
        slot = data["slots"][0]
        trade(slot, True)
        for i, account in enumerate(data["accounts"]):
            leg, qty = ("hedge", "-2") if i else ("primary", "2")
            slot[leg]["ending_qty"] = slot["cycles"][1]["inv_" + leg] = qty
            order, terminal = slot["journal"][5 + 2 * i : 7 + 2 * i]
            cid = order["client_id"]
            wire = "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32] if i else cid
            account["fills"].append(
                dict(account["fills"][0], order_id=terminal["order_id"], wire_id=wire, trade_id="t2")
            )
            account["positions"][0].update(
                qty=qty, signed_value="-200" if i else "204", unrealized_pnl="2" if i else "4"
            )
            account["ending_equity"] = "201.93" if i else "203.96"
            if not i:
                account["net_quote_balance"] = "-0.04"
        self.assertEqual(reconcile_native(data)["status"], "NATIVE_BALANCED")
        first, second = data["accounts"][1]["fills"]
        second["trade_id"] = first["trade_id"]
        with self.assertRaisesRegex(ValueError, "repeated_fill"):
            reconcile_native(data)
        second["time_ms"] += 1
        self.assertEqual(reconcile_native(data)["status"], "NATIVE_BALANCED")

    def test_hl_same_id_and_timestamp_on_different_markets(self):
        data = sample()
        extra = make_slot(2)
        trade(extra, True)
        data["slots"].append(extra)
        data["slot_count"] = 2
        for i, account in enumerate(data["accounts"]):
            role = "hedge" if i else "primary"
            extra[role]["quote"] = account["quote"]
            market = extra[role]["market"]
            pending, terminal = extra["journal"][1 + 2 * i : 3 + 2 * i]
            terminal["order_id"] = f"extra{i}"
            cid = pending["client_id"]
            wire = "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32] if i else cid
            fill = dict(account["fills"][0], order_id=terminal["order_id"], wire_id=wire, market=market)
            if not i:
                fill["trade_id"] = "arcus_other"
                account["net_quote_balance"] = "-0.04"
            account["fills"].append(fill)
            account["funding"].append(dict(account["funding"][0], market=market))
            account["positions"].append(dict(account["positions"][0], market=market))
            account["ending_equity"] = "201.90" if i else "203.96"
        self.assertEqual(reconcile_native(data)["status"], "NATIVE_BALANCED")

    def test_hl_id_reuse_at_different_times_and_partial_sz_decimals(self):
        # A different timestamp and price do not establish a self-match.
        s = sample()
        slot = s["slots"][0]
        trade(slot, False)
        for i, a in enumerate(s["accounts"]):
            order2, term2 = slot["journal"][5 + 2 * i : 7 + 2 * i]
            cid2 = order2["client_id"]
            a["fills"].append(
                {
                    "trade_id": "trade1" if i else "trade2",
                    "order_id": term2["order_id"],
                    "market": slot["hedge" if i else "primary"]["market"],
                    "wire_id": "0x" + hashlib.sha256(cid2.encode()).hexdigest()[:32] if i else cid2,
                    "size": "1",
                    "side": order2["side"],
                    "time_ms": START + 800,
                    "fee": "0.02",
                    "fee_currency": a["quote"],
                    "price": order2["price"],
                    "closed_pnl": "-1" if i else "2.98",
                    "maker": not i,
                }
            )
            a["positions"] = []
            a["funding"] = []
            a["ending_equity"] = "198.96" if i else "202.96"
            a["net_quote_balance"] = "202.96"
        self.assertEqual(reconcile_native(s)["status"], "NATIVE_BALANCED")
        # Duplicate trade_id on Arcus across different order_ids still fails closed.
        s["accounts"][0]["fills"][1]["trade_id"] = "trade1"
        with self.assertRaisesRegex(ValueError, "repeated_fill"):
            reconcile_native(s)
        # Partial sz_decimals across two HL markets in one account fails closed.
        s2 = sample()
        slot2 = make_slot(2)
        slot2["primary"]["quote"] = "USDG"
        slot2["hedge"]["quote"] = "USDC"
        slot2["hedge"]["sz_decimals"] = 3
        s2["slots"].append(slot2)
        s2["slot_count"] = 2
        with self.assertRaisesRegex(ValueError, "partial_sz_decimals"):
            reconcile_native(s2)
        s2["slots"][0]["hedge"]["sz_decimals"] = 3
        slot2["hedge"]["sz_decimals"] = None
        with self.assertRaisesRegex(ValueError, "partial_sz_decimals"):
            reconcile_native(s2)
        slot2["hedge"]["sz_decimals"] = 9
        with self.assertRaisesRegex(ValueError, "invalid_sz_decimals"):
            reconcile_native(s2)

    def test_wide_fill_spread_rejects_bogus_vwap_beyond_display_quantum(self):
        s = sample()
        a = s["accounts"][1]
        f = a["fills"][0]
        f["size"] = "0.5"
        f["price"] = "101.00"
        a["fills"].append(dict(f, size="0.5", price="102.00", fee="0", trade_id="split_wide"))
        # Exact VWAP is 101.50; mark is 100 (ending_qty=-1, signed_value=-100 -> cash/equity balanced).
        a["ending_equity"] = "201.45"
        a["positions"][0]["unrealized_pnl"] = "1.50"
        slot = s["slots"][0]
        # 101.10 lies strictly within [101.00, 102.00] yet deviates 0.40 > 0.01 display quantum -> reject.
        slot["cycles"][0]["second_avg_px"] = slot["journal"][4]["avg_price"] = "101.10"
        with self.assertRaisesRegex(ValueError, "unverified_vwap"):
            reconcile_native(s)
        # Exact VWAP 101.50 reconciles cleanly.
        slot["cycles"][0]["second_avg_px"] = slot["journal"][4]["avg_price"] = "101.50"
        self.assertEqual(reconcile_native(s)["status"], "NATIVE_BALANCED")
