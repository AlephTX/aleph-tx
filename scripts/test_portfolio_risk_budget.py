#!/usr/bin/env python3
"""Unit tests for `scripts/portfolio_risk_budget.py` (`CRASH-IMP-03`)."""

from __future__ import annotations

import math
import random
import unittest

from scripts.portfolio_risk_budget import (
    capped_fractional_kelly,
    corr_matrix_diagnostics,
    empirical_var_es,
    evaluate_perp_stress_scenarios,
    inverse_vol_weights,
    is_positive_semidefinite,
    ledoit_wolf_corr_shrinkage,
    portfolio_vol_and_rc,
    real_time_drawdown_brake_scale,
    stressed_corr_matrix,
    stressed_corr_matrix_convex,
)


def _corr_from_factors(factors: list[list[float]]) -> list[list[float]]:
    norms = []
    for row in factors:
        norm = math.sqrt(sum(v * v for v in row))
        norms.append([v / norm for v in row])
    m = len(norms)
    return [
        [1.0 if i == j else sum(norms[i][k] * norms[j][k] for k in range(3)) for j in range(m)]
        for i in range(m)
    ]


class PortfolioRiskBudgetTests(unittest.TestCase):
    def test_inverse_vol_weights_and_risk_contributions(self) -> None:
        vols = [0.02, 0.04, 0.04]
        w = inverse_vol_weights(vols)
        self.assertAlmostEqual(sum(w), 1.0, places=12)
        self.assertAlmostEqual(w[0], 0.5, places=12)
        self.assertAlmostEqual(w[1], 0.25, places=12)
        # Under identity correlation, inverse-vol equalizes marginal risk contributions!
        eye = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        port_vol, rcs = portfolio_vol_and_rc(w, vols, eye)
        self.assertGreater(port_vol, 0.0)
        self.assertAlmostEqual(sum(rcs), 1.0, places=12)
        for rc in rcs:
            self.assertAlmostEqual(rc, 1.0 / 3.0, places=12)

    def test_crisis_correlation_floor_lifts_portfolio_vol(self) -> None:
        corr = [[1.0, 0.1], [0.1, 1.0]]
        vols = [0.02, 0.02]
        w = [0.5, 0.5]
        base_vol, _ = portfolio_vol_and_rc(w, vols, corr)
        stressed = stressed_corr_matrix(corr, stress_rho_floor=0.70)
        self.assertEqual(stressed[0][0], 1.0)
        self.assertAlmostEqual(stressed[0][1], 0.70, places=12)
        stress_vol, rcs = portfolio_vol_and_rc(w, vols, stressed)
        self.assertGreater(stress_vol, base_vol)
        self.assertAlmostEqual(sum(rcs), 1.0, places=12)

    def test_empirical_es_captures_fat_left_tail(self) -> None:
        # 39 calm +0.1% bars + 1 crash -12.0% bar
        returns = [0.001] * 39 + [-0.12]
        var_975, es_975 = empirical_var_es(returns, alpha=0.975)
        self.assertAlmostEqual(var_975, 0.12, places=12)
        self.assertAlmostEqual(es_975, 0.12, places=12)
        # 90% level covers 4 tail observations: 1 crash + 3 calm bars -> ES < VaR? No, ES >= VaR always for worst tail!
        var_90, es_90 = empirical_var_es(returns, alpha=0.90)
        self.assertGreaterEqual(es_90, var_90)
        self.assertGreater(es_90, 0.029)

    def test_capped_fractional_kelly_zero_on_non_positive_and_never_exceeds_cap(self) -> None:
        self.assertEqual(capped_fractional_kelly(0.0, 0.01), 0.0)
        self.assertEqual(capped_fractional_kelly(-0.005, 0.01), 0.0)
        self.assertEqual(capped_fractional_kelly(0.01, 0.0), 0.0)
        # Huge edge/variance would yield un-capped 5.0 -> strictly capped at <= 1.0!
        self.assertEqual(capped_fractional_kelly(0.20, 0.01, fraction=0.25, max_scale=1.0), 1.0)
        self.assertLessEqual(capped_fractional_kelly(0.20, 0.01, fraction=0.25, max_scale=0.6), 0.6)
        self.assertAlmostEqual(capped_fractional_kelly(0.01, 0.01, fraction=0.25), 0.25, places=12)

    def test_peak_to_day_start_only_soft_brakes(self):
        from scripts.ant_rth_replay import _next_drawdown_brake
        cases = [(500, 0, (3, 0.25)), (475, 3, (3, 0.25)), (474, 3, (4, 0.0)), (510, 4, (4, 0.0))]
        for equity, prior, expected in cases:
            self.assertEqual(_next_drawdown_brake(530, equity, 25, prior, 500), expected)
            self.assertEqual(real_time_drawdown_brake_scale(530, equity, 25, prior, day_start_equity=500), expected)

    def test_real_time_drawdown_brake_matches_rust_hysteresis_spec(self) -> None:
        tier, scale = real_time_drawdown_brake_scale(1000.0, 987.5, 50.0, day_start_equity=1000.0, prev_tier=0)
        self.assertEqual((tier, scale), (1, 0.75))
        # Stay Tier 1 in hysteresis band (r_dd = 0.22 >= 0.20)
        tier, scale = real_time_drawdown_brake_scale(1000.0, 989.0, 50.0, day_start_equity=1000.0, prev_tier=tier)
        self.assertEqual((tier, scale), (1, 0.75))
        # Drop to r_dd = 0.75 -> Tier 3
        tier, scale = real_time_drawdown_brake_scale(1000.0, 962.5, 50.0, day_start_equity=1000.0, prev_tier=tier)
        self.assertEqual((tier, scale), (3, 0.25))
        # Rebound to r_dd = 0.0 -> cleanly recovers to Tier 0 (no 260-period deadlock!)
        tier, scale = real_time_drawdown_brake_scale(1000.0, 1000.0, 50.0, day_start_equity=1000.0, prev_tier=tier)
        self.assertEqual((tier, scale), (0, 1.0))

    def test_perp_stress_evaluator_and_input_validation(self) -> None:
        stress = evaluate_perp_stress_scenarios(
            1000.0,
            [0.01, 0.02],
            [0.6, 0.4],
            [[1.0, 0.1], [0.1, 1.0]],
        )
        self.assertGreater(stress["stressed_portfolio_vol"], stress["base_portfolio_vol"])
        self.assertGreater(stress["combined_crash_loss_usd"], 0.0)
        self.assertTrue(all(math.isfinite(v) for v in stress.values()))

        with self.assertRaises(ValueError):
            inverse_vol_weights([0.0, 0.1])
        with self.assertRaises(ValueError):
            capped_fractional_kelly(0.01, 0.01, max_scale=1.5)

    def test_non_psd_matrix_rejected_and_diagnostics_work(self) -> None:
        non_psd = [
            [1.0, 0.9, 0.9],
            [0.9, 1.0, -0.9],
            [0.9, -0.9, 1.0],
        ]
        self.assertFalse(is_positive_semidefinite(non_psd))
        diag = corr_matrix_diagnostics(non_psd)
        self.assertFalse(diag["is_psd"])
        self.assertLess(diag["min_eigenvalue"], -0.5)
        self.assertIsNone(diag["condition_number"])
        with self.assertRaises(ValueError):
            stressed_corr_matrix(non_psd, stress_rho_floor=0.70)
        with self.assertRaises(ValueError):
            portfolio_vol_and_rc([0.3, 0.3, 0.4], [0.02, 0.02, 0.02], non_psd)

        equi = [[1.0 if i == j else 0.80 for j in range(5)] for i in range(5)]
        eq_diag = corr_matrix_diagnostics(equi)
        self.assertTrue(eq_diag["is_psd"])
        self.assertAlmostEqual(eq_diag["max_eigenvalue"], 4.2, places=10)
        self.assertAlmostEqual(eq_diag["min_eigenvalue"], 0.2, places=10)
        self.assertAlmostEqual(eq_diag["condition_number"], 21.0, places=9)
        self.assertAlmostEqual(eq_diag["pc1_variance_share"], 0.84, places=10)

    def test_elementwise_floor_counterexample_preserves_psd_via_convex_fallback(self) -> None:
        r = _corr_from_factors([
            [0.90, 0.40, 0.1732],
            [0.10, 0.98, 0.172],
            [0.75, 0.50, 0.433],
            [0.35, 0.92, 0.176],
            [0.55, 0.75, 0.367],
        ])
        self.assertTrue(is_positive_semidefinite(r))
        naive_floor = [[1.0 if i == j else max(r[i][j], 0.70) for j in range(5)] for i in range(5)]
        self.assertFalse(is_positive_semidefinite(naive_floor))

        stressed = stressed_corr_matrix(r, stress_rho_floor=0.70)
        self.assertTrue(is_positive_semidefinite(stressed))
        for i in range(5):
            self.assertAlmostEqual(stressed[i][i], 1.0, places=12)
            for j in range(5):
                if i != j:
                    self.assertGreaterEqual(stressed[i][j], max(r[i][j], 0.70) - 1e-12)

        convex = stressed_corr_matrix_convex(r, shrinkage_delta=0.70)
        self.assertTrue(is_positive_semidefinite(convex))
        base_vol, _ = portfolio_vol_and_rc([0.2] * 5, [0.02] * 5, r)
        conv_vol, rcs = portfolio_vol_and_rc([0.2] * 5, [0.02] * 5, convex)
        self.assertGreater(conv_vol, base_vol)
        self.assertAlmostEqual(sum(rcs), 1.0, places=12)

    def test_ledoit_wolf_corr_shrinkage_identity_and_constant_corr(self) -> None:
        rng = random.Random(2026)
        # T < N regime (T=10 windows, N=14 assets): raw sample corr is singular, shrunk is strictly PD.
        small_t_returns = []
        for _ in range(10):
            mkt = rng.gauss(0.0, 0.015)
            small_t_returns.append([0.8 * mkt + rng.gauss(0.0, 0.008) for _ in range(14)])
        for target in ("identity", "constant_corr"):
            res = ledoit_wolf_corr_shrinkage(small_t_returns, target=target)
            self.assertEqual(res["target"], target)
            self.assertEqual((res["t_obs"], res["n_assets"]), (10, 14))
            self.assertGreater(res["shrinkage_delta"], 0.0)
            self.assertLessEqual(res["shrinkage_delta"], 1.0)
            self.assertIsNone(res["diagnostics_raw"]["condition_number"])
            self.assertTrue(res["diagnostics_shrunk"]["is_psd"])
            self.assertIsNotNone(res["diagnostics_shrunk"]["condition_number"])

        # Large-T regime (T=400, N=4) with two distinct factor blocks: both targets keep delta < 0.15.
        large_t_returns = []
        for _ in range(400):
            f1 = rng.gauss(0.0, 0.02)
            f2 = rng.gauss(0.0, 0.02)
            large_t_returns.append([
                f1 + rng.gauss(0.0, 0.005),
                f1 + rng.gauss(0.0, 0.005),
                f2 + rng.gauss(0.0, 0.005),
                f2 + rng.gauss(0.0, 0.005),
            ])
        for target in ("identity", "constant_corr"):
            res = ledoit_wolf_corr_shrinkage(large_t_returns, target=target)
            self.assertLess(res["shrinkage_delta"], 0.15)
            self.assertGreater(res["shrunk_corr"][0][1], 0.85)
            self.assertLess(abs(res["shrunk_corr"][0][2]), 0.20)

    def test_stressed_corr_matrix_monotonicity_across_codex_boundary(self) -> None:
        r = _corr_from_factors([
            [0.90, 0.40, 0.1732],
            [0.10, 0.98, 0.172],
            [0.75, 0.50, 0.433],
            [0.35, 0.92, 0.176],
            [0.55, 0.75, 0.367],
        ])
        w = [0.2] * 5
        vols = [10.0] * 5
        prev_mat: list[list[float]] | None = None
        prev_vol = -1.0
        vols_by_floor: dict[float, float] = {}
        for floor in (0.50, 0.70, 0.80, 0.88, 0.885, 0.89, 0.90, 0.95, 1.0):
            m = stressed_corr_matrix(r, stress_rho_floor=floor)
            self.assertTrue(is_positive_semidefinite(m, tol=1e-10))
            vol, _ = portfolio_vol_and_rc(w, vols, m)
            self.assertGreaterEqual(vol, prev_vol - 1e-11)
            for i in range(5):
                self.assertAlmostEqual(m[i][i], 1.0, places=12)
                for j in range(5):
                    if i != j:
                        self.assertGreaterEqual(m[i][j], max(r[i][j], floor) - 1e-12)
                        if prev_mat is not None:
                            self.assertGreaterEqual(m[i][j], prev_mat[i][j] - 1e-12)
            vols_by_floor[floor] = vol
            prev_mat = m
            prev_vol = vol
        self.assertLessEqual(vols_by_floor[0.88], vols_by_floor[0.89])


if __name__ == "__main__":
    unittest.main()
