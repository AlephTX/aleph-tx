"""Independent synthetic ledger exports, with no account data or network access."""

import copy
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from pair_basis_settlement import recheck_settlement
from test_pair_basis_native import END, START, sample


def snapshots() -> dict:
    bundle = sample()
    arcus, hl = bundle["accounts"]
    hl["funding"][0]["size"] = "-1"
    arcus["positions"][0].update(borrowed_capital="-100", since_change="0")
    first = arcus["fills"][0]
    first.update(size="0.5", fee="0.01", closed_pnl="-0.01")
    second = dict(first, trade_id="other", time_ms=START + 800)
    arcus["fills"].append(second)
    arcus["funding"][0].update(time_ms=START + 600, size="0.5")
    arcus.update(
        opening_posted_funding="0",
        ending_posted_funding="-0.03",
        net_quote_balance="99.95",
        ending_equity="201.95",
        postings=[
            dict(
                trade_id=first["trade_id"],
                time_ms=first["time_ms"],
                market=first["market"],
                balance_before="200",
                balance_after="149.99",
                posted_funding="0",
                cumulative_posted_funding="0",
            ),
            dict(
                trade_id=second["trade_id"],
                time_ms=second["time_ms"],
                market=second["market"],
                balance_before="149.99",
                balance_after="99.95",
                posted_funding="-0.03",
                cumulative_posted_funding="-0.03",
            ),
        ],
    )
    current = copy.deepcopy(bundle)
    current["cutoff_ms"] = END + 100
    for account in current["accounts"]:
        account["cutoff_ms"] = END + 100
    return dict(schema="pair_basis_settlement_v1", original=bundle, current=current)


class SettlementTests(unittest.TestCase):
    def test_two_snapshots_and_no_cumulative_netting(self):
        data = snapshots()
        result = recheck_settlement(data)
        self.assertEqual(result["status"], "NATIVE_STATEMENTS_CONSISTENT")
        self.assertFalse(result["usd_verified"] or result["live_authorized"])
        self.assertNotIn("trade1", json.dumps(result))
        for which in ("original", "current"):
            data = snapshots()
            first, last = data[which]["accounts"][0]["postings"]
            first.update(posted_funding="-0.01", balance_after="149.98", cumulative_posted_funding="-0.01")
            last.update(posted_funding="-0.02", balance_before="149.98")
            result = recheck_settlement(data)
            self.assertEqual(result["gaps"][which], ["segment_funding_mismatch"])
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")

    def test_missing_and_contradictory_statements(self):
        for key, reason in (
            ("balance_before", "posting_discontinuity"),
            ("balance_after", "posting_balance_mismatch"),
            ("cumulative_posted_funding", "cumulative_funding_mismatch"),
        ):
            data = snapshots()
            data["original"]["accounts"][0]["postings"][0][key] = "123"
            self.assertIn(reason, recheck_settlement(data)["gaps"]["original"])
        data = snapshots()
        del data["current"]["accounts"][0]["postings"]
        self.assertIn("missing_postings", recheck_settlement(data)["gaps"]["current"])
        data["current"] = data["original"]
        with self.assertRaisesRegex(ValueError, "stale_snapshot"):
            recheck_settlement(data)

    def test_independent_cost_does_not_clear_unverified_vwap(self):
        data = snapshots()
        bundle = data["current"]
        hl = bundle["accounts"][1]
        fill = hl["fills"][0]
        fill["size"] = "0.401"
        hl["fills"].append(dict(fill, trade_id="other", fee="0", price="101.01", size="0.599"))
        hl["ending_equity"] = "200.95599"
        hl["positions"][0]["unrealized_pnl"] = "1.00599"
        slot = bundle["slots"][0]
        slot["journal"][4]["avg_price"] = slot["cycles"][0]["second_avg_px"] = "101.005"
        self.assertIn("missing_multi_price_cost", recheck_settlement(data)["gaps"]["current"])
        hl["order_costs"] = [
            dict(market=fill["market"], order_id=fill["order_id"], gross_notional="101.00599", size="1")
        ]
        self.assertEqual(recheck_settlement(data)["gaps"]["current"], ["unverified_vwap"])
        hl["order_costs"][0]["gross_notional"] = "101.005"
        self.assertIn("order_cost_mismatch", recheck_settlement(data)["gaps"]["current"])
