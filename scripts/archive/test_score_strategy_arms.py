#!/usr/bin/env python3
"""Unit tests for scripts/score_strategy_arms.py."""

from __future__ import annotations

import json
import math
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import score_strategy_arms as scorer  # noqa: E402


class ScoreStrategyArmsTest(unittest.TestCase):
    def test_pipeline_regression_and_notional_comparability_gate(self) -> None:
        rows = [
            {
                "win": "w21",
                "sym": "BTC_core_hl",
                "arm": "A0_base",
                "cont": True,
                "net": -100.0,
                "ntl": 500_000.0,
                "cyc": 1000,
                "can": 10000,
            },
            {
                "win": "w21",
                "sym": "BTC_core_hl",
                "arm": "C5_low_part",
                "cont": True,
                "net": -15.0,
                "ntl": 100_000.0,
                "cyc": 200,
                "can": 2000,
            },
            {
                "win": "w21",
                "sym": "BTC_core_hl",
                "arm": "S1_comparable",
                "cont": True,
                "net": -60.0,
                "ntl": 400_000.0,
                "cyc": 800,
                "can": 4000,
                "sweep_cleared_fills": 250,
                "sweep_touch_fills": 150,
                "markout_1s_bps": 0.25,
            },
        ]
        res = scorer.score_pipeline_rows(rows, baseline_arm="A0_base")
        reg = res["regression_net_vs_notional"]
        self.assertEqual(reg["n"], 3)
        self.assertAlmostEqual(reg["slope_bps"], -1.9807692307692308, places=6)
        self.assertAlmostEqual(reg["r_squared"], 0.9401807869549805, places=6)

        comps = {c["arm"]: c for c in res["comparisons"] if c["scope"] == "ALL"}
        self.assertFalse(comps["C5_low_part"]["comparable"])
        self.assertEqual(
            comps["C5_low_part"]["verdict"], "not_comparable_notional_divergence"
        )
        self.assertAlmostEqual(comps["C5_low_part"]["notional_diff_frac"], 0.80, places=6)

        self.assertTrue(comps["S1_comparable"]["comparable"])
        self.assertEqual(comps["S1_comparable"]["verdict"], "comparable")
        self.assertAlmostEqual(comps["S1_comparable"]["unit_delta_bps"], 0.50, places=6)
        self.assertTrue(res["all_symbols"]["A0_base"]["price_through_only_warning"])
        self.assertFalse(res["all_symbols"]["S1_comparable"]["price_through_only_warning"])
        self.assertAlmostEqual(
            res["all_symbols"]["S1_comparable"]["markout_1s_bps"], 0.25, places=6
        )

    def test_basis_splits_cont_windows_and_checks_ofat_monotonicity(self) -> None:
        rows = [
            {
                "win": "w13",
                "sym": "BTC_core_hl",
                "arm": "OFAT300_sc000",
                "cont": True,
                "ent": 20,
                "ex": 20,
                "pnl": 6.0,
                "fee": 4.0,
                "net": 2.0,
                "ntl": 24_000.0,
            },
            {
                "win": "w14",
                "sym": "BTC_core_hl",
                "arm": "OFAT300_sc000",
                "cont": False,
                "ent": 12,
                "ex": 12,
                "pnl": 3.0,
                "fee": 2.4,
                "net": 0.6,
                "ntl": 14_400.0,
            },
            {
                "win": "w13",
                "sym": "BTC_core_hl",
                "arm": "OFAT300_sc025",
                "cont": True,
                "ent": 10,
                "ex": 10,
                "pnl": 4.0,
                "fee": 2.0,
                "net": 2.0,
                "ntl": 12_000.0,
            },
        ]
        res = scorer.score_basis_rows(rows, min_basis_roundtrips=15)
        all_sc0 = res["all_windows"]["arms"]["OFAT300_sc000"]
        cont_sc0 = res["strict_cont_only"]["arms"]["OFAT300_sc000"]
        self.assertEqual(all_sc0["roundtrips"], 32)
        self.assertFalse(all_sc0["thin_sample_warning"])
        self.assertEqual(cont_sc0["roundtrips"], 20)
        self.assertAlmostEqual(cont_sc0["net_per_roundtrip_usd"], 0.10, places=6)
        self.assertAlmostEqual(cont_sc0["net_to_fee_ratio"], 0.50, places=6)
        self.assertAlmostEqual(
            cont_sc0["net_per_notional_bps"], (2.0 / 24_000.0) * 10_000.0, places=6
        )

        mono = res["strict_cont_only"]["ofat_monotonicity"][0]
        self.assertTrue(mono["roundtrips_monotone_non_increasing"])
        self.assertTrue(mono["net_per_roundtrip_monotone_non_decreasing"])
        self.assertTrue(mono["net_to_fee_monotone_non_decreasing"])

    def test_rejects_bool_nan_missing_file_and_self_test_conflict(self) -> None:
        with self.assertRaises(ValueError):
            scorer.require_finite_float(True, "net")
        with self.assertRaises(ValueError):
            scorer.require_finite_float(math.nan, "net")
        with self.assertRaises(ValueError):
            scorer.require_int(False, "cyc")
        with self.assertRaises(ValueError):
            scorer.main(["--self-test", "examples/crypto_funding_paper.json"])
        with self.assertRaises(FileNotFoundError):
            scorer.main(["/nonexistent/path/that/does/not/exist.json"])

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "sample.json"
            p.write_text(
                json.dumps(
                    {
                        "pipeline": [
                            {
                                "win": "w1",
                                "sym": "BTC",
                                "arm": "A0",
                                "cont": True,
                                "net": -1.0,
                                "ntl": 1000.0,
                            }
                        ],
                        "basis": [],
                    }
                ),
                encoding="utf-8",
            )
            out_p = Path(tmp) / "out.json"
            rc = scorer.main([str(p), "--output", str(out_p)])
            self.assertEqual(rc, 0)
            parsed = json.loads(out_p.read_text(encoding="utf-8"))
            self.assertTrue(parsed["reports"]["sample.json"]["pipeline"]["present"])

    def test_pipeline_cash_decomposition_separates_funding_fees_and_taker_share_from_replay(
        self,
    ) -> None:
        rows = [
            {
                "win": "w21",
                "sym": "BTC_core_hl",
                "arm": "S1_db05",
                "replay": {
                    "is_full_10h_continuous": True,
                    "eval_traded_notional_usd": 100_000.0,
                    "reprice_cancels": 100,
                    "hazard_ioc_fills": 2,
                    "queue_preserved_ticks": 50,
                    "sweep_cleared_fills": 10,
                    "eval_ledger": {
                        "spread_capture_usd": -0.35,
                        "holding_drift_usd": -2.80,
                        "passive_exit_pnl_usd": -0.38,
                        "taker_exit_slippage_usd": -0.87,
                        "funding_cash_usd": 0.40,
                        "paired_cycle_fees_usd": 8.50,
                        "paired_cycle_net_cash_usd": -12.50,
                        "cumulative_1s_markout_usd": -4.00,
                        "closed_cycles": 40,
                        "passive_exit_notional_usd": 75_000.0,
                        "taker_exit_notional_usd": 25_000.0,
                    },
                },
            }
        ]
        res = scorer.score_pipeline_rows(rows, baseline_arm="S1_db05")
        decomp = res["all_symbols"]["S1_db05"]["cash_decomposition"]
        self.assertTrue(decomp["funding_and_fees_separated"])
        self.assertAlmostEqual(decomp["spread_capture_bps"], -0.035, places=6)
        self.assertAlmostEqual(decomp["holding_drift_bps"], -0.28, places=6)
        self.assertAlmostEqual(decomp["passive_exit_pnl_bps"], -0.038, places=6)
        self.assertAlmostEqual(decomp["taker_exit_slippage_bps"], -0.087, places=6)
        self.assertAlmostEqual(decomp["funding_cash_bps"], 0.04, places=6)
        self.assertAlmostEqual(decomp["paired_cycle_fees_bps"], 0.85, places=6)
        self.assertAlmostEqual(
            decomp["funding_less_paired_fees_residual_bps"],
            0.04 - 0.85,
            places=6,
        )
        self.assertAlmostEqual(decomp["taker_exit_notional_share"], 0.25, places=6)

        bad = [
            {
                **rows[0],
                "replay": {
                    **rows[0]["replay"],
                    "eval_ledger": {
                        **rows[0]["replay"]["eval_ledger"],
                        "paired_cycle_net_cash_usd": -1.0,
                    },
                },
            }
        ]
        with self.assertRaises(ValueError):
            scorer.score_pipeline_rows(bad)

    def test_pipeline_cash_decomposition_preserves_unknown_when_compact_rows_omit_funding_or_fees(
        self,
    ) -> None:
        rows = [
            {
                "win": "w21",
                "sym": "BTC_core_hl",
                "arm": "S1_base",
                "cont": True,
                "net": -15.6275,
                "ntl": 100_000.0,
                "spr": -0.3441,
                "drft": -2.8761,
                "pex": -0.5210,
                "tslp": -1.2222,
                "sweep_cleared_fills": 20,
            }
        ]
        res = scorer.score_pipeline_rows(rows, baseline_arm="S1_base")
        decomp = res["all_symbols"]["S1_base"]["cash_decomposition"]
        self.assertFalse(decomp["funding_and_fees_separated"])
        self.assertIsNone(decomp["funding_cash_bps"])
        self.assertIsNone(decomp["paired_cycle_fees_bps"])
        self.assertIsNone(decomp["taker_exit_notional_share"])
        self.assertAlmostEqual(
            decomp["funding_less_paired_fees_residual_bps"],
            (-15.6275 - (-0.3441 - 2.8761 - 0.5210 - 1.2222)) / 10.0,
            places=6,
        )

    def test_basis_extracts_direct_replay_wrapper_and_enforces_pnl_fee_identity(
        self,
    ) -> None:
        rows = [
            {
                "win": "w24",
                "sym": "BTC_core_hl",
                "arm": "OFAT300_sc035",
                "replay": {
                    "is_full_10h_continuous": True,
                    "entries_filled": 32,
                    "exits_filled": 32,
                    "realized_pnl_usd": 12.80,
                    "fees_usd": 6.40,
                    "net_cash_usd": 6.40,
                    "traded_notional_usd": 64_000.0,
                    "non_reduce_only_residual_orders": 0,
                    "adl_halt_count": 1,
                },
            }
        ]
        res = scorer.score_basis_rows(rows, min_basis_roundtrips=30)
        agg = res["strict_cont_only"]["arms"]["OFAT300_sc035"]
        self.assertEqual(agg["roundtrips"], 32)
        self.assertFalse(agg["thin_sample_warning"])
        self.assertAlmostEqual(agg["net_per_roundtrip_usd"], 0.20, places=6)
        self.assertAlmostEqual(agg["net_to_fee_ratio"], 1.0, places=6)
        self.assertAlmostEqual(agg["net_per_notional_bps"], 1.0, places=6)
        self.assertEqual(agg["non_reduce_only_residual_orders"], 0)
        self.assertEqual(agg["adl_halt_count"], 1)

        bad = [
            {
                **rows[0],
                "replay": {**rows[0]["replay"], "net_cash_usd": 9.99},
            }
        ]
        with self.assertRaises(ValueError):
            scorer.score_basis_rows(bad)

    def test_rejects_mixed_outer_and_replay_conflicts_for_basis_and_pipeline(self) -> None:
        base_basis = {
            "win": "w24",
            "sym": "BTC_core_hl",
            "arm": "OFAT300_sc035",
            "replay": {
                "is_full_10h_continuous": False,
                "entries_filled": 32,
                "exits_filled": 32,
                "realized_pnl_usd": 8.0,
                "fees_usd": 3.0,
                "net_cash_usd": 5.0,
            },
        }
        # Reproduces Codex basis_scorer_native_continuity_alias_conflict_20261126:
        with self.assertRaisesRegex(ValueError, "cont disagrees"):
            scorer.score_basis_rows([{**base_basis, "cont": True}])
        # False vs True must also fail loudly:
        with self.assertRaisesRegex(ValueError, "cont disagrees"):
            scorer.score_basis_rows(
                [
                    {
                        **base_basis,
                        "cont": False,
                        "replay": {**base_basis["replay"], "is_full_10h_continuous": True},
                    }
                ]
            )
        # Non-cont conflicting aliases must also fail:
        with self.assertRaisesRegex(ValueError, "ent disagrees"):
            scorer.score_basis_rows([{**base_basis, "cont": False, "ent": 99}])
        with self.assertRaisesRegex(ValueError, "ntl disagrees"):
            scorer.score_basis_rows(
                [
                    {
                        **base_basis,
                        "cont": False,
                        "ntl": 1000.0,
                        "replay": {**base_basis["replay"], "traded_notional_usd": 2000.0},
                    }
                ]
            )

        # Agreeing mixed rows (including False/False and int/float equality) score cleanly:
        agree_res = scorer.score_basis_rows(
            [
                {
                    **base_basis,
                    "cont": True,
                    "ent": 32,
                    "net": 5,
                    "replay": {**base_basis["replay"], "is_full_10h_continuous": True},
                },
                {**base_basis, "win": "w24b", "cont": False},
            ]
        )
        self.assertEqual(agree_res["strict_cont_only"]["rows"], 1)
        self.assertEqual(agree_res["all_windows"]["rows"], 2)

        # Pipeline mixed conflicts must also be rejected (False vs True, net, cyc, spr):
        base_pipe = {
            "win": "w24",
            "sym": "BTC_core_hl",
            "arm": "S1_test",
            "replay": {
                "is_full_10h_continuous": False,
                "eval_traded_notional_usd": 50_000.0,
                "reprice_cancels": 10,
                "eval_ledger": {
                    "paired_cycle_net_cash_usd": -2.5,
                    "closed_cycles": 20,
                    "spread_capture_usd": 1.0,
                },
            },
        }
        with self.assertRaisesRegex(ValueError, "cont disagrees"):
            scorer.score_pipeline_rows([{**base_pipe, "cont": True}])
        with self.assertRaisesRegex(ValueError, "cyc disagrees"):
            scorer.score_pipeline_rows([{**base_pipe, "cyc": 0}])
        with self.assertRaisesRegex(ValueError, "net disagrees"):
            scorer.score_pipeline_rows([{**base_pipe, "net": 0.0}])
        with self.assertRaisesRegex(ValueError, "spr disagrees"):
            scorer.score_pipeline_rows([{**base_pipe, "spr": 2.0}])

        # Pipeline cont=None must not mask replay.is_full_10h_continuous=True:
        pipe_fallback = scorer.score_pipeline_rows(
            [
                {
                    **base_pipe,
                    "cont": None,
                    "cyc": 20,
                    "replay": {**base_pipe["replay"], "is_full_10h_continuous": True},
                }
            ]
        )
        self.assertEqual(pipe_fallback["all_symbols"]["S1_test"]["cont_true_rows"], 1)

    def test_rejects_duplicate_window_symbol_arm_identity_in_basis_and_pipeline(
        self,
    ) -> None:
        basis_row = {
            "win": "w0",
            "sym": "BTC",
            "arm": "OFAT300_sc035",
            "cont": True,
            "ent": 16,
            "ex": 16,
            "pnl": 8.0,
            "fee": 3.0,
            "net": 5.0,
        }
        with self.assertRaisesRegex(ValueError, "duplicates"):
            scorer.score_basis_rows([basis_row, basis_row])
        with self.assertRaisesRegex(ValueError, "duplicates"):
            scorer.score_basis_rows([basis_row, {**basis_row, "win": " w0 "}])

        distinct_win_basis = scorer.score_basis_rows(
            [basis_row, {**basis_row, "win": "w1"}],
            min_basis_roundtrips=30,
        )
        agg = distinct_win_basis["strict_cont_only"]["arms"]["OFAT300_sc035"]
        self.assertEqual(agg["roundtrips"], 32)
        self.assertFalse(agg["thin_sample_warning"])

        maker_base = {
            "win": "w0",
            "sym": "BTC",
            "arm": "A0_base",
            "cont": True,
            "net": -8.0,
            "ntl": 100.0,
        }
        maker_alt = {
            "win": "w0",
            "sym": "BTC",
            "arm": "C1",
            "cont": True,
            "net": 1.0,
            "ntl": 110.0,
        }
        with self.assertRaisesRegex(ValueError, "duplicates"):
            scorer.score_pipeline_rows([maker_base, maker_alt, maker_alt])
        with self.assertRaisesRegex(ValueError, "duplicates"):
            scorer.score_pipeline_rows(
                [maker_base, maker_alt, {**maker_alt, "arm": " C1 "}]
            )

        distinct_sym_pipe = scorer.score_pipeline_rows(
            [maker_base, maker_alt, {**maker_alt, "sym": "ETH"}],
            baseline_arm="A0_base",
        )
        all_comp = next(
            c for c in distinct_sym_pipe["comparisons"] if c["scope"] == "ALL"
        )
        self.assertAlmostEqual(all_comp["arm_notional_usd"], 220.0, places=6)
        self.assertFalse(all_comp["comparable"])

    def test_normalizes_whitespace_padded_identity_labels_in_grouping_and_baseline(
        self,
    ) -> None:
        basis_w1 = {
            "win": "w1",
            "sym": "BTC",
            "arm": "OFAT300_sc035",
            "cont": True,
            "ent": 16,
            "ex": 16,
            "pnl": 8.0,
            "fee": 3.0,
            "net": 5.0,
        }
        basis_w2_padded = {
            **basis_w1,
            "win": " w2 ",
            "sym": " BTC ",
            "arm": " OFAT300_sc035 ",
        }
        pipe_base = {
            "win": "w1",
            "sym": "BTC",
            "arm": "A0_base",
            "cont": True,
            "net": -8.0,
            "ntl": 100.0,
        }
        pipe_alt = {
            **pipe_base,
            "win": " w2 ",
            "sym": " BTC ",
            "arm": " C1 ",
            "net": -3.0,
        }
        clean = scorer.score_payload(
            {
                "basis": [basis_w1, {**basis_w1, "win": "w2"}],
                "pipeline": [pipe_base, {**pipe_base, "win": "w2", "arm": "C1", "net": -3.0}],
            },
            baseline_arm="A0_base",
        )
        padded = scorer.score_payload(
            {
                "basis": [basis_w1, basis_w2_padded],
                "pipeline": [{**pipe_base, "arm": " A0_base "}, pipe_alt],
            },
            baseline_arm=" A0_base ",
        )
        self.assertEqual(padded, clean)
        self.assertEqual(
            padded["basis"]["strict_cont_only"]["arms"]["OFAT300_sc035"]["roundtrips"],
            32,
        )
        self.assertEqual(
            sorted(c["scope"] for c in padded["pipeline"]["comparisons"]),
            ["ALL", "BTC"],
        )
        with self.assertRaisesRegex(ValueError, "baseline_arm"):
            scorer.score_pipeline_rows([pipe_base], baseline_arm="   ")

    def test_requires_matching_window_and_symbol_cohort_before_notional_comparability(
        self,
    ) -> None:
        base_row = {
            "win": "w1",
            "sym": "BTC",
            "arm": " A0_base ",
            "cont": True,
            "net": -8.0,
            "ntl": 1000.0,
        }
        arm_row = {**base_row, "sym": " BTC ", "arm": "C1 ", "net": -3.0}

        # Disjoint dates on same market -> neither ALL nor BTC is comparable:
        disjoint_win = scorer.score_pipeline_rows(
            [base_row, {**arm_row, "win": "w2"}], baseline_arm=" A0_base "
        )
        by_scope_win = {c["scope"]: c for c in disjoint_win["comparisons"]}
        for scope in ("ALL", "BTC"):
            self.assertFalse(by_scope_win[scope]["comparable"])
            self.assertEqual(
                by_scope_win[scope]["verdict"], "not_comparable_cohort_mismatch"
            )
            self.assertAlmostEqual(by_scope_win[scope]["notional_ratio"], 1.0, places=6)
            self.assertIsNone(by_scope_win[scope]["unit_delta_bps"])
            self.assertIsNone(by_scope_win[scope]["unit_relative_improvement_frac"])

        # Disjoint markets on same date -> ALL fails cohort check:
        disjoint_mkt = scorer.score_pipeline_rows(
            [base_row, {**arm_row, "sym": "ETH"}], baseline_arm="A0_base"
        )
        all_mkt = next(c for c in disjoint_mkt["comparisons"] if c["scope"] == "ALL")
        self.assertFalse(all_mkt["comparable"])
        self.assertEqual(all_mkt["verdict"], "not_comparable_cohort_mismatch")
        self.assertIsNone(all_mkt["unit_delta_bps"])

        # Matched within BTC, mismatched across unshared ETH vs SOL at ALL scope:
        partial_overlap = scorer.score_pipeline_rows(
            [
                {**base_row, "ntl": 500.0},
                {**base_row, "sym": "ETH", "ntl": 500.0},
                {**arm_row, "ntl": 500.0},
                {**arm_row, "sym": "SOL", "ntl": 500.0},
            ],
            baseline_arm="A0_base",
        )
        by_scope_partial = {c["scope"]: c for c in partial_overlap["comparisons"]}
        self.assertFalse(by_scope_partial["ALL"]["comparable"])
        self.assertEqual(
            by_scope_partial["ALL"]["verdict"], "not_comparable_cohort_mismatch"
        )
        self.assertIsNone(by_scope_partial["ALL"]["unit_delta_bps"])
        self.assertTrue(by_scope_partial["BTC"]["comparable"])
        self.assertEqual(by_scope_partial["BTC"]["verdict"], "comparable")
        self.assertAlmostEqual(by_scope_partial["BTC"]["unit_delta_bps"], 100.0, places=6)

        # Matched cohort with diverged notional still reports notional divergence:
        diverged = scorer.score_pipeline_rows(
            [base_row, {**arm_row, "ntl": 300.0}], baseline_arm="A0_base"
        )
        all_div = next(c for c in diverged["comparisons"] if c["scope"] == "ALL")
        self.assertFalse(all_div["comparable"])
        self.assertEqual(all_div["verdict"], "not_comparable_notional_divergence")
        self.assertAlmostEqual(all_div["unit_delta_bps"], -20.0, places=6)


if __name__ == "__main__":
    unittest.main()
