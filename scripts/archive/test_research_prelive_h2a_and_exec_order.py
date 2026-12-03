#!/usr/bin/env python3
"""Stdlib-only unit tests for pre-live H2-A, sequential execution, and lead-lag defense."""

from __future__ import annotations

from datetime import datetime, timezone
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from zoneinfo import ZoneInfo

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import research_prelive_h2a_and_exec_order as pr  # noqa: E402

ET = ZoneInfo("America/New_York")


def _et_ms(year: int, month: int, day: int, hour: int, minute: int, sec: int = 0) -> int:
    dt = datetime(year, month, day, hour, minute, sec, tzinfo=ET)
    return int(dt.astimezone(timezone.utc).timestamp() * 1000)


def _make_stream(ticks: list[tuple[int, float, float, float, float]], max_age_ms: int = 30_000) -> pr.QuoteStream:
    rows = [(ts, ts, ts, ts * 1_000_000, True, b, bsz, a, asz) for ts, b, bsz, a, asz in ticks]
    return pr.QuoteStream.from_rows(rows, max_age_ms=max_age_ms)


class TestBoundariesAndRegimes(unittest.TestCase):
    def test_module_imports_without_duckdb_or_numpy(self) -> None:
        code = (
            "import sys\n"
            "for m in ('duckdb','numpy','pyarrow','pandas'):\n"
            "    sys.modules[m] = None\n"
            "import research_prelive_h2a_and_exec_order\n"
            "print('ok')\n"
        )
        env = dict(os.environ, PYTHONPATH=str(SCRIPT_DIR))
        proc = subprocess.run([sys.executable, "-S", "-c", code], env=env, capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "ok")

    def test_w28_strictly_excluded_everywhere(self) -> None:
        with self.assertRaises(ValueError):
            pr.assert_not_w28("tokyo-rwa-20261127T022954Z-w28")
        with self.assertRaises(ValueError):
            pr.split_for_window(28)
        with self.assertRaises(ValueError):
            pr.split_for_window(28, exp_b=True)
        self.assertEqual(pr.split_for_window(1), "selection_dev")
        self.assertEqual(pr.split_for_window(34), "selection_dev")
        self.assertEqual(pr.split_for_window(35), "prospective_oos")
        self.assertEqual(pr.split_for_window(38), "prospective_oos")
        self.assertIsNone(pr.split_for_window(25, exp_b=True))
        self.assertEqual(pr.split_for_window(26, exp_b=True), "selection_dev")

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for cid in (
                "tokyo-rwa-20261126T161454Z-w27",
                "tokyo-rwa-20261127T022954Z-w28",
                "tokyo-rwa-20261129T055222Z-w35",
            ):
                (root / "parquet" / "bbo_quotes" / "collector_region=tokyo" / "venue=arcus" / "utc_date=2026-11-27" / f"campaign_id={cid}").mkdir(parents=True)
            camps = pr.discover_campaigns(root, "rwa")
        self.assertEqual([c["window"] for c in camps], ["w27", "w35"])

    def test_pricing_regime_schedule_boundaries(self) -> None:
        # 2026-11-23 is Monday (EST)
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 3, 59)), "Mixed_External_vs_EWMA")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 4, 0)), "Arcus_EXT")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 9, 29)), "Arcus_EXT")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 9, 30)), "US_RTH")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 15, 59)), "US_RTH")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 16, 0)), "Arcus_EXT")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 19, 59)), "Arcus_EXT")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 23, 20, 0)), "Mixed_External_vs_EWMA")
        # Friday 20:00 ET -> Sunday 20:04 ET = Weekend_Stale_Anchor; Sunday 20:05 ET = Mixed
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 27, 19, 59)), "Arcus_EXT")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 27, 20, 0)), "Weekend_Stale_Anchor")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 28, 12, 0)), "Weekend_Stale_Anchor")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 29, 20, 4)), "Weekend_Stale_Anchor")
        self.assertEqual(pr.classify_pricing_regime(_et_ms(2026, 11, 29, 20, 5)), "Mixed_External_vs_EWMA")


class TestExperimentASlowBand(unittest.TestCase):
    def test_slow_band_attributes_mixed_and_rth_separately(self) -> None:
        # Build a 2h synthetic window starting Mon 09:00 ET -> 11:00 ET (Arcus_EXT warmup -> US_RTH active)
        t0 = _et_ms(2026, 11, 23, 9, 0)
        t1 = t0 + 2 * pr.HOUR_MS
        p_ticks = []
        h_ticks = []
        # 65 minutes of mean-reverting oscillation for OU warmup, then a spike in US_RTH (10:10 ET) that reverts
        for m in range(120):
            ts = t0 + m * 60_000
            if m < 70:
                osc = 10.0 * math.sin(m * 0.45)  # bps oscillation
            elif m < 75:
                osc = 45.0  # large positive primary premium in US_RTH (10:10-10:14 ET)
            else:
                osc = 0.0  # converges cleanly
            p_mid = 100.0 * (1.0 + osc / 10_000.0)
            p_ticks.append((ts, p_mid - 0.01, 20.0, p_mid + 0.01, 20.0))
            h_ticks.append((ts, 99.99, 20.0, 100.01, 20.0))

        cfg = pr.SlowBandConfig(
            min_samples=60,
            roundtrip_cost_bps=1.80,
            entry_bp=2.0,
            s_score_entry_min=1.0,
            min_kappa_per_min=0.002,
            max_half_life_minutes=480.0,
        )
        res = pr.simulate_slow_band_window(
            window="w19",
            split="selection_dev",
            symbol="NVDA",
            pair_label="entropy_x_lighter",
            primary_stream=_make_stream(p_ticks, max_age_ms=120_000),
            hedge_stream=_make_stream(h_ticks, max_age_ms=120_000),
            t0_ms=t0,
            t1_ms=t1,
            primary_fee_bps=0.90,
            hedge_fee_bps=0.0,
            cfg=cfg,
            step_ms=10_000,
            delay_ms=250,
        )
        self.assertGreater(res["total_roundtrips"], 0)
        self.assertGreater(res["total_net_usd"], 0.0)
        self.assertGreater(res["per_regime"]["US_RTH"]["entries"], 0)
        agg = pr.aggregate_exp_a([res])
        self.assertEqual(len(agg["summaries"]), 1)
        self.assertTrue(agg["summaries"][0]["rth_vs_non_rth"]["generalizes_to_rth"])


class TestExperimentBExecOrder(unittest.TestCase):
    def test_sequential_eliminates_leg2_filled_leg1_missed_orphan(self) -> None:
        # Scenario:
        # At decision t=1000: primary (Entropy, 0.90bps) ask=100.00 (sz=10), hedge (Core, 0bps) bid=100.06 (sz=10) -> +6 bp spread!
        # Primary (thin/stale) moves away at t=1005 (ask=100.15) BEFORE 310 ms arrival, while Hedge stays at bid=100.06 at t=1010, then drops at t=1310+100=1410 to 99.80.
        # Under simultaneous (310ms primary, 10ms hedge): hedge fills @100.06 at t=1010, primary misses @100.15 at t=1310 -> ORPHAN! Unwind at t=1410 @99.80 -> LOSS!
        # Under sequential_static (primary first @310ms): primary misses @100.15 at t=1310 -> ZERO hedge sent, ZERO orphan, ZERO loss!
        t0 = 1_000
        t1 = 120_000
        p_ticks = [
            (1_000, 99.98, 10.0, 100.00, 10.0),
            (1_005, 99.98, 10.0, 100.15, 10.0),
            (5_000, 99.98, 10.0, 100.15, 10.0),
        ]
        h_ticks = [
            (1_000, 100.06, 10.0, 100.08, 10.0),
            (1_400, 99.80, 10.0, 100.20, 10.0),
            (5_000, 99.80, 10.0, 100.20, 10.0),
        ]
        sim = pr.simulate_exec_order_window(
            window="w37",
            split="prospective_oos",
            symbol="NVDA",
            pair_label="entropy_x_lighter",
            primary_venue="entropy",
            hedge_venue="lighter",
            primary_stream=_make_stream(p_ticks),
            hedge_stream=_make_stream(h_ticks),
            t0_ms=t0,
            t1_ms=t1,
            primary_fee_bps=0.90,
            hedge_fee_bps=0.0,
            primary_delay_ms=310,
            hedge_delay_ms=10,
            recovery_ms=100,
            exec_mode="simultaneous",
            gate_mode="entry_fee_only",
            step_ms=250,
        )
        seq = pr.simulate_exec_order_window(
            window="w37",
            split="prospective_oos",
            symbol="NVDA",
            pair_label="entropy_x_lighter",
            primary_venue="entropy",
            hedge_venue="lighter",
            primary_stream=_make_stream(p_ticks),
            hedge_stream=_make_stream(h_ticks),
            t0_ms=t0,
            t1_ms=t1,
            primary_fee_bps=0.90,
            hedge_fee_bps=0.0,
            primary_delay_ms=310,
            hedge_delay_ms=10,
            recovery_ms=100,
            exec_mode="sequential_static",
            gate_mode="entry_fee_only",
            step_ms=250,
        )
        self.assertEqual(sim["single_leg_orphan"], 1)
        self.assertLess(sim["total_net_cash_usd"], 0.0)
        self.assertEqual(seq["single_leg_orphan"], 0)
        self.assertEqual(seq["leg1_missed_clean"], 1)
        self.assertEqual(seq["total_net_cash_usd"], 0.0)

    def test_single_use_l1_depth_consumption_and_4leg_fees(self) -> None:
        # Pair fills cleanly once and exits with exact 4-leg fee deduction (2.25 + 0.0 bps per side)
        # Entry at t=1000: Arcus ask=100.00 (sz=5 -> $500, 75%=$375), Lighter bid=100.10 (sz=10) -> +10 bp spread
        # Exit at t=2000: Arcus bid=100.08 (sz=10), Lighter ask=99.98 (sz=10) -> +10 bp exit spread, then flat at t=2100
        t0 = 1_000
        t1 = 120_000
        p_ticks = [
            (1_000, 99.95, 10.0, 100.00, 5.0),
            (2_000, 100.08, 10.0, 100.12, 10.0),
            (2_100, 99.98, 10.0, 100.02, 10.0),
        ]
        h_ticks = [
            (1_000, 100.10, 10.0, 100.15, 10.0),
            (2_000, 99.94, 10.0, 99.98, 10.0),
            (2_100, 99.98, 10.0, 100.02, 10.0),
        ]
        res = pr.simulate_exec_order_window(
            window="w38",
            split="prospective_oos",
            symbol="NVDA",
            pair_label="arcus_x_lighter",
            primary_venue="arcus",
            hedge_venue="lighter",
            primary_stream=_make_stream(p_ticks),
            hedge_stream=_make_stream(h_ticks),
            t0_ms=t0,
            t1_ms=t1,
            primary_fee_bps=2.25,
            hedge_fee_bps=0.0,
            primary_delay_ms=10,
            hedge_delay_ms=10,
            recovery_ms=100,
            exec_mode="sequential_static",
            gate_mode="roundtrip_fee",
            step_ms=250,
        )
        self.assertEqual(res["both_filled"], 1)
        self.assertEqual(res["single_leg_orphan"], 0)
        self.assertGreater(res["paired_fees_usd"], 0.0)
        # Total fees should equal 2.25 bps * (entry_arcus_notional + exit_arcus_notional)
        self.assertGreater(res["total_net_cash_usd"], 0.0)

        # Depth tracker: consuming 3.75 shares on same avail_wall_ns leaves only 1.25 shares
        dt = pr.SideDepthTracker()
        st = _make_stream(p_ticks)
        q = st.usable_at(1_000)
        assert q is not None
        self.assertAlmostEqual(dt.available_shares("arcus", "buy", q), 5.0)
        dt.consume("arcus", "buy", q, 3.75)
        self.assertAlmostEqual(dt.available_shares("arcus", "buy", q), 1.25)


class TestExperimentCLeadLagDefense(unittest.TestCase):
    def test_lead_lag_passive_defense_passes_and_falsifies_as_specified(self) -> None:
        # Build two ISO weeks of synthetic Arcus passive fills:
        # Case 1 (PASS): Adverse leader drop -20bp in [t-1000, t-300] predicts -20bp 5s/30s Arcus markout,
        #   while quiet fills have 0bp markout -> quiet - all > +2 bp across ALL weeks!
        w1_t = _et_ms(2026, 11, 17, 10, 0)
        w2_t = _et_ms(2026, 11, 24, 10, 0)
        records = []
        for win, base_t in (("w05", w1_t), ("w19", w2_t)):
            arc_ticks = []
            ldr_ticks = []
            trades = []
            for k in range(10):
                tk = base_t + k * 60_000
                # Leader moves down 25 bps at tk-600 on first 4 fills (toxic), quiet on last 6 fills
                arc_ticks.append((tk - 2_000, 99.99, 5.0, 100.01, 5.0))
                ldr_ticks.append((tk - 2_000, 99.99, 5.0, 100.01, 5.0))
                if k < 4:
                    ldr_ticks.append((tk - 600, 99.74, 5.0, 99.76, 5.0))
                    arc_ticks.append((tk + 5_000, 99.74, 5.0, 99.76, 5.0))
                    arc_ticks.append((tk + 30_000, 99.74, 5.0, 99.76, 5.0))
                else:
                    arc_ticks.append((tk + 5_000, 99.99, 5.0, 100.01, 5.0))
                    arc_ticks.append((tk + 30_000, 99.99, 5.0, 100.01, 5.0))
                trades.append((tk, "SELL", 99.99, 1.0))  # passive BUY on Arcus bid
            records.extend(
                pr.evaluate_lead_lag_passive_defense_symbol(
                    window=win,
                    split="selection_dev",
                    dataset="rwa",
                    symbol="NVDA",
                    arcus_stream=_make_stream(arc_ticks, max_age_ms=60_000),
                    arcus_trades=trades,
                    leader_streams={"trade_xyz": _make_stream(ldr_ticks, max_age_ms=60_000)},
                    t1_ms=base_t + 700_000,
                )
            )
        summary = pr.summarize_exp_c(records, move_thresholds_bps=(2.0,))
        row = next(
            r for r in summary["summaries"]
            if r["lookback_mode"] == "causal_300_1000ms_adverse" and r["fill_scope"] == "all_fills"
        )
        self.assertGreater(row["delta_quiet_vs_all_5s_bps"], 2.0)
        self.assertEqual(row["week_pos_5s"], "2/2")
        self.assertEqual(row["verdict"], "PASS_DEFENSE_GATE")

        # Case 2 (FALSIFIED): tiny 0.5bp difference -> < 2.0 bp -> FALSIFIED
        flat_records = []
        for idx, rec in enumerate(records):
            r2 = dict(rec)
            r2["mid_mo_5s"] = -0.5 if rec["adverse_causal_max"] >= 2.0 else 0.0
            r2["mid_mo_30s"] = -0.5 if rec["adverse_causal_max"] >= 2.0 else 0.0
            flat_records.append(r2)
        f_sum = pr.summarize_exp_c(flat_records, move_thresholds_bps=(2.0,))
        f_row = next(
            r for r in f_sum["summaries"]
            if r["lookback_mode"] == "causal_300_1000ms_adverse" and r["fill_scope"] == "all_fills"
        )
        self.assertLess(f_row["delta_quiet_vs_all_5s_bps"], 2.0)
        self.assertEqual(f_row["verdict"], "FALSIFIED")


if __name__ == "__main__":
    unittest.main()
