#!/usr/bin/env python3
"""Stdlib-only unit and same-tape parity tests for `scripts/track03_sim_kernel.py`."""

from __future__ import annotations

import subprocess
import sys
import unittest
from dataclasses import dataclass
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import research_track03_core4_hold_ablation as ab  # noqa: E402
import research_track03_full_universe_speedbump_mm as sb  # noqa: E402
import research_track03_multivenue_turnover as mv  # noqa: E402
from track03_sim_kernel import activate_resting_arrivals, process_maker_trade, weighted_markout_bps  # noqa: E402


@dataclass
class _DummyOrder:
    price: float
    remaining: float
    active_at_ms: int
    activated: bool = False
    queue_ahead: float = 0.0
    cancel_effective_ms: int | None = None


class Track03SimKernelTests(unittest.TestCase):
    def test_markouts_use_only_observed_rows_and_positive_weights(self) -> None:
        rows = [{}, {"bps": None, "den": 100.0}, {"bps": 7.0, "den": -2.0}, {"bps": 8.0, "den": 0.0}]
        self.assertIsNone(weighted_markout_bps(rows, "bps", "den"))
        rows += [{"bps": 2.0, "den": 1.0}, {"bps": 1.0, "den": 2.0}]
        self.assertEqual(weighted_markout_bps(rows, "bps", "den"), 1.333333)

    def test_stdlib_only_import_under_python_dash_s(self) -> None:
        proc = subprocess.run(
            [
                sys.executable,
                "-S",
                "-c",
                f"import sys; sys.path.insert(0, {str(SCRIPT_DIR)!r}); import track03_sim_kernel",
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_activate_and_trade_queue_depletion_through_and_cancel_in_flight(self) -> None:
        bid = _DummyOrder(price=100.00, remaining=1.0, active_at_ms=200)
        crossing_ask = _DummyOrder(price=100.00, remaining=1.0, active_at_ms=200)
        bid, ask, rej = activate_resting_arrivals(
            bid,
            crossing_ask,
            200,
            book_fresh=True,
            cur_bb=100.00,
            cur_ba=100.04,
            cur_bsz=4.0,
            cur_asz=3.0,
            tol_tick_25=0.0025,
            queue_ahead_fraction=0.5,
        )
        self.assertEqual(rej, 1)
        self.assertIsNone(ask)
        assert bid is not None
        self.assertTrue(bid.activated)
        self.assertAlmostEqual(bid.queue_ahead, 2.0)

        fills: list[tuple] = []

        def record_fill(ts, side, px, qty, role, mid, *, was_cancel_in_flight=False):
            fills.append((ts, side, px, qty, role, mid, was_cancel_in_flight))

        # First sell print at touch depletes 1.5 of 2.0 queue ahead -> 0 fills.
        bid, ask = process_maker_trade(
            bid,
            ask,
            300,
            "SELL",
            100.00,
            1.5,
            book_fresh=True,
            cur_bb=100.00,
            cur_ba=100.04,
            tol_tick_10=0.001,
            record_fill=record_fill,
        )
        self.assertEqual(fills, [])
        assert bid is not None
        self.assertAlmostEqual(bid.queue_ahead, 0.5)

        # Cancel requested (effective at 600); print at 400 overflows queue -> CIF partial fill.
        bid.cancel_effective_ms = 600
        bid, ask = process_maker_trade(
            bid,
            ask,
            400,
            "SELL",
            100.00,
            0.9,
            book_fresh=True,
            cur_bb=100.00,
            cur_ba=100.04,
            tol_tick_10=0.001,
            record_fill=record_fill,
        )
        self.assertEqual(len(fills), 1)
        self.assertEqual(fills[0][1], "BUY")
        self.assertAlmostEqual(fills[0][3], 0.4)
        self.assertTrue(fills[0][6])
        assert bid is not None
        self.assertAlmostEqual(bid.remaining, 0.6)

        # Strict trade-through finishes remaining 0.6 and clears resting order.
        bid, ask = process_maker_trade(
            bid,
            ask,
            450,
            "SELL",
            99.98,
            2.0,
            book_fresh=True,
            cur_bb=100.00,
            cur_ba=100.04,
            tol_tick_10=0.001,
            record_fill=record_fill,
        )
        self.assertIsNone(bid)
        self.assertEqual(len(fills), 2)
        self.assertAlmostEqual(fills[1][3], 0.6)
        self.assertTrue(fills[1][6])

        # Unknown aggressor side fails closed with ValueError.
        with self.assertRaisesRegex(ValueError, "unsupported trade side"):
            process_maker_trade(
                bid,
                ask,
                500,
                "UNKNOWN",
                100.00,
                1.0,
                book_fresh=True,
                cur_bb=100.00,
                cur_ba=100.04,
                tol_tick_10=0.001,
                record_fill=record_fill,
            )

    def test_single_trade_and_its_absolute_image_consume_the_queue_once(self) -> None:
        arm = sb.SpeedbumpArmConfig(
            name="fifo",
            queue_ahead_fraction=1.0,
            quote_usd=200.5,
            max_pos_usd=400.0,
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            terminal_flatten_lead_ms=0,
            use_oracle_anchor=False,
        )
        turnover = mv.TurnoverArmConfig(
            name="fifo",
            queue_ahead_fraction=1.0,
            quote_usd=200.5,
            max_pos_usd=400.0,
            ablation_group="synthetic",
        )
        for image_first in (True, False):
            for volume in (6, 11):
                events = [
                    dict(ts=t, kind="book", bb=100.0, ba=100.04, bsz=size, asz=10.0)
                    for t, size in [(0, 10), (250, 10), (500, 4), (800, 4)]
                ]
                events.insert(
                    3 if image_first else 2,
                    dict(ts=501 if image_first else 499, kind="trade", price=100.0, size=volume, side="SELL"),
                )
                # Arrival at +200 also occurs when no callback is scheduled at +250.
                for rows in (events, [e for e in events if e["ts"] != 250]):
                    stream = sb.prepare_replay_stream(rows)
                    for result in (
                        sb.simulate_prepared_arm(stream, 0.01, arm),
                        ab.simulate_core4_arm(stream, 0.01, arm),
                        mv.simulate_turnover_arm(rows, 0.01, turnover),
                    ):
                        self.assertEqual(result["maker_volume_usd"], max(0, volume - 10) * 100)

    def test_core4_and_full_universe_simulators_match_bit_for_bit_on_shared_tape(self) -> None:
        events = [
            {"ts": 0, "kind": "book", "bb": 100.00, "bsz": 2.0, "ba": 100.04, "asz": 2.0},
            {"ts": 500, "kind": "book", "bb": 100.00, "bsz": 2.0, "ba": 100.04, "asz": 2.0},
            {"ts": 800, "kind": "trade", "side": "SELL", "price": 100.00, "size": 1.5},
            {"ts": 900, "kind": "trade", "side": "SELL", "price": 100.00, "size": 2.5},
            {"ts": 1_200, "kind": "book", "bb": 100.01, "bsz": 2.0, "ba": 100.05, "asz": 2.0},
            {"ts": 1_300, "kind": "trade", "side": "BUY", "price": 100.05, "size": 3.0},
            {"ts": 1_600, "kind": "trade", "side": "BUY", "price": 100.07, "size": 1.5},
            {"ts": 2_000, "kind": "book", "bb": 100.02, "bsz": 2.0, "ba": 100.06, "asz": 2.0},
            {"ts": 2_500, "kind": "trade", "side": "SELL", "price": 99.98, "size": 2.0},
            {"ts": 3_000, "kind": "book", "bb": 100.00, "bsz": 2.0, "ba": 100.04, "asz": 2.0},
            {"ts": 3_500, "kind": "trade", "side": "BUY", "price": 100.06, "size": 2.0},
            {"ts": 4_500, "kind": "book", "bb": 100.01, "bsz": 5.0, "ba": 100.03, "asz": 5.0},
            {"ts": 5_500, "kind": "book", "bb": 100.01, "bsz": 5.0, "ba": 100.03, "asz": 5.0},
            {"ts": 6_500, "kind": "book", "bb": 100.01, "bsz": 5.0, "ba": 100.03, "asz": 5.0},
        ]
        stream = sb.prepare_replay_stream(events)
        arm = sb.SpeedbumpArmConfig(
            name="parity_check",
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            maker_fee_bps=0.2,
            taker_fee_bps=1.0,
            quote_usd=100.0,
            max_pos_usd=200.0,
            max_hold_ms=3_000,
            terminal_flatten_lead_ms=1_500,
            use_oracle_anchor=False,
        )
        r_sb = sb.simulate_prepared_arm(stream, 0.01, arm)
        r_ab = ab.simulate_core4_arm(stream, 0.01, arm)
        shared_keys = sorted(set(r_sb.keys()) & set(r_ab.keys()))
        self.assertGreaterEqual(len(shared_keys), 60)
        for key in shared_keys:
            self.assertEqual(r_sb[key], r_ab[key], f"parity mismatch on {key}")
        # Verify exact pre-refactor baseline figures preserved.
        self.assertEqual(r_sb["maker_fills"], 5)
        self.assertEqual(r_sb["taker_exits"], 1)
        self.assertAlmostEqual(r_sb["fee_usd"], 0.008009, places=6)
        self.assertTrue(r_sb["terminal_flat"])
        self.assertEqual(r_sb["terminal_residual_notional_usd"], 0.0)


if __name__ == "__main__":
    unittest.main()
