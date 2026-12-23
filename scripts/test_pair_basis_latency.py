"""Synthetic timing tests for both continuous and anchored Pair Basis replay."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from pair_basis_evidence import canonical
from pair_basis_latency_sensitivity import analyze, calibrated_tape
from test_pair_basis_replay import START, branch, event, pair, replay, tape, trade, visible


def observations(data):
    values = {}
    for slot in data["slots"].values():
        for leg, ops in (("primary", ("ioc",)), ("hedge", ("post_only", "ioc", "cancel"))):
            values[slot[leg]["market"]] = {op: [dict(arrival_ms=100, ack_ms=25)] for op in ops}
    return values


class ReplayLatencyTests(unittest.TestCase):
    def test_equal_profiles_preserve_both_portfolios_and_anchored_outcomes(self):
        original = branch(3)
        split = calibrated_tape(original, observations(original), 50)
        a, b = replay(original), replay(split)
        self.assertNotEqual(a["tape_digest"], b["tape_digest"])
        for queue, case in a["scenarios"].items():
            new = b["scenarios"][queue]
            self.assertNotEqual(case["policy_digest"], new["policy_digest"])
            for key in ("portfolio_A", "portfolio_B", "paired"):
                old_rows, new_rows = case[key].copy(), new[key].copy()
                for row in (old_rows, new_rows):
                    row.pop("tape_digest")
                self.assertEqual(old_rows, new_rows)
            self.assertEqual(case["model_delta_bp"], new["model_delta_bp"])

    def test_post_only_ioc_and_terminal_delays_are_independent(self):
        data = tape()
        trade(data, 90, "3")
        samples = observations(data)
        samples["ps0"]["ioc"] = [dict(arrival_ms=220, ack_ms=70)]
        samples["hs0"]["post_only"] = [dict(arrival_ms=80, ack_ms=17)]
        samples["hs0"]["ioc"] = [dict(arrival_ms=120, ack_ms=31)]
        result = visible(calibrated_tape(data, samples, 50))
        self.assertEqual(result["portfolio_A"]["longest_unpaired_ms"], 17 + 220)
        self.assertEqual(result["portfolio_B"]["longest_unpaired_ms"], 31 + 220)
        self.assertEqual(result["portfolio_A"]["wait_union_ms"], 90 + 17)
        self.assertEqual(result["paired"]["A"][0]["first_attempt_filled"], 1)
        self.assertEqual(visible(data)["portfolio_A"]["open_slots"], 1)

    def test_repriced_second_leg_waits_for_ack_before_next_slice(self):
        data = tape()
        book = event(data, 120)
        book["books"]["s0"] = pair(book["ms"], p_bid="130", p_ask="130.02")
        samples = observations(data)
        samples["ps0"]["ioc"] = [dict(arrival_ms=220, ack_ms=70)]
        b = visible(calibrated_tape(data, samples, 50))["portfolio_B"]
        self.assertEqual(b["counts"]["hedge_submit"], 2)
        self.assertEqual(b["longest_unpaired_ms"], 25 + 220 + 70 + 220)

    def test_faster_fill_changes_portfolio_opportunities_but_not_fixed_roots(self):
        data = tape(2)
        data["slots"]["s1"].update(opening_primary_qty="1", opened_ms=START)
        event(data, 500)["poll"] = ["s1"]
        trade(data, 90, "3")
        samples = observations(data)
        samples["hs0"]["post_only"][0]["arrival_ms"] = 80
        self.assertEqual(len(visible(calibrated_tape(data, samples, 50))["paired"]["roots"]), 2)
        report = analyze(dict(schema="pair_basis_latency_sensitivity_v1", tape=data, samples=samples))
        for name, case in report["cases"].items():
            v = case["scenarios"]["visible_ahead"]
            self.assertEqual(v["root_count"], 1)
            self.assertEqual(v["fixed_root_first_fills"]["A"], int(name != "shared"))
            self.assertEqual(v["portfolio_A"]["counts"]["exit_attempts"], 1 if name == "shared" else 2)

    def test_cancel_latency_and_ack_apply_to_partial_fill(self):
        data = tape()
        trade(data, 3710, "2.5")
        samples = observations(data)
        samples["hs0"]["cancel"] = [dict(arrival_ms=120, ack_ms=33)]
        a = visible(calibrated_tape(data, samples, 50))["portfolio_A"]
        self.assertEqual(a["counts"]["cancel_transit_fill"], 1)
        self.assertEqual(a["wait_union_ms"], 100 + 3500 + 120 + 33)
        self.assertEqual(a["longest_unpaired_ms"], 10 + 33 + 100)
        self.assertNotIn("cancel_transit_fill", visible(data)["portfolio_A"]["counts"])

    def test_no_fallback_for_mixed_or_incomplete_profiles(self):
        for issue in ("mixed", "missing", "extra", "empty", "boolean", "zero", "unpaired"):
            data = tape()
            v2 = calibrated_tape(data, observations(data), 50)
            rows = v2["latency_by_market"]
            if issue == "mixed":
                v2["arrival_ms"] = 20
            if issue == "missing":
                del rows["hs0"]["cancel"]
            if issue == "extra":
                rows["unused"] = rows["ps0"]
            if issue == "empty":
                rows["ps0"] = {}
            if issue in ("boolean", "zero"):
                rows["hs0"]["ioc"]["ack_ms"] = True if issue == "boolean" else 0
            if issue == "unpaired":
                del rows["ps0"]["ioc"]["arrival_ms"]
            with self.assertRaises(ValueError, msg=issue):
                replay(v2)

    def test_nearest_rank_sensitivity_is_aggregate_and_diagnostic(self):
        data = tape()
        samples = observations(data)
        samples["hs0"]["post_only"] = [dict(arrival_ms=i, ack_ms=101 - i) for i in range(1, 101)]
        p95 = calibrated_tape(data, samples, 95)
        self.assertEqual(p95["latency_by_market"]["hs0"]["post_only"], dict(arrival_ms=95, ack_ms=95))
        report = analyze(dict(schema="pair_basis_latency_sensitivity_v1", tape=data, samples=samples))
        self.assertEqual(report["minimum_samples_per_action"], 1)
        self.assertFalse(report["live_authorized"])
        self.assertEqual(set(report["cases"]), {"shared", "p50", "p95", "p99"})
        self.assertNotIn("hs0", canonical(report))
        self.assertNotIn("ps0", canonical(report))


if __name__ == "__main__":
    unittest.main()
