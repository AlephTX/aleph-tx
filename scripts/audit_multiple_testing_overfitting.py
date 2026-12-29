#!/usr/bin/env python3
"""Full multiple-testing retrospective audit: PSR, N_eff, DSR, MinTRL, and CSCV PBO (`S9-4`).

Follows Bailey & López de Prado (2014, 'The Deflated Sharpe Ratio') and Bailey et al.
(2016, 'The Probability of Backtest Overfitting') using pure Python stdlib so no new quant
variants are introduced before full retrospective accounting passes (`Priority #4`).
"""
import argparse
import itertools
import json
import math
import random
from collections import defaultdict
from pathlib import Path

EULER_MASCHERONI = 0.5772156649015329
SQRT_2 = math.sqrt(2.0)


def norm_cdf(x):
    return 0.5 * (1.0 + math.erf(x / SQRT_2))


def norm_ppf(p):
    """Peter John Acklam inverse normal CDF rational approximation."""
    if not (0.0 < p < 1.0):
        raise ValueError("p must lie strictly inside (0, 1)")
    a = (
        -3.969683028665376e01,
        2.209460984245205e02,
        -2.759285104469687e02,
        1.383577518672690e02,
        -3.066479806614716e01,
        2.506628277459239e00,
    )
    b = (
        -5.447609879822406e01,
        1.615858368580409e02,
        -1.556989798598866e02,
        6.680131188771972e01,
        -1.328068155288572e01,
    )
    c = (
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e00,
        -2.549732539343734e00,
        4.374664141464968e00,
        2.938163982698783e00,
    )
    d = (
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e00,
        3.754408661907416e00,
    )
    p_low = 0.02425
    p_high = 1.0 - p_low
    if p < p_low:
        q = math.sqrt(-2.0 * math.log(p))
        num = (((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5])
        den = ((((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0)
        return num / den
    if p <= p_high:
        q = p - 0.5
        r = q * q
        num = (((((a[0] * r + a[1]) * r + a[2]) * r + a[3]) * r + a[4]) * r + a[5]) * q
        den = (((((b[0] * r + b[1]) * r + b[2]) * r + b[3]) * r + b[4]) * r + 1.0)
        return num / den
    q = math.sqrt(-2.0 * math.log(1.0 - p))
    num = (((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5])
    den = ((((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0)
    return -(num / den)


def series_moments(returns):
    """Return `(mean, std, sr, t_stat, skew, pearson_kurtosis, t_count)` for non-annualized returns."""
    vals = [float(x) for x in returns]
    if not all(math.isfinite(x) for x in vals):
        raise ValueError("trial observations must be finite on every aligned window")
    t = len(vals)
    if t < 3:
        raise ValueError("need at least 3 observations for Sharpe/moments")
    mean = sum(vals) / t
    centered = [x - mean for x in vals]
    m2 = sum(c * c for c in centered) / t
    s2 = sum(c * c for c in centered) / (t - 1)
    std = math.sqrt(s2)
    if std <= 0.0:
        return {
            "t": t,
            "mean": mean,
            "std": 0.0,
            "sr": 0.0,
            "t_stat": 0.0,
            "skew": 0.0,
            "kurtosis": 3.0,
            "moments_estimator": "plug_in_biased",
        }
    sr = mean / std
    se_mean = std / math.sqrt(t)
    t_stat = mean / se_mean
    m3 = sum(c ** 3 for c in centered) / t
    m4 = sum(c ** 4 for c in centered) / t
    skew = m3 / (m2 ** 1.5)
    kurt = m4 / (m2 ** 2)
    return {
        "t": t,
        "mean": mean,
        "std": std,
        "sr": sr,
        "t_stat": t_stat,
        "skew": skew,
        "kurtosis": kurt,
        "moments_estimator": "plug_in_biased",
    }


def probabilistic_sharpe_ratio(moments, sr_benchmark=0.0):
    """PSR(SR*) accounting for non-normal skewness and Pearson kurtosis (Bailey & LdP 2012)."""
    t = moments["t"]
    sr = moments["sr"]
    var_factor = 1.0 - moments["skew"] * sr + ((moments["kurtosis"] - 1.0) / 4.0) * (sr ** 2)
    var_factor = max(var_factor, 1e-6)
    z = (sr - sr_benchmark) * math.sqrt(t - 1) / math.sqrt(var_factor)
    return norm_cdf(z)


def min_track_record_length(moments, *, z_target=1.6448536269514722, sr_benchmark=0.0):
    """Minimum number of independent windows needed for SR > SR* at significance z."""
    diff = moments["sr"] - sr_benchmark
    if diff <= 0.0:
        return None
    var_factor = 1.0 - moments["skew"] * moments["sr"] + ((moments["kurtosis"] - 1.0) / 4.0) * (moments["sr"] ** 2)
    var_factor = max(var_factor, 1e-6)
    return 1.0 + var_factor * ((z_target / diff) ** 2)


def _pearson_corr(x, y):
    n = len(x)
    mx = sum(x) / n
    my = sum(y) / n
    num = sum((a - mx) * (b - my) for a, b in zip(x, y, strict=True))
    denx = sum((a - mx) ** 2 for a in x)
    deny = sum((b - my) ** 2 for b in y)
    if denx <= 0.0 or deny <= 0.0:
        return 0.0
    return max(-1.0, min(1.0, num / math.sqrt(denx * deny)))


def effective_num_trials(trials_matrix):
    """Compute correlation-adjusted effective trials N_eff = M^2 / ||R||_F^2 from M aligned series."""
    m = len(trials_matrix)
    if m <= 1:
        return float(m)
    frob_sq = 0.0
    for i in range(m):
        frob_sq += 1.0
        for j in range(i + 1, m):
            rho = _pearson_corr(trials_matrix[i], trials_matrix[j])
            frob_sq += 2.0 * (rho ** 2)
    return max(1.0, (m * m) / max(frob_sq, 1.0))


def expected_max_sharpe(trial_sharpes, n_trials, *, n_obs=None, min_var_sr=None):
    """Expected maximum SR across N trials with cross-trial variance V[SR_k].

    When `n_obs` (>= 2) is provided, applies the null sampling variance floor
    `1 / (n_obs - 1)` so clustered noisy trials cannot collapse `V[SR_k] -> 0`
    and zero out the Deflated Sharpe hurdle.
    """
    m = len(trial_sharpes)
    if n_trials <= 1.0 or m < 2:
        return 0.0
    mean_sr = sum(trial_sharpes) / m
    var_sr = sum((s - mean_sr) ** 2 for s in trial_sharpes) / max(m - 1, 1)
    floor = 0.0
    if n_obs is not None and int(n_obs) >= 2:
        floor = max(floor, 1.0 / (int(n_obs) - 1))
    if min_var_sr is not None and float(min_var_sr) > 0.0:
        floor = max(floor, float(min_var_sr))
    var_sr = max(var_sr, floor)
    if var_sr <= 0.0:
        return 0.0
    z1 = norm_ppf(1.0 - 1.0 / n_trials)
    z2 = norm_ppf(1.0 - 1.0 / (n_trials * math.e))
    # The large-N approximation can turn negative near one effective trial.
    # Searching multiple centered trials cannot lower the zero-trial benchmark.
    return max(0.0, math.sqrt(var_sr) * ((1.0 - EULER_MASCHERONI) * z1 + EULER_MASCHERONI * z2))


def deflated_sharpe_report(trial_dict, *, m_cum=None, hypothesis_families=1):
    """Evaluate best trial PSR, DSR(M_raw), DSR(N_eff), optional floored M_eff, and MinTRL."""
    names = sorted(trial_dict.keys())
    matrix = [list(trial_dict[k]) for k in names]
    if not matrix or any(len(s) != len(matrix[0]) for s in matrix):
        raise ValueError("all trial series must be aligned and non-empty")

    per_trial = {}
    for name, series in zip(names, matrix, strict=True):
        mom = series_moments(series)
        mom["psr_zero"] = probabilistic_sharpe_ratio(mom, 0.0)
        mom["min_trl_95"] = min_track_record_length(mom, z_target=norm_ppf(0.95), sr_benchmark=0.0)
        mom["min_trl_t2"] = min_track_record_length(mom, z_target=2.0, sr_benchmark=0.0)
        per_trial[name] = mom

    best_name = max(names, key=lambda n: per_trial[n]["sr"])
    best_mom = per_trial[best_name]
    sharpes = [per_trial[n]["sr"] for n in names]
    m_raw = len(names)
    n_eff = effective_num_trials(matrix)

    t_obs = len(matrix[0])
    sr_thresh_raw = expected_max_sharpe(sharpes, float(m_raw), n_obs=t_obs)
    sr_thresh_eff = expected_max_sharpe(sharpes, n_eff, n_obs=t_obs)

    report = {
        "best_trial": best_name,
        "windows": t_obs,
        "num_trials_raw": m_raw,
        "effective_independent_trials": n_eff,
        "best_trial_moments": best_mom,
        "sr_threshold_raw": sr_thresh_raw,
        "sr_threshold_effective": sr_thresh_eff,
        "dsr_raw": probabilistic_sharpe_ratio(best_mom, sr_thresh_raw),
        "dsr_effective": probabilistic_sharpe_ratio(best_mom, sr_thresh_eff),
        "trials": per_trial,
    }
    if m_cum is not None:
        m_cum_val = int(m_cum)
        fam_val = max(1, int(hypothesis_families))
        m_eff_floored = max(float(n_eff), 0.25 * float(m_cum_val), float(fam_val))
        sr_thresh_floored = expected_max_sharpe(sharpes, m_eff_floored, n_obs=t_obs)
        report.update({
            "m_cum": m_cum_val,
            "hypothesis_families": fam_val,
            "effective_trials_floored": m_eff_floored,
            "sr_threshold_floored": sr_thresh_floored,
            "dsr_effective_floored": probabilistic_sharpe_ratio(best_mom, sr_thresh_floored),
        })
    return report


def cscv_pbo(trial_dict, num_blocks=8):
    """Combinatorially Symmetric Cross-Validation Probability of Backtest Overfitting (Bailey et al. 2016)."""
    if num_blocks < 4 or num_blocks % 2 != 0:
        raise ValueError("num_blocks must be an even integer >= 4")
    names = sorted(trial_dict.keys())
    m = len(names)
    if m < 2:
        raise ValueError("CSCV PBO requires at least 2 candidate strategies")
    t = len(trial_dict[names[0]])
    if any(len(trial_dict[name]) != t for name in names):
        raise ValueError("all trial series must share the same window roster")
    if t < num_blocks * 2:
        raise ValueError("not enough windows to populate CSCV blocks")

    block_size = t // num_blocks
    t_used = block_size * num_blocks
    blocks = []
    for s in range(num_blocks):
        lo = s * block_size
        hi = lo + block_size
        blocks.append({n: list(trial_dict[n][lo:hi]) for n in names})

    half = num_blocks // 2
    logits = []
    oos_nonpos = 0.0
    tied_splits = 0
    for is_indices in itertools.combinations(range(num_blocks), half):
        is_set = set(is_indices)
        is_sr = {}
        oos_sr = {}
        for n in names:
            is_vals = [x for idx in is_indices for x in blocks[idx][n]]
            oos_vals = [x for idx in range(num_blocks) if idx not in is_set for x in blocks[idx][n]]
            is_sr[n] = series_moments(is_vals)["sr"]
            oos_sr[n] = series_moments(oos_vals)["sr"]

        best = max(is_sr.values())
        winners = [name for name in names if is_sr[name] == best]
        tied_splits += len(winners) > 1
        weight = 1.0 / len(winners)
        for name in winners:
            score = oos_sr[name]
            oos_nonpos += weight * (score <= 0.0)
            lower = sum(other < score for other in oos_sr.values())
            tied = sum(other == score for other in oos_sr.values())
            rel_rank = (lower + (tied + 1) / 2) / (m + 1)
            logits.append((math.log(rel_rank / (1.0 - rel_rank)), weight))

    n_splits = math.comb(num_blocks, half)
    pbo = math.fsum(w for value, w in logits if value <= 0.0) / n_splits
    cumulative = 0.0
    median_logit = 0.0
    for val, weight in sorted(logits):
        median_logit = val
        cumulative += weight
        if cumulative >= n_splits / 2:
            break
    return {
        "blocks": num_blocks,
        "windows_used": t_used,
        "splits": n_splits,
        "strategies": m,
        "pbo": pbo,
        "prob_is_winner_oos_nonpositive": oos_nonpos / n_splits,
        "median_logit": median_logit,
        "in_sample_tied_splits": tied_splits,
    }


def purged_embargoed_cscv_pbo(
    trial_dict,
    window_intervals_ms,
    *,
    max_holding_ms,
    embargo_ms=0,
    num_blocks=8,
    min_windows=16,
):
    """Timestamp-aware Purged & Embargoed CSCV PBO (preserves multi-day natural calendar gaps)."""
    if num_blocks < 4 or num_blocks % 2 != 0:
        raise ValueError("num_blocks must be an even integer >= 4")
    if max_holding_ms < 0 or embargo_ms < 0:
        raise ValueError("max_holding_ms and embargo_ms must be non-negative")
    names = sorted(trial_dict.keys())
    m = len(names)
    if m < 2:
        raise ValueError("CSCV PBO requires at least 2 candidate strategies")
    t = len(trial_dict[names[0]])
    if t < min_windows:
        raise ValueError(f"timestamp Purged CSCV requires at least {min_windows} windows, got {t}")
    if any(len(trial_dict[name]) != t for name in names):
        raise ValueError("all trial series must share the same window roster")
    if len(window_intervals_ms) != t:
        raise ValueError("window_intervals_ms length must match trial window count")

    intervals = [(int(s), int(e)) for s, e in window_intervals_ms]
    for idx, (s, e) in enumerate(intervals):
        if s <= 0 or e <= s:
            raise ValueError(f"invalid window interval at index {idx}: {(s, e)}")
        if idx > 0 and s < intervals[idx - 1][0]:
            raise ValueError("window_intervals_ms must be chronologically ordered")

    block_size = t // num_blocks
    if block_size < 2:
        raise ValueError("not enough windows per block for timestamp Purged CSCV")
    t_used = block_size * num_blocks
    block_window_indices = [list(range(b * block_size, (b + 1) * block_size)) for b in range(num_blocks)]

    half = num_blocks // 2
    logits = []
    oos_nonpos = 0.0
    tied_splits = 0
    total_purged = 0
    for is_indices in itertools.combinations(range(num_blocks), half):
        is_set = set(is_indices)
        test_windows = [w for b in range(num_blocks) if b not in is_set for w in block_window_indices[b]]
        train_raw = [w for b in is_indices for w in block_window_indices[b]]
        kept_train = []
        for w_tr in train_raw:
            tr_s, tr_e = intervals[w_tr]
            overlaps = any(
                not (tr_e < (intervals[w_te][0] - max_holding_ms)
                     or tr_s > (intervals[w_te][1] + max_holding_ms + embargo_ms))
                for w_te in test_windows
            )
            if not overlaps:
                kept_train.append(w_tr)
            else:
                total_purged += 1
        if len(kept_train) < 2:
            raise ValueError("purging removed too many training windows for Sharpe estimation")

        is_sr = {n: series_moments([trial_dict[n][w] for w in kept_train])["sr"] for n in names}
        oos_sr = {n: series_moments([trial_dict[n][w] for w in test_windows])["sr"] for n in names}
        best = max(is_sr.values())
        winners = [name for name in names if is_sr[name] == best]
        tied_splits += len(winners) > 1
        weight = 1.0 / len(winners)
        for name in winners:
            score = oos_sr[name]
            oos_nonpos += weight * (score <= 0.0)
            lower = sum(other < score for other in oos_sr.values())
            tied = sum(other == score for other in oos_sr.values())
            rel_rank = (lower + (tied + 1) / 2) / (m + 1)
            logits.append((math.log(rel_rank / (1.0 - rel_rank)), weight))

    n_splits = math.comb(num_blocks, half)
    pbo = math.fsum(w for value, w in logits if value <= 0.0) / n_splits
    cumulative = 0.0
    median_logit = 0.0
    for val, weight in sorted(logits):
        median_logit = val
        cumulative += weight
        if cumulative >= n_splits / 2:
            break
    return {
        "blocks": num_blocks,
        "windows_used": t_used,
        "splits": n_splits,
        "strategies": m,
        "pbo": pbo,
        "prob_is_winner_oos_nonpositive": oos_nonpos / n_splits,
        "median_logit": median_logit,
        "in_sample_tied_splits": tied_splits,
        "max_holding_ms": int(max_holding_ms),
        "embargo_ms": int(embargo_ms),
        "avg_purged_train_windows": total_purged / n_splits,
    }


def trade_excursion_metrics(trades):
    """Compute Lean-inspired per-trade MAE / MFE / EndTradeDrawdown summary over round-trip dicts."""
    if not trades:
        return {
            "trade_count": 0,
            "avg_mae_usd": 0.0,
            "worst_mae_usd": 0.0,
            "avg_mfe_usd": 0.0,
            "max_mfe_usd": 0.0,
            "avg_end_trade_drawdown_usd": 0.0,
            "max_end_trade_drawdown_usd": 0.0,
        }
    maes, mfes, etds = [], [], []
    for tr in trades:
        mae = float(tr["mae_usd"])
        mfe = float(tr["mfe_usd"])
        pnl = float(tr["pnl_usd"])
        if not (math.isfinite(mae) and math.isfinite(mfe) and math.isfinite(pnl)):
            raise ValueError("trade excursion fields must be finite")
        etd = float(tr.get("end_trade_drawdown_usd", max(0.0, mfe - pnl)))
        maes.append(mae)
        mfes.append(mfe)
        etds.append(etd)
    n = len(trades)
    return {
        "trade_count": n,
        "avg_mae_usd": math.fsum(maes) / n,
        "worst_mae_usd": min(maes),
        "avg_mfe_usd": math.fsum(mfes) / n,
        "max_mfe_usd": max(mfes),
        "avg_end_trade_drawdown_usd": math.fsum(etds) / n,
        "max_end_trade_drawdown_usd": max(etds),
    }


_COINT_CRIT_2 = {
    "1%": (-3.89644, -10.9519, -22.527, 0.0),
    "5%": (-3.33613, -6.1101, -6.823, 0.0),
    "10%": (-3.04445, -4.2412, -2.720, 0.0),
}


def mackinnon_coint_crit(n_obs: int) -> dict[str, float]:
    """MacKinnon (2010) finite-sample critical values for Engle-Granger (N=2, constant)."""
    if isinstance(n_obs, bool) or not isinstance(n_obs, int) or n_obs < 10:
        raise ValueError("n_obs must be an integer >= 10")
    t_f = float(n_obs)
    return {
        key: float(b0 + b1 / t_f + b2 / (t_f ** 2) + b3 / (t_f ** 3))
        for key, (b0, b1, b2, b3) in _COINT_CRIT_2.items()
    }


def _qr_ols(x_rows: list[list[float]], y_vals: list[float]) -> tuple[list[float], list[float], list[float]]:
    """Numerically stable Householder QR OLS returning `(beta, residuals, diag((X^T X)^-1))`."""
    m = len(x_rows)
    if m == 0 or len(y_vals) != m:
        raise ValueError("X and y must have identical non-zero row counts")
    p = len(x_rows[0])
    if p == 0 or m < p:
        raise ValueError("need at least as many rows as regressors")

    a = [list(row) for row in x_rows]
    b = list(y_vals)
    col_norms = [math.sqrt(math.fsum(a[r][c] * a[r][c] for r in range(m))) for c in range(p)]
    max_col_norm = max(col_norms) if col_norms else 0.0
    if max_col_norm <= 0.0:
        raise ValueError("degenerate zero design matrix")

    for k in range(p):
        norm_x = math.sqrt(math.fsum(a[i][k] * a[i][k] for i in range(k, m)))
        if not math.isfinite(norm_x) or norm_x <= 1e-12 * max_col_norm:
            raise ValueError("degenerate rank-deficient regression design matrix")
        alpha = -norm_x if a[k][k] >= 0.0 else norm_x
        v = [0.0] * (m - k)
        v[0] = a[k][k] - alpha
        for i in range(k + 1, m):
            v[i - k] = a[i][k]
        v_norm_sq = math.fsum(val * val for val in v)
        if v_norm_sq <= 0.0:
            continue
        for j in range(k, p):
            dot = math.fsum(v[i - k] * a[i][j] for i in range(k, m))
            scale = 2.0 * dot / v_norm_sq
            for i in range(k, m):
                a[i][j] -= scale * v[i - k]
        dot_b = math.fsum(v[i - k] * b[i] for i in range(k, m))
        scale_b = 2.0 * dot_b / v_norm_sq
        for i in range(k, m):
            b[i] -= scale_b * v[i - k]

    for k in range(p):
        if not math.isfinite(a[k][k]) or abs(a[k][k]) <= 1e-12 * max_col_norm:
            raise ValueError("degenerate rank-deficient regression R factor")

    beta = [0.0] * p
    for i in range(p - 1, -1, -1):
        rhs = b[i] - math.fsum(a[i][j] * beta[j] for j in range(i + 1, p))
        beta[i] = rhs / a[i][i]

    residuals = [
        y_vals[r] - math.fsum(x_rows[r][c] * beta[c] for c in range(p))
        for r in range(m)
    ]

    inv_diag = [0.0] * p
    for col in range(p):
        u = [0.0] * p
        for i in range(col, -1, -1):
            rhs = (1.0 if i == col else 0.0) - math.fsum(a[i][j] * u[j] for j in range(i + 1, col + 1))
            u[i] = rhs / a[i][i]
            inv_diag[i] += u[i] * u[i]

    return beta, residuals, inv_diag


def adf_statistic(series, *, lags: int = 0) -> float:
    """ADF t-statistic with constant (no trend) solved via Householder QR."""
    vals = _validate_finite_series(series, min_len=10, name="adf_statistic")
    if isinstance(lags, bool) or not isinstance(lags, int) or lags < 0:
        raise ValueError("lags must be a non-negative integer")
    dy = [vals[i + 1] - vals[i] for i in range(len(vals) - 1)]
    n = len(dy) - lags
    if n < lags + 5:
        raise ValueError("series too short for this many lags")
    y_vec = dy[lags:]
    x_rows = [
        [1.0, vals[lags + r]] + [dy[lags - lag + r] for lag in range(1, lags + 1)]
        for r in range(n)
    ]
    beta, residuals, inv_diag = _qr_ols(x_rows, y_vec)
    dof = n - len(beta)
    if dof <= 0:
        raise ValueError("insufficient degrees of freedom")
    s2 = math.fsum(e * e for e in residuals) / dof
    se = math.sqrt(max(0.0, s2 * inv_diag[1]))
    if not math.isfinite(se) or se <= 0.0:
        raise ValueError("degenerate regression standard error")
    return float(beta[1] / se)


def discrete_half_life(series) -> dict[str, float | bool | None]:
    """Discrete AR(1) mean-reversion speed and exact half-life in bars."""
    vals = _validate_finite_series(series, min_len=5, name="discrete_half_life")
    lag = vals[:-1]
    mean_lag = math.fsum(lag) / len(lag)
    var_lag = math.fsum((v - mean_lag) ** 2 for v in lag)
    if var_lag <= 0.0:
        raise ValueError("series is constant")
    ds = [vals[i + 1] - vals[i] for i in range(len(vals) - 1)]
    x_rows = [[1.0, v] for v in lag]
    beta, _, _ = _qr_ols(x_rows, ds)
    lam = float(beta[1])
    phi = 1.0 + lam
    if -2.0 < lam < 0.0:
        if phi == 0.0:
            mean_reverting = True
            hl = 0.0
        elif abs(phi) >= 1.0:
            mean_reverting = False
            hl = None
        else:
            mean_reverting = True
            hl = math.log(2.0) / -math.log(abs(phi))
    else:
        mean_reverting = False
        hl = None
    return {
        "lambda": lam,
        "phi": phi,
        "mean_reverting": mean_reverting,
        "half_life_bars": hl,
    }


def engle_granger_coint_test(
    series_a,
    series_b,
    *,
    lags: int = 0,
    use_log: bool = True,
) -> dict[str, object]:
    """Engle-Granger two-step cointegration screen with MacKinnon (2010) critical values."""
    a_raw = _validate_finite_series(series_a, min_len=10, name="series_a")
    b_raw = _validate_finite_series(series_b, min_len=10, name="series_b")
    if len(a_raw) != len(b_raw):
        raise ValueError("series_a and series_b must have equal length")
    if use_log:
        if any(v <= 0.0 for v in a_raw) or any(v <= 0.0 for v in b_raw):
            raise ValueError("series must be strictly positive when use_log=True")
        a_vals = [math.log(v) for v in a_raw]
        b_vals = [math.log(v) for v in b_raw]
    else:
        a_vals = a_raw
        b_vals = b_raw

    beta_vec, resid, _ = _qr_ols([[1.0, vb] for vb in b_vals], a_vals)
    intercept = float(beta_vec[0])
    beta = float(beta_vec[1])
    stat = adf_statistic(resid, lags=lags)
    crit = mackinnon_coint_crit(len(a_vals))
    hl = discrete_half_life(resid)
    return {
        "n_obs": len(a_vals),
        "lags": int(lags),
        "use_log": bool(use_log),
        "beta": beta,
        "intercept": intercept,
        "stat": stat,
        "crit": crit,
        "cointegrated_1pct": bool(stat < crit["1%"]),
        "cointegrated_5pct": bool(stat < crit["5%"]),
        "cointegrated_10pct": bool(stat < crit["10%"]),
        "half_life_bars": hl["half_life_bars"],
        "mean_reversion_lambda": hl["lambda"],
    }


def _validate_finite_series(series, *, min_len=2, name="series"):
    """Validate and convert an input sequence to finite floats."""
    vals = [float(x) for x in series]
    if not all(math.isfinite(x) for x in vals):
        raise ValueError(f"{name} observations must be finite")
    if len(vals) < min_len:
        raise ValueError(f"need at least {min_len} observations for {name}")
    return vals


def _resolve_newey_west_lag(t_len, max_lag=None):
    """Resolve Bartlett truncation lag L via Newey-West (1994) rule or explicit override."""
    if max_lag is None:
        lag = int(4.0 * ((t_len / 100.0) ** (2.0 / 9.0)))
    else:
        if isinstance(max_lag, bool) or not isinstance(max_lag, int):
            raise ValueError("max_lag must be an integer or None")
        if max_lag < 0:
            raise ValueError("max_lag must be >= 0")
        lag = max_lag
    return max(0, min(lag, t_len - 1))


def newey_west_hac_variance(series, max_lag=None):
    """Compute Bartlett-kernel Newey-West (1994) HAC long-run variance of a scalar series.

    Uses autocovariances `gamma_l = (1/T) * sum_{t=l}^{T-1} u_t u_{t-l}` and
    Bartlett weights `w_l = 1 - l / (L + 1)` so the long-run variance estimate is
    guaranteed positive semi-definite. Default lag is `int(4 * (T / 100) ** (2/9))`.
    """
    vals = _validate_finite_series(series, min_len=2, name="newey_west_hac_variance")
    t = len(vals)
    lag = _resolve_newey_west_lag(t, max_lag=max_lag)
    mean = sum(vals) / t
    centered = [x - mean for x in vals]
    gamma_0 = math.fsum(u * u for u in centered) / t
    lrv = gamma_0
    for ell in range(1, lag + 1):
        weight = 1.0 - (ell / (lag + 1.0))
        gamma_ell = math.fsum(centered[i] * centered[i - ell] for i in range(ell, t)) / t
        lrv += 2.0 * weight * gamma_ell
    return max(0.0, lrv)


def newey_west_t_stat(series, max_lag=None):
    """Compute Newey-West HAC variance, SE, HAC t-stat, naive t-stat, and LRV ratio."""
    vals = _validate_finite_series(series, min_len=2, name="newey_west_t_stat")
    t = len(vals)
    lag = _resolve_newey_west_lag(t, max_lag=max_lag)
    mean = sum(vals) / t
    centered = [x - mean for x in vals]
    gamma_0 = math.fsum(u * u for u in centered) / t
    s2 = math.fsum(u * u for u in centered) / (t - 1)
    naive_se = math.sqrt(s2 / t) if s2 > 0.0 else 0.0
    naive_t_stat = (mean / naive_se) if naive_se > 0.0 else 0.0

    hac_var = newey_west_hac_variance(vals, max_lag=lag)
    hac_se = math.sqrt(hac_var / t) if hac_var > 0.0 else 0.0
    hac_t_stat = (mean / hac_se) if hac_se > 0.0 else 0.0
    lrv_ratio = (hac_var / gamma_0) if gamma_0 > 0.0 else 1.0

    return {
        "t": t,
        "mean": mean,
        "sample_var": s2,
        "gamma_0": gamma_0,
        "hac_var": hac_var,
        "hac_se": hac_se,
        "hac_t_stat": hac_t_stat,
        "naive_se": naive_se,
        "naive_t_stat": naive_t_stat,
        "long_run_var_ratio": lrv_ratio,
        "max_lag": lag,
    }


def _linear_quantile(sorted_vals, q):
    """Linear-interpolation quantile on a pre-sorted non-empty list."""
    n = len(sorted_vals)
    if n == 1:
        return sorted_vals[0]
    pos = q * (n - 1)
    lo = int(math.floor(pos))
    hi = int(math.ceil(pos))
    if lo == hi:
        return sorted_vals[lo]
    frac = pos - lo
    return sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac


def stationary_block_bootstrap(series, *, avg_block_len=4.0, n_boot=2000, seed=42):
    """Politis-Romano (1994) circular stationary block bootstrap with geometric block lengths.

    Returns deterministic 95% confidence intervals (lower/upper) for mean, total,
    and per-unit Sharpe ratio, plus two-sided null p-value and one-sided H0: mean <= 0
    non-positive probability.
    """
    vals = _validate_finite_series(series, min_len=3, name="stationary_block_bootstrap")
    if not math.isfinite(float(avg_block_len)) or float(avg_block_len) < 1.0:
        raise ValueError("avg_block_len must be finite and >= 1.0")
    if isinstance(n_boot, bool) or not isinstance(n_boot, int) or n_boot < 1:
        raise ValueError("n_boot must be a positive integer")

    t = len(vals)
    obs_total = math.fsum(vals)
    obs_mean = obs_total / t
    obs_mom = series_moments(vals)
    obs_sharpe = obs_mom["sr"]

    p_restart = min(1.0, 1.0 / float(avg_block_len))
    rng = random.Random(seed)
    boot_means = []
    boot_totals = []
    boot_sharpes = []

    for _ in range(n_boot):
        idx = rng.randrange(t)
        s1 = 0.0
        s2_raw = 0.0
        for step in range(t):
            if step > 0:
                if rng.random() < p_restart:
                    idx = rng.randrange(t)
                else:
                    idx = (idx + 1) % t
            v = vals[idx]
            s1 += v
            s2_raw += v * v
        b_mean = s1 / t
        b_var = max(0.0, (s2_raw - (s1 * s1) / t) / (t - 1))
        b_std = math.sqrt(b_var)
        b_sharpe = (b_mean / b_std) if b_std > 1e-15 else 0.0
        boot_means.append(b_mean)
        boot_totals.append(s1)
        boot_sharpes.append(b_sharpe)

    sorted_means = sorted(boot_means)
    sorted_totals = sorted(boot_totals)
    sorted_sharpes = sorted(boot_sharpes)

    # Centered bootstrap test for H0: mean == 0 vs two-sided alternative, plus H0: mean <= 0.
    p_two_sided = sum(1 for m in boot_means if abs(m - obs_mean) >= abs(obs_mean)) / n_boot
    p_nonpositive = sum(1 for m in boot_means if m <= 0.0) / n_boot

    return {
        "method": "politis_romano_stationary_block_bootstrap",
        "t": t,
        "avg_block_len": float(avg_block_len),
        "restart_prob_p": p_restart,
        "n_boot": n_boot,
        "seed": seed,
        "observed_mean": obs_mean,
        "observed_total": obs_total,
        "observed_sharpe": obs_sharpe,
        "mean_ci95_lower": _linear_quantile(sorted_means, 0.025),
        "mean_ci95_upper": _linear_quantile(sorted_means, 0.975),
        "total_ci95_lower": _linear_quantile(sorted_totals, 0.025),
        "total_ci95_upper": _linear_quantile(sorted_totals, 0.975),
        "sharpe_ci95_lower": _linear_quantile(sorted_sharpes, 0.025),
        "sharpe_ci95_upper": _linear_quantile(sorted_sharpes, 0.975),
        "p_value": p_two_sided,
        "prob_mean_nonpositive": p_nonpositive,
    }


def risk_adjusted_metrics(period_pnl, *, initial_capital=500.0):
    """Compute per-10h-decision-unit risk-adjusted metrics without 252-day annualization.

    Drawdown percentage and Ulcer Index are expressed in percent `[0, 100]` relative to
    running peak equity (`initial_capital + cumulative PnL`), while `underwater_series`
    is negative percentage drawdown (`<= 0.0`) at each 10h window.
    """
    vals = _validate_finite_series(period_pnl, min_len=1, name="period_pnl")
    cap = float(initial_capital)
    if not math.isfinite(cap) or cap <= 0.0:
        raise ValueError("initial_capital must be finite and > 0")

    t = len(vals)
    total_pnl = math.fsum(vals)
    mean_pnl = total_pnl / t

    equity = cap
    peak = cap
    equity_series = []
    underwater_series = []
    dd_usd_series = []
    dd_pct_pos_series = []
    longest_uw = 0
    cur_uw = 0

    for x in vals:
        equity += x
        if equity >= peak:
            peak = equity
            cur_uw = 0
        else:
            cur_uw += 1
            if cur_uw > longest_uw:
                longest_uw = cur_uw
        dd_usd = max(0.0, peak - equity)
        dd_pct = (dd_usd / peak) * 100.0 if peak > 0.0 else 0.0
        equity_series.append(equity)
        dd_usd_series.append(dd_usd)
        dd_pct_pos_series.append(dd_pct)
        underwater_series.append(-dd_pct if dd_pct > 0.0 else 0.0)

    max_dd_usd = max(dd_usd_series)
    max_dd_pct = max(dd_pct_pos_series)
    ulcer_index = math.sqrt(math.fsum(d * d for d in dd_pct_pos_series) / t)

    downside_sq = math.fsum((min(0.0, x)) ** 2 for x in vals) / t
    downside_dev = math.sqrt(downside_sq)
    sortino = (mean_pnl / downside_dev) if downside_dev > 0.0 else None

    mean_return_pct = (mean_pnl / cap) * 100.0
    total_return_pct = (total_pnl / cap) * 100.0
    calmar = (mean_return_pct / max_dd_pct) if max_dd_pct > 0.0 else None

    wins = sum(1 for x in vals if x > 0.0)
    win_rate = wins / t
    gross_profit = math.fsum(x for x in vals if x > 0.0)
    gross_loss = math.fsum(-x for x in vals if x < 0.0)
    profit_factor = (gross_profit / gross_loss) if gross_loss > 0.0 else None

    return {
        "unit": "10h_independent_window",
        "windows": t,
        "initial_capital": cap,
        "total_pnl_usd": total_pnl,
        "mean_pnl_usd": mean_pnl,
        "total_return_pct": total_return_pct,
        "mean_return_pct": mean_return_pct,
        "sortino": sortino,
        "calmar": calmar,
        "ulcer_index": ulcer_index,
        "max_drawdown_usd": max_dd_usd,
        "max_drawdown_pct": max_dd_pct,
        "longest_underwater_windows": longest_uw,
        "win_rate": win_rate,
        "profit_factor": profit_factor,
        "underwater_series": underwater_series,
        "equity_series": equity_series,
    }


def collect_local_multiple_testing_audit(base_dir: Path, research_dir: Path | None = None):
    """Run read-only DSR / MinTRL / CSCV PBO over local `.agent-state/` retrospective campaigns."""
    out = {"cohorts": {}, "methodology_inventory_records": 0}

    # 1. Early Jan-Apr 4-coin cross-sectional (fixed momentum vs reversal vs risk_scaled across 209 covered).
    early_path = base_dir / "early_rank_2026_v1" / "units.json"
    if early_path.is_file():
        rows = json.loads(early_path.read_text())["rows"]
        arms = ("fixed", "reverse_fixed", "risk_scaled")
        covered = sorted(
            (r for r in rows if all(r.get("arms", {}).get(a, {}).get("net") is not None for a in arms)),
            key=lambda r: r["start"],
        )
        if len(covered) >= 24:
            series = {a: [float(r["arms"][a]["net"]) for r in covered] for a in arms}
            dsr = deflated_sharpe_report(series)
            pbo = cscv_pbo(series, num_blocks=8)
            out["cohorts"]["early_rank_2026_3arms"] = {
                "dsr": dsr,
                "cscv": pbo,
                "net_sum_by_arm": {a: sum(series[a]) for a in arms},
                "scheduled": len(rows),
                "zero_capacity_by_arm": {a: sum(not r["arms"][a]["active"] for r in covered) for a in arms},
            }

    # 2. Cross-domain carry 78 temporal (4 funding/basis strategies across 4 symbols).
    bh_path = base_dir / "basis_hours_v2" / "units.json"
    if bh_path.is_file():
        rows = json.loads(bh_path.read_text())
        by_track = defaultdict(list)
        for row in rows:
            if row.get("split") in {"temporal", "late"}:
                by_track[row["track"]].append(row)
        for track, roster in sorted(by_track.items()):
            trials = defaultdict(dict)
            starts = sorted({r["start"] for r in roster})
            for row in roster:
                trial = trials[(row["sym"], row["arm"])]
                if row["start"] in trial:
                    raise ValueError("duplicate track, market, arm and start in carry inventory")
                trial[row["start"]] = row.get("net025")
            common = [t for t in starts if all(values.get(t) is not None for values in trials.values())]
            aligned = {f"{sym}_{arm}": [float(values[t]) for t in common] for (sym, arm), values in trials.items()}
            constant = sorted(name for name, values in aligned.items() if len(set(values)) <= 1)
            cohort = {
                "track": track, "scheduled": len(starts), "common": len(common), "constant_trials": constant,
                "missing_by_trial": {f"{sym}_{arm}": sum(values.get(t) is None for t in starts)
                                     for (sym, arm), values in trials.items()},
            }
            varying = {name: values for name, values in aligned.items() if name not in constant}
            if len(varying) >= 2 and len(common) >= 16:
                cohort.update(dsr=deflated_sharpe_report(varying), cscv=cscv_pbo(varying, num_blocks=8))
            key = "basis_hours_v2_temporal" if track == "arb" else f"basis_hours_v2_temporal_{track}"
            out["cohorts"][key] = cohort

    # 3. Codex Sprint 8 Core BTC $1,000 / 25x capital transfer OOS vs non-Taiwan generalization check.
    cap_dir = base_dir / "sprint8_capital_transfer_v2"
    if cap_dir.is_dir():
        existing_files = sorted(cap_dir.glob("existing-*.json"))
        fresh_files = sorted(cap_dir.glob("fresh-*.json"))
        cap_rows = []
        if existing_files:
            cap_rows.extend(json.loads(existing_files[-1].read_text()).get("rows", []))
        if fresh_files:
            cap_rows.extend(json.loads(fresh_files[-1].read_text()).get("rows", []))
        settled_var = [float(r.get("raw_cash", r["net"])) for r in cap_rows if r.get("status") == "settled"]
        if len(settled_var) >= 4:
            mom = series_moments(settled_var)
            mom["psr_zero"] = probabilistic_sharpe_ratio(mom, 0.0)
            mom["min_trl_95"] = min_track_record_length(mom, z_target=norm_ppf(0.95), sr_benchmark=0.0)
            out["cohorts"]["sprint8_core_btc_1k_25x_12w"] = mom

    if research_dir is not None:
        inv = research_dir / "methodology_inventory.ndjson"
        if inv.is_file():
            out["methodology_inventory_records"] = sum(1 for ln in inv.read_text().splitlines() if ln.strip())
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summary-dir", type=Path, default=Path(".agent-state/forward_ops_20261118"))
    parser.add_argument("--research-dir", type=Path, default=Path(".agent-state/research"))
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args()
    rep = collect_local_multiple_testing_audit(args.summary_dir, args.research_dir)
    text = json.dumps(rep, indent=2, sort_keys=True)
    if args.output is not None:
        args.output.write_text(text + "\n")
    else:
        print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
