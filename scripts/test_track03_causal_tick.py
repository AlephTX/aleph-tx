"""Regression tests for availability-bound tick calibration in Track 03."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from track03_sim_kernel import tick_warmup  # noqa: E402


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
        self.assertEqual(tick_warmup([book(5, 20), book(80_000, 19.987)]), (1.0, 80_000))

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

    def test_proxy_retains_precision_floor(self) -> None:
        self.assertEqual(tick_warmup([book(0, 19.12345678), book(60_000, 20)]), (1e-6, 60_000))
