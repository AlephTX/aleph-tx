#!/usr/bin/env python3
"""Stdlib-only unit tests for `scripts/wp_r_rate_limit.py`."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import wp_r_rate_limit as wr  # noqa: E402


class WpRRateLimitTests(unittest.TestCase):
    def test_wp0_stop_research_freeze_list_encoded_and_enforced(self) -> None:
        self.assertEqual(
            set(wr.WP0_STOP_RESEARCH_FREEZE_LIST.keys()),
            {
                "btc_eth_core_mm",
                "unprotected_l1_high_turnover_mm",
                "zero_rebate_naked_taker_farming",
                "io_sndk_naked_ioc",
                "static_vvv_carry",
                "b0_funding_flat",
            },
        )
        for kwargs in (
            dict(strategy_id="mm", venue="lighter", symbol="BTC"),
            dict(strategy_id="mm", venue="lighter", symbol="ETH"),
            dict(strategy_id="unprotected_l1_mm", venue="arcus", symbol="NVDA"),
            dict(strategy_id="zero_rebate_naked_taker_2_per_m", venue="arcus", symbol="NVDA"),
            dict(strategy_id="naked_ioc", venue="entropy", symbol="io:SNDK"),
            dict(strategy_id="static_carry", venue="hyperliquid", symbol="VVV"),
            dict(strategy_id="track02", venue="lighter", symbol="NVDA", mode="B0_funding_flat"),
        ):
            with self.assertRaises(wr.WP0FreezeError):
                wr.assert_wp0_not_frozen(**kwargs)
            # Explicit historical reproduction escape hatch works
            wr.assert_wp0_not_frozen(**kwargs, allow_wp0_frozen=True)

        # Allowed research targets pass cleanly
        wr.assert_wp0_not_frozen(strategy_id="g4_rwa_mm", venue="lighter", symbol="NVDA")
        wr.assert_wp0_not_frozen(strategy_id="b0_basis", venue="lighter", symbol="BTC", arm="B0_hedge_mk_arcus_tk")

    def test_tiered_rate_limit_gates_and_cooldown_semantics(self) -> None:
        # 1. 40/min tier: 37 opens, 2 cancels, 1 reduce_ioc reserved
        g40 = wr.TieredRateLimitGate.from_tier("40_min")
        for _ in range(37):
            self.assertIs(g40.request_status(0, "open"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g40.request_status(0, "open"), wr.AdmissionStatus.QUOTA_EXHAUSTED)
        self.assertIs(g40.request_status(0, "cancel"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g40.request_status(0, "cancel"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g40.request_status(0, "cancel"), wr.AdmissionStatus.QUOTA_EXHAUSTED)
        self.assertIs(g40.request_status(0, "reduce_ioc"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g40.request_status(59_999, "reduce_ioc"), wr.AdmissionStatus.QUOTA_EXHAUSTED)
        self.assertIs(g40.request_status(60_000, "open"), wr.AdmissionStatus.ADMITTED)

        # 2. Client soft cooldown blocks opens only; allows cancel and reduce_ioc
        g60 = wr.TieredRateLimitGate.from_tier("60_min")
        g60.set_soft_cooldown(100, 1_000)
        self.assertIs(g60.request_status(500, "open"), wr.AdmissionStatus.SOFT_COOLDOWN)
        self.assertIs(g60.request_status(500, "modify_open"), wr.AdmissionStatus.SOFT_COOLDOWN)
        self.assertIs(g60.request_status(500, "cancel"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g60.request_status(500, "modify_reduce"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g60.request_status(500, "reduce_ioc"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(g60.request_status(1_000, "open"), wr.AdmissionStatus.ADMITTED)

        # 3. 45/60 canary: soft cap 45 opens, hard 60, halt on 429
        gc = wr.TieredRateLimitGate.from_tier("canary_45_60")
        for _ in range(45):
            self.assertIs(gc.request_status(0, "open"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(gc.request_status(0, "open"), wr.AdmissionStatus.SOFT_ENTRY_CAP)
        for _ in range(14):
            self.assertIs(gc.request_status(0, "cancel"), wr.AdmissionStatus.ADMITTED)
        self.assertIs(gc.request_status(0, "cancel"), wr.AdmissionStatus.QUOTA_EXHAUSTED)
        self.assertIs(gc.request_status(0, "reduce_ioc"), wr.AdmissionStatus.ADMITTED)
        # External 429 cooldown blocks ALL actions during 60s and permanently halts opens
        gc.external_cooldown(1_000, 61_000, is_429=True)
        self.assertTrue(gc.halted)
        self.assertIs(gc.request_status(2_000, "reduce_ioc"), wr.AdmissionStatus.EXTERNAL_COOLDOWN)
        self.assertIs(gc.request_status(2_000, "cancel"), wr.AdmissionStatus.EXTERNAL_COOLDOWN)
        self.assertIs(gc.request_status(70_000, "open"), wr.AdmissionStatus.HALTED_429)
        self.assertIs(gc.request_status(70_000, "reduce_ioc"), wr.AdmissionStatus.ADMITTED)

    def test_allocate_symbol_budgets_prioritizes_marginal_edge(self) -> None:
        allocs = wr.allocate_symbol_budgets(
            40,
            {"NVDA": 5.0, "SPY": 10.0, "QQQ": 5.0, "AAPL": -1.0, "TSLA": 0.0},
            min_viable_limit=8,
        )
        # AAPL (<=0) and TSLA (<=0) excluded
        self.assertEqual(set(allocs.keys()), {"SPY", "NVDA", "QQQ"})
        self.assertEqual(sum(s.hard_limit for s in allocs.values()), 40)
        self.assertGreater(allocs["SPY"].hard_limit, allocs["NVDA"].hard_limit)

        # When total_limit is too tight for all symbols at min_viable_limit=10, top-edge subset wins
        tight = wr.allocate_symbol_budgets(20, {"A": 1.0, "B": 3.0, "C": 2.0}, min_viable_limit=10)
        self.assertEqual(set(tight.keys()), {"B", "C"})
        self.assertEqual(sum(s.hard_limit for s in tight.values()), 20)

    def test_verdict_helpers(self) -> None:
        v_g4_elim = wr.evaluate_g4_verdict(
            selection_summary={"ntl": 50_000.0, "double_sided_usd_per_m": 12.0},
            holdout_summary={"ntl": 20_000.0, "double_sided_usd_per_m": 45.0, "terminal_flat": True},
        )
        self.assertEqual(v_g4_elim["verdict"], "ELIMINATE")
        v_g4_ret = wr.evaluate_g4_verdict(
            selection_summary={"ntl": 50_000.0, "double_sided_usd_per_m": 12.0},
            holdout_summary={"ntl": 20_000.0, "double_sided_usd_per_m": 11.5, "terminal_flat": True},
        )
        self.assertEqual(v_g4_ret["verdict"], "RETAIN")

        v_b0_elim = wr.evaluate_b0_verdict(
            selection_summary={"mtm_incl_residual_pnl_usd": 100.0},
            holdout_summary={"fills": 10, "realized_only_pnl_usd": -2.0, "mtm_incl_residual_pnl_usd": -1.0},
        )
        self.assertEqual(v_b0_elim["verdict"], "ELIMINATE")
        v_b0_ret = wr.evaluate_b0_verdict(
            selection_summary={"mtm_incl_residual_pnl_usd": 100.0},
            holdout_summary={
                "fills": 12,
                "realized_only_pnl_usd": 15.0,
                "mtm_incl_residual_pnl_usd": 16.0,
                "orphan_unwind_rate": 0.10,
            },
            ex_nvda_holdout_summary={"mtm_incl_residual_pnl_usd": 4.0},
        )
        self.assertEqual(v_b0_ret["verdict"], "RETAIN")


if __name__ == "__main__":
    unittest.main()
