#!/usr/bin/env python3
"""Normalized P0 metric scorer and +/-30% notional comparability gate for AlephTX strategies.

Enforces `net / traded_notional` (bp) and `net / roundtrip` / `net / fee` as primary metrics
instead of raw dollar PnL, verifies +/-30% traded-notional comparability before ranking maker
arms, computes OLS `net ~ traded_notional` regression, separates strict `cont == true` basis
windows, checks OFAT monotonicity, and emits strict JSON (`allow_nan=False`).
"""

from __future__ import annotations

import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import re
import sys
from typing import Any, Callable, Sequence

DEFAULT_MAX_NOTIONAL_DIFF_FRAC = 0.30
DEFAULT_MIN_BASIS_ROUNDTRIPS = 30
_UNSET = object()


def require_finite_float(val: Any, name: str) -> float:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        raise ValueError(f"{name} must be a real number, got {type(val).__name__}")
    out = float(val)
    if not math.isfinite(out):
        raise ValueError(f"{name} must be finite, got {val}")
    return out


def _values_match(a: Any, b: Any, *, approx: bool) -> bool:
    if approx:
        tol = max(1e-6, 1e-6 * max(abs(a), abs(b)))
        return abs(a - b) <= tol
    return a == b


def _resolve_consistent(
    prefix: str,
    sources: Sequence[tuple[str, Any]],
    validator: Callable[[Any, str], Any],
    *,
    default: Any = _UNSET,
    approx: bool = False,
) -> Any:
    """Resolve top-level alias and nested replay fields, rejecting contradictions."""
    resolved: list[tuple[str, Any]] = []
    for label, raw_val in sources:
        if raw_val is not None:
            resolved.append((label, validator(raw_val, f"{prefix}.{label}")))
    if not resolved:
        if default is not _UNSET:
            return default
        return validator(None, f"{prefix}.{sources[0][0]}")
    first_label, first_val = resolved[0]
    for other_label, other_val in resolved[1:]:
        if not _values_match(first_val, other_val, approx=approx):
            raise ValueError(
                f"{prefix}.{first_label} disagrees with {other_label}: {first_val!r} != {other_val!r}"
            )
    return first_val


def require_int(val: Any, name: str) -> int:
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"{name} must be an integer, got {type(val).__name__}")
    return val


def require_bool(val: Any, name: str) -> bool:
    if not isinstance(val, bool):
        raise ValueError(f"{name} must be bool, got {type(val).__name__}")
    return val


def require_non_empty_str(val: Any, name: str) -> str:
    if not isinstance(val, str) or not val.strip():
        raise ValueError(f"{name} must be a non-empty string")
    return val.strip()


def _extract_pipeline_row(raw: dict[str, Any], idx: int) -> dict[str, Any]:
    if not isinstance(raw, dict):
        raise ValueError(f"pipeline[{idx}] must be an object")
    prefix = f"pipeline[{idx}]"
    replay = raw.get("replay")
    if replay is not None and not isinstance(replay, dict):
        raise ValueError(f"{prefix}.replay must be an object")
    has_replay = isinstance(replay, dict)
    replay_src = replay if has_replay else {}
    raw_eval_ledger = replay_src.get("eval_ledger")
    if raw_eval_ledger is not None and not isinstance(raw_eval_ledger, dict):
        raise ValueError(f"{prefix}.replay.eval_ledger must be an object")
    eval_ledger_src = raw_eval_ledger if isinstance(raw_eval_ledger, dict) else {}

    net = _resolve_consistent(
        prefix,
        [
            ("net", raw.get("net")),
            (
                "replay.eval_ledger.paired_cycle_net_cash_usd",
                eval_ledger_src.get("paired_cycle_net_cash_usd"),
            ),
        ],
        require_finite_float,
        approx=True,
    )
    ntl_default: Any = _UNSET
    if has_replay:
        ntl_default = require_finite_float(
            eval_ledger_src.get("passive_exit_notional_usd", 0.0),
            f"{prefix}.replay.eval_ledger.passive_exit_notional_usd",
        ) + require_finite_float(
            eval_ledger_src.get("taker_exit_notional_usd", 0.0),
            f"{prefix}.replay.eval_ledger.taker_exit_notional_usd",
        )
    ntl = _resolve_consistent(
        prefix,
        [
            ("ntl", raw.get("ntl")),
            ("replay.eval_traded_notional_usd", replay_src.get("eval_traded_notional_usd")),
        ],
        require_finite_float,
        default=ntl_default,
        approx=True,
    )
    cyc = _resolve_consistent(
        prefix,
        [
            ("cyc", raw.get("cyc")),
            ("replay.eval_ledger.closed_cycles", eval_ledger_src.get("closed_cycles")),
        ],
        require_int,
        default=0,
    )
    can = _resolve_consistent(
        prefix,
        [("can", raw.get("can")), ("replay.reprice_cancels", replay_src.get("reprice_cancels"))],
        require_int,
        default=0,
    )
    haz = _resolve_consistent(
        prefix,
        [("haz", raw.get("haz")), ("replay.hazard_ioc_fills", replay_src.get("hazard_ioc_fills"))],
        require_int,
        default=0,
    )
    qpres = _resolve_consistent(
        prefix,
        [
            ("qpres", raw.get("qpres")),
            ("replay.queue_preserved_ticks", replay_src.get("queue_preserved_ticks")),
        ],
        require_int,
        default=0,
    )
    cont = _resolve_consistent(
        prefix,
        [
            ("cont", raw.get("cont")),
            ("replay.is_full_10h_continuous", replay_src.get("is_full_10h_continuous")),
        ],
        require_bool,
        default=False,
    )
    pt_fills = _resolve_consistent(
        prefix,
        [
            ("price_through_fills", raw.get("price_through_fills")),
            ("pt_fills", raw.get("pt_fills")),
            ("replay.price_through_fills", replay_src.get("price_through_fills")),
        ],
        require_int,
        default=0,
    )
    sc_fills = _resolve_consistent(
        prefix,
        [
            ("sweep_cleared_fills", raw.get("sweep_cleared_fills")),
            ("sc_fills", raw.get("sc_fills")),
            ("replay.sweep_cleared_fills", replay_src.get("sweep_cleared_fills")),
        ],
        require_int,
        default=0,
    )
    st_fills = _resolve_consistent(
        prefix,
        [
            ("sweep_touch_fills", raw.get("sweep_touch_fills")),
            ("st_fills", raw.get("st_fills")),
            ("replay.sweep_touch_fills", replay_src.get("sweep_touch_fills")),
        ],
        require_int,
        default=0,
    )
    tr_fills = _resolve_consistent(
        prefix,
        [
            ("stride_touch_fills", raw.get("stride_touch_fills")),
            ("tr_fills", raw.get("tr_fills")),
            ("replay.stride_touch_fills", replay_src.get("stride_touch_fills")),
        ],
        require_int,
        default=0,
    )
    buy_sweeps = _resolve_consistent(
        prefix,
        [
            ("inferred_buy_sweeps", raw.get("inferred_buy_sweeps")),
            ("buy_sweeps", raw.get("buy_sweeps")),
        ],
        require_int,
        default=0,
    )
    sell_sweeps = _resolve_consistent(
        prefix,
        [
            ("inferred_sell_sweeps", raw.get("inferred_sell_sweeps")),
            ("sell_sweeps", raw.get("sell_sweeps")),
        ],
        require_int,
        default=0,
    )
    mk_usd = _resolve_consistent(
        prefix,
        [
            ("markout_1s_usd", raw.get("markout_1s_usd")),
            (
                "replay.eval_ledger.cumulative_1s_markout_usd",
                eval_ledger_src.get("cumulative_1s_markout_usd"),
            ),
        ],
        require_finite_float,
        default=None,
        approx=True,
    )
    if mk_usd is None and raw.get("markout_1s_bps") is not None:
        mk_bps = require_finite_float(raw["markout_1s_bps"], f"{prefix}.markout_1s_bps")
        mk_usd = mk_bps * ntl / 10_000.0

    component_specs = (
        ("spread_capture_usd", ("spread_capture_usd", "spr")),
        ("holding_drift_usd", ("holding_drift_usd", "drft")),
        ("passive_exit_pnl_usd", ("passive_exit_pnl_usd", "pex")),
        ("taker_exit_slippage_usd", ("taker_exit_slippage_usd", "tslp")),
        ("funding_cash_usd", ("funding_cash_usd", "funding_usd")),
        ("paired_cycle_fees_usd", ("paired_cycle_fees_usd", "paired_fees_usd")),
        ("passive_exit_notional_usd", ("passive_exit_notional_usd",)),
        ("taker_exit_notional_usd", ("taker_exit_notional_usd",)),
    )
    components: dict[str, float | None] = {}
    for canonical, keys in component_specs:
        sources = [
            *((k, raw.get(k)) for k in keys),
            *((f"replay.eval_ledger.{k}", eval_ledger_src.get(k)) for k in keys),
        ]
        components[canonical] = _resolve_consistent(
            prefix, sources, require_finite_float, default=None, approx=True
        )
    for ntl_key in ("passive_exit_notional_usd", "taker_exit_notional_usd"):
        ntl_val = components[ntl_key]
        if ntl_val is not None and ntl_val < 0.0:
            raise ValueError(f"pipeline[{idx}].{ntl_key} must be >= 0, got {ntl_val}")
    id_keys = (
        "spread_capture_usd",
        "holding_drift_usd",
        "passive_exit_pnl_usd",
        "taker_exit_slippage_usd",
        "funding_cash_usd",
        "paired_cycle_fees_usd",
    )
    if all(components[k] is not None for k in id_keys):
        recon = (
            float(components["spread_capture_usd"])  # type: ignore[arg-type]
            + float(components["holding_drift_usd"])  # type: ignore[arg-type]
            + float(components["passive_exit_pnl_usd"])  # type: ignore[arg-type]
            + float(components["taker_exit_slippage_usd"])  # type: ignore[arg-type]
            + float(components["funding_cash_usd"])  # type: ignore[arg-type]
            - float(components["paired_cycle_fees_usd"])  # type: ignore[arg-type]
        )
        tol = max(1e-5, 1e-6 * (abs(net) + abs(ntl) * 1e-4))
        if abs(recon - net) > tol:
            raise ValueError(
                f"pipeline[{idx}] net {net} != ledger cash identity {recon}"
            )

    return {
        "win": require_non_empty_str(raw.get("win"), f"pipeline[{idx}].win"),
        "sym": require_non_empty_str(raw.get("sym"), f"pipeline[{idx}].sym"),
        "arm": require_non_empty_str(raw.get("arm"), f"pipeline[{idx}].arm"),
        "cont": cont,
        "net": net,
        "ntl": ntl,
        "cyc": cyc,
        "can": can,
        "haz": haz,
        "qpres": qpres,
        "price_through_fills": pt_fills,
        "sweep_cleared_fills": sc_fills,
        "sweep_touch_fills": st_fills,
        "stride_touch_fills": tr_fills,
        "inferred_buy_sweeps": buy_sweeps,
        "inferred_sell_sweeps": sell_sweeps,
        "markout_1s_usd": mk_usd,
        **components,
    }


def _optional_int(val: Any, name: str) -> int | None:
    if val is None:
        return None
    out = require_int(val, name)
    if out < 0:
        raise ValueError(f"{name} must be >= 0, got {out}")
    return out


def _extract_basis_row(raw: dict[str, Any], idx: int) -> dict[str, Any]:
    if not isinstance(raw, dict):
        raise ValueError(f"basis[{idx}] must be an object")
    prefix = f"basis[{idx}]"
    replay = raw.get("replay")
    if replay is not None and not isinstance(replay, dict):
        raise ValueError(f"{prefix}.replay must be an object")
    replay_src = replay if isinstance(replay, dict) else {}

    cont = _resolve_consistent(
        prefix,
        [
            ("cont", raw.get("cont")),
            ("replay.is_full_10h_continuous", replay_src.get("is_full_10h_continuous")),
        ],
        require_bool,
    )
    ent = _resolve_consistent(
        prefix,
        [("ent", raw.get("ent")), ("replay.entries_filled", replay_src.get("entries_filled"))],
        require_int,
    )
    ex = _resolve_consistent(
        prefix,
        [("ex", raw.get("ex")), ("replay.exits_filled", replay_src.get("exits_filled"))],
        require_int,
    )
    if ent < 0 or ex < 0:
        raise ValueError(f"{prefix} entries/exits must be >= 0, got ent={ent}, ex={ex}")
    pnl = _resolve_consistent(
        prefix,
        [("pnl", raw.get("pnl")), ("replay.realized_pnl_usd", replay_src.get("realized_pnl_usd"))],
        require_finite_float,
        approx=True,
    )
    fee = _resolve_consistent(
        prefix,
        [("fee", raw.get("fee")), ("replay.fees_usd", replay_src.get("fees_usd"))],
        require_finite_float,
        approx=True,
    )
    net = _resolve_consistent(
        prefix,
        [("net", raw.get("net")), ("replay.net_cash_usd", replay_src.get("net_cash_usd"))],
        require_finite_float,
        approx=True,
    )
    ntl = _resolve_consistent(
        prefix,
        [
            ("ntl", raw.get("ntl")),
            ("traded_notional_usd", raw.get("traded_notional_usd")),
            ("replay.traded_notional_usd", replay_src.get("traded_notional_usd")),
        ],
        require_finite_float,
        default=None,
        approx=True,
    )
    if ntl is not None and ntl < 0.0:
        raise ValueError(f"{prefix}.ntl must be >= 0, got {ntl}")

    tol = max(1e-5, 1e-6 * (abs(net) + abs(pnl) + abs(fee)))
    if abs((pnl - fee) - net) > tol:
        raise ValueError(
            f"{prefix} net {net} != pnl - fee ({pnl} - {fee} = {pnl - fee})"
        )

    non_ro_res = _resolve_consistent(
        prefix,
        [
            ("non_reduce_only_residual_orders", raw.get("non_reduce_only_residual_orders")),
            (
                "replay.non_reduce_only_residual_orders",
                replay_src.get("non_reduce_only_residual_orders"),
            ),
        ],
        _optional_int,
        default=None,
    )
    adl_halts = _resolve_consistent(
        prefix,
        [
            ("adl_halt_count", raw.get("adl_halt_count")),
            ("replay.adl_halt_count", replay_src.get("adl_halt_count")),
        ],
        _optional_int,
        default=None,
    )

    return {
        "win": require_non_empty_str(raw.get("win"), f"basis[{idx}].win"),
        "sym": require_non_empty_str(raw.get("sym"), f"basis[{idx}].sym"),
        "arm": require_non_empty_str(raw.get("arm"), f"basis[{idx}].arm"),
        "cont": cont,
        "ent": ent,
        "ex": ex,
        "pnl": pnl,
        "fee": fee,
        "net": net,
        "ntl": ntl,
        "non_reduce_only_residual_orders": non_ro_res,
        "adl_halt_count": adl_halts,
    }


def compute_net_vs_notional_regression(rows: Sequence[dict[str, Any]]) -> dict[str, Any]:
    n = len(rows)
    if n < 2:
        return {"n": n, "slope_bps": None, "intercept_usd": None, "r_squared": None}
    xs = [r["ntl"] for r in rows]
    ys = [r["net"] for r in rows]
    mx = sum(xs) / n
    my = sum(ys) / n
    sxx = sum((x - mx) ** 2 for x in xs)
    sxy = sum((x - mx) * (y - my) for x, y in zip(xs, ys))
    syy = sum((y - my) ** 2 for y in ys)
    if sxx <= 0.0:
        return {"n": n, "slope_bps": None, "intercept_usd": None, "r_squared": None}
    slope = sxy / sxx
    intercept = my - slope * mx
    r_squared = (sxy * sxy) / (sxx * syy) if syy > 0.0 else 0.0
    return {
        "n": n,
        "slope_bps": slope * 10_000.0,
        "intercept_usd": intercept,
        "r_squared": r_squared,
    }


def _aggregate_pipeline_group(rows: Sequence[dict[str, Any]]) -> dict[str, Any]:
    net_usd = sum(r["net"] for r in rows)
    ntl_usd = sum(r["ntl"] for r in rows)
    cyc = sum(r["cyc"] for r in rows)
    can = sum(r["can"] for r in rows)
    haz = sum(r["haz"] for r in rows)
    qpres = sum(r["qpres"] for r in rows)
    pt_fills = sum(r["price_through_fills"] for r in rows)
    sc_fills = sum(r["sweep_cleared_fills"] for r in rows)
    st_fills = sum(r["sweep_touch_fills"] for r in rows)
    tr_fills = sum(r["stride_touch_fills"] for r in rows)
    buy_sweeps = sum(r["inferred_buy_sweeps"] for r in rows)
    sell_sweeps = sum(r["inferred_sell_sweeps"] for r in rows)

    all_mk = [r["markout_1s_usd"] for r in rows if r["markout_1s_usd"] is not None]
    mk_bps = (
        (sum(all_mk) / ntl_usd) * 10_000.0
        if len(all_mk) == len(rows) and ntl_usd > 0.0
        else None
    )
    net_bps = (net_usd / ntl_usd) * 10_000.0 if ntl_usd > 0.0 else None

    def _opt_bps(field: str) -> float | None:
        vals = [r[field] for r in rows]
        if any(v is None for v in vals) or ntl_usd <= 0.0:
            return None
        return (sum(float(v) for v in vals) / ntl_usd) * 10_000.0

    spr_bps = _opt_bps("spread_capture_usd")
    drft_bps = _opt_bps("holding_drift_usd")
    pex_bps = _opt_bps("passive_exit_pnl_usd")
    tslp_bps = _opt_bps("taker_exit_slippage_usd")
    fund_bps = _opt_bps("funding_cash_usd")
    pfee_bps = _opt_bps("paired_cycle_fees_usd")
    residual_bps = (
        net_bps - (spr_bps + drft_bps + pex_bps + tslp_bps)
        if net_bps is not None
        and spr_bps is not None
        and drft_bps is not None
        and pex_bps is not None
        and tslp_bps is not None
        else None
    )
    passive_exit_ntls = [r["passive_exit_notional_usd"] for r in rows]
    taker_exit_ntls = [r["taker_exit_notional_usd"] for r in rows]
    if all(v is not None for v in passive_exit_ntls) and all(
        v is not None for v in taker_exit_ntls
    ):
        pex_ntl_sum = sum(float(v) for v in passive_exit_ntls)
        tex_ntl_sum = sum(float(v) for v in taker_exit_ntls)
        exit_ntl_total = pex_ntl_sum + tex_ntl_sum
        taker_exit_share = (
            tex_ntl_sum / exit_ntl_total if exit_ntl_total > 0.0 else None
        )
    else:
        taker_exit_share = None

    return {
        "rows": len(rows),
        "cont_true_rows": sum(1 for r in rows if r["cont"]),
        "net_usd": net_usd,
        "traded_notional_usd": ntl_usd,
        "net_per_notional_bps": net_bps,
        "markout_1s_bps": mk_bps,
        "closed_cycles": cyc,
        "cancels": can,
        "hazard_ioc_fills": haz,
        "queue_preserved_ticks": qpres,
        "price_through_fills": pt_fills,
        "sweep_cleared_fills": sc_fills,
        "sweep_touch_fills": st_fills,
        "stride_touch_fills": tr_fills,
        "inferred_buy_sweeps": buy_sweeps,
        "inferred_sell_sweeps": sell_sweeps,
        "price_through_only_warning": (sc_fills + st_fills + tr_fills) == 0,
        "cash_decomposition": {
            "spread_capture_bps": spr_bps,
            "holding_drift_bps": drft_bps,
            "passive_exit_pnl_bps": pex_bps,
            "taker_exit_slippage_bps": tslp_bps,
            "funding_cash_bps": fund_bps,
            "paired_cycle_fees_bps": pfee_bps,
            "funding_less_paired_fees_residual_bps": residual_bps,
            "funding_and_fees_separated": fund_bps is not None and pfee_bps is not None,
            "taker_exit_notional_share": taker_exit_share,
        },
    }


def _check_unique_window_arms(rows: Sequence[dict[str, Any]], track: str) -> None:
    """Reject duplicate (win, sym, arm) rows within the same track to prevent double-counting."""
    first_indices: dict[tuple[str, str, str], int] = {}
    for idx, row in enumerate(rows):
        key = (row["win"], row["sym"], row["arm"])
        if key in first_indices:
            raise ValueError(
                f"{track}[{idx}] duplicates {track}[{first_indices[key]}] "
                f"for window, symbol and arm {key!r}"
            )
        first_indices[key] = idx


def score_pipeline_rows(
    raw_rows: Sequence[dict[str, Any]],
    baseline_arm: str | None = None,
    max_notional_diff_frac: float = DEFAULT_MAX_NOTIONAL_DIFF_FRAC,
) -> dict[str, Any]:
    rows = [_extract_pipeline_row(r, i) for i, r in enumerate(raw_rows)]
    _check_unique_window_arms(rows, "pipeline")
    if not rows:
        return {"present": False, "rows": 0}

    arms_seen: list[str] = []
    for r in rows:
        if r["arm"] not in arms_seen:
            arms_seen.append(r["arm"])

    chosen_baseline = (
        require_non_empty_str(baseline_arm, "baseline_arm")
        if baseline_arm is not None
        else None
    )
    if chosen_baseline is None:
        for cand in ("A0_base", "S1_base"):
            if cand in arms_seen:
                chosen_baseline = cand
                break
        if chosen_baseline is None:
            chosen_baseline = arms_seen[0]

    by_arm_rows: dict[str, list[dict[str, Any]]] = defaultdict(list)
    by_sym_arm_rows: dict[tuple[str, str], list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        by_arm_rows[r["arm"]].append(r)
        by_sym_arm_rows[(r["sym"], r["arm"])].append(r)

    all_arms = {arm: _aggregate_pipeline_group(rs) for arm, rs in by_arm_rows.items()}
    by_symbol: dict[str, dict[str, Any]] = defaultdict(dict)
    for (sym, arm), rs in sorted(by_sym_arm_rows.items()):
        by_symbol[sym][arm] = _aggregate_pipeline_group(rs)

    def _compare(
        scope: str,
        group_map: dict[str, dict[str, Any]],
        scope_rows: dict[str, list[dict[str, Any]]],
    ) -> list[dict[str, Any]]:
        if chosen_baseline not in group_map:
            return []
        base = group_map[chosen_baseline]
        base_ntl = base["traded_notional_usd"]
        base_bps = base["net_per_notional_bps"]
        cohorts = {
            arm: {(row["win"], row["sym"]) for row in group}
            for arm, group in scope_rows.items()
        }
        base_cohort = cohorts[chosen_baseline]
        comps: list[dict[str, Any]] = []
        for arm, agg in group_map.items():
            if arm == chosen_baseline:
                continue
            arm_ntl = agg["traded_notional_usd"]
            arm_bps = agg["net_per_notional_bps"]
            if base_ntl > 0.0:
                ratio = arm_ntl / base_ntl
                diff_frac = abs(arm_ntl - base_ntl) / base_ntl
                within_notional_band = diff_frac <= max_notional_diff_frac
            else:
                ratio = None
                diff_frac = None
                within_notional_band = False
            matched_cohort = cohorts[arm] == base_cohort
            comparable = matched_cohort and within_notional_band
            if not matched_cohort:
                verdict = "not_comparable_cohort_mismatch"
            elif comparable:
                verdict = "comparable"
            else:
                verdict = "not_comparable_notional_divergence"
            unit_delta_bps = (
                arm_bps - base_bps
                if matched_cohort and arm_bps is not None and base_bps is not None
                else None
            )
            unit_rel_impr = (
                (arm_bps - base_bps) / abs(base_bps)
                if unit_delta_bps is not None and base_bps is not None and abs(base_bps) > 1e-12
                else None
            )
            comps.append(
                {
                    "scope": scope,
                    "baseline_arm": chosen_baseline,
                    "arm": arm,
                    "arm_notional_usd": arm_ntl,
                    "baseline_notional_usd": base_ntl,
                    "notional_ratio": ratio,
                    "notional_diff_frac": diff_frac,
                    "comparable": comparable,
                    "verdict": verdict,
                    "arm_net_per_notional_bps": arm_bps,
                    "baseline_net_per_notional_bps": base_bps,
                    "unit_delta_bps": unit_delta_bps,
                    "unit_relative_improvement_frac": unit_rel_impr,
                }
            )
        return comps

    comparisons = _compare("ALL", all_arms, by_arm_rows)
    for sym in sorted(by_symbol):
        symbol_rows = {arm: by_sym_arm_rows[(sym, arm)] for arm in by_symbol[sym]}
        comparisons.extend(_compare(sym, by_symbol[sym], symbol_rows))

    return {
        "present": True,
        "rows": len(rows),
        "baseline_arm": chosen_baseline,
        "max_notional_diff_frac": max_notional_diff_frac,
        "regression_net_vs_notional": compute_net_vs_notional_regression(rows),
        "all_symbols": all_arms,
        "by_symbol": dict(by_symbol),
        "comparisons": comparisons,
    }


def _aggregate_basis_group(
    rows: Sequence[dict[str, Any]], min_basis_roundtrips: int
) -> dict[str, Any]:
    entries = sum(r["ent"] for r in rows)
    roundtrips = sum(r["ex"] for r in rows)
    pnl_usd = sum(r["pnl"] for r in rows)
    fees_usd = sum(r["fee"] for r in rows)
    net_usd = sum(r["net"] for r in rows)
    wins = sum(1 for r in rows if r["net"] > 0.0)
    net_per_rt = net_usd / roundtrips if roundtrips > 0 else None
    net_to_fee = net_usd / fees_usd if fees_usd > 0.0 else None
    all_ntl = [r["ntl"] for r in rows if r["ntl"] is not None]
    traded_ntl = sum(all_ntl) if len(all_ntl) == len(rows) else None
    net_per_ntl_bps = (
        (net_usd / traded_ntl) * 10_000.0
        if traded_ntl is not None and traded_ntl > 0.0
        else None
    )
    all_non_ro = [
        r["non_reduce_only_residual_orders"]
        for r in rows
        if r.get("non_reduce_only_residual_orders") is not None
    ]
    all_halts = [
        r["adl_halt_count"] for r in rows if r.get("adl_halt_count") is not None
    ]
    return {
        "rows": len(rows),
        "windows": [f"{r['win']}:{r['sym']}" for r in rows],
        "wins": wins,
        "entries": entries,
        "roundtrips": roundtrips,
        "pnl_usd": pnl_usd,
        "fees_usd": fees_usd,
        "net_usd": net_usd,
        "net_per_roundtrip_usd": net_per_rt,
        "net_to_fee_ratio": net_to_fee,
        "traded_notional_usd": traded_ntl,
        "net_per_notional_bps": net_per_ntl_bps,
        "thin_sample_warning": roundtrips < min_basis_roundtrips,
        "non_reduce_only_residual_orders": (
            sum(all_non_ro) if len(all_non_ro) == len(rows) else None
        ),
        "adl_halt_count": sum(all_halts) if len(all_halts) == len(rows) else None,
    }


def _check_basis_ofat_monotonicity(
    arm_aggs: dict[str, dict[str, Any]]
) -> list[dict[str, Any]]:
    series_map: dict[str, list[tuple[float, str]]] = defaultdict(list)
    pat = re.compile(r"^(.+?)_sc(\d+)$")
    for arm in arm_aggs:
        m = pat.match(arm)
        if m:
            prefix, sc_str = m.group(1), m.group(2)
            sc_val = float(sc_str) / 100.0
            series_map[prefix].append((sc_val, arm))

    checks: list[dict[str, Any]] = []
    for prefix, items in sorted(series_map.items()):
        if len(items) < 2:
            continue
        items.sort()
        rts = [arm_aggs[a]["roundtrips"] for _, a in items]
        net_rts = [arm_aggs[a]["net_per_roundtrip_usd"] for _, a in items]
        net_fees = [arm_aggs[a]["net_to_fee_ratio"] for _, a in items]
        rt_non_increasing = all(rts[i] >= rts[i + 1] for i in range(len(rts) - 1))
        valid_nr = [x for x in net_rts if x is not None]
        net_rt_non_decreasing = len(valid_nr) == len(items) and all(
            valid_nr[i] <= valid_nr[i + 1] + 1e-12 for i in range(len(valid_nr) - 1)
        )
        valid_nf = [x for x in net_fees if x is not None]
        net_fee_non_decreasing = len(valid_nf) == len(items) and all(
            valid_nf[i] <= valid_nf[i + 1] + 1e-12 for i in range(len(valid_nf) - 1)
        )
        checks.append(
            {
                "series_prefix": prefix,
                "arms_ordered": [a for _, a in items],
                "spread_coeffs": [sc for sc, _ in items],
                "roundtrips": rts,
                "net_per_roundtrip_usd": net_rts,
                "net_to_fee_ratio": net_fees,
                "roundtrips_monotone_non_increasing": rt_non_increasing,
                "net_per_roundtrip_monotone_non_decreasing": net_rt_non_decreasing,
                "net_to_fee_monotone_non_decreasing": net_fee_non_decreasing,
            }
        )
    return checks


def score_basis_rows(
    raw_rows: Sequence[dict[str, Any]], min_basis_roundtrips: int = DEFAULT_MIN_BASIS_ROUNDTRIPS
) -> dict[str, Any]:
    rows = [_extract_basis_row(r, i) for i, r in enumerate(raw_rows)]
    _check_unique_window_arms(rows, "basis")
    if not rows:
        return {"present": False, "rows": 0}

    def _summarize(subset: Sequence[dict[str, Any]]) -> dict[str, Any]:
        by_arm: dict[str, list[dict[str, Any]]] = defaultdict(list)
        by_sym_arm: dict[tuple[str, str], list[dict[str, Any]]] = defaultdict(list)
        for r in subset:
            by_arm[r["arm"]].append(r)
            by_sym_arm[(r["sym"], r["arm"])].append(r)
        arms_agg = {
            arm: _aggregate_basis_group(rs, min_basis_roundtrips)
            for arm, rs in by_arm.items()
        }
        sym_agg: dict[str, dict[str, Any]] = defaultdict(dict)
        for (sym, arm), rs in sorted(by_sym_arm.items()):
            sym_agg[sym][arm] = _aggregate_basis_group(rs, min_basis_roundtrips)
        return {
            "rows": len(subset),
            "arms": arms_agg,
            "by_symbol": dict(sym_agg),
            "ofat_monotonicity": _check_basis_ofat_monotonicity(arms_agg),
        }

    cont_rows = [r for r in rows if r["cont"]]
    return {
        "present": True,
        "rows": len(rows),
        "min_basis_roundtrips": min_basis_roundtrips,
        "all_windows": _summarize(rows),
        "strict_cont_only": _summarize(cont_rows),
    }


def score_payload(
    payload: dict[str, Any],
    baseline_arm: str | None = None,
    max_notional_diff_frac: float = DEFAULT_MAX_NOTIONAL_DIFF_FRAC,
    min_basis_roundtrips: int = DEFAULT_MIN_BASIS_ROUNDTRIPS,
) -> dict[str, Any]:
    if not isinstance(payload, dict):
        raise ValueError("input JSON root must be an object")
    pipe_raw = payload.get("pipeline", [])
    basis_raw = payload.get("basis", [])
    if not isinstance(pipe_raw, list) or not isinstance(basis_raw, list):
        raise ValueError("pipeline and basis fields must be JSON arrays")
    return {
        "pipeline": score_pipeline_rows(
            pipe_raw,
            baseline_arm=baseline_arm,
            max_notional_diff_frac=max_notional_diff_frac,
        ),
        "basis": score_basis_rows(
            basis_raw,
            min_basis_roundtrips=min_basis_roundtrips,
        ),
    }


def _run_self_test() -> dict[str, Any]:
    sample = {
        "pipeline": [
            {
                "win": "w1",
                "sym": "BTC_core_hl",
                "arm": "A0_base",
                "cont": True,
                "net": -20.0,
                "ntl": 100_000.0,
                "cyc": 100,
                "can": 1000,
                "haz": 10,
                "qpres": 500,
                "price_through_fills": 200,
                "sweep_cleared_fills": 0,
                "sweep_touch_fills": 0,
            },
            {
                "win": "w1",
                "sym": "BTC_core_hl",
                "arm": "C5_lowvol",
                "cont": True,
                "net": -3.0,
                "ntl": 20_000.0,
                "cyc": 20,
                "can": 200,
                "haz": 2,
                "qpres": 800,
                "price_through_fills": 40,
                "sweep_cleared_fills": 0,
                "sweep_touch_fills": 0,
            },
            {
                "win": "w1",
                "sym": "BTC_core_hl",
                "arm": "S1_fair",
                "cont": True,
                "net": -12.0,
                "ntl": 90_000.0,
                "cyc": 90,
                "can": 900,
                "haz": 5,
                "qpres": 700,
                "price_through_fills": 20,
                "sweep_cleared_fills": 30,
                "sweep_touch_fills": 40,
                "markout_1s_bps": 0.45,
            },
        ],
        "basis": [
            {
                "win": "w1",
                "sym": "BTC_core_hl",
                "arm": "OFAT300_sc000",
                "cont": True,
                "ent": 10,
                "ex": 10,
                "pnl": 3.0,
                "fee": 2.0,
                "net": 1.0,
            },
            {
                "win": "w1",
                "sym": "BTC_core_hl",
                "arm": "OFAT300_sc025",
                "cont": True,
                "ent": 6,
                "ex": 6,
                "pnl": 2.4,
                "fee": 1.2,
                "net": 1.2,
            },
        ],
    }
    scored = score_payload(sample, baseline_arm="A0_base")
    comps = {c["arm"]: c for c in scored["pipeline"]["comparisons"] if c["scope"] == "ALL"}
    assert comps["C5_lowvol"]["comparable"] is False
    assert comps["C5_lowvol"]["verdict"] == "not_comparable_notional_divergence"
    assert comps["S1_fair"]["comparable"] is True
    assert scored["pipeline"]["all_symbols"]["A0_base"]["price_through_only_warning"] is True
    assert scored["pipeline"]["all_symbols"]["S1_fair"]["price_through_only_warning"] is False
    mono = scored["basis"]["strict_cont_only"]["ofat_monotonicity"][0]
    assert mono["roundtrips_monotone_non_increasing"] is True
    assert mono["net_per_roundtrip_monotone_non_decreasing"] is True
    return {"self_test": "ok", "scored": scored}


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Score AlephTX strategy arms using P0 normalized metrics & comparability gates."
    )
    parser.add_argument("inputs", nargs="*", help="Evaluation JSON report path(s).")
    parser.add_argument("--baseline-arm", default=None, help="Explicit baseline arm name.")
    parser.add_argument(
        "--max-notional-diff-frac",
        type=float,
        default=DEFAULT_MAX_NOTIONAL_DIFF_FRAC,
        help="Max relative notional divergence allowed for cross-arm ranking (default 0.30).",
    )
    parser.add_argument(
        "--min-basis-roundtrips",
        type=int,
        default=DEFAULT_MIN_BASIS_ROUNDTRIPS,
        help="Minimum basis roundtrips before thin_sample_warning clears (default 30).",
    )
    parser.add_argument(
        "--output", default=None, help="Optional JSON file path to write scored output."
    )
    parser.add_argument(
        "--self-test", action="store_true", help="Run built-in scorer self-test."
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test and args.inputs:
        raise ValueError("--self-test cannot be combined with input files")
    if not args.self_test and not args.inputs:
        raise ValueError("must provide at least one input JSON file or --self-test")
    max_diff = require_finite_float(
        args.max_notional_diff_frac, "max_notional_diff_frac"
    )
    if not (0.0 < max_diff <= 10.0):
        raise ValueError("max_notional_diff_frac must be in (0, 10]")
    min_rt = require_int(args.min_basis_roundtrips, "min_basis_roundtrips")
    if min_rt < 1:
        raise ValueError("min_basis_roundtrips must be >= 1")

    if args.self_test:
        out = _run_self_test()
    else:
        reports = {}
        for raw_path in args.inputs:
            path = Path(raw_path)
            if not path.is_file():
                raise FileNotFoundError(f"input file does not exist: {path}")
            payload = json.loads(path.read_text(encoding="utf-8"))
            reports[path.name] = score_payload(
                payload,
                baseline_arm=args.baseline_arm,
                max_notional_diff_frac=max_diff,
                min_basis_roundtrips=min_rt,
            )
        out = {"reports": reports}

    rendered = json.dumps(out, indent=2, allow_nan=False)
    if args.output:
        Path(args.output).write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:  # pragma: no cover
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(2)
