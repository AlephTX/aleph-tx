#!/usr/bin/env python3
"""Unit tests for `research_track01_profitable_alphas.py` (pure-stdlib, `python3 -S`)."""

from __future__ import annotations

import json
import math
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

import research_track01_profitable_alphas as mod  # noqa: E402


class TestResearchTrack01ProfitableAlphas(unittest.TestCase):
    def test_self_test_passes(self) -> None:
        res = mod.run_self_test()
        self.assertEqual(res["self_test"], "ok")
        self.assertGreaterEqual(res["mom_trades"], 1)
        self.assertGreater(res["mom_realized_gross_usd"], 0.0)
        self.assertGreaterEqual(res["rev_trades"], 1)
        self.assertGreater(res["rev_realized_gross_usd"], 0.0)

    def test_pure_stdlib_top_level_under_python_s_isolation(self) -> None:
        probe = "\n".join(
            [
                f"import json, sys; sys.path.insert(0, {str(_SCRIPT_DIR)!r})",
                "for pkg in ('duckdb', 'numpy', 'pandas', 'pyarrow', 'scipy'):",
                "    sys.modules[pkg] = None",
                "import research_track01_profitable_alphas as iso",
                "res = iso.run_self_test()",
                "print(json.dumps(res))",
            ]
        )
        proc = subprocess.run(
            [sys.executable, "-S", "-c", probe],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=f"stderr={proc.stderr}\nstdout={proc.stdout}")
        payload = json.loads(proc.stdout.strip().splitlines()[-1])
        self.assertEqual(payload["self_test"], "ok")

    def test_market_id_maps_and_w28_w08_exclusion(self) -> None:
        self.assertEqual(len(mod.LIGHTER_ROBINHOOD_MARKETS), 18)
        self.assertEqual(len(mod.LIGHTER_MARKETS), 19)
        self.assertEqual(mod.LIGHTER_ROBINHOOD_MARKETS["NVDA"], "15")
        self.assertEqual(mod.LIGHTER_MARKETS["NVDA"], "110")

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            base = (
                root
                / "parquet"
                / "bbo_quotes"
                / "collector_region=tokyo"
                / "venue=lighter"
                / "utc_date=2026-11-26"
            )
            for cid in (
                "tokyo-rwa-20261115T000000Z-w01",
                "tokyo-rwa-20261118T000000Z-w08",
                "tokyo-rwa-20261124T000000Z-w21",
                "tokyo-rwa-20261126T000000Z-w26",
                "tokyo-rwa-20261126T160000Z-w27",
                "tokyo-rwa-20261127T020000Z-w28",
            ):
                (base / f"campaign_id={cid}").mkdir(parents=True, exist_ok=True)
            wins = mod.discover_windows_w01_w27(root)
            self.assertEqual(sorted(wins.keys()), ["w01", "w21", "w26", "w27"])
            self.assertEqual(wins["w01"]["split"], "selection_dev")
            self.assertEqual(wins["w21"]["split"], "holdout")
            self.assertEqual(wins["w26"]["split"], "w26_w27_oos")
            self.assertEqual(wins["w27"]["split"], "w26_w27_oos")

    def test_momentum_filter_clock_regression_and_stale_fail_closed(self) -> None:
        flt = mod.OracleMomStatePy(warmup_ms=2_000, min_samples=2)
        q = (10_000, 99.9, 10.0, 100.1, 10.0)
        c = (10_000, 100.2, 100.0, 0.0)
        st0, _, _, _ = flt.step(10_000, q, c)
        self.assertEqual(st0, 0)
        # Backward clock fails closed
        st_b, _, _, _ = flt.step(9_000, q, c)
        self.assertEqual(st_b, 0)
        # Stale context fails closed
        st_s, _, _, _ = flt.step(100_000, (100_000, 99.9, 10.0, 100.1, 10.0), c)
        self.assertEqual(st_s, 0)

    def test_print_verification_and_residual_mtm_vs_realized(self) -> None:
        ok0, n0, _ = mod._check_print_fill(None, 1_000, 5_000, 1, 100.0, 500.0, 2_000.0)
        self.assertFalse(ok0)
        self.assertEqual(n0, 0.0)
        tr_ok = ([2_000], [-1], [100.0], [4.0])
        ok1, n1, _ = mod._check_print_fill(tr_ok, 1_000, 5_000, 1, 100.0, 500.0, 2_000.0)
        self.assertTrue(ok1)
        self.assertTrue(math.isclose(n1, 200.0, abs_tol=1e-9))

        # Residual MTM separation when exit L1 depth collapses
        t0 = 1_000_000
        bbo = []
        ctx = []
        for i in range(400):
            t = t0 + i * 1_000
            px = 100.20 if i >= 100 else 100.0
            bsz = 0.05 if i >= 350 else 20.0
            bbo.append((t, px - 0.01, bsz, px + 0.01, 20.0))
            ctx.append((t, px, 100.0, 0.0))
        sig = mod.precompute_directional_series(bbo, [b[0] for b in bbo], ctx, [c[0] for c in ctx])
        assert sig is not None
        res = mod.simulate_oracle_momentum(
            sig, min_dislocation_bps=15.0, max_hold_ms=260_000, exec_mode="taker", clip_usd=500.0
        )
        self.assertGreaterEqual(res["trades"], 1)
        self.assertFalse(res["terminal_flat_all"])
        self.assertGreater(res["terminal_residual_notional_usd"], 400.0)
        self.assertNotEqual(res["realized_only_gross_usd"], res["mtm_incl_residual_gross_usd"])

        agg = mod.aggregate_rows([{**res, "win": "w01", "symbol": "NVDA"}], venue="lighter")
        self.assertLess(agg["net_0_0_plus_1bp_usd"], agg["mtm_incl_residual_net_0_0_usd"])
        self.assertLess(agg["net_0_0_plus_2bp_usd"], agg["net_0_0_plus_1bp_usd"])

    def test_p0_exit_depth_conservation_single_book_and_maker_taker_same_touch(self) -> None:
        # (a) Single $200 L1 bid @ 50% cap -> $100 taker fill + $400 residual across 5s steps
        steps = [1_000, 2_000, 3_000, 4_000, 5_000]
        bbo_single = [(1_000, 100.0, 2.0, 100.04, 2.0)]
        sig_single = mod.PrecomputedDirectionalSeries(
            t0_ms=0,
            t1_ms=6_500,
            ts_ms=steps,
            mom_ready=[],
            mom_sig_bps=[],
            rev_ready=[],
            rev_r15_bps=[],
            rev_r60_bps=[],
            spread_bps=[],
            fnd_bps=[],
            bid_px=[],
            ask_px=[],
            bbo=bbo_single,
            bbo_ts=[1_000],
            tr=None,
            ctx=[],
            ctx_ts=[],
        )
        res_p0 = mod._execute_exit(sig_single, 0, 1, 100.0, 500.0, 500, "max_hold", (), "taker")
        self.assertTrue(math.isclose(res_p0[5], 100.0, abs_tol=1e-9))  # taker_vol
        self.assertEqual(res_p0[6], 1_330)  # last_fill_out
        self.assertTrue(res_p0[7])  # clipped_here
        self.assertTrue(math.isclose(res_p0[8], 400.0, abs_tol=1e-9))  # rem_residual

        # Confirm legacy flag reproduces pre-P0 over-fill counterexample
        res_legacy = mod._execute_exit(
            sig_single, 0, 1, 100.0, 500.0, 500, "max_hold", (), "taker", conserve_exit_depth=False
        )
        self.assertTrue(math.isclose(res_legacy[5], 500.0, abs_tol=1e-9))
        self.assertTrue(math.isclose(res_legacy[8], 0.0, abs_tol=1e-9))

        # (a2) Maker partial exit ($60 @ 100.04 on ask side) + taker fallback on bid side
        # (bid_sz = 2.0 -> 0.5*L1 = 1.0 base) use separate per-side budgets at the same snapshot,
        # while repeated taker fallback steps still consume the single 1.0-base bid budget once.
        steps_mk = list(range(1_000, 16_000, 1_000))
        ask_px = 100.04
        ask_sz = 200.0 / ask_px
        tr_partial = ([1_500], [1], [ask_px], [120.0 / ask_px])  # $120 print -> 50% = $60 maker fill
        sig_mk = mod.PrecomputedDirectionalSeries(
            t0_ms=0,
            t1_ms=16_500,
            ts_ms=steps_mk,
            mom_ready=[],
            mom_sig_bps=[],
            rev_ready=[],
            rev_r15_bps=[],
            rev_r60_bps=[],
            spread_bps=[],
            fnd_bps=[],
            bid_px=[],
            ask_px=[],
            bbo=[(1_000, 100.0, 2.0, ask_px, ask_sz)],
            bbo_ts=[1_000],
            tr=tr_partial,
            ctx=[],
            ctx_ts=[],
        )
        res_mk = mod._execute_exit(
            sig_mk, 0, 1, 100.0, 500.0, 500, "mean_reversion", ("mean_reversion",), "maker_postonly"
        )
        expected_mk_base = 60.0 / ask_px
        expected_tk_base = 1.0  # 0.5 * bid_sz (opposite side from maker ask queue)
        self.assertTrue(math.isclose(res_mk[4], 60.0, abs_tol=1e-9))  # maker_vol at ask_px
        self.assertTrue(math.isclose(res_mk[5], expected_tk_base * 100.0, abs_tol=1e-9))  # taker_vol
        self.assertTrue(
            math.isclose(res_mk[8], (5.0 - expected_mk_base - expected_tk_base) * 100.0, abs_tol=1e-9)
        )

    def test_p0_exit_side_scoped_depth_independence_and_same_side_cap(self) -> None:
        # Both long and short mixed exits keep bid & ask L1 budgets independent on the same
        # quote snapshot, while repeated IOC unwinds on one snapshot still cap at 0.5*L1 once.
        for label, direction, printed_price in (
            ("long", 1, 110.0),
            ("short", -1, 90.0),
        ):
            bid_sz = 10.0 if direction == 1 else 2.0
            ask_sz = 2.0 if direction == 1 else 10.0
            maker_px, taker_px = (101.0, 99.0) if direction == 1 else (99.0, 101.0)
            for case, print_sz, refresh, exp_mk, exp_tk, exp_res in (
                ("same_snapshot", 2.0, False, 1.0, 5.0, 0.0),
                ("single_through_print", 1.0, False, 0.5, 5.0, 0.5),
                ("no_maker_repeated_ioc", 0.0, False, 0.0, 5.0, 1.0),
                ("fresh_snapshot", 2.0, True, 1.0, 5.0, 0.0),
            ):
                bbo = [(1_000, 99.0, bid_sz, 101.0, ask_sz)]
                if refresh:
                    bbo.append((11_400, 99.0, bid_sz, 101.0, ask_sz))
                tr = ([1_500], [direction], [printed_price], [print_sz]) if print_sz > 0.0 else None
                sig = mod.PrecomputedDirectionalSeries(
                    t0_ms=0,
                    t1_ms=17_000,
                    ts_ms=[1_000, 11_200, 11_700, 12_200],
                    mom_ready=[],
                    mom_sig_bps=[],
                    rev_ready=[],
                    rev_r15_bps=[],
                    rev_r60_bps=[],
                    spread_bps=[],
                    fnd_bps=[],
                    bid_px=[],
                    ask_px=[],
                    bbo=bbo,
                    bbo_ts=[q[0] for q in bbo],
                    tr=tr,
                    ctx=[],
                    ctx_ts=[],
                )
                out = mod._execute_exit(
                    sig, 0, direction, 100.0, 600.0, 500, "mean_reversion", ("mean_reversion",), "maker_postonly"
                )
                msg = f"{label}:{case}"
                self.assertTrue(math.isclose(out[4] / maker_px, exp_mk, abs_tol=1e-9), msg=msg)
                self.assertTrue(math.isclose(out[5] / taker_px, exp_tk, abs_tol=1e-9), msg=msg)
                self.assertTrue(math.isclose(out[8] / 100.0, exp_res, abs_tol=1e-9), msg=msg)

    def test_p0_exit_base_quantity_budget_across_unequal_exit_prices(self) -> None:
        # Holding 5 base units entered at $100 ($500 notional) vs a 2.0 base unit L1 book (cap = 1.0 base/side).
        # At exit prices ($50, $100, $200), taker alone fills 1.0 base on the bid; maker (0.5 base on ask)
        # + taker fallback (1.0 base on opposite bid) fill 1.5 base with exact cash conservation.
        for exit_px in (50.0, 100.0, 200.0):
            ask_px = exit_px + 0.04
            steps = [1_000, 2_000, 16_000]
            sig_tk = mod.PrecomputedDirectionalSeries(
                t0_ms=0,
                t1_ms=17_000,
                ts_ms=steps,
                mom_ready=[],
                mom_sig_bps=[],
                rev_ready=[],
                rev_r15_bps=[],
                rev_r60_bps=[],
                spread_bps=[],
                fnd_bps=[],
                bid_px=[],
                ask_px=[],
                bbo=[(1_000, exit_px, 2.0, ask_px, 2.0)],
                bbo_ts=[1_000],
                tr=None,
                ctx=[],
                ctx_ts=[],
            )
            res_tk = mod._execute_exit(sig_tk, 0, 1, 100.0, 500.0, 500, "max_hold", (), "taker")
            self.assertTrue(math.isclose(res_tk[5], 1.0 * exit_px, abs_tol=1e-9))
            self.assertTrue(math.isclose(res_tk[8], 400.0, abs_tol=1e-9))
            self.assertTrue(math.isclose(res_tk[0], 1.0 * (exit_px - 100.0), abs_tol=1e-9))
            self.assertTrue(math.isclose(res_tk[2], 4.0 * (exit_px - 100.0), abs_tol=1e-9))

            # Maker fills 0.5 base (1.0 print * 50%) on ask @ ask_px; taker fallback fills 1.0 base on bid @ exit_px
            sig_mk = mod.PrecomputedDirectionalSeries(
                t0_ms=0,
                t1_ms=17_000,
                ts_ms=list(range(1_000, 18_000, 1_000)),
                mom_ready=[],
                mom_sig_bps=[],
                rev_ready=[],
                rev_r15_bps=[],
                rev_r60_bps=[],
                spread_bps=[],
                fnd_bps=[],
                bid_px=[],
                ask_px=[],
                bbo=[(1_000, exit_px, 2.0, ask_px, 2.0)],
                bbo_ts=[1_000],
                tr=([1_500], [1], [ask_px], [1.0]),
                ctx=[],
                ctx_ts=[],
            )
            res_mk = mod._execute_exit(
                sig_mk, 0, 1, 100.0, 500.0, 500, "mean_reversion", ("mean_reversion",), "maker_postonly"
            )
            self.assertTrue(math.isclose(res_mk[4], 0.5 * ask_px, abs_tol=1e-9))
            self.assertTrue(math.isclose(res_mk[5], 1.0 * exit_px, abs_tol=1e-9))
            self.assertTrue(math.isclose(res_mk[8], 350.0, abs_tol=1e-9))
            expected_realized = 0.5 * (ask_px - 100.0) + 1.0 * (exit_px - 100.0)
            self.assertTrue(math.isclose(res_mk[0], expected_realized, abs_tol=1e-9))
            self.assertTrue(math.isclose(res_mk[2], 3.5 * (exit_px - 100.0), abs_tol=1e-9))

        # Short position entered at $100 ($500 = 5.0 base) closing at $50 (ask=50.0, cap=1.0 base)
        sig_short = mod.PrecomputedDirectionalSeries(
            t0_ms=0,
            t1_ms=3_000,
            ts_ms=[1_000, 2_000],
            mom_ready=[],
            mom_sig_bps=[],
            rev_ready=[],
            rev_r15_bps=[],
            rev_r60_bps=[],
            spread_bps=[],
            fnd_bps=[],
            bid_px=[],
            ask_px=[],
            bbo=[(1_000, 49.96, 2.0, 50.0, 2.0)],
            bbo_ts=[1_000],
            tr=None,
            ctx=[],
            ctx_ts=[],
        )
        res_sh = mod._execute_exit(sig_short, 0, -1, 100.0, 500.0, 500, "max_hold", (), "taker")
        self.assertTrue(math.isclose(res_sh[5], 50.0, abs_tol=1e-9))
        self.assertTrue(math.isclose(res_sh[8], 400.0, abs_tol=1e-9))
        self.assertTrue(math.isclose(res_sh[0], 50.0, abs_tol=1e-9))
        self.assertTrue(math.isclose(res_sh[2], 200.0, abs_tol=1e-9))

    def test_print_through_participation_conserves_base_quantity(self) -> None:
        # Trade-through prints (1.0 base @ $110 for resting ask @ $100; 1.0 base @ $90 for resting
        # bid @ $100) must each deliver 0.50 base fill ($50.00 at resting limit) and $450.00 residual.
        for label, direction, print_px in (
            ("long_through", 1, 110.0),
            ("long_at", 1, 100.0),
            ("short_through", -1, 90.0),
            ("short_at", -1, 100.0),
        ):
            ok, filled, fill_ts = mod._check_print_fill(
                ([1_500], [direction], [print_px], [1.0]),
                1_000,
                5_000,
                -direction,
                100.0,
                500.0,
                1_000.0,
            )
            self.assertTrue(ok, msg=label)
            self.assertEqual(fill_ts, 1_500, msg=label)
            self.assertTrue(math.isclose(filled, 50.0, abs_tol=1e-9), msg=label)

            bbo = [(1_000, 99.96 if direction == 1 else 100.0, 10.0, 100.0 if direction == 1 else 100.04, 10.0)]
            sig = mod.PrecomputedDirectionalSeries(
                t0_ms=0,
                t1_ms=17_000,
                ts_ms=[1_000],
                mom_ready=[],
                mom_sig_bps=[],
                rev_ready=[],
                rev_r15_bps=[],
                rev_r60_bps=[],
                spread_bps=[],
                fnd_bps=[],
                bid_px=[],
                ask_px=[],
                bbo=bbo,
                bbo_ts=[1_000],
                tr=([1_500], [direction], [print_px], [1.0]),
                ctx=[],
                ctx_ts=[],
            )
            res = mod._execute_exit(
                sig, 0, direction, 100.0, 500.0, 500, "mean_reversion", ("mean_reversion",), "maker_postonly"
            )
            self.assertTrue(math.isclose(res[4], 50.0, abs_tol=1e-9), msg=label)
            self.assertTrue(math.isclose(res[5], 0.0, abs_tol=1e-9), msg=label)
            self.assertTrue(math.isclose(res[8], 450.0, abs_tol=1e-9), msg=label)

    def test_p0_exit_depth_new_book_update_unblocks_and_cutoff_leaves_residual(self) -> None:
        # (b) Explicit new book snapshot at t=3_000 ($1,000 L1 bid) unblocks remaining $400
        steps = [1_000, 2_000, 3_000, 4_000, 5_000]
        bbo_upd = [
            (1_000, 100.0, 2.0, 100.04, 2.0),   # $200 bid -> $100 cap
            (3_000, 100.0, 10.0, 100.04, 10.0), # $1,000 bid -> $500 cap
        ]
        sig_upd = mod.PrecomputedDirectionalSeries(
            t0_ms=0,
            t1_ms=6_500,
            ts_ms=steps,
            mom_ready=[],
            mom_sig_bps=[],
            rev_ready=[],
            rev_r15_bps=[],
            rev_r60_bps=[],
            spread_bps=[],
            fnd_bps=[],
            bid_px=[],
            ask_px=[],
            bbo=bbo_upd,
            bbo_ts=[1_000, 3_000],
            tr=None,
            ctx=[],
            ctx_ts=[],
        )
        res_upd = mod._execute_exit(sig_upd, 0, 1, 100.0, 500.0, 500, "max_hold", (), "taker")
        self.assertTrue(math.isclose(res_upd[5], 500.0, abs_tol=1e-9))
        self.assertEqual(res_upd[6], 3_330)
        self.assertTrue(math.isclose(res_upd[8], 0.0, abs_tol=1e-9))

        # (c) Exit arrival past declared cutoff t1_ms stays explicit terminal residual MTM
        sig_cut = mod.PrecomputedDirectionalSeries(
            t0_ms=0,
            t1_ms=2_200,
            ts_ms=[1_000, 2_000],
            mom_ready=[],
            mom_sig_bps=[],
            rev_ready=[],
            rev_r15_bps=[],
            rev_r60_bps=[],
            spread_bps=[],
            fnd_bps=[],
            bid_px=[],
            ask_px=[],
            bbo=[(1_000, 99.0, 50.0, 99.1, 50.0)],
            bbo_ts=[1_000],
            tr=None,
            ctx=[(0, 100.0, 100.0, 0.0)],
            ctx_ts=[0],
        )
        # j_exit=1 -> ts_ms[1] + 330 = 2_330 > t1_ms (2_200) -> must NOT fill past cutoff
        res_cut = mod._execute_exit(sig_cut, 1, 1, 100.0, 500.0, 500, "terminal_flatten", (), "taker")
        self.assertTrue(math.isclose(res_cut[5], 0.0, abs_tol=1e-9))  # zero taker fill past cutoff
        self.assertTrue(math.isclose(res_cut[8], 500.0, abs_tol=1e-9))  # full $500 terminal residual
        self.assertTrue(math.isclose(res_cut[2], -5.0, abs_tol=1e-9))  # residual MTM (99/100 - 1)*500

    def test_p0_unposted_maker_exit_falls_back_from_reject_clock_not_chase_end(self) -> None:
        # When a passive exit cannot post at t_xr (missing, stale, or zero depth on target side),
        # IOC fallback must start from t_xr (100_830) instead of stalling 10s until t_xc (110_530),
        # while valid quotes keep the full 10s passive chase clock.
        opening = 100_000
        ts = [opening, 100_500, 101_000, 110_200, 110_500]
        fresh = (100_260, 99.99, 10.0, 100.01, 10.0)
        worse = (110_100, 98.0, 10.0, 102.0, 10.0)
        for direction in (1, -1):
            for mode in ("missing", "stale", "zero_post_side", "valid_no_print", "valid_with_print"):
                quote_ok = mode.startswith("valid") or mode == "zero_post_side"
                q_time = opening - (25 if quote_ok else 61_000)
                book = [fresh, worse] if mode == "missing" else [(q_time, *fresh[1:]), fresh, worse]
                if mode == "zero_post_side":
                    book[0] = (q_time, 99.99, 10.0 if direction == 1 else 0.0, 100.01, 0.0 if direction == 1 else 10.0)
                tr = ([100_400], [direction], [110.0 if direction == 1 else 90.0], [2.0]) if mode == "valid_with_print" else None
                sig = mod.PrecomputedDirectionalSeries(
                    t0_ms=0,
                    t1_ms=125_000,
                    ts_ms=ts,
                    mom_ready=[],
                    mom_sig_bps=[],
                    rev_ready=[],
                    rev_r15_bps=[],
                    rev_r60_bps=[],
                    spread_bps=[],
                    fnd_bps=[],
                    bid_px=[],
                    ask_px=[],
                    bbo=book,
                    bbo_ts=[row[0] for row in book],
                    tr=tr,
                    ctx=[],
                    ctx_ts=[],
                )
                out = mod._execute_exit(
                    sig, 0, direction, 100.0, 100.0, 90_000, "mean_reversion", ("mean_reversion",), "maker_postonly"
                )
                msg = f"dir={direction}:{mode}"
                self.assertTrue(math.isclose(out[8], 0.0, abs_tol=1e-9), msg=msg)
                if mode in ("missing", "stale", "zero_post_side"):
                    self.assertTrue(math.isclose(out[4], 0.0, abs_tol=1e-9), msg=msg)
                    self.assertEqual(out[6], 100_830, msg=msg)
                    self.assertTrue(math.isclose(out[0], -0.01, abs_tol=1e-9), msg=msg)
                elif mode == "valid_no_print":
                    self.assertTrue(math.isclose(out[4], 0.0, abs_tol=1e-9), msg=msg)
                    self.assertEqual(out[6], 110_530, msg=msg)
                    self.assertTrue(math.isclose(out[0], -2.0, abs_tol=1e-9), msg=msg)
                else:
                    self.assertGreater(out[4], 0.0, msg=msg)
                    self.assertTrue(math.isclose(out[5], 0.0, abs_tol=1e-9), msg=msg)
                    self.assertEqual(out[6], 100_400, msg=msg)
                    self.assertTrue(math.isclose(out[0], 0.01, abs_tol=1e-9), msg=msg)

    def test_no_unpenalized_persym_argmax_oos_bypass(self) -> None:
        # Build synthetic multi-window, multi-symbol cohort rows covering dev, holdout, w26_w27_oos.
        wins = [(f"w{i:02d}", "selection_dev") for i in range(1, 9)] + [
            ("w21", "holdout"),
            ("w22", "holdout"),
            ("w26", "w26_w27_oos"),
            ("w27", "w26_w27_oos"),
        ]
        cfg_keys = [(15.0, 1800, 1), (25.0, 1800, 1)]
        rows = []
        for sym in ("AAPL", "NVDA"):
            for idx, (w, sp) in enumerate(wins):
                for md, mh, fa in cfg_keys:
                    base_pnl = 2.0 if (sym == "AAPL" and md == 15.0) or (sym == "NVDA" and md == 25.0) else -1.0
                    pnl = base_pnl + 0.25 * ((idx % 5) - 2)
                    rows.append(
                        {
                            "win": w,
                            "split": sp,
                            "venue": "lighter_robinhood",
                            "exec_mode": "taker",
                            "symbol": sym,
                            "min_dislocation_bps": md,
                            "max_hold_s": mh,
                            "funding_align": fa,
                            "trades": 3,
                            "pv_trades": 0,
                            "pv_unverifiable": 3,
                            "realized_price_pnl_usd": pnl,
                            "realized_funding_usd": 0.0,
                            "realized_only_gross_usd": pnl,
                            "residual_mtm_price_pnl_usd": 0.0,
                            "residual_funding_usd": 0.0,
                            "mtm_incl_residual_gross_usd": pnl,
                            "maker_vol_usd": 0.0,
                            "taker_vol_usd": 3000.0,
                            "total_vol_usd": 3000.0,
                            "total_entry_notl_usd": 1500.0,
                            "avg_hold_ms": 60_000.0,
                            "depth_clipped_entries": 0,
                            "depth_clipped_exits": 0,
                            "residual_trades": 0,
                            "terminal_flat_all": True,
                            "terminal_residual_notional_usd": 0.0,
                        }
                    )

        res = mod._evaluate_family_cohort(
            rows,
            venue="lighter_robinhood",
            exec_mode="taker",
            cohort="rwa_only",
            cfg_keys=cfg_keys,
            cfg_label_fn=lambda k: f"d{k[0]}_h{k[1]}_f{k[2]}",
            row_match_fn=lambda r, k: (
                r["min_dislocation_bps"] == k[0]
                and r["max_hold_s"] == k[1]
                and r["funding_align"] == k[2]
            ),
            dev_wins=[f"w{i:02d}" for i in range(1, 9)],
            all_wins=[w for w, _ in wins],
        )
        self.assertIn("frozen_persym_pos_dev_symbols", res["splits"]["selection_dev"])
        self.assertNotIn("frozen_persym_pos_dev_symbols", res["splits"]["holdout"])
        self.assertNotIn("frozen_persym_pos_dev_symbols", res["splits"]["w26_w27_oos"])
        self.assertIn("persym_argmax_oos_omitted_reason", res["splits"]["holdout"])
        self.assertIn("multiple_testing_persym_w01_w27", res)
        self.assertGreaterEqual(res["multiple_testing_persym_w01_w27"]["num_trials_total"], 4)
        self.assertEqual(res["multiple_testing_persym_w01_w27"]["status"], "ok")

    def test_exit_expired_chase_window_falls_back_without_delay_and_50pct_toxic_cross_through_stress(self) -> None:
        # 1) When t_xr >= sig.t1_ms - 1000 (chase window expired), maker_posted must remain False
        #    so IOC fallback starts at t_xr instead of stalling past expired t_xc.
        steps = [1_000, 1_200, 1_500]
        sig_exp = mod.PrecomputedDirectionalSeries(
            t0_ms=0,
            t1_ms=2_000,  # t_xr = 1_200, t_xc = min(11_200, 1_000) = 1_000 < t_xr
            ts_ms=steps,
            mom_ready=[],
            mom_sig_bps=[],
            rev_ready=[],
            rev_r15_bps=[],
            rev_r60_bps=[],
            spread_bps=[],
            fnd_bps=[],
            bid_px=[],
            ask_px=[],
            bbo=[(1_000, 100.0, 2.0, 100.04, 2.0)],
            bbo_ts=[1_000],
            tr=None,
            ctx=[],
            ctx_ts=[],
        )
        res_exp = mod._execute_exit(
            sig_exp, 0, 1, 100.0, 100.0, 500, "mean_reversion", ("mean_reversion",), "maker_postonly"
        )
        self.assertTrue(math.isclose(res_exp[4], 0.0, abs_tol=1e-9))  # 0 maker_vol
        self.assertTrue(math.isclose(res_exp[5], 100.0, abs_tol=1e-9))  # immediate taker_vol @ 1_200+330=1_530
        self.assertEqual(res_exp[6], 1_530)

        # 2) 50% unfilled cross-through toxic-fill stress test (maker_postonly without public prints):
        #    Verify unprinted_toxic_fill_frac=0.50 fills 50% of capped L1 on BBO cross-through,
        #    and strong RWA discovery signal stays positive net of $50/month pro-rata host cost.
        t0 = 1_000_000
        bbo_s: list[tuple[int, float, float, float, float]] = []
        ctx_s: list[tuple[int, float, float, float]] = []
        for i in range(600):
            t = t0 + i * 1_000
            if i < 120:
                px, ora = 100.0, 100.0
            elif i < 125:
                # 5s window where mark jumps +25 bps while resting bid at 99.99 is NOT crossed
                px, ora = 100.25, 100.00
            elif i < 130:
                # BBO dips strictly below resting 100.24 bid -> 50% unprinted cross-through toxic fill!
                px, ora = 100.18, 100.00
            else:
                # Re-converges upward toward 100.60 so take_profit +40 bps exits cleanly!
                px, ora = 100.60, 100.60
            bbo_s.append((t, px - 0.01, 20.0, px + 0.01, 20.0))
            ctx_s.append((t, px, ora, 0.0))

        sig_s = mod.precompute_directional_series(bbo_s, [b[0] for b in bbo_s], ctx_s, [c[0] for c in ctx_s])
        assert sig_s is not None
        res_0 = mod.simulate_oracle_momentum(
            sig_s,
            min_dislocation_bps=15.0,
            take_profit_bps=25.0,
            exec_mode="maker_postonly",
            clip_usd=500.0,
            unprinted_toxic_fill_frac=0.0,
        )
        self.assertEqual(res_0["trades"], 0)  # zero prints -> 0 trades without cross-through model

        res_50 = mod.simulate_oracle_momentum(
            sig_s,
            min_dislocation_bps=15.0,
            take_profit_bps=25.0,
            exec_mode="maker_postonly",
            clip_usd=500.0,
            unprinted_toxic_fill_frac=0.50,
        )
        self.assertGreaterEqual(res_50["trades"], 1)
        self.assertTrue(math.isclose(res_50["total_entry_notl_usd"], 250.0, abs_tol=1e-6))  # 50% of $500
        host_cost = mod.pro_rata_host_cost_usd(600.0 / 3600.0)  # 10 min pro-rata of $50/mo (~$0.0116)
        net_after_host = res_50["mtm_incl_residual_gross_usd"] - host_cost
        self.assertGreater(net_after_host, 0.0)


if __name__ == "__main__":
    unittest.main()
