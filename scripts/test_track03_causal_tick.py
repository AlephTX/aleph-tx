"""Regression tests for availability-bound tick calibration in Track 03."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from track03_sim_kernel import admit_reference_books, normalize_public_trade, tick_warmup  # noqa: E402


def book(at: int, bid: float) -> tuple[int, float, float, float, float]:
    return (at, bid, 1.0, bid + 0.1, 1.0)


class TickWarmupTests(unittest.TestCase):
    def test_cutoff_is_exclusive_even_on_a_tie(self) -> None:
        rows = [book(350, 20), book(60_349, 19.95), book(60_350, 19.987), book(60_350, 19.98765)]
        self.assertEqual(tick_warmup(rows), (0.01, 60_350))

    def test_no_post_warmup_book(self) -> None:
        self.assertIsNone(tick_warmup([]))
        self.assertIsNone(tick_warmup([book(ms, 20) for ms in range(0, 60_000, 100)]))

    def test_sparse_sample_never_extends_warmup(self) -> None:
        integer_book = (5, 20.0, 1.0, 21.0, 1.0)
        self.assertEqual(tick_warmup([integer_book, book(80_000, 19.987)]), (1.0, 80_000))

    def test_dense_cutoff_uses_elapsed_time(self) -> None:
        rows = [book(ms, 20) for ms in range(500)]
        self.assertEqual(tick_warmup([*rows, book(501, 19.95), book(60_000, 20)]), (0.01, 60_000))

    def test_future_price_mutations_do_not_change_tick(self) -> None:
        for price in (20, 19.987, 19.98765, 19.98765432):
            self.assertEqual(tick_warmup([book(0, 19.9), book(60_000, price)]), (0.1, 60_000))

    def test_invalid_warmup_bid_rejected(self) -> None:
        for price in (float("nan"), float("inf"), 0.0, -1.0):
            with self.assertRaisesRegex(ValueError, "warmup bid"):
                tick_warmup([book(0, price), book(60_000, 20)])

    def test_warmup_ask_can_supply_precision(self) -> None:
        rows = [(0, 100.0, 1.0, 100.05, 1.0), (60_000, 100.0, 1.0, 100.0001, 1.0)]
        self.assertEqual(tick_warmup(rows), (0.01, 60_000))

    def test_inverted_availability_order_is_rejected(self) -> None:
        rows = [book(0, 100.0), book(60_000, 100.0), book(59_999, 100.0)]
        with self.assertRaisesRegex(ValueError, "ordered by availability"):
            tick_warmup(rows)

    def test_proxy_retains_precision_floor(self) -> None:
        self.assertEqual(tick_warmup([book(0, 19.12345678), book(60_000, 20)]), (1e-6, 60_000))


class AdmitReferenceBooksTests(unittest.TestCase):
    def test_admits_only_from_200th_valid_observation_and_is_prefix_invariant(self) -> None:
        base = [book(60_000 + i * 1_000, 100.0) for i in range(199)]
        self.assertEqual(admit_reference_books(base, 60_000, 400_000), (199, []))

        invalid = [
            (60_000 + 199 * 1_000, 100.0, 1.0, 100.0, 1.0),
            (60_000 + 200 * 1_000, float("nan"), 1.0, 101.0, 1.0),
        ]
        valid_200 = book(60_000 + 201 * 1_000, 99.0)
        later = book(60_000 + 202 * 1_000, 99.0)
        out_of_scope = [book(59_999, 98.0), book(400_001, 98.0)]

        rows = [*out_of_scope[:1], *base, *invalid, valid_200, later, *out_of_scope[1:]]
        count, admitted = admit_reference_books(rows, 60_000, 400_000)
        self.assertEqual(count, 201)
        self.assertEqual(admitted, [valid_200, later])
        self.assertEqual([r for r in admitted if r[0] <= 261_000], [valid_200])
        _, admitted_prefix = admit_reference_books([*base, *invalid, valid_200], 60_000, 261_000)
        self.assertEqual(admitted_prefix, [valid_200])

    def test_normalize_public_trade_rejects_unknown_and_non_finite(self) -> None:
        self.assertEqual(normalize_public_trade(100.5, 2.0, "BID"), ("BUY", 100.5, 2.0))
        self.assertEqual(normalize_public_trade(100.5, 2.0, "ask"), ("SELL", 100.5, 2.0))
        self.assertIsNone(normalize_public_trade(100.5, 2.0, "UNCLASSIFIED"))
        self.assertIsNone(normalize_public_trade(100.5, 2.0, ""))
        self.assertIsNone(normalize_public_trade(float("inf"), 2.0, "BUY"))
        self.assertIsNone(normalize_public_trade(100.5, float("nan"), "SELL"))
        self.assertIsNone(normalize_public_trade(0.0, 2.0, "BUY"))
