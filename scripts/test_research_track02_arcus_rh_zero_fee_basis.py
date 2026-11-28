#!/usr/bin/env python3
"""Stdlib-only unit tests for scripts/research_track02_arcus_rh_zero_fee_basis.py."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import research_track02_arcus_rh_zero_fee_basis as mod  # noqa: E402


class TestResearchTrack02ArcusRhZeroFeeBasis(unittest.TestCase):
    def test_stdlib_only_top_level_imports_in_isolated_subprocess(self) -> None:
        blocker = "\n".join(
            [
                "import sys",
                "for m in ('numpy','duckdb','pyarrow','pandas','scipy'):",
                "    sys.modules[m] = None",
                "import research_track02_arcus_rh_zero_fee_basis as m",
                "import json",
                "print(json.dumps(m.run_self_test()))",
            ]
        )
        env = dict(os.environ)
        env["PYTHONPATH"] = str(SCRIPT_DIR)
        proc = subprocess.run(
            [sys.executable, "-S", "-c", blocker],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=f"stderr={proc.stderr}\nstdout={proc.stdout}")
        self.assertIn('"self_test": "ok"', proc.stdout)

    def test_w28_exclusion_and_fee_schedules_and_symbol_catalog(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for cid, udate in (
                ("tokyo-rwa-20261123T162953Z-w20", "2026-11-23"),
                ("tokyo-rwa-20261124T024453Z-w21", "2026-11-24"),
                ("tokyo-rwa-20261126T161454Z-w27", "2026-11-26"),
                ("tokyo-rwa-20261127T023000Z-w28", "2026-11-27"),
            ):
                p = (
                    root
                    / "parquet"
                    / "bbo_quotes"
                    / "collector_region=tokyo"
                    / "venue=arcus"
                    / f"utc_date={udate}"
                    / f"campaign_id={cid}"
                )
                p.mkdir(parents=True, exist_ok=True)
                (p / "part-0.parquet").write_bytes(b"")
            camps = mod.discover_w01_w27_campaigns(root, "rwa")
            self.assertEqual([c["window"] for c in camps], ["w20", "w21", "w27"])
            self.assertEqual([c["split"] for c in camps], ["selection_dev", "holdout", "w26_w27_oos"])
            self.assertEqual(mod.campaign_parquet_files(root, "bbo_quotes", "arcus", "2026-11-27", "tokyo-rwa-20261127T023000Z-w28"), [])

        fees_prem, _ = mod.resolve_track02_fees(None, lighter_mode="verified_prem")
        fees_std, _ = mod.resolve_track02_fees(None, lighter_mode="standard_zero")
        self.assertAlmostEqual(fees_prem["arcus"]["rwa"]["maker_fee_bps"], 0.0)
        self.assertAlmostEqual(fees_prem["arcus"]["rwa"]["taker_fee_bps"], 2.1375)
        self.assertAlmostEqual(fees_prem["arcus"]["crypto"]["maker_fee_bps"], 1.425)
        self.assertAlmostEqual(fees_prem["arcus"]["crypto"]["taker_fee_bps"], 4.275)
        self.assertAlmostEqual(fees_prem["lighter_robinhood"]["rwa"]["taker_fee_bps"], 0.0)
        self.assertAlmostEqual(fees_prem["lighter"]["rwa"]["taker_fee_bps"], 2.80)
        self.assertAlmostEqual(fees_std["lighter"]["rwa"]["taker_fee_bps"], 0.0)

        cat = mod.build_symbol_catalog()
        rh_rwa = [s.symbol for s in cat if s.pair_group == "arcus_rh" and s.domain == "rwa"]
        self.assertEqual(len(rh_rwa), 14)
        self.assertTrue({"NVDA", "CRCL", "TSLA", "QQQ", "AMZN", "META", "AMD", "MU", "GOOGL", "AAPL"}.issubset(set(rh_rwa)))

    def test_l1_clamp_orphan_unwind_and_residual_mtm_separation(self) -> None:
        n = 140
        t0 = 1_700_000_400_000
        a_bid = [99.99] * n
        a_ask = [100.01] * n
        a_bsz = [20.0] * n
        a_asz = [20.0] * n
        a_age = [0] * n
        h_bid = [99.99] * n
        h_ask = [100.01] * n
        h_bsz = [3.5] * n  # ~$350 L1 (< $1000 -> clamps to $350 and unwinds $650 orphan!)
        h_asz = [20.0] * n
        h_age = [0] * n

        a_bid[75:85] = [99.89] * 10
        a_ask[75:85] = [99.91] * 10
        causal = mod.compute_causal_basis_2h(a_bid, a_ask, a_age, h_bid, h_ask, h_age, step_ms=mod.STEP_MS)
        tf = t0 + 80 * mod.STEP_MS + 200 + 36
        a_tr = {"ts": [tf], "sgn": [-1], "px": [99.80], "sz": [12.0]}
        p_drift = mod.BasisArbParams(name="drift_block", arm="A0_arcus_mk_hedge_tk", e0_bps=4.0, basis_drift_guard_bps=2.0, min_hedge_l1_notional_usd=0.0)
        res_drift = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age,
            causal=causal, arcus_trades=a_tr, hedge_trades=None, t0_ms=t0, tick=0.01, params=p_drift,
            arcus_delay_ms=36, hedge_maker_delay_ms=200, hedge_taker_delay_ms=330, hedge_speedbump_ms=200,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.1375, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=85, fx_drag_bps=2.0,
        )
        self.assertEqual(res_drift["blocked_drift"], 1)
        self.assertEqual(res_drift["fills"], 0)

        p = mod.BasisArbParams(name="clamp_test", arm="A0_arcus_mk_hedge_tk", e0_bps=4.0, basis_drift_guard_bps=0.0, min_hedge_l1_notional_usd=0.0)

        res = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age,
            causal=causal, arcus_trades=a_tr, hedge_trades=None, t0_ms=t0, tick=0.01, params=p,
            arcus_delay_ms=36, hedge_maker_delay_ms=200, hedge_taker_delay_ms=330, hedge_speedbump_ms=200,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.1375, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=85, fx_drag_bps=2.0,
        )
        self.assertEqual(res["fills"], 1)
        self.assertAlmostEqual(res["hedged_notional_usd"], 3.5 * 99.99, places=1)
        self.assertEqual(res["orphan_events"], 1)
        self.assertAlmostEqual(res["orphan_notional_usd"], 1000.0 - 3.5 * 99.99, places=1)
        self.assertGreater(res["orphan_unwind_rate"], 0.60)
        self.assertGreater(res["fx_drag_usd"], 0.0)
        self.assertTrue(res["terminal_flat"])

        # Now make terminal books stale at the end -> terminal_flat=False & residual_notional > 0
        h_age_dark = list(h_age)
        for k in range(110, n):
            h_age_dark[k] = 500
        res_dark = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age_dark,
            causal=causal, arcus_trades=a_tr, hedge_trades=None, t0_ms=t0, tick=0.01, params=p,
            arcus_delay_ms=36, hedge_maker_delay_ms=200, hedge_taker_delay_ms=330, hedge_speedbump_ms=200,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.1375, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=85,
        )
        self.assertFalse(res_dark["terminal_flat"])
        self.assertGreater(res_dark["terminal_residual_notional_usd"], 300.0)
        self.assertAlmostEqual(res_dark["realized_only_pnl_usd"], res_dark["intraday_realized_pnl_usd"], places=4)

    def test_per_leg_funding_skew_and_maker_fallback_hedge(self) -> None:
        n = 160
        t0 = 1_700_000_400_000
        a_bid = [99.99] * n
        a_ask = [100.01] * n
        a_bsz = [20.0] * n
        a_asz = [20.0] * n
        a_age = [0] * n
        h_bid = [99.99] * n
        h_ask = [100.01] * n
        h_bsz = [20.0] * n
        h_asz = [20.0] * n
        h_age = [0] * n

        a_bid[75:85] = [99.89] * 10
        a_ask[75:85] = [99.91] * 10
        causal = mod.compute_causal_basis_2h(a_bid, a_ask, a_age, h_bid, h_ask, h_age, step_ms=mod.STEP_MS)
        tf = t0 + 80 * mod.STEP_MS + 200 + 36
        a_tr = {"ts": [tf], "sgn": [-1], "px": [99.80], "sz": [15.0]}
        # Passive hedge print on LighterRH at tf + 300 (> tf + 200 maker delay)
        h_tr = {"ts": [tf + 300], "sgn": [1], "px": [100.05], "sz": [15.0]}
        # Settlement at tf + 150 (strictly > leg_a_fill_ms=tf, strictly < leg_b_fill_ms=tf+300) AND at tf + 500 (> both)
        h_fund = {tf + 150: 10.0, tf + 500: 10.0}
        # Also include Arcus funding only at tf (== leg_a_fill_ms -> must NOT settle due to strict >) and tf + 500
        a_fund = {tf: 10.0, tf + 500: 5.0}

        p_fb = mod.BasisArbParams(
            name="fb_test",
            arm="A1_arcus_mk_hedge_mk_fb",
            flipped_role=True,
            hedge_mode="maker_fallback",
            e0_bps=4.0,
            basis_drift_guard_bps=0.0,
            max_hedge_passive_wait_ms=1_500,
        )
        res = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age,
            causal=causal, arcus_trades=a_tr, hedge_trades=h_tr, t0_ms=t0, tick=0.01, params=p_fb,
            arcus_delay_ms=36, hedge_maker_delay_ms=200, hedge_taker_delay_ms=330, hedge_speedbump_ms=200,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.1375, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=100, arcus_funding=a_fund, hedge_funding=h_fund, record_trades=True,
        )
        self.assertEqual(res["hedge_passive_fills"], 1)
        self.assertEqual(res["hedge_taker_fallbacks"], 0)
        # Hedge leg only settles tf + 500 (+1.00 USD), NOT tf + 150 (which was before hedge filled at tf + 300)!
        self.assertAlmostEqual(res["funding_leg_hd_usd"], 1.0, delta=0.02)
        # Maker leg only settles tf + 500 (-0.50 USD), NOT tf (which equaled leg_a_fill_ms)!
        self.assertAlmostEqual(res["funding_leg_mk_usd"], -0.50, delta=0.02)

        # Verify _clone_run_with_fx matches direct fx_drag_bps=3.0 simulation exactly!
        res_fx3_direct = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age,
            causal=causal, arcus_trades=a_tr, hedge_trades=h_tr, t0_ms=t0, tick=0.01, params=p_fb,
            arcus_delay_ms=36, hedge_maker_delay_ms=200, hedge_taker_delay_ms=330, hedge_speedbump_ms=200,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.1375, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=100, fx_drag_bps=3.0, arcus_funding=a_fund, hedge_funding=h_fund,
        )
        res_fx3_cloned = mod._clone_run_with_fx(res, 3.0)
        for k in ("fx_drag_usd", "intraday_realized_pnl_usd", "terminal_drain_pnl_usd", "realized_only_pnl_usd", "mtm_incl_residual_pnl_usd"):
            self.assertAlmostEqual(res_fx3_cloned[k], res_fx3_direct[k], places=3, msg=f"mismatch on {k}")

    def test_wp_r1_b0_lifecycle_rate_limits_wp_r2_redesign_and_row_tearing_fix(self) -> None:
        import wp_r_rate_limit as wr

        n = 160
        t0 = 1_700_000_400_000
        a_bid = [99.99] * n
        a_ask = [100.01] * n
        a_bsz = [20.0] * n
        a_asz = [20.0] * n
        a_age = [0] * n
        h_bid = [99.99] * n
        h_ask = [100.01] * n
        h_bsz = [20.0] * n
        h_asz = [20.0] * n
        h_age = [0] * n

        # Make Arcus rich on steps 70..100 so B0 maker BID on Lighter Core gets edge & fills
        a_bid[70:100] = [100.15] * 30
        a_ask[70:100] = [100.17] * 30
        causal = mod.compute_causal_basis_2h(a_bid, a_ask, a_age, h_bid, h_ask, h_age, step_ms=mod.STEP_MS)
        tf_buy_entry = t0 + 80 * mod.STEP_MS + 100
        tf_sell_exit = t0 + 120 * mod.STEP_MS + 100
        h_tr = {"ts": [tf_buy_entry, tf_sell_exit], "sgn": [-1, 1], "px": [99.80, 100.20], "sz": [15.0, 15.0]}

        p_b0 = mod.BasisArbParams(
            name="b0_wp_r1",
            arm="B0_hedge_mk_arcus_tk",
            flipped_role=False,
            hedge_mode="taker",
            e0_bps=4.0,
            basis_drift_guard_bps=0.0,
            min_hedge_l1_notional_usd=0.0,
        )
        # 1. Soft cooldown blocks opens (no fill when entry trade hits during soft cooldown)
        gate_soft = wr.TieredRateLimitGate.from_tier("40_min")
        gate_soft.set_soft_cooldown(t0, t0 + 130 * mod.STEP_MS)
        res_soft = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age,
            causal=causal, arcus_trades=None, hedge_trades=h_tr, t0_ms=t0, tick=0.01, params=p_b0,
            arcus_delay_ms=36, hedge_maker_delay_ms=0, hedge_taker_delay_ms=300, hedge_speedbump_ms=300,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.25, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=100,
            lifecycle_mode="wp_r1", maker_cancel_delay_ms=300, maker_modify_delay_ms=300, rate_limit_gate=gate_soft,
        )
        self.assertGreaterEqual(res_soft["soft_cooldown_blocks"], 1)
        self.assertEqual(res_soft["fills"], 0)

        # 2. Unconstrained WP-R1 fills & counts reprices when Arcus price moves step-by-step
        res_r1 = mod.simulate_ws_basis_arb(
            arcus_bid=a_bid, arcus_ask=a_ask, arcus_bsz=a_bsz, arcus_asz=a_asz, arcus_age=a_age,
            hedge_bid=h_bid, hedge_ask=h_ask, hedge_bsz=h_bsz, hedge_asz=h_asz, hedge_age=h_age,
            causal=causal, arcus_trades=None, hedge_trades=h_tr, t0_ms=t0, tick=0.01, params=p_b0,
            arcus_delay_ms=36, hedge_maker_delay_ms=0, hedge_taker_delay_ms=300, hedge_speedbump_ms=300,
            arcus_mk_fee_bps=0.0, arcus_tk_fee_bps=2.25, hedge_mk_fee_bps=0.0, hedge_tk_fee_bps=0.0,
            warmup_steps=50, decision_steps=100,
            lifecycle_mode="wp_r1", maker_cancel_delay_ms=300, maker_modify_delay_ms=300,
        )
        self.assertGreaterEqual(res_r1["orders_placed"], 1)

        # 3. Multi-symbol (>=2 symbols with staggered t0_ms!) WP-R1 shared-gate + WP-R2 blind holdout
        # Build a 260-step stream where Arcus richness stabilizes >5s (steps 55..175) so real drift guard passes,
        # while 1-tick alternating wobbles (105..150) cause WP-R1 to burn 40/min quota and miss fills,
        # whereas WP-R2 skips 1-tick noise and uses modify to fill cleanly.
        n2 = 260
        a_bid_2 = [99.99] * n2
        a_ask_2 = [100.01] * n2
        a_bsz_2 = [20.0] * n2
        a_asz_2 = [20.0] * n2
        a_age_2 = [0] * n2
        h_bid_2 = [99.99] * n2
        h_ask_2 = [100.01] * n2
        h_bsz_2 = [20.0] * n2
        h_asz_2 = [20.0] * n2
        h_age_2 = [0] * n2
        for i in range(55, 175):
            bump = 0.01 if (105 <= i < 150 and i % 2 == 1) else 0.0
            a_bid_2[i] = 100.15 + bump
            a_ask_2[i] = 100.17 + bump
        h_bid_2[152] = 99.80
        h_ask_2[152] = 99.90
        for i in range(180, 220):
            a_bid_2[i] = 100.00
            a_ask_2[i] = 100.05
            h_bid_2[i] = 100.10
            h_ask_2[i] = 100.20
        causal_2 = mod.compute_causal_basis_2h(a_bid_2, a_ask_2, a_age_2, h_bid_2, h_ask_2, h_age_2, step_ms=mod.STEP_MS)
        h_tr_2a = {"ts": [t0 + 152 * mod.STEP_MS + 100, t0 + 200 * mod.STEP_MS + 100], "sgn": [-1, 1], "px": [99.80, 100.20], "sz": [15.0, 15.0]}
        t0_b = t0 + 100
        h_tr_2b = {"ts": [t0_b + 152 * mod.STEP_MS + 100, t0_b + 200 * mod.STEP_MS + 100], "sgn": [-1, 1], "px": [99.80, 100.20], "sz": [15.0, 15.0]}
        win_data = [{
            "NVDA": {
                "window": "w26", "window_num": 26, "t0_ms": t0, "tick": 0.01,
                "a_bid": a_bid_2, "a_ask": a_ask_2, "a_bsz": a_bsz_2, "a_asz": a_asz_2, "a_age": a_age_2,
                "h_bid": h_bid_2, "h_ask": h_ask_2, "h_bsz": h_bsz_2, "h_asz": h_asz_2, "h_age": h_age_2,
                "causal": causal_2, "a_trades": None, "h_trades": h_tr_2a,
                "warmup_steps": 50, "decision_steps": 200,
            },
            "SPY": {
                "window": "w26", "window_num": 26, "t0_ms": t0_b, "tick": 0.01,
                "a_bid": a_bid_2, "a_ask": a_ask_2, "a_bsz": a_bsz_2, "a_asz": a_asz_2, "a_age": a_age_2,
                "h_bid": h_bid_2, "h_ask": h_ask_2, "h_bsz": h_bsz_2, "h_asz": h_asz_2, "h_age": h_age_2,
                "causal": causal_2, "a_trades": None, "h_trades": h_tr_2b,
                "warmup_steps": 50, "decision_steps": 200,
            },
        }]
        rep = mod.run_wp_r_b0_on_streams("lighter", win_data, win_data, wp_r1_e0_bps=4.0)
        self.assertEqual(rep["maker_latency_ms"], [0, 300, 300])
        self.assertIn("40_min", rep["wp_r1_as_is"])
        self.assertIn("canary_45_60", rep["wp_r1_as_is"])
        self.assertIn("60_min", rep["wp_r1_as_is"])
        self.assertIn("verdict", rep["wp_r2_redesign"]["40_min"])
        self.assertGreaterEqual(rep["wp_r1_as_is"]["unlimited"]["holdout"]["fills"], 1)
        self.assertGreaterEqual(rep["wp_r1_as_is"]["40_min"]["holdout"]["open_rejected"], 1)
        self.assertGreaterEqual(rep["wp_r2_redesign"]["40_min"]["holdout"]["fills"], 1)
        self.assertGreaterEqual(rep["wp_r2_redesign"]["40_min"]["holdout"]["modify_count"], 1)

        # 4. WP0 freeze blocks B0_funding_flat
        with self.assertRaises(wr.WP0FreezeError):
            wr.assert_wp0_not_frozen(strategy_id="track02", venue="lighter", symbol="NVDA", mode="B0_funding_flat")

        # 5. Row tearing check: no arg_max in script, uses (available_at_ms, sequence)
        src_text = (SCRIPT_DIR / "research_track02_arcus_rh_zero_fee_basis.py").read_text(encoding="utf-8")
        self.assertNotIn("arg_max(", src_text)
        self.assertIn("ORDER BY available_at_ms DESC, sequence DESC", src_text)


if __name__ == "__main__":
    unittest.main()
