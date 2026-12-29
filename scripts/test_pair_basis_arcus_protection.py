"""Synthetic Arcus stop scenarios. No account, transport, clock or live order dependencies."""

import json
import subprocess
import sys
import unittest
from functools import partial
from itertools import product
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_arcus_protection as model


class ProtectionTests(unittest.TestCase):
    def test_fenced_baseline_and_hypotheses_remain_separate(self):
        report = model.exercise()
        self.assertEqual((report["ceiling_with_pending_intent"], report["untouched_pairs"]), (15, 22))
        base = report["no_prearmed_orders"]
        self.assertEqual(base["possible_exact_match_lots"], [0])
        self.assertEqual(base["residual_legs_range"], [44, 44])
        self.assertEqual(base["imbalanced_pairs_range"], [0, 0])
        routes = report["hypothetical_prearmed_orders"]
        self.assertEqual(set(routes), {"IOC_match_first", "IOC_cancel_first", "GTT_match_first", "GTT_cancel_first"})
        for race in routes.values():
            self.assertEqual(race["swept_before_mark_fills"], [0])
            hidden = race["empty_listing_only"]
            self.assertEqual(hidden["possible_fill_vectors"], 3**22)
            self.assertEqual(hidden["possible_exact_match_lots"], [])
            self.assertEqual(hidden["residual_legs_range"], [22, 44])
            self.assertEqual(hidden["imbalanced_pairs_range"], [0, 22])

    def test_inflight_cancel_versus_match_uses_both_orderings(self):
        for tif, depth in product(model.TIFS, range(3)):
            with self.subTest(tif=tif, depth=depth):
                canceled = model.protection(tif, "cancel_first", "in_flight", depth)
                matched = model.protection(tif, "match_first", "in_flight", depth)
                self.assertEqual(canceled, model.Outcome(0, False))
                self.assertEqual(matched, model.Outcome(depth, False))
                self.assertEqual(matched.imbalanced, depth > 0)
                self.assertEqual(matched.residual_legs, 1 if depth == 2 else 2)

    def test_untriggered_and_resting_remainders_are_visible(self):
        for tif, timing in product(model.TIFS, model.TIMINGS):
            self.assertEqual(model.protection(tif, timing, "no_sweep", None), model.Outcome(0, True))
            self.assertEqual(model.protection(tif, timing, "before_trigger", None), model.Outcome(0, False))
            for depth in range(3):
                uncovered = model.protection(tif, timing, "no_sweep", depth)
                self.assertEqual(uncovered.live_order, tif == "GTT" and depth < 2)
                swept = model.protection(tif, timing, "after_match", depth)
                self.assertEqual(swept, model.Outcome(depth, False))

    def test_compressed_vectors_match_brute_force_on_small_portfolios(self):
        for count in range(1, 5):
            for fills in ((0,), (1,), (2,), (0, 1), (1, 2), (0, 1, 2)):
                states = {model.Outcome(q, False) for q in fills}
                vectors = list(product(states, repeat=count))
                legs = [sum(o.residual_legs for o in v) for v in vectors]
                broken = [sum(o.imbalanced for o in v) for v in vectors]
                report = model.ambiguity(states, count)
                self.assertEqual(report["possible_fill_vectors"], len(vectors))
                self.assertEqual(report["residual_legs_range"], [min(legs), max(legs)])
                self.assertEqual(report["imbalanced_pairs_range"], [min(broken), max(broken)])
                self.assertEqual(report["possible_exact_match_lots"], list(fills) if len(fills) == 1 else [])

    def test_unbound_position_delta_cannot_identify_own_fill(self):
        controls = model.exercise()["disputed_ioc_controls"]
        for q, state in enumerate(("CANCELED", "PARTIALLY_FILLED", "FILLED")):
            row = controls[state]
            self.assertEqual(row["fills_consistent_with_position_alone"], list(range(q + 1)))
            self.assertEqual((row["filled_lots"], row["primary_lots_left"], row["hedge_lots_left"]), (q, 2 - q, 2))

    def test_impossible_phases_and_noninteger_sizes_rejected(self):
        for phase, depth in (
            ("in_flight", None),
            ("after_match", None),
            ("unknown", 0),
            ("no_sweep", True),
            ("no_sweep", -1),
            ("no_sweep", 3),
            ("no_sweep", json.loads("1.0")),
        ):
            with self.assertRaises(ValueError):
                model.protection("IOC", "match_first", phase, depth)
        for n in (0, -1, 24, False):
            with self.assertRaises(ValueError):
                model.ambiguity({model.Outcome(1, False)}, n)
        with self.assertRaises(ValueError):
            model.ambiguity(set(), 1)


class TerminalControlTests(unittest.TestCase):
    def setUp(self):
        self.partial = partial(
            model.terminal_lots, tif="IOC", state="PARTIALLY_FILLED", status="CANCELED", remaining=1, trades=((1, 1),)
        )

    def test_partial_ioc_terminal_and_resting_partial_is_open(self):
        self.assertEqual(self.partial(), 1)
        for tif in ("GTT", "GTC"):
            for status in ("OPEN", "CANCELED"):
                self.assertIsNone(self.partial(tif=tif, status=status))
            self.assertEqual(self.partial(tif=tif, state="CANCELED"), 1)

    def test_modify_cancel_and_acks_never_terminal(self):
        row = partial(self.partial, state="CANCELED", tif="GTC")
        for reason in ("MODIFY_CANCELED", "unrecognized"):
            self.assertIsNone(row(cancel_reason=reason))
        for status in ("ACK", "CANCEL_PENDING", "CANCEL_ACKNOWLEDGED", "UNTRIGGERED", "TPSL_TRIGGERED", "ADL"):
            self.assertIsNone(row(status=status))
        self.assertEqual(row(cancel_reason="MARKET_HALTED"), 1)

    def test_missing_contradictory_or_duplicate_trades_never_certify_fill(self):
        cases: tuple[dict[str, Any], ...] = (
            dict(trades=()),
            dict(trades=((1, 2),)),
            dict(trades=((True, 1),)),
            dict(remaining=True),
            dict(trades=((1, True),)),
            dict(remaining=-1),
            dict(remaining=0, status="FILLED", state="FILLED", trades=((1, 1), (1, 1))),
        )
        for changes in cases:
            self.assertIsNone(self.partial(**changes))

    def test_cli_never_passes_the_gate_or_reads_a_path(self):
        cmd = [sys.executable, "-BS", model.__file__]
        valid = subprocess.run([*cmd, "--synthetic"], capture_output=True)
        self.assertEqual(valid.returncode, 1)
        report = json.loads(valid.stdout)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertIs(report["synthetic"], True)
        self.assertIs(report["flat_verified"], False)
        self.assertIs(report["live_authorized"], False)
        self.assertEqual((report["arcus_submissions_after_fence"], report["e4_observations"]), (0, 0))
        invalid = subprocess.run([*cmd, "--synthetic", "untrusted_path"], capture_output=True)
        self.assertEqual(invalid.returncode, 2)
        self.assertNotIn(b"untrusted_path", invalid.stdout + invalid.stderr)


if __name__ == "__main__":
    unittest.main()
