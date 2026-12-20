#!/usr/bin/env python3
"""Read-only local MCP server for AlephTX quantitative audits and research history.

Pure Python stdlib (`python3 -S` safe, zero external MCP/scientific dependencies).
Speaks JSON-RPC 2.0 over stdio and wraps AlephTX's audited math modules:
  - `scripts/audit_multiple_testing_overfitting.py`
  - `scripts/portfolio_risk_budget.py`
  - exact perp turnover/fee/funding/impact calculators
"""

from __future__ import annotations

import json
import math
import sys
import traceback
from functools import partial
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from audit_multiple_testing_overfitting import (  # noqa: E402
    EULER_MASCHERONI,
    cscv_pbo,
    deflated_sharpe_report,
    engle_granger_coint_test,
    min_track_record_length,
    newey_west_t_stat,
    norm_ppf,
    probabilistic_sharpe_ratio,
    purged_embargoed_cscv_pbo,
    risk_adjusted_metrics,
    series_moments,
    stationary_block_bootstrap,
)
from dead_hypothesis_gate import query_research_memory  # noqa: E402
from portfolio_risk_budget import (  # noqa: E402
    capped_fractional_kelly,
    corr_matrix_diagnostics,
    empirical_var_es,
    evaluate_perp_stress_scenarios,
    inverse_vol_weights,
    ledoit_wolf_corr_shrinkage,
    portfolio_vol_and_rc,
    stressed_corr_matrix,
    stressed_corr_matrix_convex,
)

PROTOCOL_VERSION = "2025-06-18"
SERVER_NAME = "aleph-quant-audit"
SERVER_VERSION = "1.1.0"

INSTRUCTIONS = (
    "AlephTX read-only quantitative audit tools (pure Python stdlib, per-10h decision unit). "
    "Consult query_research_memory before proposing a hypothesis. Results are advisory only. "
    "Use the quantitative tools for DSR/N_eff/MinTRL/CSCV/HAC, "
    "PSD correlation diagnostics, Ledoit-Wolf shrinkage, empirical ES/Kelly, cointegration, "
    "perp turnover wear ($/M), funding conversion, and square-root capacity estimates."
)


def _finite(val: float, name: str) -> float:
    if isinstance(val, bool):
        raise ValueError(f"{name} must be a real number, not bool")
    f = float(val)
    if not math.isfinite(f):
        raise ValueError(f"{name} must be finite")
    return f


def _strict_int(val: Any, name: str, minimum: int = 1, maximum: int | None = None) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val < minimum:
        raise ValueError(f"{name} must be an integer >= {minimum}")
    if maximum is not None and val > maximum:
        raise ValueError(f"{name} must be <= {maximum}")
    return val


def _sanitize_json_value(value: Any) -> Any:
    if isinstance(value, bool) or value is None or isinstance(value, (int, str)):
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError(f"non-finite float output encountered: {value!r}")
        return value
    if isinstance(value, Mapping):
        return {str(k): _sanitize_json_value(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_sanitize_json_value(v) for v in value]
    return str(value)


def audit_series_stats(
    window_pnls: Sequence[float],
    initial_capital: float = 500.0,
    hac_max_lag: int | None = None,
    bootstrap_block_len: float = 4.0,
    bootstrap_n: int = 2000,
    bootstrap_seed: int = 42,
    m_cum: int | None = None,
) -> dict[str, Any]:
    """Compute per-10h moments, PSR(0), MinTRL(95%), Newey-West HAC, block bootstrap, and risk ratios."""
    vals = [_finite(x, "window_pnls") for x in window_pnls]
    moments = series_moments(vals)
    psr_zero = probabilistic_sharpe_ratio(moments, 0.0)
    min_trl_95 = min_track_record_length(moments, z_target=norm_ppf(0.95), sr_benchmark=0.0)
    min_trl_t2 = min_track_record_length(moments, z_target=2.0, sr_benchmark=0.0)
    hac = newey_west_t_stat(vals, max_lag=hac_max_lag)
    n_boot = _strict_int(bootstrap_n, "bootstrap_n", minimum=1, maximum=100_000)
    seed_int = _strict_int(bootstrap_seed, "bootstrap_seed", minimum=-((1 << 63)), maximum=(1 << 63) - 1)
    boot = stationary_block_bootstrap(
        vals,
        avg_block_len=float(bootstrap_block_len),
        n_boot=n_boot,
        seed=seed_int,
    )
    risk = risk_adjusted_metrics(vals, initial_capital=float(initial_capital))

    dsr_mcum = None
    sr_thresh_mcum = None
    if m_cum is not None:
        m_cum = _strict_int(m_cum, "m_cum", minimum=1)
        if m_cum > 1:
            z1 = norm_ppf(1.0 - 1.0 / m_cum)
            z2 = norm_ppf(1.0 - 1.0 / (m_cum * math.e))
            sr_thresh_mcum = max(
                0.0,
                ((1.0 - EULER_MASCHERONI) * z1 + EULER_MASCHERONI * z2)
                / math.sqrt(max(len(vals) - 1, 1)),
            )
            dsr_mcum = probabilistic_sharpe_ratio(moments, sr_thresh_mcum)
        else:
            sr_thresh_mcum = 0.0
            dsr_mcum = psr_zero

    return {
        "decision_unit": "per_window_no_252_annualization",
        "moments": moments,
        "psr_zero": psr_zero,
        "min_trl_95": min_trl_95,
        "min_trl_t2": min_trl_t2,
        "m_cum": m_cum,
        "sr_threshold_mcum": sr_thresh_mcum,
        "dsr_mcum": dsr_mcum,
        "hac": hac,
        "bootstrap": boot,
        "risk": risk,
    }


def audit_multiple_testing(
    trials: Mapping[str, Sequence[float]],
    m_cum: int | None = None,
    hypothesis_families: int = 1,
    num_blocks: int | None = None,
    window_intervals_ms: Sequence[Sequence[int]] | None = None,
    max_holding_ms: int = 0,
    embargo_ms: int = 0,
) -> dict[str, Any]:
    """Run DSR (with N_eff + optional M_cum floor) and optional CSCV / timestamp-purged CSCV PBO."""
    if not isinstance(trials, Mapping) or len(trials) < 2:
        raise ValueError("trials must be a mapping with at least 2 strategy series")
    clean_trials = {str(k): [_finite(v, f"trials[{k}]") for v in vs] for k, vs in trials.items()}
    m_cum_val = _strict_int(m_cum, "m_cum", minimum=1) if m_cum is not None else None
    families_val = _strict_int(hypothesis_families, "hypothesis_families", minimum=1)
    dsr_rep = deflated_sharpe_report(
        clean_trials,
        m_cum=m_cum_val,
        hypothesis_families=families_val,
    )

    t_len = dsr_rep["windows"]
    cscv_rep: dict[str, Any] | None = None
    if window_intervals_ms is not None:
        intervals = []
        for pair in window_intervals_ms:
            if len(pair) != 2:
                raise ValueError("each window_intervals_ms entry must be [start_ms, end_ms]")
            intervals.append((_strict_int(pair[0], "start_ms", minimum=0), _strict_int(pair[1], "end_ms", minimum=0)))
        blocks = (
            _strict_int(num_blocks, "num_blocks", minimum=2, maximum=16)
            if num_blocks is not None
            else min(8, max(4, (t_len // 2) & ~1))
        )
        cscv_rep = purged_embargoed_cscv_pbo(
            clean_trials,
            intervals,
            max_holding_ms=_strict_int(max_holding_ms, "max_holding_ms", minimum=0),
            embargo_ms=_strict_int(embargo_ms, "embargo_ms", minimum=0),
            num_blocks=blocks,
        )
    elif num_blocks is not None:
        cscv_rep = cscv_pbo(clean_trials, num_blocks=_strict_int(num_blocks, "num_blocks", minimum=2, maximum=16))
    elif t_len >= 8:
        auto_blocks = min(8, t_len // 2)
        if auto_blocks % 2 == 1:
            auto_blocks -= 1
        if auto_blocks >= 4:
            cscv_rep = cscv_pbo(clean_trials, num_blocks=auto_blocks)

    return {"deflated_sharpe": dsr_rep, "cscv_pbo": cscv_rep}


def audit_corr_and_shrinkage(
    corr: Sequence[Sequence[float]] | None = None,
    returns_matrix: Sequence[Sequence[float]] | None = None,
    target: str = "identity",
    stress_rho_floor: float = 0.70,
    convex_delta: float | None = None,
) -> dict[str, Any]:
    """Run PSD/spectral diagnostics, Ledoit-Wolf correlation shrinkage, and PSD-safe crisis stress."""
    if corr is None and returns_matrix is None:
        raise ValueError("at least one of `corr` or `returns_matrix` must be provided")

    shrinkage_rep: dict[str, Any] | None = None
    if returns_matrix is not None:
        shrinkage_rep = ledoit_wolf_corr_shrinkage(returns_matrix, target=target)

    active_corr: Sequence[Sequence[float]] = (
        corr if corr is not None else shrinkage_rep["shrunk_corr"]  # type: ignore[index]
    )
    input_diag = corr_matrix_diagnostics(active_corr)
    result: dict[str, Any] = {
        "input_diagnostics": input_diag,
        "ledoit_wolf": shrinkage_rep,
        "stressed_corr": None,
        "stressed_diagnostics": None,
        "stressed_corr_convex": None,
    }
    if input_diag["is_psd"]:
        stressed = stressed_corr_matrix(active_corr, stress_rho_floor=float(stress_rho_floor))
        result["stressed_corr"] = stressed
        result["stressed_diagnostics"] = corr_matrix_diagnostics(stressed)
        if convex_delta is not None:
            result["stressed_corr_convex"] = stressed_corr_matrix_convex(
                active_corr, shrinkage_delta=float(convex_delta)
            )
    return result


def audit_portfolio_risk_budget(
    vols: Sequence[float],
    corr: Sequence[Sequence[float]],
    historical_portfolio_returns: Sequence[float],
    mean_return: float,
    variance: float,
    gross_notional_usd: float = 1000.0,
    alpha: float = 0.975,
    kelly_fraction: float = 0.25,
    max_kelly_scale: float = 1.0,
    stress_rho_floor: float = 0.70,
    basis_shock_bps: float = 40.0,
    hedge_lag_slip_bps: float = 15.0,
    depth_drop_frac: float = 0.80,
    funding_flip_bps_10h: float = 10.0,
) -> dict[str, Any]:
    """Compute inverse-vol weights, PSD-safe risk contributions, empirical VaR/ES, Kelly scale, and 5D perp stress."""
    weights = inverse_vol_weights(vols)
    base_vol, base_rc = portfolio_vol_and_rc(weights, vols, corr)
    var_loss, es_loss = empirical_var_es(historical_portfolio_returns, alpha=float(alpha))
    kelly_scale = capped_fractional_kelly(
        float(mean_return),
        float(variance),
        fraction=float(kelly_fraction),
        max_scale=float(max_kelly_scale),
    )
    basis_shock = _finite(basis_shock_bps, "basis_shock_bps")
    hedge_lag = _finite(hedge_lag_slip_bps, "hedge_lag_slip_bps")
    depth_drop = _finite(depth_drop_frac, "depth_drop_frac")
    funding_flip = _finite(funding_flip_bps_10h, "funding_flip_bps_10h")
    rho_floor = _finite(stress_rho_floor, "stress_rho_floor")
    if basis_shock < 0.0 or hedge_lag < 0.0 or funding_flip < 0.0:
        raise ValueError("stress bps shocks must be >= 0")
    stress = evaluate_perp_stress_scenarios(
        float(gross_notional_usd),
        vols,
        weights,
        corr,
        basis_shock_bps=basis_shock,
        hedge_lag_slip_bps=hedge_lag,
        depth_drop_frac=depth_drop,
        funding_flip_bps_10h=funding_flip,
        stress_rho_floor=rho_floor,
    )
    return {
        "weights": weights,
        "base_portfolio_vol": base_vol,
        "base_risk_contributions": base_rc,
        "empirical_var_frac": var_loss,
        "empirical_es_frac": es_loss,
        "capped_kelly_scale": kelly_scale,
        "perp_stress": stress,
    }


def audit_cointegration_screen(
    series_a: Sequence[float],
    series_b: Sequence[float],
    lags: int = 0,
    use_log: bool = True,
) -> dict[str, Any]:
    """Screen a candidate pair via Engle-Granger + MacKinnon (2010) critical values + discrete half-life."""
    return engle_granger_coint_test(
        series_a,
        series_b,
        lags=_strict_int(lags, "lags", minimum=0),
        use_log=bool(use_log),
    )


def calc_turnover_and_fee_economics(
    net_pnl_usd: float,
    traded_notional_usd: float,
    maker_fee_bps: float = 0.30,
    taker_fee_bps: float = 0.90,
    taker_share: float = 0.0,
    extra_stress_bps: float = 0.25,
) -> dict[str, float]:
    """Compute exact perp turnover wear ($/M), edge bps, blended fees, and extra-bps stress."""
    pnl = _finite(net_pnl_usd, "net_pnl_usd")
    notional = _finite(traded_notional_usd, "traded_notional_usd")
    if notional <= 0.0:
        raise ValueError("traded_notional_usd must be > 0")
    mk_bps = _finite(maker_fee_bps, "maker_fee_bps")
    tk_bps = _finite(taker_fee_bps, "taker_fee_bps")
    tk_share = _finite(taker_share, "taker_share")
    if not (0.0 <= tk_share <= 1.0):
        raise ValueError("taker_share must be in [0, 1]")
    stress_bps = _finite(extra_stress_bps, "extra_stress_bps")

    blended_one_side = (1.0 - tk_share) * mk_bps + tk_share * tk_bps
    edge_bps = (pnl / notional) * 1e4
    wear_usd_per_m = -pnl / (notional / 1e6)
    fee_cost_usd_per_m = blended_one_side * 100.0
    extra_cost_usd = notional * stress_bps / 1e4
    stressed_pnl = pnl - extra_cost_usd
    stressed_wear_usd_per_m = -stressed_pnl / (notional / 1e6)
    return {
        "net_pnl_usd": pnl,
        "traded_notional_usd": notional,
        "edge_bps": edge_bps,
        "wear_usd_per_m": wear_usd_per_m,
        "blended_one_side_fee_bps": blended_one_side,
        "blended_roundtrip_fee_bps": 2.0 * blended_one_side,
        "fee_cost_usd_per_m": fee_cost_usd_per_m,
        "extra_stress_bps": stress_bps,
        "stressed_net_pnl_usd": stressed_pnl,
        "stressed_wear_usd_per_m": stressed_wear_usd_per_m,
        "breakeven_extra_bps": edge_bps,
    }


def calc_funding_rate_convert(rate_decimal: float, interval_ms: int = 3_600_000) -> dict[str, float]:
    """Convert a native per-interval decimal funding rate into bps/interval, bps/hour, bps/day, and APR%."""
    rate = _finite(rate_decimal, "rate_decimal")
    if isinstance(interval_ms, bool) or not isinstance(interval_ms, int) or interval_ms <= 0:
        raise ValueError("interval_ms must be a positive integer")
    intervals_per_hour = 3_600_000.0 / float(interval_ms)
    bps_per_interval = rate * 1e4
    bps_per_hour = bps_per_interval * intervals_per_hour
    bps_per_day = bps_per_hour * 24.0
    apr_pct = rate * intervals_per_hour * 24.0 * 365.0 * 100.0
    return {
        "rate_decimal": rate,
        "interval_ms": float(interval_ms),
        "bps_per_interval": bps_per_interval,
        "bps_per_hour": bps_per_hour,
        "bps_per_day": bps_per_day,
        "apr_pct": apr_pct,
    }


def calc_sqrt_impact_capacity(
    sigma_daily: float,
    order_size_usd: float,
    daily_volume_usd: float,
    y: float = 1.0,
) -> dict[str, float]:
    """Estimate coarse square-root market impact (bps) and participation rate (%) for capacity screening."""
    sig = _finite(sigma_daily, "sigma_daily")
    q = _finite(order_size_usd, "order_size_usd")
    v = _finite(daily_volume_usd, "daily_volume_usd")
    coeff = _finite(y, "y")
    if sig < 0.0 or q < 0.0 or v <= 0.0 or coeff < 0.0:
        raise ValueError("need sigma_daily >= 0, order_size_usd >= 0, daily_volume_usd > 0, y >= 0")
    part_frac = q / v
    impact_frac = coeff * sig * math.sqrt(part_frac)
    return {
        "participation_pct": part_frac * 100.0,
        "impact_frac": impact_frac,
        "impact_bps": impact_frac * 1e4,
        "expected_cost_usd": q * impact_frac,
    }


def _tool_spec(
    fn: Callable[..., Any],
    name: str,
    title: str,
    description: str,
    properties: dict[str, Any],
    required: list[str],
) -> dict[str, Any]:
    return {
        "fn": fn,
        "tool": {
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": False,
            },
        },
    }


def build_tools() -> dict[str, dict[str, Any]]:
    """Build the read-only registry for AlephTX quantitative audits."""
    num_arr = {"type": "array", "items": {"type": "number"}}
    mat_arr = {"type": "array", "items": num_arr}
    label = {"type": "string", "minLength": 1, "maxLength": 96}
    labels = {"type": "array", "items": label, "minItems": 1, "maxItems": 16}
    specs = [
        _tool_spec(
            audit_series_stats,
            "audit_series_stats",
            "AlephTX Series Stats & HAC/Bootstrap",
            (
                "Per-10h-window moments (plug-in biased), PSR(0), MinTRL(95%/t=2), "
                "optional M_cum DSR, Newey-West HAC, stationary block bootstrap, and drawdown ratios."
            ),
            {
                "window_pnls": num_arr,
                "initial_capital": {"type": "number", "default": 500.0},
                "hac_max_lag": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": None},
                "bootstrap_block_len": {"type": "number", "default": 4.0},
                "bootstrap_n": {"type": "integer", "default": 2000},
                "bootstrap_seed": {"type": "integer", "default": 42},
                "m_cum": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": None},
            },
            ["window_pnls"],
        ),
        _tool_spec(
            audit_multiple_testing,
            "audit_multiple_testing",
            "AlephTX Multiple Testing (DSR + CSCV)",
            (
                "Compute correlation-adjusted N_eff, M_cum-floored DSR, "
                "and CSCV or timestamp-aware Purged & Embargoed CSCV PBO."
            ),
            {
                "trials": {"type": "object", "additionalProperties": num_arr},
                "m_cum": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": None},
                "hypothesis_families": {"type": "integer", "default": 1},
                "num_blocks": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": None},
                "window_intervals_ms": {
                    "anyOf": [
                        {"type": "array", "items": {"type": "array", "items": {"type": "integer"}}},
                        {"type": "null"},
                    ],
                    "default": None,
                },
                "max_holding_ms": {"type": "integer", "default": 0},
                "embargo_ms": {"type": "integer", "default": 0},
            },
            ["trials"],
        ),
        _tool_spec(
            audit_corr_and_shrinkage,
            "audit_corr_and_shrinkage",
            "AlephTX Correlation PSD & Ledoit-Wolf",
            (
                "Check PSD/condition number/PC1 variance share, run zero-DoF "
                "Ledoit-Wolf correlation shrinkage, and apply PSD-safe crisis stress."
            ),
            {
                "corr": {"anyOf": [mat_arr, {"type": "null"}], "default": None},
                "returns_matrix": {"anyOf": [mat_arr, {"type": "null"}], "default": None},
                "target": {"type": "string", "enum": ["identity", "constant_corr"], "default": "identity"},
                "stress_rho_floor": {"type": "number", "default": 0.70},
                "convex_delta": {"anyOf": [{"type": "number"}, {"type": "null"}], "default": None},
            },
            [],
        ),
        _tool_spec(
            audit_portfolio_risk_budget,
            "audit_portfolio_risk_budget",
            "AlephTX Portfolio Risk & Stress Budget",
            (
                "Compute inverse-vol weights, PSD-safe Euler risk contributions, "
                "empirical ES/VaR, capped fractional Kelly, and 5D perp crash stress."
            ),
            {
                "vols": num_arr,
                "corr": mat_arr,
                "historical_portfolio_returns": num_arr,
                "mean_return": {"type": "number"},
                "variance": {"type": "number"},
                "gross_notional_usd": {"type": "number", "default": 1000.0},
                "alpha": {"type": "number", "default": 0.975},
                "kelly_fraction": {"type": "number", "default": 0.25},
                "max_kelly_scale": {"type": "number", "default": 1.0},
                "stress_rho_floor": {"type": "number", "default": 0.70},
                "basis_shock_bps": {"type": "number", "default": 40.0},
                "hedge_lag_slip_bps": {"type": "number", "default": 15.0},
                "depth_drop_frac": {"type": "number", "default": 0.80},
                "funding_flip_bps_10h": {"type": "number", "default": 10.0},
            },
            ["vols", "corr", "historical_portfolio_returns", "mean_return", "variance"],
        ),
        _tool_spec(
            audit_cointegration_screen,
            "audit_cointegration_screen",
            "AlephTX Cointegration Pair Screen",
            (
                "Engle-Granger two-step OLS + QR ADF evaluated against "
                "MacKinnon (2010) critical values plus discrete AR(1) half-life."
            ),
            {
                "series_a": num_arr,
                "series_b": num_arr,
                "lags": {"type": "integer", "default": 0},
                "use_log": {"type": "boolean", "default": True},
            },
            ["series_a", "series_b"],
        ),
        _tool_spec(
            calc_turnover_and_fee_economics,
            "calc_turnover_and_fee_economics",
            "AlephTX Turnover Wear & Fee Economics",
            "Compute exact $/M turnover wear, edge bps, maker/taker blended fees, and +extra_bps stressed wear.",
            {
                "net_pnl_usd": {"type": "number"},
                "traded_notional_usd": {"type": "number"},
                "maker_fee_bps": {"type": "number", "default": 0.30},
                "taker_fee_bps": {"type": "number", "default": 0.90},
                "taker_share": {"type": "number", "default": 0.0},
                "extra_stress_bps": {"type": "number", "default": 0.25},
            },
            ["net_pnl_usd", "traded_notional_usd"],
        ),
        _tool_spec(
            calc_funding_rate_convert,
            "calc_funding_rate_convert",
            "AlephTX Funding Rate Converter",
            (
                "Convert a native per-interval decimal funding rate (1h/8h/custom) "
                "to bps/interval, bps/hour, bps/day, and APR%."
            ),
            {
                "rate_decimal": {"type": "number"},
                "interval_ms": {"type": "integer", "default": 3600000},
            },
            ["rate_decimal"],
        ),
        _tool_spec(
            calc_sqrt_impact_capacity,
            "calc_sqrt_impact_capacity",
            "AlephTX Square-Root Capacity Screener",
            "Estimate coarse square-root impact (bps), dollar impact cost, and daily volume participation percentage.",
            {
                "sigma_daily": {"type": "number"},
                "order_size_usd": {"type": "number"},
                "daily_volume_usd": {"type": "number"},
                "y": {"type": "number", "default": 1.0},
            },
            ["sigma_daily", "order_size_usd", "daily_volume_usd"],
        ),
        _tool_spec(
            partial(query_research_memory, SCRIPT_DIR.parent),
            "query_research_memory",
            "AlephTX Research Failure History",
            (
                "Require one or more filters. Exact categorical filters, unordered venue set, "
                "all requested failure tags, and keyword fragments of structured labels are combined. "
                "Absent legacy fields remain unknown. Related failures never override the exact family gate."
            ),
            {
                "track": label, "venues": labels, "regime": label, "execution_mode": label,
                "cost_model": label, "failure_tags": labels, "keywords": labels, "evidence_version": label,
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20},
            },
            [],
        ),
    ]
    return {item["tool"]["name"]: item for item in specs}


def call_tool(tools: Mapping[str, dict[str, Any]], name: str, arguments: Any) -> dict[str, Any]:
    entry = tools.get(name)
    if entry is None:
        return {"content": [{"type": "text", "text": f"Unknown tool: {name}"}], "isError": True}
    try:
        if arguments is not None and not isinstance(arguments, Mapping):
            raise TypeError("tool arguments must be an object")
        args = dict(arguments or {})
        raw = entry["fn"](**args)
        payload = _sanitize_json_value(raw)
        text = json.dumps(payload, sort_keys=True, allow_nan=False)
    except Exception as exc:
        return {"content": [{"type": "text", "text": f"{type(exc).__name__}: {exc}"}], "isError": True}
    return {
        "content": [{"type": "text", "text": text}],
        "structuredContent": payload if isinstance(payload, dict) else {"result": payload},
        "isError": False,
    }


def _jsonrpc_error(mid: Any, code: int, message: str) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": mid, "error": {"code": code, "message": message}}


def handle(tools: Mapping[str, dict[str, Any]], msg: Any) -> dict[str, Any] | None:
    if not isinstance(msg, Mapping):
        return _jsonrpc_error(None, -32600, "Invalid Request: expected JSON object")
    method = msg.get("method")
    mid = msg.get("id")
    if mid is None:
        return None
    raw_params = msg.get("params")
    if raw_params is not None and not isinstance(raw_params, Mapping):
        return _jsonrpc_error(mid, -32602, "Invalid params: expected JSON object")
    params = raw_params or {}
    if method == "initialize":
        asked = params.get("protocolVersion") or PROTOCOL_VERSION
        result: dict[str, Any] = {
            "protocolVersion": asked,
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            "instructions": INSTRUCTIONS,
        }
    elif method == "ping":
        result = {}
    elif method == "tools/list":
        result = {"tools": [item["tool"] for item in tools.values()]}
    elif method == "tools/call":
        result = call_tool(tools, str(params.get("name") or ""), params.get("arguments"))
    elif method in ("resources/list", "prompts/list"):
        result = {str(method).split("/")[0]: []}
    else:
        return _jsonrpc_error(mid, -32601, f"Method not found: {method}")
    return {"jsonrpc": "2.0", "id": mid, "result": result}


def serve(stdin: Any = None, stdout: Any = None) -> None:
    in_stream = stdin or sys.stdin
    out_stream = stdout or sys.stdout
    tools = build_tools()
    for line in in_stream:
        stripped = line.strip()
        if not stripped:
            continue
        try:
            msg = json.loads(stripped)
        except json.JSONDecodeError:
            reply: dict[str, Any] | None = {
                "jsonrpc": "2.0",
                "id": None,
                "error": {"code": -32700, "message": "Parse error"},
            }
        else:
            try:
                reply = handle(tools, msg)
            except Exception:
                reply = {
                    "jsonrpc": "2.0",
                    "id": msg.get("id") if isinstance(msg, Mapping) else None,
                    "error": {"code": -32603, "message": traceback.format_exc(limit=2)},
                }
        if reply is not None:
            out_stream.write(json.dumps(reply, allow_nan=False) + "\n")
            out_stream.flush()


def main() -> int:
    serve()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
