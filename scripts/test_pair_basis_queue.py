"""Synthetic checks for the optional, receipt-time level queue."""

import json
import random
import subprocess
import sys
import unittest
from copy import deepcopy
from decimal import Decimal as D
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from pair_basis_evidence import canonical, digest
from pair_basis_replay import QUEUE_SENSITIVITY, QUEUES, RISK_AVERSE, Tape, _run_replay, queue_sensitivity, summary
from pair_basis_replay_market import Order
from test_pair_basis_replay import NOW, branch, event, pair, tape, trade


def depth(data, at, qty, *, source=None, bid="99.98"):
    books = pair(NOW + at, h_bid=bid)
    books[1]["bids"][0][1] = qty
    books[1]["fx_ms"] = NOW
    if source is not None:
        books[1]["source_ms"] = NOW + source
    event(data, at)["books"]["s0"] = books


def risk(data):
    return _run_replay(data, queue_sensitivity=True)[0]["scenarios"][RISK_AVERSE]


def envelope(data):
    return {"schema": QUEUE_SENSITIVITY, "tape": data}


class QueueTests(unittest.TestCase):
    def test_optional_cli_freezes_reference_roots_and_preserves_original_scenarios(self):
        data = branch()
        original = deepcopy(data)
        default = summary(data)
        result = queue_sensitivity(envelope(data))
        self.assertEqual(data, original)
        self.assertEqual(tuple(default["scenarios"]), QUEUES)
        self.assertEqual(default["schema"], "pair_basis_dual_replay_v1")
        self.assertEqual(result["schema"], QUEUE_SENSITIVITY)
        self.assertFalse(result["complete"] or result["live_authorized"])
        cases = result["scenarios"]
        self.assertEqual({q: cases[q] for q in QUEUES}, default["scenarios"])
        self.assertEqual(len({c["policy_digest"] for c in cases.values()}), 3)
        self.assertEqual({c["root_count"] for c in cases.values()}, {1})
        roots = risk(data)["paired"]["roots"]
        self.assertEqual(result["baseline_roots_digest"], digest({"roots": roots}))
        self.assertEqual(cases[RISK_AVERSE]["portfolio_A"]["counts"]["cancel_transit_fill"], 1)
        self.assertEqual(
            cases[RISK_AVERSE]["portfolio_A"]["fill_markouts"], cases[QUEUES[0]]["portfolio_A"]["fill_markouts"]
        )
        cmd = [sys.executable, "-B", "-S", str(Path(__file__).with_name("pair_basis_replay.py"))]
        run = subprocess.run(cmd, input=canonical(envelope(data)), text=True, capture_output=True, check=True)
        self.assertEqual(json.loads(run.stdout), json.loads(canonical(result)))
        self.assertNotIn('"s0"', run.stdout)
        self.assertNotIn('"hs0"', run.stdout)
        bad = subprocess.run(cmd, input=canonical(dict(envelope(data), queue="extra")), text=True, capture_output=True)
        self.assertEqual((bad.returncode, json.loads(bad.stdout)), (2, {"status": "invalid_evidence"}))

    def test_cancel_tie_is_unknown_in_active_and_historical_paths(self):
        # Arrival 100, rest 3500, cancel transmission 100, ack 25 ms.
        for sell in (False, True):
            for receipt in (3700, 3710, 3900):
                for kind in ("at_limit", "through", "same_side", "outside"):
                    data = tape()
                    if sell:
                        data["slots"]["s0"]["opening_primary_qty"] = "-1"
                        event(data, 0)["books"]["s0"] = pair(NOW, p_bid="99.97", p_ask="99.98")
                    side = "buy" if sell != (kind == "same_side") else "sell"
                    limit = D("100" if sell else "99.98")
                    shift = {"through": 1, "outside": -1}.get(kind, 0) * (1 if sell else -1)
                    trade(data, receipt, "3", str(limit + D("0.01") * shift), side)
                    event(data, receipt)["prints"][0]["source_ms"] = NOW + 3700
                    cases = queue_sensitivity(envelope(data))["scenarios"]
                    for q, case in cases.items():
                        with self.subTest(sell=sell, receipt=receipt, kind=kind, queue=q):
                            a = case["portfolio_A"]
                            self.assertNotIn("maker_fill", a["counts"])
                            self.assertFalse(case["portfolio_B"]["gaps"])
                            if kind in ("at_limit", "through"):
                                self.assertIn("ambiguous_print_at_cancel", a["gaps"])
                                self.assertNotIn("late_cancel_print", a["gaps"])
                                self.assertIsNone(a["longest_unpaired_ms"])
                                self.assertIsNone(a["ending_equity_usd"])
                                self.assertIsNone(a["fill_markouts"])
                                self.assertIsNone(case["comparison"])
                                self.assertIsNone(case["model_delta_bp"])
                                if receipt < 3725:
                                    self.assertNotIn("zero_fill", a["counts"])
                            else:
                                self.assertFalse(a["gaps"])
                                self.assertEqual(a["counts"]["zero_fill"], 1)
                                self.assertIsNotNone(case["model_delta_bp"])

    def test_cancel_tie_neighbors_and_late_pre_cancel_print(self):
        for source, receipt in ((3699, 3699), (3699, 3700), (3699, 3900), (3701, 3701)):
            data = tape()
            trade(data, receipt, "3")
            event(data, receipt)["prints"][0]["source_ms"] = NOW + source
            for case in queue_sensitivity(envelope(data))["scenarios"].values():
                arm = case["portfolio_A"]
                self.assertNotIn("ambiguous_print_at_cancel", arm["gaps"])
                if source < receipt:
                    self.assertIn("late_cancel_print", arm["gaps"])
                    self.assertIsNone(case["model_delta_bp"])
                else:
                    self.assertFalse(arm["gaps"])
                    self.assertEqual(arm["counts"].get("maker_fill", 0), int(source == 3699))
                    self.assertIsNotNone(case["model_delta_bp"])

    def test_cancel_tie_remains_unknown_after_anchored_flat_exit(self):
        from pair_basis_replay import Arm

        data = tape()
        poll = event(data, 4000)
        poll["books"]["s0"] = pair(poll["ms"], p_bid="100.03", p_ask="100.04")
        poll["poll"] = ["s0"]
        trade(data, 5000, "3")
        event(data, 5000)["prints"][0]["source_ms"] = NOW + 3700
        t = Tape(data)
        roots = []
        Arm(t, False, QUEUES[0], roots=roots).run()
        for q in (*QUEUES, RISK_AVERSE):
            arm = Arm(t, False, q, anchor=roots[0]).run()
            self.assertTrue(arm.halted)
            self.assertIn("ambiguous_print_at_cancel", arm.gaps)
            self.assertFalse(any(arm.slots["s0"].positions))

    def test_new_liquidity_joins_behind_and_leaves_first(self):
        for last, expected in (("2", "0"), ("1.5", "0.5"), ("1", "1")):
            data = tape()
            depth(data, 200, "4")
            depth(data, 300, last)
            depth(data, 400, "10")
            trade(data, 500, "2")
            case = risk(data)
            self.assertEqual(case["paired"]["A"][0]["first_attempt_filled"], D(expected))
            self.assertEqual(case["portfolio_A"]["counts"].get("maker_fill", 0), int(D(expected) > 0))
            self.assertEqual(summary(data)["scenarios"]["visible_ahead"]["portfolio_A"]["open_slots"], 1)

    def test_delayed_or_tied_print_is_not_counted_as_a_second_reduction(self):
        for source in (150, 200):
            data = tape()
            depth(data, 200, "0.5")
            depth(data, 250, "5")
            trade(data, 300, "1.5")
            event(data, 300)["prints"][0]["source_ms"] = NOW + source
            trade(data, 400, "0.5")
            self.assertEqual(risk(data)["paired"]["A"][0]["first_attempt_filled"], 0)
            trade(data, 500, "0.3")
            trade(data, 600, "0.9")
            case = risk(data)
            self.assertEqual(case["paired"]["A"][0]["first_attempt_filled"], 1)
            self.assertEqual(case["portfolio_A"]["counts"]["maker_fill"], 2)
            self.assertEqual(case["portfolio_A"]["wait_union_ms"], 625)

    def test_no_lookahead_late_snapshot_or_touch_fill(self):
        data = tape()
        trade(data, 400, "1")
        depth(data, 500, "0.1", source=300)
        trade(data, 600, "1")
        depth(data, 700, "2", bid="99.97")  # Empty at our price, still within captured depth.
        trade(data, 800, "3", side="buy")
        trade(data, 900, "3", px="99.99")
        case = risk(data)
        self.assertEqual(case["portfolio_A"]["counts"]["zero_fill"], 1)
        self.assertEqual(case["paired"]["A"][0]["first_attempt_filled"], 0)
        self.assertEqual(case["gaps"], ["unverified_replay"])

    def test_ask_side_and_prior_simulated_consumption(self):
        data = tape()
        data["slots"]["s0"]["opening_primary_qty"] = "-1"
        for offset, qty in ((0, "2"), (200, "4"), (300, "1")):
            books = pair(NOW + offset, p_bid="99.97", p_ask="99.98")
            books[1]["asks"][0][1] = qty
            event(data, offset)["books"]["s0"] = books
        trade(data, 400, "2", "100", "buy")
        self.assertEqual(risk(data)["paired"]["A"][0]["first_attempt_filled"], 1)
        slot = Tape(data).slots["s0"]
        slot.refresh(NOW, event(data, 0)["books"]["s0"])
        book = slot.books[1]
        book.walk(1, D("0.7"), D(100), consume=True)
        self.assertEqual(book.queue(-1, D(100)), D("1.3"))
        self.assertEqual(book.queue(-1, D(100), displayed=True), 2)

    def test_missing_priority_or_regressed_execution_hides_outputs(self):
        for why in ("unknown_queue", "late_queue_book", "partial", "full", "missing_prints", "late_cancel_print"):
            data = tape()
            gap = why
            if why == "unknown_queue":
                depth(data, 300, "1", bid="99.99")
                depth(data, 400, "1")
                trade(data, 500, "5")
            elif why == "late_queue_book":
                depth(data, 300, "5", source=95)
                trade(data, 500, "5")
            elif why == "late_cancel_print":
                trade(data, 4000, "3")
                event(data, 4000)["prints"][0]["source_ms"] = NOW + 3650
            elif why == "missing_prints":
                data["prints_complete"] = False
            else:
                trade(data, 300, "3" if why == "full" else "1")
                trade(data, 900, "4")
                event(data, 900)["prints"][0]["source_ms"] = NOW + 250
                gap = "queue_trade_regression"
            case = queue_sensitivity(envelope(data))["scenarios"][RISK_AVERSE]
            self.assertIn(gap, case["gaps"], why)
            self.assertIsNone(case["model_delta_bp"])
            self.assertIsNone(case["portfolio_A"]["ending_equity_usd"])
            self.assertIsNone(case["portfolio_A"]["fill_markouts"])

    def test_randomized_book_first_delivery_matches_explicit_fifo(self):
        rng = random.Random(8123)
        slot = Tape(tape()).slots["s0"]
        for _ in range(100):
            order = Order(slot, True, 1, D(5), (D(1), D(1)), "post_only", D(1), 1, 2, queue=D(12))
            events = []
            for source in range(3, 33):
                volume = rng.randrange(20)
                order.observe_depth(source, D(volume))  # All reports delayed behind the books.
                events.append((source, 1, volume))
            for _ in range(10):
                events.append((rng.randrange(3, 36), 0, rng.randrange(1, 4)))
            # Independent reference in source order: trades first at ties,
            # append joins to the back, and cancel from the back.
            fifo = ["ahead"] * 12
            remaining = 5
            for source, book, volume in sorted(events):
                if book:
                    del fifo[volume:]
                    fifo.extend(["behind"] * (volume - len(fifo)))
                    continue
                ahead = fifo.count("ahead")
                expected = min(remaining, max(0, volume - ahead))
                filled = order.print_qty(-1, D(1), D(volume), source=source)
                self.assertEqual(filled, expected)
                remaining -= expected
                order.filled += filled
                del fifo[:volume]
                self.assertEqual(order.queue, fifo.count("ahead"))


if __name__ == "__main__":
    unittest.main()
