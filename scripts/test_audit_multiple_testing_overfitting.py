import json
import math
import random
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from audit_multiple_testing_overfitting import (  # noqa: E402
    collect_local_multiple_testing_audit,
    cscv_pbo,
    deflated_sharpe_report,
    discrete_half_life,
    effective_num_trials,
    engle_granger_coint_test,
    expected_max_sharpe,
    mackinnon_coint_crit,
    min_track_record_length,
    newey_west_hac_variance,
    newey_west_t_stat,
    norm_ppf,
    probabilistic_sharpe_ratio,
    purged_embargoed_cscv_pbo,
    risk_adjusted_metrics,
    series_moments,
    stationary_block_bootstrap,
    trade_excursion_metrics,
)


class MultipleTestingOverfittingTest(unittest.TestCase):
    def test_joint_calendar_keeps_zero_cash_and_separates_missing_markets_and_tracks(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "basis_hours_v2"
            path.mkdir()
            rows = [
                dict(start=t, sym="X", arm=arm, track=track, split="late", net025=value)
                for t in range(24) for track in ("quant", "arb")
                for arm, value in (("a", t % 3), ("b", -(t % 5)))
            ]
            del rows[3]["net025"]
            (path / "units.json").write_text(json.dumps(rows))
            cohorts = collect_local_multiple_testing_audit(root)["cohorts"]
            pair = cohorts["basis_hours_v2_temporal"]
            self.assertEqual((pair["scheduled"], pair["common"]), (24, 23))
            self.assertEqual(pair["missing_by_trial"], {"X_a": 0, "X_b": 1})
            self.assertEqual(cohorts["basis_hours_v2_temporal_quant"]["common"], 24)

    def test_ties_are_label_invariant_and_bad_alignment_is_rejected(self):
        a = [float(i % 3) for i in range(32)]
        b = [float(i % 4) for i in range(32)]
        self.assertEqual(cscv_pbo({"a": a, "b": b, "c": a}), cscv_pbo({"c": a, "a": b, "b": a}))
        self.assertEqual(expected_max_sharpe([0.1, -0.1], 1.01), 0)
        with self.assertRaises(ValueError):
            cscv_pbo({"a": a, "b": b[:-1]})
        with self.assertRaises(ValueError):
            deflated_sharpe_report({"a": a, "b": [float("nan"), *b[1:]]})

    def test_mirrored_and_correlated_trials_collapse_effective_n_and_fail_dsr_pbo(self):
        rng = random.Random(42)
        t = 160
        # 6 zero-centered symmetric pairs (+x_i, -x_i) minus 0.02 transaction cost.
        trials = {}
        for i in range(6):
            raw = [rng.gauss(0.0, 1.0) for _ in range(t)]
            mu = sum(raw) / t
            centered = [x - mu for x in raw]
            trials[f"mom_{i}"] = [x - 0.02 for x in centered]
            trials[f"rev_{i}"] = [-x - 0.02 for x in centered]

        rep = deflated_sharpe_report(trials)
        self.assertEqual(rep["num_trials_raw"], 12)
        self.assertLess(rep["effective_independent_trials"], 10.0)
        self.assertLess(rep["dsr_raw"], 0.95)
        self.assertIsNotNone(rep["sr_threshold_raw"])

        pbo = cscv_pbo(trials, num_blocks=8)
        self.assertEqual(pbo["splits"], 70)
        self.assertGreaterEqual(pbo["pbo"], 0.8)
        self.assertGreaterEqual(pbo["prob_is_winner_oos_nonpositive"], 0.8)

    def test_identical_copies_collapse_n_eff_to_one(self):
        base = [(-1.0) ** i + 0.1 * i for i in range(20)]
        n_eff = effective_num_trials([base, list(base), list(base), list(base)])
        self.assertAlmostEqual(n_eff, 1.0, places=6)

    def test_genuine_strong_alpha_passes_dsr_and_low_pbo(self):
        rng = random.Random(7)
        t = 160
        trials = {
            "true_alpha": [0.45 + rng.gauss(0.0, 0.3) for _ in range(t)],
            "noise_a": [rng.gauss(-0.02, 0.5) for _ in range(t)],
            "noise_b": [rng.gauss(-0.02, 0.5) for _ in range(t)],
            "noise_c": [rng.gauss(-0.02, 0.5) for _ in range(t)],
        }
        rep = deflated_sharpe_report(trials)
        self.assertEqual(rep["best_trial"], "true_alpha")
        self.assertGreater(rep["dsr_raw"], 0.99)
        pbo = cscv_pbo(trials, num_blocks=8)
        self.assertEqual(pbo["pbo"], 0.0)
        self.assertEqual(pbo["prob_is_winner_oos_nonpositive"], 0.0)

    def test_newey_west_hac_shrinks_inflated_naive_t_stat_on_ar1_series(self):
        # Positive AR(1) autocorrelation (rho = 0.85) inflates naive IID t-stat.
        rng = random.Random(123)
        rho = 0.85
        t = 240
        vals = []
        x = 0.0
        for _ in range(t):
            x = 0.06 + rho * x + rng.gauss(0.0, 0.35)
            vals.append(x)

        res = newey_west_t_stat(vals)
        expected_lag = int(4.0 * ((t / 100.0) ** (2.0 / 9.0)))
        self.assertEqual(res["max_lag"], expected_lag)
        self.assertGreater(res["long_run_var_ratio"], 2.0)
        self.assertGreater(res["hac_se"], res["naive_se"])
        self.assertLess(abs(res["hac_t_stat"]), abs(res["naive_t_stat"]))
        self.assertAlmostEqual(res["hac_var"], newey_west_hac_variance(vals), places=12)

        # Explicit max_lag override = 0 reduces HAC variance to sample gamma_0.
        res_lag0 = newey_west_t_stat(vals, max_lag=0)
        self.assertEqual(res_lag0["max_lag"], 0)
        self.assertAlmostEqual(res_lag0["long_run_var_ratio"], 1.0, places=12)
        self.assertAlmostEqual(res_lag0["hac_var"], res_lag0["gamma_0"], places=12)

        # Explicit larger max_lag shrinks t-stat further on strongly persistent AR(1).
        res_lag10 = newey_west_t_stat(vals, max_lag=10)
        self.assertEqual(res_lag10["max_lag"], 10)
        self.assertGreater(res_lag10["long_run_var_ratio"], res["long_run_var_ratio"])
        self.assertLess(abs(res_lag10["hac_t_stat"]), abs(res["hac_t_stat"]))

        with self.assertRaises(ValueError):
            newey_west_hac_variance([1.0])
        with self.assertRaises(ValueError):
            newey_west_t_stat(vals, max_lag=-1)

    def test_stationary_block_bootstrap_deterministic_and_ci_bounds(self):
        rng = random.Random(99)
        pos_series = [1.5 + rng.gauss(0.0, 0.8) for _ in range(60)]
        b1 = stationary_block_bootstrap(pos_series, avg_block_len=4.0, n_boot=2000, seed=42)
        b2 = stationary_block_bootstrap(pos_series, avg_block_len=4.0, n_boot=2000, seed=42)
        self.assertEqual(b1, b2)
        self.assertEqual(b1["t"], 60)
        self.assertEqual(b1["avg_block_len"], 4.0)
        self.assertLess(b1["mean_ci95_lower"], b1["observed_mean"])
        self.assertLess(b1["observed_mean"], b1["mean_ci95_upper"])
        self.assertGreater(b1["mean_ci95_lower"], 0.0)
        self.assertLess(b1["total_ci95_lower"], b1["observed_total"])
        self.assertLess(b1["observed_total"], b1["total_ci95_upper"])
        self.assertLess(b1["sharpe_ci95_lower"], b1["sharpe_ci95_upper"])
        self.assertLess(b1["p_value"], 0.05)

        # Zero-centered noise should not spuriously reject H0: mean == 0.
        noise = [rng.gauss(0.0, 1.0) for _ in range(60)]
        b_noise = stationary_block_bootstrap(noise, avg_block_len=4.0, n_boot=1000, seed=7)
        self.assertGreater(b_noise["p_value"], 0.05)

        with self.assertRaises(ValueError):
            stationary_block_bootstrap([1.0, 2.0])
        with self.assertRaises(ValueError):
            stationary_block_bootstrap(pos_series, avg_block_len=0.5)

    def test_risk_adjusted_metrics_per_10h_unit_no_252_annualization(self):
        # Exact path on $500 initial capital:
        # w0: +10 -> 510 (peak 510, dd 0)
        # w1: -5  -> 505 (peak 510, dd 5 = 0.98039%)
        # w2: -10 -> 495 (peak 510, dd 15 = 2.94118%)
        # w3: +15 -> 510 (peak 510, exact recovery -> cur_uw = 0)
        # w4: +5  -> 515 (peak 515, dd 0)
        pnl = [10.0, -5.0, -10.0, 15.0, 5.0]
        m = risk_adjusted_metrics(pnl, initial_capital=500.0)
        self.assertEqual(m["unit"], "10h_independent_window")
        self.assertEqual(m["windows"], 5)
        self.assertAlmostEqual(m["total_pnl_usd"], 15.0)
        self.assertAlmostEqual(m["mean_pnl_usd"], 3.0)
        self.assertAlmostEqual(m["max_drawdown_usd"], 15.0)
        expected_max_dd_pct = (15.0 / 510.0) * 100.0
        self.assertAlmostEqual(m["max_drawdown_pct"], expected_max_dd_pct, places=9)
        self.assertEqual(m["longest_underwater_windows"], 2)
        self.assertAlmostEqual(m["win_rate"], 0.6)
        self.assertAlmostEqual(m["profit_factor"], 30.0 / 15.0)
        expected_dd_dev = math.sqrt((0.0 + 25.0 + 100.0 + 0.0 + 0.0) / 5.0)
        self.assertAlmostEqual(m["sortino"], 3.0 / expected_dd_dev, places=9)
        # Strictly per 10h unit (not multiplied by 252!)
        expected_calmar = ((3.0 / 500.0) * 100.0) / expected_max_dd_pct
        self.assertAlmostEqual(m["calmar"], expected_calmar, places=9)
        expected_ulcer = math.sqrt((0.0 + (5.0 / 510.0 * 100.0) ** 2 + expected_max_dd_pct ** 2 + 0.0 + 0.0) / 5.0)
        self.assertAlmostEqual(m["ulcer_index"], expected_ulcer, places=9)
        self.assertEqual(len(m["underwater_series"]), 5)
        self.assertAlmostEqual(m["underwater_series"][2], -expected_max_dd_pct, places=9)
        self.assertEqual(m["underwater_series"][3], 0.0)

    def test_m_eff_floor_and_timestamp_purged_cscv_and_trade_excursion(self):
        rng = random.Random(11)
        base = [0.25 + rng.gauss(0.0, 0.3) for _ in range(24)]
        rep = deflated_sharpe_report(
            {"a": base, "b": [x + 1e-4 for x in base]},
            m_cum=1132,
            hypothesis_families=3,
        )
        self.assertEqual(rep["m_cum"], 1132)
        self.assertGreaterEqual(rep["effective_trials_floored"], 0.25 * 1132.0)

        # 16 contiguous 10h windows -> adjacent train/test boundaries purge overlaps; multi-day gaps do not.
        step = 36_000_000
        t0 = 1_795_000_000_000
        contiguous = [(t0 + i * step, t0 + (i + 1) * step) for i in range(16)]
        gapped = [(t0 + i * 7 * 86_400_000, t0 + i * 7 * 86_400_000 + step) for i in range(16)]
        trials = {
            "strong": [0.5 + 0.05 * ((i % 3) - 1) for i in range(16)],
            "weak": [-0.3 + 0.05 * ((i % 2) - 0.5) for i in range(16)],
        }
        pbo_adj = purged_embargoed_cscv_pbo(
            trials, contiguous, max_holding_ms=4 * 3_600_000, embargo_ms=0, num_blocks=4
        )
        pbo_gap = purged_embargoed_cscv_pbo(
            trials, gapped, max_holding_ms=4 * 3_600_000, embargo_ms=0, num_blocks=4
        )
        self.assertGreater(pbo_adj["avg_purged_train_windows"], 0.0)
        self.assertEqual(pbo_gap["avg_purged_train_windows"], 0.0)
        self.assertEqual(pbo_adj["pbo"], 0.0)
        with self.assertRaises(ValueError):
            purged_embargoed_cscv_pbo(
                {"a": trials["strong"][:8], "b": trials["weak"][:8]},
                contiguous[:8],
                max_holding_ms=0,
                num_blocks=4,
            )

        exc = trade_excursion_metrics([
            {"mae_usd": -1.5, "mfe_usd": 3.0, "pnl_usd": 2.0},
            {"mae_usd": -0.5, "mfe_usd": 1.0, "pnl_usd": -0.2},
        ])
        self.assertEqual(exc["trade_count"], 2)
        self.assertAlmostEqual(exc["worst_mae_usd"], -1.5)
        self.assertAlmostEqual(exc["max_end_trade_drawdown_usd"], 1.2)

    def test_moments_estimator_tag_mackinnon_coint_and_half_life(self) -> None:
        mom = series_moments([1.0, 2.0, 3.0, 4.0])
        self.assertEqual(mom["moments_estimator"], "plug_in_biased")
        mom_flat = series_moments([2.0, 2.0, 2.0, 2.0])
        self.assertEqual(mom_flat["moments_estimator"], "plug_in_biased")

        c100 = mackinnon_coint_crit(100)
        self.assertAlmostEqual(c100["5%"], -3.3979133, places=5)
        self.assertAlmostEqual(mackinnon_coint_crit(10**6)["5%"], -3.33613, places=4)

        hl_exact = discrete_half_life([0.5 ** k for k in range(25)])
        self.assertTrue(hl_exact["mean_reverting"])
        lam_exact = hl_exact["lambda"]
        hl_exact_bars = hl_exact["half_life_bars"]
        assert isinstance(lam_exact, float) and isinstance(hl_exact_bars, float)
        self.assertAlmostEqual(lam_exact, -0.5, places=9)
        self.assertAlmostEqual(hl_exact_bars, 1.0, places=9)

        hl_09 = discrete_half_life([0.9 ** k for k in range(50)])
        hl_09_bars = hl_09["half_life_bars"]
        assert isinstance(hl_09_bars, float)
        self.assertAlmostEqual(hl_09_bars, math.log(2.0) / -math.log(0.9), places=9)

        hl_drift = discrete_half_life([float(k) for k in range(20)])
        self.assertFalse(hl_drift["mean_reverting"])
        self.assertIsNone(hl_drift["half_life_bars"])

        # Ultra-tiny negative slope that rounds phi = 1.0 + lam back to 1.0 in float64 must not raise ZeroDivisionError.
        with mock.patch("audit_multiple_testing_overfitting._qr_ols", return_value=([0.0, -1e-17], 0.0, [])):
            near_unit = discrete_half_life([1.0, 2.0, 3.0, 4.0, 5.0])
        self.assertFalse(near_unit["mean_reverting"])
        self.assertIsNone(near_unit["half_life_bars"])
        with mock.patch("audit_multiple_testing_overfitting._qr_ols", return_value=([0.0, -2.0 + 1e-17], 0.0, [])):
            near_neg_unit = discrete_half_life([1.0, 2.0, 3.0, 4.0, 5.0])
        self.assertFalse(near_neg_unit["mean_reverting"])
        self.assertIsNone(near_neg_unit["half_life_bars"])

        rng = random.Random(42)
        b_walk = []
        x = 100.0
        for _ in range(250):
            x *= math.exp(rng.gauss(0.0, 0.01))
            b_walk.append(x)
        # Cointegrated pair: log(A) = 0.2 + 1.5 * log(B) + stationary AR(1)
        err = 0.0
        a_coint = []
        for bv in b_walk:
            err = 0.6 * err + rng.gauss(0.0, 0.005)
            a_coint.append(math.exp(0.2 + 1.5 * math.log(bv) + err))
        eg = engle_granger_coint_test(a_coint, b_walk, lags=0, use_log=True)
        self.assertTrue(eg["cointegrated_5pct"])
        eg_beta = eg["beta"]
        assert isinstance(eg_beta, float)
        self.assertAlmostEqual(eg_beta, 1.5, places=1)
        self.assertIsNotNone(eg["half_life_bars"])

        # Independent random walks should not reject unit root.
        rw_a = []
        rw_b = []
        xa, xb = 100.0, 100.0
        for _ in range(250):
            xa *= math.exp(rng.gauss(0.0, 0.01))
            xb *= math.exp(rng.gauss(0.0, 0.01))
            rw_a.append(xa)
            rw_b.append(xb)
        eg_spurious = engle_granger_coint_test(rw_a, rw_b, lags=0, use_log=True)
        self.assertFalse(eg_spurious["cointegrated_5pct"])

        # Differential reference checks against closed-form PSR / MinTRL / norm_ppf
        self.assertAlmostEqual(norm_ppf(0.95), 1.6448536269514722, places=7)
        psr_ref = probabilistic_sharpe_ratio({"t": 100, "sr": 0.1, "skew": 0.0, "kurtosis": 3.0}, 0.0)
        self.assertAlmostEqual(psr_ref, 0.83953, places=4)
        mintrl_ref = min_track_record_length({"sr": 0.1, "skew": 0.0, "kurtosis": 3.0}, z_target=norm_ppf(0.95))
        assert mintrl_ref is not None
        self.assertAlmostEqual(round(mintrl_ref), 273)
        self.assertAlmostEqual(expected_max_sharpe([0.0, 1.0], 50), 1.613, places=2)

    def test_expected_max_sharpe_null_variance_floor_prevents_zero_hurdle_collapse(self):
        # 20 trials with identical positive Sharpe (~0.10) have empirical Var(SR)=0.
        # Legacy call without n_obs preserves backward compatibility (0.0), while
        # providing n_obs=100 enforces the 1/(n_obs-1) sampling variance floor.
        clustered = [0.10] * 20
        self.assertAlmostEqual(expected_max_sharpe(clustered, 20.0), 0.0, places=12)
        floored = expected_max_sharpe(clustered, 20.0, n_obs=100)
        self.assertGreater(floored, 0.15)

        rng = random.Random(123)
        t = 100
        base = [rng.gauss(0.0, 1.0) for _ in range(t)]
        mu = sum(base) / t
        sd = math.sqrt(sum((x - mu) ** 2 for x in base) / (t - 1))
        # Build 12 distinct series with identical sample SR = 0.08.
        trials = {}
        for k in range(12):
            shifted = base[k:] + base[:k]
            trials[f"t_{k:02d}"] = [(x - mu) / sd + 0.08 for x in shifted]
        rep = deflated_sharpe_report(trials)
        self.assertGreater(rep["sr_threshold_raw"], 0.12)
        self.assertLess(rep["dsr_raw"], 0.50)


if __name__ == "__main__":
    unittest.main()
