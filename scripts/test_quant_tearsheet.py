#!/usr/bin/env python3
"""Unit tests for `scripts/quant_tearsheet.py`."""

from __future__ import annotations

import json
import os
import random
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from quant_breaker_suite import run_breaker_suite  # noqa: E402
from quant_tearsheet import (  # noqa: E402
    estimate_trial_count,
    format_tearsheet_summary,
    generate_tearsheet,
    render_tearsheet_html,
    resolve_trial_suite,
)


class QuantTearsheetTest(unittest.TestCase):
    @staticmethod
    def _selection_payload():
        values = [12.0 + i % 3 for i in range(16)]
        return {
            "duration_hours": 10.0,
            "windows": [
                {"window_id": f"w{i}", "net_cash_usd": v, "eval_duration_ms": 36_000_000}
                for i, v in enumerate(values)
            ],
            "trials": {"target": values, "other": [-4.0 - i % 2 for i in range(16)]},
        }

    def test_unknown_arm_and_mismatched_order_cannot_borrow_winning_dsr(self):
        p = self._selection_payload()
        ids = [w["window_id"] for w in p["windows"]]
        for case, arm in (
            (p, "typo"),
            (p, "other"),
            (dict(p, selected_arm="other"), "target"),
            (dict(p, arm="other"), "target"),
            (dict(p, windows=[dict(w, arm="other") for w in p["windows"]]), "target"),
            (dict(p, candidate_matrix={"target": [0.] * len(ids), "other": [1.] * len(ids)}), "target"),
            (dict(p, trial_window_ids=ids[::-1]), "target"),
            (dict(p, windows=p["windows"][1:] + p["windows"][:1]), "target"),
            (dict(p, windows=[dict(w, window_id="dup") for w in p["windows"]]), "target"),
            (dict(p, trials=dict(p["trials"], bad=[1.0])), "target"),
            (dict(p, trials=dict(p["trials"], bad=[float("nan")] * len(ids))), "target"),
            (dict(p, windows=p["windows"] + [{"net_cash_usd": None}]), "target"),
            (dict(p, trials={"other": p["trials"]["other"]}), "target"),
            (dict(p, trials={}), "target"),
        ):
            with self.subTest(arm=arm), self.assertRaises(ValueError):
                generate_tearsheet(case, arm=arm, bootstrap_n=16)
        bound = generate_tearsheet(dict(p, trial_window_ids=ids), arm="target", bootstrap_n=16)
        self.assertEqual(bound["selection_binding"]["status"], "BOUND")
        self.assertEqual(bound["selection_binding"]["trial_count"], 2)
        self.assertEqual(bound["recommended_status"], "ADMISSION_READY")
        other = dict(p, windows=[dict(w, net_cash_usd=v)
                                 for w, v in zip(p["windows"], p["trials"]["other"], strict=True)])
        result = generate_tearsheet(other, arm="other", bootstrap_n=16)
        self.assertEqual(result["statistics"]["dsr"]["selected_arm"], "other")
        self.assertLess(result["statistics"]["dsr"]["dsr_effective"], .01)
        unbound = generate_tearsheet(other, bootstrap_n=16)
        self.assertIsNone(unbound["statistics"]["dsr"]["selected_arm"])
        self.assertEqual(unbound["statistics"]["dsr"]["dsr_effective"], result["statistics"]["dsr"]["dsr_effective"])

    def test_trial_estimate_counts_invalid_candidates_before_scoring(self):
        payload = self._selection_payload()
        payload["candidate_matrix"] = {"target": [], "extra": None}
        payload["param_neighborhood"] = [{"net_cash_usd": 1.0}] * 15
        self.assertEqual(estimate_trial_count(payload, arm="typo"), 3)
        self.assertEqual(estimate_trial_count({"rows": [{"arm": a} for a in "aabbcc"]}), 3)
        self.assertEqual(estimate_trial_count({"results": {"a": {"by_window": {}}, "b": None}}), 2)
        suites = {"suites": {"a": {"solo": {}}, "b": {"control": {}, "test": {}}}}
        self.assertEqual(estimate_trial_count(suites, arm="test"), 2)
        self.assertEqual(estimate_trial_count(suites, arm="typo", suite="b"), 2)
        self.assertEqual(estimate_trial_count(suites, suite="a"), 1)
        self.assertEqual(estimate_trial_count([1., 2., 3.]), 1)

    def test_reused_arm_names_require_suite_disambiguation(self):
        arm = {"by_window_eq_usd": {"w1": 1., "w2": 2., "w3": 3.}}
        other = {"by_window_eq_usd": {"w1": 1., "w2": -2., "w3": -3.}}
        p = {"suites": {"a": {"same": arm, "a1": other}, "b": {"same": other, "b1": arm}}}
        self.assertIsNone(resolve_trial_suite(p, arm="same"))
        self.assertEqual(estimate_trial_count(p, arm="same"), 4)
        self.assertEqual(estimate_trial_count(p, arm="same", suite="b"), 2)
        self.assertEqual(resolve_trial_suite(p, arm="a1"), "a")
        self.assertEqual(resolve_trial_suite(p, arm="b1"), "b")
        with self.assertRaisesRegex(ValueError, "specify a suite"):
            generate_tearsheet(p, arm="same", bootstrap_n=16)
        ts = generate_tearsheet(p, arm="same", suite="b", bootstrap_n=16)
        self.assertEqual(ts["selection_binding"]["status"], "BOUND")
        self.assertEqual(ts["window_pnls_usd"], [1., -2., -3.])
        self.assertEqual(generate_tearsheet(p, bootstrap_n=16)["selection_binding"]["status"], "UNBOUND")

    def test_list_siblings_bind_to_same_order_and_funding_adjusted_cash(self):
        windows = [{"window_id": name, "net_cash_usd": net, "realized_funding_net_usd": -1.0}
                   for name, net in (("w1", 1), ("w2", 2), ("w3", 3))]
        sibling = {"windows": [dict(w, net_cash_usd=-w["net_cash_usd"]) for w in windows]}
        payload = {"suites": {"pair": {"base": {"windows": windows}, "alternative": sibling}}}
        ts = generate_tearsheet(payload, arm="base", bootstrap_n=16)
        self.assertEqual(ts["selection_binding"]["status"], "BOUND")
        self.assertEqual(ts["window_pnls_usd"], [0., 1., 2.])
        sibling["windows"].reverse()
        with self.assertRaises(ValueError):
            generate_tearsheet(payload, arm="base", bootstrap_n=16)

    def test_runner_review_and_unverified_precomputed_display(self):
        p = self._selection_payload()
        del p["trials"]
        p["multiple_testing"] = {"other": {"dsr_effective": .9998}}
        ts = generate_tearsheet(p, bootstrap_n=16)
        ts.update(research_review="DIAGNOSTIC_ONLY", live_authorized=False,
                  trial_accounting={"source": "recorded_batch", "new_trials": 2, "cumulative_trials": 12})
        for display in (render_tearsheet_html(ts), format_tearsheet_summary(ts)):
            self.assertIn("Research review: DIAGNOSTIC_ONLY", display)
            self.assertIn("Live authorization: NO", display)
            self.assertIn("recorded_batch, new=2, cumulative=12", display)
            self.assertNotIn("99.98%", display)

    def test_unbound_and_precomputed_statistics_are_diagnostic_only(self):
        p = self._selection_payload()
        base = {"windows": p["windows"], "duration_hours": 10.0}
        for case in (p, dict(base, multiple_testing={"x": {"dsr_effective": 1.0}}),
                     dict(base, candidate_matrix=p["trials"])):
            ts = generate_tearsheet(case, bootstrap_n=16)
            self.assertEqual(ts["recommended_status"], "DIAGNOSTIC_ONLY")
            self.assertEqual(ts["selection_binding"]["status"], "UNBOUND")
            self.assertTrue(ts["selection_binding"]["exploratory"])
            self.assertIn("UNBOUND", render_tearsheet_html(ts))
            self.assertIn("UNBOUND", format_tearsheet_summary(ts))
        self.assertEqual(generate_tearsheet(base, bootstrap_n=16)["selection_binding"]["status"], "SINGLE")
        self.assertEqual(generate_tearsheet([1, 2, 3], bootstrap_n=16)["selection_binding"]["trial_count"], 1)

    def test_native_matrices_do_not_intersect_away_missing_windows(self):
        maps = {"a": {"w1": 4, "w2": 3, "w3": 2, "w4": 1}, "b": {"w1": -1, "w2": 0, "w3": -1}}
        for payload in (
            {"rows": [{"win": w, "arm": arm, "mtm_net_usd": x}
                      for arm, values in maps.items() for w, x in values.items()]},
            {"results": {a: {"by_window": {w: {"net_cash_usd": x} for w, x in v.items()}} for a, v in maps.items()}},
            {"suites": {"q": {a: {"by_window_eq_usd": v} for a, v in maps.items()}}},
        ):
            with self.assertRaises(ValueError):
                generate_tearsheet(payload, arm="typo", bootstrap_n=16)
            with self.assertRaises(ValueError):
                generate_tearsheet(payload, arm="a", bootstrap_n=16)

    def test_v5b_suite_with_markout_breaker_and_rth_split_generates_zero_cdn_html(self) -> None:
        rng = random.Random(17)
        windows = [
            {
                "window_id": f"W{i + 1:02d}",
                "portfolio_net_cash_usd": 8.0 + rng.gauss(0.0, 4.0),
                "portfolio_traded_notional_usd": 40_000.0,
                "max_portfolio_drawdown_usd": 9.0,
                "eval_duration_ms": 36_000_000,
                "per_regime": {
                    "US_RTH": {"net_cash_usd": 6.5, "hours": 6.5, "trades": 12},
                    "Arcus_EXT": {"net_cash_usd": 1.5, "hours": 3.5, "trades": 4},
                },
                "symbols": [
                    {"symbol": "NVDA", "report": {"net_cash_usd": 2.5}},
                    {"symbol": "AAPL", "report": {"net_cash_usd": 2.0}},
                    {"symbol": "MSFT", "report": {"net_cash_usd": 2.0}},
                    {"symbol": "AMZN", "report": {"net_cash_usd": 1.5}},
                ],
            }
            for i in range(16)
        ]
        payload = {
            "suite": "v5b",
            "duration_hours": 10.0,
            "windows": windows,
            "param_neighborhood": [
                {"param": "half_life", "perturbation_pct": -10, "net_cash_usd": 95.0},
                {"param": "half_life", "perturbation_pct": 10, "net_cash_usd": 102.0},
            ],
            "latency_cohorts": {
                "10/310": {"net_cash_usd": 120.0, "latency_ms": 10.0, "single_leg_orphans": 1, "entries_filled": 200},
                "310/310_feed250": {
                    "net_cash_usd": 90.0,
                    "latency_ms": 310.0,
                    "single_leg_orphans": 2,
                    "entries_filled": 200,
                },
            },
        }
        markout = {
            "session_id": "v5b_session_<escape>",
            "fill_count": 50,
            "fast_sniped_fills_lt_250ms": 3,
            "toxic_fills_500ms_lt_minus_2bps": 5,
            "net_primary_markout_statistics": {
                "100ms": {
                    "equal_weight_bps": 0.4,
                    "quantity_weighted_bps": 0.5,
                    "notional_weighted_bps": 0.55,
                    "valid_label_count": 50,
                    "fill_count": 50,
                },
                "500ms": {
                    "equal_weight_bps": 0.2,
                    "quantity_weighted_bps": 0.25,
                    "notional_weighted_bps": 0.3,
                    "valid_label_count": 50,
                    "fill_count": 50,
                },
                "5000ms": {
                    "equal_weight_bps": -0.1,
                    "quantity_weighted_bps": -0.05,
                    "notional_weighted_bps": 0.05,
                    "valid_label_count": 48,
                    "fill_count": 50,
                },
            },
            "implementation_shortfall": {
                "primary_leg_is_bps": -0.45,
                "hedge_leg_is_bps": 0.72,
                "total_is_bps": 0.27,
            },
        }
        breaker = run_breaker_suite(payload)
        ts = generate_tearsheet(payload, markout_payload=markout, breaker_payload=breaker)

        self.assertEqual(ts["track_badge"]["track_id"], "track02")
        self.assertIn("NO CROSS-SUBSIDY", ts["track_badge"]["policy"])
        self.assertIsNone(ts["annualization_factor"])
        self.assertEqual(ts["decision_unit"], "10h_independent_window")
        self.assertEqual(ts["window_count"], 16)
        self.assertIsNotNone(ts["statistics"]["psr_zero"])
        self.assertIsNotNone(ts["statistics"]["hac"]["hac_t_stat"])
        self.assertIsNotNone(ts["statistics"]["bootstrap"]["mean_ci95_lower"])
        self.assertIsNotNone(ts["risk"]["ulcer_index"])
        self.assertAlmostEqual(ts["regime_split"]["us_rth"]["net_usd"], 16 * 6.5)
        self.assertAlmostEqual(ts["regime_split"]["non_rth"]["net_usd"], 16 * 1.5)
        self.assertGreater(ts["cost_breakeven"]["breakeven_extra_bps"], 0.0)
        self.assertEqual(ts["breaker"]["verdict"], "SURVIVED")
        self.assertIn("500ms", ts["markout_and_is"]["horizons"])

        html_out = render_tearsheet_html(ts)
        self.assertIn("<svg", html_out)
        self.assertEqual(html_out.count("<svg"), 2)
        self.assertNotIn("http://", html_out)
        self.assertNotIn("https://", html_out)
        self.assertNotIn("<script", html_out.lower())
        self.assertIn("TRACK 02 · HEDGE ARBITRAGE", html_out)
        self.assertIn("NO CROSS-SUBSIDY", html_out)
        self.assertIn("US_RTH", html_out)
        self.assertIn("Non-RTH", html_out)
        self.assertIn("SURVIVED", html_out)
        self.assertIn("primary_leg_is_bps", html_out)

    def test_track03_result_json_computes_dsr_pbo_markouts_and_cost_per_million(self) -> None:
        rng = random.Random(55)
        rows = []
        for w_idx in range(1, 17):
            win = f"w{w_idx:02d}"
            for sym in ("AAPL", "META"):
                rows.append({
                    "win": win,
                    "symbol": sym,
                    "arm": "S4_hold600s_only",
                    "mtm_net_usd": 3.0 + rng.gauss(0.0, 0.5),
                    "target_executed_fill_notional_usd": 50_000.0,
                    "markout_1s_bps": 0.4,
                    "markout_1s_den": 50_000.0,
                    "markout_5s_bps": 0.1,
                    "markout_5s_den": 50_000.0,
                })
                rows.append({
                    "win": win,
                    "symbol": sym,
                    "arm": "S1_baseline",
                    "mtm_net_usd": -1.5 + rng.gauss(0.0, 0.8),
                    "target_executed_fill_notional_usd": 50_000.0,
                    "markout_1s_bps": -0.6,
                    "markout_1s_den": 50_000.0,
                })
        t3_payload = {
            "schema": "track03_core4_single_factor_hold_ablation_v1",
            "rows": rows,
        }
        ts = generate_tearsheet(t3_payload)
        self.assertEqual(ts["track_badge"]["track_id"], "track03")
        self.assertEqual(ts["selected_arm"], "S4_hold600s_only")
        self.assertEqual(ts["selection_binding"]["status"], "UNBOUND")
        bound = generate_tearsheet(t3_payload, arm="S1_baseline", bootstrap_n=16)
        self.assertEqual(bound["selection_binding"]["status"], "BOUND")
        self.assertEqual(ts["statistics"]["dsr"]["source"], "computed_from_trials")
        self.assertEqual(ts["statistics"]["dsr"]["num_trials_raw"], 2)
        self.assertIsNotNone(ts["statistics"]["cscv_pbo"])
        self.assertIn("1s_bps", ts["markout_and_is"]["horizons"])
        self.assertAlmostEqual(ts["cost_breakeven"]["rows"][0]["cost_per_million_usd"] < 0.0, True)

    def test_generic_windows_and_cli_write_json_and_html(self) -> None:
        generic = {
            "track": "track01",
            "windows": [
                {"window_id": f"W{i + 1:02d}", "net_cash_usd": float(v), "traded_notional_usd": 10_000.0}
                for i, v in enumerate([4.0, -1.0, 5.0, 2.0, -2.0, 6.0, 3.0, 4.5])
            ],
        }
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inp = root / "generic.json"
            out_dir = root / "out"
            inp.write_text(json.dumps(generic), encoding="utf-8")

            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "quant_tearsheet.py"),
                    "--input",
                    str(inp),
                    "--out-dir",
                    str(out_dir),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            ts_json = json.loads((out_dir / "tearsheet.json").read_text(encoding="utf-8"))
            ts_html = (out_dir / "tearsheet.html").read_text(encoding="utf-8")
            self.assertEqual(ts_json["track_badge"]["track_id"], "track01")
            self.assertEqual(ts_json["window_count"], 8)
            self.assertIn("TRACK 01 · QUANT PROFIT", ts_html)
            self.assertNotIn("https://", ts_html)

    def test_cli_rejects_duplicate_trial_names_before_writing_report(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "bad.json"
            source.write_text('{"windows":[1,2,3],"trials":{"a":[3,2,1],"a":[1,2,3]}}', encoding="utf-8")
            proc = subprocess.run(
                [sys.executable, str(SCRIPT_DIR / "quant_tearsheet.py"),
                 "--input", str(source), "--out-dir", str(root / "out")],
                capture_output=True, text=True, check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("duplicate JSON key in research evidence", proc.stderr)
            self.assertFalse((root / "out").exists())

    def test_single_window_cost_per_million_and_html_escaping(self) -> None:
        single_t3 = {
            "gross_turnover": 250_000.0,
            "overhead_bps_on_gross": {
                "0": {"net_cash": 12.5, "cost_per_million_gross": -50.0, "cost_per_million_maker": -62.5},
                "0.25": {"net_cash": 6.25, "cost_per_million_gross": -25.0},
                "0.5": {"net_cash": 0.0, "cost_per_million_gross": 0.0},
                "1": {"net_cash": -12.5, "cost_per_million_gross": 50.0},
            },
            "break_even_overhead_bps_on_gross": 0.5,
        }
        ts = generate_tearsheet(single_t3, arm="<script>alert(1)</script>")
        self.assertEqual(ts["track_badge"]["track_id"], "track03")
        self.assertEqual(ts["window_count"], 1)
        self.assertIsNone(ts["statistics"]["psr_zero"])
        self.assertAlmostEqual(ts["cost_breakeven"]["breakeven_extra_bps"], 0.5)
        html_out = render_tearsheet_html(ts)
        self.assertIn("&lt;script&gt;alert(1)&lt;/script&gt;", html_out)
        self.assertNotIn("<script>alert(1)</script>", html_out)

        two_win = generate_tearsheet({"windows": [5.0, -2.0]})
        self.assertEqual(two_win["window_count"], 2)
        self.assertIsNotNone(two_win["statistics"]["hac"])
        self.assertIsNone(two_win["statistics"]["bootstrap"])

    def test_nested_v5b_suites_extraction_and_cost_scan(self) -> None:
        nested_v5b = {
            "suites": {
                "canary_combined_cap1000": {
                    "sequential_10_310": {
                        "by_window_eq_usd": {"w35": 2.0, "w36": 2.2, "w37": 1.8, "w38": 3.0, "w39": 2.5},
                    },
                    "sequential_310_310_feed250": {
                        "windows": 5,
                        "traded_notional_usd": 100_000.0,
                        "breakeven_extra_bps": 0.90,
                        "by_window_eq_usd": {"w35": 1.5, "w36": 2.0, "w37": 1.5, "w38": 2.5, "w39": 1.5},
                        "by_symbol": {
                            "trade_xyz_x_lighter:MU": {"symbol": "MU", "net_eq_usd": 4.5},
                            "trade_xyz_x_lighter:NVDA": {"symbol": "NVDA", "net_eq_usd": 4.5},
                        },
                        "cost_scan": {
                            "+0.00bp": {"extra_bps_total_side": 0.0, "net_eq_usd": 9.0},
                            "+0.25bp": {"extra_bps_total_side": 0.25, "net_eq_usd": 6.5},
                        },
                    },
                }
            }
        }
        ts = generate_tearsheet(
            nested_v5b,
            suite="canary_combined_cap1000",
            arm="sequential_310_310_feed250",
            initial_capital=1000.0,
        )
        self.assertEqual(ts["track_badge"]["track_id"], "track02")
        self.assertEqual(ts["window_count"], 5)
        self.assertAlmostEqual(ts["risk"]["total_pnl_usd"], 9.0)
        self.assertAlmostEqual(ts["cost_breakeven"]["breakeven_extra_bps"], 0.90)
        self.assertIsNotNone(ts["statistics"]["dsr"])
        html_out = render_tearsheet_html(ts)
        self.assertIn("TRACK 02", html_out)
        self.assertNotIn("https://", html_out)

    def test_track01_and_track03_tearsheet_adapters(self) -> None:
        t1_payload = {
            "schema": "track1_directional_w35_w39_oos_v1",
            "results": {
                "arm_a": {
                    "aggregate": {"total_vol_usd": 50_000.0},
                    "by_window": {
                        "w35": {"mtm_incl_residual_net_0_0_usd": 2.0},
                        "w36": {"mtm_incl_residual_net_0_0_usd": -1.0},
                        "w37": {"mtm_incl_residual_net_0_0_usd": 3.0},
                    },
                },
                "arm_b": {
                    "aggregate": {"total_vol_usd": 50_000.0},
                    "by_window": {
                        "w35": {"mtm_incl_residual_net_0_0_usd": 1.0},
                        "w36": {"mtm_incl_residual_net_0_0_usd": -2.0},
                        "w37": {"mtm_incl_residual_net_0_0_usd": 2.0},
                    },
                },
            },
        }
        ts1 = generate_tearsheet(t1_payload, arm="arm_a")
        self.assertEqual(ts1["track_badge"]["track_id"], "track01")
        self.assertEqual(ts1["window_count"], 3)
        self.assertEqual(ts1["selection_binding"]["status"], "BOUND")
        self.assertAlmostEqual(ts1["risk"]["total_pnl_usd"], 4.0)
        self.assertIsNotNone(ts1["statistics"]["dsr"])

        t3_payload = {
            "schema": "wp_r_g4_audit_redesign_v1",
            "wp_r2_redesign": {
                "canary_45_60": {
                    "holdout": {"windows": 5, "ntl": 2_000_000.0, "net": -32.0},
                }
            },
        }
        ts3 = generate_tearsheet(t3_payload, suite="wp_r2_redesign", arm="canary_45_60")
        self.assertEqual(ts3["track_badge"]["track_id"], "track03")
        self.assertEqual(ts3["window_count"], 1)
        self.assertAlmostEqual(ts3["risk"]["total_pnl_usd"], -32.0)

    def test_aleph_mcum_trials_env_deflates_dsr_and_emits_summary(self) -> None:
        rng = random.Random(19)
        t_len = 24
        payload = {
            "track": "track02",
            "windows": [
                {"window_id": f"W{i + 1:02d}", "net_cash_usd": 1.2 + rng.gauss(0.0, 1.0)}
                for i in range(t_len)
            ],
            "trials": {
                "arm_best": [1.2 + rng.gauss(0.0, 1.0) for _ in range(t_len)],
                "arm_alt": [-0.3 + rng.gauss(0.0, 1.0) for _ in range(t_len)],
            },
        }
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("ALEPH_MCUM_TRIALS", None)
            ts_base = generate_tearsheet(payload)
            self.assertIsNone(ts_base["summary"]["m_cum_env_applied"])
            self.assertAlmostEqual(
                ts_base["summary"]["dsr_effective_trials"],
                ts_base["statistics"]["dsr"]["effective_independent_trials"],
            )

        with mock.patch.dict(os.environ, {"ALEPH_MCUM_TRIALS": "25"}):
            ts_mcum = generate_tearsheet(payload)
            self.assertEqual(ts_mcum["summary"]["m_cum_env_applied"], 25)
            self.assertEqual(ts_mcum["summary"]["dsr_effective_trials"], 25)
            self.assertEqual(ts_mcum["statistics"]["dsr"]["dsr_effective_trials"], 25)
            self.assertEqual(ts_mcum["statistics"]["dsr"]["m_cum_env_applied"], 25)
            self.assertEqual(ts_mcum["statistics"]["dsr"]["effective_independent_trials"],
                             ts_base["statistics"]["dsr"]["effective_independent_trials"])
            self.assertLess(
                ts_mcum["statistics"]["dsr"]["dsr_effective"],
                ts_base["statistics"]["dsr"]["dsr_effective"],
            )

        for bad_val in ("0", "-4", "not_an_int", ""):
            with mock.patch.dict(os.environ, {"ALEPH_MCUM_TRIALS": bad_val}):
                ts_bad = generate_tearsheet(payload)
                self.assertIsNone(ts_bad["summary"]["m_cum_env_applied"])

        single_trial = {
            "track": "track01",
            "windows": [
                {"window_id": f"W{i + 1:02d}", "net_cash_usd": float(v)}
                for i, v in enumerate([3.0, 1.0, 4.0, 2.0, 5.0])
            ],
        }
        with mock.patch.dict(os.environ, {"ALEPH_MCUM_TRIALS": "12"}):
            ts_single = generate_tearsheet(single_trial)
            self.assertEqual(ts_single["summary"]["m_cum_env_applied"], 12)
            self.assertEqual(ts_single["summary"]["dsr_effective_trials"], 12)

    def test_selection_dev_split_and_sub_10h_decision_unit_honesty(self) -> None:
        dual_split = {
            "schema": "wp_r_g4_audit_redesign_v1",
            "wp_r2_redesign": {
                "canary_45_60": {
                    "selection_dev": {"windows": 4, "ntl": 500_000.0, "net": -20.0},
                    "holdout": {"windows": 4, "ntl": 500_000.0, "net": 100.0},
                }
            },
        }
        ts_sel = generate_tearsheet(
            dual_split,
            suite="wp_r2_redesign",
            arm="canary_45_60",
            split_role="selection_dev",
        )
        self.assertAlmostEqual(ts_sel["risk"]["total_pnl_usd"], -20.0)
        self.assertEqual(ts_sel["window_ids"], ["selection_dev_agg"])

        short_portfolio = {
            "symbol_count": 3,
            "full_10h_symbol_count": 0,
            "portfolio_net_cash_usd": 9.0,
            "portfolio_traded_notional_usd": 30_000.0,
            "symbols": [
                {
                    "symbol": f"SYM{i}",
                    "report": {
                        "net_cash_usd": 3.0,
                        "traded_notional_usd": 10_000.0,
                        "eval_duration_ms": 3_500,
                        "is_full_10h_continuous": False,
                    },
                }
                for i in range(3)
            ],
        }
        ts_short = generate_tearsheet(short_portfolio)
        self.assertEqual(ts_short["decision_unit"], "sub_10h_diagnostic_window")
        self.assertFalse(ts_short["coverage_sufficient_10h"])

        # Schema ordering: wp_r_b0_audit_v1 resolves to track02, missing duration becomes unverified_duration_window.
        b0_payload = {
            "schema": "wp_r_b0_audit_v1",
            "windows": [
                {"window_id": f"W{i + 1:02d}", "net_cash_usd": v}
                for i, v in enumerate([3.0, 1.0, 4.0, 2.0, 5.0])
            ],
        }
        ts_b0 = generate_tearsheet(b0_payload)
        self.assertEqual(ts_b0["track_badge"]["track_id"], "track02")
        self.assertEqual(ts_b0["decision_unit"], "unverified_duration_window")
        self.assertIsNone(ts_b0["coverage_sufficient_10h"])
        with mock.patch.dict(os.environ, {"ALEPH_MCUM_TRIALS": "12"}):
            ts_deflated = generate_tearsheet(b0_payload)
        self.assertLess(
            ts_deflated["statistics"]["dsr"]["dsr_effective"],
            ts_b0["statistics"]["dsr"]["dsr_effective"],
        )

    def test_terminal_summary_verdicts_and_cli_flag(self) -> None:
        strong_payload = {
            "schema": "track02_basis_v1",
            "duration_hours": 10.0,
            "windows": [
                {
                    "window_id": f"W{i + 1:02d}",
                    "net_cash_usd": 12.0 + (i % 3),
                    "traded_notional_usd": 50_000.0,
                    "eval_duration_ms": 36_000_000,
                }
                for i in range(16)
            ],
            "trials": {
                "winner": [12.0 + (i % 3) for i in range(16)],
                "loser": [-4.0 - (i % 2) for i in range(16)],
            },
        }
        ts_strong = generate_tearsheet(strong_payload, arm="winner")
        self.assertEqual(ts_strong["recommended_status"], "ADMISSION_READY")
        self.assertIn("Research admission: ADMISSION_READY", render_tearsheet_html(ts_strong))
        summary_strong = format_tearsheet_summary(ts_strong)
        self.assertIn("Verdict: ADMISSION_READY", summary_strong)
        self.assertIn("Reasons:", summary_strong)
        self.assertIn("DSR_eff:", summary_strong)

        diag_payload = dict(strong_payload, duration_hours=4.0, windows=[
            dict(w, eval_duration_ms=14_400_000) for w in strong_payload["windows"]
        ])
        ts_diag = generate_tearsheet(diag_payload, arm="winner")
        self.assertEqual(ts_diag["recommended_status"], "DIAGNOSTIC_ONLY")
        self.assertIn("Research admission: DIAGNOSTIC_ONLY", render_tearsheet_html(ts_diag))

        ts_killed = generate_tearsheet(strong_payload, arm="winner", breaker_payload={"verdict": "BREAKER_KILLED"})
        self.assertEqual(ts_killed["recommended_status"], "BREAKER_KILLED")
        self.assertIn("Research admission: BREAKER_KILLED", render_tearsheet_html(ts_killed))

        failing_payload = {
            "schema": "wp_r_b0_audit_v1",
            "windows": [
                {"window_id": f"W{i + 1:02d}", "net_cash_usd": -2.0 + (i % 2)}
                for i in range(8)
            ],
        }
        ts_fail = generate_tearsheet(failing_payload)
        self.assertEqual(ts_fail["recommended_status"], "NOT_PROVEN")
        self.assertIn("Research admission: NOT_PROVEN", render_tearsheet_html(ts_fail))
        summary_fail = format_tearsheet_summary(ts_fail)
        self.assertIn("Verdict: NOT_PROVEN", summary_fail)

        with TemporaryDirectory() as tmp:
            in_path = Path(tmp) / "input.json"
            in_path.write_text(json.dumps(strong_payload), encoding="utf-8")
            proc = subprocess.run(
                [sys.executable, str(SCRIPT_DIR / "quant_tearsheet.py"), "--input", str(in_path),
                 "--arm", "winner", "--summary"],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("Verdict: ADMISSION_READY", proc.stdout)
            self.assertIn("Newey-West HAC:", proc.stdout)

        cohort_summary = format_tearsheet_summary({
            **ts_strong,
            "statistics": {
                **ts_strong["statistics"],
                "dsr": {
                    "payload": {
                        "cohort_1": {
                            "dsr_effective": 0.975,
                            "effective_independent_trials": 3.25,
                            "m_cum_env_applied": 42,
                        }
                    }
                },
            },
        })
        self.assertIn("DSR_eff:          97.5% (N_eff=3.25, M_cum=42)", cohort_summary)

    def test_clustered_trials_mcum_override_preserves_positive_dsr_null_floor(self):
        # All trials have nearly identical Sharpe (near-zero empirical trial variance):
        # passing n_obs into expected_max_sharpe must enforce the 1/(n_obs-1) null variance floor
        # so ALEPH_MCUM_TRIALS escalation strictly raises sr_threshold_effective above 0.
        series = [2.0, -1.0, 2.5, -0.5, 1.8, -0.8, 2.2, -0.4, 1.9, -0.6]
        payload = {
            "duration_hours": 10.0,
            "windows": [
                {"window_id": f"w{i}", "net_cash_usd": v, "eval_duration_ms": 36_000_000}
                for i, v in enumerate(series)
            ],
            "trials": {"arm_a": list(series), "arm_b": list(series)},
        }
        ts_hi = generate_tearsheet(
            payload,
            arm="arm_a",
            env={"ALEPH_MCUM_TRIALS": "100"},
            bootstrap_n=16,
        )
        dsr_info = ts_hi["statistics"]["dsr"]
        self.assertGreater(dsr_info["sr_threshold_effective"], 0.4)
        self.assertLess(dsr_info["dsr_effective"], 0.99)


if __name__ == "__main__":
    unittest.main()
