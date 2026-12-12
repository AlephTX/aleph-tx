#!/usr/bin/env python3
"""Synthetic tests for the Track 01 lead-lag study and Track 02 maker-hedge replay."""

from __future__ import annotations

import json
import math
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

try:
    import numpy as np  # noqa: E402
except ImportError:  # pragma: no cover - stdlib-only offline CI
    np = None  # type: ignore[assignment]

import lakehouse_grid as lg  # noqa: E402
import replay_maker_hedge_basis as mh  # noqa: E402
import research_funding_carry as fc  # noqa: E402
import research_lead_lag_hybrid as hl  # noqa: E402
import research_lead_lag_quant as ll  # noqa: E402
import research_shielded_maker_hedge as sm  # noqa: E402


def _random_walk(n, seed, step_bps=1.0):
    rng = np.random.default_rng(seed)
    return 100.0 * np.exp(np.cumsum(rng.normal(0.0, step_bps * 1e-4, n)))


@unittest.skipIf(np is None, "numpy not installed")
class GridTests(unittest.TestCase):
    def test_build_grid_is_causal_and_tracks_age(self):
        cols = {
            "b": np.array([9, 10, 12]),  # bucket 9 precedes t0 -> seeds index 0
            "bid": np.array([1.0, 2.0, 3.0]),
            "ask": np.array([1.1, 2.1, 3.1]),
            "bsz": np.ones(3),
            "asz": np.ones(3),
        }
        g = lg.build_grid(cols, {"raw_events": 3, "max_gap_ms": 0}, 1000, 1500, 100)
        self.assertEqual(list(g.bid), [2.0, 2.0, 3.0, 3.0, 3.0])
        self.assertEqual(list(g.age_steps), [0, 1, 0, 1, 2])

    def test_ema_causal_excludes_current_sample(self):
        out = lg.ema_causal(np.array([0.0, 10.0, 10.0]), 0.5)
        self.assertEqual(list(out), [0.0, 0.0, 5.0])


@unittest.skipIf(np is None, "numpy not installed")
class LeadLagTests(unittest.TestCase):
    def _run(self, ref, tgt_mid, delay=3):
        n = len(ref)
        half = 0.5e-4 * tgt_mid
        return ll.simulate_lead_lag(
            ref, tgt_mid - half, tgt_mid + half, np.zeros(n, int), np.zeros(n, int),
            theta_bps=2.0, hold_steps=10, alpha=1 - math.exp(-0.1 / 2.0), delay_steps=delay,
            fee_bps=0.0, warmup_steps=100, decision_steps=n, max_age_steps=50,
        )

    def test_profitable_when_target_lags_reference_beyond_delay(self):
        ref = _random_walk(20_000, 1, step_bps=2.0)
        tgt = np.concatenate([np.full(8, ref[0]), ref[:-8]])  # target lags 8 steps
        r = self._run(ref, tgt)
        self.assertGreater(r["trades"], 50)
        self.assertGreater(r["net_bps_mean"], 0.5)

    def test_no_edge_when_target_leads(self):
        tgt = _random_walk(20_000, 2, step_bps=2.0)
        ref = np.concatenate([np.full(8, tgt[0]), tgt[:-8]])  # reference lags: signal is stale
        r = self._run(ref, tgt)
        self.assertLess(r["net_bps_mean"], 0.0)

    def test_select_params_requires_min_trades_and_positive_mean(self):
        grid = [{"trades": 10, "net_bps_mean": 5.0, "net_bps_total": 50.0},
                {"trades": 40, "net_bps_mean": -1.0, "net_bps_total": -40.0}]
        self.assertIsNone(ll.select_params(grid))
        grid.append({"trades": 40, "net_bps_mean": 0.5, "net_bps_total": 20.0})
        self.assertEqual(ll.select_params(grid)["net_bps_total"], 20.0)

    def test_stale_entry_is_skipped_and_counted(self):
        n = 80
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        ref[20] = 100.10  # +10 bps deviation at i=20; delay=2 -> entry e=22
        ref_age = np.zeros(n, int)
        tgt_age = np.zeros(n, int)
        tgt_age[22] = 10  # stale at arrival e=22 (> max_age_steps=5)
        r = ll.simulate_lead_lag(
            ref, tgt_mid - 0.001, tgt_mid + 0.001, ref_age, tgt_age,
            theta_bps=2.0, hold_steps=5, alpha=0.01, delay_steps=2,
            fee_bps=0.0, warmup_steps=10, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r["trades"], 0)
        self.assertEqual(r["stale_entry_skips"], 1)
        self.assertEqual(r["deferred_exits"], 0)
        self.assertEqual(r["unsettled_exits"], 0)

    def test_deferred_exit_waits_for_fresh_quote_without_overlap(self):
        n = 80
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        # Signal persists across steps 20..30; entry at e=22, planned exit x_orig=27.
        ref[20:31] = 100.10
        # Exit quotes are stale on steps 27..30, then fresh at step 31 at 99.90 (-10 bps).
        ref[31:] = 99.90
        tgt_mid[31:] = 99.90
        ref_age = np.zeros(n, int)
        tgt_age = np.zeros(n, int)
        tgt_age[27:31] = 10  # > max_age_steps=5
        r = ll.simulate_lead_lag(
            ref, tgt_mid - 0.001, tgt_mid + 0.001, ref_age, tgt_age,
            theta_bps=2.0, hold_steps=5, alpha=0.0, delay_steps=2,
            fee_bps=0.0, warmup_steps=10, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r["trades"], 1)
        self.assertEqual(r["deferred_exits"], 1)
        self.assertEqual(r["unsettled_exits"], 0)
        self.assertLess(r["net_bps_mean"], -9.0)

    def test_unsettled_exit_counts_and_breaks_when_stream_ends_stale(self):
        n = 50
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        ref[20:30] = 100.10
        ref_age = np.zeros(n, int)
        tgt_age = np.zeros(n, int)
        tgt_age[27:] = 10  # stale from planned exit through end
        r = ll.simulate_lead_lag(
            ref, tgt_mid - 0.001, tgt_mid + 0.001, ref_age, tgt_age,
            theta_bps=2.0, hold_steps=5, alpha=0.0, delay_steps=2,
            fee_bps=0.0, warmup_steps=10, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r["trades"], 0)
        self.assertEqual(r["unsettled_exits"], 1)

    def test_exit_on_revert_defers_stale_exit(self):
        n = 80
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        ref[20:23] = 100.10  # entry i=20 -> e=22; reverts at 23 -> exit sent 23+2=25
        ref[28:] = 100.05
        tgt_age = np.zeros(n, int)
        ref_age = np.zeros(n, int)
        tgt_age[25:28] = 10  # stale at revert exit 25..27, fresh at 28
        tgt_mid[28:] = 100.05
        r = ll.simulate_lead_lag(
            ref, tgt_mid - 0.001, tgt_mid + 0.001, ref_age, tgt_age,
            theta_bps=2.0, hold_steps=20, alpha=0.0, delay_steps=2,
            fee_bps=0.0, warmup_steps=10, decision_steps=n, max_age_steps=5,
            exit_on_revert=True,
        )
        self.assertEqual(r["trades"], 1)
        self.assertEqual(r["deferred_exits"], 1)
        self.assertGreater(r["net_bps_mean"], 4.0)


@unittest.skipIf(np is None, "numpy not installed")
class MakerHedgeTests(unittest.TestCase):
    def _books(self, n, mk_mid, hd_mid, half=0.005):
        z = np.zeros(n, int)
        return mk_mid - half, mk_mid + half, z, hd_mid - half, hd_mid + half, z

    def _sim(self, books, trades, **kw):
        params = dict(t0_ms=0, e0_bps=2.0, alpha=0.01, improve=False, tick=0.01,
                      maker_delay_ms=0, hedge_delay_ms=0, maker_fee_bps=0.0,
                      maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, warmup_steps=10,
                      decision_steps=10_000, max_age_steps=50)
        params.update(kw)
        return mh.simulate_maker_hedge(*books, trades, **params)

    def test_strict_trade_through_fill_is_hedged_and_round_trip_profits(self):
        n = 200
        mid = np.full(n, 100.0)
        books = self._books(n, mid, mid)
        # bid cap = 99.995*exp(-2bp) -> 99.97; a sell print at 99.96 fills it, a buy print
        # at 100.04 later fills the ask (cap 100.005*exp(2bp) -> 100.03 with q=+1 skew).
        trades = {"ts": np.array([5_050, 9_050]), "sgn": np.array([-1, 1]),
                  "px": np.array([99.96, 100.04]), "sz": np.array([100.0, 100.0])}
        r = self._sim(books, trades)
        self.assertEqual((r["fills_bid"], r["fills_ask"]), (1, 1))
        self.assertGreater(r["pnl_usd"], 0.0)
        self.assertAlmostEqual(r["terminal_clips"], 0.0, places=6)

    def test_at_touch_print_does_not_fill(self):
        n = 200
        mid = np.full(n, 100.0)
        books = self._books(n, mid, mid)
        trades = {"ts": np.array([5_050]), "sgn": np.array([-1]),
                  "px": np.array([99.97]), "sz": np.array([100.0])}
        self.assertEqual(self._sim(books, trades)["fills"], 0)

    def test_lead_beta_avoids_toxic_fill_when_maker_moved_first(self):
        n = 200
        mk = np.full(n, 100.0)
        hd = np.full(n, 100.0)
        mk[50:] = 99.90  # maker venue drops 10 bp at step 50; hedge follows at step 52
        hd[52:] = 99.90
        books = self._books(n, mk, hd)
        trades = {"ts": np.array([5_150]), "sgn": np.array([-1]),
                  "px": np.array([99.88]), "sz": np.array([100.0])}
        base = self._sim(books, trades, e0_bps=1.0, hedge_delay_ms=300)
        lead = self._sim(books, trades, e0_bps=1.0, hedge_delay_ms=300, lead_beta=1.0)
        self.assertEqual(base["fills_bid"], 1)
        self.assertLess(base["mean_hedge_slip_bps"], -5.0)
        self.assertEqual(lead["fills"], 0)

    def test_same_bucket_partial_prints_hedge_at_individual_arrival_times(self):
        z = np.zeros(4, int)
        books = (
            np.array([100.0, 100.0, 100.0, 101.0]),
            np.array([102.0, 102.0, 102.0, 103.0]),
            z,
            np.array([100.0, 100.0, 96.0, 98.0]),
            np.array([102.0, 102.0, 98.0, 100.0]),
            z,
        )
        kw = dict(
            t0_ms=0,
            e0_bps=0.0,
            alpha=0.5,
            improve=False,
            tick=1.0,
            maker_delay_ms=40,
            hedge_delay_ms=20,
            maker_fee_bps=0.0,
            maker_taker_fee_bps=0.0,
            hedge_fee_bps=0.0,
            warmup_steps=1,
            decision_steps=2,
            max_age_steps=1,
            clip_usd=1_000.0,
        )
        # Unsorted second print in same bucket k=1 (240..340 ms) still fills after 241 ms
        # and hedges causally at 339+20=359 ms (k=2 bid=96) instead of inheriting 261 ms (bid=100).
        px = np.array([99.0, 99.0])
        sz = np.array([5.0, 5.0])
        sgn = np.array([-1, -1])
        early = mh.simulate_maker_hedge(
            *books,
            {"ts": np.array([241, 279]), "px": px, "sz": sz, "sgn": sgn},
            **kw,
        )
        late_unsorted = mh.simulate_maker_hedge(
            *books,
            {"ts": np.array([339, 241]), "px": px, "sz": sz, "sgn": sgn},
            **kw,
        )
        self.assertEqual(early["fills"], 1)
        self.assertEqual(late_unsorted["fills"], 1)
        self.assertAlmostEqual(early["pnl_usd"], 9.9, places=4)
        self.assertAlmostEqual(late_unsorted["pnl_usd"], -9.9, places=4)
        # Clip cap consumes earlier timestamp (241 ms -> bid=100) before 339 ms.
        capped = mh.simulate_maker_hedge(
            *books,
            {"ts": np.array([339, 241]), "px": px, "sz": sz, "sgn": sgn},
            **{**kw, "clip_usd": 495.0},
        )
        self.assertAlmostEqual(capped["pnl_usd"], 4.95, places=4)

    def test_stale_hedge_timeout_and_eof_keep_maker_fill_and_flag_unhedged(self) -> None:
        def _run(steps: int, refresh: int | None) -> dict:
            mk_bid = np.full(steps, 99.0)
            mk_ask = np.full(steps, 103.0)
            mk_age = np.zeros(steps, dtype=np.int32)
            hd_bid = np.full(steps, 100.0)
            hd_ask = np.full(steps, 102.0)
            hd_age = np.zeros(steps, dtype=np.int32)
            hd_age[52:] = 2
            hd_bid[52:] = 98.0
            hd_ask[52:] = 102.0
            if refresh is not None:
                hd_age[refresh:] = 0
                hd_bid[refresh:] = 96.0
                hd_ask[refresh:] = 102.0
            trades = {
                "ts": np.array([5140, 5240], dtype=np.int64),
                "px": np.array([98.0, 98.0]),
                "sz": np.array([10.0, 10.0]),
                "sgn": np.array([-1, -1], dtype=np.int8),
            }
            return mh.simulate_maker_hedge(
                mk_bid,
                mk_ask,
                mk_age,
                hd_bid,
                hd_ask,
                hd_age,
                trades,
                t0_ms=0,
                e0_bps=100.5,
                alpha=0.1,
                improve=False,
                tick=0.01,
                lead_beta=0.0,
                maker_delay_ms=40,
                hedge_delay_ms=100,
                maker_fee_bps=0.0,
                maker_taker_fee_bps=0.0,
                hedge_fee_bps=0.0,
                warmup_steps=50,
                decision_steps=2,
                max_age_steps=1,
                clip_usd=495.0,
                q_max=10,
                skew_bps=0.0,
            )

        inside = _run(700, 652)
        outside = _run(700, 653)
        eof = _run(56, None)

        self.assertEqual(inside["fills"], 2)
        self.assertEqual(inside["maker_notional_usd"], 990.0)
        self.assertEqual(inside["total_notional_usd"], 1970.0)
        self.assertAlmostEqual(inside["pnl_usd"], -40.0, places=4)
        self.assertEqual(inside["unhedged_fills"], 0)
        self.assertEqual(inside["unhedged_notional_usd"], 0.0)
        self.assertTrue(inside["hedge_complete"])
        self.assertEqual(inside["hedge_stale_book_events"], 1)

        for name, unhedged in (("outside", outside), ("eof", eof)):
            self.assertEqual(unhedged["fills"], 2)
            self.assertEqual(unhedged["maker_notional_usd"], 990.0)
            self.assertEqual(unhedged["total_notional_usd"], 1490.0)
            self.assertEqual(unhedged["unhedged_fills"], 1)
            self.assertEqual(unhedged["unhedged_notional_usd"], 495.0)
            self.assertFalse(unhedged["hedge_complete"])
            self.assertEqual(unhedged["hedge_stale_book_events"], 1)
            self.assertAlmostEqual(unhedged["terminal_valuation_pnl_usd"], -10.0, places=4)
            if name == "outside":
                self.assertTrue(unhedged["terminal_drain_verified"])
                self.assertEqual(unhedged["terminal_drain_status"], "verified")
                self.assertAlmostEqual(unhedged["pnl_usd"], -10.0, places=4)
                self.assertAlmostEqual(unhedged["verified_terminal_pnl_usd"], -10.0, places=4)
            else:
                self.assertFalse(unhedged["terminal_drain_verified"])
                self.assertEqual(unhedged["terminal_drain_status"], "unverified_stale_quote")
                self.assertIsNone(unhedged["pnl_usd"])
                self.assertIsNone(unhedged["verified_terminal_pnl_usd"])
                self.assertAlmostEqual(unhedged["entry_cash_net_fees_usd"], -490.0, places=4)
                self.assertAlmostEqual(unhedged["terminal_maker_qty"], 10.0, places=6)
                self.assertAlmostEqual(unhedged["terminal_hedge_qty"], -5.0, places=6)
                self.assertEqual(unhedged["terminal_hedge_bbo_age_ms"], 200)

        bad_best = {"fills": mh.MIN_FILLS, "pnl_usd": 50.0, "hedge_complete": False, "terminal_drain_verified": True}
        stale_drain_best = {
            "fills": mh.MIN_FILLS,
            "pnl_usd": None,
            "hedge_complete": True,
            "terminal_drain_verified": False,
            "terminal_valuation_pnl_usd": 50.0,
        }
        good_best = {"fills": mh.MIN_FILLS, "pnl_usd": 10.0, "hedge_complete": True, "terminal_drain_verified": True}
        self.assertEqual(mh.select_params([bad_best, stale_drain_best, good_best]), good_best)
        self.assertIsNone(mh.select_params([bad_best, stale_drain_best]))

    def test_hedge_arrival_after_recording_cutoff_stays_unhedged_even_when_last_bucket_fresh(self) -> None:
        maker_bid = np.array([100, 100, 100, 100, 100, 103, 103, 103], dtype=float)
        hedge_bid = np.array([102, 102, 102, 102, 102, 102, 98, 102], dtype=float)
        ages = np.zeros(8, dtype=int)
        books = (maker_bid, maker_bid + 2, ages, hedge_bid, hedge_bid + 2, ages)

        def _run(steps: int, second_fill_ms: int) -> dict:
            trades = {
                "ts": np.array([341, second_fill_ms], dtype=np.int64),
                "px": np.array([99.0, 99.0]),
                "sz": np.array([5.0, 5.0]),
                "sgn": np.array([-1, -1], dtype=np.int8),
            }
            return mh.simulate_maker_hedge(
                *(item[:steps] for item in books),
                trades,
                t0_ms=0,
                e0_bps=1.0,
                alpha=0.1,
                improve=False,
                tick=0.01,
                maker_delay_ms=40,
                hedge_delay_ms=230,
                maker_fee_bps=0.0,
                maker_taker_fee_bps=0.0,
                hedge_fee_bps=0.0,
                warmup_steps=1,
                decision_steps=5,
                max_age_steps=mh.MAX_AGE_MS // mh.STEP_MS,
            )

        # Short cutoff is 600 ms (6 * 100 ms); 370 -> 600 ms is last causal endpoint.
        for second_ts in (369, 370):
            in_window = _run(6, second_ts)
            self.assertEqual(in_window["fills"], 1)
            self.assertEqual(in_window["maker_notional_usd"], 990.0)
            self.assertEqual(in_window["total_notional_usd"], 1999.8)
            self.assertEqual(in_window["unhedged_fills"], 0)
            self.assertTrue(in_window["hedge_complete"])
            self.assertEqual(in_window["hedge_stale_book_events"], 0)

        # 601 ms and 699 ms still map to unclamped bucket index 5 (= n - 1), while
        # 700 ms and 769 ms exceed index n - 1; all arrive after the 600 ms capture cutoff.
        for second_ts, expected_fills in ((371, 1), (469, 2), (470, 2), (539, 2)):
            past_eof = _run(6, second_ts)
            self.assertEqual(past_eof["fills"], expected_fills)
            self.assertEqual(past_eof["maker_notional_usd"], 990.0)
            self.assertEqual(past_eof["total_notional_usd"], 1494.9)
            self.assertEqual(past_eof["unhedged_fills"], 1)
            self.assertEqual(past_eof["unhedged_notional_usd"], 495.0)
            self.assertFalse(past_eof["hedge_complete"])
            self.assertEqual(past_eof["hedge_stale_book_events"], 0)

        extended = _run(8, 539)
        self.assertEqual(extended["fills"], 2)
        self.assertEqual(extended["maker_notional_usd"], 990.0)
        self.assertEqual(extended["total_notional_usd"], 1980.0)
        self.assertAlmostEqual(extended["pnl_usd"], -9.9, places=4)
        self.assertEqual(extended["unhedged_fills"], 0)
        self.assertTrue(extended["hedge_complete"])

    def test_stale_hedge_seek_matches_hedge_prints_at_actual_exec_time(self) -> None:
        steps = 12
        mk_bid = np.full(steps, 100.0)
        mk_ask = np.full(steps, 102.0)
        mk_age = np.zeros(steps, dtype=int)
        hd_bid = np.full(steps, 100.0)
        hd_ask = np.full(steps, 102.0)
        hd_age = np.zeros(steps, dtype=int)
        # Stale from j=3..6, becomes fresh at j=7 (t_exec_ms = (7+1)*100 = 800 ms).
        hd_age[3:7] = 5
        hd_bid[7:] = 100.0
        trades = {
            "ts": np.array([250], dtype=np.int64),
            "px": np.array([99.0]),
            "sz": np.array([5.0]),
            "sgn": np.array([-1], dtype=np.int8),
        }
        # Print at 450 ms (pre-seek t_h=450) has price 50.0 (stale period),
        # while print at 820 ms (post-seek t_exec_ms=800) has price 101.0.
        hedge_prints = {
            "ts": np.array([450, 820], dtype=np.int64),
            "px": np.array([50.0, 101.0]),
            "sgn": np.array([-1, -1], dtype=np.int8),
        }
        res = mh.simulate_maker_hedge(
            mk_bid, mk_ask, mk_age, hd_bid, hd_ask, hd_age,
            trades,
            hedge_prints=hedge_prints,
            t0_ms=0, e0_bps=0.0, alpha=0.5, improve=False, tick=1.0,
            maker_delay_ms=40, hedge_delay_ms=200,
            maker_fee_bps=0.0, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0,
            warmup_steps=1, decision_steps=3, max_age_steps=1,
            clip_usd=500.0, print_window_ms=100,
        )
        self.assertEqual(res["fills"], 1)
        self.assertEqual(res["hedge_stale_book_events"], 1)
        self.assertEqual(res["hedge_print_checked"], 1)
        # Must use 820 ms print (101.0 vs h_px 100.0 -> +1.0/unit = +4.95), NOT 450 ms (50.0).
        self.assertAlmostEqual(res["pnl_print_hedge_usd"] - res["pnl_usd"], 4.95, places=4)

    def test_stale_and_invalid_terminal_quotes_fail_closed_while_flat_stays_verified(self) -> None:
        steps = 10
        mk_bid = np.full(steps, 100.0)
        mk_ask = np.full(steps, 102.0)
        mk_age = np.zeros(steps, dtype=int)
        hd_bid = np.full(steps, 101.0)
        hd_ask = np.full(steps, 101.2)
        hd_age = np.zeros(steps, dtype=int)
        trades = {
            "ts": np.array([250], dtype=np.int64),
            "px": np.array([99.0]),
            "sz": np.array([10.0]),
            "sgn": np.array([-1], dtype=np.int8),
        }
        hedge_prints = {
            "ts": np.array([380], dtype=np.int64),
            "px": np.array([101.5]),
            "sgn": np.array([-1], dtype=np.int8),
        }
        kw = {
            "t0_ms": 0,
            "e0_bps": 0.0,
            "alpha": 0.1,
            "improve": False,
            "tick": 0.01,
            "maker_delay_ms": 40,
            "hedge_delay_ms": 100,
            "maker_fee_bps": 0.0,
            "maker_taker_fee_bps": 0.0,
            "hedge_fee_bps": 1.0,
            "warmup_steps": 1,
            "decision_steps": 3,
            "max_age_steps": 1,
            "clip_usd": 500.0,
            "hedge_prints": hedge_prints,
        }

        # 1. Entry hedge succeeds, but terminal hedge quote is stale (age=3 > max_age_steps=1).
        hd_age_stale = hd_age.copy()
        hd_bid_stale = hd_bid.copy()
        hd_ask_stale = hd_ask.copy()
        hd_age_stale[-1] = 3
        hd_bid_stale[-1] = 101.0
        hd_ask_stale[-1] = 103.0
        stale = mh.simulate_maker_hedge(
            mk_bid, mk_ask, mk_age, hd_bid_stale, hd_ask_stale, hd_age_stale, trades, **kw
        )
        self.assertTrue(stale["hedge_complete"])
        self.assertFalse(stale["terminal_drain_verified"])
        self.assertEqual(stale["terminal_drain_status"], "unverified_stale_quote")
        self.assertIsNone(stale["pnl_usd"])
        self.assertIsNone(stale["verified_terminal_pnl_usd"])
        self.assertIsNone(stale["pnl_bps_of_maker_notional"])
        self.assertIsNone(stale["pnl_print_hedge_usd"])
        self.assertEqual(stale["terminal_hedge_bbo_age_ms"], 300)
        self.assertAlmostEqual(stale["terminal_maker_qty"], 5.0, places=6)
        self.assertAlmostEqual(stale["terminal_hedge_qty"], -5.0, places=6)
        # Entry cash: -5*100 + 5*101 - 5*101*1e-4 = +4.9495; drain valuation adds +5*100 - 5*103 - 5*103*1e-4 = -15.0515
        self.assertAlmostEqual(stale["entry_cash_net_fees_usd"], 4.9495, places=4)
        self.assertAlmostEqual(stale["terminal_valuation_pnl_usd"], -10.102, places=4)
        json.dumps(stale, allow_nan=False)

        # 2. Invalid (NaN) terminal quote fails closed without emitting NaN into JSON.
        hd_bid_nan = hd_bid.copy()
        hd_ask_nan = hd_ask.copy()
        hd_bid_nan[-1] = float("nan")
        hd_ask_nan[-1] = float("nan")
        invalid = mh.simulate_maker_hedge(
            mk_bid, mk_ask, mk_age, hd_bid_nan, hd_ask_nan, hd_age, trades, **kw
        )
        self.assertTrue(invalid["hedge_complete"])
        self.assertFalse(invalid["terminal_drain_verified"])
        self.assertEqual(invalid["terminal_drain_status"], "unverified_invalid_quote")
        self.assertIsNone(invalid["pnl_usd"])
        self.assertIsNone(invalid["verified_terminal_pnl_usd"])
        self.assertIsNone(invalid["terminal_valuation_pnl_usd"])
        self.assertIsNone(invalid["mtm_before_drain_usd"])
        self.assertIsNone(invalid["drain_cost_usd"])
        self.assertIsNone(invalid["modeled_drain_fees_usd"])
        self.assertAlmostEqual(invalid["entry_cash_net_fees_usd"], 4.9495, places=4)
        json.dumps(invalid, allow_nan=False)

        # 3. Round-trip back to flat stays verified="flat" even if terminal quote is stale + NaN.
        mk_bid_flat = mk_bid.copy()
        mk_ask_flat = mk_ask.copy()
        mk_bid_flat[2:] = 98.0
        mk_ask_flat[2:] = 100.0
        hd_bid_flat = hd_bid.copy()
        hd_ask_flat = hd_ask.copy()
        hd_bid_flat[2:] = 99.0
        hd_ask_flat[2:] = 99.2
        mk_bid_flat[-1] = float("nan")
        mk_age_flat = mk_age.copy()
        mk_age_flat[-1] = 99
        hd_age_flat = hd_age.copy()
        hd_age_flat[-1] = 99
        trades_flat = {
            "ts": np.array([250, 350], dtype=np.int64),
            "px": np.array([99.0, 101.0]),
            "sz": np.array([10.0, 10.0]),
            "sgn": np.array([-1, 1], dtype=np.int8),
        }
        flat = mh.simulate_maker_hedge(
            mk_bid_flat, mk_ask_flat, mk_age_flat, hd_bid_flat, hd_ask_flat, hd_age_flat, trades_flat, **kw
        )
        self.assertEqual(flat["fills"], 2)
        self.assertTrue(flat["hedge_complete"])
        self.assertTrue(flat["terminal_drain_verified"])
        self.assertEqual(flat["terminal_drain_status"], "flat")
        self.assertAlmostEqual(flat["terminal_maker_qty"], 0.0, places=8)
        self.assertAlmostEqual(flat["terminal_hedge_qty"], 0.0, places=8)
        self.assertAlmostEqual(flat["pnl_usd"], flat["entry_cash_net_fees_usd"], places=4)
        self.assertAlmostEqual(flat["verified_terminal_pnl_usd"], flat["entry_cash_net_fees_usd"], places=4)
        json.dumps(flat, allow_nan=False)


class MakerHedgeReportTests(unittest.TestCase):
    def test_missing_out_of_sample_windows_are_not_reported_as_evaluated(self) -> None:
        data = {"continuous_10h": True, "maker_prints": 20, "span_h": 10, "max_gap_ms": 0, "cadence": {}}
        pair = next(entry for entry in mh.PAIRS if entry[4] == "crypto")
        for missing in ((), ("w24",), ("w23",), ("w24", "w23")):
            loaded = [data, *(None if name in missing else data for name in ("w24", "w23"))]
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "report.json"
                with (
                    patch.object(sys, "argv", ["replay", "--output", str(output)]),
                    patch.object(mh, "PAIRS", (pair,)),
                    patch.object(mh.lg, "connect"),
                    patch.object(mh, "load_pair", side_effect=loaded),
                    patch.object(
                        mh, "run_variant",
                        side_effect=lambda *args: {
                            "fills": mh.MIN_FILLS,
                            "pnl_usd": 1.0,
                            "hedge_complete": True,
                            "terminal_drain_verified": True,
                        },
                    ),
                    patch("builtins.print"),
                ):
                    self.assertEqual(mh.main(), 0)
                record = json.loads(output.read_text())["pairs"][0]
                self.assertEqual(record["status"], "missing_oos_data" if missing else "evaluated")
                self.assertEqual(record["oos_hedge_complete"], not missing)
                self.assertEqual(record["oos_terminal_drain_verified"], not missing)
                for name in missing:
                    self.assertEqual(record[name], {"status": "missing"})

    @unittest.skipIf(np is None, "numpy not installed")
    def test_stale_terminal_drain_is_not_reported_as_evaluated_in_cli_report(self) -> None:
        from types import SimpleNamespace

        pair = next(entry for entry in mh.PAIRS if entry[5] == "arcus>lighter_rh QQQ")

        def _make_window(*, count: int, stale_terminal_hedge: bool) -> dict:
            steps = 9_101
            mk_bid = np.full(steps, 100.0)
            mk_ask = np.full(steps, 102.0)
            mk_age = np.zeros(steps, dtype=int)
            hd_bid = np.full(steps, 101.0)
            hd_ask = np.full(steps, 101.1)
            hd_age = np.zeros(steps, dtype=int)
            if stale_terminal_hedge:
                hd_age[-1] = 60  # 6,000 ms > MAX_AGE_MS (5,000 ms) at terminal step
            times = np.arange(count, dtype=np.int64) * 100 + 900_150
            buys = np.arange(count) % 2 == 0
            return {
                "mk": SimpleNamespace(bid=mk_bid, ask=mk_ask, age_steps=mk_age, cadence={}),
                "hd": SimpleNamespace(bid=hd_bid, ask=hd_ask, age_steps=hd_age, cadence={}),
                "trades": {
                    "ts": times,
                    "px": np.where(buys, 99.0, 103.0),
                    "sz": np.full(count, 5.0),
                    "sgn": np.where(buys, -1, 1),
                },
                "hedge_prints": None,
                "cadence": {"maker": {}, "hedge": {}},
                "t0": 0,
                "tick": 0.01,
                "continuous_10h": True,
                "maker_prints": count,
                "span_h": 10.0,
                "max_gap_ms": {"maker": 100, "hedge": 100},
            }

        for stale_w24 in (True, False):
            loaded = [
                _make_window(count=24, stale_terminal_hedge=False),
                _make_window(count=25, stale_terminal_hedge=stale_w24),
                _make_window(count=24, stale_terminal_hedge=False),
            ]
            with self.subTest(stale_w24=stale_w24), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "report.json"
                with (
                    patch.object(sys, "argv", ["replay", "--output", str(output)]),
                    patch.object(mh, "PAIRS", (pair,)),
                    patch.object(mh.lg, "connect"),
                    patch.object(mh, "load_pair", side_effect=loaded),
                    patch("builtins.print"),
                ):
                    self.assertEqual(mh.main(), 0)
                record = json.loads(output.read_text())["pairs"][0]
                self.assertTrue(record["oos_hedge_complete"])
                if stale_w24:
                    self.assertEqual(record["status"], "evaluated_unverified_terminal_drain")
                    self.assertFalse(record["oos_terminal_drain_verified"])
                    self.assertIsNone(record["w24"]["pnl_usd"])
                    self.assertEqual(record["w24"]["terminal_drain_status"], "unverified_stale_quote")
                    self.assertIsNotNone(record["w24"]["terminal_valuation_pnl_usd"])
                    self.assertFalse(record["w24"]["arcus_level0_2p25_terminal_drain_verified"])
                    self.assertIsNone(record["w24"]["arcus_level0_2p25"])
                else:
                    self.assertEqual(record["status"], "evaluated")
                    self.assertTrue(record["oos_terminal_drain_verified"])
                    self.assertIsNotNone(record["w24"]["pnl_usd"])
                    self.assertTrue(record["w24"]["arcus_level0_2p25_terminal_drain_verified"])
                    self.assertIsNotNone(record["w24"]["arcus_level0_2p25"])


class FundingCarryTests(unittest.TestCase):
    H = fc.HOUR

    def _series(self, n, rate, mark=100.0, drift=0.0):
        return {i * self.H: (rate, mark * (1 + drift * i)) for i in range(n)}

    def test_persistent_differential_is_harvested_net_of_costs(self):
        a = self._series(200, 1.0)  # A pays 1 bp/h more than B
        b = self._series(200, 0.0)
        r = fc.simulate_pair(a, b, half_life_h=6, mult=1.0, rt_cost_bps=4.0,
                             start_ms=0, end_ms=200 * self.H)
        self.assertEqual(r["entries"], 1)
        self.assertGreater(r["funding_bps"], 190)
        self.assertAlmostEqual(r["cost_bps"], 4.0)
        self.assertGreater(r["net_bps"], 180)

    def test_entry_is_causal_and_needs_hurdle(self):
        a = self._series(50, 0.05)
        b = self._series(50, 0.0)
        r = fc.simulate_pair(a, b, half_life_h=6, mult=1.0, rt_cost_bps=4.0,
                             start_ms=0, end_ms=50 * self.H)
        self.assertEqual(r["entries"], 0)  # 0.05 bp/h * 24 h < 4 bp round trip

    def test_basis_loss_and_gap_force_exit(self):
        a = self._series(100, 1.0, drift=0.001)  # shorted leg rallies 10 bp/h -> basis loss
        b = self._series(100, 0.0)
        r = fc.simulate_pair(a, b, half_life_h=6, mult=1.0, rt_cost_bps=0.0,
                             start_ms=0, end_ms=100 * self.H)
        self.assertLess(r["basis_bps"], 0)
        gap = {t: v for t, v in a.items() if not (40 * self.H <= t < 50 * self.H)}
        r2 = fc.simulate_pair(gap, b, half_life_h=6, mult=1.0, rt_cost_bps=0.0,
                              start_ms=0, end_ms=100 * self.H)
        self.assertGreaterEqual(r2["entries"], 2)

    def test_canonical_symbols_and_cost(self):
        self.assertEqual(fc.canon("trade_xyz", "xyz:NVDA"), "NVDA")
        self.assertEqual(fc.canon("trade_xyz", "xyz:SP500"), "SPX")
        self.assertEqual(fc.pair_cost("lighter", "hyperliquid", "crypto"), 2 * (4.5 + 2.0))


class HybridAndShieldedTests(unittest.TestCase):
    @unittest.skipIf(np is None, "numpy not installed")
    def test_hybrid_passive_exit_captures_spread_and_l1_depth_caps_usd(self):
        n = 300
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        bid = tgt_mid - 0.05  # 10 bp wide spread!
        ask = tgt_mid + 0.05
        bsz = np.full(n, 6.0)   # $600 L1 notional -> 0.5 * L1 = $300 cap
        asz = np.full(n, 6.0)
        age = np.zeros(n, int)
        ref[50:55] = 100.08  # +8 bp pulse -> single Long entry at step 53 (t=5400ms, ask=100.05)
        # Passive buy-aggressor trade-through strictly above 100.05 at t=6000ms exits passively!
        prints = {"ts": np.array([6_000]), "sgn": np.array([1]), "px": np.array([100.06]), "sz": np.array([5.0])}
        r_pass = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, age, age, prints, t0_ms=0, theta_bps=3.0, hold_steps=50,
            alpha=0.05, delay_steps=3, taker_fee_bps=0.0, exit_mode="passive_static_touch",
            warmup_steps=10, decision_steps=n,
        )
        empty_prints = {
            "ts": np.array([]),
            "sgn": np.array([]),
            "px": np.array([]),
            "sz": np.array([]),
        }
        r_taker = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, age, age, empty_prints,
            t0_ms=0, theta_bps=3.0, hold_steps=50, alpha=0.05, delay_steps=3, taker_fee_bps=0.0,
            exit_mode="taker_only", warmup_steps=10, decision_steps=n,
        )
        self.assertEqual(r_pass["trades"], 1)
        self.assertEqual(r_pass["passive_fills"], 1)
        # Entry at 100.05, passive exit at 100.05 -> 0 bp; taker exit at 99.95 -> -10 bp!
        self.assertGreater(r_pass["net_bps_mean"], r_taker["net_bps_mean"])
        # L1 cap ($300) < $1000 clip: taker loss should be $300 * (-10bp) = -$0.30, NOT -$1.00.
        self.assertAlmostEqual(r_taker["clip_pnl_usd"]["1000"], r_taker["clip_pnl_usd"]["500"], places=4)
        self.assertLess(abs(r_taker["clip_pnl_usd"]["1000"]), 0.35)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_shielded_maker_blocks_toxic_binance_move_inside_speedbump(self):
        n = 400
        mk_mid = np.full(n, 100.0)
        hd_mid = np.full(n, 100.0)
        ref_mid = np.full(n, 100.0)
        # External reference crashes -10 bps at step 101 (t=5100ms), 150ms BEFORE toxic fill at 5250ms,
        # and both Lighter maker & hedge reprice down to 99.90 by hedge fill time (5250+330ms = 5580ms).
        ref_mid[101:] = 99.90
        mk_mid[110:] = 99.90
        hd_mid[108:] = 99.90
        z = np.zeros(n, int)
        mt = {"ts": np.array([5_250]), "sgn": np.array([-1]), "px": np.array([99.95]), "sz": np.array([10.0])}
        unsh = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, z, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=20, decision_steps=n,
        )
        sh = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, z, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=2.5,
            warmup_steps=20, decision_steps=n,
        )
        self.assertEqual(unsh["fills"], 1)
        self.assertLess(unsh["pnl_usd"], 0.0)
        self.assertEqual(sh["fills"], 0)
        self.assertEqual(sh["blocked_toxic"], 1)
        import json
        json.dumps({"unsh": unsh, "sh": sh}, allow_nan=False)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hybrid_stale_entry_deferred_and_unsettled_exit_no_overlap(self):
        n = 80
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        bid = tgt_mid - 0.001
        ask = tgt_mid + 0.001
        sz = np.full(n, 50.0)
        ref_age = np.zeros(n, int)

        # 1. Stale arrival at e=22
        tgt_age = np.zeros(n, int)
        ref[20] = 100.10
        tgt_age[22] = 10
        r_stale = hl.simulate_hybrid(
            ref, bid, ask, sz, sz, ref_age, tgt_age, None,
            t0_ms=0, theta_bps=2.0, hold_steps=5, alpha=0.01, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only", warmup_steps=10,
            decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r_stale["trades"], 0)
        self.assertEqual(r_stale["stale_entry_skips"], 1)

        # 2. Deferred exit blocks overlapping candidate while waiting for fresh quote
        ref[:] = 100.0
        ref[20:31] = 100.10
        ref[31:] = 99.90
        tgt_age = np.zeros(n, int)
        tgt_age[27:31] = 10  # planned exit 27 stale until 31
        bid2 = bid.copy()
        ask2 = ask.copy()
        bid2[31:] = 99.90 - 0.001
        ask2[31:] = 99.90 + 0.001
        r_def = hl.simulate_hybrid(
            ref, bid2, ask2, sz, sz, ref_age, tgt_age, None,
            t0_ms=0, theta_bps=2.0, hold_steps=5, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only", warmup_steps=10,
            decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r_def["trades"], 1)
        self.assertEqual(r_def["deferred_exits"], 1)
        self.assertEqual(r_def["unsettled_exits"], 0)
        self.assertLess(r_def["net_bps_mean"], -9.0)

        # 3. Unsettled exit when stale through end
        tgt_age_end = np.zeros(n, int)
        tgt_age_end[27:] = 10
        r_uns = hl.simulate_hybrid(
            ref, bid, ask, sz, sz, ref_age, tgt_age_end, None,
            t0_ms=0, theta_bps=2.0, hold_steps=5, alpha=0.01, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only", warmup_steps=10,
            decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r_uns["trades"], 0)
        self.assertEqual(r_uns["unsettled_exits"], 1)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_shielded_maker_unhedged_stale_skip_and_cross_stablecoin_drag(self):
        n = 1_500
        mk_mid = np.full(n, 100.0)
        hd_mid = np.full(n, 100.0)
        ref_mid = np.full(n, 100.0)
        z = np.zeros(n, int)
        # Fill at t=2_050ms -> k=40 (<= 1_500); hedge time j ~ (2050+330)//50 - 1 = 46
        mt = {"ts": np.array([2_050]), "sgn": np.array([-1]), "px": np.array([99.95]), "sz": np.array([10.0])}

        # 1. Hedge stays stale past the 1_200-step scan -> skipped cleanly with zero ledger mutation
        hd_age_stale = np.zeros(n, int)
        hd_age_stale[45:] = 999
        r_skip = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, hd_age_stale, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=20, decision_steps=n, max_age_steps=50,
        )
        self.assertEqual(r_skip["fills"], 0)
        self.assertEqual(r_skip["unhedged_stale_skips"], 1)
        self.assertEqual(r_skip["maker_notional_usd"], 0.0)
        self.assertEqual(r_skip["pnl_usd"], 0.0)

        # 2. Cross-stablecoin drag (1 bp and 2 bp) reduces PnL proportionally to maker_notional_usd
        r0 = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, z, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=20, decision_steps=n, cross_stablecoin_bps=0.0,
        )
        r1 = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, z, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=20, decision_steps=n, cross_stablecoin_bps=1.0,
        )
        r2 = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, z, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=20, decision_steps=n, cross_stablecoin_bps=2.0,
        )
        self.assertEqual(r0["fills"], 1)
        self.assertGreater(r0["maker_notional_usd"], 0.0)
        self.assertAlmostEqual(r0["pnl_usd"] - r1["pnl_usd"], r0["maker_notional_usd"] * 1e-4, places=3)
        self.assertAlmostEqual(r0["pnl_usd"] - r2["pnl_usd"], r0["maker_notional_usd"] * 2e-4, places=3)

    def test_shielded_discover_windows_respects_max_window(self):
        import tempfile
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for _w, cid in (
                (19, "tokyo-crypto-20261123T061504Z-w19"),
                (24, "tokyo-crypto-20261125T093007Z-w24"),
                (25, "tokyo-crypto-20261125T194507Z-w25"),
            ):
                base = root / "parquet/bbo_quotes/collector_region=tokyo/venue=lighter/utc_date=2026-11-25"
                (base / f"campaign_id={cid}").mkdir(parents=True, exist_ok=True)
            self.assertEqual(sorted(sm.discover_windows(root, "crypto", max_window=24).keys()), [19, 24])
            self.assertEqual(sorted(sm.discover_windows(root, "crypto", max_window=25).keys()), [19, 24, 25])

    @unittest.skipIf(np is None, "numpy not installed")
    def test_shielded_maker_cutoff_and_terminal_drain_fail_closed(self):
        n = 30
        mk_bid = np.full(n, 100.0)
        mk_ask = np.full(n, 102.0)
        hd_bid = np.full(n, 101.0)
        hd_ask = np.full(n, 101.1)
        ref_mid = np.full(n, 100.0)
        z = np.zeros(n, int)
        # n=30, STEP_MS=50 -> t_end_ms=1_500ms; k=22 is at [1150, 1200)+40=[1190, 1240).
        # Trade at 1200ms has hedge time t_h = 1200 + 330 = 1530ms > t_end_ms (1500ms),
        # so it must skip cleanly rather than clamping to the last fresh bucket n - 1.
        cutoff_mt = {
            "ts": np.array([1_200], dtype=np.int64),
            "sgn": np.array([-1]),
            "px": np.array([99.0]),
            "sz": np.array([10.0]),
        }
        r_cut = sm.simulate_shielded_maker_hedge(
            mk_bid, mk_ask, z, hd_bid, hd_ask, z, ref_mid, z, cutoff_mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=1, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r_cut["fills"], 0)
        self.assertEqual(r_cut["unhedged_stale_skips"], 1)
        self.assertEqual(r_cut["terminal_drain_status"], "flat")
        self.assertTrue(r_cut["terminal_drain_verified"])

        # Hedged entry at ts=200ms (k=2, j=8) followed by stale terminal hedge quote.
        mt = {
            "ts": np.array([200], dtype=np.int64),
            "sgn": np.array([-1]),
            "px": np.array([99.0]),
            "sz": np.array([12.0]),
        }
        hp = {
            "ts": np.array([560], dtype=np.int64),
            "sgn": np.array([-1]),
            "px": np.array([101.5]),
            "sz": np.array([5.0]),
        }
        hd_age_stale = z.copy()
        hd_age_stale[-1] = 10  # 500ms > max_age_steps(5)*50=250ms
        hd_ask_stale = hd_ask.copy()
        hd_ask_stale[-1] = 103.0
        r_stale = sm.simulate_shielded_maker_hedge(
            mk_bid, mk_ask, z, hd_bid, hd_ask_stale, hd_age_stale, ref_mid, z, mt, hp,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=1.0, shield_bps=None,
            warmup_steps=1, decision_steps=n, max_age_steps=5, clip_usd=500.0,
        )
        self.assertEqual(r_stale["fills"], 1)
        self.assertFalse(r_stale["terminal_drain_verified"])
        self.assertEqual(r_stale["terminal_drain_status"], "unverified_stale_quote")
        self.assertIsNone(r_stale["pnl_usd"])
        self.assertIsNone(r_stale["verified_terminal_pnl_usd"])
        self.assertIsNone(r_stale["pnl_print_hedge_usd"])
        self.assertEqual(r_stale["terminal_hedge_bbo_age_ms"], 500)
        self.assertIsNotNone(r_stale["terminal_valuation_pnl_usd"])
        self.assertAlmostEqual(r_stale["terminal_maker_qty"], 5.0, places=6)
        self.assertAlmostEqual(r_stale["terminal_hedge_qty"], -5.0, places=6)
        json.dumps(r_stale, allow_nan=False)

        # Invalid NaN terminal hedge quote fails closed without NaN JSON leak.
        hd_bid_nan = hd_bid.copy()
        hd_ask_nan = hd_ask.copy()
        hd_bid_nan[-1] = float("nan")
        hd_ask_nan[-1] = float("nan")
        r_nan = sm.simulate_shielded_maker_hedge(
            mk_bid, mk_ask, z, hd_bid_nan, hd_ask_nan, z, ref_mid, z, mt, hp,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=1.0, shield_bps=None,
            warmup_steps=1, decision_steps=n, max_age_steps=5, clip_usd=500.0,
        )
        self.assertFalse(r_nan["terminal_drain_verified"])
        self.assertEqual(r_nan["terminal_drain_status"], "unverified_invalid_quote")
        self.assertIsNone(r_nan["pnl_usd"])
        self.assertIsNone(r_nan["terminal_valuation_pnl_usd"])
        json.dumps(r_nan, allow_nan=False)

        # Negative age sentinel fails closed (never treated as fresh).
        hd_age_neg = z.copy()
        hd_age_neg[-1] = -1
        r_neg_age = sm.simulate_shielded_maker_hedge(
            mk_bid, mk_ask, z, hd_bid, hd_ask, hd_age_neg, ref_mid, z, mt, hp,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=1.0, shield_bps=None,
            warmup_steps=1, decision_steps=n, max_age_steps=5, clip_usd=500.0,
        )
        self.assertFalse(r_neg_age["terminal_drain_verified"])
        self.assertEqual(r_neg_age["terminal_drain_status"], "unverified_stale_quote")
        self.assertIsNone(r_neg_age["pnl_usd"])

        # Empty BBO (n == 0) fails closed, while n > 0 with 0 trades returns full flat schema (pnl_usd == 0.0).
        empty_f = np.array([], dtype=float)
        empty_i = np.array([], dtype=int)
        r_empty_sh = sm.simulate_shielded_maker_hedge(
            empty_f, empty_f, empty_i, empty_f, empty_f, empty_i, empty_f, empty_i, None, None,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=1.0, shield_bps=None,
            warmup_steps=1, decision_steps=0, max_age_steps=5,
        )
        self.assertFalse(r_empty_sh["terminal_drain_verified"])
        self.assertEqual(r_empty_sh["terminal_drain_status"], "unverified_invalid_quote")
        self.assertIsNone(r_empty_sh["pnl_usd"])

        r_empty_mk = mh.simulate_maker_hedge(
            empty_f, empty_f, empty_i, empty_f, empty_f, empty_i, None,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, improve=False,
            maker_delay_ms=50, hedge_delay_ms=100,
            maker_fee_bps=0.0, maker_taker_fee_bps=0.0, hedge_fee_bps=1.0,
            warmup_steps=1, decision_steps=0, max_age_steps=5,
        )
        self.assertFalse(r_empty_mk["terminal_drain_verified"])
        self.assertEqual(r_empty_mk["terminal_drain_status"], "unverified_invalid_quote")
        self.assertIsNone(r_empty_mk["pnl_usd"])

        r_zero_trades_mk = mh.simulate_maker_hedge(
            mk_bid, mk_ask, z, hd_bid, hd_ask, z, None,
            t0_ms=0, e0_bps=2.0, alpha=0.1, tick=0.01, improve=False,
            maker_delay_ms=50, hedge_delay_ms=100,
            maker_fee_bps=0.0, maker_taker_fee_bps=0.0, hedge_fee_bps=1.0,
            warmup_steps=1, decision_steps=n, max_age_steps=5,
        )
        self.assertTrue(r_zero_trades_mk["terminal_drain_verified"])
        self.assertEqual(r_zero_trades_mk["terminal_drain_status"], "flat")
        self.assertEqual(r_zero_trades_mk["pnl_usd"], 0.0)
        self.assertEqual(r_zero_trades_mk["unhedged_fills"], 0)
        self.assertEqual(r_zero_trades_mk["fees_usd"], 0.0)

        # Cohort cross-stablecoin sum must fail closed (None) if any evaluated cross-stablecoin pair is None.
        cohort_rec = sm._summarize_cohort(
            [
                {
                    "status": "evaluated",
                    "cross_stablecoin": True,
                    "holdout_w20_w24": {
                        "windows": 1,
                        "terminal_drain_verified": True,
                        "pnl_usd": 10.0,
                        "unshielded_pnl_usd": 8.0,
                        "fills": 5,
                        "blocked_toxic": 1,
                        "cross_stablecoin_1bp_pnl_usd": 9.0,
                        "cross_stablecoin_2bp_pnl_usd": 8.0,
                    },
                },
                {
                    "status": "evaluated",
                    "cross_stablecoin": True,
                    "holdout_w20_w24": {
                        "windows": 1,
                        "terminal_drain_verified": True,
                        "pnl_usd": 5.0,
                        "unshielded_pnl_usd": 4.0,
                        "fills": 3,
                        "blocked_toxic": 0,
                        "cross_stablecoin_1bp_pnl_usd": None,
                        "cross_stablecoin_2bp_pnl_usd": 4.0,
                    },
                },
            ],
            "holdout_w20_w24",
        )
        self.assertIsNone(cohort_rec["cross_stablecoin_1bp_pnl_usd"])
        self.assertEqual(cohort_rec["cross_stablecoin_2bp_pnl_usd"], 12.0)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_shielded_cli_report_fails_closed_on_unverified_terminal_drain(self):
        from types import SimpleNamespace

        pair = next(p for p in sm.ALL_PAIRS if p[8] == "lighter>arcus QQQ")
        steps = 18_200

        def _make_data(*, stale_terminal_hedge: bool) -> dict:
            mk_bid = np.full(steps, 100.0)
            mk_ask = np.full(steps, 102.0)
            hd_bid = np.full(steps, 101.0)
            hd_ask = np.full(steps, 101.1)
            ref_mid = np.full(steps, 100.0)
            z = np.zeros(steps, dtype=int)
            hd_age = z.copy()
            if stale_terminal_hedge:
                hd_age[-1] = 120  # 6,000 ms > MAX_AGE_MS (5,000 ms)
            times = np.arange(17, dtype=np.int64) * 200 + 900_250
            bid_fills = np.arange(17) % 2 == 0
            return {
                "mk": SimpleNamespace(bid=mk_bid, ask=mk_ask, age_steps=z),
                "hd": SimpleNamespace(bid=hd_bid, ask=hd_ask, age_steps=hd_age),
                "ref": SimpleNamespace(mid=lambda: ref_mid, age_steps=z),
                "mt": {
                    "ts": times,
                    "px": np.where(bid_fills, 99.0, 103.0),
                    "sz": np.full(17, 12.0),
                    "sgn": np.where(bid_fills, -1, 1).astype(np.int8),
                },
                "ht": None,
                "t0": 0,
                "tick": 0.01,
            }

        for case_name, stale_w21, stale_w25 in (
            ("stale_w21", True, False),
            ("stale_w25", False, True),
            ("clean", False, False),
        ):
            windows = {
                19: "tokyo-rwa-w19",
                20: "tokyo-rwa-w20",
                21: "tokyo-rwa-w21",
                25: "tokyo-rwa-w25",
            }
            data_by_cid = {
                "tokyo-rwa-w19": _make_data(stale_terminal_hedge=False),
                "tokyo-rwa-w20": _make_data(stale_terminal_hedge=False),
                "tokyo-rwa-w21": _make_data(stale_terminal_hedge=stale_w21),
                "tokyo-rwa-w25": _make_data(stale_terminal_hedge=stale_w25),
            }
            with self.subTest(case=case_name), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "shielded.json"
                with (
                    patch.object(sys, "argv", ["shielded", "--max-window", "25", "--output", str(output)]),
                    patch.object(sm, "ALL_PAIRS", [pair]),
                    patch.object(sm.lg, "connect", return_value=None),
                    patch.object(
                        sm,
                        "discover_windows",
                        side_effect=lambda _lh, dom, max_window=24, w=windows: w if dom == "rwa" else {},
                    ),
                    patch.object(
                        sm,
                        "load_pair_data",
                        side_effect=lambda _con, _lh, cid, _p, _cache=None, d=data_by_cid: d[cid],
                    ),
                    patch("builtins.print"),
                ):
                    self.assertEqual(sm.main(), 0)
                report = json.loads(output.read_text())
                record = report["pairs"][0]
                hold = record["holdout_w20_w24"]
                w25 = record["holdout_w25_untouched"]
                cohort_hold = report["summary"]["cohort_b_full"]["holdout_w20_w24"]
                if stale_w21:
                    self.assertEqual(record["status"], "evaluated_unverified_terminal_drain")
                    self.assertFalse(record["terminal_drain_verified"])
                    self.assertFalse(hold["terminal_drain_verified"])
                    self.assertEqual(hold["unverified_terminal_drain_windows"], 1)
                    self.assertIsNone(hold["pnl_usd"])
                    self.assertIsNone(hold["arcus_level0_2p25_pnl_usd"])
                    self.assertEqual(cohort_hold["pairs"], 0)
                elif stale_w25:
                    self.assertEqual(record["status"], "evaluated_unverified_terminal_drain")
                    self.assertFalse(record["terminal_drain_verified"])
                    self.assertTrue(hold["terminal_drain_verified"])
                    self.assertFalse(w25["terminal_drain_verified"])
                    self.assertEqual(w25["unverified_terminal_drain_windows"], 1)
                    self.assertIsNone(w25["pnl_usd"])
                    self.assertEqual(cohort_hold["pairs"], 0)
                else:
                    self.assertEqual(record["status"], "evaluated")
                    self.assertTrue(record["terminal_drain_verified"])
                    self.assertTrue(hold["terminal_drain_verified"])
                    self.assertTrue(w25["terminal_drain_verified"])
                    self.assertEqual(hold["unverified_terminal_drain_windows"], 0)
                    self.assertGreater(hold["pnl_usd"], 0.0)
                    self.assertGreater(hold["arcus_level0_2p25_pnl_usd"], 0.0)
                    self.assertEqual(cohort_hold["pairs"], 1)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hybrid_taker_only_print_verified_matches_quant_mean(self):
        n = 120
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        bid = tgt_mid - 0.01
        ask = tgt_mid + 0.01
        sz = np.full(n, 20.0)
        z = np.zeros(n, int)
        # Single Long signal at i=20 -> delay=2 -> entry e=22 (t_entry_wall=2300ms),
        # hold=10 -> exit x_=32 (t_exit_wall=3300ms).
        ref[20] = 100.10
        # Multiple matching-side prints inside [2300, 3300) and [3300, 4300) with distinct prices,
        # plus opposite-side noise prints that must be ignored.
        prints = {
            "ts": np.array([2350, 2500, 2800, 3300, 3600, 3900]),
            "sgn": np.array([1, -1, 1, -1, 1, -1]),
            "px": np.array([100.00, 99.50, 100.20, 100.40, 101.00, 100.60]),
            "sz": np.full(6, 5.0),
        }
        r_quant = ll.simulate_lead_lag(
            ref, bid, ask, z, z,
            theta_bps=2.0, hold_steps=10, alpha=0.01, delay_steps=2,
            fee_bps=0.5, warmup_steps=10, decision_steps=n, max_age_steps=5,
            prints=prints, t0_ms=0,
        )
        r_hybrid = hl.simulate_hybrid(
            ref, bid, ask, sz, sz, z, z, prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.01, delay_steps=2,
            taker_fee_bps=0.5, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r_hybrid["print_verified_trades"], 1)
        self.assertEqual(r_hybrid["print_verified_trades"], r_quant["print_verified_trades"])
        self.assertEqual(r_hybrid["print_verified_net_bps_mean"], r_quant["print_verified_net_bps_mean"])
        # Mean entry = (100.00+100.20)/2 = 100.10, mean exit = (100.40+100.60)/2 = 100.50 -> ~38.96 bps net
        # (whereas first-print would be 100.00 -> 100.40 = ~39.00 bps net).
        expected = round(((100.50 / 100.10) - 1.0) * 1e4 - 1.0, 4)
        self.assertEqual(r_hybrid["print_verified_net_bps_mean"], expected)

    def test_resolve_pairs_rwa_external_ref_disjoint_from_maker_and_hedge(self):
        self.assertEqual(sm.resolve_pairs(rwa_external_ref=False), sm.ALL_PAIRS)
        ext_pairs = sm.resolve_pairs(rwa_external_ref=True)
        self.assertEqual(len(ext_pairs), len(sm.ALL_PAIRS))
        rwa_pairs = [p for p in ext_pairs if p[7] == "rwa"]
        self.assertGreater(len(rwa_pairs), 0)
        for _cohort, mv, _mm, hv, hm, rv, rm, _domain, label in rwa_pairs:
            self.assertNotEqual(rv, hv, f"{label}: ref_venue must differ from hd_venue")
            self.assertNotEqual(rv, mv, f"{label}: ref_venue must differ from mk_venue")
            self.assertFalse(rv == hv and rm == hm, f"{label}: shield_is_self_hedge_venue must be False")
        # Crypto pairs remain untouched.
        self.assertEqual(
            [p for p in ext_pairs if p[7] == "crypto"],
            [p for p in sm.ALL_PAIRS if p[7] == "crypto"],
        )

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hybrid_passive_exit_excludes_exit_print_from_entry_witness(self):
        n = 120
        ref = np.full(n, 100.0)
        tgt_mid = np.full(n, 100.0)
        bid = tgt_mid - 0.01
        ask = tgt_mid + 0.01
        sz = np.full(n, 20.0)
        z = np.zeros(n, int)
        # Long signal at i=20 -> e=22 (t_entry_wall=2300ms), static passive exit ask = 100.01.
        ref[20] = 100.10

        # Case 1: Only the passive-exit trade-through print exists at 2600ms (< 1000ms after entry).
        # It must NOT self-verify the earlier entry.
        only_exit_prints = {
            "ts": np.array([2600]),
            "sgn": np.array([1]),
            "px": np.array([100.05]),
            "sz": np.array([5.0]),
        }
        r1 = hl.simulate_hybrid(
            ref, bid, ask, sz, sz, z, z, only_exit_prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.01, delay_steps=2,
            taker_fee_bps=0.0, maker_fee_bps=0.0, exit_mode="passive_static_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r1["passive_fills"], 1)
        self.assertEqual(r1["print_verified_trades"], 0)

        # Case 2: An independent earlier entry print at 2350ms (100.00) precedes the exit
        # witness at 2600ms (100.20) -> entry uses only 100.00, exit is static_limit 100.01.
        with_entry_prints = {
            "ts": np.array([2350, 2600]),
            "sgn": np.array([1, 1]),
            "px": np.array([100.00, 100.20]),
            "sz": np.array([5.0, 5.0]),
        }
        r2 = hl.simulate_hybrid(
            ref, bid, ask, sz, sz, z, z, with_entry_prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.01, delay_steps=2,
            taker_fee_bps=0.0, maker_fee_bps=0.0, exit_mode="passive_static_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5,
        )
        self.assertEqual(r2["passive_fills"], 1)
        self.assertEqual(r2["print_verified_trades"], 1)
        self.assertAlmostEqual(r2["print_verified_net_bps_mean"], (100.01 / 100.00 - 1.0) * 1e4, places=3)


if __name__ == "__main__":
    unittest.main()
