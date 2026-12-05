#!/usr/bin/env python3
"""Unit tests for `scripts/quant_breaker_suite.py`."""

from __future__ import annotations

import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from _research_test_fixtures import attach_tape_binding  # noqa: E402
from quant_breaker_suite import BreakerThresholds, run_breaker_suite  # noqa: E402


def _healthy_payload() -> dict:
    return {
        "windows": [
            {
                "window_id": f"W{i + 1:02d}",
                "portfolio_net_cash_usd": 12.0 if i % 4 != 3 else -4.0,
                "portfolio_traded_notional_usd": 20_000.0,
                "max_portfolio_drawdown_usd": 15.0,
                "symbols": [
                    {"symbol": "AAPL", "report": {"net_cash_usd": 3.0 if i % 4 != 3 else -1.0}},
                    {"symbol": "MSFT", "report": {"net_cash_usd": 3.0 if i % 4 != 3 else -1.0}},
                    {"symbol": "NVDA", "report": {"net_cash_usd": 3.0 if i % 4 != 3 else -1.0}},
                    {"symbol": "AMZN", "report": {"net_cash_usd": 3.0 if i % 4 != 3 else -1.0}},
                ],
            }
            for i in range(8)
        ],
        "param_neighborhood": [
            {"param": "half_life", "perturbation_pct": -20, "net_cash_usd": 52.0},
            {"param": "half_life", "perturbation_pct": -10, "net_cash_usd": 58.0},
            {"param": "half_life", "perturbation_pct": 10, "net_cash_usd": 61.0},
            {"param": "half_life", "perturbation_pct": 20, "net_cash_usd": 50.0},
        ],
        "latency_cohorts": {
            "10/310": {"net_cash_usd": 64.0, "latency_ms": 10.0, "single_leg_orphans": 1, "entries_filled": 200},
            "310/310_feed250": {
                "net_cash_usd": 48.0,
                "latency_ms": 310.0,
                "single_leg_orphans": 3,
                "entries_filled": 200,
            },
        },
    }


class QuantBreakerSuiteTest(unittest.TestCase):
    def test_healthy_diversified_strategy_survives_all_five_attacks_deterministically(self) -> None:
        payload = _healthy_payload()
        r1 = run_breaker_suite(payload)
        r2 = run_breaker_suite(payload)
        self.assertEqual(r1, r2)
        self.assertEqual(r1["verdict"], "SURVIVED")
        self.assertEqual(r1["killed_attacks"], [])
        self.assertEqual(r1["not_evaluated_attacks"], [])
        self.assertEqual(r1["summary"]["attacks_passed"], 5)
        self.assertEqual(r1["counterexamples"], [])
        a4 = r1["attacks"]["attack_4_cost_sweep"]["metrics"]
        # Total net = 6 * 12 + 2 * (-4) = 64.0 on 160,000 notional -> 4.0 bps breakeven
        self.assertAlmostEqual(a4["breakeven_extra_bps"], 4.0, places=9)
        self.assertEqual([s["extra_bps"] for s in a4["sweep"]], [0.0, 0.25, 0.50, 1.00])

    def test_attack1_loso_kills_nvda_concentration(self) -> None:
        payload = _healthy_payload()
        for w in payload["windows"]:
            w["symbols"] = [
                {"symbol": "NVDA", "report": {"net_cash_usd": 9.8}},
                {"symbol": "AAPL", "report": {"net_cash_usd": 0.2}},
                {"symbol": "MSFT", "report": {"net_cash_usd": -2.0}},
            ]
            w["portfolio_net_cash_usd"] = 8.0
        res = run_breaker_suite(payload)
        self.assertEqual(res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_1_loso", res["killed_attacks"])
        a1 = res["attacks"]["attack_1_loso"]
        self.assertEqual(a1["metrics"]["ex_top1_label"], "Ex-NVDA")
        self.assertLess(a1["metrics"]["ex_top1_net_usd"], 0.0)
        self.assertTrue(any(c.get("label") == "Ex-NVDA" for c in res["counterexamples"]))

    def test_attack2_param_neighborhood_cliff_kills(self) -> None:
        payload = _healthy_payload()
        payload["param_neighborhood"] = [
            {"param": "z_entry", "perturbation_pct": -20, "net_cash_usd": -12.0},
            {"param": "z_entry", "perturbation_pct": -10, "net_cash_usd": -3.0},
            {"param": "z_entry", "perturbation_pct": 10, "net_cash_usd": 55.0},
            {"param": "z_entry", "perturbation_pct": 20, "net_cash_usd": 10.0},
        ]
        res = run_breaker_suite(payload)
        self.assertEqual(res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_2_param_neighborhood", res["killed_attacks"])
        a2 = res["attacks"]["attack_2_param_neighborhood"]
        self.assertAlmostEqual(a2["metrics"]["survival_fraction"], 0.5)
        self.assertEqual(len(a2["counterexamples"]), 2)

    def test_attack3_worst_window_and_drawdown_kills(self) -> None:
        payload = _healthy_payload()
        payload["windows"][4]["portfolio_net_cash_usd"] = -140.0
        res = run_breaker_suite(payload)
        self.assertEqual(res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_3_worst_window", res["killed_attacks"])
        a3 = res["attacks"]["attack_3_worst_window"]
        self.assertEqual(a3["metrics"]["worst_window_id"], "W05")
        self.assertAlmostEqual(a3["metrics"]["worst_window_net_usd"], -140.0)
        self.assertTrue(any(c["type"] == "worst_window_loss_breach" for c in a3["counterexamples"]))

    def test_attack4_cost_breakeven_below_floor_kills(self) -> None:
        payload = _healthy_payload()
        # Total net = 64.0; increase notional to 4_000_000 -> breakeven = 0.16 bp < 0.25 bp
        for w in payload["windows"]:
            w["portfolio_traded_notional_usd"] = 500_000.0
        res = run_breaker_suite(payload)
        self.assertEqual(res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_4_cost_sweep", res["killed_attacks"])
        a4 = res["attacks"]["attack_4_cost_sweep"]
        self.assertAlmostEqual(a4["metrics"]["breakeven_extra_bps"], 0.16, places=6)
        self.assertFalse(a4["metrics"]["sweep"][1]["positive"])  # +0.25 bp is negative

    def test_attack5_latency_degradation_and_orphan_jump_kills(self) -> None:
        payload = _healthy_payload()
        payload["latency_cohorts"]["310/310_feed250"] = {
            "net_cash_usd": 10.0,
            "latency_ms": 310.0,
            "single_leg_orphans": 25,
            "entries_filled": 200,
        }
        res = run_breaker_suite(payload)
        self.assertEqual(res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_5_latency_degradation", res["killed_attacks"])
        types = {c["type"] for c in res["attacks"]["attack_5_latency_degradation"]["counterexamples"]}
        self.assertIn("latency_degradation_cliff", types)
        self.assertIn("orphan_rate_jump_breach", types)

    def test_attack5_evaluates_all_stressed_cohorts_including_450ms(self) -> None:
        payload = _healthy_payload()
        payload["latency_cohorts"] = {
            "baseline": {"label": "200ms", "latency_ms": 200.0, "net_cash_usd": 31.97},
            "degraded": {"label": "300ms", "latency_ms": 300.0, "net_cash_usd": 27.64},
            "stress_450ms": {"label": "450ms", "latency_ms": 450.0, "net_cash_usd": 20.85},
        }
        ok_res = run_breaker_suite(payload)
        self.assertEqual(ok_res["verdict"], "SURVIVED")
        a5_ok = ok_res["attacks"]["attack_5_latency_degradation"]["metrics"]
        self.assertEqual(a5_ok["evaluated_cohorts"], ["300ms", "450ms"])
        self.assertEqual(a5_ok["worst_cohort_label"], "450ms")

        payload_bad = _healthy_payload()
        payload_bad["latency_cohorts"] = {
            "baseline": {"label": "200ms", "latency_ms": 200.0, "net_cash_usd": 11.41},
            "degraded": {"label": "300ms", "latency_ms": 300.0, "net_cash_usd": 4.81},
            "stress_450ms": {"label": "450ms", "latency_ms": 450.0, "net_cash_usd": -0.35},
        }
        bad_res = run_breaker_suite(payload_bad)
        self.assertEqual(bad_res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_5_latency_degradation", bad_res["killed_attacks"])
        a5_bad = bad_res["attacks"]["attack_5_latency_degradation"]
        self.assertTrue(any(cx.get("cohort_label") == "450ms" for cx in a5_bad["counterexamples"]))
        self.assertEqual(a5_bad["metrics"]["worst_cohort_label"], "450ms")

    def test_attack5_list_reports_worst_net_and_attributes_orphan_breach_to_its_arm(self) -> None:
        payload = _healthy_payload()
        payload["latency_cohorts"] = [
            {"label": "worst_net", "net_cash_usd": 60.0, "orphan_rate": 0.01},
            {"label": "degraded", "net_cash_usd": 85.0, "orphan_rate": 0.02},
            {"label": "baseline", "net_cash_usd": 100.0, "orphan_rate": 0.01},
            {"label": "orphan_stress", "net_cash_usd": 90.0, "orphan_rate": 0.20},
        ]

        result = run_breaker_suite(payload)
        attack = result["attacks"]["attack_5_latency_degradation"]
        self.assertEqual(result["verdict"], "BREAKER_KILLED")
        self.assertEqual(
            [(item["type"], item["cohort_label"]) for item in attack["counterexamples"]],
            [("orphan_rate_jump_breach", "orphan_stress")],
        )
        metrics = attack["metrics"]
        self.assertEqual(metrics["baseline_label"], "baseline")
        self.assertEqual(metrics["degraded_label"], "degraded")
        self.assertEqual(metrics["degraded_net_usd"], 85.0)
        self.assertEqual(metrics["worst_cohort_label"], "worst_net")
        self.assertEqual(metrics["worst_net_usd"], 60.0)
        self.assertCountEqual(metrics["evaluated_cohorts"], ["degraded", "worst_net", "orphan_stress"])

    def test_track03_rows_and_strict_mode_on_missing_cohorts(self) -> None:
        t3 = {
            "rows": [
                {
                    "win": "w01",
                    "symbol": "AAPL",
                    "arm": "S4",
                    "mtm_net_usd": 5.0,
                    "target_executed_fill_notional_usd": 10000.0,
                },
                {
                    "win": "w01",
                    "symbol": "META",
                    "arm": "S4",
                    "mtm_net_usd": 5.0,
                    "target_executed_fill_notional_usd": 10000.0,
                },
                {
                    "win": "w01",
                    "symbol": "MSFT",
                    "arm": "S4",
                    "mtm_net_usd": 5.0,
                    "target_executed_fill_notional_usd": 10000.0,
                },
                {
                    "win": "w02",
                    "symbol": "AAPL",
                    "arm": "S4",
                    "mtm_net_usd": 4.0,
                    "target_executed_fill_notional_usd": 10000.0,
                },
                {
                    "win": "w02",
                    "symbol": "META",
                    "arm": "S4",
                    "mtm_net_usd": 4.0,
                    "target_executed_fill_notional_usd": 10000.0,
                },
                {
                    "win": "w02",
                    "symbol": "MSFT",
                    "arm": "S4",
                    "mtm_net_usd": 4.0,
                    "target_executed_fill_notional_usd": 10000.0,
                },
            ]
        }
        non_strict = run_breaker_suite(t3, thresholds=BreakerThresholds(strict=False))
        self.assertEqual(non_strict["verdict"], "SURVIVED")
        self.assertEqual(
            set(non_strict["not_evaluated_attacks"]),
            {"attack_2_param_neighborhood", "attack_5_latency_degradation"},
        )
        strict_res = run_breaker_suite(t3, thresholds=BreakerThresholds(strict=True))
        self.assertEqual(strict_res["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_2_param_neighborhood", strict_res["killed_attacks"])
        self.assertIn("attack_5_latency_degradation", strict_res["killed_attacks"])

    def test_cli_outputs_json_and_exit_codes(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inp = root / "suite.json"
            out = root / "breaker_report.json"
            inp.write_text(json.dumps(attach_tape_binding(_healthy_payload())), encoding="utf-8")

            proc_ok = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "quant_breaker_suite.py"),
                    "--input",
                    str(inp),
                    "--output",
                    str(out),
                    "--strict",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_ok.returncode, 0, msg=proc_ok.stderr)
            report = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(report["verdict"], "SURVIVED")

            bad = _healthy_payload()
            bad["latency_cohorts"]["310/310_feed250"]["net_cash_usd"] = -5.0
            attach_tape_binding(bad)
            bad_inp = root / "bad.json"
            bad_inp.write_text(json.dumps(bad), encoding="utf-8")
            proc_kill = subprocess.run(
                [sys.executable, str(SCRIPT_DIR / "quant_breaker_suite.py"), "--input", str(bad_inp), "--strict"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_kill.returncode, 1)
            self.assertEqual(json.loads(proc_kill.stdout)["verdict"], "BREAKER_KILLED")

    def test_strict_cli_rejects_different_windows_and_swapped_pair_tapes(self) -> None:
        payload = attach_tape_binding(_healthy_payload())
        for row in payload["windows"]:
            row["tape_sha256"] = {"pair-a": row["tape_sha256"], "pair-b": "b" * 64}
        for report in [*payload["param_neighborhood"], *payload["latency_cohorts"].values()]:
            for row, center in zip(report["windows"], payload["windows"], strict=True):
                row["tape_sha256"] = dict(center["tape_sha256"])
        neighbors = payload.pop("param_neighborhood")
        stressed = payload.pop("latency_cohorts")["310/310_feed250"]
        stressed["windows"].reverse()
        with TemporaryDirectory() as tmp:
            center, grid, stress = (Path(tmp) / f"{label}.json" for label in ("center", "grid", "stress"))
            args = [sys.executable, str(SCRIPT_DIR / "quant_breaker_suite.py"), "--strict", "--input", str(center),
                    "--param-grid", str(grid), "--degraded", str(stress)]

            def evaluate():
                for path, data in ((center, payload), (grid, {"neighbors": neighbors}), (stress, stressed)):
                    path.write_text(json.dumps(data), encoding="utf-8")
                result = subprocess.run(args, capture_output=True, text=True, check=False)
                return result.returncode, json.loads(result.stdout)

            code, report = evaluate()
            self.assertEqual(code, 0)
            self.assertEqual(report["attacks"]["attack_5_latency_degradation"]["metrics"]["net_drop_pct"], 25.0)
            stressed["windows"][0]["window_id"] = "synthetic-extra-window"
            row = neighbors[0]["windows"][0]
            tapes = row["tape_sha256"]
            tapes["pair-a"], tapes["pair-b"] = tapes["pair-b"], tapes["pair-a"]
            code, report = evaluate()
            self.assertEqual(code, 1)
            errors = {item["attack"]: item for item in report["counterexamples"]}
            self.assertEqual(errors["attack_2_param_neighborhood"]["issue"], "tape_sha256_mismatch")
            self.assertEqual(errors["attack_5_latency_degradation"]["issue"], "window_id_set_mismatch")

    def test_strict_rejects_missing_or_duplicate_identifiers_and_substituted_baseline(self) -> None:
        for mutation, expected in (
            (lambda rows: rows[0].pop("tape_sha256"), "missing_or_invalid_tape_sha256"),
            (lambda rows: rows.append(rows[0]), "duplicate_window_id"),
            (lambda rows: rows[0].update(net_cash_usd=99.0), "center_window_net_mismatch"),
        ):
            with self.subTest(expected=expected):
                payload = attach_tape_binding(_healthy_payload())
                mutation(payload["latency_cohorts"]["10/310"]["windows"])
                report = run_breaker_suite(payload, thresholds=BreakerThresholds(strict=True))
                attack = report["attacks"]["attack_5_latency_degradation"]
                self.assertEqual(attack["status"], "BREAKER_KILLED")
                self.assertEqual(attack["counterexamples"][0]["issue"], expected)
                self.assertEqual(run_breaker_suite(payload)["verdict"], "SURVIVED")

    def test_nested_v5b_suites_and_zero_evaluated_fail_closed(self) -> None:
        empty_res = run_breaker_suite({}, thresholds=BreakerThresholds(strict=False))
        self.assertEqual(empty_res["verdict"], "BREAKER_KILLED")
        self.assertEqual(empty_res["summary"]["attacks_passed"], 0)
        self.assertIn("zero_attacks_evaluated", {c.get("reason") for c in empty_res["counterexamples"]})

        nested_v5b = {
            "suites": {
                "canary_combined_cap1000": {
                    "sequential_10_310": {
                        "windows": 5,
                        "traded_notional_usd": 120_000.0,
                        "max_window_drawdown_usd": 4.0,
                        "total_entries_filled": 200,
                        "total_single_leg_orphans": 1,
                        "by_window_eq_usd": {"w35": 2.0, "w36": 2.5, "w37": 2.0, "w38": 3.0, "w39": 2.5},
                        "by_symbol": {
                            "trade_xyz_x_lighter:MU": {"symbol": "MU", "net_eq_usd": 4.0},
                            "trade_xyz_x_lighter:NVDA": {"symbol": "NVDA", "net_eq_usd": 4.0},
                            "trade_xyz_x_lighter:AAPL": {"symbol": "AAPL", "net_eq_usd": 4.0},
                        },
                    },
                    "sequential_310_310_feed250": {
                        "windows": 5,
                        "traded_notional_usd": 120_000.0,
                        "max_window_drawdown_usd": 5.0,
                        "total_entries_filled": 200,
                        "total_single_leg_orphans": 2,
                        "by_window_eq_usd": {"w35": 1.5, "w36": 2.0, "w37": 1.8, "w38": 2.5, "w39": 2.2},
                        "by_symbol": {
                            "trade_xyz_x_lighter:MU": {"symbol": "MU", "net_eq_usd": 3.4},
                            "trade_xyz_x_lighter:NVDA": {"symbol": "NVDA", "net_eq_usd": 3.3},
                            "trade_xyz_x_lighter:AAPL": {"symbol": "AAPL", "net_eq_usd": 3.3},
                        },
                    },
                }
            }
        }
        res = run_breaker_suite(
            nested_v5b,
            suite="canary_combined_cap1000",
            arm="sequential_310_310_feed250",
            thresholds=BreakerThresholds(initial_capital_usd=1000.0, strict=False),
        )
        self.assertEqual(res["verdict"], "SURVIVED")
        self.assertEqual(res["summary"]["windows"], 5)
        self.assertEqual(res["summary"]["symbols"], 3)
        self.assertEqual(res["summary"]["attacks_passed"], 4)
        self.assertEqual(res["not_evaluated_attacks"], ["attack_2_param_neighborhood"])
        self.assertAlmostEqual(res["summary"]["total_net_usd"], 10.0)

    def test_track01_and_track03_report_adapters(self) -> None:
        t1_payload = {
            "schema": "track1_directional_w35_w39_oos_v1",
            "results": {
                "arm_loss": {
                    "aggregate": {"total_vol_usd": 100_000.0, "max_dd_0_0_usd": 40.0},
                    "by_window": {
                        "w35": {"mtm_incl_residual_net_0_0_usd": -10.0},
                        "w36": {"mtm_incl_residual_net_0_0_usd": -8.0},
                        "w37": {"mtm_incl_residual_net_0_0_usd": -6.0},
                    },
                }
            },
        }
        r1 = run_breaker_suite(t1_payload, arm="arm_loss", thresholds=BreakerThresholds(strict=False))
        self.assertEqual(r1["verdict"], "BREAKER_KILLED")
        self.assertEqual(r1["summary"]["windows"], 3)
        self.assertAlmostEqual(r1["summary"]["total_traded_notional_usd"], 100_000.0)
        self.assertIn("attack_3_worst_window", r1["killed_attacks"])
        self.assertIn("attack_4_cost_sweep", r1["killed_attacks"])

        t3_payload = {
            "schema": "wp_r_g4_audit_redesign_v1",
            "wp_r2_redesign": {
                "canary_45_60": {
                    "holdout": {"windows": 5, "ntl": 2_000_000.0, "net": -32.0},
                }
            },
        }
        r3 = run_breaker_suite(
            t3_payload,
            suite="wp_r2_redesign",
            arm="canary_45_60",
            thresholds=BreakerThresholds(strict=False),
        )
        self.assertEqual(r3["verdict"], "BREAKER_KILLED")
        self.assertAlmostEqual(r3["summary"]["total_net_usd"], -32.0)
        self.assertAlmostEqual(r3["summary"]["total_traded_notional_usd"], 2_000_000.0)

    def test_selection_dev_never_shadowed_by_holdout_and_sub_10h_kills(self) -> None:
        dual_split = {
            "schema": "wp_r_g4_audit_redesign_v1",
            "wp_r2_redesign": {
                "canary_45_60": {
                    "selection_dev": {"windows": 4, "ntl": 500_000.0, "net": -20.0},
                    "holdout": {"windows": 4, "ntl": 500_000.0, "net": 100.0},
                }
            },
        }
        sel_res = run_breaker_suite(
            dual_split,
            suite="wp_r2_redesign",
            arm="canary_45_60",
            split_role="selection_dev",
            thresholds=BreakerThresholds(strict=False),
        )
        self.assertEqual(sel_res["verdict"], "BREAKER_KILLED")
        self.assertAlmostEqual(sel_res["summary"]["total_net_usd"], -20.0)

        short_portfolio = {
            "symbol_count": 3,
            "full_10h_symbol_count": 0,
            "portfolio_net_cash_usd": 12.0,
            "portfolio_traded_notional_usd": 40_000.0,
            "symbols": [
                {
                    "symbol": f"SYM{i}",
                    "report": {
                        "net_cash_usd": 4.0,
                        "traded_notional_usd": 13_333.0,
                        "eval_duration_ms": 9_000,
                        "is_full_10h_continuous": False,
                    },
                }
                for i in range(3)
            ],
        }
        res_short = run_breaker_suite(short_portfolio, thresholds=BreakerThresholds(strict=False))
        self.assertEqual(res_short["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_3_worst_window", res_short["killed_attacks"])
        self.assertFalse(res_short["coverage_sufficient_10h"])

    def test_timestamp_span_coverage_and_explicit_latency_cohort_validation(self) -> None:
        from quant_breaker_suite import _extract_latency_pair, assess_ten_hour_coverage

        cov = assess_ten_hour_coverage(
            {"first_frame_ms": 1_000, "last_frame_ms": 1_001_000, "active_secs": 1_000},
            {},
        )
        self.assertFalse(cov["coverage_sufficient_10h"])
        self.assertGreaterEqual(len(cov["incomplete_reasons"]), 2)

        b, d = _extract_latency_pair(
            {
                "baseline": {"terminal_net_equity_delta_usd": 12.0},
                "degraded": {"terminal_net_equity_delta_usd": 9.0},
            },
            fallback_baseline_net=None,
        )
        self.assertIsNotNone(b)
        self.assertIsNotNone(d)
        assert b is not None and d is not None
        self.assertAlmostEqual(b["net_cash_usd"], 12.0)
        self.assertAlmostEqual(d["net_cash_usd"], 9.0)

        b_none, d_none = _extract_latency_pair(
            {"baseline": {}, "degraded": {"net_cash_usd": 5.0}},
            fallback_baseline_net=None,
        )
        self.assertIsNone(b_none)
        self.assertIsNone(d_none)

    def test_coverage_follows_selected_split_and_by_window_observations(self) -> None:
        from quant_breaker_suite import assess_ten_hour_coverage

        payload = {
            "duration_hours": 10, "selection_dev": {"by_window": {
                "short": {"duration_hours": 1}, "full": {"duration_hours": 10},
            }},
            "holdout": {"duration_hours": 10},
        }
        cov = assess_ten_hour_coverage(payload, payload, split_role="selection_dev")
        self.assertFalse(cov["coverage_sufficient_10h"])
        self.assertTrue(any("window:short:" in reason for reason in cov["incomplete_reasons"]))

    def test_partial_symbol_timestamps_do_not_certify_portfolio_window(self) -> None:
        from quant_breaker_suite import assess_ten_hour_coverage

        slots_only = [{"window_id": "one", "verified_hourly_slots": 10}]
        self.assertIsNone(assess_ten_hour_coverage(slots_only, slots_only)["coverage_sufficient_10h"])
        w = {"duration_hours": 10, "symbols": [
            {"symbol": "A", "start_ms": 0, "end_ms": 36_000_000, "max_gap_ms": 100},
            {"symbol": "B", "duration_hours": 10},
        ]}
        result = assess_ten_hour_coverage([w], [w])
        self.assertIsNone(result["coverage_sufficient_10h"])
        self.assertTrue(any("partial_symbol_intervals" in r for r in result["unverified_reasons"]))

    def test_ten_hour_coverage_rejects_partial_windows_short_intersection_and_endpoints_only(self) -> None:
        from quant_breaker_suite import assess_ten_hour_coverage

        # 1. Six windows where only W01 reports 10h and W02..W06 omit duration -> unverified (never True).
        partial_wins = [
            {"window_id": "W01", "net_cash_usd": 4.0, "eval_duration_ms": 36_000_000},
            *[
                {"window_id": f"W{i:02d}", "net_cash_usd": 4.0}
                for i in range(2, 7)
            ],
        ]
        cov_partial = assess_ten_hour_coverage({"windows": partial_wins}, {}, partial_wins)
        self.assertIsNone(cov_partial["coverage_sufficient_10h"])
        self.assertEqual(cov_partial["missing_duration_windows"], ["W02", "W03", "W04", "W05", "W06"])

        # 2. Each symbol independently spans 10h, but their common intersection is < 10h -> False + KILLED.
        staggered_payload = {
            "windows": [
                {
                    "window_id": f"W{i + 1:02d}",
                    "net_cash_usd": 6.0,
                    "traded_notional_usd": 20_000.0,
                    "symbols": [
                        {
                            "symbol": "SYM_A",
                            "report": {
                                "net_cash_usd": 2.0,
                                "first_frame_ms": 1_000,
                                "last_frame_ms": 36_001_000,
                                "max_gap_ms": 1_000,
                            },
                        },
                        {
                            "symbol": "SYM_B",
                            "report": {
                                "net_cash_usd": 2.0,
                                "first_frame_ms": 1_500,
                                "last_frame_ms": 36_001_500,
                                "max_gap_ms": 1_000,
                            },
                        },
                        {
                            "symbol": "SYM_C",
                            "report": {
                                "net_cash_usd": 2.0,
                                "first_frame_ms": 1_000,
                                "last_frame_ms": 36_001_000,
                                "max_gap_ms": 1_000,
                            },
                        },
                    ],
                }
                for i in range(6)
            ],
        }
        cov_stag = assess_ten_hour_coverage(staggered_payload, {}, staggered_payload["windows"])
        self.assertFalse(cov_stag["coverage_sufficient_10h"])
        self.assertEqual(cov_stag["common_intersection_min_ms"], 35_999_500.0)
        res_stag = run_breaker_suite(staggered_payload, thresholds=BreakerThresholds(strict=False))
        self.assertEqual(res_stag["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_3_worst_window", res_stag["killed_attacks"])

        # 3. Endpoints-only 10h without continuity/gap proof -> None; oversized gap or unverified drain -> False;
        # endpoints with bounded gap + verified drain -> True.
        cov_end_only = assess_ten_hour_coverage(
            {"first_frame_ms": 0, "last_frame_ms": 36_000_000},
            {},
        )
        self.assertIsNone(cov_end_only["coverage_sufficient_10h"])
        self.assertIn(
            "payload:endpoints_only_span_without_continuity_proof",
            cov_end_only["unverified_reasons"],
        )

        cov_big_gap = assess_ten_hour_coverage(
            {"first_frame_ms": 0, "last_frame_ms": 36_000_000, "max_gap_ms": 180_000},
            {},
        )
        self.assertFalse(cov_big_gap["coverage_sufficient_10h"])

        cov_bad_drain = assess_ten_hour_coverage(
            {"eval_duration_ms": 36_000_000, "terminal_drain_verified": False},
            {},
        )
        self.assertFalse(cov_bad_drain["coverage_sufficient_10h"])

        cov_ok = assess_ten_hour_coverage(
            {
                "first_frame_ms": 0,
                "last_frame_ms": 36_000_000,
                "max_gap_ms": 1_000,
                "terminal_drain_verified": True,
            },
            {},
        )
        self.assertTrue(cov_ok["coverage_sufficient_10h"])

        # 4. Strict research admission counterexamples:
        #    (a) 6 distinct IDs sharing the same 10h interval -> rejected for window overlap
        base_syms = {"A": 2.0, "B": 2.0, "C": 2.0}
        same_interval_payload = {
            "symbol_nets": base_syms,
            "traded_notional_usd": 120_000.0,
            "windows": [
                {
                    "window_id": f"W{i + 1:02d}",
                    "net_cash_usd": 6.0,
                    "traded_notional_usd": 20_000.0,
                    "first_frame_ms": 1_000,
                    "last_frame_ms": 36_001_000,
                    "max_gap_ms": 100,
                }
                for i in range(6)
            ],
        }
        cov_dup = assess_ten_hour_coverage(same_interval_payload, {}, same_interval_payload["windows"])
        self.assertFalse(cov_dup["coverage_sufficient_10h"])
        self.assertTrue(any("window_overlap:" in r for r in cov_dup["incomplete_reasons"]))
        res_dup = run_breaker_suite(same_interval_payload, thresholds=BreakerThresholds(strict=False))
        self.assertEqual(res_dup["verdict"], "BREAKER_KILLED")

        #    (b) 1 complete 10h dict window + 5 bare numeric PnL windows -> unverified coverage (None)
        bare_num_payload = {
            "symbol_nets": base_syms,
            "traded_notional_usd": 120_000.0,
            "windows": [
                {
                    "window_id": "W01",
                    "net_cash_usd": 6.0,
                    "traded_notional_usd": 20_000.0,
                    "first_frame_ms": 0,
                    "last_frame_ms": 36_000_000,
                    "max_gap_ms": 100,
                },
                6.0,
                6.0,
                6.0,
                6.0,
                6.0,
            ],
        }
        cov_bare = assess_ten_hour_coverage(bare_num_payload, {}, bare_num_payload["windows"])
        self.assertIsNone(cov_bare["coverage_sufficient_10h"])
        self.assertEqual(len(cov_bare["missing_duration_windows"]), 5)

        #    (c) 6 disjoint complete 10h windows with 1h active_quoting_secs -> coverage_sufficient_10h=True
        sparse_quote_payload = {
            "symbol_nets": base_syms,
            "traded_notional_usd": 120_000.0,
            "windows": [
                {
                    "window_id": f"W{i + 1:02d}",
                    "net_cash_usd": 6.0,
                    "traded_notional_usd": 20_000.0,
                    "first_frame_ms": i * 36_000_000,
                    "last_frame_ms": (i + 1) * 36_000_000,
                    "max_gap_ms": 100,
                    "active_quoting_secs": 3600.0,
                }
                for i in range(6)
            ],
        }
        cov_sparse = assess_ten_hour_coverage(sparse_quote_payload, {}, sparse_quote_payload["windows"])
        self.assertTrue(cov_sparse["coverage_sufficient_10h"])
        res_sparse = run_breaker_suite(sparse_quote_payload, thresholds=BreakerThresholds(strict=False))
        self.assertEqual(res_sparse["verdict"], "SURVIVED")

        # 4. Repeating the exact same 10h window dict 6 times (duplicate payload & id) MUST fail closed.
        repeated_win = {
            "window_id": "W01",
            "net_cash_usd": 6.0,
            "traded_notional_usd": 20_000.0,
            "duration_hours": 10.0,
        }
        rep_payload = {
            "symbol_nets": base_syms,
            "traded_notional_usd": 120_000.0,
            "windows": [dict(repeated_win) for _ in range(6)],
        }
        cov_rep = assess_ten_hour_coverage(rep_payload, {}, rep_payload["windows"])
        self.assertFalse(cov_rep["coverage_sufficient_10h"])
        self.assertTrue(
            any(r.startswith("duplicate_window_") for r in cov_rep["incomplete_reasons"]),
            f"expected duplicate window rejection, got {cov_rep}",
        )
        res_rep = run_breaker_suite(rep_payload, thresholds=BreakerThresholds(strict=True))
        self.assertEqual(res_rep["verdict"], "BREAKER_KILLED")

        # 5. Disjoint declared decision window vs book interval (intersection < 10h) MUST fail closed.
        disjoint_payload = {
            "symbol_nets": base_syms,
            "traded_notional_usd": 20_000.0,
            "windows": [
                {
                    "window_id": "W01",
                    "net_cash_usd": 6.0,
                    "declared_start_ms": 0,
                    "declared_end_ms": 36_000_000,
                    "first_frame_ms": 100_000_000,
                    "last_frame_ms": 136_000_000,
                    "max_gap_ms": 100,
                }
            ],
        }
        cov_disjoint = assess_ten_hour_coverage(disjoint_payload, {}, disjoint_payload["windows"])
        self.assertFalse(cov_disjoint["coverage_sufficient_10h"])
        self.assertTrue(
            any("interval_intersection_ms=" in r for r in cov_disjoint["incomplete_reasons"]),
            f"expected intersection failure, got {cov_disjoint}",
        )

    def test_track02_realized_funding_attribution_and_unverified_slots_gating(self) -> None:
        from quant_breaker_suite import extract_funding_aware_net

        # 1. Basis +$2 with -$5 realized funding -> -$3 net across LOSO, worst-window, cost sweep, & Attack 5.
        def _t2_win(idx: int, basis_net: float, fund_net: float, unverified: int = 0) -> dict:
            per_sym = basis_net / 3.0
            per_fund = fund_net / 3.0
            syms = [
                {
                    "symbol": sym,
                    "report": {
                        "net_cash_usd": per_sym,
                        "traded_notional_usd": 10_000.0,
                        "funding_attribution": {
                            "realized_funding_net_usd": per_fund,
                            "net_cash_with_realized_funding_usd": per_sym + per_fund,
                            "unverified_settlement_slots": unverified if sym == "ETH" else 0,
                        },
                    },
                }
                for sym in ("ETH", "SOL", "BTC")
            ]
            return {
                "window_id": f"W{idx:02d}",
                "tape_sha256": f"{idx:064x}",
                "net_cash_usd": basis_net,
                "traded_notional_usd": 30_000.0,
                "first_frame_ms": idx * 36_000_000,
                "last_frame_ms": (idx + 1) * 36_000_000,
                "max_gap_ms": 1_000,
                "terminal_drain_verified": True,
                "portfolio_realized_funding_net_usd": fund_net,
                "portfolio_net_cash_with_realized_funding_usd": basis_net + fund_net,
                "portfolio_unverified_settlement_slots": unverified,
                "symbols": syms,
            }

        neg_payload = {
            "windows": [_t2_win(i, 2.0, -5.0) for i in range(1, 7)],
            "latency_cohorts": {
                "baseline": {"windows": [_t2_win(i, 2.0, -5.0) for i in range(1, 7)]},
                "degraded": {"windows": [_t2_win(i, 1.8, -5.0) for i in range(1, 7)]},
            },
            "param_neighborhood": [
                {"label": "nb1", "net_cash_usd": -18.0},
                {"label": "nb2", "net_cash_usd": -18.0},
            ],
        }
        res_neg = run_breaker_suite(neg_payload, thresholds=BreakerThresholds(strict=True))
        self.assertEqual(res_neg["verdict"], "BREAKER_KILLED")
        self.assertAlmostEqual(res_neg["summary"]["total_net_usd"], -18.0, places=6)
        self.assertAlmostEqual(res_neg["attacks"]["attack_4_cost_sweep"]["metrics"]["total_net_usd"], -18.0, places=6)
        self.assertAlmostEqual(
            res_neg["attacks"]["attack_5_latency_degradation"]["metrics"]["baseline_net_usd"],
            -18.0,
            places=6,
        )
        self.assertTrue(res_neg["summary"]["funding_evidence_complete"])

        # 2. Positive funding (+$3 on top of +$2 basis): conservative mode takes min=$2, carry mode takes $5.
        pos_win = _t2_win(1, 2.0, 3.0)
        val_cons = extract_funding_aware_net(pos_win, ("net_cash_usd",), carry_mode=False)
        assert val_cons is not None
        self.assertAlmostEqual(val_cons, 2.0, places=6)
        val_carry = extract_funding_aware_net(pos_win, ("net_cash_usd",), carry_mode=True)
        assert val_carry is not None
        self.assertAlmostEqual(val_carry, 5.0, places=6)

        # 3. Unverified settlement slots kill strict Attack 3 & mark funding_evidence_complete=False.
        unverified_payload = {
            "windows": [_t2_win(i, 6.0, 0.0, unverified=(1 if i == 1 else 0)) for i in range(1, 7)],
            "param_neighborhood": [{"label": "nb1", "net_cash_usd": 36.0}, {"label": "nb2", "net_cash_usd": 36.0}],
            "latency_cohorts": {"baseline": {"net_cash_usd": 36.0}, "degraded": {"net_cash_usd": 34.0}},
        }
        res_unv = run_breaker_suite(unverified_payload, thresholds=BreakerThresholds(strict=True))
        self.assertEqual(res_unv["verdict"], "BREAKER_KILLED")
        self.assertIn("attack_3_worst_window", res_unv["killed_attacks"])
        self.assertFalse(res_unv["summary"]["funding_evidence_complete"])
        self.assertEqual(res_unv["summary"]["unverified_settlement_slots"], 1)
        self.assertTrue(
            any(ce.get("type") == "unverified_funding_settlement_slots" for ce in res_unv["counterexamples"])
        )

    def test_required_funding_rejects_native_portfolio_zero_with_unaudited_child(self) -> None:
        from quant_breaker_suite import _inspect_funding_evidence

        flat = dict.fromkeys(
            ("traded_notional_usd", "peak_gross_notional_usd", "terminal_inv_primary", "terminal_inv_hedge"), 0.0
        )
        known = {"funding_attribution": {"unverified_settlement_slots": 0}}
        traded = {**flat, "traded_notional_usd": 10.0, "peak_gross_notional_usd": 5.0}
        def inspect(children, **kw):
            native = {"portfolio_unverified_settlement_slots": 0, "symbols": [{"report": c} for c in children], **kw}
            return _inspect_funding_evidence({"windows": [native]}, required=True)["funding_evidence_complete"]

        # Native CLI output has no explicit track label.
        native_no_track = {"portfolio_unverified_settlement_slots": 0}
        self.assertTrue(_inspect_funding_evidence(native_no_track)["funding_audit_required"])
        self.assertFalse(_inspect_funding_evidence(native_no_track)["funding_evidence_complete"])
        scalar_breakdown = {"portfolio_unverified_settlement_slots": 0, "symbols": {"NVDA": 2.0}}
        self.assertFalse(_inspect_funding_evidence(scalar_breakdown, required=True)["funding_evidence_complete"])
        self.assertIsNone(_inspect_funding_evidence(scalar_breakdown, required=False)["funding_evidence_complete"])
        self.assertFalse(inspect([known, traded]))
        self.assertFalse(inspect([known, traded], funding_evidence_complete=True))
        self.assertFalse(inspect([known], symbol_count=2))
        self.assertFalse(inspect([known, {**flat, "funding_evidence_complete": False}]))
        self.assertTrue(inspect([known, flat]))
        self.assertTrue(inspect([known, {**traded, "funding_evidence_complete": True}]))

    def test_track02_positive_auxiliary_arms_require_their_own_funding_evidence(self) -> None:
        binding = {"window_id": "W50", "tape_sha256": "0" * 64}
        verified = {**binding, "funding_evidence_complete": True, "net_cash_usd": 10.0}
        missing = {**binding, "net_cash_usd": 9.5, "portfolio_unverified_settlement_slots": 0,
                   "symbols": [{"report": {"traded_notional_usd": 50.0}}]}
        def run(arm):
            return run_breaker_suite(
                {"windows": [verified], "param_neighborhood": [{"windows": [arm], "label": "neighbor"}],
                 "latency_cohorts": {"baseline": {"windows": [verified]}, "degraded": {"windows": [arm]}}},
                track="2", thresholds=BreakerThresholds(strict=True),
            )["attacks"]

        attacks = run(missing)
        for key, kind in [("attack_2_param_neighborhood", "incomplete_neighbor_funding"),
                          ("attack_5_latency_degradation", "incomplete_latency_cohort_funding")]:
            self.assertEqual(attacks[key]["status"], "BREAKER_KILLED")
            self.assertIn(kind, {x.get("type") for x in attacks[key]["counterexamples"]})
            self.assertEqual(run(verified)[key]["status"], "SURVIVED")


if __name__ == "__main__":
    unittest.main()
