#!/usr/bin/env python3
"""Offline portfolio risk-budgeting and crash stress helpers (`CRASH-IMP-03`).

Pure stdlib implementation for multi-market Carry/Arb sizing and tail risk checks:
- Capped inverse-volatility weights
- Crisis correlation floor (`stress_rho_floor`) & Euler risk contributions
- Non-normal empirical Expected Shortfall (CVaR)
- Strictly capped fractional Kelly scaling (`<= max_scale <= 1.0`, `0.0` if `mean <= 0`)
- Real-time drawdown budget brake parity with `src/daily_loss.rs` (`CRASH-IMP-01`)
- 5-dimension perp stress evaluator
"""

from __future__ import annotations

import math
from typing import Any, Sequence

_SYMMETRY_TOL = 1e-6
_DIAG_TOL = 1e-6
_ENTRY_BOUND_TOL = 1e-9
_PSD_EIG_TOL = 1e-8
_STRESS_PSD_TOL = 1e-10
_COND_SINGULAR_RATIO = 1e-12
_JACOBI_MAX_SWEEPS = 100


def _validate_positive_finite(values: Sequence[float], label: str) -> list[float]:
    if not values:
        raise ValueError(f"{label} must be non-empty")
    out = [float(v) for v in values]
    if any(not math.isfinite(v) or v <= 0.0 for v in out):
        raise ValueError(f"{label} must contain positive finite values")
    return out


def _jacobi_symmetric_eigenvalues(matrix: Sequence[Sequence[float]]) -> list[float]:
    """Compute eigenvalues (sorted descending) of a real symmetric matrix via cyclic Jacobi."""
    n = len(matrix)
    if n == 0:
        raise ValueError("matrix must be non-empty")
    mat = [[float(x) for x in row] for row in matrix]
    for i, row in enumerate(mat):
        if len(row) != n:
            raise ValueError(f"matrix row {i} length {len(row)} != {n}")
    for i in range(n):
        for j in range(n):
            val = mat[i][j]
            if not math.isfinite(val):
                raise ValueError(f"matrix[{i}][{j}] must be finite")
            if abs(val - mat[j][i]) > _SYMMETRY_TOL:
                raise ValueError(f"matrix must be symmetric at ({i},{j})")

    if n == 1:
        return [mat[0][0]]

    a = [[0.0] * n for _ in range(n)]
    for i in range(n):
        a[i][i] = mat[i][i]
        for j in range(i + 1, n):
            sym = 0.5 * (mat[i][j] + mat[j][i])
            a[i][j] = sym
            a[j][i] = sym

    converged = False
    last_max_off = 0.0
    last_max_diag = 1.0
    for _ in range(_JACOBI_MAX_SWEEPS):
        max_off = 0.0
        max_diag = 0.0
        for i in range(n):
            max_diag = max(max_diag, abs(a[i][i]))
            for j in range(i + 1, n):
                max_off = max(max_off, abs(a[i][j]))
        last_max_off = max_off
        last_max_diag = max_diag
        if max_off <= 1e-13 * max(max_diag, 1.0):
            converged = True
            break

        for p in range(n):
            for q in range(p + 1, n):
                apq = a[p][q]
                if abs(apq) <= 1e-15:
                    continue
                tau = (a[q][q] - a[p][p]) / (2.0 * apq)
                if tau >= 0.0:
                    t = 1.0 / (tau + math.sqrt(1.0 + tau * tau))
                else:
                    t = -1.0 / (-tau + math.sqrt(1.0 + tau * tau))
                c = 1.0 / math.sqrt(1.0 + t * t)
                s = t * c

                a[p][p] -= t * apq
                a[q][q] += t * apq
                a[p][q] = 0.0
                a[q][p] = 0.0

                for k in range(n):
                    if k == p or k == q:
                        continue
                    akp = a[k][p]
                    akq = a[k][q]
                    new_kp = c * akp - s * akq
                    new_kq = s * akp + c * akq
                    a[k][p] = new_kp
                    a[p][k] = new_kp
                    a[k][q] = new_kq
                    a[q][k] = new_kq

    if not converged:
        max_off = 0.0
        max_diag = 0.0
        for i in range(n):
            max_diag = max(max_diag, abs(a[i][i]))
            for j in range(i + 1, n):
                max_off = max(max_off, abs(a[i][j]))
        last_max_off = max_off
        last_max_diag = max_diag
        if last_max_off > 1e-7 * max(last_max_diag, 1.0):
            raise ValueError(f"Jacobi eigensolver did not converge (max_off={last_max_off:.6e})")

    eigs = [a[i][i] for i in range(n)]
    if any(not math.isfinite(ev) for ev in eigs):
        raise ValueError("eigensolver produced non-finite eigenvalue")
    eigs.sort(reverse=True)
    return eigs


def is_positive_semidefinite(matrix: Sequence[Sequence[float]], tol: float = _PSD_EIG_TOL) -> bool:
    """Return True if symmetric `matrix` has minimum eigenvalue >= -tol."""
    if not math.isfinite(tol) or tol < 0.0:
        raise ValueError("tol must be non-negative and finite")
    eigs = _jacobi_symmetric_eigenvalues(matrix)
    return eigs[-1] >= -tol


def _validate_corr_structure(corr: Sequence[Sequence[float]], n: int) -> list[list[float]]:
    if n == 0 or len(corr) != n:
        raise ValueError(f"corr row count {len(corr)} != {n}")
    mat = [[float(x) for x in row] for row in corr]
    for i, row in enumerate(mat):
        if len(row) != n:
            raise ValueError(f"corr row {i} length {len(row)} != {n}")
        if not math.isfinite(row[i]) or abs(row[i] - 1.0) > _DIAG_TOL:
            raise ValueError(f"corr diagonal ({i},{i}) must equal 1.0")
        for j, val in enumerate(row):
            if not math.isfinite(val) or val < -1.0 - _ENTRY_BOUND_TOL or val > 1.0 + _ENTRY_BOUND_TOL:
                raise ValueError(f"corr[{i}][{j}] out of [-1, 1]: {val}")
            if abs(val - mat[j][i]) > _SYMMETRY_TOL:
                raise ValueError(f"corr matrix must be symmetric at ({i},{j})")
    return mat


def _validate_corr_matrix(corr: Sequence[Sequence[float]], n: int) -> list[list[float]]:
    mat = _validate_corr_structure(corr, n)
    eigs = _jacobi_symmetric_eigenvalues(mat)
    if eigs[-1] < -_PSD_EIG_TOL:
        raise ValueError(f"correlation matrix is not positive semi-definite (min_eigenvalue={eigs[-1]:.6e})")
    return mat


def corr_matrix_diagnostics(corr: Sequence[Sequence[float]]) -> dict[str, Any]:
    """Compute spectral conditioning and PC1 variance share diagnostics for a correlation matrix."""
    mat = _validate_corr_structure(corr, len(corr))
    eigs = _jacobi_symmetric_eigenvalues(mat)
    max_eig = eigs[0]
    min_eig = eigs[-1]
    is_psd = min_eig >= -_PSD_EIG_TOL
    cond = (max_eig / min_eig) if (max_eig > 0.0 and min_eig > _COND_SINGULAR_RATIO * max_eig) else None
    pos_sum = sum(max(0.0, v) for v in eigs)
    pc1_share = (max(0.0, max_eig) / pos_sum) if pos_sum > 0.0 else 0.0
    return {
        "dimension": len(eigs),
        "min_eigenvalue": min_eig,
        "max_eigenvalue": max_eig,
        "is_psd": is_psd,
        "condition_number": cond,
        "pc1_variance_share": pc1_share,
        "eigenvalues": eigs,
    }


def inverse_vol_weights(vols: Sequence[float]) -> list[float]:
    """Compute normalized inverse-volatility weights summing to `1.0`."""
    clean = _validate_positive_finite(vols, "vols")
    inv = [1.0 / v for v in clean]
    denom = sum(inv)
    return [x / denom for x in inv]


def stressed_corr_matrix_convex(
    corr: Sequence[Sequence[float]],
    shrinkage_delta: float = 0.70,
) -> list[list[float]]:
    """Convex crisis correlation shrinkage toward 11^T: `(1 - delta) * R + delta * 11^T`."""
    if not math.isfinite(shrinkage_delta) or not (0.0 <= shrinkage_delta <= 1.0):
        raise ValueError("shrinkage_delta must be in [0, 1]")
    mat = _validate_corr_matrix(corr, len(corr))
    n = len(mat)
    return [
        [1.0 if i == j else (1.0 - shrinkage_delta) * mat[i][j] + shrinkage_delta for j in range(n)]
        for i in range(n)
    ]


def _floor_corr_matrix(mat: Sequence[Sequence[float]], floor: float) -> list[list[float]]:
    n = len(mat)
    return [[1.0 if i == j else max(mat[i][j], floor) for j in range(n)] for i in range(n)]


def _bisect_psd_floor(mat: Sequence[Sequence[float]], lo: float, hi: float) -> list[list[float]]:
    for _ in range(52):
        mid = 0.5 * (lo + hi)
        if is_positive_semidefinite(_floor_corr_matrix(mat, mid), tol=_STRESS_PSD_TOL):
            hi = mid
        else:
            lo = mid
    return _floor_corr_matrix(mat, hi)


def stressed_corr_matrix(
    corr: Sequence[Sequence[float]],
    stress_rho_floor: float = 0.70,
) -> list[list[float]]:
    """Lift off-diagonal correlations to >= `stress_rho_floor`, preserving PSD and monotonicity."""
    if not math.isfinite(stress_rho_floor) or not (0.0 <= stress_rho_floor <= 1.0):
        raise ValueError("stress_rho_floor must be in [0, 1]")
    mat = _validate_corr_matrix(corr, len(corr))
    n = len(mat)
    cand = _floor_corr_matrix(mat, stress_rho_floor)
    if is_positive_semidefinite(cand, tol=_STRESS_PSD_TOL):
        return cand

    raw_pts = sorted(
        mat[i][j] for i in range(n) for j in range(i + 1, n) if stress_rho_floor < mat[i][j] < 1.0
    )
    pts: list[float] = []
    for val in raw_pts:
        if not pts or abs(val - pts[-1]) > 1e-15:
            pts.append(val)
    breaks = [stress_rho_floor, *pts, 1.0]

    phi = 0.5 * (math.sqrt(5.0) - 1.0)
    for k in range(len(breaks) - 1):
        lo, hi = breaks[k], breaks[k + 1]
        if hi - lo <= 1e-15:
            continue
        if is_positive_semidefinite(_floor_corr_matrix(mat, hi), tol=_STRESS_PSD_TOL):
            return _bisect_psd_floor(mat, lo, hi)
        ga, gb = lo, hi
        c = gb - phi * (gb - ga)
        d = ga + phi * (gb - ga)
        fc = corr_matrix_diagnostics(_floor_corr_matrix(mat, c))["min_eigenvalue"]
        if fc >= -_STRESS_PSD_TOL:
            return _bisect_psd_floor(mat, lo, c)
        fd = corr_matrix_diagnostics(_floor_corr_matrix(mat, d))["min_eigenvalue"]
        if fd >= -_STRESS_PSD_TOL:
            return _bisect_psd_floor(mat, lo, d)
        for _ in range(32):
            if fc < fd:
                ga = c
                c, fc = d, fd
                d = ga + phi * (gb - ga)
                fd = corr_matrix_diagnostics(_floor_corr_matrix(mat, d))["min_eigenvalue"]
                if fd >= -_STRESS_PSD_TOL:
                    return _bisect_psd_floor(mat, lo, d)
            else:
                gb = d
                d, fd = c, fc
                c = gb - phi * (gb - ga)
                fc = corr_matrix_diagnostics(_floor_corr_matrix(mat, c))["min_eigenvalue"]
                if fc >= -_STRESS_PSD_TOL:
                    return _bisect_psd_floor(mat, lo, c)
            if gb - ga <= 1e-12:
                break
    return _floor_corr_matrix(mat, 1.0)


def constant_correlation_target(corr: Sequence[Sequence[float]]) -> list[list[float]]:
    """Build constant-correlation target matrix F with unit diagonal and average off-diagonal rbar."""
    mat = _validate_corr_structure(corr, len(corr))
    n = len(mat)
    if n == 1:
        return [[1.0]]
    off_sum = sum(mat[i][j] for i in range(n) for j in range(n) if i != j)
    rbar = off_sum / (n * (n - 1))
    return [[1.0 if i == j else rbar for j in range(n)] for i in range(n)]


def sample_corr_and_vols(
    returns_matrix: Sequence[Sequence[float]],
) -> tuple[list[float], list[list[float]]]:
    """Compute sample volatilities (ddof=1) and sample correlation matrix from (T, N) returns."""
    t_obs = len(returns_matrix)
    if t_obs < 2:
        raise ValueError("returns_matrix needs at least 2 time observations")
    rows = [[float(x) for x in row] for row in returns_matrix]
    n_assets = len(rows[0])
    if n_assets < 1:
        raise ValueError("returns_matrix needs at least 1 asset column")
    for t_idx, row in enumerate(rows):
        if len(row) != n_assets:
            raise ValueError(f"returns_matrix row {t_idx} length {len(row)} != {n_assets}")
        if any(not math.isfinite(v) for v in row):
            raise ValueError(f"returns_matrix row {t_idx} contains non-finite values")

    means = [sum(rows[t][i] for t in range(t_obs)) / t_obs for i in range(n_assets)]
    centered = [[rows[t][i] - means[i] for i in range(n_assets)] for t in range(t_obs)]
    pop_vars = [sum(centered[t][i] ** 2 for t in range(t_obs)) / t_obs for i in range(n_assets)]
    for i, vp in enumerate(pop_vars):
        if vp <= 0.0:
            raise ValueError(f"asset column {i} has zero variance")
    pop_stds = [math.sqrt(vp) for vp in pop_vars]
    vols_ddof1 = [math.sqrt(vp * t_obs / (t_obs - 1)) for vp in pop_vars]
    z = [[centered[t][i] / pop_stds[i] for i in range(n_assets)] for t in range(t_obs)]

    corr = [[1.0 if i == j else 0.0 for j in range(n_assets)] for i in range(n_assets)]
    for i in range(n_assets):
        for j in range(i + 1, n_assets):
            c_ij = max(-1.0, min(1.0, sum(z[t][i] * z[t][j] for t in range(t_obs)) / t_obs))
            corr[i][j] = c_ij
            corr[j][i] = c_ij
    return vols_ddof1, corr


def ledoit_wolf_corr_shrinkage(
    returns_matrix: Sequence[Sequence[float]],
    *,
    target: str = "identity",
) -> dict[str, Any]:
    """Zero-DoF Ledoit-Wolf shrinkage on standardized returns (`target` in `'identity'|'constant_corr'`)."""
    if target not in ("identity", "constant_corr"):
        raise ValueError("target must be 'identity' or 'constant_corr'")
    vols_ddof1, sample_corr = sample_corr_and_vols(returns_matrix)
    t_obs = len(returns_matrix)
    n_assets = len(vols_ddof1)
    rows = [[float(x) for x in row] for row in returns_matrix]
    means = [sum(rows[t][i] for t in range(t_obs)) / t_obs for i in range(n_assets)]
    pop_stds = [vols_ddof1[i] * math.sqrt((t_obs - 1) / t_obs) for i in range(n_assets)]
    z = [[(rows[t][i] - means[i]) / pop_stds[i] for i in range(n_assets)] for t in range(t_obs)]

    if target == "identity":
        target_corr = [[1.0 if i == j else 0.0 for j in range(n_assets)] for i in range(n_assets)]
        d2 = sum(
            (sample_corr[i][j] - target_corr[i][j]) ** 2
            for i in range(n_assets)
            for j in range(n_assets)
        ) / n_assets
        sum_s_sq = sum(sample_corr[i][j] ** 2 for i in range(n_assets) for j in range(n_assets))
        sum_norm4 = sum(sum(z[t][i] ** 2 for i in range(n_assets)) ** 2 for t in range(t_obs)) / t_obs
        b2 = (sum_norm4 - sum_s_sq) / (n_assets * t_obs)
        b2 = min(max(b2, 0.0), d2)
        delta = 1.0 if d2 <= 1e-15 else max(0.0, min(1.0, b2 / d2))
    else:
        target_corr = constant_correlation_target(sample_corr)
        gamma = sum(
            (sample_corr[i][j] - target_corr[i][j]) ** 2
            for i in range(n_assets)
            for j in range(n_assets)
            if i != j
        )
        pi = 0.0
        for i in range(n_assets):
            for j in range(n_assets):
                if i == j:
                    continue
                s_ij = sample_corr[i][j]
                pi += sum((z[t][i] * z[t][j] - s_ij) ** 2 for t in range(t_obs)) / t_obs
        delta = 1.0 if gamma <= 1e-15 else max(0.0, min(1.0, (pi / t_obs) / gamma))

    shrunk_corr = [
        [1.0 if i == j else delta * target_corr[i][j] + (1.0 - delta) * sample_corr[i][j] for j in range(n_assets)]
        for i in range(n_assets)
    ]
    return {
        "target": target,
        "t_obs": t_obs,
        "n_assets": n_assets,
        "shrinkage_delta": delta,
        "vols": vols_ddof1,
        "sample_corr": sample_corr,
        "target_corr": target_corr,
        "shrunk_corr": shrunk_corr,
        "diagnostics_raw": corr_matrix_diagnostics(sample_corr),
        "diagnostics_shrunk": corr_matrix_diagnostics(shrunk_corr),
    }


def portfolio_vol_and_rc(
    weights: Sequence[float],
    vols: Sequence[float],
    corr: Sequence[Sequence[float]],
) -> tuple[float, list[float]]:
    """Return `(portfolio_vol, fractional_risk_contributions)` under `corr`."""
    clean_vols = _validate_positive_finite(vols, "vols")
    n = len(clean_vols)
    if len(weights) != n:
        raise ValueError("weights and vols must have equal length")
    w = [float(x) for x in weights]
    if any(not math.isfinite(x) or x < 0.0 for x in w):
        raise ValueError("weights must be non-negative finite values")
    mat = _validate_corr_matrix(corr, n)

    cov_w = [0.0] * n
    for i in range(n):
        acc = 0.0
        for j in range(n):
            acc += clean_vols[i] * clean_vols[j] * mat[i][j] * w[j]
        cov_w[i] = acc
    port_var = sum(w[i] * cov_w[i] for i in range(n))
    if port_var <= 0.0:
        raise ValueError("portfolio variance must be positive")
    port_vol = math.sqrt(port_var)
    rcs = [(w[i] * cov_w[i]) / port_var for i in range(n)]
    return port_vol, rcs


def empirical_var_es(
    returns: Sequence[float],
    alpha: float = 0.975,
) -> tuple[float, float]:
    """Compute non-normal left-tail VaR and Expected Shortfall as positive loss magnitudes."""
    if not returns:
        raise ValueError("returns must be non-empty")
    if not math.isfinite(alpha) or not (0.5 < alpha < 1.0):
        raise ValueError("alpha must be in (0.5, 1.0)")
    clean = [float(r) for r in returns]
    if any(not math.isfinite(r) for r in clean):
        raise ValueError("returns must be finite")
    losses = sorted((-r for r in clean), reverse=True)
    tail_count = max(1, int(math.ceil(round((1.0 - alpha) * len(losses), 12))))
    var_loss = losses[tail_count - 1]
    es_loss = sum(losses[:tail_count]) / tail_count
    return var_loss, es_loss


def capped_fractional_kelly(
    mean_return: float,
    variance: float,
    fraction: float = 0.25,
    max_scale: float = 1.0,
) -> float:
    """Return fractional Kelly sizing strictly capped in `[0.0, max_scale]` (`<= 1.0`)."""
    if not math.isfinite(fraction) or not (0.0 < fraction <= 0.5):
        raise ValueError("fraction must be in (0, 0.5]")
    if not math.isfinite(max_scale) or not (0.0 < max_scale <= 1.0):
        raise ValueError("max_scale must be in (0, 1.0]")
    if not math.isfinite(mean_return) or not math.isfinite(variance):
        raise ValueError("mean_return and variance must be finite")
    if mean_return <= 0.0 or variance <= 0.0:
        return 0.0
    raw = fraction * (mean_return / variance)
    return max(0.0, min(max_scale, raw))


def real_time_drawdown_brake_scale(
    peak_equity: float,
    equity: float,
    daily_budget_usd: float,
    prev_tier: int = 0,
    *, day_start_equity: float,
) -> tuple[int, float]:
    """Python mirror of `DailyLossGuard` progressive brake (`CRASH-IMP-01`).

    Returns `(next_tier, scale)` with `0.05` recovery hysteresis and strict cap `<= 1.0`.
    """
    if not (math.isfinite(peak_equity) and math.isfinite(equity) and math.isfinite(daily_budget_usd)):
        raise ValueError("inputs must be finite")
    if daily_budget_usd <= 0.0:
        raise ValueError("daily_budget_usd must be positive")
    r_dd = max(0.0, peak_equity - equity) / daily_budget_usd
    if not math.isfinite(day_start_equity) or day_start_equity <= 0:
        raise ValueError("day_start_equity must be positive finite")
    if prev_tier == 4 or equity <= 0 or day_start_equity - equity > daily_budget_usd:
        return 4, 0.0
    if r_dd >= 0.75:
        escalated = 3
    elif r_dd >= 0.50:
        escalated = 2
    elif r_dd >= 0.25:
        escalated = 1
    else:
        escalated = 0

    tier = max(0, min(3, prev_tier))
    if escalated >= tier:
        tier = escalated
    else:
        if tier == 3 and r_dd < 0.70:
            tier = 2
        if tier == 2 and r_dd < 0.45:
            tier = 1
        if tier == 1 and r_dd < 0.20:
            tier = 0
    scale = {0: 1.0, 1: 0.75, 2: 0.50, 3: 0.25}[tier]
    return tier, scale


def evaluate_perp_stress_scenarios(
    gross_notional_usd: float,
    leg_vols: Sequence[float],
    weights: Sequence[float],
    corr: Sequence[Sequence[float]],
    *,
    basis_shock_bps: float = 40.0,
    hedge_lag_slip_bps: float = 15.0,
    depth_drop_frac: float = 0.80,
    funding_flip_bps_10h: float = 10.0,
    stress_rho_floor: float = 0.70,
) -> dict[str, float]:
    """Evaluate 5-dimension perp stress loss and crisis volatility amplification."""
    if not math.isfinite(gross_notional_usd) or gross_notional_usd <= 0.0:
        raise ValueError("gross_notional_usd must be positive finite")
    if not (0.0 <= depth_drop_frac < 1.0):
        raise ValueError("depth_drop_frac must be in [0, 1)")
    base_vol, _ = portfolio_vol_and_rc(weights, leg_vols, corr)
    stress_corr = stressed_corr_matrix(corr, stress_rho_floor=stress_rho_floor)
    stress_vol, stress_rc = portfolio_vol_and_rc(weights, leg_vols, stress_corr)

    basis_loss_usd = gross_notional_usd * max(0.0, basis_shock_bps) / 1e4
    # Thin-depth multiplier penalizes hedge execution slippage as L1-L3 depth evaporates.
    thin_slip_mult = 1.0 / max(0.10, 1.0 - depth_drop_frac)
    hedge_lag_loss_usd = gross_notional_usd * max(0.0, hedge_lag_slip_bps) * thin_slip_mult / 1e4
    funding_flip_loss_usd = gross_notional_usd * max(0.0, funding_flip_bps_10h) / 1e4
    return {
        "base_portfolio_vol": base_vol,
        "stressed_portfolio_vol": stress_vol,
        "vol_stress_multiplier": stress_vol / base_vol,
        "max_stressed_rc": max(stress_rc),
        "basis_shock_loss_usd": basis_loss_usd,
        "thin_hedge_lag_loss_usd": hedge_lag_loss_usd,
        "funding_flip_10h_loss_usd": funding_flip_loss_usd,
        "combined_crash_loss_usd": basis_loss_usd + hedge_lag_loss_usd + funding_flip_loss_usd,
    }
