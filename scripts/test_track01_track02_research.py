#!/usr/bin/env python3
"""Synthetic tests for the Track 01 lead-lag study and Track 02 maker-hedge replay."""

from __future__ import annotations

import json
import math
import sys
import tempfile
import unittest
from itertools import permutations
from pathlib import Path
from typing import TYPE_CHECKING, Any
from unittest.mock import patch

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

if TYPE_CHECKING:
    import numpy as np
else:
    try:
        import numpy as np
    except ImportError:  # pragma: no cover - stdlib-only offline CI
        np = None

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
        assert g is not None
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
                {"trades": 40, "net_bps_mean": -1.0, "net_bps_total": -40.0},
                {"trades": 40, "net_bps_mean": 5.0, "net_bps_total": 200.0, "unsettled_exits": 1}]
        self.assertIsNone(ll.select_params(grid))
        grid.append({"trades": 40, "net_bps_mean": 0.5, "net_bps_total": 20.0, "unsettled_exits": 0})
        selected = ll.select_params(grid)
        assert selected is not None
        self.assertEqual(selected["net_bps_total"], 20.0)

    def test_quant_cli_selection_and_oos_propagate_unsettled_exits(self):
        import io
        import json
        import tempfile
        from contextlib import redirect_stdout
        from unittest import mock

        class _DummyGrid:
            def __init__(self, vals):
                self._vals = vals
                self.t0_ms = 0
                self.bid = vals - 0.001
                self.ask = vals + 0.001

            def mid(self):
                return self._vals

        dummy = _DummyGrid(np.full(300, 100.0))
        pair_data = {
            "ref": dummy,
            "tgt": dummy,
            "continuous_10h": True,
            "span_ms": 36_000_000,
            "max_gap_ms": 250,
            "cadence": "event",
        }

        def run_cli(scenarios):
            with tempfile.TemporaryDirectory() as tmp:
                out_path = Path(tmp) / "out.json"
                argv = [
                    "research_lead_lag_quant.py",
                    "--output",
                    str(out_path),
                    "--pairs",
                    ll.PAIRS[1][5],
                    "--exit-modes",
                    "fixed",
                ]
                with (
                    mock.patch.object(sys, "argv", argv),
                    mock.patch.object(ll, "THETAS_BPS", (5.0, 15.0)),
                    mock.patch.object(ll, "HOLD_STEPS", (10,)),
                    mock.patch.object(ll, "TAUS_S", (30,)),
                    mock.patch.object(ll.lg, "connect", return_value=mock.MagicMock()),
                    mock.patch.object(ll, "information_coefficient", return_value=0.0),
                    mock.patch.object(ll, "load_pair", side_effect=lambda _con, _lh, w, _p: pair_data if w in scenarios else None),
                    mock.patch.object(ll, "run_variant", side_effect=scenarios["run_fn"]),
                    redirect_stdout(io.StringIO()),
                ):
                    rc = ll.main()
                self.assertEqual(rc, 0)
                return json.loads(out_path.read_text(encoding="utf-8"))["pairs"][0]

        def unsettled_only(_data, _pair, _theta, _hold, _tau, **_kw):
            return {"trades": 30, "net_bps_mean": 5.0, "net_bps_total": 150.0, "unsettled_exits": 1}

        no_go = run_cli({"w19": True, "run_fn": unsettled_only})
        self.assertEqual(no_go["status"], "no_go_selection")
        self.assertEqual(no_go["w19_positive_variants"], 0)
        self.assertEqual(no_go["w19_unsettled_variants"], 2)

        def stressed_oos_unsettled(data, _pair, theta, _hold, _tau, **kw):
            extra = kw.get("extra_delay_ms", 0)
            if theta == 5.0:
                return {"trades": 30, "net_bps_mean": 5.0, "net_bps_total": 150.0, "unsettled_exits": 1}
            return {
                "trades": 30,
                "net_bps_mean": 2.0,
                "net_bps_total": 60.0,
                "unsettled_exits": 1 if (data is not None and extra == 250) else 0,
            }

        partial = run_cli({"w19": True, "w24": True, "run_fn": stressed_oos_unsettled})
        self.assertEqual(partial["frozen_params"]["theta_bps"], 15.0)
        self.assertEqual(partial["status"], "evaluated_unverified_terminal_drain")
        self.assertEqual(partial["w24"]["delay_plus_250ms"]["status"], "unverified_terminal_drain")
        self.assertNotIn("status", partial["w24"]["delay_plus_1000ms"])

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
        params: dict[str, Any] = dict(t0_ms=0, e0_bps=2.0, alpha=0.01, improve=False, tick=0.01,
                      maker_delay_ms=0, hedge_delay_ms=0, maker_fee_bps=0.0,
                      maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, warmup_steps=10,
                      decision_steps=10_000, max_age_steps=50)
        params.update(kw)
        return mh.simulate_maker_hedge(*books, trades=trades, **params)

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
        kw: dict[str, Any] = dict(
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
                trades=trades,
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
            "sz": np.full(2, 6.0),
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
        self.assertEqual(res["hedge_executions"], 1)
        self.assertEqual(res["hedge_print_coverage_status"], "full")
        self.assertEqual(res["pnl_print_hybrid_bbo_usd"], res["pnl_print_hedge_usd"])

    def test_print_hedge_requires_matched_prints_and_distinguishes_partial_coverage(self) -> None:
        steps = 40
        mk_bid = np.full(steps, 100.0)
        mk_ask = np.full(steps, 102.0)
        age = np.zeros(steps, dtype=int)
        hd_bid = np.full(steps, 100.0)
        hd_ask = np.full(steps, 102.0)
        trades = {
            "ts": np.array([250, 2_050], dtype=np.int64),
            "px": np.array([99.0, 99.0]),
            "sz": np.array([5.0, 5.0]),
            "sgn": np.array([-1, -1], dtype=np.int8),
        }
        kw = {
            "t0_ms": 0,
            "e0_bps": 0.0,
            "alpha": 0.5,
            "improve": False,
            "tick": 1.0,
            "maker_delay_ms": 40,
            "hedge_delay_ms": 200,
            "maker_fee_bps": 0.0,
            "maker_taker_fee_bps": 0.0,
            "hedge_fee_bps": 0.0,
            "warmup_steps": 1,
            "decision_steps": 30,
            "max_age_steps": 1,
            "clip_usd": 500.0,
            "skew_bps": 0.0,
            "print_window_ms": 100,
        }
        absent = mh.simulate_maker_hedge(mk_bid, mk_ask, age, hd_bid, hd_ask, age, trades, hedge_prints=None, **kw)
        self.assertEqual(absent["hedge_executions"], 2)
        self.assertEqual(absent["hedge_print_checked"], 0)
        self.assertEqual(absent["hedge_print_coverage_status"], "absent")
        self.assertIsNone(absent["pnl_print_hedge_usd"])
        self.assertIsNone(absent["pnl_print_hybrid_bbo_usd"])

        unrelated = mh.simulate_maker_hedge(
            mk_bid,
            mk_ask,
            age,
            hd_bid,
            hd_ask,
            age,
            trades,
            hedge_prints={
                "ts": np.array([10_000], dtype=np.int64),
                "px": np.array([101.0]),
                "sgn": np.array([-1], dtype=np.int8),
            },
            **kw,
        )
        self.assertEqual(unrelated["hedge_executions"], 2)
        self.assertEqual(unrelated["hedge_print_checked"], 0)
        self.assertEqual(unrelated["hedge_print_coverage_status"], "unmatched")
        self.assertIsNone(unrelated["pnl_print_hedge_usd"])
        self.assertIsNone(unrelated["pnl_print_hybrid_bbo_usd"])

        partial = mh.simulate_maker_hedge(
            mk_bid,
            mk_ask,
            age,
            hd_bid,
            hd_ask,
            age,
            trades,
            hedge_prints={
                "ts": np.array([460], dtype=np.int64),
                "sz": np.full(1, 6.0),
                "px": np.array([101.0]),
                "sgn": np.array([-1], dtype=np.int8),
            },
            **kw,
        )
        self.assertEqual(partial["hedge_executions"], 2)
        self.assertEqual(partial["hedge_print_checked"], 1)
        self.assertEqual(partial["hedge_print_coverage_status"], "partial_bbo_fallback")
        self.assertIsNone(partial["pnl_print_hedge_usd"])
        self.assertAlmostEqual(partial["pnl_print_hybrid_bbo_usd"] - partial["pnl_usd"], 4.95, places=4)

        full = mh.simulate_maker_hedge(
            mk_bid,
            mk_ask,
            age,
            hd_bid,
            hd_ask,
            age,
            trades,
            hedge_prints={
                "ts": np.array([460, 2_260], dtype=np.int64),
                "sz": np.full(2, 6.0),
                "px": np.array([101.0, 101.0]),
                "sgn": np.array([-1, -1], dtype=np.int8),
            },
            **kw,
        )
        self.assertEqual(full["hedge_executions"], 2)
        self.assertEqual(full["hedge_print_checked"], 2)
        self.assertEqual(full["hedge_print_coverage_status"], "full")
        self.assertAlmostEqual(full["pnl_print_hedge_usd"] - full["pnl_usd"], 9.9, places=4)
        self.assertEqual(full["pnl_print_hybrid_bbo_usd"], full["pnl_print_hedge_usd"])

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
            "sz": np.full(1, 6.0),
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

        # 1. A stale hedge cannot undo an already observed maker fill.
        hd_age_stale = np.zeros(n, int)
        hd_age_stale[45:] = 999
        r_skip = sm.simulate_shielded_maker_hedge(
            mk_mid - 0.01, mk_mid + 0.01, z, hd_mid - 0.01, hd_mid + 0.01, hd_age_stale, ref_mid, z, mt, None,
            t0_ms=0, e0_bps=2.0, alpha=0.01, tick=0.01, speedbump_ms=200, rtt_ms=40,
            hedge_delay_ms=330, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=None,
            warmup_steps=20, decision_steps=n, max_age_steps=50,
        )
        self.assertEqual(r_skip["fills"], 1)
        self.assertEqual(r_skip["unhedged_stale_skips"], 1)
        self.assertEqual(r_skip["maker_notional_usd"], min(sm.CLIP_USD, 999.5))
        self.assertFalse(r_skip["hedge_complete"])
        self.assertGreater(r_skip["terminal_maker_qty"], 0)
        self.assertEqual(r_skip["terminal_hedge_qty"], 0)
        self.assertIsNone(r_skip["pnl_usd"])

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
        self.assertEqual(r_cut["fills"], 1)
        self.assertFalse(r_cut["hedge_complete"])
        self.assertIsNone(r_cut["pnl_usd"])
        self.assertIsNotNone(r_cut["verified_terminal_pnl_usd"])
        self.assertEqual(r_cut["unhedged_stale_skips"], 1)
        self.assertEqual(r_cut["terminal_drain_status"], "verified")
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
            ("late_hedge", False, False),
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
            if case_name == "late_hedge":
                data_by_cid["tokyo-rwa-w21"]["mt"]["ts"][-1] = steps * sm.STEP_MS - 1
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
                if case_name == "late_hedge":
                    self.assertEqual(record["status"], "evaluated_unhedged_oos")
                    self.assertTrue(hold["terminal_drain_verified"])
                    self.assertFalse(hold["hedge_complete"])
                    self.assertIsNone(hold["pnl_usd"])
                    self.assertIsNone(hold["arcus_level0_2p25_pnl_usd"])
                    self.assertEqual(cohort_hold["pairs"], 0)
                elif stale_w21:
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
    def test_shielded_print_coverage_absent_unrelated_partial_and_full_in_cli(self):
        from types import SimpleNamespace

        pair = next(p for p in sm.ALL_PAIRS if p[8] == "lighter>arcus QQQ")
        steps = 19_000
        times = np.arange(17, dtype=np.int64) * 2_000 + 900_250
        bid_fills = np.arange(17) % 2 == 0
        trade_sgns = np.where(bid_fills, -1, 1).astype(np.int8)

        def _make_data(ht: dict | None) -> dict:
            mk_bid = np.full(steps, 100.0)
            mk_ask = np.full(steps, 102.0)
            hd_bid = np.full(steps, 101.0)
            hd_ask = np.full(steps, 101.1)
            ref_mid = np.full(steps, 100.0)
            z = np.zeros(steps, dtype=int)
            return {
                "mk": SimpleNamespace(bid=mk_bid, ask=mk_ask, age_steps=z),
                "hd": SimpleNamespace(bid=hd_bid, ask=hd_ask, age_steps=z),
                "ref": SimpleNamespace(mid=lambda: ref_mid, age_steps=z),
                "mt": {
                    "ts": times,
                    "px": np.where(bid_fills, 99.0, 103.0),
                    "sz": np.full(17, 12.0),
                    "sgn": trade_sgns,
                },
                "ht": ht,
                "t0": 0,
                "tick": 0.01,
            }

        unrelated_ht = {
            "ts": np.array([1_000], dtype=np.int64),
            "px": np.array([101.0]),
            "sz": np.array([12.0]),
            "sgn": np.array([-1], dtype=np.int8),
        }
        single_ht = {
            "ts": np.array([int(times[0]) + 40], dtype=np.int64),
            "px": np.array([99.0]),
            "sz": np.array([12.0]),
            "sgn": np.array([-1], dtype=np.int8),
        }
        full_ht = {
            "ts": times + 40,
            "px": np.where(bid_fills, 99.0, 103.1),
            "sz": np.full(17, 12.0),
            "sgn": trade_sgns,
        }

        cases = (
            ("absent", None, None),
            ("unrelated", unrelated_ht, None),
            ("partial_one_of_two_windows", single_ht, None),
            ("full_both_windows", full_ht, full_ht),
        )
        for mode, ht20, ht21 in cases:
            windows = {19: "tokyo-rwa-w19", 20: "tokyo-rwa-w20", 21: "tokyo-rwa-w21"}
            data_by_cid = {
                "tokyo-rwa-w19": _make_data(None),
                "tokyo-rwa-w20": _make_data(ht20),
                "tokyo-rwa-w21": _make_data(ht21),
            }
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "shielded.json"
                with (
                    patch.object(sys, "argv", ["shielded", "--output", str(output)]),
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
                cohort = report["summary"]["cohort_b_full"]["holdout_w20_w24"]
                w20 = record["per_window_holdout"][0]["shielded"]
                w21 = record["per_window_holdout"][1]["shielded"]
                self.assertEqual(record["status"], "evaluated")
                self.assertEqual(hold["fills"], 34)
                self.assertEqual(hold["print_hedge_total_hedges"], 34)
                self.assertEqual(cohort["print_hedge_total_hedges"], 34)
                if mode != "full_both_windows":
                    self.assertIsNone(w21["pnl_print_hedge_usd"])

                if mode in ("absent", "unrelated"):
                    expected_cov = "absent" if mode == "absent" else "unmatched"
                    self.assertEqual(w20["hedge_print_checked"], 0)
                    self.assertEqual(w20["hedge_print_coverage_status"], expected_cov)
                    self.assertIsNone(w20["pnl_print_hedge_usd"])
                    self.assertIsNone(w20["pnl_print_hybrid_bbo_usd"])
                    self.assertIsNone(hold["print_hedge_pnl_usd"])
                    self.assertIsNone(cohort["print_hedge_pnl_usd"])
                    self.assertIsNone(hold["print_hedge_hybrid_matched_windows_pnl_usd"])
                    self.assertEqual(hold["print_hedge_checked_fills"], 0)
                    self.assertEqual(hold["print_hedge_windows_missing"], 2)
                elif mode == "partial_one_of_two_windows":
                    self.assertEqual(w20["hedge_print_checked"], 1)
                    self.assertEqual(w20["hedge_print_coverage_status"], "partial_bbo_fallback")
                    self.assertIsNone(w20["pnl_print_hedge_usd"])
                    self.assertIsNotNone(w20["pnl_print_hybrid_bbo_usd"])
                    self.assertIsNone(hold["print_hedge_pnl_usd"])
                    self.assertIsNone(cohort["print_hedge_pnl_usd"])
                    self.assertEqual(hold["print_hedge_checked_fills"], 1)
                    self.assertEqual(hold["print_hedge_windows_full"], 0)
                    self.assertEqual(hold["print_hedge_windows_partial"], 1)
                    self.assertEqual(hold["print_hedge_windows_missing"], 2)
                    self.assertEqual(hold["print_hedge_hybrid_matched_windows_fills"], 17)
                    self.assertEqual(hold["print_hedge_hybrid_matched_windows_checked_fills"], 1)
                    self.assertAlmostEqual(
                        hold["print_hedge_hybrid_matched_windows_pnl_usd"],
                        round(w20["pnl_print_hybrid_bbo_usd"], 2),
                        places=2,
                    )
                else:
                    self.assertEqual(w20["hedge_print_checked"], 17)
                    self.assertEqual(w21["hedge_print_checked"], 17)
                    self.assertEqual(w20["hedge_print_coverage_status"], "full")
                    self.assertEqual(w21["hedge_print_coverage_status"], "full")
                    self.assertIsNotNone(w20["pnl_print_hedge_usd"])
                    self.assertIsNotNone(w21["pnl_print_hedge_usd"])
                    expected_total = round(w20["pnl_print_hedge_usd"] + w21["pnl_print_hedge_usd"], 2)
                    self.assertEqual(hold["print_hedge_checked_fills"], 34)
                    self.assertEqual(hold["print_hedge_windows_full"], 2)
                    self.assertEqual(hold["print_hedge_windows_partial"], 0)
                    self.assertEqual(hold["print_hedge_windows_missing"], 0)
                    self.assertAlmostEqual(hold["print_hedge_pnl_usd"], expected_total, places=2)
                    self.assertAlmostEqual(cohort["print_hedge_pnl_usd"], expected_total, places=2)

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

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hedge_print_matching_enforces_exclusivity_volume_and_vwap(self) -> None:
        steps = 24
        mk_bid = np.full(steps, 100.0)
        mk_ask = np.full(steps, 102.0)
        hd_bid = np.full(steps, 101.0)
        hd_ask = np.full(steps, 101.1)
        age = np.zeros(steps, dtype=int)
        trades = {
            "ts": np.array([340, 540], dtype=np.int64),
            "px": np.full(2, 98.0),
            "sz": np.full(2, 12.0),
            "sgn": np.full(2, -1, dtype=np.int8),
        }

        def run_both(hedge_prints: dict[str, Any]):
            paired = mh.simulate_maker_hedge(
                mk_bid, mk_ask, age, hd_bid, hd_ask, age, trades,
                t0_ms=0, e0_bps=1.0, alpha=0.1, improve=False, tick=0.01,
                maker_delay_ms=0, hedge_delay_ms=40, maker_fee_bps=0.0,
                maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, warmup_steps=1,
                decision_steps=20, max_age_steps=1, clip_usd=500.0,
                hedge_prints=hedge_prints,
            )
            shielded = sm.simulate_shielded_maker_hedge(
                mk_bid, mk_ask, age, hd_bid, hd_ask, age, mk_bid, age, trades, hedge_prints,
                t0_ms=0, e0_bps=1.0, alpha=0.1, tick=0.01, speedbump_ms=0, rtt_ms=0,
                hedge_delay_ms=40, maker_taker_fee_bps=0.0, hedge_fee_bps=0.0,
                shield_bps=None, warmup_steps=1, decision_steps=20, max_age_steps=1,
                clip_usd=500.0,
            )
            return paired, shielded

        # 1. Undersized single print (0.01 < 5.0 per hedge) in one or both windows cannot verify either.
        for ts in (450, 650):
            hp = {"ts": np.array([ts], dtype=np.int64), "px": np.array([98.0]),
                  "sz": np.array([0.01]), "sgn": np.array([-1], dtype=np.int8)}
            for name, res in zip(("paired", "shielded"), run_both(hp), strict=True):
                with self.subTest(case="undersized", name=name, ts=ts):
                    self.assertEqual(res["hedge_executions"], 2)
                    self.assertEqual(res["hedge_print_checked"], 0)
                    self.assertEqual(res["hedge_print_coverage_status"], "unmatched")
                    self.assertIsNone(res["pnl_print_hedge_usd"])
                    self.assertIsNone(res["pnl_print_hybrid_bbo_usd"])

        # 2. Single oversized print (100.0 at 650ms) overlapping two hedge windows can verify at most one.
        hp_one_large = {
            "ts": np.array([650], dtype=np.int64),
            "px": np.array([98.0]),
            "sz": np.array([100.0]),
            "sgn": np.array([-1], dtype=np.int8),
        }
        for name, res in zip(("paired", "shielded"), run_both(hp_one_large), strict=True):
            with self.subTest(case="single_oversized_exclusive", name=name):
                self.assertEqual(res["hedge_executions"], 2)
                self.assertEqual(res["hedge_print_checked"], 1)
                self.assertEqual(res["hedge_print_coverage_status"], "partial_bbo_fallback")
                self.assertIsNone(res["pnl_print_hedge_usd"])
                # One 5-unit leg moves from BBO 101 to print 98 (-$15), plus -$1 base BBO PnL = -$16.
                self.assertAlmostEqual(res["pnl_print_hybrid_bbo_usd"], -16.0, places=4)

        # 3. Two distinct prints [650, 660] of 5.0 each cover both hedges -> full.
        hp_two = {
            "ts": np.array([650, 660], dtype=np.int64),
            "px": np.array([98.0, 98.0]),
            "sz": np.array([5.0, 5.0]),
            "sgn": np.array([-1, -1], dtype=np.int8),
        }
        for name, res in zip(("paired", "shielded"), run_both(hp_two), strict=True):
            with self.subTest(case="two_distinct", name=name):
                self.assertEqual(res["hedge_executions"], 2)
                self.assertEqual(res["hedge_print_checked"], 2)
                self.assertEqual(res["hedge_print_coverage_status"], "full")
                self.assertAlmostEqual(res["pnl_print_hedge_usd"], -31.0, places=4)
                self.assertEqual(res["pnl_print_hybrid_bbo_usd"], res["pnl_print_hedge_usd"])

        # 4. Multi-print VWAP allocation [3.0 @ 98.0, 4.0 @ 100.0] for qty=5.0 -> 98.8, and NaN/neg skipped.
        hp_vwap = {
            "ts": np.array([640, 650, 660, 670], dtype=np.int64),
            "px": np.array([float("nan"), 98.0, 100.0, 95.0]),
            "sz": np.array([5.0, 3.0, 4.0, -2.0]),
            "sgn": np.array([-1, -1, -1, -1], dtype=np.int8),
        }
        for name, res in zip(("paired", "shielded"), run_both(hp_vwap), strict=True):
            with self.subTest(case="vwap_and_invalid_filter", name=name):
                self.assertEqual(res["hedge_print_checked"], 1)
                self.assertEqual(res["hedge_print_coverage_status"], "partial_bbo_fallback")
                self.assertIsNone(res["pnl_print_hedge_usd"])
                # Allocated 3.0@98 + 2.0@100 => 98.8 vs h_px=101 -> 5*(98.8-101) = -11.0; base -1 -> -12.0.
                self.assertAlmostEqual(res["pnl_print_hybrid_bbo_usd"], -12.0, places=4)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hedge_print_same_ms_ties_endpoint_clamp_and_fee_delta(self) -> None:
        steps = 24
        mk_bid = np.full(steps, 100.0)
        mk_ask = np.full(steps, 102.0)
        hd_bid = np.full(steps, 101.0)
        hd_ask = np.full(steps, 101.1)
        age = np.zeros(steps, dtype=int)
        # Single bid fill at t=340 -> t_h=380 -> j=2 (300ms grid), qty=5.0 at qp=100.
        trades_one = {
            "ts": np.array([340], dtype=np.int64),
            "px": np.array([98.0]),
            "sz": np.array([12.0]),
            "sgn": np.array([-1], dtype=np.int8),
        }

        def run_one(hedge_prints: dict[str, Any], *, hedge_fee_bps: float = 0.0, t_set=trades_one):
            paired = mh.simulate_maker_hedge(
                mk_bid, mk_ask, age, hd_bid, hd_ask, age, t_set,
                t0_ms=0, e0_bps=1.0, alpha=0.1, improve=False, tick=0.01,
                maker_delay_ms=0, hedge_delay_ms=40, maker_fee_bps=0.0,
                maker_taker_fee_bps=0.0, hedge_fee_bps=hedge_fee_bps,
                warmup_steps=1, decision_steps=20, max_age_steps=1,
                clip_usd=500.0, hedge_prints=hedge_prints,
            )
            shielded = sm.simulate_shielded_maker_hedge(
                mk_bid, mk_ask, age, hd_bid, hd_ask, age, mk_bid, age,
                t_set, hedge_prints,
                t0_ms=0, e0_bps=1.0, alpha=0.1, tick=0.01, speedbump_ms=0,
                rtt_ms=0, hedge_delay_ms=40, maker_taker_fee_bps=0.0,
                hedge_fee_bps=hedge_fee_bps, shield_bps=None,
                warmup_steps=1, decision_steps=20, max_age_steps=1, clip_usd=500.0,
            )
            return paired, shielded

        # 1. Ambiguous same-ms tie without canonical (sequence, trade_index) fails closed identically.
        for order_rows in (((99.0, 4.0), (103.0, 4.0)), ((103.0, 4.0), (99.0, 4.0))):
            hp_ambig = {
                "ts": np.array([650, 650], dtype=np.int64),
                "px": np.array([r[0] for r in order_rows]),
                "sz": np.array([r[1] for r in order_rows]),
                "sgn": np.array([-1, -1], dtype=np.int8),
            }
            for name, res in zip(("paired", "shielded"), run_one(hp_ambig), strict=True):
                with self.subTest(case="ambiguous_tie", name=name, order=order_rows):
                    self.assertEqual(res["hedge_print_checked"], 0)
                    self.assertEqual(res["hedge_print_coverage_status"], "unmatched")
                    self.assertIsNone(res["pnl_print_hedge_usd"])

        # 2. Canonical (sequence, trade_index) disambiguates regardless of physical input order.
        canon_expected: dict[str, float] = {}
        for rev in (False, True):
            rows = [(98.0, 5.0, 10, 0), (102.0, 5.0, 20, 1)]
            if rev:
                rows.reverse()
            hp_canon = {
                "ts": np.array([650, 650], dtype=np.int64),
                "px": np.array([r[0] for r in rows]),
                "sz": np.array([r[1] for r in rows]),
                "sgn": np.array([-1, -1], dtype=np.int8),
                "sequence": np.array([r[2] for r in rows], dtype=np.int64),
                "trade_index": np.array([r[3] for r in rows], dtype=np.int64),
            }
            for name, res in zip(("paired", "shielded"), run_one(hp_canon), strict=True):
                with self.subTest(case="canonical_tie", name=name, rev=rev):
                    self.assertEqual(res["hedge_print_checked"], 1)
                    self.assertEqual(res["hedge_print_coverage_status"], "full")
                    if name not in canon_expected:
                        canon_expected[name] = res["pnl_print_hedge_usd"]
                    self.assertEqual(res["pnl_print_hedge_usd"], canon_expected[name])
                    # 5*(98 - 101) = -15 delta vs +5 BBO pnl = -10.
                    self.assertAlmostEqual(res["pnl_print_hedge_usd"] - res["pnl_usd"], -15.0, places=4)

        # 3. Full same-ms group consumption without sequence keys is order-invariant -> VWAP 99.8.
        for rev in (False, True):
            rows = [(99.0, 3.0), (101.0, 2.0)]
            if rev:
                rows.reverse()
            hp_grp = {
                "ts": np.array([650, 650], dtype=np.int64),
                "px": np.array([r[0] for r in rows]),
                "sz": np.array([r[1] for r in rows]),
                "sgn": np.array([-1, -1], dtype=np.int8),
            }
            for name, res in zip(("paired", "shielded"), run_one(hp_grp), strict=True):
                with self.subTest(case="full_group_tie", name=name, rev=rev):
                    self.assertEqual(res["hedge_print_checked"], 1)
                    self.assertEqual(res["hedge_print_coverage_status"], "full")
                    self.assertAlmostEqual(
                        res["pnl_print_hedge_usd"] - res["pnl_usd"],
                        5.0 * (99.8 - 101.0),
                        places=4,
                    )

        # 4. Endpoint clamp: prints at/after t_end_ms must never be matched,
        # including when stale-seek advances hedge index j to n - 1 (t_exec_ms == t_end_ms).
        eof_age_p = np.zeros(steps, dtype=int)
        eof_age_p[3:-1] = 10  # k=2 fresh, j=3 -> seeks to n-1=23 (t_exec_ms = 2400 = t_end_ms)
        hp_post_eof_p = {
            "ts": np.array([2_400, 2_450], dtype=np.int64),
            "px": np.array([98.0, 98.0]),
            "sz": np.array([10.0, 10.0]),
            "sgn": np.array([-1, -1], dtype=np.int8),
        }
        p_eof = mh.simulate_maker_hedge(
            mk_bid, mk_ask, age, hd_bid, hd_ask, eof_age_p, trades_one,
            t0_ms=0, e0_bps=1.0, alpha=0.1, improve=False, tick=0.01,
            maker_delay_ms=0, hedge_delay_ms=60, maker_fee_bps=0.0,
            maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, warmup_steps=1,
            decision_steps=20, max_age_steps=1, clip_usd=500.0,
            hedge_prints=hp_post_eof_p,
        )
        self.assertEqual(p_eof["hedge_stale_book_events"], 1)
        eof_age_s = np.zeros(steps, dtype=int)
        eof_age_s[6:-1] = 10  # k=5 fresh (STEP_MS=50), j=6 -> seeks to n-1=23 (t_exec_ms = 1200 = t_end_ms)
        hp_post_eof_s = {
            "ts": np.array([1_200, 1_250], dtype=np.int64),
            "px": np.array([98.0, 98.0]),
            "sz": np.array([10.0, 10.0]),
            "sgn": np.array([-1, -1], dtype=np.int8),
        }
        s_eof = sm.simulate_shielded_maker_hedge(
            mk_bid, mk_ask, age, hd_bid, hd_ask, eof_age_s, mk_bid, age,
            trades_one, hp_post_eof_s,
            t0_ms=0, e0_bps=1.0, alpha=0.1, tick=0.01, speedbump_ms=0,
            rtt_ms=0, hedge_delay_ms=40, maker_taker_fee_bps=0.0,
            hedge_fee_bps=0.0, shield_bps=None, warmup_steps=1,
            decision_steps=20, max_age_steps=1, clip_usd=500.0,
        )
        for name, res in (("paired_eof", p_eof), ("shielded_eof", s_eof)):
            with self.subTest(case=name):
                self.assertEqual(res["hedge_executions"], 1)
                self.assertEqual(res["hedge_print_checked"], 0)
                self.assertEqual(res["hedge_print_coverage_status"], "unmatched")
                self.assertIsNone(res["pnl_print_hedge_usd"])

        # 5. Print hedge taker fee delta scales with p_print (both side=+1 and side=-1).
        hp_buy = {"ts": np.array([650], dtype=np.int64), "px": np.array([98.0]),
                  "sz": np.array([5.0]), "sgn": np.array([-1], dtype=np.int8)}
        for name, res in zip(("paired", "shielded"), run_one(hp_buy, hedge_fee_bps=100.0), strict=True):
            with self.subTest(case="fee_delta_side_pos", name=name):
                # 5*(98-101) - 5*(98-101)*0.01 = -15.0 + 0.15 = -14.85.
                self.assertAlmostEqual(res["pnl_print_hedge_usd"] - res["pnl_usd"], -14.85, places=4)

        trades_ask = {
            "ts": np.array([340], dtype=np.int64),
            "px": np.array([103.0]),
            "sz": np.array([12.0]),
            "sgn": np.array([1], dtype=np.int8),
        }
        hp_sell = {"ts": np.array([650], dtype=np.int64), "px": np.array([104.0]),
                   "sz": np.array([5.0]), "sgn": np.array([1], dtype=np.int8)}
        qty_ask = 500.0 / 102.0
        sell = run_one(hp_sell, hedge_fee_bps=100.0, t_set=trades_ask)
        for name, res in zip(("paired", "shielded"), sell, strict=True):
            with self.subTest(case="fee_delta_side_neg", name=name):
                # -qty*(104-101.1) - qty*(104-101.1)*0.01 = qty*(104-101.1)*(-1.01)
                expected = qty_ask * (104.0 - 101.1) * (-1.0 - 0.01)
                self.assertAlmostEqual(res["pnl_print_hedge_usd"] - res["pnl_usd"], expected, places=4)

    def test_load_trades_duckdb_canonical_tie_order(self) -> None:
        try:
            import duckdb
        except ImportError:
            raise unittest.SkipTest("duckdb not installed") from None
        if np is None:
            self.skipTest("numpy not installed")
        con = duckdb.connect(":memory:", config={"threads": 1})
        try:
            with tempfile.TemporaryDirectory() as tmp:
                matched_px: list[float] = []
                for direction in ("ASC", "DESC"):
                    pq = Path(tmp) / f"{direction}.parquet"
                    con.execute(
                        f"""
                        COPY (
                            SELECT * FROM (VALUES
                                ('SYNTH', 800, 'sell', 98.0, 5.0, false, 10, 0),
                                ('SYNTH', 800, 'sell', 102.0, 5.0, false, 20, 1)
                            ) AS t(market, available_at_ms, aggressor_side, price_f64,
                                   size_f64, is_zero_price_transfer, sequence, trade_index)
                            ORDER BY sequence {direction}
                        ) TO '{pq}' (FORMAT PARQUET)
                        """
                    )
                    hp = mh.lg.load_trades(con, [str(pq)], "SYNTH", 0, 1_000)
                    assert hp is not None
                    self.assertEqual([float(x) for x in hp["px"]], [98.0, 102.0])
                    p = mh.lg.match_exclusive_hedge_prints(
                        hp,
                        np.zeros(len(hp["ts"]), dtype=bool),
                        t_start_ms=700,
                        t_end_ms=900,
                        aggressor_sgn=-1,
                        qty=5.0,
                    )
                    assert p is not None
                    matched_px.append(p)
                self.assertEqual(matched_px, [98.0, 98.0])
                # A nullable integer column must not leak its masked backing value as a real index.
                pq = Path(tmp) / "ASC.parquet"
                incomplete = Path(tmp) / "incomplete.parquet"
                con.execute(
                    f"""
                    COPY (SELECT * REPLACE (8 AS sequence,
                          CASE WHEN trade_index = 0 THEN 0 ELSE NULL END AS trade_index)
                          FROM read_parquet('{pq}')) TO '{incomplete}' (FORMAT PARQUET)
                    """
                )
                tape = lg.normalize_sorted_prints(lg.load_trades(con, [str(incomplete)], "SYNTH", 0, 1000))
                assert tape is not None
                used = np.zeros(2, dtype=bool)
                self.assertIsNone(lg.match_exclusive_hedge_prints(
                    tape, used, t_start_ms=700, t_end_ms=900, aggressor_sgn=-1, qty=5.0,
                ))
                self.assertFalse(used.any())
        finally:
            con.close()


@unittest.skipIf(np is None, "numpy not installed")
class PrintCausalityTests(unittest.TestCase):
    """The two engines must honor the same receipt clock on a synthetic 1200 ms tape."""

    @staticmethod
    def replay(engine, maker, hedge, *, fee=0.0, end_age=0, sizes=True, maker_keys=None, hedge_keys=None,
               delay=40, cap=4, skew=0.0, clip_usd=500.0, maker_fee=0.0):
        def tape(rows, keys):
            ts, px, sz = zip(*rows, strict=True)
            data = dict(ts=np.array(ts), px=np.array(px), sz=np.array(sz), sgn=np.full(len(ts), -1))
            if keys is not None:
                data.update(sequence=np.array(keys[0]), trade_index=np.array(keys[1]))
            return data

        mt = maker if isinstance(maker, dict) else tape([(t, 98.0, sz) for t, sz in maker], maker_keys)
        ht = hedge if hedge is None or isinstance(hedge, dict) else tape(hedge, hedge_keys)
        if not sizes:
            del ht["sz"]
        n = 1200 // engine.STEP_MS
        bid, ask, hb, ha = (np.full(n, p) for p in (100.0, 102.0, 101.0, 101.1))
        age = np.zeros(n, dtype=int)
        ha_age = age.copy()
        ha_age[-1] = end_age
        books = (bid, ask, age, hb, ha, ha_age)
        kw: dict[str, Any] = dict(t0_ms=0, e0_bps=1.0, alpha=0.1, tick=0.01, hedge_delay_ms=40,
                  maker_taker_fee_bps=0.0, hedge_fee_bps=fee, warmup_steps=1,
                  decision_steps=n - 1, max_age_steps=1, clip_usd=clip_usd, q_max=cap, skew_bps=skew)
        if engine is mh:
            return mh.simulate_maker_hedge(
                *books, mt, hedge_prints=ht, improve=False, maker_delay_ms=delay, maker_fee_bps=maker_fee, **kw,
            )
        return sm.simulate_shielded_maker_hedge(
            *books, bid, age, mt, ht, speedbump_ms=300, rtt_ms=delay, shield_bps=1.5, **kw,
        )

    def test_peak_inventory_follows_executions_not_the_bid_then_ask_loop(self):
        # A long or short from the preceding quote, then sell before buy on
        # the final quote. There is no later decision to drain its pending fills.
        for first, peak in ((-1, 1.03), (1, 1.98)):
            sides = np.array([first, 1, -1])
            tape = dict(ts=np.array([250, 345, 370]), sgn=sides, sz=np.full(3, 6.0),
                        px=np.where(sides > 0, 103., 98.))
            for data in (tape, {k: v[::-1] for k, v in tape.items()}):
                row = self.replay(mh, data, None)
                self.assertEqual(row["max_abs_clips"], peak)
                self.assertFalse(row["max_abs_clips_order_ambiguous"])
                self.assertEqual(row["hedge_executions"], 3)

    def test_peak_inventory_ties_use_exact_keys_or_an_explicit_upper_bound(self):
        tape = dict(ts=np.array([250, 345, 345]), sgn=np.array([1, 1, -1]), px=np.array([103., 103., 98.]),
                    sz=np.full(3, 6.), trade_index=np.zeros(3, dtype=int))
        big = 2**54
        for seq, expected, ambiguous in (
            (np.array([0, big, big + 1]), 1.98, False),
            (np.array([0, big + 1, big]), 0.99, False),
            (np.array([0, big, big]), 1.98, True),
            (np.ma.array([0, 2, 1], mask=[False, True, False]), 1.98, True),
            (None, 1.98, True),
        ):
            raw = tape if seq is None else dict(tape, sequence=seq)
            for data in (raw, {k: v[::-1] for k, v in raw.items()}):
                row = self.replay(mh, data, None)
                self.assertEqual(row["max_abs_clips"], expected)
                self.assertEqual(row["max_abs_clips_order_ambiguous"], ambiguous)
                self.assertEqual(row["terminal_maker_qty"], round(5.0 - 1000.0 / 102.0, 8))

    def test_peak_bounds_same_side_reductions_with_a_changed_mark(self):
        # The first reduction can leave more marked exposure than the previous
        # quote's peak. Keep the aggregate hedge unchanged when order is unknown.
        mid = np.array([101., 101., 115., 115., 115.])
        age = np.zeros(len(mid), dtype=int)
        for seq, peak in (([0, 1, 2], 1.13), ([0, 2, 1], 1.01), (None, 1.13)):
            tape = dict(ts=np.array([250, 345, 345]), sgn=np.array([-1, 1, 1]),
                        px=np.array([98., 117., 117.]), sz=np.array([6., 0.1, 3.]))
            if seq is not None:
                tape.update(sequence=np.array(seq), trade_index=np.zeros(3, dtype=int))
            row = mh.simulate_maker_hedge(
                mid - 1, mid + 1, age, mid - 0.01, mid + 0.01, age, tape,
                t0_ms=0, e0_bps=1., alpha=0.1, improve=False, tick=0.01, maker_delay_ms=40,
                hedge_delay_ms=40, maker_fee_bps=0., maker_taker_fee_bps=0., hedge_fee_bps=0.,
                warmup_steps=1, decision_steps=4, max_age_steps=1, clip_usd=500., skew_bps=0.,
            )
            self.assertEqual(row["max_abs_clips"], peak)
            self.assertEqual(row["max_abs_clips_order_ambiguous"], seq is None)
            self.assertEqual(row["terminal_maker_qty"], round(5. - 117. * 3.1 / 116., 8))
            self.assertEqual(row["hedge_executions"], 2 if seq is None else 3)

    def test_peak_checks_identical_print_order_before_clipping(self):
        # Only one of the two identical bid fills fits. The missing key could
        # put that fill before or after the ask, even if its row gets clipped.
        tape = dict(ts=np.array([250, 345, 345, 345]), sgn=np.array([-1, 1, -1, -1]),
                    px=np.array([98., 103., 98., 98.]), sz=np.full(4, 6.), trade_index=np.zeros(4, dtype=int))
        for key, peak, ambiguous in (
            (np.ma.array([0, 1, 2, 3], mask=[False, False, False, True]), 2.02, True),
            (np.array([0, 1, 2, 2]), 2.02, True),
            (np.array([0, 1, 2, 3]), 1.03, False),
            (np.array([0, 1, 2, 0]), 2.02, False),
        ):
            row = self.replay(mh, dict(tape, sequence=key), None)
            self.assertEqual(row["max_abs_clips"], peak)
            self.assertEqual(row["max_abs_clips_order_ambiguous"], ambiguous)
            self.assertEqual(row["hedge_executions"], 3)

    def test_maker_tick_is_frozen_before_quotes_in_both_loaders(self):
        # One leading gap. Filtering before slicing would pull the first decision
        # into warmup. Neither it nor a later tighter level may change the tick.
        for engine in (mh, sm):
            warm = engine.WARMUP_MS // engine.STEP_MS
            for last, future, expected in ((100., 100.1, 0.01), (100.25, 100.01, 0.25)):
                bid = np.array([100., last, future, 100.001])
                cols = dict(b=np.array([1, warm - 1, warm, warm + 1]), bid=bid, ask=bid + 0.04,
                            bsz=np.ones(4), asz=np.ones(4))
                with (
                    self.subTest(engine=engine.__name__, last=last),
                    patch.object(lg, "campaign_files", return_value=[]),
                    patch.object(lg, "campaign_span", return_value=(0, 2 * engine.WARMUP_MS)),
                    patch.object(lg, "load_bucket_rows", return_value=(cols, {"raw_events": 4, "max_gap_ms": 0})),
                    patch.object(lg, "load_trades", return_value=None),
                ):
                    if engine is mh:
                        data = mh.load_pair(None, Path(), "w19", mh.PAIRS[0])
                    else:
                        data = sm.load_pair_data(None, Path(), "synthetic", sm.COHORT_B_PAIRS[0])
                    assert data is not None
                    self.assertAlmostEqual(data["tick"], expected)

    def test_quote_uses_only_fills_received_before_the_decision(self):
        # Both engines decide at 300 ms. The new quote goes live at 340 ms.
        for engine in (mh, sm):
            for first, expected in ((299, 1), (300, 2), (301, 2), (339, 2)):
                with self.subTest(engine=engine.__name__, first=first):
                    row = self.replay(engine, [(first, 6.), (341, 6.)],
                                      [(first + 41, 98., 6.), (382, 98., 6.)], cap=1)
                    self.assertEqual(row["fills"], expected)
                    self.assertEqual(row["terminal_maker_qty"], 5.0 * expected)
                    self.assertEqual(row["terminal_hedge_qty"], -5.0 * expected)
                    self.assertEqual(row["hedge_print_checked"], expected)

    def test_quote_delay_spans_steps_and_terminal_keeps_all_executions(self):
        for engine in (mh, sm):
            # Decisions at 200..500 see no fills yet. At 600 the first fill is visible.
            row = self.replay(engine, [(t, 6.) for t in (501, 601, 701, 801, 901)], None, delay=300, cap=1)
            self.assertEqual(row["fills"], 4)
            self.assertEqual(row["terminal_maker_qty"], 20.0)
            self.assertEqual(row["terminal_hedge_qty"], -20.0)
            immediate = self.replay(engine, [(299, 6.), (300, 6.)], None, delay=0, cap=1)
            self.assertEqual(immediate["fills"], 1)

    def test_skew_respects_receipt_order_across_sides_and_partial_fills(self):
        # The ask fill arrives first, even when the bid side is replayed first.
        for engine in (mh, sm):
            mt = dict(ts=np.array([295, 315, 341]), sgn=np.array([1, -1, 1]),
                      px=np.array([102.5, 99.5, 102.5]), sz=np.array([5., 5., 6.]))
            row = self.replay(engine, mt, None, skew=200.)
            self.assertEqual(row["fills"], 2)
            self.assertEqual(row["maker_notional_usd"], 997.5)
            # Only the first part of the bid is visible to the next decision.
            partial = self.replay(engine, [(295, 1.), (322, 5.), (341, 6.)], None, cap=1)
            self.assertEqual(partial["hedge_executions"], 3)
            self.assertEqual(partial["maker_notional_usd"], 1000.0)

    def test_strict_coverage(self):
        maker = [(340, 6.0)]
        hedge = [(381, 98.0, 6.0)]
        for engine in (mh, sm):
            for name, mt, ht, opts, checked, expected in (
                ("full", maker, hedge, {}, 1, -15.5),
                ("stale_terminal", maker, hedge, {"end_age": 2}, 1, None),
                ("exclusive", maker + [(540, 6.0)], [(650, 98.0, 100.0)], {}, 1, None),
                ("undersized", maker, [(381, 98.0, 0.01)], {}, 0, None),
                ("same_bucket", [(340, 1.0), (389, 5.0)], hedge, {}, 1, None),
                ("hedge_past_terminal", maker + [(1190, 6.0)], hedge, {}, 1, None),
                ("print_past_terminal", [(1140, 6.0)], [(1220, 98.0, 6.0)], {}, 0, None),
                ("fee_at_print_price", maker, hedge, {"fee": 2.3}, 1, -15.729),
                ("no_size", maker, hedge, {"sizes": False}, 0, None),
            ):
                with self.subTest(engine=engine.__name__, case=name):
                    row = self.replay(engine, mt, ht, **opts)
                    self.assertEqual(row["hedge_print_checked"], checked)
                    self.assertEqual(row["pnl_print_hedge_usd"], expected)
                    if name == "stale_terminal":
                        self.assertFalse(row["terminal_drain_verified"])
                        self.assertIsNone(row["pnl_print_hybrid_bbo_usd"])
                    elif expected is None:
                        self.assertNotEqual(row["hedge_print_coverage_status"], "full")
                    else:
                        self.assertEqual(row["hedge_print_coverage_status"], "full")
                    if name == "same_bucket":
                        self.assertEqual(row["maker_notional_usd"], 500.0)
                        self.assertEqual(row["hedge_executions"], 2)
                        self.assertEqual(row, self.replay(engine, mt[::-1], ht))
                    if name == "hedge_past_terminal":
                        self.assertFalse(row["hedge_complete"])
                        self.assertEqual(row["maker_notional_usd"], 1000.0)

    def test_ambiguous_hedge_order_does_not_choose_a_profitable_print(self):
        hp = [(381, 98.0, 6.0), (381, 103.0, 6.0)]
        for engine in (mh, sm):
            for keys in (None, ([8, 8], [0, None]), ([8, None], [0, 1]), ([7, 7], [0, 0])):
                with self.subTest(engine=engine.__name__, keys=keys):
                    for rows in (hp, hp[::-1]):
                        row = self.replay(engine, [(340, 6.0)], rows, hedge_keys=keys)
                        self.assertIsNone(row["pnl_print_hedge_usd"])
                        self.assertEqual(row["hedge_print_checked"], 0)

    def test_excluded_print_cannot_be_skipped_to_certify_a_later_price(self):
        for first, expected in ((1, None), (3, 9.5)):
            raw = dict(ts=np.array([381, 381, 390]), sgn=np.full(3, -1), sz=np.full(3, 6.0),
                       px=np.array([98.0, 103.0, 97.0]), _trade_id=np.array(["a", "b", "a"]),
                       sequence=np.array([first, 2, 4]), trade_index=np.zeros(3, dtype=int))
            for data in (raw, {k: v[::-1] for k, v in raw.items()}):
                hp = lg.resolve_trade_identities(data)
                for engine in (mh, sm):
                    row = self.replay(engine, [(340, 6.0)], hp)
                    self.assertEqual(row["pnl_print_hedge_usd"], expected)
                    self.assertEqual(row["hedge_print_coverage_status"], "unmatched" if first == 1 else "full")
                    self.assertEqual(row["pnl_usd"], -0.5)

    def test_conflict_order_survives_dedup_and_partial_scopes_cannot_certify_each_other(self):
        common = dict(ts=np.full(3, 381), sgn=np.full(3, -1), sz=np.full(3, 6.0), trade_index=np.zeros(3, dtype=int))
        for raw in (
            dict(_trade_id=["a", "b", "a"], px=[98., 103., 97.], sequence=[1, 2, 3], _received_at_ms=[381, 381, 380]),
            dict(_trade_id=["a", "a", "b"], px=[98., 98., 103.], sequence=[1, 1, 2],
                 _venue=["demo", None, "demo"], _raw_source=[None, "demo_trades", "demo_trades"]),
        ):
            tape = lg.resolve_trade_identities({**common, **{k: np.array(v) for k, v in raw.items()}})
            self.assertIsNone(lg.match_exclusive_hedge_prints(
                tape, np.zeros(len(tape["ts"]), dtype=bool), t_start_ms=380, t_end_ms=400, aggressor_sgn=-1, qty=5.0,
            ))

    def test_conflicting_sides_block_both_directions_from_the_conflicting_receipt(self):
        raw = dict(ts=np.array([381, 381, 381]), sgn=np.array([1, -1, 1]), sz=np.full(3, 6.0),
                   px=np.array([98.0, 98.0, 103.0]), _trade_id=np.array(["a", "a", "b"]),
                   sequence=np.array([1, 1, 2]), trade_index=np.zeros(3, dtype=int))
        for sign in (-1, 1):
            raw["sgn"][2] = sign
            tape = lg.resolve_trade_identities(raw)
            self.assertIsNone(lg.match_exclusive_hedge_prints(
                tape, np.zeros(2, dtype=bool), t_start_ms=380, t_end_ms=400, aggressor_sgn=sign, qty=5.0,
            ))

    def test_conflict_barrier_requires_enough_proven_volume_and_atomic_allocation(self):
        hp = dict(ts=np.array([380, 381, 381, 382]), sgn=np.full(4, -1),
                  px=np.full(4, 98.0), sz=np.array([1.0, 2.0, 2.0, 6.0]),
                  strict_excluded=np.array([False, False, True, False]),
                  trade_index=np.zeros(4, dtype=int))

        def check(qty, expected):
            used = np.zeros(4, dtype=bool)
            px = lg.match_exclusive_hedge_prints(
                hp, used, t_start_ms=380, t_end_ms=390, aggressor_sgn=-1, qty=qty,
            )
            self.assertEqual(px, expected)
            self.assertEqual(np.flatnonzero(used).tolist(), [] if expected is None else [0, 1])

        check(3.0, None)  # No sequence, even though prices and sizes tie.
        hp["sequence"] = np.array([0, 1, 1, 3])
        check(3.0, None)
        hp["sequence"] = np.ma.array([0, 1, 2, 3], mask=[False, False, True, False])
        check(3.0, None)
        hp["sequence"] = np.arange(4)
        check(4.0, None)  # No jumping over the conflict to the next receipt.
        check(3.0, 98.0)
        del hp["sequence"]
        hp["sgn"][2] = 1
        check(3.0, 98.0)

    def test_scope_evidence_cannot_travel_back_or_supply_new_hedge_volume(self):
        def match(times, *, start=380, end=1200, qty=5.0, size=6.0, **columns):
            n = len(times)
            raw = dict(ts=np.array(times), sgn=np.full(n, -1), px=np.full(n, 98.0), sz=np.full(n, size))
            tape = lg.resolve_trade_identities({**raw, **{k: np.array(v) for k, v in columns.items()}})
            return lg.match_exclusive_hedge_prints(
                tape, np.zeros(len(tape["ts"]), dtype=bool),
                t_start_ms=start, t_end_ms=end, aggressor_sgn=-1, qty=qty,
            )

        partial = dict(_trade_id=["x", "x"], _raw_source=[None, "demo_trades"])
        self.assertEqual(match([381, 1200], **partial), 98.0)
        self.assertIsNone(match([381, 1200], end=1201, **partial))
        self.assertIsNone(match([270, 381], **partial))
        for end, expected in ((1200, 98.0), (1201, None)):
            self.assertEqual(match([381, 900, 1200], end=end, _filename=["a", "b", "a"]), expected)
        for stamps in ([350, None], [None, 350]):
            self.assertIsNone(match([381, 381], size=3.0, _raw_source=["hyperliquid_trades"] * 2,
                                    _trade_id=["x", "x"], _source_time_ms=stamps))

    def test_complete_same_ms_group_uses_the_whole_volume_without_rounding_drift(self):
        ht = [(381, 98.0, 4.996)] + [(381, 103.0, 0.0001)] * 40
        for engine in (mh, sm):
            with self.subTest(engine=engine.__name__):
                for rows in (ht, ht[::-1]):
                    row = self.replay(engine, [(340, 6.0)], rows)
                    self.assertEqual(row["pnl_print_hedge_usd"], -15.48)
                short = self.replay(engine, [(340, 6.0)], [(381, 98.0, 5.0 - 1e-9)])
                self.assertIsNone(short["pnl_print_hedge_usd"])

    def test_filled_clip_has_no_phantom_tail_after_fractional_prints(self):
        for parts, step in [(2, 80.636), (40, 0.001)]:
            amounts = [step] * (parts - 1) + [500.0 - (parts - 1) * step]
            prices = np.array([95.0, 99.0]) if parts == 2 else np.full(parts, 98.0)
            sizes = np.array([0.8488, 4.236]) if parts == 2 else np.array(amounts) / prices
            tape = dict(ts=np.arange(parts + 1) + 340, sgn=np.full(parts + 1, -1),
                        px=np.append(prices, 98.0), sz=np.append(sizes, 1.0))
            fills = list(lg.maker_quote_fills(tape, 0, parts + 1, 1, 100.0, 500.0))
            self.assertEqual(len(fills), parts)
            self.assertAlmostEqual(math.fsum(q for _, q, _ in fills), 500.0)

    def test_maker_ties_require_real_order_and_preserve_large_integer_sequences(self):
        hedge = [(381, 98.0, 6.0), (382, 103.0, 6.0)]
        for engine in (mh, sm):
            for order in ([0, 1], [1, 0]):
                with self.subTest(engine=engine.__name__, order=order):
                    mt = [(340, [1.0, 5.0][i]) for i in order]
                    self.assertIsNone(self.replay(engine, mt, hedge)["pnl_print_hedge_usd"])
                    keys = ([2**53 + i for i in order], [0, 0])
                    proven = self.replay(engine, mt, hedge, maker_keys=keys)
                    self.assertEqual(proven["pnl_print_hedge_usd"], 4.60)
                    self.assertEqual(proven["hedge_executions"], 2)

    def test_maker_cutoff_is_half_open_even_when_rtt_maps_back_into_the_grid(self):
        for engine in (mh, sm):
            with self.subTest(engine=engine.__name__):
                row = self.replay(engine, [(1200, 6.0), (1210, 6.0)], [(1199, 98.0, 6.0)])
                self.assertEqual(row["maker_notional_usd"], 0.0)
                self.assertEqual(row["fills"], 0)
                late = self.replay(engine, [(1190, 6.0)], [(1199, 98.0, 6.0)])
                self.assertEqual(late["maker_notional_usd"], 500.0)
                self.assertEqual(late["terminal_maker_qty"], 5.0)
                self.assertEqual(late["terminal_hedge_qty"], 0.0)
                self.assertEqual(late["hedge_print_coverage_status"], "unmatched")
                self.assertTrue(late["terminal_drain_verified"])
                self.assertFalse(late["hedge_complete"])

    @unittest.skipIf(np is None, "numpy not installed")
    def test_masked_sequence_nulls_sort_last_and_fail_closed_in_partial_buckets(self) -> None:
        # Masked NULL backing integer (0) is lower than real sequence (1), so mask-unaware lexsort
        # would place the NULL row first; mask-aware lexsort must place canonical row first and
        # Missing source keys must still block partial consumption of a mixed-NULL bucket.
        hp = {
            "ts": np.array([650, 650], dtype=np.int64),
            "sgn": np.array([-1, -1], dtype=np.int8),
            "px": np.array([101.0, 99.0], dtype=np.float64),
            "sz": np.array([8.0, 6.0], dtype=np.float64),
            "sequence": np.ma.masked_array(np.array([0, 1], dtype=np.int64), mask=[True, False]),
            "trade_index": np.ma.masked_array(np.array([0, 0], dtype=np.int64), mask=[True, False]),
        }
        norm = lg.normalize_sorted_prints(hp)
        assert norm is not None
        self.assertEqual([float(v) for v in norm["px"]], [99.0, 101.0])
        self.assertEqual(list(np.ma.getmaskarray(norm["sequence"])), [False, True])
        used = np.zeros(2, dtype=bool)
        matched = lg.match_exclusive_hedge_prints(
            norm,
            used,
            t_start_ms=600,
            t_end_ms=1_000,
            aggressor_sgn=-1,
            qty=10.0,
        )
        self.assertIsNone(matched)
        self.assertFalse(used.any())

    def test_load_trades_mixed_canonical_and_legacy_parquet_union_by_name(self) -> None:
        try:
            import duckdb
        except ImportError:
            raise unittest.SkipTest("duckdb not installed") from None
        if np is None:
            self.skipTest("numpy not installed")
        con = duckdb.connect(":memory:", config={"threads": 1})
        try:
            with tempfile.TemporaryDirectory() as tmp:
                canon = Path(tmp) / "canon.parquet"
                legacy = Path(tmp) / "legacy.parquet"
                con.execute(
                    f"""
                    COPY (
                        SELECT 'SYNTH' AS market, 650::BIGINT AS available_at_ms, 'sell' AS aggressor_side,
                               99.0::DOUBLE AS price_f64, 6.0::DOUBLE AS size_f64,
                               false AS is_zero_price_transfer, 1::BIGINT AS sequence, 0::BIGINT AS trade_index
                    ) TO '{canon}' (FORMAT PARQUET)
                    """
                )
                con.execute(
                    f"""
                    COPY (
                        SELECT 'SYNTH' AS market, 650::BIGINT AS available_at_ms, 'sell' AS aggressor_side,
                               101.0::DOUBLE AS price_f64, 8.0::DOUBLE AS size_f64,
                               false AS is_zero_price_transfer
                    ) TO '{legacy}' (FORMAT PARQUET)
                    """
                )
                results = []
                for pair in ([str(canon), str(legacy)], [str(legacy), str(canon)]):
                    hp = lg.load_trades(con, pair, "SYNTH", 0, 1_000)
                    assert hp is not None
                    norm = lg.normalize_sorted_prints(hp)
                    assert norm is not None
                    self.assertEqual(len(norm["ts"]), 2)
                    self.assertEqual(int(np.ma.getmaskarray(norm["sequence"]).sum()), 1)
                    self.assertEqual(int(np.ma.getmaskarray(norm["trade_index"]).sum()), 1)
                    used = np.zeros(len(norm["ts"]), dtype=bool)
                    price = lg.match_exclusive_hedge_prints(
                        norm, used, t_start_ms=600, t_end_ms=1_000, aggressor_sgn=-1, qty=10.0,
                    )
                    self.assertIsNone(price)
                    self.assertFalse(used.any())
                    results.append(([float(x) for x in norm["px"]], price, int(used.sum())))
                self.assertEqual(results[0], results[1])
        finally:
            con.close()

    @unittest.skipIf(np is None, "numpy not installed")
    def test_cross_shard_identical_duplicate_and_early_receipt_dedup(self) -> None:
        # Clause 1 & 2: Identical copies of the same (venue, raw_source, market, trade_id)
        # across shards collapse to the earliest available_at_ms BEFORE time slicing,
        # so a copied sz=6 print never inflates strict coverage to 10, while distinct IDs do.
        raw_copied = {
            "ts": np.array([900_290, 900_310], dtype=np.int64),
            "sgn": np.array([-1, -1], dtype=np.int8),
            "px": np.array([99.0, 99.0]),
            "sz": np.array([6.0, 6.0]),
            "sequence": np.array([1, 1], dtype=np.int64),
            "trade_index": np.array([0, 0], dtype=np.int64),
            "_venue": np.array(["arcus", "arcus"], dtype=object),
            "_raw_source": np.array(["arcus_trades", "arcus_trades"], dtype=object),
            "_market": np.array(["QQQ", "QQQ"], dtype=object),
            "_trade_id": np.array(["tid-0", "tid-0"], dtype=object),
            "_source_time_ms": np.array([900_200, 900_200], dtype=np.int64),
            "_received_at_ms": np.array([900_290, 900_310], dtype=np.int64),
            "_filename": np.array(["shard1.parquet", "shard2.parquet"], dtype=object),
        }
        deduped = lg.resolve_trade_identities(raw_copied, market="QQQ")
        self.assertEqual(len(deduped["ts"]), 1)
        self.assertEqual(int(deduped["ts"][0]), 900_290)
        self.assertFalse(bool(deduped["identity_conflict"][0]))
        self.assertFalse(bool(deduped["strict_excluded"][0]))
        used = np.zeros(1, dtype=bool)
        self.assertIsNone(
            lg.match_exclusive_hedge_prints(
                deduped, used, t_start_ms=900_250, t_end_ms=901_000, aggressor_sgn=-1, qty=10.0,
            )
        )
        # Simulate slice AFTER dedup: if earliest copy was before t0_ms=900_300, slice removes it.
        after_t0 = (deduped["ts"] >= 900_300) & (deduped["ts"] < 901_000)
        self.assertEqual(int(after_t0.sum()), 0)

        # Distinct trade_ids with identical (ts, px, sz) stay separate and cover qty=10.
        raw_distinct = dict(raw_copied)
        raw_distinct["ts"] = np.array([900_290, 900_290], dtype=np.int64)
        raw_distinct["trade_index"] = np.array([0, 1], dtype=np.int64)
        raw_distinct["_trade_id"] = np.array(["tid-0", "tid-1"], dtype=object)
        distinct = lg.resolve_trade_identities(raw_distinct, market="QQQ")
        self.assertEqual(len(distinct["ts"]), 2)
        self.assertEqual(
            lg.match_exclusive_hedge_prints(
                distinct, np.zeros(2, dtype=bool),
                t_start_ms=900_250, t_end_ms=901_000, aggressor_sgn=-1, qty=10.0,
            ),
            99.0,
        )

    @unittest.skipIf(np is None, "numpy not installed")
    def test_identity_scope_isolation_and_hyperliquid_source_time(self) -> None:
        # Cross-venue, cross-raw_source, and cross-market records with identical trade_id
        # are distinct scopes, and hyperliquid_trades scopes on (..., trade_id, source_time_ms).
        raw = {
            "ts": np.array([100, 100, 100, 100, 100], dtype=np.int64),
            "sgn": np.array([-1, -1, -1, -1, -1], dtype=np.int8),
            "px": np.array([10.0, 10.0, 10.0, 10.0, 10.0]),
            "sz": np.array([2.0, 2.0, 2.0, 2.0, 2.0]),
            "_venue": np.array(["arcus", "arcus", "lighter", "hyperliquid", "hyperliquid"], dtype=object),
            "_raw_source": np.array(
                ["arcus_trades", "arcus_alt", "lighter_trades", "hyperliquid_trades", "hyperliquid_trades"],
                dtype=object,
            ),
            "_market": np.array(["QQQ", "QQQ", "QQQ", "QQQ", "QQQ"], dtype=object),
            "_trade_id": np.array(["shared-1", "shared-1", "shared-1", "hl-1", "hl-1"], dtype=object),
            "_source_time_ms": np.array([100, 100, 100, 100, 101], dtype=np.int64),
        }
        out = lg.resolve_trade_identities(raw, market="QQQ")
        self.assertEqual(len(out["ts"]), 5)
        self.assertFalse(bool(out["strict_excluded"].any()))

    @unittest.skipIf(np is None, "numpy not installed")
    def test_conflicting_identity_payload_excludes_strict_volume_and_preserves_bbo(self) -> None:
        # Clause 3: Same identity with conflicting price/size/side/exchange time records a conflict
        # and excludes that identity from strict hedge coverage while preserving BBO simulation.
        base = {
            "ts": np.array([381, 381], dtype=np.int64),
            "sgn": np.array([-1, -1], dtype=np.int8),
            "px": np.array([98.0, 99.0]),
            "sz": np.array([6.0, 6.0]),
            "sequence": np.array([1, 1], dtype=np.int64),
            "trade_index": np.array([0, 0], dtype=np.int64),
            "_venue": np.array(["arcus", "arcus"], dtype=object),
            "_raw_source": np.array(["arcus_trades", "arcus_trades"], dtype=object),
            "_market": np.array(["QQQ", "QQQ"], dtype=object),
            "_trade_id": np.array(["conflict-1", "conflict-1"], dtype=object),
            "_source_time_ms": np.array([380, 380], dtype=np.int64),
            "_price_dec": np.array(["98.0", "99.0"], dtype=object),
            "_size_dec": np.array(["6.0", "6.0"], dtype=object),
        }
        rev = {k: v[::-1].copy() for k, v in base.items()}
        r1 = lg.resolve_trade_identities(base, market="QQQ")
        r2 = lg.resolve_trade_identities(rev, market="QQQ")
        for r in (r1, r2):
            self.assertEqual(len(r["ts"]), 1)
            self.assertTrue(bool(r["identity_conflict"][0]))
            self.assertTrue(bool(r["strict_excluded"][0]))
        mt = {"ts": np.array([340], dtype=np.int64), "sgn": np.array([-1], dtype=np.int8),
              "px": np.array([98.0]), "sz": np.array([6.0])}
        n = 1200 // sm.STEP_MS
        bid, ask, hb, ha = (np.full(n, p) for p in (100.0, 102.0, 101.0, 101.1))
        age = np.zeros(n, dtype=int)
        for eng_res in (
            mh.simulate_maker_hedge(
                bid, ask, age, hb, ha, age, mt, hedge_prints=r1, improve=False,
                maker_delay_ms=40, t0_ms=0, e0_bps=1.0, alpha=0.1, tick=0.01,
                hedge_delay_ms=40, maker_fee_bps=0.0, maker_taker_fee_bps=0.0,
                hedge_fee_bps=0.0, warmup_steps=1, decision_steps=n - 1,
                max_age_steps=1, clip_usd=500.0, skew_bps=0.0,
            ),
            sm.simulate_shielded_maker_hedge(
                bid, ask, age, hb, ha, age, bid, age, mt, r1, t0_ms=0, e0_bps=1.0,
                alpha=0.1, tick=0.01, speedbump_ms=300, rtt_ms=40, hedge_delay_ms=40,
                maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=1.5, warmup_steps=1,
                decision_steps=n - 1, max_age_steps=1, clip_usd=500.0, skew_bps=0.0,
            ),
        ):
            self.assertEqual(eng_res["pnl_usd"], -0.5)
            self.assertIsNone(eng_res["pnl_print_hedge_usd"])
            self.assertEqual(eng_res["hedge_print_checked"], 0)
            self.assertEqual(eng_res["hedge_print_identity_conflicts"], 1)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_null_trade_id_never_merges_and_blocks_overlapping_shards(self) -> None:
        # Clause 4: NULL/empty trade_id rows never collapse; overlapping shards mark them
        # unproven/strict_excluded, while strictly disjoint shards remain eligible.
        overlap_raw = {
            "ts": np.array([381, 382], dtype=np.int64),
            "sgn": np.array([-1, -1], dtype=np.int8),
            "px": np.array([99.0, 99.0]),
            "sz": np.array([6.0, 6.0]),
            "_trade_id": np.array([None, ""], dtype=object),
            "_filename": np.array(["a.parquet", "b.parquet"], dtype=object),
        }
        ov = lg.resolve_trade_identities(overlap_raw, market="SYNTH")
        self.assertEqual(len(ov["ts"]), 2)
        self.assertEqual(int(ov["unproven_identity"].sum()), 0)  # disjoint [381] vs [382]
        # With actual overlapping intervals [380..382] and [381..383]: both shards overlap!
        both_overlap = {
            "ts": np.array([380, 381, 382, 383], dtype=np.int64),
            "sgn": np.array([-1, -1, -1, -1], dtype=np.int8),
            "px": np.array([99.0, 99.0, 99.0, 99.0]),
            "sz": np.array([3.0, 3.0, 3.0, 3.0]),
            "_trade_id": np.array([None, "", None, None], dtype=object),
            "_filename": np.array(["a.parquet", "b.parquet", "a.parquet", "b.parquet"], dtype=object),
        }
        ov2 = lg.resolve_trade_identities(both_overlap, market="SYNTH")
        self.assertEqual(len(ov2["ts"]), 4)
        self.assertEqual(int(ov2["unproven_identity"].sum()), 4)
        self.assertIsNone(
            lg.match_exclusive_hedge_prints(
                ov2, np.zeros(4, dtype=bool), t_start_ms=379, t_end_ms=400, aggressor_sgn=-1, qty=6.0,
            )
        )
        # Disjoint file intervals [380..381] vs [390..391] allow unmerged null-ID rows.
        disjoint = dict(both_overlap)
        disjoint["ts"] = np.array([380, 390, 381, 391], dtype=np.int64)
        dis = lg.resolve_trade_identities(disjoint, market="SYNTH")
        self.assertEqual(int(dis["unproven_identity"].sum()), 0)
        self.assertEqual(
            lg.match_exclusive_hedge_prints(
                dis, np.zeros(4, dtype=bool), t_start_ms=379, t_end_ms=400, aggressor_sgn=-1, qty=6.0,
            ),
            99.0,
        )

    def test_load_trades_cross_shard_identity_dedup_conflict_and_null_id(self) -> None:
        try:
            import duckdb
        except ImportError:
            raise unittest.SkipTest("duckdb not installed") from None
        if np is None:
            self.skipTest("numpy not installed")
        con = duckdb.connect(":memory:", config={"threads": 1})
        try:
            with tempfile.TemporaryDirectory() as tmp:
                s1 = Path(tmp) / "shard1.parquet"
                s2 = Path(tmp) / "shard2.parquet"
                con.execute(
                    f"""
                    COPY (
                        SELECT 'arcus' AS venue, 'arcus_trades' AS raw_source, 'QQQ' AS market,
                               500::BIGINT AS available_at_ms, 500::BIGINT AS received_at_ms,
                               450::BIGINT AS source_time_ms, 'dup-early' AS trade_id,
                               'sell' AS aggressor_side, 99.0::DOUBLE AS price_f64, 6.0::DOUBLE AS size_f64,
                               false AS is_zero_price_transfer, 1::BIGINT AS sequence, 0::BIGINT AS trade_index
                        UNION ALL
                        SELECT 'arcus', 'arcus_trades', 'QQQ', 650::BIGINT, 650::BIGINT,
                               600::BIGINT, 'conf-1', 'sell', 98.0::DOUBLE, 6.0::DOUBLE,
                               false, 2::BIGINT, 0::BIGINT
                    ) TO '{s1}' (FORMAT PARQUET)
                    """
                )
                con.execute(
                    f"""
                    COPY (
                        SELECT 'arcus' AS venue, 'arcus_trades' AS raw_source, 'QQQ' AS market,
                               650::BIGINT AS available_at_ms, 660::BIGINT AS received_at_ms,
                               450::BIGINT AS source_time_ms, 'dup-early' AS trade_id,
                               'sell' AS aggressor_side, 99.0::DOUBLE AS price_f64, 6.0::DOUBLE AS size_f64,
                               false AS is_zero_price_transfer, 1::BIGINT AS sequence, 0::BIGINT AS trade_index
                        UNION ALL
                        SELECT 'arcus', 'arcus_trades', 'QQQ', 660::BIGINT, 660::BIGINT,
                               600::BIGINT, 'conf-1', 'sell', 99.0::DOUBLE, 6.0::DOUBLE,
                               false, 3::BIGINT, 0::BIGINT
                    ) TO '{s2}' (FORMAT PARQUET)
                    """
                )
                # [600, 660) precedes the 660ms conflicting copy; [600, 1000) observes it and excludes conf-1.
                hp = lg.load_trades(con, [str(s1), str(s2)], "QQQ", 600, 1_000)
                hp_rev = lg.load_trades(con, [str(s2), str(s1)], "QQQ", 600, 1_000)
                assert hp is not None and hp_rev is not None
                for key in (
                    "ts", "sequence", "trade_index", "identity_conflict", "identity_conflict_at_ms",
                    "strict_excluded", "unproven_at_ms", "side_conflict_at_ms", "same_receipt_copy",
                ):
                    np.testing.assert_array_equal(hp[key], hp_rev[key])
                self.assertEqual(len(hp["ts"]), 1)
                self.assertTrue(bool(hp["identity_conflict"][0]))
                self.assertEqual(int(hp["identity_conflict_at_ms"][0]), 660)
                self.assertEqual(
                    lg.match_exclusive_hedge_prints(
                        hp, np.zeros(1, dtype=bool), t_start_ms=600, t_end_ms=660, aggressor_sgn=-1, qty=6.0,
                    ),
                    98.0,
                )
                self.assertIsNone(
                    lg.match_exclusive_hedge_prints(
                        hp, np.zeros(1, dtype=bool), t_start_ms=600, t_end_ms=1_000, aggressor_sgn=-1, qty=6.0,
                    )
                )
                # Mixed canonical vs legacy shard missing raw_source must not double-count QQQ dup-legacy.
                s_leg = Path(tmp) / "legacy_nosrc.parquet"
                con.execute(
                    f"""
                    COPY (
                        SELECT 'QQQ' AS market, 650::BIGINT AS available_at_ms, 'sell' AS aggressor_side,
                               98.0::DOUBLE AS price_f64, 6.0::DOUBLE AS size_f64,
                               false AS is_zero_price_transfer, 1::BIGINT AS sequence, 0::BIGINT AS trade_index,
                               'dup-early' AS trade_id
                    ) TO '{s_leg}' (FORMAT PARQUET)
                    """
                )
                hp_mix1 = lg.load_trades(con, [str(s1), str(s_leg)], "QQQ", 0, 1_000)
                hp_mix2 = lg.load_trades(con, [str(s_leg), str(s1)], "QQQ", 0, 1_000)
                assert hp_mix1 is not None and hp_mix2 is not None
                np.testing.assert_array_equal(hp_mix1["unproven_identity"], hp_mix2["unproven_identity"])
                self.assertEqual(int(hp_mix1["unproven_identity"].sum()), 1)
        finally:
            con.close()

    @unittest.skipIf(np is None, "numpy not installed")
    def test_conflict_clock_availability_boundaries_and_prefix_causality(self) -> None:
        def resolve(times: list[int]) -> dict[str, Any]:
            return lg.resolve_trade_identities({
                "ts": np.array(times, dtype=np.int64),
                "sgn": np.array([-1, -1], dtype=np.int8),
                "px": np.array([99.0, 100.0]),
                "sz": np.array([12.0, 12.0]),
                "_trade_id": np.array(["synthetic", "synthetic"], dtype=object),
            })

        tape = resolve([1100, 1150])
        self.assertEqual(tape["identity_conflict"].tolist(), [True])
        self.assertEqual(tape["identity_conflict_at_ms"].tolist(), [1150])
        for end_ms, expected_px, expected_used in ((1149, 99.0, 1), (1150, 99.0, 1), (1151, None, 0)):
            used = np.zeros(1, dtype=bool)
            got = lg.match_exclusive_hedge_prints(
                tape, used, t_start_ms=1100, t_end_ms=end_ms, aggressor_sgn=-1, qty=10.0,
            )
            self.assertEqual(got, expected_px)
            self.assertEqual(int(used.sum()), expected_used)
        self.assertEqual(list(lg.maker_quote_fills(tape, 0, 1, 1, 101.0, 1000.0)), [(1100, 1000.0, True)])
        same_ms = resolve([1100, 1100])
        self.assertEqual(list(lg.maker_quote_fills(same_ms, 0, 1, 1, 101.0, 1000.0)), [(1100, 1000.0, False)])

        # Post-horizon conflict preserves prefix strict PnL while recording archive conflict count.
        late_conflict = lg.resolve_trade_identities(
            {
                "ts": np.array([381, 2_500_000], dtype=np.int64),
                "sgn": np.array([-1, -1], dtype=np.int8),
                "px": np.array([98.0, 99.5]),
                "sz": np.array([6.0, 6.0]),
                "sequence": np.array([1, 2], dtype=np.int64),
                "trade_index": np.array([0, 0], dtype=np.int64),
                "_venue": np.array(["arcus", "arcus"], dtype=object),
                "_raw_source": np.array(["arcus_trades", "arcus_trades"], dtype=object),
                "_market": np.array(["QQQ", "QQQ"], dtype=object),
                "_trade_id": np.array(["late-1", "late-1"], dtype=object),
            },
            market="QQQ",
        )
        mt = {"ts": np.array([340], dtype=np.int64), "sgn": np.array([-1], dtype=np.int8),
              "px": np.array([98.0]), "sz": np.array([6.0])}
        n = 1200 // sm.STEP_MS
        bid, ask, hb, ha = (np.full(n, p) for p in (100.0, 102.0, 101.0, 101.1))
        age = np.zeros(n, dtype=int)
        for eng_res in (
            mh.simulate_maker_hedge(
                bid, ask, age, hb, ha, age, mt, hedge_prints=late_conflict, improve=False,
                maker_delay_ms=40, t0_ms=0, e0_bps=1.0, alpha=0.1, tick=0.01,
                hedge_delay_ms=40, maker_fee_bps=0.0, maker_taker_fee_bps=0.0,
                hedge_fee_bps=0.0, warmup_steps=1, decision_steps=n - 1,
                max_age_steps=1, clip_usd=500.0, skew_bps=0.0,
            ),
            sm.simulate_shielded_maker_hedge(
                bid, ask, age, hb, ha, age, bid, age, mt, late_conflict, t0_ms=0, e0_bps=1.0,
                alpha=0.1, tick=0.01, speedbump_ms=300, rtt_ms=40, hedge_delay_ms=40,
                maker_taker_fee_bps=0.0, hedge_fee_bps=0.0, shield_bps=1.5, warmup_steps=1,
                decision_steps=n - 1, max_age_steps=1, clip_usd=500.0, skew_bps=0.0,
            ),
        ):
            self.assertEqual(eng_res["pnl_print_hedge_usd"], -15.5)
            self.assertEqual(eng_res["hedge_print_checked"], 1)
            self.assertEqual(eng_res["hedge_print_identity_conflicts"], 1)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_missing_raw_source_shard_cannot_double_count_same_market_trade_id(self) -> None:
        raw = {
            "ts": np.array([900_290, 900_290], dtype=np.int64),
            "sgn": np.array([-1, -1], dtype=np.int8),
            "px": np.array([99.0, 99.0]),
            "sz": np.array([6.0, 6.0]),
            "sequence": np.array([1, 1], dtype=np.int64),
            "trade_index": np.array([0, 0], dtype=np.int64),
            "_raw_source": np.array(["arcus_trades", None], dtype=object),
            "_market": np.array(["QQQ-USD", "QQQ-USD"], dtype=object),
            "_trade_id": np.array(["synth-primary", "synth-primary"], dtype=object),
            "_filename": np.array(["part.parquet", "extra.parquet"], dtype=object),
        }
        for invalid in ([1.1, 1.9], [-1, -1], np.array([1, 1], dtype=object)):
            tape = lg.resolve_trade_identities({**raw, "sequence": np.array(invalid)})
            self.assertIsNone(lg.match_exclusive_hedge_prints(
                tape, np.zeros(2, dtype=bool), t_start_ms=900_290, t_end_ms=901_290, aggressor_sgn=-1, qty=6.0,
            ))
        for inp in (raw, {k: v[::-1].copy() for k, v in raw.items()}):
            out = lg.resolve_trade_identities(inp, market="QQQ-USD")
            self.assertEqual(len(out["ts"]), 2)
            self.assertEqual(int(out["unproven_identity"].sum()), 1)
            self.assertEqual(int(out["strict_excluded"].sum()), 1)
            used = np.zeros(2, dtype=bool)
            self.assertIsNone(
                lg.match_exclusive_hedge_prints(
                    out, used, t_start_ms=900_290, t_end_ms=901_290, aggressor_sgn=-1, qty=10.0,
                )
            )
            self.assertEqual(
                lg.match_exclusive_hedge_prints(
                    out, used, t_start_ms=900_290, t_end_ms=901_290, aggressor_sgn=-1, qty=6.0,
                ),
                99.0,
            )

    def test_maker_quote_rows_filters_unconflicted_same_receipt_copy_and_preserves_conflicts(self):
        canonical = dict(ts=250, sgn=-1, px=98., sz=6., sequence=1, trade_index=0, _trade_id="mk-1",
                         _transaction_time_us=240000, _raw_source="arcus_trades", _filename="canon.parquet")
        copy = dict(canonical, _raw_source=None, _filename="legacy.parquet")

        def resolve(*events):
            data = {k: np.array([row[k] for row in events]) for k in canonical}
            return lg.resolve_trade_identities(data, market="QQQ-USD")

        def fills(tape):
            stop = int(np.searchsorted(tape["ts"], 251))
            return [row[1:] for row in lg.maker_quote_rows(tape, 0, stop, 1, 100., 1000.)]

        def replay(engine, tape):
            return self.replay(engine, tape, [(300, 101., 10.)], fee=4., maker_fee=2., clip_usd=1000.)

        # Keep the copy for audit, but consume only one 588 USD fill in either engine.
        single = [(588., True, True, None)]
        baseline = resolve(canonical)
        for events in ((canonical, copy), (copy, canonical)):
            out = resolve(*events)
            self.assertEqual(int(out["same_receipt_copy"].sum()), 1)
            self.assertEqual(fills(out), single)
            for engine in (mh, sm):
                result = replay(engine, out)
                self.assertEqual(result, replay(engine, baseline))
                self.assertEqual(result["maker_notional_usd"], 588.)
                self.assertEqual(result["hedge_print_checked"], 1)
                if engine is mh:
                    self.assertFalse(result["max_abs_clips_order_ambiguous"])

        # The canonical or legacy scope can contradict itself. At equal source
        # keys the first payload seen must not select a different fill amount.
        for conflict in (dict(copy, px=99.), dict(canonical, _transaction_time_us=240001)):
            for events in permutations((canonical, copy, conflict)):
                out = resolve(*events)
                self.assertTrue(out["identity_conflict"].any())
                self.assertEqual(fills(out), [(1000., False, False, 588.)])
            late = resolve(canonical, copy, dict(conflict, ts=260))
            self.assertTrue(late["identity_conflict"].any())
            self.assertEqual(fills(late), single)

        distinct = resolve(canonical, dict(canonical, sequence=2, _trade_id="mk-2"))
        self.assertEqual(fills(distinct), [*single, (412., True, True, None)])

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hybrid_clip_bounded_passive_exit_budget_partial_fill_and_conflict(self):
        n = 160
        ref = np.full(n, 100.0)
        bid = np.full(n, 99.99)
        ask = np.full(n, 100.01)
        bsz = np.full(n, 40.0)  # 0.5 * L1 >= $2,000 -> clips 500 and 1000 bind directly
        asz = np.full(n, 40.0)
        z = np.zeros(n, int)
        # Signal at step 20 (entry step 22 -> wall 2300ms, hold 10 steps -> timeout 3300ms).
        ref[20] = 100.10
        # Trailing ask touch lifts to 100.20 at step 24 (t=2400..2500ms) while print hits 100.30 at 2680ms.
        bid[24:28] = 100.19
        ask[24:28] = 100.20

        # 1) Tiny 0.001-base print leaves almost all notional to taker timeout fallback.
        tiny_prints = {
            "ts": np.array([2680], dtype=np.int64),
            "sgn": np.array([1], dtype=np.int8),
            "px": np.array([100.30]),
            "sz": np.array([0.001]),
        }
        r_tiny = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, z, z, tiny_prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        self.assertEqual(r_tiny["trades"], 1)
        self.assertEqual(r_tiny["passive_fills"], 0)
        self.assertEqual(r_tiny["partial_passive_fills"], 1)
        self.assertLess(r_tiny["clip_pnl_usd"]["1000"], 0.0)

        # 2) 5-base (~$500) print fills $500 clip completely passively, splits $1000 clip ~50/50,
        #    and keeps overlapping signal at step 27 blocked until taker timeout step 32!
        ref_overlap = ref.copy()
        ref_overlap[27] = 100.10
        mid_prints = {
            "ts": np.array([2680], dtype=np.int64),
            "sgn": np.array([1], dtype=np.int8),
            "px": np.array([100.30]),
            "sz": np.array([5.0]),
        }
        r_500 = hl.simulate_hybrid(
            ref_overlap, bid, ask, bsz, asz, z, z, mid_prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=500.0,
        )
        r_1000 = hl.simulate_hybrid(
            ref_overlap, bid, ask, bsz, asz, z, z, mid_prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        self.assertEqual(r_500["trades"], 2)  # exited fully at 2680ms -> step 26 < 27
        self.assertEqual(r_500["passive_fills"], 1)
        self.assertEqual(r_1000["trades"], 1)  # partial fill waits until x_=32 > 27
        self.assertEqual(r_1000["partial_passive_fills"], 1)

        # 3) Receipt-time identity conflict blocks passive fill; later conflict preserves causal fill.
        conflict_base = {
            "ts": np.array([2680], dtype=np.int64),
            "sgn": np.array([1], dtype=np.int8),
            "px": np.array([100.30]),
            "sz": np.array([12.0]),
            "strict_excluded": np.array([True]),
            "unproven_identity": np.array([False]),
            "same_receipt_copy": np.array([False]),
        }
        r_early_conf = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, z, z,
            {**conflict_base, "identity_conflict_at_ms": np.array([2680], dtype=np.int64)},
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        r_late_conf = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, z, z,
            {**conflict_base, "identity_conflict_at_ms": np.array([10_000], dtype=np.int64)},
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        self.assertEqual(r_early_conf["passive_fills"], 0)
        self.assertEqual(r_early_conf["partial_passive_fills"], 0)
        self.assertEqual(r_late_conf["passive_fills"], 1)
        self.assertGreater(r_late_conf["clip_pnl_usd"]["1000"], 1.5)

    def test_hybrid_unsettled_residue_and_single_l1_exit_size_gate(self):
        # 1) Long bounded clip: repeated shallow bid snapshots + partial print leave unsettled residue.
        n = 50
        ref = np.full(n, 100.0)
        bid = np.full(n, 99.99)
        ask = np.full(n, 100.00)
        bsz = np.full(n, 40.0)
        asz = np.full(n, 40.0)
        z = np.zeros(n, int)
        ref[20] = 100.10  # e=22, x_orig=32; partial passive print leaves 8.0 base remaining.
        bid[24:28] = 100.19
        ask[24:28] = 100.20
        bsz[32:] = 4.0  # repeated 4.0 ticks must not sum to 8.0 across snapshots
        prints = {
            "ts": np.array([2680], dtype=np.int64),
            "sgn": np.array([1], dtype=np.int8),
            "px": np.array([100.30]),
            "sz": np.array([2.0]),
        }
        r_long_unsettled = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, z, z, prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=1.0, maker_fee_bps=0.5, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        self.assertEqual(r_long_unsettled["trades"], 0)
        self.assertEqual(r_long_unsettled["unsettled_exits"], 1)
        self.assertEqual(r_long_unsettled["deferred_exits"], 0)
        self.assertEqual(r_long_unsettled["partial_passive_fills"], 1)
        self.assertAlmostEqual(r_long_unsettled["terminal_partial_passive_base"], 2.0, places=9)
        self.assertAlmostEqual(r_long_unsettled["terminal_open_base"], 8.0, places=9)
        exp_long_cash = (200.40 - 1000.0) - (1000.0 * 1.0 + 200.40 * 0.5) * 1e-4
        self.assertAlmostEqual(r_long_unsettled["terminal_cash_net_fees_usd"], exp_long_cash, places=6)

        # 2) Short bounded clip: repeated shallow ask snapshots record negative open base and net short cash.
        ref_short = np.full(n, 100.0)
        ref_short[20] = 99.89
        bid_s = np.full(n, 100.00)
        ask_s = np.full(n, 100.01)
        asz_s = np.full(n, 40.0)
        asz_s[32:] = 4.0
        r_short_unsettled = hl.simulate_hybrid(
            ref_short, bid_s, ask_s, bsz, asz_s, z, z, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=1.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        self.assertEqual(r_short_unsettled["trades"], 0)
        self.assertEqual(r_short_unsettled["unsettled_exits"], 1)
        self.assertAlmostEqual(r_short_unsettled["terminal_open_base"], -10.0, places=9)
        self.assertAlmostEqual(r_short_unsettled["terminal_cash_net_fees_usd"], 999.90, places=6)

        # 3) One later sufficient L1 snapshot settles the trade and clears terminal fields.
        bsz_defer = bsz.copy()
        bsz_defer[45] = 10.0
        bid_defer = bid.copy()
        bid_defer[45] = 100.20
        r_deferred = hl.simulate_hybrid(
            ref, bid_defer, ask, bsz_defer, asz, z, z, prints,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=1.0, maker_fee_bps=0.5, exit_mode="passive_trail_touch",
            warmup_steps=10, decision_steps=n, max_age_steps=5, clip_usd=1000.0,
        )
        self.assertEqual(r_deferred["trades"], 1)
        self.assertEqual(r_deferred["unsettled_exits"], 0)
        self.assertEqual(r_deferred["deferred_exits"], 1)
        self.assertAlmostEqual(r_deferred["terminal_open_base"], 0.0, places=9)
        self.assertAlmostEqual(r_deferred["terminal_cash_net_fees_usd"], 0.0, places=9)
        self.assertAlmostEqual(r_deferred["terminal_partial_passive_base"], 0.0, places=9)

        # 4) main() W19 gate blocks an arm with >=20 profitable trades when an unsettled tail exists.
        lbl = "lighter_rh ETH <- binance"
        arm = {
            "pair": ("binance", "ETHUSDT", "lighter_robinhood", "0", "crypto", lbl),
            "theta_bps": 2.0, "hold_steps": 10, "tau_s": 1.0,
        }
        w = hl.WARMUP_MS // hl.STEP_MS
        d = max(1, math.ceil(ll.TAKER_DELAY_MS["lighter_robinhood"] / hl.STEP_MS))
        m_len = w + 1200
        tail_i = m_len - d - 12
        r_mid = np.full(m_len, 100.0)
        b_arr = np.full(m_len, 99.99)
        a_arr = np.full(m_len, 100.00)
        bs_arr = np.full(m_len, 40.0)
        as_arr = np.full(m_len, 40.0)
        age0 = np.zeros(m_len, int)
        for k in range(20):
            idx = w + 10 + k * 50
            r_mid[idx] = 100.20
            b_arr[idx + d + 10] = 100.20
            a_arr[idx + d + 10] = 100.21
        r_mid[tail_i] = 100.20

        class _MockGrid:
            def __init__(self, mid_v, bid_v, ask_v, bsz_v, asz_v):
                self._mid = mid_v
                self.bid = bid_v
                self.ask = ask_v
                self.bid_sz = bsz_v
                self.ask_sz = asz_v
                self.age_steps = age0
                self.t0_ms = 0

            def mid(self):
                return self._mid

        def make_data(shallow_tail: bool):
            bs_case = bs_arr.copy()
            if shallow_tail:
                bs_case[tail_i + d + 10:] = 1.0
            return {
                "ref": _MockGrid(r_mid, r_mid, r_mid, bs_case, as_arr),
                "tgt": _MockGrid(0.5 * (b_arr + a_arr), b_arr, a_arr, bs_case, as_arr),
                "prints": None,
            }

        with tempfile.TemporaryDirectory() as td:
            out_blocked = Path(td) / "blocked.json"
            out_clean = Path(td) / "clean.json"
            for shallow, out_path in [(True, out_blocked), (False, out_clean)]:
                with (
                    patch.object(hl, "FROZEN_ARMS", [arm]),
                    patch.object(hl.lg, "connect", return_value=object()),
                    patch.object(hl.ll, "load_pair", return_value=make_data(shallow)),
                    patch.object(hl.wf, "discover_crypto_windows", return_value={}),
                    patch.object(sys, "argv", ["research_lead_lag_hybrid.py", "--output", str(out_path)]),
                ):
                    self.assertEqual(hl.main(), 0)
            rep_blocked = json.loads(out_blocked.read_text(encoding="utf-8"))
            rep_clean = json.loads(out_clean.read_text(encoding="utf-8"))
            w19_taker = rep_blocked["w19_selection"][lbl]["taker_only"]
            self.assertEqual(w19_taker["trades"], 20)
            self.assertGreater(w19_taker["clip_pnl_usd"]["1000"], 0.0)
            self.assertEqual(w19_taker["unsettled_exits"], 1)
            self.assertEqual(rep_blocked["frozen_portfolio_arms"], [])
            self.assertEqual(len(rep_clean["frozen_portfolio_arms"]), 1)

    def test_hybrid_forward_clip_mask_and_incomplete_window_aggregation(self):
        # 1) summarize_usd_series keeps observed 0.0 distinct from missing None entries.
        obs_zero = hl.summarize_usd_series([0.0, 10.0])
        self.assertEqual(obs_zero["windows"], 2)
        self.assertNotIn("incomplete_windows", obs_zero)
        self.assertNotIn("sample_scope", obs_zero)
        self.assertAlmostEqual(obs_zero["total_usd"], 10.0, places=6)
        self.assertAlmostEqual(obs_zero["mean_usd_per_window"], 5.0, places=6)

        with_gap = hl.summarize_usd_series([0.0, None, 10.0])
        self.assertEqual(with_gap["windows"], 2)
        self.assertEqual(with_gap["incomplete_windows"], 1)
        self.assertEqual(with_gap["sample_scope"], "complete_windows_only")
        self.assertAlmostEqual(with_gap["total_usd"], 10.0, places=6)
        self.assertAlmostEqual(with_gap["mean_usd_per_window"], 5.0, places=6)

        all_missing = hl.summarize_usd_series([None, None])
        self.assertEqual(
            all_missing,
            {"windows": 0, "incomplete_windows": 2, "sample_scope": "complete_windows_only"},
        )

        # 2) portfolio_clip_value helper checks empty labels, missing arms, unsettled clips, and clean sums.
        self.assertIsNone(hl.portfolio_clip_value({}, [], "1000"))
        self.assertIsNone(hl.portfolio_clip_value({"a": None}, ["a"], "1000"))
        clip_rows = {
            "a": {
                "settled_prefix_usd": {"1000": 12.5, "2000": 25.0},
                "clip_evidence": {"1000": {"unsettled_exits": 0}, "2000": {"unsettled_exits": 1}},
            },
            "b": {
                "settled_prefix_usd": {"1000": 7.5, "2000": 15.0},
                "clip_evidence": {"1000": {"unsettled_exits": 0}, "2000": {"unsettled_exits": 0}},
            },
        }
        self.assertAlmostEqual(hl.portfolio_clip_value(clip_rows, ["a", "b"], "1000"), 20.0, places=6)
        self.assertIsNone(hl.portfolio_clip_value(clip_rows, ["a", "b"], "2000"))

        # 3) main() masks per-clip portfolio stats across unsettled W20 $2000, missing W22 SOL, and W25.
        eth_lbl, sol_lbl = "lighter ETH <- binance", "lighter SOL <- binance"
        arms = [
            {"pair": ("binance", "ETHUSDT", "lighter", "0", "crypto", eth_lbl),
             "theta_bps": 2.0, "hold_steps": 10, "tau_s": 1.0},
            {"pair": ("binance", "SOLUSDT", "lighter", "3", "crypto", sol_lbl),
             "theta_bps": 2.0, "hold_steps": 10, "tau_s": 1.0},
        ]
        w = hl.WARMUP_MS // hl.STEP_MS
        d = max(1, math.ceil(ll.TAKER_DELAY_MS["lighter"] / hl.STEP_MS))
        m_len = w + 1200
        tail_i = m_len - d - 12
        age0 = np.zeros(m_len, int)

        class _MaskGrid:
            def __init__(self, mid_v, bid_v, ask_v, bsz_v, asz_v):
                self._mid = mid_v
                self.bid = bid_v
                self.ask = ask_v
                self.bid_sz = bsz_v
                self.ask_sz = asz_v
                self.age_steps = age0
                self.t0_ms = 0

            def mid(self):
                return self._mid

        def make_case(w20_shallow_2k: bool):
            r_mid = np.full(m_len, 100.0)
            b_arr = np.full(m_len, 99.99)
            a_arr = np.full(m_len, 100.00)
            bs_arr = np.full(m_len, 50.0)
            as_arr = np.full(m_len, 50.0)
            for k in range(20):
                idx = w + 10 + k * 50
                r_mid[idx] = 100.20
                b_arr[idx + d + 10] = 100.20
                a_arr[idx + d + 10] = 100.21
            if w20_shallow_2k:
                r_mid[tail_i] = 100.20
                bs_arr[tail_i + d + 10:] = 12.0  # $500 (5b) & $1000 (10b) fit; $2000 (20b) stays open
            return {
                "ref": _MaskGrid(r_mid, r_mid, r_mid, bs_arr, as_arr),
                "tgt": _MaskGrid(0.5 * (b_arr + a_arr), b_arr, a_arr, bs_arr, as_arr),
                "prints": None,
            }

        def fake_load(_con, _lake, win_key: str, pair, *, with_capacity_id: bool = False):
            self.assertTrue(with_capacity_id)
            sym_lbl = pair[5]
            if win_key in ("w22", "w25") and sym_lbl == sol_lbl:
                return None
            if win_key == "w20" and sym_lbl == eth_lbl:
                return make_case(True)
            return make_case(False)

        with tempfile.TemporaryDirectory() as td:
            out_path = Path(td) / "forward_mask.json"
            with (
                patch.object(hl, "FROZEN_ARMS", arms),
                patch.object(hl.lg, "connect", return_value=object()),
                patch.object(hl.ll, "load_pair", side_effect=fake_load),
                patch.object(
                    hl.wf,
                    "discover_crypto_windows",
                    return_value={20: "c20", 21: "c21", 22: "c22", 25: "c25"},
                ),
                patch.object(
                    sys,
                    "argv",
                    ["research_lead_lag_hybrid.py", "--include-w25", "--output", str(out_path)],
                ),
            ):
                self.assertEqual(hl.main(), 0)
            rep = json.loads(out_path.read_text(encoding="utf-8"))

        self.assertEqual([a["label"] for a in rep["frozen_portfolio_arms"]], [eth_lbl, sol_lbl])
        for section in (
            rep["portfolio_by_clip_usd"],
            rep["forward_w20_w24_by_clip_usd"],
            rep["core_eth_sol_basket_usd"]["w01_w24_by_clip_usd"],
            rep["core_eth_sol_basket_usd"]["forward_w20_w24_by_clip_usd"],
        ):
            for clip_key in ("500", "1000"):
                self.assertEqual(section[clip_key]["windows"], 2)
                self.assertEqual(section[clip_key]["incomplete_windows"], 1)
                self.assertEqual(section[clip_key]["sample_scope"], "complete_windows_only")
            self.assertEqual(section["2000"]["windows"], 1)
            self.assertEqual(section["2000"]["incomplete_windows"], 2)
            self.assertEqual(section["2000"]["sample_scope"], "complete_windows_only")

        self.assertIsNotNone(rep["per_window_1000_usd"]["20"])
        self.assertIsNotNone(rep["per_window_1000_usd"]["21"])
        self.assertIsNone(rep["per_window_1000_usd"]["22"])
        self.assertEqual(rep["forward_arm_clips"]["20"][eth_lbl]["clip_evidence"]["2000"]["unsettled_exits"], 1)
        eth_sum = rep["per_arm_walkforward"][eth_lbl]["summary_1000_usd"]
        sol_sum = rep["per_arm_walkforward"][sol_lbl]["summary_1000_usd"]
        self.assertEqual(eth_sum["windows"], 3)
        self.assertNotIn("incomplete_windows", eth_sum)
        self.assertEqual(sol_sum["windows"], 2)
        self.assertEqual(sol_sum["incomplete_windows"], 1)
        for clip_key in ("500", "1000", "2000"):
            self.assertIsNone(rep["w25_untouched"]["by_clip_usd"][clip_key])
            self.assertIsNone(rep["core_eth_sol_basket_usd"]["w25_untouched_by_clip_usd"][clip_key])

    def test_hybrid_static_snapshot_capacity_not_double_counted(self):
        # Static L1 snapshot depth must not satisfy two fallback exits without a fresh quote.
        n = 70
        ref = np.full(n, 100.0)
        bid = np.full(n, 99.99)
        ask = np.full(n, 100.00)
        bsz = np.full(n, 50.0)
        asz = np.full(n, 50.0)
        ref_age = np.zeros(n, int)

        ref[20] = 100.10  # e1=22, exit1=32 (~10.0 base)
        ref[35] = 100.10  # e2=37, exit2=47 (~10.0 base)
        bsz[31:] = 12.0  # single snapshot at k=31 has 12 base -> supports 1st exit only

        # 1) Same static snapshot k=31 held through k=47 -> Exit 2 cannot settle.
        age_single = np.zeros(n, int)
        age_single[31:] = np.arange(n - 31)
        r_single = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, ref_age, age_single, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
        )
        self.assertEqual(r_single["trades"], 1)
        self.assertEqual(r_single["unsettled_exits"], 1)
        self.assertAlmostEqual(r_single["terminal_open_base"], 10.0, places=9)

        # 2) Fresh snapshot arriving at k=46 (before Exit 2 at 47) settles both trades cleanly.
        age_fresh = age_single.copy()
        age_fresh[46:] = np.arange(n - 46)
        r_fresh = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, ref_age, age_fresh, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
        )
        self.assertEqual(r_fresh["trades"], 2)
        self.assertEqual(r_fresh["unsettled_exits"], 0)
        self.assertEqual(r_fresh["deferred_exits"], 0)

        # 3) Late fresh snapshot arriving at k=52 (> 47) defers Exit 2 until k=52.
        age_late = age_single.copy()
        age_late[52:] = np.arange(n - 52)
        r_late = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, ref_age, age_late, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
        )
        self.assertEqual(r_late["trades"], 2)
        self.assertEqual(r_late["deferred_exits"], 1)
        self.assertEqual(r_late["unsettled_exits"], 0)

        # 4) Same-side exit + subsequent entry sharing snapshot k=31 cap or skip entry depth.
        ref_cross = np.full(n, 100.0)
        ref_cross[20] = 99.89  # Short enters at 22 (99.99 -> ~10.001 base), exits ask at 32
        ref_cross[35] = 100.10  # Long tries to enter at ask on same static snap k=31
        bsz_full = np.full(n, 50.0)
        asz_12 = np.full(n, 50.0)
        asz_12[31:] = 12.0  # after ~10.001 short exit, ~1.999 ask remains -> 0.5*L1 < $100
        age_upd = age_single.copy()
        age_upd[46:] = np.arange(n - 46)
        r_cross = hl.simulate_hybrid(
            ref_cross, bid, ask, bsz_full, asz_12, ref_age, age_upd, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
        )
        self.assertEqual(r_cross["trades"], 2)
        # Median of initial 4999.5 L1 and residual (12.0 - 10.001) * 100.00 ~= 199.9 L1.
        self.assertAlmostEqual(r_cross["median_l1_usd"], 2599.7, places=1)

        # When ask snapshot k=31 exactly equals exit qty and drains to 0.0, entry skips cleanly.
        asz_10 = np.full(n, 50.0)
        asz_10[31:] = 1000.0 / 99.99
        r_skip = hl.simulate_hybrid(
            ref_cross, bid, ask, bsz_full, asz_10, ref_age, age_upd, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
        )
        self.assertEqual(r_skip["trades"], 1)
        self.assertEqual(r_skip["unsettled_exits"], 0)

    def test_hybrid_native_book_capacity_id_blocks_late_rebroadcast(self):
        # 1) build_grid preserves pre-t0 capacity_id seeding and fills NULL masks as 0.
        cols = {
            "b": np.array([9, 12, 13], dtype=np.int64),
            "bid": np.array([99.9, 100.0, 100.1]),
            "ask": np.array([100.1, 100.2, 100.3]),
            "bsz": np.array([12.0, 12.0, 12.0]),
            "asz": np.array([12.0, 12.0, 12.0]),
            "capacity_id": np.ma.masked_array([7, 8, 99], mask=[False, False, True], dtype=np.int64),
        }
        grid = lg.build_grid(cols, {"raw_events": 3, "max_gap_ms": 200}, t0_ms=1000, t1_ms=1500, step_ms=100)
        self.assertIsNotNone(grid)
        assert grid is not None
        self.assertEqual(list(grid.book_capacity_id), [7, 7, 8, 0, 0])

        # 2) Same native_id rebroadcast at fresh receipt k=46 cannot replenish Exit 2 depth.
        n = 70
        ref = np.full(n, 100.0)
        bid = np.full(n, 99.99)
        ask = np.full(n, 100.00)
        bsz = np.full(n, 50.0)
        asz = np.full(n, 50.0)
        ref_age = np.zeros(n, int)
        ref[20] = 100.10
        ref[35] = 100.10
        bsz[31:] = 12.0
        age_fresh = np.zeros(n, int)
        age_fresh[31:] = np.arange(n - 31)
        age_fresh[46:] = np.arange(n - 46)

        cap_same = np.arange(100, 100 + n, dtype=np.int64)
        cap_same[31:] = 5  # rebroadcast of same Lighter snapshot id=5 at k=46
        r_rebroadcast = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, ref_age, age_fresh, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
            book_capacity_id=cap_same,
        )
        self.assertEqual(r_rebroadcast["trades"], 1)
        self.assertEqual(r_rebroadcast["unsettled_exits"], 1)

        cap_new = cap_same.copy()
        cap_new[46:] = 6  # genuinely new native Lighter snapshot id=6 restores capacity
        r_fresh_id = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, ref_age, age_fresh, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
            book_capacity_id=cap_new,
        )
        self.assertEqual(r_fresh_id["trades"], 2)
        self.assertEqual(r_fresh_id["unsettled_exits"], 0)

        cap_missing = cap_same.copy()
        cap_missing[46:] = 0  # native_id=0 falls back to receipt-bucket key ("grid_receipt", 46)
        r_fallback_id = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, ref_age, age_fresh, None,
            t0_ms=0, theta_bps=2.0, hold_steps=10, alpha=0.0, delay_steps=2,
            taker_fee_bps=0.0, exit_mode="taker_only",
            warmup_steps=10, decision_steps=n, max_age_steps=50, clip_usd=1000.0,
            book_capacity_id=cap_missing,
        )
        self.assertEqual(r_fallback_id["trades"], 2)
        self.assertEqual(r_fallback_id["unsettled_exits"], 0)

        # 3) run_arm_on_data forwards tgt.book_capacity_id from Grid to simulate_hybrid.
        class _FwdGrid:
            def __init__(self, cid):
                self._m = np.full(10, 100.0)
                self.bid = self._m - 0.01
                self.ask = self._m + 0.01
                self.bid_sz = np.full(10, 20.0)
                self.ask_sz = np.full(10, 20.0)
                self.age_steps = np.zeros(10, int)
                self.t0_ms = 0
                self.book_capacity_id = cid

            def mid(self):
                return self._m

        sentinel_cid = np.arange(10, dtype=np.int64)
        arm = {"pair": ("binance", "ETHUSDT", "lighter", "0", "crypto", "l"),
               "theta_bps": 2.0, "hold_steps": 5, "tau_s": 1.0}
        mock_data = {"ref": _FwdGrid(None), "tgt": _FwdGrid(sentinel_cid), "prints": None}
        with patch.object(hl, "simulate_hybrid", return_value={
            "clip_pnl_usd": {"500": 0.0, "1000": 0.0, "2000": 0.0},
        }) as sim_mock:
            hl.run_arm_on_data(arm, mock_data, "taker_only")
        self.assertEqual(sim_mock.call_count, 3)
        for call in sim_mock.call_args_list:
            self.assertIs(call.kwargs["book_capacity_id"], sentinel_cid)

    def test_load_bucket_rows_with_capacity_id_sql_reconciles_duplicates_and_conflicts(self):
        class _Cursor:
            def __init__(self, *, rows=None, one=None, num=None):
                self._rows = rows or []
                self._one = one
                self._num = num or {}

            def fetchall(self):
                return self._rows

            def fetchone(self):
                return self._one

            def fetchnumpy(self):
                return self._num

        class _FakeCon:
            def __init__(self, col_names, *, total_rows=2, excess_rows=0):
                self.col_names = col_names
                self.total_rows = total_rows
                self.excess_rows = excess_rows
                self.calls = []

            def execute(self, sql, params=None):
                self.calls.append((sql, params))
                if sql.lstrip().startswith("DESCRIBE "):
                    return _Cursor(rows=[(name, "BIGINT") for name in self.col_names])
                if "quantile_cont(" in sql:
                    stats = (self.total_rows, 0, 0.0, 0.0, "ws")
                    return _Cursor(one=(*stats, self.excess_rows) if "has_prev" in sql else stats)
                return _Cursor(num={"b": np.array([1]), "capacity_id": np.array([1])})

        modern_con = _FakeCon(["market", "raw_source", "raw_source_time", "venue_seq", "bid_px", "ask_px"])
        lg.load_bucket_rows(modern_con, ["m.parquet", "l.parquet"], "2", 100, with_capacity_id=True)
        self.assertEqual(len(modern_con.calls), 3)
        self.assertIn("union_by_name=true", modern_con.calls[0][0])
        self.assertIn("ORDER BY available_at_ms, sequence", modern_con.calls[1][0])
        self.assertIn("LAG(sequence) OVER arrivals", modern_con.calls[1][0])
        cols_sql, cols_params = modern_con.calls[2]
        self.assertEqual(cols_params, ["2"])
        for snippet in (
            "ANTI JOIN repeated_keys",
            "SEMI JOIN repeated_keys",
            "IS NOT DISTINCT FROM d.sequence",
            "GROUP BY r.available_at_ms, r.sequence",
            "max(native_capacity_id) AS capacity_id",
            "count(bid_sz) NOT IN (0, count(*))",
            "count(ask_sz) NOT IN (0, count(*))",
            "min(native_capacity_id) IS DISTINCT FROM max(native_capacity_id)",
            "min(bid_px) IS DISTINCT FROM max(bid_px)",
            "min(ask_px) IS DISTINCT FROM max(ask_px)",
            "conflicting BBO on identical collector receipt",
        ):
            self.assertIn(snippet, cols_sql)

        # Adaptive boundary around DIRECT_BBO_MIN_EXCESS_PCT (35%): 34% keeps split, 35% uses direct.
        cols_names = ["market", "raw_source", "raw_source_time", "venue_seq", "bid_px", "ask_px"]
        below_con = _FakeCon(cols_names, total_rows=100, excess_rows=34)
        lg.load_bucket_rows(below_con, ["m.parquet"], "2", 100, with_capacity_id=True)
        self.assertIn("ANTI JOIN repeated_keys", below_con.calls[2][0])

        at_con = _FakeCon(cols_names, total_rows=100, excess_rows=35)
        lg.load_bucket_rows(at_con, ["m.parquet"], "2", 100, with_capacity_id=True)
        direct_sql = at_con.calls[2][0]
        self.assertNotIn("ANTI JOIN repeated_keys", direct_sql)
        self.assertIn("FROM ranked r", direct_sql)
        self.assertIn("GROUP BY r.available_at_ms, r.sequence", direct_sql)
        self.assertIn("conflicting BBO on identical collector receipt", direct_sql)

        legacy_con = _FakeCon(["market", "bid_px_f64", "ask_px_f64"])
        lg.load_bucket_rows(legacy_con, ["l.parquet"], "2", 100, with_capacity_id=True)
        self.assertNotIn("GROUP BY available_at_ms, sequence", legacy_con.calls[2][0])
        self.assertNotIn(", capacity_id", legacy_con.calls[2][0])

        plain_con = _FakeCon([])
        lg.load_bucket_rows(plain_con, ["l.parquet"], "2", 100)
        self.assertEqual(len(plain_con.calls), 2)
        self.assertFalse(any("DESCRIBE " in sql for sql, _ in plain_con.calls))
        self.assertNotIn("union_by_name=true", plain_con.calls[0][0])

    def test_preserve_book_retirements_masks_retired_quotes_and_wires_load_pair(self):
        class _Cursor:
            def __init__(self, *, rows=None, one=None, num=None):
                self._rows = rows or []
                self._one = one
                self._num = num or {}

            def fetchall(self):
                return self._rows

            def fetchone(self):
                return self._one

            def fetchnumpy(self):
                return self._num

        class _FakeCon:
            def __init__(self):
                self.calls = []

            def execute(self, sql, params=None):
                self.calls.append((sql, params))
                if sql.lstrip().startswith("DESCRIBE "):
                    return _Cursor(rows=[(name, "BIGINT") for name in ("market", "raw_source", "raw_source_time", "venue_seq")])
                if "quantile_cont(" in sql:
                    return _Cursor(one=(2, 0, 0.0, 0.0, "ws", 0))
                return _Cursor(num={"b": np.array([1]), "book_is_tradable": np.array([True])})

        for with_cap in (False, True):
            con = _FakeCon()
            lg.load_bucket_rows(con, ["l.parquet"], "2", 100, with_capacity_id=with_cap, preserve_book_retirements=True)
            cols_sql, cols_params = con.calls[-1]
            self.assertEqual(cols_params, ["2", "2"])
            self.assertIn("UNION ALL BY NAME", cols_sql)
            self.assertIn("tradable IS FALSE", cols_sql)
            self.assertIn(", book_is_tradable", cols_sql)
            self.assertIn("ORDER BY available_at_ms DESC, sequence DESC, book_is_tradable ASC", cols_sql)

        # pre-t0 valid quote + bucket-0 retirement must leave bucket 0 unquoted & age=max & capacity_id=0.
        cols_b0_retired = {
            "b": np.array([9, 10, 12], dtype=np.int64),
            "bid": np.array([99.0, 99.0, 100.0]),
            "ask": np.array([100.0, 100.0, 101.0]),
            "bsz": np.array([10.0, 10.0, 12.0]),
            "asz": np.array([10.0, 10.0, 12.0]),
            "capacity_id": np.array([7, 8, 9], dtype=np.int64),
            "book_is_tradable": np.array([True, False, True]),
        }
        g0 = lg.build_grid(cols_b0_retired, {"raw_events": 3, "max_gap_ms": 0}, t0_ms=1000, t1_ms=1400, step_ms=100)
        assert g0 is not None
        self.assertTrue(np.isnan(g0.bid[0]) and np.isnan(g0.bid[1]))
        self.assertEqual(float(g0.bid[2]), 100.0)
        self.assertEqual(int(g0.age_steps[0]), np.iinfo(np.int64).max)
        self.assertEqual(int(g0.age_steps[1]), np.iinfo(np.int64).max)
        self.assertEqual(int(g0.age_steps[2]), 0)
        self.assertEqual(list(g0.book_capacity_id), [0, 0, 9, 9])

        # pre-t0 retirement + empty bucket-0 must stay NaN; mid-window retirement must mask held quote/capacity_id until restored.
        cols_pre_retired = {
            "b": np.array([9, 11, 12, 14], dtype=np.int64),
            "bid": np.array([98.0, 99.5, 99.5, 100.5]),
            "ask": np.array([99.0, 100.5, 100.5, 101.5]),
            "bsz": np.array([10.0, 11.0, 11.0, 13.0]),
            "asz": np.array([10.0, 11.0, 11.0, 13.0]),
            "capacity_id": np.array([5, 6, 7, 8], dtype=np.int64),
            "book_is_tradable": np.array([False, True, False, True]),
        }
        g1 = lg.build_grid(cols_pre_retired, {"raw_events": 4, "max_gap_ms": 0}, t0_ms=1000, t1_ms=1500, step_ms=100)
        assert g1 is not None
        self.assertTrue(np.isnan(g1.bid[0]) and np.isnan(g1.bid[2]) and np.isnan(g1.bid[3]))
        self.assertEqual(float(g1.bid[1]), 99.5)
        self.assertEqual(float(g1.bid[4]), 100.5)
        self.assertEqual(int(g1.age_steps[0]), np.iinfo(np.int64).max)
        self.assertEqual(int(g1.age_steps[1]), 0)
        self.assertEqual(int(g1.age_steps[2]), np.iinfo(np.int64).max)
        self.assertEqual(int(g1.age_steps[3]), np.iinfo(np.int64).max)
        self.assertEqual(int(g1.age_steps[4]), 0)
        self.assertEqual(list(g1.book_capacity_id), [0, 6, 0, 0, 8])

        # ll.load_pair wires preserve_book_retirements=True to both ref and tgt iff with_capacity_id=True.
        pair = ("binance", "ETHUSDT", "lighter", "0", "crypto", "l")
        seen_calls = []

        def fake_load_bucket_rows(_con, _files, market, _step, **kwargs):
            seen_calls.append((market, dict(kwargs)))
            return (
                {
                    "b": np.array([0], dtype=np.int64),
                    "bid": np.array([100.0]),
                    "ask": np.array([100.1]),
                    "bsz": np.array([10.0]),
                    "asz": np.array([10.0]),
                    "book_is_tradable": np.array([True]),
                },
                {"raw_events": 1, "max_gap_ms": 0},
            )

        with patch.object(lg, "campaign_files", return_value=["f.parquet"]), \
             patch.object(lg, "campaign_span", return_value=(0, 200)), \
             patch.object(lg, "load_bucket_rows", side_effect=fake_load_bucket_rows), \
             patch.object(lg, "load_trades", return_value=None):
            ll.load_pair(None, Path(), "w19", pair, with_capacity_id=False)
            ll.load_pair(None, Path(), "w19", pair, with_capacity_id=True)
        self.assertEqual(
            seen_calls,
            [
                ("ETHUSDT", {}),
                ("0", {"with_capacity_id": False}),
                ("ETHUSDT", {"preserve_book_retirements": True}),
                ("0", {"with_capacity_id": True, "preserve_book_retirements": True}),
            ],
        )

    def test_walkforward_discover_crypto_windows_hard_excludes_sealed_w41_w43(self) -> None:
        import walkforward_lead_lag as wf

        self.assertEqual(wf.SEALED_HOLDOUT_WINDOWS, frozenset({41, 42, 43}))
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for w in (19, 35, 41, 42, 43, 410):
                d = (
                    root
                    / "parquet/bbo_quotes/collector_region=tokyo/venue=lighter_robinhood"
                    / f"utc_date=2026-12-01/campaign_id=tokyo-crypto-20261201T000000Z-w{w}"
                )
                d.mkdir(parents=True, exist_ok=True)
            found = wf.discover_crypto_windows(root)
            self.assertEqual(sorted(found.keys()), [19, 35, 410])
            for sealed in (41, 42, 43):
                self.assertNotIn(sealed, found)

    @unittest.skipIf(np is None, "numpy not installed")
    def test_hybrid_bounded_diagnostic_prints_never_mutate_primary_passive_used(self) -> None:
        # Trade 1 enters long at step 20 (e=21, t_entry_wall=2200ms), fails to fill passively,
        # and exits taker at step 24 (t_exit_wall=2500ms); its diagnostic pv_taker window covers [2500, 3500)
        # with aggressor_sgn=-1. Trade 2 enters short at step 25 (e=26, t_entry_wall=2700ms) and needs the
        # single sell print at t=2900ms (sgn=-1, px=99.90 < bid=99.95) for its primary passive exit.
        # Previously, Trade 1's diagnostic pv_taker stole that print via shared `used` bitmap!
        n = 60
        ref = np.full(n, 100.0)
        bid = np.full(n, 99.95)
        ask = np.full(n, 100.05)
        bsz = np.full(n, 10.0)
        asz = np.full(n, 10.0)
        age = np.zeros(n, dtype=int)
        ref[20] = 100.10  # +10 bp -> Trade 1 long at i=20, e=21, taker exit at x=24 (wall=2500ms)
        ref[25] = 99.90   # -10 bp -> Trade 2 short at i=25, e=26 (wall=2700ms)
        prints = {
            "ts": np.array([2_250, 2_900], dtype=np.int64),
            "sgn": np.array([1, -1], dtype=np.int8),
            "px": np.array([100.05, 99.90]),
            "sz": np.array([5.0, 5.0]),
        }
        res = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, age, age, prints, t0_ms=0, theta_bps=5.0, hold_steps=3,
            alpha=0.5, delay_steps=1, taker_fee_bps=0.0, exit_mode="passive_static_touch",
            warmup_steps=10, decision_steps=n, maker_delay_ms=100, clip_usd=100.0,
        )
        with patch.object(lg, "match_exclusive_hedge_prints", return_value=None):
            res_no_diag = hl.simulate_hybrid(
                ref, bid, ask, bsz, asz, age, age, prints, t0_ms=0, theta_bps=5.0, hold_steps=3,
                alpha=0.5, delay_steps=1, taker_fee_bps=0.0, exit_mode="passive_static_touch",
                warmup_steps=10, decision_steps=n, maker_delay_ms=100, clip_usd=100.0,
            )
        self.assertEqual(res["trades"], 2)
        self.assertEqual(res["passive_fills"], 1)
        for key in ("trades", "passive_fills", "partial_passive_fills", "net_bps_mean", "net_bps_total"):
            self.assertEqual(res[key], res_no_diag[key], f"diagnostic print check mutated {key}")

        # Diagnostic pv_nets must NOT double-count Print 2 when Trade 1's pv_taker already consumed it
        # in pv_used while Trade 2's entry window still finds an earlier pre-conflict Print 1.
        prints_overlap = {
            "ts": np.array([2_250, 2_750, 2_850], dtype=np.int64),
            "sgn": np.array([1, -1, -1], dtype=np.int8),
            "px": np.array([100.05, 99.95, 99.90]),
            "sz": np.array([5.0, 5.0, 5.0]),
            "identity_conflict": np.array([False, True, False], dtype=bool),
            "identity_conflict_at_ms": np.array([10**18, 3_000, 10**18], dtype=np.int64),
            "unproven_identity": np.array([False, False, False], dtype=bool),
            "strict_excluded": np.array([False, True, False], dtype=bool),
            "sequence": np.array([1, 2, 3], dtype=np.int64),
            "trade_index": np.array([0, 0, 0], dtype=np.int64),
        }
        res_ov = hl.simulate_hybrid(
            ref, bid, ask, bsz, asz, age, age, prints_overlap, t0_ms=0, theta_bps=5.0, hold_steps=3,
            alpha=0.5, delay_steps=1, taker_fee_bps=0.0, exit_mode="passive_static_touch",
            warmup_steps=10, decision_steps=n, maker_delay_ms=100, clip_usd=100.0,
        )
        self.assertEqual(res_ov["trades"], 2)
        self.assertEqual(res_ov["passive_fills"], 1)
        self.assertEqual(res_ov["print_verified_trades"], 1)


if __name__ == "__main__":
    unittest.main()
