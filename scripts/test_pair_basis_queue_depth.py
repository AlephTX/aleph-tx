"""Synthetic public receipt sequences. No archive or account inputs."""

import json
import sys
import unittest
from copy import deepcopy
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from pair_basis_queue_depth import review_local_depth, review_zero_depth

MARKET = "xyz:TEST"


def book(seq, source, *, qty="2", lag=10):
    stamp = source + lag
    return [0, MARKET, "message", stamp, stamp, seq, source, [[["20", qty]], [["21", qty]]]]


def trade(seq, source, *, side="A", px="20", qty="1", lag=10):
    stamp = source + lag
    return [0, MARKET, "message", stamp, stamp, seq, [[seq, source, side, px, qty]]]


def sample():
    orders = [dict(window=0, market=MARKET, side="buy", price="20", qty="2", arrival_ms=10000, cancel_ms=11600)]
    books = [book(j * 2, t) for j, t in enumerate((9800, 10400, 10850, 11150, 11610), 1)]
    return orders, books, [trade(3, 10200)]


class DepthTests(unittest.TestCase):
    def review(self, orders, books, trades):
        report = review_zero_depth(orders, iter(books + trades))
        self.assertEqual(report["status"], "DIAGNOSTIC_ONLY")
        self.assertNotIn(MARKET, json.dumps(report))
        for key in ("live_authorized", "coverage_verified", "e4_credit", "fitted", "scorable"):
            self.assertIs(report[key], False)
        return report["one_second"], report["full_lifetime"]

    def test_real_opposite_print_with_visible_queue_is_counted_once_per_horizon(self):
        for side in ("buy", "sell"):
            orders, books, ticks = sample()
            if side == "sell":
                orders[0].update(side="sell", price="21")
                ticks[0] = trade(3, 10200, side="B", px="21")
            for stats in self.review(orders, books, ticks):
                self.assertEqual(stats["eligible_ahead_and_print"], 1)
                self.assertEqual(stats["visible_preprint_and_ahead"], 1)
                self.assertEqual(stats["zero_positive"], 1)
                self.assertEqual(stats["risk_less_than_zero_ahead"], 1)
                self.assertEqual((stats["visible_positive"], stats["risk_averse_positive"]), (0, 0))

    def test_fixed_second_does_not_borrow_later_volume(self):
        orders, books, _ = sample()
        first, full = self.review(orders, books, [trade(9, 11300)])
        self.assertEqual((first["eligible"], first["eligible_ahead_and_print"]), (1, 0))
        self.assertEqual((full["eligible"], full["eligible_ahead_and_print"]), (1, 1))
        orders[0]["cancel_ms"] = 11000
        first, full = self.review(orders, books, [trade(3, 10200)])
        self.assertEqual(first["raw_exclusions"]["short_lifetime"], 1)
        self.assertEqual(full["eligible_ahead_and_print"], 1)

    def test_depth_only_changes_queue_strictly_before_print(self):
        orders, books, _ = sample()
        books[1] = book(4, 10400, qty="0.5")
        for stamp in (10400, 10450):
            first, _ = self.review(orders, books, [trade(5, stamp)])
            self.assertEqual(first["visible_positive"], 0)
            self.assertEqual(first["risk_averse_positive"], int(stamp > 10400))
            self.assertEqual(first["visible_preprint_and_ahead"], int(stamp > 10400))
        for ticks in ([], [trade(5, 10450, side="B")], [trade(5, 10450, px="21")]):
            first, _ = self.review(orders, books, ticks)
            self.assertEqual(first["raw_ahead_and_print"], 0)
            self.assertEqual(first["zero_positive"], 0)

    def test_raw_intersection_preserves_disqualifying_evidence(self):
        for reason in (
            "entry_tie",
            "stream_break",
            "stale_entry",
            "stale_book",
            "trade_clock",
            "late_print",
            "duplicate_print",
            "through_price",
            "window_visibility",
            "delayed_entry_book",
            "book_clock",
            "missing_tail",
            "duplicate_or_reversed_seq",
        ):
            with self.subTest(reason=reason):
                orders, books, ticks = sample()
                if reason == "entry_tie":
                    books.insert(1, book(2, 9990))
                elif reason == "stream_break":
                    ticks.append([0, MARKET, "subscribed", 10500, 10500, 5, []])
                elif reason == "stale_entry":
                    books[0] = book(2, 8999)
                elif reason == "stale_book":
                    del books[1:3]
                elif reason == "trade_clock":
                    ticks[0][3] = 10199
                elif reason == "late_print":
                    ticks[0] = trade(11, 10200, lag=4000)
                elif reason == "duplicate_print":
                    ticks[0][-1] *= 2
                elif reason == "through_price":
                    ticks.append(trade(5, 10500, px="19"))
                elif reason == "window_visibility":
                    books[1][-1] = [[["20.5", "1"]], [["21", "1"]]]
                elif reason == "delayed_entry_book":
                    books[1] = book(4, 9950, lag=460)
                elif reason == "book_clock":
                    books[1][3] = 10399
                elif reason == "missing_tail":
                    del books[3:]
                elif reason == "duplicate_or_reversed_seq":
                    ticks[0][5] = 2
                first, _ = self.review(orders, books, ticks)
                self.assertEqual((first["raw_ahead_and_print"], first["eligible_ahead_and_print"]), (1, 0))
                self.assertEqual(first["raw_exclusions"][reason], 1)
                self.assertEqual(first["zero_positive"], 0)

    def test_receipt_and_exchange_boundaries_are_strict(self):
        orders, books, _ = sample()
        for stamp in (10000, 11000):
            first, _ = self.review(orders, books, [trade(3 if stamp == 10000 else 7, stamp)])
            self.assertEqual(first["excluded"]["print_tie"], 1)
        first, full = self.review(orders, books, [trade(7, 10950, lag=50)])
        self.assertEqual(first["raw_exclusions"]["late_print"], 1)
        self.assertEqual(full["eligible_ahead_and_print"], 1)

    def test_missing_book_or_overlapping_orders_cannot_supply_a_queue(self):
        orders, books, trades = sample()
        first, _ = self.review(orders, books[1:], trades)
        self.assertEqual(first["excluded"]["missing_entry"], 1)
        first, _ = self.review(orders + deepcopy(orders), books, trades)
        self.assertEqual(first["raw_exclusions"]["overlapping_controls"], 2)
        self.assertEqual(first["eligible"], 0)

    def test_preceding_control_needs_a_newer_entry_image(self):
        orders, books, trades = sample()
        orders.append(dict(orders[0], arrival_ms=8000, cancel_ms=9800))
        first, _ = self.review(orders, books, trades)
        self.assertEqual(first["raw_exclusions"]["earlier_self_display"], 1)
        self.assertEqual(first["eligible_ahead_and_print"], 0)
        orders[1]["cancel_ms"] = 9799
        first, _ = self.review(orders, books, trades)
        self.assertEqual(first["eligible_ahead_and_print"], 1)

    def test_rollback_at_entry_cannot_hide_behind_a_later_receipt(self):
        orders, books, trades = sample()
        books.insert(0, book(1, 9800, lag=1))
        first, _ = self.review(orders, books, trades)
        self.assertEqual(first["raw_exclusions"]["entry_clock"], 1)
        self.assertEqual(first["eligible_ahead_and_print"], 0)

    def test_malformed_projection_never_credits_an_earlier_order(self):
        for case in ("quantity", "shape", "sequence", "extra", "direction"):
            orders, books, ticks = sample()
            if case == "quantity":
                ticks[0][-1][0][-1] = "0"
            elif case == "shape":
                books[0][-1][0][0] = {"20": "1"}
            elif case == "sequence":
                books[-1][5] = True
            elif case == "extra":
                orders[0]["private"] = "hidden"
            else:
                ticks[0][-1][0][2] = "unknown"
            report = review_zero_depth(orders, books + ticks)
            self.assertEqual(report["status"], "UNVERIFIED")
            self.assertNotIn("one_second", report)
            self.assertNotIn("hidden", json.dumps(report))


def local():
    row = dict(
        window=0,
        market=MARKET,
        side="buy",
        price="20",
        qty="0.5",
        other_qty="1.25",
        intent_ms=10000,
        resting_ms=10100,
        terminal_ms=11600,
    )
    marks = [book(2, 9800, qty="4"), book(4, 10400, qty="4"), book(6, 10900, qty="4"), book(8, 11300, qty="4")]
    return [row], marks, [trade(7, 11200), trade(9, 11400)]


class LocalSensitivityTests(unittest.TestCase):
    def review(self, orders, books, ticks):
        result = review_local_depth(orders, iter(books + ticks))
        self.assertEqual(result["status"], "LOCAL_DIAGNOSTIC_ONLY")
        self.assertNotIn(MARKET, json.dumps(result))
        for flag in (
            "scorable",
            "fitted",
            "exchange_clocks_verified",
            "terminal_verified",
            "coverage_verified",
            "live_authorized",
            "e4_credit",
        ):
            self.assertIs(result[flag], False)
        return result["counts"], result["excluded"]

    def test_prior_and_current_haircut_on_entire_post_ack_bracket(self):
        for side in ("buy", "sell"):
            rows, books, ticks = local()
            if side == "sell":
                rows[0].update(side=side, price="21")
                for t in ticks:
                    t[-1][0][2:4] = ["B", "21"]
            c, reasons = self.review(rows, books, ticks)
            self.assertFalse(reasons)
            for key in (
                "diagnosed",
                "raw_nonzero_and_print",
                "after_first_second_only",
                "multiple_prints",
                "prior_self_possible",
                "entry_above_prior_self",
                "entry_above_prior_and_trades",
                "minimum_above_all_self_and_trades",
            ):
                self.assertEqual(c[key], 1)
            for key in (
                "fixed_positive",
                "capped_positive",
                "stress_fixed_positive",
                "stress_capped_positive",
                "stress_models_disagree",
            ):
                self.assertEqual(c[key], 0)

    def test_quantity_equality_cannot_exhaust_more_than_the_level(self):
        orders, books, ticks = local()
        for qty in ("3.75", "3.7499999999999999999999999999999999999999"):
            books[0] = book(2, 9800, qty=qty)
            c, _ = self.review(orders, books, ticks)
            self.assertEqual(c["diagnosed"], 1)
            self.assertEqual(c["minimum_above_all_self_and_trades"], 0)
            self.assertEqual(c["fixed_positive"], 0)
            self.assertEqual(c["stress_fixed_positive"], int(qty != "3.75"))
            self.assertEqual(c["stress_changes_hit"], int(qty != "3.75"))

    def test_strictly_earlier_visibility_can_separate_the_stressed_models(self):
        rows, books, ticks = local()
        books[1] = book(4, 10400, qty="2.8")
        c, _ = self.review(rows, books, ticks)
        self.assertEqual(c["diagnosed"], 1)
        self.assertEqual(c["stress_models_disagree"], 1)
        self.assertEqual((c["stress_fixed_positive"], c["stress_capped_positive"]), (0, 1))
        self.assertEqual((c["fixed_positive"], c["capped_positive"]), (0, 0))
        # The last book was not known when the first print arrived.
        books[1] = book(4, 10400, qty="4")
        books[-1] = book(8, 11300, qty="2.8")
        c, _ = self.review(rows, books, ticks)
        self.assertEqual(c["stress_capped_positive"], 0)
        c, _ = self.review(rows, books, ticks[:1])
        self.assertEqual(c["minimum_above_all_self_and_trades"], 1)

    def test_local_receipt_boundaries_do_not_credit_late_prints(self):
        for stamp, lag, reason in (
            (10050, 5, "outside_ack_interval"),
            (10100, 10, "outside_ack_interval"),
            (11600, 0, "outside_ack_interval"),
            (11590, 10, "late_print"),
            (11599, 4000, "late_print"),
        ):
            rows, books, _ = local()
            ticks = [trade(3 if stamp <= 10100 else 9, stamp, lag=lag)]
            c, why = self.review(rows, books, ticks)
            self.assertEqual(c["diagnosed"], 0)
            self.assertEqual(why[reason], 1)
        rows, books, _ = local()
        c, _ = self.review(rows, books, [trade(7, 11100)])
        self.assertEqual((c["diagnosed"], c["after_first_second_only"]), (1, 0))

    def test_ambiguous_depth_or_print_provenance_never_enters_stress(self):
        for reason in (
            "ambiguous_preprint",
            "delayed_entry_book",
            "stale_book",
            "entry_clock",
            "duplicate_print",
            "duplicate_or_reversed_seq",
            "receipt_clock",
            "through_price",
            "stream_break",
            "visibility",
            "missing_entry",
        ):
            with self.subTest(reason=reason):
                rows, books, ticks = local()
                if reason == "ambiguous_preprint":
                    books[2] = book(6, 11200, lag=0)
                elif reason == "delayed_entry_book":
                    books[1] = book(4, 9999, lag=51)
                elif reason == "stale_book":
                    del books[1:3]
                elif reason == "entry_clock":
                    books.insert(0, book(1, 9800, lag=1))
                elif reason == "duplicate_print":
                    ticks[0][-1] *= 2
                elif reason == "duplicate_or_reversed_seq":
                    ticks[0][5] = 6
                elif reason == "receipt_clock":
                    ticks[0][3] = 10800
                elif reason == "through_price":
                    ticks.append(trade(11, 11500, px="19"))
                elif reason == "stream_break":
                    books.insert(1, [0, MARKET, "disconnect", 10200, 10200, 3, 0, []])
                elif reason == "visibility":
                    books[1][-1][0][0][0] = "20.5"
                elif reason == "missing_entry":
                    books.pop(0)
                c, why = self.review(rows, books, ticks)
                self.assertEqual(c["diagnosed"], 0)
                self.assertEqual(why[reason], 1)

    def test_fixed_local_intent_cannot_hide_contaminating_predecessor(self):
        rows, books, ticks = local()
        rows.append(dict(rows[0], intent_ms=9100, resting_ms=9200, terminal_ms=9800, qty="1.26"))
        c, why = self.review(rows, books, ticks)
        self.assertEqual(why["understated_other_qty"], 1)
        self.assertEqual(c["diagnosed"], 0)
        rows[0]["other_qty"] = "1.26"
        c, _ = self.review(rows, books, ticks)
        self.assertEqual(c["diagnosed"], 1)
        rows[-1]["terminal_ms"] = 10000
        c, why = self.review(rows, books, ticks)
        self.assertEqual(why["overlap"], 2)
        self.assertEqual(c["diagnosed"], 0)

    def test_local_and_exchange_observations_do_not_mix(self):
        controls, books, ticks = sample()
        rows, _, _ = local()
        for method, orders in ((review_zero_depth, rows), (review_local_depth, controls)):
            result = method(orders, books + ticks)
            self.assertEqual(result["status"], "UNVERIFIED")
            self.assertNotIn("counts", result)
        for bad in (
            {"other_qty": -1},
            {"other_qty": "-1"},
            {"other_qty": "inf"},
            {"resting_ms": True},
            {"arrival_ms": 10000},
            {"terminal_ms": 10100},
        ):
            result = review_local_depth([dict(rows[0], **bad)], books + ticks)
            self.assertEqual(result["status"], "UNVERIFIED")
            self.assertNotIn("counts", result)
