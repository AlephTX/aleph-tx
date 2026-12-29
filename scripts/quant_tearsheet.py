#!/usr/bin/env python3
"""Institutional Quant Tear-Sheet generator (JSON + zero-CDN single-file HTML).

Pure Python stdlib only (zero external packages, zero network/CDN calls).
Accepts 10h window PnL / Track 01/02/03 JSON (`v5b`-style suites, Track 03
cost-per-million `result.json`, and generic `{"windows": [...]}` inputs),
plus optional markout/IS attribution JSON and optional Breaker report JSON.
"""

from __future__ import annotations

import argparse
import html
import json
import math
import os
import sys
from collections import defaultdict
from pathlib import Path
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from audit_multiple_testing_overfitting import (  # noqa: E402
    EULER_MASCHERONI,
    cscv_pbo,
    deflated_sharpe_report,
    expected_max_sharpe,
    min_track_record_length,
    newey_west_t_stat,
    norm_ppf,
    probabilistic_sharpe_ratio,
    risk_adjusted_metrics,
    series_moments,
    stationary_block_bootstrap,
)
from quant_breaker_suite import (  # noqa: E402
    assess_ten_hour_coverage,
    extract_funding_aware_net,
    select_track03_split_block,
    unwrap_v5b_suite,
)

COST_SWEEP_BPS: tuple[float, ...] = (0.0, 0.25, 0.50, 1.00)

TRACK_BADGE_MAP: dict[str, dict[str, str]] = {
    "track01": {
        "track_id": "track01",
        "label": "TRACK 01 · QUANT PROFIT",
        "policy": "INDEPENDENT LEDGER · NO CROSS-SUBSIDY",
        "tone": "blue",
    },
    "track02": {
        "track_id": "track02",
        "label": "TRACK 02 · HEDGE ARBITRAGE",
        "policy": "INDEPENDENT LEDGER · NO CROSS-SUBSIDY",
        "tone": "teal",
    },
    "track03": {
        "track_id": "track03",
        "label": "TRACK 03 · INCENTIVE TURNOVER",
        "policy": "INDEPENDENT LEDGER · NO CROSS-SUBSIDY",
        "tone": "amber",
    },
    "unspecified": {
        "track_id": "unspecified",
        "label": "ISOLATED TRACK (UNSPECIFIED)",
        "policy": "INDEPENDENT LEDGER REQUIRED · NO CROSS-SUBSIDY",
        "tone": "slate",
    },
}


def unique_fields(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    """JSON object_pairs_hook for gates where overwritten fields would hide evidence."""
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON key in research evidence")
    return result


def _finite_float(val: Any, default: float | None = None) -> float | None:
    if val is None or isinstance(val, bool):
        return default
    try:
        f = float(val)
    except (TypeError, ValueError):
        return default
    return f if math.isfinite(f) else default


def _first_finite(mapping: Mapping[str, Any], keys: Sequence[str], default: float | None = None) -> float | None:
    for key in keys:
        if key in mapping:
            f = _finite_float(mapping.get(key))
            if f is not None:
                return f
    return default


def resolve_track_badge(payload: Any, track_override: str | None = None) -> dict[str, str]:
    """Resolve explicit non-subsidy track isolation badge."""
    raw = track_override
    if raw is None and isinstance(payload, Mapping):
        raw = str(payload.get("track") or "")
        if not raw:
            schema = str(payload.get("schema") or "").lower()
            suite = str(payload.get("suite") or "").lower()
            if "track02" in schema or "_b0_" in schema or "b0_audit" in schema:
                raw = "track02"
            elif (
                "track03" in schema
                or "wp_r" in schema
                or "overhead_bps_on_gross" in payload
                or "core4_symbols" in payload
                or "wp_r2_redesign" in payload
                or "wp_r1_as_is" in payload
            ):
                raw = "track03"
            elif (
                "track01" in schema
                or "track1" in schema
                or "per_regime" in payload
                or (isinstance(payload.get("results"), Mapping) and any(
                    isinstance(v, Mapping) and isinstance(v.get("by_window"), Mapping)
                    for v in payload["results"].values()
                ))
            ):
                raw = "track01"
            elif (
                "v5b" in suite
                or "basis" in schema
                or "suites" in payload
                or "by_window_eq_usd" in payload
                or "portfolio_net_cash_usd" in payload
                or (
                    isinstance(payload.get("windows"), list)
                    and payload["windows"]
                    and isinstance(payload["windows"][0], Mapping)
                    and "portfolio_net_cash_usd" in payload["windows"][0]
                )
            ):
                raw = "track02"
    norm = (raw or "").strip().lower()
    if norm in ("1", "2", "3"):
        return dict(TRACK_BADGE_MAP[f"track0{norm}"])
    if any(tok in norm for tok in ("01", "track1", "track_1", "quant")):
        return dict(TRACK_BADGE_MAP["track01"])
    if any(tok in norm for tok in ("02", "track2", "track_2", "hedge", "arb", "basis")):
        return dict(TRACK_BADGE_MAP["track02"])
    if any(tok in norm for tok in ("03", "track3", "track_3", "incentive", "turnover", "maker")):
        return dict(TRACK_BADGE_MAP["track03"])
    return dict(TRACK_BADGE_MAP["unspecified"])


def _suite_choices(payload: Any, arm: str | None, suite: str | None) -> dict[str, Mapping[str, Any]]:
    """Resolve labels only. Ambiguous arm names must not silently choose one suite."""
    if not isinstance(payload, Mapping):
        return {}
    if isinstance(payload.get("suites"), Mapping) and payload["suites"]:
        suites = {k: v for k, v in sorted(payload["suites"].items()) if isinstance(v, Mapping)}
    else:
        results = payload.get("results")
        if isinstance(results, Mapping) and any(isinstance(v, Mapping) and "by_window" in v for v in results.values()):
            return {}
        suites = {k: payload[k] for k in ("wp_r2_redesign", "wp_r1_as_is")
                  if isinstance(payload.get(k), Mapping) and payload[k]}
    if suite is not None:
        return {suite: suites[suite]} if suite in suites else {}
    return {k: v for k, v in suites.items() if arm in v} or suites


def resolve_trial_suite(payload: Any, *, arm: str | None = None, suite: str | None = None) -> str | None:
    """Return the unique suite for the pre-score batch identity, without inspecting trial values."""
    choices = _suite_choices(payload, arm, suite)
    return next(iter(choices)) if len(choices) == 1 else suite


def estimate_trial_count(payload: Any, *, arm: str | None = None, suite: str | None = None) -> int:
    """Count candidate labels before validation, including malformed columns. Never inspect scores."""
    if not isinstance(payload, Mapping):
        return 1
    names: set[str] = set()

    def include_columns(block: Mapping[str, Any]) -> None:
        for key in ("trials", "candidate_matrix"):
            if isinstance(block.get(key), Mapping):
                names.update(block[key])
        if isinstance(block.get("rows"), list):
            names.update(str(r.get("arm") or "default") for r in block["rows"] if isinstance(r, Mapping))

    include_columns(payload)
    suites = _suite_choices(payload, arm, suite)
    results = payload.get("results")
    if not suites and isinstance(results, Mapping) and any(
        isinstance(v, Mapping) and "by_window" in v for v in results.values()
    ):
        suites = {"results": results}
    if len(suites) > 1:
        # Each suite compares a separate family, even if they reuse the same arm labels.
        return max(len(names), sum(len(siblings) for siblings in suites.values()), 1)
    for siblings in suites.values():
        names.update(siblings)
        for name, block in siblings.items():
            if isinstance(block, Mapping) and (arm not in siblings or name == arm):
                include_columns(block)
    return max(1, len(names))


def _trial_columns(raw: Any, size: int) -> dict[str, list[float]]:
    """Validate the complete comparison set. Dropping bad columns changes the selection penalty."""
    if not isinstance(raw, Mapping) or not raw:
        raise ValueError("trials must be a nonempty mapping of arm names to window values")
    columns: dict[str, list[float]] = {}
    for name, series in raw.items():
        if not isinstance(name, str) or not name.strip() or not isinstance(series, list) or len(series) != size:
            raise ValueError("invalid trial arm or window count")
        column = []
        for item in series:
            value = _finite_float(item)
            if value is None:
                raise ValueError("non-finite trial observation")
            column.append(value)
        columns[name] = column
    return columns


def _selection_binding(
    payload: Any, extracted: Mapping[str, Any], *, arm: str | None, suite: str | None,
) -> dict[str, Any]:
    """Bind a named trial to the reported window series, separately from the highest scoring trial."""
    selected = extracted["selected_arm"]
    windows = extracted["windows"]
    ids = [w["window_id"] for w in windows]
    values = [w["net_cash_usd"] for w in windows]
    trials = extracted["trials"]
    count = estimate_trial_count(payload, arm=arm, suite=suite)
    if len(set(ids)) != len(ids) or any(not w.strip() for w in ids):
        raise ValueError("window IDs must be unique and nonempty")
    if not all(math.isfinite(v) for v in values):
        raise ValueError("window values must be finite")
    unwrapped = extracted["unwrapped"]
    blocks = [payload] if payload is unwrapped else [payload, unwrapped]
    has_candidates = False
    declarations = [selected]
    for block in blocks:
        if not isinstance(block, Mapping):
            continue
        for key in ("window_ids", "trial_window_ids"):
            if key in block and block[key] != ids:
                raise ValueError(f"{key} does not match the reported window order")
        declarations.extend([block.get("selected_arm"), block.get("arm")])
        if block.get("candidate_matrix") is not None:
            has_candidates = True
            matrix = block["candidate_matrix"]
            if not isinstance(matrix, Mapping) or not matrix or (arm is not None and arm not in matrix):
                raise ValueError("invalid candidate matrix or unknown candidate arm")
            # Purged CV may have a different sampling grid. Never substitute those samples for trial windows.
            if trials and not block.get("cv_samples") and not block.get("intervals"):
                if _trial_columns(matrix, len(windows)) != trials:
                    raise ValueError("candidate matrix conflicts with window trials")
    raw_windows = unwrapped.get("windows") if isinstance(unwrapped, Mapping) else unwrapped
    if isinstance(raw_windows, list):
        if len(raw_windows) != len(windows):
            raise ValueError("missing net cash for input windows")
        declarations.extend(w.get("arm") for w in raw_windows if isinstance(w, Mapping))
    for name in declarations:
        if name is not None:
            if not isinstance(name, str) or not name.strip() or (selected is not None and selected != name):
                raise ValueError("invalid or conflicting selected arm")
            selected = name
    if trials:
        if selected is None and len(trials) == 1:
            selected = next(iter(trials))
        if selected is not None:
            if selected not in trials:
                raise ValueError("unknown selected arm in trial matrix")
            if trials[selected] != values:
                raise ValueError("selected arm does not match the ordered window PnL")

    if extracted["precomputed_multiple_testing"] is not None and len(trials) < 2:
        status, reason = "UNBOUND", "unverified_precomputed_statistics"
    elif (count > 1 or has_candidates) and len(trials) < count:
        status, reason = "UNBOUND", "missing_window_trials"
    elif count > 1 and arm is None:
        status, reason = "UNBOUND", "no_explicit_arm"
    elif count > 1:
        status, reason = "BOUND", "ordered_window_match"
    else:
        status, reason = "SINGLE", "single_series"
    return {
        "status": status, "reason": reason, "selected_arm": selected,
        "trial_count": count, "exploratory": status == "UNBOUND",
    }


def _window_observation(item: Any, index: int) -> tuple[str, float]:
    fallback_id = f"W{index + 1:02d}"
    if isinstance(item, (int, float)) and not isinstance(item, bool) and math.isfinite(item):
        return fallback_id, float(item)
    if isinstance(item, Mapping):
        net = extract_funding_aware_net(
            item, ("net_cash_usd", "portfolio_net_cash_usd", "net_usd", "mtm_net_usd",
                   "net_liquidation_pnl", "net", "pnl_usd", "pnl"),
        )
        if net is not None:
            return str(item.get("window_id") or item.get("win") or item.get("id") or fallback_id), net
    raise ValueError("missing net cash for trial window")


def _extract_tearsheet_inputs(
    payload: Any,
    *,
    arm: str | None = None,
    suite: str | None = None,
    split_role: str | None = None,
) -> dict[str, Any]:
    """Normalize generic, v5b-style, and Track 03 JSON into windows, trials, regimes, and notional."""
    root = payload
    if arm is not None and len(_suite_choices(payload, arm, suite)) > 1:
        raise ValueError("ambiguous or unknown arm across suites, specify a suite")
    unwrapped, suite_siblings, resolved_arm = unwrap_v5b_suite(payload, suite=suite, arm=arm)
    payload = unwrapped
    windows: list[dict[str, Any]] = []
    trials: dict[str, list[float]] = {}
    symbol_nets: dict[str, float] = defaultdict(float)
    embedded_markouts: dict[str, Any] | None = None
    selected_arm = arm or resolved_arm

    if isinstance(payload, list):
        # Keep the original list for coverage checks and normalize its rows only once.
        payload = root = {"windows": payload}

    if not isinstance(payload, Mapping):
        raise ValueError("input payload must be a JSON object or list")

    # 1. Track 03 `rows` format (`rows`: [{win, symbol, arm, mtm_net_usd, ...}])
    if isinstance(payload.get("rows"), list) and payload["rows"] and isinstance(payload["rows"][0], Mapping):
        rows = payload["rows"]
        arm_win_nets: dict[str, dict[str, float]] = defaultdict(lambda: defaultdict(float))
        arm_win_ntl: dict[str, dict[str, float]] = defaultdict(lambda: defaultdict(float))
        seen_wins: set[str] = set()
        for row in rows:
            if not isinstance(row, Mapping):
                raise ValueError("invalid Track 03 row")
            w_id = str(row.get("win") or row.get("window_id") or row.get("start") or "W01")
            seen_wins.add(w_id)
            r_arm = str(row.get("arm") or "default")
            r_net = _first_finite(row, ("mtm_net_usd", "net_cash_usd", "net_usd", "net"))
            if r_net is None:
                raise ValueError("missing Track 03 row net cash")
            arm_win_nets[r_arm][w_id] += r_net
            r_ntl = (
                _first_finite(
                    row, ("target_executed_fill_notional_usd", "traded_notional_usd", "gross_turnover", "ntl"), 0.0
                )
                or 0.0
            )
            arm_win_ntl[r_arm][w_id] += r_ntl

        if arm_win_nets:
            if selected_arm is None:
                selected_arm = max(sorted(arm_win_nets.keys()), key=lambda a: math.fsum(arm_win_nets[a].values()))
            if selected_arm not in arm_win_nets:
                raise ValueError("unknown Track 03 arm")
            if any(set(v) != seen_wins for v in arm_win_nets.values()):
                raise ValueError("Track 03 trial arms must have identical windows")
            for w in arm_win_nets[selected_arm]:
                windows.append({
                    "window_id": w,
                    "net_cash_usd": arm_win_nets[selected_arm][w],
                    "traded_notional_usd": arm_win_ntl[selected_arm].get(w, 0.0),
                })
            trials = {a: [v[w] for w in arm_win_nets[selected_arm]] for a, v in arm_win_nets.items()}
            # Extract per-symbol net and Track 03 markouts for selected arm
            mk_sums: dict[str, float] = defaultdict(float)
            mk_dens: dict[str, float] = defaultdict(float)
            for row in rows:
                if str(row.get("arm") or "default") != selected_arm:
                    continue
                sym = row.get("symbol") or row.get("sym")
                r_net = _first_finite(row, ("mtm_net_usd", "net_cash_usd", "net_usd", "net"))
                if sym and r_net is not None:
                    symbol_nets[str(sym)] += r_net
                for h_key, den_key in (
                    ("1s_bps", "markout_1s_den"),
                    ("5s_bps", "markout_5s_den"),
                    ("10s_bps", "markout_10s_den"),
                ):
                    raw_key = f"markout_{h_key}"
                    mv = _finite_float(row.get(raw_key))
                    if mv is not None:
                        den = _finite_float(row.get(den_key)) or _first_finite(
                            row, ("target_executed_fill_notional_usd", "ntl"), 1.0
                        ) or 1.0
                        mk_sums[h_key] += mv * den
                        mk_dens[h_key] += den
            if mk_sums:
                embedded_markouts = {
                    "horizons_bps": {
                        k: (mk_sums[k] / mk_dens[k]) for k in sorted(mk_sums.keys()) if mk_dens[k] > 0.0
                    }
                }

    # 2. Windows list (generic or v5b)
    if not windows and isinstance(payload.get("windows"), list):
        for idx, item in enumerate(payload["windows"]):
            win_id, net = _window_observation(item, idx)
            if not isinstance(item, Mapping):
                windows.append({"window_id": win_id, "net_cash_usd": net})
                continue
            ntl = _first_finite(
                item,
                ("traded_notional_usd", "portfolio_traded_notional_usd", "gross_turnover", "notional_usd"),
            )
            fees = _first_finite(item, ("fees_usd", "portfolio_fees_usd", "net_cash_cost_usd"))
            windows.append({
                "window_id": win_id,
                "net_cash_usd": net,
                "traded_notional_usd": ntl,
                "fees_usd": fees,
                "regime": item.get("regime"),
                "per_regime": item.get("per_regime") if isinstance(item.get("per_regime"), Mapping) else None,
            })
            win_syms = item.get("symbols")
            if isinstance(win_syms, Mapping):
                for s_name, s_val in win_syms.items():
                    s_net = _finite_float(s_val) if not isinstance(s_val, Mapping) else extract_funding_aware_net(
                        s_val, ("net_cash_usd", "net_usd", "net")
                    )
                    if s_net is not None:
                        symbol_nets[str(s_name)] += s_net
            elif isinstance(win_syms, list):
                for s_obj in win_syms:
                    if not isinstance(s_obj, Mapping):
                        continue
                    s_name = s_obj.get("symbol")
                    raw_rep = s_obj.get("report")
                    rep = raw_rep if isinstance(raw_rep, Mapping) else s_obj
                    s_net = extract_funding_aware_net(rep, ("net_cash_usd", "net_usd", "mtm_net_usd", "net"))
                    if s_name and s_net is not None:
                        symbol_nets[str(s_name)] += s_net

        if suite_siblings is not None:
            ids = [w["window_id"] for w in windows]
            for name, sibling in suite_siblings.items():
                if not isinstance(sibling, Mapping) or not isinstance(sibling.get("windows"), list):
                    raise ValueError("missing window list for sibling trial")
                observations = [_window_observation(item, i) for i, item in enumerate(sibling["windows"])]
                if [wid for wid, _ in observations] != ids:
                    raise ValueError("sibling trial window order mismatch")
                trials[name] = [value for _, value in observations]

    # 2b/c. Use the same fields and complete keyed window grid for both selected and sibling arms.
    if not windows:
        for key in ("by_window_eq_usd", "by_window"):
            if not isinstance(payload.get(key), Mapping):
                continue
            ids = sorted(payload[key])
            arms = suite_siblings if suite_siblings is not None else {"single": payload}
            for name, sibling in arms.items():
                if not isinstance(sibling, Mapping):
                    continue
                by_window = sibling.get(key)
                if not isinstance(by_window, Mapping) or sorted(by_window) != ids:
                    raise ValueError("sibling trial arms must have identical windows")
                column = []
                for wid in ids:
                    item = by_window[wid]
                    if key == "by_window":
                        if not isinstance(item, Mapping):
                            raise ValueError("invalid Track 01 trial window")
                        net = _first_finite(item, (
                            "mtm_incl_residual_net_0_0_usd", "realized_only_net_0_0_usd",
                            "net_prem_mtm_usd", "net_cash_usd", "net_usd",
                        ))
                    else:
                        net = _finite_float(item)
                    if net is None:
                        raise ValueError("missing net cash for trial window")
                    column.append(net)
                    if suite_siblings is None or name == selected_arm:
                        windows.append({"window_id": str(wid), "net_cash_usd": net})
                if suite_siblings is not None:
                    trials[name] = column
            break

    # 2d. Track 03 `holdout` / `selection_dev` aggregate block (`wp_r_g4_audit_redesign_v1`)
    block_name, t3_selected = select_track03_split_block(payload, split_role=split_role)
    if not windows and block_name is not None and t3_selected is not None:
        net = _first_finite(t3_selected, ("net", "net_cash_usd", "net_usd"))
        ntl = _first_finite(t3_selected, ("ntl", "traded_notional_usd", "gross_turnover"))
        if net is not None:
            windows.append({
                "window_id": f"{block_name}_agg",
                "net_cash_usd": net,
                "traded_notional_usd": ntl,
            })

    # 3. Single PortfolioBasisReplayReport, BasisReplayReport, or `score_zero_reward_maker` single-window report
    if not windows and "portfolio_net_cash_usd" in payload:
        net = extract_funding_aware_net(payload, ("portfolio_net_cash_usd",))
        if net is not None:
            windows.append({
                "window_id": str(payload.get("window_id") or "W01"),
                "net_cash_usd": net,
                "traded_notional_usd": _finite_float(payload.get("portfolio_traded_notional_usd")),
                "fees_usd": _finite_float(payload.get("portfolio_fees_usd")),
            })
    elif not windows and "net_cash_usd" in payload and isinstance(payload.get("funding_attribution"), Mapping):
        net = extract_funding_aware_net(payload, ("net_cash_usd",))
        if net is not None:
            windows.append({
                "window_id": str(payload.get("window_id") or "W01"),
                "net_cash_usd": net,
                "traded_notional_usd": _finite_float(payload.get("traded_notional_usd")),
                "fees_usd": _finite_float(payload.get("fees_usd")),
            })
    elif not windows and isinstance(payload.get("overhead_bps_on_gross"), Mapping):
        base_cost = payload["overhead_bps_on_gross"].get("0")
        net = _finite_float(base_cost.get("net_cash")) if isinstance(base_cost, Mapping) else None
        if net is not None:
            windows.append({
                "window_id": str(payload.get("window_id") or "W01"),
                "net_cash_usd": net,
                "traded_notional_usd": _finite_float(payload.get("gross_turnover")),
            })
    elif not windows and isinstance(payload.get("period_pnl"), list):
        for idx, val in enumerate(payload["period_pnl"]):
            f = _finite_float(val)
            if f is not None:
                windows.append({"window_id": f"W{idx + 1:02d}", "net_cash_usd": f})

    # Explicit arrays follow the report's window order. Never drop an invalid competitor.
    for block in ([root, payload] if root is not payload else [payload]):
        if "trials" in block:
            supplied = _trial_columns(block["trials"], len(windows))
            if trials and trials != supplied:
                raise ValueError("conflicting trial matrices")
            trials = supplied

    # Top-level symbol nets fallback
    raw_top_syms = payload.get("symbols") if "symbols" in payload else payload.get("by_symbol")
    if not symbol_nets and raw_top_syms is not None:
        if isinstance(raw_top_syms, Mapping):
            for s_name, s_val in raw_top_syms.items():
                s_net = _finite_float(s_val) if not isinstance(s_val, Mapping) else extract_funding_aware_net(
                    s_val, ("net_cash_usd", "net_usd", "net_eq_usd", "mtm_net_usd", "net")
                )
                if s_net is not None:
                    symbol_nets[str(s_name)] += s_net
        elif isinstance(raw_top_syms, list):
            for s_obj in raw_top_syms:
                if not isinstance(s_obj, Mapping):
                    continue
                s_name = s_obj.get("symbol")
                raw_rep = s_obj.get("report")
                rep = raw_rep if isinstance(raw_rep, Mapping) else s_obj
                s_net = extract_funding_aware_net(rep, ("net_cash_usd", "net_usd", "net_eq_usd", "mtm_net_usd", "net"))
                if s_name and s_net is not None:
                    symbol_nets[str(s_name)] += s_net

    agg_map = payload.get("aggregate") if isinstance(payload.get("aggregate"), Mapping) else None
    t3_blk = t3_selected
    explicit_notional = _first_finite(
        payload,
        ("total_traded_notional_usd", "portfolio_traded_notional_usd", "traded_notional_usd", "gross_turnover"),
    )
    if explicit_notional is None and agg_map is not None:
        explicit_notional = _first_finite(agg_map, ("total_vol_usd", "taker_vol_usd", "maker_vol_usd"))
    if explicit_notional is None and t3_blk is not None:
        explicit_notional = _first_finite(t3_blk, ("ntl", "traded_notional_usd"))

    explicit_breakeven = _first_finite(
        payload,
        ("breakeven_extra_bps", "portfolio_breakeven_extra_bps", "break_even_overhead_bps_on_gross"),
    )

    return {
        "unwrapped": unwrapped,
        "windows": windows,
        "trials": trials,
        "symbol_nets": dict(symbol_nets),
        "selected_arm": selected_arm,
        "explicit_notional": explicit_notional,
        "explicit_cost_sweep": (
            payload.get("overhead_bps_on_gross") or payload.get("cost_sweep") or payload.get("cost_scan")
        ),
        "explicit_breakeven_bps": explicit_breakeven,
        "per_regime": payload.get("per_regime") or payload.get("regime_split"),
        "embedded_markouts": embedded_markouts or payload.get("markout") or payload.get("markouts"),
        "embedded_is": payload.get("implementation_shortfall") or payload.get("is_attribution"),
        "precomputed_multiple_testing": payload.get("multiple_testing", root.get("multiple_testing")),
    }


def _summarize_regimes(payload_per_regime: Any, windows: Sequence[Mapping[str, Any]]) -> dict[str, Any] | None:
    """Summarize US_RTH vs Non-RTH regime split when present."""
    agg: dict[str, dict[str, float]] = defaultdict(lambda: {"net_usd": 0.0, "hours": 0.0, "trades": 0.0})

    def _absorb(reg_map: Mapping[str, Any]) -> None:
        for reg_name, obj in reg_map.items():
            if not isinstance(obj, Mapping):
                f = _finite_float(obj)
                if f is not None:
                    agg[str(reg_name)]["net_usd"] += f
                continue
            net = (
                _first_finite(
                    obj, ("net_cash_usd", "entry_attributed_net_usd", "net_usd", "net", "pnl_usd"), 0.0
                )
                or 0.0
            )
            hrs = _first_finite(obj, ("hours", "duration_hours"), 0.0) or 0.0
            trd = _first_finite(obj, ("entries", "trades", "fills"), 0.0) or 0.0
            agg[str(reg_name)]["net_usd"] += net
            agg[str(reg_name)]["hours"] += hrs
            agg[str(reg_name)]["trades"] += trd

    if isinstance(payload_per_regime, Mapping) and payload_per_regime:
        _absorb(payload_per_regime)
    else:
        for w in windows:
            if isinstance(w.get("per_regime"), Mapping):
                _absorb(w["per_regime"])
            elif w.get("regime"):
                r_key = str(w["regime"])
                agg[r_key]["net_usd"] += float(w["net_cash_usd"])
                agg[r_key]["hours"] += 10.0

    if not agg:
        return None

    us_rth = agg.get("US_RTH", {"net_usd": 0.0, "hours": 0.0, "trades": 0.0})
    non_rth_net = math.fsum(v["net_usd"] for k, v in agg.items() if k != "US_RTH")
    non_rth_hrs = math.fsum(v["hours"] for k, v in agg.items() if k != "US_RTH")
    non_rth_trades = math.fsum(v["trades"] for k, v in agg.items() if k != "US_RTH")
    total_net = us_rth["net_usd"] + non_rth_net

    return {
        "us_rth": {
            "net_usd": us_rth["net_usd"],
            "hours": us_rth["hours"],
            "trades": us_rth["trades"],
            "usd_per_hour": (us_rth["net_usd"] / us_rth["hours"]) if us_rth["hours"] > 0.0 else None,
        },
        "non_rth": {
            "net_usd": non_rth_net,
            "hours": non_rth_hrs,
            "trades": non_rth_trades,
            "usd_per_hour": (non_rth_net / non_rth_hrs) if non_rth_hrs > 0.0 else None,
        },
        "us_rth_net_share": (us_rth["net_usd"] / total_net) if abs(total_net) > 1e-12 else None,
        "regimes": {k: dict(v) for k, v in sorted(agg.items())},
    }


def _summarize_cost_breakeven(
    total_net_usd: float,
    total_notional_usd: float | None,
    explicit_sweep: Any,
    explicit_breakeven: float | None,
) -> dict[str, Any]:
    """Compute standardized 0 / 0.25 / 0.50 / 1.00 bp cost sweep and breakeven extra bps."""
    rows: list[dict[str, Any]] = []
    if total_notional_usd is not None and total_notional_usd > 0.0:
        breakeven_bps = (total_net_usd / total_notional_usd) * 10_000.0
        for bps in COST_SWEEP_BPS:
            extra_cost = total_notional_usd * (bps / 10_000.0)
            net_after = total_net_usd - extra_cost
            rows.append({
                "extra_bps": bps,
                "extra_cost_usd": extra_cost,
                "net_cash_usd": net_after,
                "cost_per_million_usd": (-net_after / total_notional_usd) * 1_000_000.0,
            })
        return {
            "total_traded_notional_usd": total_notional_usd,
            "breakeven_extra_bps": explicit_breakeven if explicit_breakeven is not None else breakeven_bps,
            "rows": rows,
        }

    if isinstance(explicit_sweep, Mapping):
        parsed_rows: list[tuple[float, dict[str, Any]]] = []
        for k, obj in explicit_sweep.items():
            if not isinstance(obj, Mapping):
                continue
            bps = _finite_float(obj.get("extra_bps_total_side"))
            if bps is None:
                cleaned = str(k).strip().lower().removeprefix("+").removesuffix("bps").removesuffix("bp")
                bps = _finite_float(cleaned)
            if bps is not None:
                parsed_rows.append((
                    bps,
                    {
                        "extra_bps": bps,
                        "extra_cost_usd": None,
                        "net_cash_usd": _first_finite(obj, ("net_cash", "net_eq_usd", "net_cash_usd", "net_usd")),
                        "cost_per_million_usd": _first_finite(
                            obj, ("cost_per_million_gross", "cost_per_million_maker")
                        ),
                    },
                ))
        rows.extend(r for _, r in sorted(parsed_rows, key=lambda pair: pair[0]))
    return {
        "total_traded_notional_usd": total_notional_usd,
        "breakeven_extra_bps": explicit_breakeven,
        "rows": rows,
    }


def _summarize_markout_and_is(
    markout_payload: Any,
    embedded_markouts: Any,
    embedded_is: Any,
) -> dict[str, Any] | None:
    """Normalize markout horizons and two-leg Implementation Shortfall summary."""
    src = markout_payload if isinstance(markout_payload, Mapping) else None
    horizons: dict[str, dict[str, Any]] = {}
    is_summary: dict[str, Any] = {}
    meta: dict[str, Any] = {}

    if src is not None:
        # `live_attribution.py` format
        if "net_primary_markout_statistics" in src or "local_markout_statistics" in src:
            meta = {
                "session_id": src.get("session_id"),
                "fill_count": src.get("fill_count"),
                "fast_sniped_fills_lt_250ms": src.get("fast_sniped_fills_lt_250ms"),
                "toxic_fills_500ms_lt_minus_2bps": src.get("toxic_fills_500ms_lt_minus_2bps"),
                "mean_resting_lifetime_ms": src.get("mean_resting_lifetime_ms"),
                "mean_rated_fee_bps": src.get("mean_rated_fee_bps"),
            }
            stats_map = src.get("net_primary_markout_statistics") or src.get("local_markout_statistics") or {}
            if isinstance(stats_map, Mapping):
                for h_key, h_obj in stats_map.items():
                    if isinstance(h_obj, Mapping):
                        horizons[str(h_key)] = {
                            "equal_weight_bps": _finite_float(h_obj.get("equal_weight_bps")),
                            "quantity_weighted_bps": _finite_float(h_obj.get("quantity_weighted_bps")),
                            "notional_weighted_bps": _finite_float(h_obj.get("notional_weighted_bps")),
                            "valid_label_count": h_obj.get("valid_label_count"),
                            "fill_count": h_obj.get("fill_count"),
                        }
            if isinstance(src.get("hedge_leg"), Mapping):
                is_summary["hedge_leg"] = dict(src["hedge_leg"])

        # Generic markout/IS format
        raw_h = src.get("horizons_bps") or src.get("horizons") or src.get("markouts_bps")
        if isinstance(raw_h, Mapping) and not horizons:
            for h_key, h_val in raw_h.items():
                if isinstance(h_val, Mapping):
                    horizons[str(h_key)] = dict(h_val)
                else:
                    f = _finite_float(h_val)
                    if f is not None:
                        horizons[str(h_key)] = {"notional_weighted_bps": f, "equal_weight_bps": f}

        raw_is = src.get("implementation_shortfall") or src.get("is_attribution")
        if isinstance(raw_is, Mapping):
            is_summary.update(raw_is)

    if not horizons and isinstance(embedded_markouts, Mapping):
        raw_h = embedded_markouts.get("horizons_bps") or embedded_markouts
        if isinstance(raw_h, Mapping):
            for h_key, h_val in raw_h.items():
                if isinstance(h_val, Mapping):
                    horizons[str(h_key)] = dict(h_val)
                else:
                    f = _finite_float(h_val)
                    if f is not None:
                        horizons[str(h_key)] = {"notional_weighted_bps": f, "equal_weight_bps": f}

    if isinstance(embedded_is, Mapping):
        is_summary.update(embedded_is)

    if not horizons and not is_summary and not meta:
        return None
    return {
        "meta": meta,
        "horizons": horizons,
        "implementation_shortfall": is_summary,
    }


def _summarize_breaker(breaker_payload: Any) -> dict[str, Any] | None:
    if not isinstance(breaker_payload, Mapping):
        return None
    attacks = breaker_payload.get("attacks")
    compact_attacks: dict[str, Any] = {}
    if isinstance(attacks, Mapping):
        for k, v in attacks.items():
            if isinstance(v, Mapping):
                compact_attacks[str(k)] = {
                    "name": v.get("name", k),
                    "status": v.get("status"),
                    "passed": v.get("passed"),
                    "counterexample_count": len(v.get("counterexamples", [])),
                }
    return {
        "verdict": breaker_payload.get("verdict"),
        "killed_attacks": list(breaker_payload.get("killed_attacks", [])),
        "not_evaluated_attacks": list(breaker_payload.get("not_evaluated_attacks", [])),
        "counterexamples": list(breaker_payload.get("counterexamples", [])),
        "attacks": compact_attacks,
    }


def _parse_positive_int_env(
    name: str = "ALEPH_MCUM_TRIALS",
    env: Mapping[str, str] | None = None,
) -> int | None:
    src = os.environ if env is None else env
    raw = (src.get(name) or "").strip()
    if not raw:
        return None
    try:
        val = int(raw)
    except ValueError:
        return None
    return val if val > 0 else None


def generate_tearsheet(
    payload: Any,
    *,
    markout_payload: Any = None,
    breaker_payload: Any = None,
    track: str | None = None,
    arm: str | None = None,
    suite: str | None = None,
    split_role: str | None = None,
    initial_capital: float = 500.0,
    hac_max_lag: int | None = None,
    bootstrap_block_len: float = 4.0,
    bootstrap_n: int = 2000,
    bootstrap_seed: int = 42,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Generate structured institutional tearsheet dictionary from 10h window results."""
    extracted = _extract_tearsheet_inputs(payload, arm=arm, suite=suite, split_role=split_role)
    coverage = assess_ten_hour_coverage(
        payload,
        extracted["unwrapped"],
        split_role=split_role,
    )
    if coverage["coverage_sufficient_10h"] is False:
        decision_unit = "sub_10h_diagnostic_window"
    elif coverage["coverage_sufficient_10h"] is None:
        decision_unit = "unverified_duration_window"
    else:
        decision_unit = "10h_independent_window"
    windows: list[dict[str, Any]] = extracted["windows"]
    if not windows:
        raise ValueError("no valid window PnL observations found in input payload")

    binding = _selection_binding(payload, extracted, arm=arm, suite=suite)
    window_pnls = [float(w["net_cash_usd"]) for w in windows]
    t_len = len(window_pnls)
    risk = risk_adjusted_metrics(window_pnls, initial_capital=initial_capital)

    cum_pnl: list[float] = []
    running = 0.0
    for v in window_pnls:
        running += v
        cum_pnl.append(running)

    moments: dict[str, Any] | None = None
    psr_zero: float | None = None
    min_trl_95: float | None = None
    min_trl_t2: float | None = None
    hac: dict[str, Any] | None = None
    boot: dict[str, Any] | None = None
    dsr_section: dict[str, Any] | None = None
    cscv_section: dict[str, Any] | None = None

    if t_len >= 2:
        hac = newey_west_t_stat(window_pnls, max_lag=hac_max_lag)
    if t_len >= 3:
        moments = series_moments(window_pnls)
        psr_zero = probabilistic_sharpe_ratio(moments, 0.0)
        min_trl_95 = min_track_record_length(moments, z_target=norm_ppf(0.95), sr_benchmark=0.0)
        min_trl_t2 = min_track_record_length(moments, z_target=2.0, sr_benchmark=0.0)
        boot = stationary_block_bootstrap(
            window_pnls,
            avg_block_len=bootstrap_block_len,
            n_boot=bootstrap_n,
            seed=bootstrap_seed,
        )

    env_mcum = _parse_positive_int_env("ALEPH_MCUM_TRIALS", env=env)
    effective_trials: int | float = max(1, env_mcum, 1) if env_mcum is not None else 1

    trials: dict[str, list[float]] = extracted["trials"]
    if trials and len(trials) >= 2 and len(next(iter(trials.values()))) >= 3:
        dsr_rep = deflated_sharpe_report(trials)
        base_trials = dsr_rep["effective_independent_trials"]
        effective_trials = (
            max(base_trials, env_mcum, 1) if env_mcum is not None else max(base_trials, 1)
        )
        # Even an exploratory report scores its displayed series, never an unrelated winner.
        assert moments is not None
        dsr_raw_val = probabilistic_sharpe_ratio(moments, dsr_rep["sr_threshold_raw"])
        sr_thresh_eff = dsr_rep["sr_threshold_effective"]
        if float(effective_trials) > float(base_trials):
            sharpes = [dsr_rep["trials"][n]["sr"] for n in sorted(dsr_rep["trials"])]
            t_trials_obs = len(next(iter(trials.values())))
            sr_thresh_eff = expected_max_sharpe(sharpes, float(effective_trials), n_obs=t_trials_obs)
        dsr_eff = probabilistic_sharpe_ratio(moments, sr_thresh_eff)
        dsr_section = {
            "source": "computed_from_trials",
            "best_trial": dsr_rep["best_trial"],
            "selected_arm": binding["selected_arm"],
            "num_trials_raw": dsr_rep["num_trials_raw"],
            "effective_independent_trials": float(base_trials),
            "dsr_effective_trials": effective_trials,
            "m_cum_env_applied": env_mcum,
            "sr_threshold_raw": dsr_rep["sr_threshold_raw"],
            "sr_threshold_effective": sr_thresh_eff,
            "dsr_raw": dsr_raw_val,
            "dsr_effective": dsr_eff,
        }
        t_trials = len(next(iter(trials.values())))
        max_blocks = min(8, (t_trials // 2))
        if max_blocks % 2 == 1:
            max_blocks -= 1
        if max_blocks >= 4:
            cscv_section = cscv_pbo(trials, num_blocks=max_blocks)
    elif isinstance(extracted["precomputed_multiple_testing"], Mapping) and extracted["precomputed_multiple_testing"]:
        effective_trials = max(1, env_mcum, 1) if env_mcum is not None else 1
        dsr_section = {
            "source": "precomputed_input",
            "payload": extracted["precomputed_multiple_testing"],
            "dsr_effective_trials": effective_trials,
            "m_cum_env_applied": env_mcum,
        }
    elif psr_zero is not None and moments is not None:
        effective_trials = max(1, env_mcum, 1) if env_mcum is not None else 1
        eff_f = float(effective_trials)
        if eff_f > 1.0:
            z1 = norm_ppf(1.0 - 1.0 / eff_f)
            z2 = norm_ppf(1.0 - 1.0 / (eff_f * math.e))
            sr_thresh_eff = max(
                0.0,
                ((1.0 - EULER_MASCHERONI) * z1 + EULER_MASCHERONI * z2) / math.sqrt(max(t_len - 1, 1)),
            )
            dsr_eff = probabilistic_sharpe_ratio(moments, sr_thresh_eff)
        else:
            sr_thresh_eff = 0.0
            dsr_eff = psr_zero
        dsr_section = {
            "source": "single_trial_fallback",
            "num_trials_raw": 1,
            "effective_independent_trials": 1.0,
            "dsr_effective_trials": effective_trials,
            "m_cum_env_applied": env_mcum,
            "sr_threshold_effective": sr_thresh_eff,
            "dsr_raw": psr_zero,
            "dsr_effective": dsr_eff,
        }

    win_notionals = [float(w["traded_notional_usd"]) for w in windows if w.get("traded_notional_usd") is not None]
    total_notional = math.fsum(win_notionals) if win_notionals else extracted["explicit_notional"]
    cost_table = _summarize_cost_breakeven(
        risk["total_pnl_usd"],
        total_notional,
        extracted["explicit_cost_sweep"],
        extracted["explicit_breakeven_bps"],
    )
    regime_split = _summarize_regimes(extracted["per_regime"], windows)
    markout_is = _summarize_markout_and_is(
        markout_payload,
        extracted["embedded_markouts"],
        extracted["embedded_is"],
    )
    if breaker_payload is None and isinstance(payload, Mapping) and isinstance(payload.get("breaker_report"), Mapping):
        breaker_payload = payload["breaker_report"]
    breaker_summary = _summarize_breaker(breaker_payload)

    tearsheet = {
        "schema": "alephtx_quant_tearsheet_v1",
        "track_badge": resolve_track_badge(payload, track_override=track),
        "selected_arm": binding["selected_arm"],
        "selection_binding": binding,
        "split_role": split_role,
        "decision_unit": decision_unit,
        "coverage_sufficient_10h": coverage["coverage_sufficient_10h"],
        "coverage_evidence": coverage,
        "annualization_factor": None,
        "window_count": t_len,
        "window_ids": [w["window_id"] for w in windows],
        "window_pnls_usd": window_pnls,
        "cumulative_net_cash_usd": cum_pnl,
        "underwater_pct": risk["underwater_series"],
        "risk": risk,
        "moments": moments,
        "summary": {
            "window_count": t_len,
            "total_pnl_usd": risk["total_pnl_usd"],
            "dsr_effective_trials": effective_trials,
            "m_cum_env_applied": env_mcum,
            "decision_unit": decision_unit,
            "coverage_sufficient_10h": coverage["coverage_sufficient_10h"],
        },
        "statistics": {
            "psr_zero": psr_zero,
            "min_trl_95": min_trl_95,
            "min_trl_t2": min_trl_t2,
            "dsr": dsr_section,
            "cscv_pbo": cscv_section,
            "hac": hac,
            "bootstrap": boot,
        },
        "regime_split": regime_split,
        "cost_breakeven": cost_table,
        "markout_and_is": markout_is,
        "breaker": breaker_summary,
        "symbol_nets_usd": extracted["symbol_nets"],
        "windows": windows,
    }
    verdict, reasons = _evaluate_tearsheet_verdict(tearsheet)
    tearsheet["recommended_status"] = verdict
    tearsheet["verdict_reasons"] = reasons
    return tearsheet


def _fmt_num(val: Any, digits: int = 2, prefix: str = "", suffix: str = "") -> str:
    f = _finite_float(val)
    if f is None:
        return "n/a"
    return f"{prefix}{f:,.{digits}f}{suffix}"


def _fmt_pct(val: Any, digits: int = 2, *, scale_100: bool = False) -> str:
    f = _finite_float(val)
    if f is None:
        return "n/a"
    if scale_100:
        f *= 100.0
    return f"{f:.{digits}f}%"


def _render_line_svg(
    values: Sequence[float],
    labels: Sequence[str],
    *,
    title: str,
    stroke: str,
    fill: str,
    unit_prefix: str = "",
    unit_suffix: str = "",
    width: int = 760,
    height: int = 220,
) -> str:
    """Render a self-contained inline SVG polyline + shaded zero-baseline chart."""
    pad_l, pad_r, pad_t, pad_b = 58, 20, 26, 30
    plot_w = width - pad_l - pad_r
    plot_h = height - pad_t - pad_b
    n = len(values)
    lo = min(0.0, min(values))
    hi = max(0.0, max(values))
    if hi - lo < 1e-9:
        hi = lo + 1.0
        lo = lo - 1.0

    def _x(idx: int) -> float:
        if n <= 1:
            return pad_l + plot_w / 2.0
        return pad_l + (idx / (n - 1)) * plot_w

    def _y(val: float) -> float:
        frac = (val - lo) / (hi - lo)
        return pad_t + (1.0 - frac) * plot_h

    y_zero = _y(0.0)
    pts = [(_x(i), _y(v)) for i, v in enumerate(values)]
    poly_pts = " ".join(f"{px:.1f},{py:.1f}" for px, py in pts)
    area_pts = f"{pts[0][0]:.1f},{y_zero:.1f} {poly_pts} {pts[-1][0]:.1f},{y_zero:.1f}"

    circles = "".join(
        f'<circle cx="{px:.1f}" cy="{py:.1f}" r="3" fill="{stroke}">'
        f"<title>{html.escape(str(labels[i]))}: {unit_prefix}{values[i]:.2f}{unit_suffix}</title></circle>"
        for i, (px, py) in enumerate(pts)
    )
    first_lbl = html.escape(str(labels[0])) if labels else ""
    last_lbl = html.escape(str(labels[-1])) if labels else ""

    return (
        f'<svg viewBox="0 0 {width} {height}" width="100%" height="{height}" '
        f'role="img" aria-label="{html.escape(title)}">'
        f'<rect x="0" y="0" width="{width}" height="{height}" rx="8" fill="#0f172a" />'
        f'<text x="{pad_l}" y="17" fill="#e2e8f0" font-size="12" font-weight="600">{html.escape(title)}</text>'
        f'<line x1="{pad_l}" y1="{y_zero:.1f}" x2="{width - pad_r}" y2="{y_zero:.1f}" '
        f'stroke="#475569" stroke-dasharray="4,4" stroke-width="1" />'
        f'<polygon points="{area_pts}" fill="{fill}" opacity="0.22" />'
        f'<polyline fill="none" stroke="{stroke}" stroke-width="2.2" points="{poly_pts}" />'
        f"{circles}"
        f'<text x="8" y="{pad_t + 8}" fill="#94a3b8" font-size="10">{unit_prefix}{hi:.2f}{unit_suffix}</text>'
        f'<text x="8" y="{y_zero + 3:.1f}" fill="#94a3b8" font-size="10">{unit_prefix}0{unit_suffix}</text>'
        f'<text x="8" y="{height - pad_b}" fill="#94a3b8" font-size="10">{unit_prefix}{lo:.2f}{unit_suffix}</text>'
        f'<text x="{pad_l}" y="{height - 10}" fill="#94a3b8" font-size="10">{first_lbl}</text>'
        f'<text x="{width - pad_r}" y="{height - 10}" text-anchor="end" fill="#94a3b8" font-size="10">{last_lbl}</text>'
        "</svg>"
    )


def _review_lines(tearsheet: Mapping[str, Any]) -> list[str]:
    """Keep the runner's review decision distinct from both statistical and breaker verdicts."""
    lines = []
    if tearsheet.get("research_review"):
        lines.append(f"Research review: {tearsheet['research_review']}")
    if tearsheet.get("live_authorized") is False:
        lines.append("Live authorization: NO")
    accounting = tearsheet.get("trial_accounting")
    if isinstance(accounting, Mapping):
        parts = [str(accounting["source"])] if "source" in accounting else []
        for key, label in (("new_trials", "new"), ("cumulative_trials", "cumulative")):
            if key in accounting:
                parts.append(f"{label}={accounting[key]}")
        lines.append(f"Trial accounting: {', '.join(parts)}")
    return lines


def render_tearsheet_html(tearsheet: Mapping[str, Any]) -> str:
    """Render a zero-CDN self-contained single-file HTML institutional tearsheet."""
    badge = tearsheet["track_badge"]
    risk = tearsheet["risk"]
    stats = tearsheet["statistics"]
    moments = tearsheet.get("moments") or {}
    hac = stats.get("hac") or {}
    boot = stats.get("bootstrap") or {}
    dsr = stats.get("dsr") or {}
    cscv = stats.get("cscv_pbo") or {}

    cum_svg = _render_line_svg(
        tearsheet["cumulative_net_cash_usd"],
        tearsheet["window_ids"],
        title="Cumulative Net Cash (USD)",
        stroke="#38bdf8",
        fill="#38bdf8",
        unit_prefix="$",
    )
    uw_svg = _render_line_svg(
        tearsheet["underwater_pct"],
        tearsheet["window_ids"],
        title="Underwater Drawdown (% of Peak Equity)",
        stroke="#f87171",
        fill="#ef4444",
        unit_suffix="%",
    )

    dsr_raw_val = dsr.get("dsr_raw")
    dsr_eff_val = dsr.get("dsr_effective")
    if dsr_raw_val is None and dsr.get("source") != "precomputed_input" and isinstance(dsr.get("payload"), Mapping):
        first_cohort = next(iter(dsr["payload"].values()), None)
        if isinstance(first_cohort, Mapping):
            dsr_raw_val = first_cohort.get("dsr_raw")
            dsr_eff_val = first_cohort.get("dsr_effective")

    stat_rows = [
        ("Selection binding", (tearsheet.get("selection_binding") or {}).get("status", "UNBOUND")),
        ("Windows", str(tearsheet["window_count"])),
        ("Total Net Cash (USD)", _fmt_num(risk.get("total_pnl_usd"), 2, "$")),
        ("Mean Net / Window", _fmt_num(risk.get("mean_pnl_usd"), 2, "$")),
        ("Per-Window Sharpe Ratio", _fmt_num(moments.get("sr"), 3)),
        ("PSR(SR*=0)", _fmt_pct(stats.get("psr_zero"), 2, scale_100=True)),
        ("DSR (Raw Trials)", _fmt_pct(dsr_raw_val, 2, scale_100=True)),
        ("DSR (Effective N_eff)", _fmt_pct(dsr_eff_val, 2, scale_100=True)),
        ("MinTRL (95% conf, windows)", _fmt_num(stats.get("min_trl_95"), 1)),
        ("MinTRL (t=2.0, windows)", _fmt_num(stats.get("min_trl_t2"), 1)),
        ("CSCV PBO", _fmt_pct(cscv.get("pbo"), 2, scale_100=True)),
        ("Newey-West HAC t-stat", _fmt_num(hac.get("hac_t_stat"), 3)),
        ("Naive IID t-stat", _fmt_num(hac.get("naive_t_stat"), 3)),
        ("HAC Long-Run Var Ratio", _fmt_num(hac.get("long_run_var_ratio"), 3)),
        ("Bootstrap Mean 95% LB", _fmt_num(boot.get("mean_ci95_lower"), 2, "$")),
        ("Bootstrap Total 95% LB", _fmt_num(boot.get("total_ci95_lower"), 2, "$")),
        ("Bootstrap Sharpe 95% LB", _fmt_num(boot.get("sharpe_ci95_lower"), 3)),
        ("Bootstrap p-value", _fmt_num(boot.get("p_value"), 4)),
        ("Sortino (per window)", _fmt_num(risk.get("sortino"), 3)),
        ("Calmar (per window)", _fmt_num(risk.get("calmar"), 3)),
        ("Ulcer Index (%)", _fmt_num(risk.get("ulcer_index"), 3)),
        ("Max Drawdown (USD)", _fmt_num(risk.get("max_drawdown_usd"), 2, "$")),
        ("Max Drawdown (%)", _fmt_pct(risk.get("max_drawdown_pct"), 2)),
        ("Longest Underwater (windows)", str(risk.get("longest_underwater_windows"))),
        ("Win Rate", _fmt_pct(risk.get("win_rate"), 2, scale_100=True)),
        ("Profit Factor", _fmt_num(risk.get("profit_factor"), 3)),
    ]
    capacity = tearsheet.get("capacity_evidence")
    if isinstance(capacity, Mapping):
        stat_rows.extend([
            ("Venue-qualified maker volume (USD)", _fmt_num(capacity.get("qualified_maker_volume_usd"), 2, "$")),
            ("Unverified maker volume (USD)", _fmt_num(capacity.get("unverified_maker_volume_usd"), 2, "$")),
        ])
    stats_html = "".join(
        f"<tr><td>{html.escape(k)}</td><td class=\"num\">{html.escape(v)}</td></tr>"
        for k, v in stat_rows
    )

    # US_RTH vs Non-RTH split section
    reg = tearsheet.get("regime_split")
    if isinstance(reg, Mapping):
        rth = reg["us_rth"]
        non_rth = reg["non_rth"]
        regime_html = (
            "<table><thead><tr><th>Regime</th><th class=\"num\">Net (USD)</th>"
            "<th class=\"num\">Hours</th><th class=\"num\">$/h</th></tr></thead><tbody>"
            f"<tr><td>US_RTH</td><td class=\"num\">{_fmt_num(rth.get('net_usd'), 2, '$')}</td>"
            f"<td class=\"num\">{_fmt_num(rth.get('hours'), 1)}</td>"
            f"<td class=\"num\">{_fmt_num(rth.get('usd_per_hour'), 2, '$')}</td></tr>"
            f"<tr><td>Non-RTH</td><td class=\"num\">{_fmt_num(non_rth.get('net_usd'), 2, '$')}</td>"
            f"<td class=\"num\">{_fmt_num(non_rth.get('hours'), 1)}</td>"
            f"<td class=\"num\">{_fmt_num(non_rth.get('usd_per_hour'), 2, '$')}</td></tr>"
            "</tbody></table>"
            f"<p class=\"muted\">US_RTH Net Share: "
            f"{html.escape(_fmt_pct(reg.get('us_rth_net_share'), 1, scale_100=True))}</p>"
        )
    else:
        regime_html = "<p class=\"muted\">US_RTH vs Non-RTH split not provided in input.</p>"

    # Cost breakeven table
    cb = tearsheet.get("cost_breakeven") or {}
    cb_rows = cb.get("rows") or []
    cost_rows_html = "".join(
        f"<tr><td class=\"num\">+{_fmt_num(r.get('extra_bps'), 2)} bp</td>"
        f"<td class=\"num\">{_fmt_num(r.get('extra_cost_usd'), 2, '$')}</td>"
        f"<td class=\"num\">{_fmt_num(r.get('net_cash_usd'), 2, '$')}</td>"
        f"<td class=\"num\">{_fmt_num(r.get('cost_per_million_usd'), 2, '$')}</td></tr>"
        for r in cb_rows
    )
    empty_cost_row = '<tr><td colspan="4" class="muted">No notional/sweep data</td></tr>'
    cost_html = (
        f"<p><strong>Breakeven Extra Cost:</strong> "
        f"{html.escape(_fmt_num(cb.get('breakeven_extra_bps'), 3, suffix=' bps'))} "
        f"(Notional: {html.escape(_fmt_num(cb.get('total_traded_notional_usd'), 2, '$'))})</p>"
        "<table><thead><tr><th class=\"num\">Extra Cost</th><th class=\"num\">Cost Impact</th>"
        "<th class=\"num\">Net Cash</th><th class=\"num\">$/M Cost</th></tr></thead>"
        f"<tbody>{cost_rows_html or empty_cost_row}</tbody></table>"
    )

    # Markout & IS section
    mk = tearsheet.get("markout_and_is")
    if isinstance(mk, Mapping):
        mk_rows = "".join(
            f"<tr><td>{html.escape(str(h))}</td>"
            f"<td class=\"num\">{_fmt_num(obj.get('equal_weight_bps'), 2)}</td>"
            f"<td class=\"num\">{_fmt_num(obj.get('notional_weighted_bps'), 2)}</td></tr>"
            for h, obj in (mk.get("horizons") or {}).items()
        )
        is_items = "".join(
            f"<li><code>{html.escape(str(k))}</code>: {html.escape(str(v))}</li>"
            for k, v in (mk.get("implementation_shortfall") or {}).items()
        )
        empty_mk_row = '<tr><td colspan="3" class="muted">No horizon rows</td></tr>'
        markout_html = (
            "<table><thead><tr><th>Horizon</th><th class=\"num\">Equal (bps)</th>"
            "<th class=\"num\">Notional-Wtd (bps)</th></tr></thead>"
            f"<tbody>{mk_rows or empty_mk_row}</tbody></table>"
            + (f"<ul>{is_items}</ul>" if is_items else "")
        )
    else:
        markout_html = "<p class=\"muted\">Markout / Implementation Shortfall attribution not provided.</p>"

    # Breaker section
    brk = tearsheet.get("breaker")
    if isinstance(brk, Mapping):
        brk_rows = "".join(
            f"<tr><td>{html.escape(str(a.get('name', k)))}</td>"
            f"<td>{html.escape(str(a.get('status')))}</td>"
            f"<td class=\"num\">{html.escape(str(a.get('counterexample_count', 0)))}</td></tr>"
            for k, a in (brk.get("attacks") or {}).items()
        )
        breaker_html = (
            f"<p><strong>Breaker Verdict:</strong> "
            f"<span class=\"pill\">{html.escape(str(brk.get('verdict')))}</span></p>"
            "<table><thead><tr><th>Attack</th><th>Status</th><th class=\"num\">Counterexamples</th></tr></thead>"
            f"<tbody>{brk_rows}</tbody></table>"
        )
    else:
        breaker_html = "<p class=\"muted\">Breaker report not attached.</p>"

    title = f"AlephTX Quant Tear-Sheet — {badge['label']}"
    admission = html.escape(str(tearsheet.get("recommended_status") or "NOT_EVALUATED"))
    if "kill_reason" in tearsheet:
        reason = tearsheet.get("kill_reason")
        if reason:
            admission += f" ({html.escape(str(reason))})"
        verdict, _ = _statistical_verdict(tearsheet)
        admission += f" · Statistical verdict: {html.escape(verdict)}"
    else:
        admission += " (statistical screen only, no candidate decision)"
    for line in _review_lines(tearsheet):
        admission += f" · {html.escape(line)}"
    return f"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>{html.escape(title)}</title>
<style>
  :root {{
    color-scheme: dark;
    --bg: #020617;
    --card: #0f172a;
    --border: #1e293b;
    --text: #e2e8f0;
    --muted: #94a3b8;
    --accent: #38bdf8;
  }}
  body {{
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, monospace;
    background: var(--bg);
    color: var(--text);
    margin: 0;
    padding: 24px;
    line-height: 1.45;
  }}
  .wrap {{ max-width: 1120px; margin: 0 auto; }}
  .header {{
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    border-bottom: 1px solid var(--border);
    padding-bottom: 16px;
    margin-bottom: 20px;
  }}
  .badge {{
    background: #1e293b;
    border: 1px solid #38bdf8;
    color: #e0f2fe;
    padding: 6px 12px;
    border-radius: 999px;
    font-size: 12px;
    font-weight: 700;
    letter-spacing: 0.03em;
  }}
  .grid {{
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(320px, 1fr));
    gap: 16px;
    margin-bottom: 18px;
  }}
  .card {{ background: var(--card); border: 1px solid var(--border); border-radius: 10px; padding: 16px; }}
  h1 {{ font-size: 20px; margin: 0; }}
  h2 {{
    font-size: 14px;
    margin: 0 0 10px 0;
    color: var(--accent);
    text-transform: uppercase;
    letter-spacing: 0.04em;
  }}
  table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
  th, td {{ padding: 6px 8px; border-bottom: 1px solid var(--border); text-align: left; }}
  th.num, td.num {{ text-align: right; font-variant-numeric: tabular-nums; }}
  .muted {{ color: var(--muted); font-size: 12px; }}
  .pill {{
    display: inline-block;
    padding: 2px 8px;
    border-radius: 6px;
    background: #1e293b;
    border: 1px solid #475569;
    font-weight: 600;
  }}
</style>
</head>
<body>
<div class="wrap">
  <div class="header">
    <div>
      <h1>{html.escape(title)}</h1>
      <div class="muted">
        Decision unit: {html.escape(str(tearsheet.get('decision_unit') or 'unverified_duration_window'))}
        · Research admission: {admission}
        · Arm: {html.escape(str(tearsheet.get('selected_arm') or 'default'))}
      </div>
    </div>
    <div class="badge">{html.escape(badge['label'])} · {html.escape(badge['policy'])}</div>
  </div>

  <div class="grid">
    <div class="card">{cum_svg}</div>
    <div class="card">{uw_svg}</div>
  </div>

  <div class="grid">
    <div class="card">
      <h2>Institutional Statistics &amp; Risk Ratios</h2>
      <table><tbody>{stats_html}</tbody></table>
    </div>
    <div class="card">
      <h2>Cost Breakeven Sweep</h2>
      {cost_html}
      <h2 style="margin-top:18px;">US_RTH vs Non-RTH Split</h2>
      {regime_html}
      <h2 style="margin-top:18px;">Markout &amp; Implementation Shortfall</h2>
      {markout_html}
      <h2 style="margin-top:18px;">Adversarial Breaker Summary</h2>
      {breaker_html}
    </div>
  </div>
</div>
</body>
</html>
"""


def write_tearsheet(
    tearsheet: Mapping[str, Any],
    *,
    output_json: Path | None = None,
    output_html: Path | None = None,
) -> tuple[Path | None, Path | None]:
    """Write tearsheet JSON and zero-CDN HTML files to disk."""
    if output_json is not None:
        output_json.parent.mkdir(parents=True, exist_ok=True)
        output_json.write_text(
            json.dumps(tearsheet, indent=2, sort_keys=True, allow_nan=False) + "\n",
            encoding="utf-8",
        )
    if output_html is not None:
        output_html.parent.mkdir(parents=True, exist_ok=True)
        output_html.write_text(render_tearsheet_html(tearsheet), encoding="utf-8")
    return output_json, output_html


def _evaluate_tearsheet_verdict(tearsheet: Mapping[str, Any]) -> tuple[str, list[str]]:
    risk = tearsheet.get("risk") or {}
    stats = tearsheet.get("statistics") or {}
    dsr = stats.get("dsr") or {}
    cscv = stats.get("cscv_pbo") or {}
    breaker = tearsheet.get("breaker") or {}

    dsr_eff_val = _finite_float(dsr.get("dsr_effective"))

    n_windows = int(tearsheet.get("window_count") or 0)
    total_pnl = _finite_float(risk.get("total_pnl_usd"), 0.0) or 0.0
    min_trl_95 = _finite_float(stats.get("min_trl_95"))
    pbo_val = _finite_float(cscv.get("pbo"))
    cov_ok = tearsheet.get("coverage_sufficient_10h") is True
    brk_verdict = str(breaker.get("verdict") or "").upper() or None

    reasons: list[str] = []
    if brk_verdict is not None and brk_verdict not in ("SURVIVED", "PASS"):
        verdict = "BREAKER_KILLED"
        reasons.append(f"Adversarial breaker failed with verdict={brk_verdict}.")
        return verdict, reasons

    binding = tearsheet.get("selection_binding") or {}
    if binding.get("status") not in ("BOUND", "SINGLE") or dsr.get("source") == "precomputed_input":
        return "DIAGNOSTIC_ONLY", [f"Unbound trial selection ({binding.get('reason', 'missing_binding')})."]

    checks_ok = True
    if not cov_ok:
        checks_ok = False
        reasons.append(f"Coverage is not certified 10h continuous ({tearsheet.get('decision_unit')}).")
    if total_pnl <= 0.0:
        checks_ok = False
        reasons.append(f"Total net PnL is non-positive ({_fmt_num(total_pnl, 2, '$')}).")
    else:
        reasons.append(f"Total net PnL is positive ({_fmt_num(total_pnl, 2, '$')}).")
    if dsr_eff_val is None or dsr_eff_val < 0.95:
        checks_ok = False
        reasons.append(f"DSR(N_eff) {_fmt_pct(dsr_eff_val, 1, scale_100=True)} is below 95.0%.")
    else:
        reasons.append(f"DSR(N_eff) {_fmt_pct(dsr_eff_val, 1, scale_100=True)} clears 95.0%.")
    if min_trl_95 is None or min_trl_95 > n_windows:
        checks_ok = False
        reasons.append(f"MinTRL(95%)={_fmt_num(min_trl_95, 1)} exceeds observed windows ({n_windows}).")
    else:
        reasons.append(f"Track record ({n_windows} windows) meets MinTRL(95%)={_fmt_num(min_trl_95, 1)}.")
    if pbo_val is not None:
        if pbo_val > 0.25:
            checks_ok = False
            reasons.append(f"CSCV PBO {_fmt_pct(pbo_val, 1, scale_100=True)} exceeds 25.0% cap.")
        else:
            reasons.append(f"CSCV PBO {_fmt_pct(pbo_val, 1, scale_100=True)} is within 25.0% cap.")
    if not cov_ok and total_pnl > 0.0:
        verdict = "DIAGNOSTIC_ONLY"
    else:
        verdict = "ADMISSION_READY" if checks_ok else "NOT_PROVEN"
    return verdict, reasons


def _statistical_verdict(tearsheet: Mapping[str, Any]) -> tuple[str, list[str]]:
    recorded = tearsheet.get("statistical_verdict")
    if isinstance(recorded, Mapping) and recorded.get("status") and isinstance(recorded.get("reasons"), list):
        return str(recorded["status"]), recorded["reasons"]
    return _evaluate_tearsheet_verdict(tearsheet)


def format_tearsheet_summary(tearsheet: Mapping[str, Any]) -> str:
    """Format a concise terminal verdict summary (per-10h decision unit, no 252-day annualization)."""
    badge = tearsheet.get("track_badge") or {}
    risk = tearsheet.get("risk") or {}
    stats = tearsheet.get("statistics") or {}
    moments = tearsheet.get("moments") or {}
    hac = stats.get("hac") or {}
    boot = stats.get("bootstrap") or {}
    dsr = stats.get("dsr") or {}
    cscv = stats.get("cscv_pbo") or {}
    cb = tearsheet.get("cost_breakeven") or {}
    breaker = tearsheet.get("breaker") or {}

    legacy = dsr.get("payload") if dsr.get("source") != "precomputed_input" else None
    first_cohort = next(iter(legacy.values()), None) if isinstance(legacy, Mapping) else None
    cohort_dsr = first_cohort if isinstance(first_cohort, Mapping) else {}
    dsr_eff_val = _finite_float(dsr.get("dsr_effective"))
    if dsr_eff_val is None:
        dsr_eff_val = _finite_float(cohort_dsr.get("dsr_effective"))

    n_windows = int(tearsheet.get("window_count") or 0)
    total_pnl = _finite_float(risk.get("total_pnl_usd"), 0.0) or 0.0
    psr_zero = _finite_float(stats.get("psr_zero"))
    min_trl_95 = _finite_float(stats.get("min_trl_95"))
    pbo_val = _finite_float(cscv.get("pbo"))
    brk_verdict = str(breaker.get("verdict") or "").upper() or None
    verdict, reasons = _statistical_verdict(tearsheet)
    decision = []
    if "kill_reason" in tearsheet:
        decision.append(f"Research admission: {tearsheet.get('recommended_status') or 'NOT_EVALUATED'}")
        if tearsheet.get("kill_reason"):
            decision.append(f"Admission reason: {tearsheet['kill_reason']}")
    mean_s = _fmt_num(risk.get("mean_pnl_usd"), 2, "$")
    win_s = _fmt_pct(risk.get("win_rate"), 1, scale_100=True)
    mdd_usd_s = _fmt_num(risk.get("max_drawdown_usd"), 2, "$")
    mdd_pct_s = _fmt_pct(risk.get("max_drawdown_pct"), 2)
    uw_s = risk.get("longest_underwater_windows")
    neff_val = dsr.get("effective_independent_trials")
    if neff_val is None:
        neff_val = cohort_dsr.get("effective_independent_trials")
    neff_s = _fmt_num(neff_val, 2)
    mcum_s = dsr.get("m_cum_env_applied")
    if mcum_s is None:
        mcum_s = cohort_dsr.get("m_cum_env_applied")
    hac_t_s = _fmt_num(hac.get("hac_t_stat"), 2)
    naive_t_s = _fmt_num(hac.get("naive_t_stat"), 2)
    lrv_s = _fmt_num(hac.get("long_run_var_ratio"), 2)
    ci_lo_s = _fmt_num(boot.get("mean_ci95_lower"), 2, "$")
    ci_hi_s = _fmt_num(boot.get("mean_ci95_upper"), 2, "$")
    p_nonpos_s = _fmt_pct(boot.get("prob_mean_nonpositive"), 1, scale_100=True)
    be_s = _fmt_num(cb.get("breakeven_extra_bps"), 3, suffix=" bps")

    lines = [
        *decision,
        *_review_lines(tearsheet),
        f"Statistical Verdict: {verdict}",
        f"Selection binding: {(tearsheet.get('selection_binding') or {}).get('status', 'UNBOUND')}",
        f"Track / Arm:      {badge.get('label', 'UNSPECIFIED')} | {tearsheet.get('selected_arm') or 'default'}",
        f"Decision unit:    {tearsheet.get('decision_unit')} ({n_windows} windows)",
        f"Net PnL / Mean:   {_fmt_num(total_pnl, 2, '$')} / {mean_s} per win (win rate {win_s})",
        f"Drawdown:         {mdd_usd_s} ({mdd_pct_s}), longest UW {uw_s} wins",
        f"Per-10h SR / PSR: {_fmt_num(moments.get('sr'), 3)} / {_fmt_pct(psr_zero, 1, scale_100=True)}",
        f"DSR_eff:          {_fmt_pct(dsr_eff_val, 1, scale_100=True)} (N_eff={neff_s}, M_cum={mcum_s})",
        f"MinTRL (95%):     {_fmt_num(min_trl_95, 1)} windows (observed {n_windows})",
        f"Newey-West HAC:   t={hac_t_s} (naive {naive_t_s}, LRV ratio {lrv_s})",
        f"Bootstrap 95% CI: [{ci_lo_s}, {ci_hi_s}], P(mean<=0)={p_nonpos_s}",
        f"CSCV PBO:         {_fmt_pct(pbo_val, 1, scale_100=True)}",
        f"Breakeven / Brk:  {be_s} | {brk_verdict or 'NOT_ATTACHED'}",
        "Statistical Reasons:",
    ]
    lines.extend(f"  - {r}" for r in reasons)
    return "\n".join(lines)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True, help="Primary 10h PnL / v5b / Track 01/02/03 JSON")
    parser.add_argument("--markout", type=Path, default=None, help="Optional markout / IS attribution JSON")
    parser.add_argument("--breaker", type=Path, default=None, help="Optional breaker_report.json")
    parser.add_argument(
        "--out-dir", type=Path, default=None, help="Directory to write tearsheet.json and tearsheet.html"
    )
    parser.add_argument("--output-json", type=Path, default=None, help="Explicit tearsheet.json path")
    parser.add_argument("--output-html", type=Path, default=None, help="Explicit tearsheet.html path")
    parser.add_argument("--track", type=str, default=None, help="Explicit track badge (track01|track02|track03)")
    parser.add_argument("--suite", type=str, default=None, help="Optional suite selector for nested v5b JSON")
    parser.add_argument("--arm", type=str, default=None, help="Optional arm name for multi-arm JSON")
    parser.add_argument(
        "--split-role",
        choices=("selection_dev", "diagnostic", "sealed_holdout"),
        default="selection_dev",
        help="Authorized split selector for Track 03 payloads",
    )
    parser.add_argument("--initial-capital", type=float, default=500.0)
    parser.add_argument("--hac-max-lag", type=int, default=None)
    parser.add_argument("--bootstrap-block-len", type=float, default=4.0)
    parser.add_argument("--bootstrap-n", type=int, default=2000)
    parser.add_argument("--bootstrap-seed", type=int, default=42)
    parser.add_argument(
        "--summary",
        action="store_true",
        help="Print a concise terminal verdict summary instead of raw JSON to stdout",
    )
    args = parser.parse_args(argv)

    def load(path: Path) -> Any:
        return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_fields)

    payload = load(args.input)
    markout_payload = load(args.markout) if args.markout else None
    breaker_payload = load(args.breaker) if args.breaker else None

    ts = generate_tearsheet(
        payload,
        markout_payload=markout_payload,
        breaker_payload=breaker_payload,
        track=args.track,
        arm=args.arm,
        suite=args.suite,
        split_role=args.split_role,
        initial_capital=args.initial_capital,
        hac_max_lag=args.hac_max_lag,
        bootstrap_block_len=args.bootstrap_block_len,
        bootstrap_n=args.bootstrap_n,
        bootstrap_seed=args.bootstrap_seed,
    )

    out_json = args.output_json or ((args.out_dir / "tearsheet.json") if args.out_dir else None)
    out_html = args.output_html or ((args.out_dir / "tearsheet.html") if args.out_dir else None)
    if out_json is not None or out_html is not None:
        write_tearsheet(ts, output_json=out_json, output_html=out_html)
    if args.summary:
        print(format_tearsheet_summary(ts))
    elif out_json is None and out_html is None:
        print(json.dumps(ts, indent=2, sort_keys=True, allow_nan=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
