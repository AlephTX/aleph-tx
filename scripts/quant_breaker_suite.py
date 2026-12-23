#!/usr/bin/env python3
"""Deterministic 5-attack adversarial Quant Breaker harness.

Pure Python stdlib only (no external packages, zero network calls). Evaluates
candidate strategies against five falsification attacks and emits a structured
`SURVIVED` or `BREAKER_KILLED` verdict with exact counterexamples:

1. Leave-One-Symbol-Out (LOSO) concentration decapitation (`Ex-Top1`, `Ex-Top2`)
2. Parameter neighborhood perturbation cliff (`+/-10%`, `+/-20%` neighbors)
3. Worst single 10h window survival & drawdown check
4. Extra-bps cost breakeven sweep (`0 / 0.25 / 0.50 / 1.00 bp`)
5. Latency / HTTP-429 degradation slope check (`10/310` vs `310/310_feed250`)

Strict comparative reports identify every scored row in `windows` with a unique
`window_id` and `tape_sha256`. A portfolio uses a mapping from pair identifiers to
SHA-256 digests. A single-tape replay uses one digest. Use lowercase hexadecimal.
All arms must use the same window and tape identities as the primary report.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from aleph_sealed_eval_gateway import funding_slot_evidence, track03_capacity_evidence  # noqa: E402
from audit_multiple_testing_overfitting import risk_adjusted_metrics  # noqa: E402

DEFAULT_COST_SWEEP_BPS: tuple[float, ...] = (0.0, 0.25, 0.50, 1.00)
TEN_HOUR_CONTINUOUS_MS: int = 36_000_000
DEFAULT_MAX_CONTINUOUS_GAP_MS: int = 60_000
SHA256_RE = re.compile(r"[0-9a-f]{64}")
WINDOW_NET_KEYS = ("net_cash_usd", "portfolio_net_cash_usd", "net_usd", "mtm_net_usd", "net_liquidation_pnl",
                   "net", "pnl_usd", "pnl")


def select_track03_split_block(
    payload: Mapping[str, Any],
    split_role: str | None = None,
) -> tuple[str | None, Mapping[str, Any] | None]:
    """Select the authorized split block (`selection_dev` vs `holdout`) for Track 03 payloads."""
    has_sel = isinstance(payload.get("selection_dev"), Mapping)
    has_holdout = isinstance(payload.get("holdout"), Mapping)
    if not has_sel and not has_holdout:
        return None, None

    if split_role == "sealed_holdout":
        if has_holdout:
            return "holdout", payload["holdout"]
        raise ValueError("split_role='sealed_holdout' requires a 'holdout' block in payload")

    if split_role in ("selection_dev", "diagnostic"):
        if has_sel:
            return "selection_dev", payload["selection_dev"]
        raise ValueError(
            f"refusing 'holdout' block under split_role={split_role!r} when 'selection_dev' is missing"
        )

    # Default unspecified adapter prefers `selection_dev` first and never shadows it with `holdout`.
    if has_sel:
        return "selection_dev", payload["selection_dev"]
    return "holdout", payload["holdout"]


def assess_ten_hour_coverage(
    payload: Any,
    unwrapped: Any,
    raw_windows: Any = None,
    *,
    split_role: str | None = None,
) -> dict[str, Any]:
    """Inspect duration, common intersection, continuity, and drain evidence across all windows/symbols."""
    if isinstance(unwrapped, Mapping):
        _, selected_split = select_track03_split_block(unwrapped, split_role)
        if selected_split is not None:
            payload = unwrapped = selected_split
            raw_windows = selected_split.get("windows")
    incomplete_reasons: list[str] = []
    unverified_reasons: list[str] = []
    missing_duration_windows: list[str] = []
    observed_durations_ms: list[float] = []
    common_intersection_min_ms: float | None = None
    full_10h_symbol_count: int | None = None
    symbol_count: int | None = None

    def _inspect_obj(obj: Mapping[str, Any], label: str) -> tuple[bool, bool, tuple[float, float] | None]:
        nonlocal full_10h_symbol_count, symbol_count
        has_complete_proof = False
        has_failure = False
        endpoint_span_ge_10h = False
        interval: tuple[float, float] | None = None

        sc = obj.get("symbol_count")
        fc = obj.get("full_10h_symbol_count")
        if isinstance(sc, int) and not isinstance(sc, bool) and sc > 0:
            symbol_count = sc if symbol_count is None else max(symbol_count, sc)
            if isinstance(fc, int) and not isinstance(fc, bool):
                full_10h_symbol_count = (
                    fc if full_10h_symbol_count is None else min(full_10h_symbol_count, fc)
                )
                if fc < sc:
                    incomplete_reasons.append(f"{label}:full_10h_symbol_count={fc}/{sc}")
                    has_failure = True
                else:
                    has_complete_proof = True

        cont = obj.get("is_full_10h_continuous")
        if isinstance(cont, bool):
            if not cont:
                incomplete_reasons.append(f"{label}:is_full_10h_continuous=false")
                has_failure = True
            else:
                has_complete_proof = True

        for key in (
            "common_decision_duration_ms",
            "common_eval_span_ms",
            "intersection_duration_ms",
            "eval_duration_ms",
            "observed_eval_span_ms",
            "duration_ms",
        ):
            val = _finite_float(obj.get(key))
            if val is not None:
                observed_durations_ms.append(val)
                if val < float(TEN_HOUR_CONTINUOUS_MS):
                    incomplete_reasons.append(f"{label}:{key}={int(val)}<{TEN_HOUR_CONTINUOUS_MS}")
                    has_failure = True
                else:
                    has_complete_proof = True

        for key in ("active_secs", "elapsed_secs", "duration_secs"):
            secs = _finite_float(obj.get(key))
            if secs is not None:
                val_ms = secs * 1000.0
                observed_durations_ms.append(val_ms)
                if val_ms < float(TEN_HOUR_CONTINUOUS_MS):
                    incomplete_reasons.append(f"{label}:{key}={secs:.1f}<36000.0")
                    has_failure = True
                else:
                    has_complete_proof = True

        hrs = _finite_float(obj.get("duration_hours"))
        if hrs is not None:
            observed_durations_ms.append(hrs * 3_600_000.0)
            if hrs < 10.0 - 1e-9:
                incomplete_reasons.append(f"{label}:duration_hours={hrs:.4f}<10.0")
                has_failure = True
            else:
                has_complete_proof = True

        max_allowed_raw = _finite_float(obj.get("max_allowed_gap_ms"))
        max_allowed_gap = (
            max_allowed_raw
            if max_allowed_raw is not None and max_allowed_raw > 0.0
            else float(DEFAULT_MAX_CONTINUOUS_GAP_MS)
        )
        gap_verified = False
        for gkey in ("max_gap_ms", "max_data_gap_ms", "largest_gap_ms"):
            gval = _finite_float(obj.get(gkey))
            if gval is not None:
                if gval < 0.0 or gval > max_allowed_gap:
                    incomplete_reasons.append(f"{label}:{gkey}={int(gval)}>{int(max_allowed_gap)}")
                    has_failure = True
                else:
                    gap_verified = True

        if obj.get("has_data_gaps") is True:
            incomplete_reasons.append(f"{label}:has_data_gaps=true")
            has_failure = True
        data_gaps = obj.get("data_gaps")
        if isinstance(data_gaps, list) and len(data_gaps) > 0:
            incomplete_reasons.append(f"{label}:data_gaps_count={len(data_gaps)}")
            has_failure = True

        if any(obj.get(k) is False for k in ("terminal_drain_verified", "drain_completed", "terminal_state_flat")):
            incomplete_reasons.append(f"{label}:terminal_drain_unverified")
            has_failure = True

        obj_intervals: list[tuple[float, float]] = []
        for start_k, end_k in (
            ("declared_start_ms", "declared_end_ms"),
            ("eval_start_ms", "eval_end_ms"),
            ("first_frame_ms", "last_frame_ms"),
            ("book_start_ms", "book_end_ms"),
            ("start_ms", "end_ms"),
        ):
            t0 = _finite_float(obj.get(start_k))
            t1 = _finite_float(obj.get(end_k))
            if t0 is not None and t1 is not None:
                if t1 < t0:
                    incomplete_reasons.append(f"{label}:{end_k}<{start_k}")
                    has_failure = True
                else:
                    obj_intervals.append((t0, t1))
                    span = t1 - t0
                    observed_durations_ms.append(span)
                    if span < float(TEN_HOUR_CONTINUOUS_MS):
                        incomplete_reasons.append(
                            f"{label}:{end_k}-{start_k}={int(span)}<{TEN_HOUR_CONTINUOUS_MS}"
                        )
                        has_failure = True
                    else:
                        endpoint_span_ge_10h = True

        if len(obj_intervals) >= 2:
            inter_s = max(s for s, _ in obj_intervals)
            inter_e = min(e for _, e in obj_intervals)
            interval = (inter_s, inter_e)
            inter_span = inter_e - inter_s
            observed_durations_ms.append(inter_span)
            if inter_span < float(TEN_HOUR_CONTINUOUS_MS):
                incomplete_reasons.append(
                    f"{label}:interval_intersection_ms={int(inter_span)}<{TEN_HOUR_CONTINUOUS_MS}"
                )
                has_failure = True
        elif len(obj_intervals) == 1:
            interval = obj_intervals[0]

        if endpoint_span_ge_10h and not has_complete_proof:
            if gap_verified:
                has_complete_proof = True
            else:
                unverified_reasons.append(f"{label}:endpoints_only_span_without_continuity_proof")

        if has_failure:
            has_complete_proof = False
        return has_complete_proof, has_failure, interval

    def _inspect_symbol_group(syms_obj: Any, group_label: str) -> tuple[bool, bool, tuple[float, float] | None]:
        nonlocal common_intersection_min_ms
        sym_entries: list[tuple[str, Mapping[str, Any]]] = []
        if isinstance(syms_obj, list):
            for idx, s_obj in enumerate(syms_obj):
                if isinstance(s_obj, Mapping):
                    s_name = str(s_obj.get("symbol") or idx)
                    raw_rep = s_obj.get("report")
                    rep: Mapping[str, Any] = raw_rep if isinstance(raw_rep, Mapping) else s_obj
                    sym_entries.append((s_name, rep))
        elif isinstance(syms_obj, Mapping):
            for s_name, s_obj in syms_obj.items():
                if isinstance(s_obj, Mapping):
                    raw_rep = s_obj.get("report")
                    rep: Mapping[str, Any] = raw_rep if isinstance(raw_rep, Mapping) else s_obj
                    sym_entries.append((str(s_name), rep))

        if not sym_entries:
            return False, False, None

        all_complete = True
        any_fail = False
        intervals: list[tuple[float, float]] = []
        for s_name, rep in sym_entries:
            s_complete, s_fail, s_int = _inspect_obj(rep, f"{group_label}:symbol:{s_name}")
            all_complete = all_complete and s_complete
            any_fail = any_fail or s_fail
            if s_int is not None:
                intervals.append(s_int)

        common_interval: tuple[float, float] | None = None
        if len(intervals) >= 2:
            common_start = max(s for s, _ in intervals)
            common_end = min(e for _, e in intervals)
            common_interval = (common_start, common_end)
            common_span = common_end - common_start
            observed_durations_ms.append(common_span)
            common_intersection_min_ms = (
                common_span
                if common_intersection_min_ms is None
                else min(common_intersection_min_ms, common_span)
            )
            if common_span < float(TEN_HOUR_CONTINUOUS_MS):
                incomplete_reasons.append(
                    f"{group_label}:symbol_common_intersection_ms={int(common_span)}<{TEN_HOUR_CONTINUOUS_MS}"
                )
                any_fail = True
        elif len(intervals) == 1:
            common_interval = intervals[0]
        if 0 < len(intervals) < len(sym_entries):
            unverified_reasons.append(
                f"{group_label}:partial_symbol_intervals={len(intervals)}/{len(sym_entries)}"
            )

        if len(sym_entries) >= 2:
            group_complete = all_complete and (not any_fail) and len(intervals) == len(sym_entries)
        else:
            group_complete = all_complete and (not any_fail)
        return group_complete, any_fail, common_interval

    top_complete = False
    for tag, cand in (("payload", payload), ("unwrapped", unwrapped)):
        if isinstance(cand, Mapping):
            obj_complete, obj_fail, _ = _inspect_obj(cand, tag)
            syms = cand.get("symbols") if cand.get("symbols") is not None else cand.get("arms")
            sym_complete, sym_fail, _ = _inspect_symbol_group(syms, tag)
            if (obj_complete or sym_complete) and not (obj_fail or sym_fail):
                top_complete = True

    raw_win_list = raw_windows if isinstance(raw_windows, list) else (
        unwrapped.get("windows") if isinstance(unwrapped, Mapping) else None
    )
    if isinstance(unwrapped, list):
        raw_win_list = unwrapped
    elif not isinstance(raw_win_list, list) and isinstance(unwrapped, Mapping):
        by_window = unwrapped.get("by_window")
        if isinstance(by_window, Mapping):
            raw_win_list = [
                {"window_id": window_id, **details} if isinstance(details, Mapping) else details
                for window_id, details in by_window.items()
            ]
    raw_items = list(raw_win_list) if isinstance(raw_win_list, list) else []
    terminal_rows = raw_items or [unwrapped]
    terminal_confirmed = all(
        isinstance(row, Mapping)
        and any(row.get(k) is True for k in ("terminal_drain_verified", "drain_completed", "terminal_state_flat"))
        and not any(row.get(k) is False for k in ("terminal_drain_verified", "drain_completed", "terminal_state_flat"))
        for row in terminal_rows
    )
    seen_intervals: list[tuple[float, float, str]] = []
    seen_explicit_ids: set[str] = set()
    seen_sources: set[str] = set()
    seen_payloads: set[str] = set()
    if raw_items:
        for idx, item in enumerate(raw_items):
            if not isinstance(item, Mapping):
                w_id = f"W{idx + 1}"
                missing_duration_windows.append(w_id)
                if isinstance(item, (int, float)) and not isinstance(item, bool):
                    unverified_reasons.append(f"window:{w_id}:bare_numeric_window_missing_10h_proof")
                else:
                    unverified_reasons.append(f"window:{w_id}:non_object_window_missing_10h_proof")
                continue
            explicit_id_raw = item.get("window_id") or item.get("win") or item.get("id")
            explicit_id = str(explicit_id_raw).strip() if explicit_id_raw is not None else ""
            w_id = explicit_id or f"W{idx + 1}"
            if explicit_id:
                if explicit_id in seen_explicit_ids:
                    incomplete_reasons.append(f"duplicate_window_id:{explicit_id}")
                seen_explicit_ids.add(explicit_id)
            for src_key in ("tape_sha256", "source_sha256", "tape_path"):
                src_val = item.get(src_key)
                if isinstance(src_val, str) and src_val.strip():
                    token = f"{src_key}:{src_val.strip()}"
                    if token in seen_sources:
                        incomplete_reasons.append(f"duplicate_window_source:{w_id}:{src_key}")
                    seen_sources.add(token)
            if len(raw_items) >= 2:
                canonical = json.dumps(item, sort_keys=True, default=str)
                if canonical in seen_payloads:
                    incomplete_reasons.append(f"duplicate_window_payload:{w_id}")
                seen_payloads.add(canonical)
            w_complete, w_fail, w_int = _inspect_obj(item, f"window:{w_id}")
            syms = item.get("symbols") if item.get("symbols") is not None else item.get("arms")
            s_complete, s_fail, s_common_int = _inspect_symbol_group(syms, f"window:{w_id}")
            if w_int is not None and s_common_int is not None:
                eff_s = max(w_int[0], s_common_int[0])
                eff_e = min(w_int[1], s_common_int[1])
                eff_int: tuple[float, float] | None = (eff_s, eff_e)
                if (eff_e - eff_s) < float(TEN_HOUR_CONTINUOUS_MS):
                    incomplete_reasons.append(
                        f"window:{w_id}:interval_intersection_ms={int(eff_e - eff_s)}<{TEN_HOUR_CONTINUOUS_MS}"
                    )
                    w_fail = True
            else:
                eff_int = s_common_int if s_common_int is not None else w_int
            if eff_int is not None:
                seen_intervals.append((eff_int[0], eff_int[1], w_id))
            if not w_fail and not s_fail and not (w_complete or s_complete):
                missing_duration_windows.append(w_id)
                unverified_reasons.append(f"window:{w_id}:missing_10h_proof")

        seen_intervals.sort(key=lambda t: (t[0], t[1], t[2]))
        for idx in range(1, len(seen_intervals)):
            prev_s, prev_e, prev_w = seen_intervals[idx - 1]
            cur_s, cur_e, cur_w = seen_intervals[idx]
            if cur_s < prev_e:
                incomplete_reasons.append(
                    f"window_overlap:{prev_w}[{int(prev_s)},{int(prev_e)}]:{cur_w}[{int(cur_s)},{int(cur_e)}]"
                )

    dedup_reasons = list(dict.fromkeys(incomplete_reasons))
    dedup_unverified = list(dict.fromkeys(unverified_reasons))
    evidence_present = bool(dedup_reasons or dedup_unverified or observed_durations_ms or top_complete)
    if dedup_reasons:
        coverage_sufficient: bool | None = False
    elif raw_items:
        coverage_sufficient = None if (missing_duration_windows or dedup_unverified) else True
    else:
        coverage_sufficient = True if (top_complete and not dedup_unverified) else None

    return {
        "evidence_present": evidence_present,
        "coverage_sufficient_10h": coverage_sufficient,
        "terminal_confirmed_all_windows": terminal_confirmed,
        "observed_max_duration_ms": max(observed_durations_ms) if observed_durations_ms else None,
        "observed_min_duration_ms": min(observed_durations_ms) if observed_durations_ms else None,
        "common_intersection_min_ms": common_intersection_min_ms,
        "full_10h_symbol_count": full_10h_symbol_count,
        "symbol_count": symbol_count,
        "incomplete_reasons": dedup_reasons,
        "unverified_reasons": dedup_unverified,
        "missing_duration_windows": missing_duration_windows,
    }


@dataclass(frozen=True)
class BreakerThresholds:
    """Configurable falsification thresholds for the 5-attack Breaker suite."""

    initial_capital_usd: float = 500.0
    max_single_symbol_share: float = 0.50
    require_ex_top2_positive: bool = True
    min_neighbor_survival_fraction: float = 0.75
    max_cliff_drop_pct: float = 85.0
    max_neighbor_cv: float | None = None
    max_single_window_loss_usd: float | None = None
    max_drawdown_usd: float | None = None
    max_margin_utilization: float = 1.0
    min_breakeven_extra_bps: float = 0.25
    cost_sweep_bps: tuple[float, ...] = DEFAULT_COST_SWEEP_BPS
    max_latency_drop_pct: float = 50.0
    max_orphan_rate_jump: float = 0.05
    require_degraded_positive: bool = True
    funding_carry_mode: bool = False
    strict: bool = False

    def resolved_max_window_loss(self) -> float:
        if self.max_single_window_loss_usd is not None:
            return float(self.max_single_window_loss_usd)
        return 0.15 * float(self.initial_capital_usd)

    def resolved_max_drawdown(self) -> float:
        if self.max_drawdown_usd is not None:
            return float(self.max_drawdown_usd)
        return 0.25 * float(self.initial_capital_usd)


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


def extract_funding_aware_net(
    mapping: Mapping[str, Any],
    keys: Sequence[str],
    *,
    carry_mode: bool = False,
) -> float | None:
    """Resolve cash PnL accounting for Track 02 realized funding attribution without double counting."""
    base = _first_finite(mapping, keys)
    with_funding: float | None = None

    fa = mapping.get("funding_attribution")
    if isinstance(fa, Mapping):
        wf = _finite_float(fa.get("net_cash_with_realized_funding_usd"))
        if wf is not None:
            with_funding = wf
        else:
            rf = _finite_float(fa.get("realized_funding_net_usd"))
            if rf is not None and base is not None:
                with_funding = base + rf

    if with_funding is None:
        wf = _first_finite(
            mapping,
            ("portfolio_net_cash_with_realized_funding_usd", "net_cash_with_realized_funding_usd"),
        )
        if wf is not None:
            with_funding = wf
        elif base is not None:
            pf = _first_finite(
                mapping,
                ("portfolio_realized_funding_net_usd", "realized_funding_net_usd"),
            )
            if pf is not None:
                with_funding = base + pf

    if with_funding is None and base is not None:
        syms = mapping.get("symbols")
        sym_rf_sum = 0.0
        saw_sym_funding = False
        sym_objs: list[Mapping[str, Any]] = []
        if isinstance(syms, list):
            for s in syms:
                if isinstance(s, Mapping):
                    rep = s.get("report")
                    sym_objs.append(rep if isinstance(rep, Mapping) else s)
        elif isinstance(syms, Mapping):
            for s in syms.values():
                if isinstance(s, Mapping):
                    rep = s.get("report")
                    sym_objs.append(rep if isinstance(rep, Mapping) else s)
        for rep in sym_objs:
            s_fa = rep.get("funding_attribution")
            if isinstance(s_fa, Mapping):
                s_rf = _finite_float(s_fa.get("realized_funding_net_usd"))
                if s_rf is not None:
                    sym_rf_sum += s_rf
                    saw_sym_funding = True
        if saw_sym_funding:
            with_funding = base + sym_rf_sum

    if with_funding is None:
        return base
    if base is None or carry_mode:
        return with_funding
    return min(base, with_funding)


def _inspect_funding_evidence(
    unwrapped: Any,
    *,
    split_role: str | None = None,
    required: bool | None = None,
) -> dict[str, Any]:
    """Report missing or unmeasured settlements in the selected portfolio and its windows."""
    selected = unwrapped
    if isinstance(unwrapped, Mapping):
        _, block = select_track03_split_block(unwrapped, split_role)
        if block is not None:
            selected = block
    if isinstance(selected, dict):
        top_slots, top_ok = funding_slot_evidence(selected)
        raw_windows = selected.get("windows", selected.get("by_window", []))
    else:
        top_slots, top_ok = 0, None
        raw_windows = selected
    windows = list(raw_windows.values()) if isinstance(raw_windows, dict) else raw_windows
    if required is None:
        candidates = [selected, *(windows if isinstance(windows, list) else [])]
        required = any(
            isinstance(candidate, Mapping) and (
                "portfolio_unverified_settlement_slots" in candidate
                or "funding_attribution" in candidate
                or {"terminal_inv_primary", "terminal_inv_hedge", "peak_gross_notional_usd"} <= candidate.keys()
            )
            for candidate in candidates
        )
    reasons: list[str] = []
    window_slots = 0
    incomplete = top_ok is False
    unaudited = False
    for index, window in enumerate(windows if isinstance(windows, list) else []):
        slots, ok = funding_slot_evidence(window) if isinstance(window, dict) else (0, None)
        window_slots += slots
        incomplete |= ok is False
        unaudited |= ok is None
        if slots:
            reasons.append(f"window:{index + 1}:unverified_settlement_slots={slots}")
    total = max(top_slots, window_slots)
    complete: bool | None = not incomplete and not total
    if complete and (unaudited or (not windows and top_ok is not True)):
        complete = False if required else None
        if required:
            reasons.append("missing_funding_slot_audit")
    if complete is False and not reasons:
        reasons.append("incomplete_funding_slot_audit")
    return {
        "unverified_settlement_slots": total,
        "funding_evidence_complete": complete,
        "funding_audit_required": required,
        "reasons": reasons,
    }


def unwrap_v5b_suite(
    payload: Any,
    *,
    suite: str | None = None,
    arm: str | None = None,
) -> tuple[Any, Mapping[str, Any] | None, str | None]:
    """Unwrap nested `v5b` (`suites`), Track 01 (`results`), or Track 03 (`wp_r2_redesign`/`wp_r1_as_is`) payloads."""
    if not isinstance(payload, Mapping):
        return payload, None, arm

    # 1. Nested v5b `suites -> <suite> -> <arm>`
    if isinstance(payload.get("suites"), Mapping) and payload["suites"]:
        suites = payload["suites"]
        if suite is not None:
            if suite not in suites or not isinstance(suites[suite], Mapping):
                raise ValueError(f"unknown v5b suite {suite!r}; available={sorted(suites.keys())}")
            suite_name = suite
        elif arm is not None:
            matching = [
                s_name for s_name in sorted(suites.keys())
                if isinstance(suites[s_name], Mapping) and arm in suites[s_name]
            ]
            suite_name = matching[0] if matching else sorted(suites.keys())[0]
        else:
            suite_name = sorted(suites.keys())[0]

        suite_dict = suites[suite_name]
        if not isinstance(suite_dict, Mapping) or not suite_dict:
            raise ValueError(f"v5b suite {suite_name!r} has no mapping arms")

        mapping_arms = [k for k in sorted(suite_dict.keys()) if isinstance(suite_dict[k], Mapping)]
        if not mapping_arms:
            raise ValueError(f"v5b suite {suite_name!r} contains no arm objects")

        if arm is not None:
            if arm not in suite_dict or not isinstance(suite_dict[arm], Mapping):
                raise ValueError(f"unknown v5b arm {arm!r} in suite {suite_name!r}; available={mapping_arms}")
            arm_name = arm
        elif (
            "sequential_310_310_feed250" in suite_dict
            and isinstance(suite_dict["sequential_310_310_feed250"], Mapping)
        ):
            arm_name = "sequential_310_310_feed250"
        elif "sequential_310_310" in suite_dict and isinstance(suite_dict["sequential_310_310"], Mapping):
            arm_name = "sequential_310_310"
        else:
            arm_name = mapping_arms[0]

        return suite_dict[arm_name], suite_dict, arm_name

    # 2. Track 01 (`results -> <arm> -> {aggregate, by_window}`)
    if isinstance(payload.get("results"), Mapping) and payload["results"]:
        results = payload["results"]
        mapping_arms = [k for k in sorted(results.keys()) if isinstance(results[k], Mapping)]
        if mapping_arms and any(
            isinstance(results[k].get("by_window"), Mapping) for k in mapping_arms
        ):
            if arm is not None:
                if arm not in results or not isinstance(results[arm], Mapping):
                    raise ValueError(f"unknown Track 01 arm {arm!r}; available={mapping_arms}")
                arm_name = arm
            else:
                def _t1_score(k: str) -> float:
                    agg = results[k].get("aggregate")
                    if isinstance(agg, Mapping):
                        val = _first_finite(
                            agg,
                            ("mtm_incl_residual_net_0_0_usd", "realized_only_net_0_0_usd", "net_prem_mtm_usd"),
                            -1e18,
                        )
                        return val if val is not None else -1e18
                    return -1e18
                arm_name = max(mapping_arms, key=_t1_score)
            return results[arm_name], results, arm_name

    # 3. Track 03 (`wp_r2_redesign` / `wp_r1_as_is -> <arm> -> {holdout, selection_dev}`)
    t3_suites = [s for s in ("wp_r2_redesign", "wp_r1_as_is") if isinstance(payload.get(s), Mapping) and payload[s]]
    if t3_suites:
        if suite is not None:
            if suite not in payload or not isinstance(payload[suite], Mapping):
                raise ValueError(f"unknown Track 03 suite {suite!r}; available={t3_suites}")
            suite_name = suite
        elif arm is not None:
            matching = [s for s in t3_suites if isinstance(payload[s], Mapping) and arm in payload[s]]
            suite_name = matching[0] if matching else t3_suites[0]
        else:
            suite_name = t3_suites[0]
        suite_dict = payload[suite_name]
        mapping_arms = [k for k in sorted(suite_dict.keys()) if isinstance(suite_dict[k], Mapping)]
        if mapping_arms:
            if arm is not None:
                if arm not in suite_dict or not isinstance(suite_dict[arm], Mapping):
                    raise ValueError(f"unknown Track 03 arm {arm!r} in {suite_name!r}; available={mapping_arms}")
                arm_name = arm
            elif "canary_45_60" in suite_dict and isinstance(suite_dict["canary_45_60"], Mapping):
                arm_name = "canary_45_60"
            else:
                arm_name = mapping_arms[0]
            return suite_dict[arm_name], suite_dict, arm_name

    return payload, None, arm


def _extract_windows_and_symbols(
    payload: Any,
    *,
    arm: str | None = None,
    suite: str | None = None,
    split_role: str | None = None,
    funding_carry_mode: bool = False,
) -> tuple[list[dict[str, Any]], dict[str, float], float | None, float | None]:
    """Normalize generic, v5b, Track 01, and Track 03 inputs into windows, symbol nets, notional, and drawdown."""
    unwrapped, _, _ = unwrap_v5b_suite(payload, suite=suite, arm=arm)
    payload = unwrapped
    windows: list[dict[str, Any]] = []
    symbol_nets: dict[str, float] = defaultdict(float)
    has_symbol_data = False
    explicit_notional: float | None = None
    explicit_max_drawdown: float | None = None

    if isinstance(payload, list):
        for idx, item in enumerate(payload):
            if isinstance(item, (int, float)) and not isinstance(item, bool):
                windows.append({"window_id": f"W{idx + 1:02d}", "net_cash_usd": float(item)})
            elif isinstance(item, Mapping):
                net = extract_funding_aware_net(
                    item,
                    ("net_cash_usd", "portfolio_net_cash_usd", "net_usd", "mtm_net_usd", "net", "pnl_usd", "pnl"),
                    carry_mode=funding_carry_mode,
                )
                if net is None:
                    continue
                win_id = str(item.get("window_id") or item.get("win") or item.get("id") or f"W{idx + 1:02d}")
                ntl = _first_finite(
                    item,
                    ("traded_notional_usd", "portfolio_traded_notional_usd", "gross_turnover", "notional_usd"),
                )
                dd = _first_finite(item, ("max_drawdown_usd", "max_portfolio_drawdown_usd", "max_drawdown"))
                m_util = _first_finite(item, ("peak_margin_utilization", "margin_utilization"))
                windows.append({
                    "window_id": win_id,
                    "net_cash_usd": net,
                    "traded_notional_usd": ntl,
                    "max_drawdown_usd": dd,
                    "peak_margin_utilization": m_util,
                })
        return windows, dict(symbol_nets) if has_symbol_data else {}, explicit_notional, explicit_max_drawdown

    if not isinstance(payload, Mapping):
        raise ValueError("input payload must be a JSON object or list")

    # 1. Track 03 rows format (`rows`: [{win, symbol, arm, mtm_net_usd, ...}])
    if isinstance(payload.get("rows"), list) and payload["rows"] and isinstance(payload["rows"][0], Mapping):
        rows = payload["rows"]
        selected_arm = arm
        if selected_arm is None:
            arm_totals: dict[str, float] = defaultdict(float)
            for row in rows:
                r_arm = row.get("arm")
                r_net = _first_finite(row, ("mtm_net_usd", "net_cash_usd", "net"))
                if r_arm is not None and r_net is not None:
                    arm_totals[str(r_arm)] += r_net
            if arm_totals:
                selected_arm = max(sorted(arm_totals.keys()), key=lambda k: arm_totals[k])

        by_win: dict[str, dict[str, Any]] = {}
        for row in rows:
            if selected_arm is not None and row.get("arm") is not None and str(row.get("arm")) != selected_arm:
                continue
            win_id = str(row.get("win") or row.get("window_id") or row.get("start") or "W01")
            net = _first_finite(row, ("mtm_net_usd", "net_cash_usd", "net_usd", "net"))
            if net is None:
                continue
            ntl = _first_finite(
                row,
                ("target_executed_fill_notional_usd", "traded_notional_usd", "gross_turnover", "ntl"),
                0.0,
            ) or 0.0
            entry = by_win.setdefault(win_id, {"window_id": win_id, "net_cash_usd": 0.0, "traded_notional_usd": 0.0})
            entry["net_cash_usd"] += net
            entry["traded_notional_usd"] += ntl
            sym = row.get("symbol") or row.get("sym")
            if sym:
                symbol_nets[str(sym)] += net
                has_symbol_data = True
        windows = [by_win[k] for k in by_win]

    # 2. Windows list (generic or v5b portfolio suite)
    if not windows and isinstance(payload.get("windows"), list):
        for idx, item in enumerate(payload["windows"]):
            if isinstance(item, (int, float)) and not isinstance(item, bool):
                windows.append({"window_id": f"W{idx + 1:02d}", "net_cash_usd": float(item)})
                continue
            if not isinstance(item, Mapping):
                continue
            net = extract_funding_aware_net(
                item,
                (
                    "net_cash_usd",
                    "portfolio_net_cash_usd",
                    "net_usd",
                    "mtm_net_usd",
                    "net_liquidation_pnl",
                    "net",
                    "pnl_usd",
                    "pnl",
                ),
                carry_mode=funding_carry_mode,
            )
            if net is None:
                continue
            win_id = str(item.get("window_id") or item.get("win") or item.get("id") or f"W{idx + 1:02d}")
            ntl = _first_finite(
                item,
                ("traded_notional_usd", "portfolio_traded_notional_usd", "gross_turnover", "notional_usd"),
            )
            dd = _first_finite(item, ("max_drawdown_usd", "max_portfolio_drawdown_usd", "max_drawdown"))
            m_util = _first_finite(item, ("peak_margin_utilization", "margin_utilization"))
            windows.append({
                "window_id": win_id,
                "net_cash_usd": net,
                "traded_notional_usd": ntl,
                "max_drawdown_usd": dd,
                "peak_margin_utilization": m_util,
            })
            # Extract per-window symbol breakdown if present
            win_syms = item.get("symbols")
            if isinstance(win_syms, Mapping):
                for s_name, s_val in win_syms.items():
                    s_net = _finite_float(s_val) if not isinstance(s_val, Mapping) else extract_funding_aware_net(
                        s_val, ("net_cash_usd", "net_usd", "net"), carry_mode=funding_carry_mode
                    )
                    if s_net is not None:
                        symbol_nets[str(s_name)] += s_net
                        has_symbol_data = True
            elif isinstance(win_syms, list):
                for s_obj in win_syms:
                    if not isinstance(s_obj, Mapping):
                        continue
                    s_name = s_obj.get("symbol")
                    raw_rep = s_obj.get("report")
                    rep = raw_rep if isinstance(raw_rep, Mapping) else s_obj
                    s_net = extract_funding_aware_net(
                        rep, ("net_cash_usd", "net_usd", "mtm_net_usd", "net"), carry_mode=funding_carry_mode
                    )
                    if s_name and s_net is not None:
                        symbol_nets[str(s_name)] += s_net
                        has_symbol_data = True

    # 2b. v5b per-arm `by_window_eq_usd` map (e.g. {"w35": ..., "w36": ...})
    if not windows and isinstance(payload.get("by_window_eq_usd"), Mapping):
        for win_id in sorted(payload["by_window_eq_usd"].keys()):
            net = _finite_float(payload["by_window_eq_usd"][win_id])
            if net is not None:
                windows.append({"window_id": str(win_id), "net_cash_usd": net})

    # 2c. Track 01 `by_window` map + `aggregate`
    if not windows and isinstance(payload.get("by_window"), Mapping):
        for win_id in sorted(payload["by_window"].keys()):
            w_obj = payload["by_window"][win_id]
            if not isinstance(w_obj, Mapping):
                continue
            net = _first_finite(
                w_obj,
                (
                    "mtm_incl_residual_net_0_0_usd",
                    "realized_only_net_0_0_usd",
                    "net_prem_mtm_usd",
                    "net_cash_usd",
                    "net_usd",
                ),
            )
            if net is not None:
                windows.append({"window_id": str(win_id), "net_cash_usd": net})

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

    # 3. Single PortfolioBasisReplayReport / single BasisReplayReport / flat window fallback
    if not windows and "portfolio_net_cash_usd" in payload:
        net = extract_funding_aware_net(
            payload, ("portfolio_net_cash_usd",), carry_mode=funding_carry_mode
        )
        if net is not None:
            windows.append({
                "window_id": str(payload.get("window_id") or "W01"),
                "net_cash_usd": net,
                "traded_notional_usd": _finite_float(payload.get("portfolio_traded_notional_usd")),
                "max_drawdown_usd": _finite_float(payload.get("max_portfolio_drawdown_usd")),
            })
    elif not windows and "net_cash_usd" in payload and isinstance(payload.get("funding_attribution"), Mapping):
        net = extract_funding_aware_net(
            payload, ("net_cash_usd",), carry_mode=funding_carry_mode
        )
        if net is not None:
            windows.append({
                "window_id": str(payload.get("window_id") or "W01"),
                "net_cash_usd": net,
                "traded_notional_usd": _finite_float(payload.get("traded_notional_usd")),
                "max_drawdown_usd": _finite_float(payload.get("max_drawdown_usd")),
            })
    elif not windows and isinstance(payload.get("period_pnl"), list):
        for idx, val in enumerate(payload["period_pnl"]):
            f = _finite_float(val)
            if f is not None:
                windows.append({"window_id": f"W{idx + 1:02d}", "net_cash_usd": f})

    # Top-level symbols override/supplement when window-level symbols were not present
    raw_top_syms = payload.get("symbols") if "symbols" in payload else payload.get("by_symbol")
    if not has_symbol_data and raw_top_syms is not None:
        if isinstance(raw_top_syms, Mapping):
            for s_name, s_val in raw_top_syms.items():
                if isinstance(s_val, Mapping):
                    raw_rep = s_val.get("report")
                    rep = raw_rep if isinstance(raw_rep, Mapping) else s_val
                    s_net = extract_funding_aware_net(
                        rep,
                        ("net_cash_usd", "net_usd", "net_eq_usd", "mtm_net_usd", "net", "pnl_usd"),
                        carry_mode=funding_carry_mode,
                    )
                else:
                    s_net = _finite_float(s_val)
                if s_net is not None:
                    symbol_nets[str(s_name)] += s_net
                    has_symbol_data = True
        elif isinstance(raw_top_syms, list):
            for s_obj in raw_top_syms:
                if not isinstance(s_obj, Mapping):
                    continue
                s_name = s_obj.get("symbol")
                raw_rep = s_obj.get("report")
                rep = raw_rep if isinstance(raw_rep, Mapping) else s_obj
                s_net = extract_funding_aware_net(
                    rep,
                    ("net_cash_usd", "net_usd", "net_eq_usd", "mtm_net_usd", "net", "pnl_usd"),
                    carry_mode=funding_carry_mode,
                )
                if s_name and s_net is not None:
                    symbol_nets[str(s_name)] += s_net
                    has_symbol_data = True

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

    explicit_max_drawdown = _first_finite(
        payload,
        ("max_window_drawdown_usd", "max_portfolio_drawdown_usd", "max_drawdown_usd"),
    )
    if explicit_max_drawdown is None and agg_map is not None:
        explicit_max_drawdown = _first_finite(agg_map, ("max_dd_0_0_usd", "max_drawdown_usd"))
    return windows, (dict(symbol_nets) if has_symbol_data else {}), explicit_notional, explicit_max_drawdown


def attack_loso_concentration(
    symbol_nets: Mapping[str, float],
    thresholds: BreakerThresholds,
) -> dict[str, Any]:
    """Attack 1: Leave-One-Symbol-Out concentration decapitation (`Ex-Top1`, `Ex-Top2`)."""
    if not symbol_nets:
        killed = thresholds.strict
        return {
            "attack": "attack_1_loso",
            "name": "Leave-One-Symbol-Out Concentration Decapitation",
            "status": "BREAKER_KILLED" if killed else "NOT_EVALUATED",
            "passed": False if killed else None,
            "counterexamples": (
                [{"reason": "missing_symbol_breakdown"}] if killed else []
            ),
            "metrics": {"symbol_count": 0},
        }

    cleaned = {str(k): float(v) for k, v in symbol_nets.items()}
    ranked = sorted(cleaned.items(), key=lambda kv: (-kv[1], kv[0]))
    total_net = math.fsum(cleaned.values())
    top1_sym, top1_net = ranked[0]
    ex_top1_net = total_net - top1_net
    top1_share = (top1_net / total_net) if total_net > 0.0 else (1.0 if top1_net > 0.0 else 0.0)

    top2_sym: str | None = None
    top2_net: float | None = None
    ex_top2_net: float | None = None
    if len(ranked) >= 2:
        top2_sym, top2_net = ranked[1]
        ex_top2_net = total_net - top1_net - top2_net

    counterexamples: list[dict[str, Any]] = []
    if total_net <= 0.0:
        counterexamples.append({
            "type": "nonpositive_universe_net",
            "total_net_usd": total_net,
        })
    if len(ranked) == 1:
        if 1.0 > thresholds.max_single_symbol_share:
            counterexamples.append({
                "type": "single_symbol_universe_concentration",
                "symbol": top1_sym,
                "label": f"Ex-{top1_sym}",
                "share": 1.0,
                "limit": thresholds.max_single_symbol_share,
                "remaining_net_usd": 0.0,
            })
    else:
        if top1_share > thresholds.max_single_symbol_share:
            counterexamples.append({
                "type": "single_symbol_concentration",
                "symbol": top1_sym,
                "label": f"Ex-{top1_sym}",
                "symbol_net_usd": top1_net,
                "total_net_usd": total_net,
                "share": top1_share,
                "limit": thresholds.max_single_symbol_share,
                "remaining_net_usd": ex_top1_net,
            })
        if ex_top1_net <= 0.0:
            counterexamples.append({
                "type": "ex_top1_nonpositive",
                "removed": [top1_sym],
                "label": f"Ex-{top1_sym}",
                "remaining_net_usd": ex_top1_net,
            })
        if len(ranked) >= 3 and thresholds.require_ex_top2_positive and ex_top2_net is not None and ex_top2_net <= 0.0:
            counterexamples.append({
                "type": "ex_top2_nonpositive",
                "removed": [top1_sym, top2_sym],
                "label": f"Ex-{top1_sym}+{top2_sym}",
                "remaining_net_usd": ex_top2_net,
            })

    passed = len(counterexamples) == 0
    return {
        "attack": "attack_1_loso",
        "name": "Leave-One-Symbol-Out Concentration Decapitation",
        "status": "SURVIVED" if passed else "BREAKER_KILLED",
        "passed": passed,
        "counterexamples": counterexamples,
        "metrics": {
            "symbol_count": len(ranked),
            "total_net_usd": total_net,
            "top1_symbol": top1_sym,
            "top1_net_usd": top1_net,
            "top1_share": top1_share,
            "ex_top1_label": f"Ex-{top1_sym}",
            "ex_top1_net_usd": ex_top1_net,
            "top2_symbol": top2_sym,
            "top2_net_usd": top2_net,
            "ex_top2_label": f"Ex-{top1_sym}+{top2_sym}" if top2_sym else None,
            "ex_top2_net_usd": ex_top2_net,
            "max_single_symbol_share_limit": thresholds.max_single_symbol_share,
            "by_symbol_net_usd": dict(ranked),
        },
    }


def _neighbor_items(raw_neighbors: Any, *, preserve_invalid: bool = False) -> list[tuple[str, Mapping[str, Any]]]:
    items: list[tuple[str, Mapping[str, Any]]] = []
    if isinstance(raw_neighbors, Mapping):
        if isinstance(raw_neighbors.get("neighbors"), list):
            return _neighbor_items(raw_neighbors["neighbors"], preserve_invalid=preserve_invalid)
        for k, v in raw_neighbors.items():
            if isinstance(v, Mapping):
                items.append((str(k), v))
            else:
                f = _finite_float(v)
                if f is not None:
                    items.append((str(k), {"net_cash_usd": f}))
                elif preserve_invalid:
                    items.append((str(k), {}))
    elif isinstance(raw_neighbors, list):
        for idx, v in enumerate(raw_neighbors):
            if isinstance(v, Mapping):
                label = str(v.get("label") or v.get("param") or v.get("name") or f"neighbor_{idx + 1}")
                items.append((label, v))
            elif preserve_invalid:
                items.append((f"neighbor_{idx + 1}", {}))
    return items


def _normalize_neighbors(
    raw_neighbors: Any, *, require_funding: bool = False, carry_mode: bool = False, strict_window_scores: bool = False
) -> tuple[list[dict[str, Any]], float | None]:
    entries: list[dict[str, Any]] = []
    baseline_net: float | None = None
    for label, obj in _neighbor_items(raw_neighbors):
        net_keys = ("net_cash_usd", "portfolio_net_cash_usd", "net_usd", "mtm_net_usd", "net")
        if strict_window_scores:
            net = _cohort_net_usd(obj, carry_mode=carry_mode, strict_window_scores=True)
        else:
            net = (extract_funding_aware_net(obj, net_keys, carry_mode=carry_mode)
                   if require_funding else _first_finite(obj, net_keys))
        if require_funding and net is None and isinstance(obj.get("windows"), list):
            net = _cohort_net_usd(obj, carry_mode=carry_mode)
        if net is None and isinstance(obj.get("windows"), list):
            w_vals = [_finite_float(w) for w in obj["windows"]]
            if w_vals and all(x is not None for x in w_vals):
                net = math.fsum(x for x in w_vals if x is not None)
        if net is None:
            continue
        pct = _first_finite(obj, ("perturbation_pct", "delta_pct", "pct"))
        funded = (_inspect_funding_evidence(obj, required=True)["funding_evidence_complete"]
                  if require_funding else None)
        if pct is not None and abs(pct) == 0.0:
            baseline_net = net if not require_funding or funded else None
            continue
        entries.append({
            "label": label,
            "param": str(obj.get("param") or label),
            "perturbation_pct": pct,
            "net_usd": net,
            **({"funding_evidence_complete": funded} if require_funding else {}),
        })
    return entries, baseline_net


def attack_param_neighborhood(
    raw_neighbors: Any,
    baseline_net_usd: float | None,
    thresholds: BreakerThresholds,
    *,
    require_funding: bool = False,
    strict_window_scores: bool = False,
) -> dict[str, Any]:
    """Attack 2: Parameter neighborhood perturbation cliff (`+/-10%`, `+/-20%`)."""
    neighbors, embedded_baseline = _normalize_neighbors(
        raw_neighbors, require_funding=require_funding, carry_mode=thresholds.funding_carry_mode,
        strict_window_scores=strict_window_scores,
    )
    eff_baseline = baseline_net_usd if baseline_net_usd is not None else embedded_baseline

    if not neighbors:
        killed = thresholds.strict
        return {
            "attack": "attack_2_param_neighborhood",
            "name": "Parameter Neighborhood Perturbation Cliff",
            "status": "BREAKER_KILLED" if killed else "NOT_EVALUATED",
            "passed": False if killed else None,
            "counterexamples": (
                [{"reason": "missing_param_neighborhood"}] if killed else []
            ),
            "metrics": {"neighbor_count": 0},
        }

    nets = [n["net_usd"] for n in neighbors]
    n_count = len(nets)
    survived = [n for n in neighbors if n["net_usd"] > 0.0]
    survival_fraction = len(survived) / n_count
    mean_net = math.fsum(nets) / n_count
    variance = math.fsum((x - mean_net) ** 2 for x in nets) / max(n_count - 1, 1) if n_count >= 2 else 0.0
    std_net = math.sqrt(max(0.0, variance))
    cv = (std_net / abs(mean_net)) if abs(mean_net) > 1e-12 else None

    counterexamples: list[dict[str, Any]] = []
    unaudited = {n["label"] for n in neighbors if require_funding and n.get("funding_evidence_complete") is not True}
    max_drop_pct: float | None = None
    for n in neighbors:
        if n["label"] in unaudited:
            continue
        drop_pct = None
        if eff_baseline is not None and eff_baseline > 0.0:
            drop_pct = ((eff_baseline - n["net_usd"]) / eff_baseline) * 100.0
            if max_drop_pct is None or drop_pct > max_drop_pct:
                max_drop_pct = drop_pct
        if n["net_usd"] <= 0.0 or (drop_pct is not None and drop_pct > thresholds.max_cliff_drop_pct):
            counterexamples.append({
                "type": "neighbor_failure" if n["net_usd"] <= 0.0 else "parameter_cliff",
                "param": n["param"],
                "label": n["label"],
                "perturbation_pct": n["perturbation_pct"],
                "net_usd": n["net_usd"],
                "baseline_net_usd": eff_baseline,
                "drop_vs_baseline_pct": drop_pct,
            })

    failed_reasons: list[str] = []
    if unaudited:
        failed_reasons.append("incomplete_neighbor_funding")
        counterexamples.append({"type": "incomplete_neighbor_funding", "neighbors": sorted(unaudited)})
    if not unaudited and survival_fraction < thresholds.min_neighbor_survival_fraction:
        failed_reasons.append("survival_fraction_below_threshold")
    if max_drop_pct is not None and max_drop_pct > thresholds.max_cliff_drop_pct:
        failed_reasons.append("parameter_cliff_drop_exceeded")
    if not unaudited and thresholds.max_neighbor_cv is not None and (cv is None or cv > thresholds.max_neighbor_cv):
        failed_reasons.append("neighbor_variance_cv_exceeded")
        counterexamples.append({
            "type": "neighbor_cv_exceeded",
            "cv": cv,
            "limit": thresholds.max_neighbor_cv,
            "variance": variance,
        })

    passed = len(failed_reasons) == 0
    return {
        "attack": "attack_2_param_neighborhood",
        "name": "Parameter Neighborhood Perturbation Cliff",
        "status": "SURVIVED" if passed else "BREAKER_KILLED",
        "passed": passed,
        "counterexamples": [] if passed else counterexamples,
        "metrics": {
            "neighbor_count": n_count,
            "survived_count": len(survived),
            "survival_fraction": survival_fraction,
            "min_survival_fraction_limit": thresholds.min_neighbor_survival_fraction,
            "baseline_net_usd": eff_baseline,
            "neighbor_mean_net_usd": mean_net,
            "neighbor_variance": variance,
            "neighbor_std": std_net,
            "neighbor_cv": cv,
            "min_neighbor_net_usd": min(nets),
            "max_neighbor_net_usd": max(nets),
            "max_drop_vs_baseline_pct": max_drop_pct,
        },
    }


def attack_worst_window(
    windows: Sequence[Mapping[str, Any]],
    thresholds: BreakerThresholds,
    *,
    explicit_max_drawdown_usd: float | None = None,
    coverage: Mapping[str, Any] | None = None,
    funding_evidence: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Attack 3: Worst single 10h window survival & drawdown check."""
    if not windows:
        killed = thresholds.strict
        return {
            "attack": "attack_3_worst_window",
            "name": "Worst Single 10h Window Survival & Drawdown",
            "status": "BREAKER_KILLED" if killed else "NOT_EVALUATED",
            "passed": False if killed else None,
            "counterexamples": [{"reason": "missing_window_series"}] if killed else [],
            "metrics": {"windows": 0},
        }

    nets = [float(w["net_cash_usd"]) for w in windows]
    total_net = math.fsum(nets)
    risk = risk_adjusted_metrics(nets, initial_capital=thresholds.initial_capital_usd)
    worst_win = min(windows, key=lambda w: float(w["net_cash_usd"]))
    worst_net = float(worst_win["net_cash_usd"])
    reported_dds = [
        (str(w["window_id"]), float(w["max_drawdown_usd"]))
        for w in windows
        if w.get("max_drawdown_usd") is not None
    ]
    max_intrawin_dd = max((dd for _, dd in reported_dds), default=0.0)
    eff_max_dd = max(float(risk["max_drawdown_usd"]), max_intrawin_dd, explicit_max_drawdown_usd or 0.0)

    max_loss_limit = thresholds.resolved_max_window_loss()
    max_dd_limit = thresholds.resolved_max_drawdown()

    counterexamples: list[dict[str, Any]] = []
    if coverage and coverage.get("evidence_present") and coverage.get("coverage_sufficient_10h") is False:
        counterexamples.append({
            "type": "incomplete_10h_coverage",
            "full_10h_symbol_count": coverage.get("full_10h_symbol_count"),
            "symbol_count": coverage.get("symbol_count"),
            "observed_max_duration_ms": coverage.get("observed_max_duration_ms"),
            "reasons": coverage.get("incomplete_reasons", []),
        })
    unverified_slots = int(funding_evidence.get("unverified_settlement_slots") or 0) if funding_evidence else 0
    funding_complete = funding_evidence.get("funding_evidence_complete") if funding_evidence else None
    if thresholds.strict and unverified_slots > 0:
        counterexamples.append({
            "type": "unverified_funding_settlement_slots",
            "unverified_settlement_slots": unverified_slots,
            "reasons": funding_evidence.get("reasons", []) if funding_evidence else [],
        })
    if thresholds.strict and not unverified_slots and funding_complete is False:
        counterexamples.append({"reason": "missing_funding_slot_audit"})
    if total_net <= 0.0:
        counterexamples.append({
            "type": "nonpositive_total_net",
            "total_net_usd": total_net,
        })
    for w in windows:
        w_net = float(w["net_cash_usd"])
        if w_net < -max_loss_limit:
            counterexamples.append({
                "type": "worst_window_loss_breach",
                "window_id": w["window_id"],
                "net_cash_usd": w_net,
                "limit_min_net_usd": -max_loss_limit,
            })
        w_dd = _finite_float(w.get("max_drawdown_usd"))
        if w_dd is not None and w_dd > max_dd_limit:
            counterexamples.append({
                "type": "intrawindow_drawdown_breach",
                "window_id": w["window_id"],
                "intrawindow_drawdown_usd": w_dd,
                "limit_usd": max_dd_limit,
            })
        w_margin = _finite_float(w.get("peak_margin_utilization"))
        if w_margin is not None and w_margin > thresholds.max_margin_utilization:
            counterexamples.append({
                "type": "margin_utilization_breach",
                "window_id": w["window_id"],
                "peak_margin_utilization": w_margin,
                "limit": thresholds.max_margin_utilization,
            })

    if float(risk["max_drawdown_usd"]) > max_dd_limit or (
        explicit_max_drawdown_usd is not None and explicit_max_drawdown_usd > max_dd_limit
    ):
        counterexamples.append({
            "type": "curve_drawdown_breach",
            "curve_max_drawdown_usd": risk["max_drawdown_usd"],
            "curve_max_drawdown_pct": risk["max_drawdown_pct"],
            "reported_max_window_drawdown_usd": explicit_max_drawdown_usd,
            "limit_usd": max_dd_limit,
        })

    passed = len(counterexamples) == 0
    return {
        "attack": "attack_3_worst_window",
        "name": "Worst Single 10h Window Survival & Drawdown",
        "status": "SURVIVED" if passed else "BREAKER_KILLED",
        "passed": passed,
        "counterexamples": counterexamples,
        "metrics": {
            "windows": len(windows),
            "total_net_usd": total_net,
            "worst_window_id": worst_win["window_id"],
            "worst_window_net_usd": worst_net,
            "curve_max_drawdown_usd": risk["max_drawdown_usd"],
            "curve_max_drawdown_pct": risk["max_drawdown_pct"],
            "max_intrawindow_drawdown_usd": (
                max_intrawin_dd if reported_dds else explicit_max_drawdown_usd
            ),
            "effective_max_drawdown_usd": eff_max_dd,
            "longest_underwater_windows": risk["longest_underwater_windows"],
            "max_single_window_loss_limit_usd": max_loss_limit,
            "max_drawdown_limit_usd": max_dd_limit,
            "coverage_sufficient_10h": (
                coverage.get("coverage_sufficient_10h") if coverage else None
            ),
            "observed_max_duration_ms": (
                coverage.get("observed_max_duration_ms") if coverage else None
            ),
            "full_10h_symbol_count": (
                coverage.get("full_10h_symbol_count") if coverage else None
            ),
            "symbol_count": coverage.get("symbol_count") if coverage else None,
            "unverified_settlement_slots": unverified_slots,
            "funding_evidence_complete": funding_complete,
        },
    }


def attack_cost_breakeven_sweep(
    total_net_usd: float | None,
    total_traded_notional_usd: float | None,
    thresholds: BreakerThresholds,
) -> dict[str, Any]:
    """Attack 4: Extra-bps cost breakeven sweep (`0 / 0.25 / 0.50 / 1.00 bp`)."""
    if total_net_usd is None or total_traded_notional_usd is None or total_traded_notional_usd <= 0.0:
        killed = thresholds.strict
        return {
            "attack": "attack_4_cost_sweep",
            "name": "Extra-bps Cost Breakeven Sweep",
            "status": "BREAKER_KILLED" if killed else "NOT_EVALUATED",
            "passed": False if killed else None,
            "counterexamples": [{"reason": "missing_or_zero_traded_notional"}] if killed else [],
            "metrics": {
                "total_net_usd": total_net_usd,
                "total_traded_notional_usd": total_traded_notional_usd,
            },
        }

    breakeven_extra_bps = (total_net_usd / total_traded_notional_usd) * 10_000.0
    sweep: list[dict[str, Any]] = []
    for bps in thresholds.cost_sweep_bps:
        extra_cost = total_traded_notional_usd * (bps / 10_000.0)
        net_after = total_net_usd - extra_cost
        cost_per_m = (-net_after / total_traded_notional_usd) * 1_000_000.0
        sweep.append({
            "extra_bps": bps,
            "extra_cost_usd": extra_cost,
            "net_cash_usd": net_after,
            "cost_per_million_usd": cost_per_m,
            "positive": net_after > 0.0,
        })

    counterexamples: list[dict[str, Any]] = []
    if breakeven_extra_bps < thresholds.min_breakeven_extra_bps:
        net_at_req = total_net_usd - total_traded_notional_usd * (thresholds.min_breakeven_extra_bps / 10_000.0)
        counterexamples.append({
            "type": "breakeven_bps_below_floor",
            "breakeven_extra_bps": breakeven_extra_bps,
            "required_min_extra_bps": thresholds.min_breakeven_extra_bps,
            "net_at_required_bps_usd": net_at_req,
        })

    passed = len(counterexamples) == 0
    return {
        "attack": "attack_4_cost_sweep",
        "name": "Extra-bps Cost Breakeven Sweep",
        "status": "SURVIVED" if passed else "BREAKER_KILLED",
        "passed": passed,
        "counterexamples": counterexamples,
        "metrics": {
            "total_net_usd": total_net_usd,
            "total_traded_notional_usd": total_traded_notional_usd,
            "breakeven_extra_bps": breakeven_extra_bps,
            "required_min_extra_bps": thresholds.min_breakeven_extra_bps,
            "sweep": sweep,
        },
    }


def _cohort_net_usd(
    cohort: Mapping[str, Any], *, carry_mode: bool = False, strict_window_scores: bool = False
) -> float | None:
    if strict_window_scores:
        rows, _ = _window_tape_binding(cohort, carry_mode=carry_mode)
        return math.fsum(net for _, net in rows.values()) if rows else None
    net = extract_funding_aware_net(
        cohort,
        ("net_cash_usd", "portfolio_net_cash_usd", "terminal_net_equity_delta_usd", "net_eq_usd", "net_usd", "net"),
        carry_mode=carry_mode,
    )
    if net is None and (isinstance(cohort.get("windows"), list) or isinstance(cohort.get("by_window_eq_usd"), Mapping)):
        w, _, _, _ = _extract_windows_and_symbols(cohort, funding_carry_mode=carry_mode)
        net = math.fsum(x["net_cash_usd"] for x in w) if w else None
    return net


LATENCY_REPORT_FIELDS = frozenset({"net_cash_usd", "portfolio_net_cash_usd", "windows", "by_window_eq_usd",
                                   "net_usd", "terminal_net_equity_delta_usd", "net_eq_usd"})


def _window_tape_binding(payload: Any, *, carry_mode: bool) -> tuple[dict[str, tuple[Any, float]], dict[str, Any]]:
    """Read strict evidence from scored rows without accepting synthetic or inferred window IDs."""
    rows = payload.get("windows") if isinstance(payload, Mapping) else payload
    if not isinstance(rows, list) or not rows:
        return {}, {"issue": "missing_windows"}
    result = {}
    for index, row in enumerate(rows):
        label = row.get("window_id") if isinstance(row, Mapping) else None
        if not isinstance(label, str) or not label or label.strip() != label:
            return {}, {"issue": "missing_or_invalid_window_id", "row": index}
        if label in result:
            return {}, {"issue": "duplicate_window_id", "window_id": label}
        hashes = row.get("tape_sha256")
        if isinstance(hashes, str) and SHA256_RE.fullmatch(hashes):
            canonical = hashes
        elif isinstance(hashes, Mapping) and hashes and all(
            isinstance(pair, str) and bool(pair) and pair.strip() == pair
            and isinstance(digest, str) and SHA256_RE.fullmatch(digest) for pair, digest in hashes.items()
        ):
            canonical = tuple(sorted(hashes.items()))
        else:
            return {}, {"issue": "missing_or_invalid_tape_sha256", "window_id": label}
        net = extract_funding_aware_net(row, WINDOW_NET_KEYS, carry_mode=carry_mode)
        if net is None or not math.isfinite(net):
            return {}, {"issue": "missing_or_invalid_window_net", "window_id": label}
        result[label] = canonical, net
    return result, {}


def _strict_latency_items(raw: Any) -> list[tuple[str, Any]]:
    if isinstance(raw, Mapping):
        explicit_pair = "baseline" in raw and ("degraded" in raw or "stressed" in raw)
        if not explicit_pair and LATENCY_REPORT_FIELDS.intersection(raw):
            return [(str(raw.get("label") or "degraded"), raw)]
        return [(str(key), report) for key, report in raw.items()]
    if isinstance(raw, list):
        return [(str(report.get("label") or index) if isinstance(report, Mapping) else str(index), report)
                for index, report in enumerate(raw)]
    return []


def _apply_strict_window_binding(
    attack: dict[str, Any], center: Any, center_windows: Sequence[Mapping[str, Any]],
    variants: list[tuple[str, Any]], *, carry_mode: bool, require_center_scores: Sequence[Any] = (),
) -> None:
    """Bind scored reports before their metrics can decide a strict verdict."""
    expected, error = _window_tape_binding(center, carry_mode=carry_mode)
    scored = [(row["window_id"], row["net_cash_usd"]) for row in center_windows]
    if not error and (len(scored) != len(expected) or dict(scored) != {k: net for k, (_, net) in expected.items()}):
        error = {"issue": "center_scoring_rows_do_not_match_binding"}
    errors = [{"cohort": "center", **error}] if error else []
    for label, report in variants:
        found, error = _window_tape_binding(report, carry_mode=carry_mode)
        if not error and expected:
            if found.keys() != expected.keys():
                error = {"issue": "window_id_set_mismatch", "missing_windows": sorted(expected.keys() - found.keys()),
                         "extra_windows": sorted(found.keys() - expected.keys())}
            else:
                changed = sorted(wid for wid in expected if found[wid][0] != expected[wid][0])
                if changed:
                    error = {"issue": "tape_sha256_mismatch", "windows": changed}
                elif any(report is baseline for baseline in require_center_scores):
                    changed = sorted(wid for wid in expected if not math.isclose(
                        found[wid][1], expected[wid][1], rel_tol=1e-9, abs_tol=1e-9
                    ))
                    if changed:
                        error = {"issue": "center_window_net_mismatch", "windows": changed}
        if error:
            errors.append({"cohort": label, **error})
    if errors:
        attack.update(status="BREAKER_KILLED", passed=False, metrics={}, counterexamples=[
            {"reason": "missing_matching_window_tape_evidence", **error} for error in errors
        ])
    else:
        attack["metrics"]["window_tape_binding_window_count"] = len(expected)


def _extract_latency_cohorts(
    raw_cohorts: Any,
    fallback_baseline_net: float | None,
    *,
    carry_mode: bool = False,
    fallback_funding_complete: bool | None = None,
    strict_window_scores: bool = False,
) -> tuple[dict[str, Any] | None, list[dict[str, Any]]]:
    if raw_cohorts is None:
        return None, []

    def cohort_net(cohort: Mapping[str, Any]) -> float | None:
        return _cohort_net_usd(cohort, carry_mode=carry_mode, strict_window_scores=strict_window_scores)

    entries: list[dict[str, Any]] = []
    if isinstance(raw_cohorts, Mapping):
        if "baseline" in raw_cohorts and ("degraded" in raw_cohorts or "stressed" in raw_cohorts):
            b = raw_cohorts["baseline"]
            deg_key = "degraded" if "degraded" in raw_cohorts else "stressed"
            d = raw_cohorts.get(deg_key)
            if isinstance(b, Mapping) and isinstance(d, Mapping):
                b_net = cohort_net(b)
                d_net = cohort_net(d)
                if b_net is None or d_net is None:
                    return None, []
                b_norm = dict(b)
                b_norm["label"] = str(b.get("label") or "10/310")
                b_norm["net_cash_usd"] = b_net
                d_norm = dict(d)
                d_norm["label"] = str(d.get("label") or "310/310_feed250")
                d_norm["net_cash_usd"] = d_net
                degraded_list = [d_norm]
                for k, v in raw_cohorts.items():
                    if k in ("baseline", deg_key) or not isinstance(v, Mapping):
                        continue
                    net = cohort_net(v)
                    if net is not None:
                        extra = dict(v)
                        extra["label"] = str(v.get("label") or k)
                        extra["net_cash_usd"] = net
                        degraded_list.append(extra)
                return b_norm, degraded_list
            return None, []
        # Could be single degraded cohort passed via --degraded
        if LATENCY_REPORT_FIELDS.intersection(raw_cohorts):
            deg_net = cohort_net(raw_cohorts)
            if deg_net is not None and fallback_baseline_net is not None:
                base = {"label": "10/310", "net_cash_usd": fallback_baseline_net}
                if fallback_funding_complete is not None:
                    base["funding_evidence_complete"] = fallback_funding_complete
                deg = dict(raw_cohorts)
                deg.setdefault("label", "310/310_feed250")
                deg["net_cash_usd"] = deg_net
                return base, [deg]
        for k, v in raw_cohorts.items():
            if isinstance(v, Mapping):
                net = cohort_net(v)
                if net is not None:
                    item = dict(v)
                    item["label"] = str(v.get("label") or k)
                    item["net_cash_usd"] = net
                    entries.append(item)
    elif isinstance(raw_cohorts, list):
        for idx, v in enumerate(raw_cohorts):
            if not isinstance(v, Mapping):
                continue
            net = cohort_net(v)
            if net is not None:
                item = dict(v)
                item["label"] = str(v.get("label") or f"cohort_{idx + 1}")
                item["net_cash_usd"] = net
                entries.append(item)

    if len(entries) < 2:
        return None, []

    by_label = {e["label"].lower(): e for e in entries}
    base = (
        by_label.get("10/310")
        or by_label.get("sequential_10_310")
        or by_label.get("baseline")
        or entries[0]
    )
    deg = (
        by_label.get("310/310_feed250")
        or by_label.get("sequential_310_310_feed250")
        or by_label.get("degraded")
        or by_label.get("stressed")
        or entries[-1]
    )
    if base is deg:
        alt = next((e for e in entries if e is not base), None)
        if alt is None:
            return None, []
        deg = alt
    degraded_list = [deg, *(e for e in entries if e is not base and e is not deg)]
    return base, degraded_list


def _extract_latency_pair(
    raw_cohorts: Any,
    fallback_baseline_net: float | None,
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    base, degraded_list = _extract_latency_cohorts(raw_cohorts, fallback_baseline_net)
    if base is None or not degraded_list:
        return None, None
    return base, degraded_list[0]


def _orphan_rate(cohort: Mapping[str, Any]) -> float | None:
    rate = _finite_float(cohort.get("orphan_rate"))
    if rate is not None:
        return rate
    orphans = _first_finite(cohort, ("single_leg_orphans", "total_single_leg_orphans", "orphans"))
    fills = _first_finite(cohort, ("entries_filled", "total_entries_filled", "fills", "trades"))
    if orphans is not None and fills is not None and fills > 0.0:
        return orphans / fills
    return None


def attack_latency_degradation(
    raw_cohorts: Any,
    fallback_baseline_net: float | None,
    thresholds: BreakerThresholds,
    *,
    require_funding: bool = False,
    fallback_funding_complete: bool | None = None,
    strict_window_scores: bool = False,
) -> dict[str, Any]:
    """Attack 5: Latency / 429 degradation slope check across all non-baseline cohorts."""
    base, degs = _extract_latency_cohorts(
        raw_cohorts, fallback_baseline_net, carry_mode=thresholds.funding_carry_mode,
        fallback_funding_complete=fallback_funding_complete, strict_window_scores=strict_window_scores,
    )
    if base is None or not degs:
        killed = thresholds.strict
        return {
            "attack": "attack_5_latency_degradation",
            "name": "Latency / 429 Degradation Slope",
            "status": "BREAKER_KILLED" if killed else "NOT_EVALUATED",
            "passed": False if killed else None,
            "counterexamples": [{"reason": "missing_latency_or_degraded_cohort"}] if killed else [],
            "metrics": {},
        }

    base_net = float(base["net_cash_usd"])
    base_lat = _finite_float(base.get("latency_ms"))
    base_orphan_rate = _orphan_rate(base)

    counterexamples: list[dict[str, Any]] = []
    evaluated: list[dict[str, Any]] = []
    unaudited = set()
    if require_funding:
        for cohort in [base, *degs]:
            audit = _inspect_funding_evidence(cohort, required=True)
            if audit["funding_evidence_complete"] is not True:
                unaudited.add(cohort["label"])
                counterexamples.append(
                    {"type": "incomplete_latency_cohort_funding", "cohort": cohort["label"], **audit}
                )
    for deg in degs:
        deg_net = float(deg["net_cash_usd"])
        net_drop_pct = ((base_net - deg_net) / abs(base_net)) * 100.0 if abs(base_net) > 1e-12 else 0.0
        retention = (deg_net / base_net) if base_net > 0.0 else None
        deg_lat = _finite_float(deg.get("latency_ms"))
        slope_per_100ms = None
        if base_lat is not None and deg_lat is not None and deg_lat > base_lat:
            slope_per_100ms = (deg_net - base_net) / ((deg_lat - base_lat) / 100.0)
        deg_orphan_rate = _orphan_rate(deg)
        orphan_rate_jump = (
            (deg_orphan_rate - base_orphan_rate)
            if (base_orphan_rate is not None and deg_orphan_rate is not None)
            else None
        )
        evaluated.append({
            "cohort": deg,
            "net_cash_usd": deg_net,
            "net_drop_pct": net_drop_pct,
            "retention": retention,
            "slope_per_100ms": slope_per_100ms,
            "orphan_rate": deg_orphan_rate,
            "orphan_rate_jump": orphan_rate_jump,
        })
        if deg["label"] not in unaudited and thresholds.require_degraded_positive and deg_net <= 0.0:
            counterexamples.append({
                "type": "degraded_cohort_nonpositive",
                "cohort_label": deg["label"],
                "baseline_label": base["label"],
                "degraded_label": deg["label"],
                "baseline_net_usd": base_net,
                "degraded_net_usd": deg_net,
                "net_drop_pct": net_drop_pct,
            })
        if (
            base["label"] not in unaudited
            and deg["label"] not in unaudited
            and net_drop_pct > thresholds.max_latency_drop_pct
        ):
            counterexamples.append({
                "type": "latency_degradation_cliff",
                "cohort_label": deg["label"],
                "baseline_label": base["label"],
                "degraded_label": deg["label"],
                "baseline_net_usd": base_net,
                "degraded_net_usd": deg_net,
                "net_drop_pct": net_drop_pct,
                "limit_drop_pct": thresholds.max_latency_drop_pct,
            })
        if orphan_rate_jump is not None and orphan_rate_jump > thresholds.max_orphan_rate_jump:
            counterexamples.append({
                "type": "orphan_rate_jump_breach",
                "cohort_label": deg["label"],
                "degraded_label": deg["label"],
                "baseline_orphan_rate": base_orphan_rate,
                "degraded_orphan_rate": deg_orphan_rate,
                "orphan_rate_jump": orphan_rate_jump,
                "limit": thresholds.max_orphan_rate_jump,
            })

    primary = evaluated[0]
    worst = max(evaluated, key=lambda item: (item["net_drop_pct"], -item["net_cash_usd"]))
    passed = len(counterexamples) == 0
    return {
        "attack": "attack_5_latency_degradation",
        "name": "Latency / 429 Degradation Slope",
        "status": "SURVIVED" if passed else "BREAKER_KILLED",
        "passed": passed,
        "counterexamples": counterexamples,
        "metrics": {
            "baseline_label": base["label"],
            "degraded_label": primary["cohort"]["label"],
            "baseline_net_usd": base_net,
            "degraded_net_usd": primary["net_cash_usd"],
            "net_retention_ratio": primary["retention"],
            "net_drop_pct": primary["net_drop_pct"],
            "worst_cohort_label": worst["cohort"]["label"],
            "worst_net_usd": worst["net_cash_usd"],
            "worst_net_drop_pct": worst["net_drop_pct"],
            "evaluated_cohorts": [item["cohort"]["label"] for item in evaluated],
            "max_latency_drop_pct_limit": thresholds.max_latency_drop_pct,
            "slope_usd_per_100ms": primary["slope_per_100ms"],
            "baseline_orphan_rate": base_orphan_rate,
            "degraded_orphan_rate": primary["orphan_rate"],
            "orphan_rate_jump": primary["orphan_rate_jump"],
            "max_orphan_rate_jump_limit": thresholds.max_orphan_rate_jump,
            "rate_limit_blocked_entries": _first_finite(
                primary["cohort"], ("rate_limit_blocked_entries", "total_rate_limit_blocked_entries")
            ),
        },
    }


def run_breaker_suite(
    payload: Any,
    *,
    param_neighborhood: Any = None,
    latency_cohorts: Any = None,
    arm: str | None = None,
    suite: str | None = None,
    split_role: str | None = None,
    thresholds: BreakerThresholds | None = None,
    track: str | None = None,
) -> dict[str, Any]:
    """Run all 5 adversarial Breaker attacks deterministically and return full verdict JSON."""
    cfg = thresholds or BreakerThresholds()
    binding = {}
    pair_basis = isinstance(payload, Mapping) and "pair_basis_policy" in payload
    if pair_basis:
        from lakehouse_grid import assert_no_sealed_reference
        assert_no_sealed_reference([payload, param_neighborhood, latency_cohorts])
        if not cfg.strict or split_role == "sealed_holdout":
            raise ValueError("Pair Basis requires strict development evidence")
    unwrapped, suite_siblings, _ = unwrap_v5b_suite(payload, suite=suite, arm=arm)
    windows, symbol_nets, explicit_notional, explicit_max_drawdown = _extract_windows_and_symbols(
        payload,
        arm=arm,
        suite=suite,
        split_role=split_role,
        funding_carry_mode=cfg.funding_carry_mode,
    )
    coverage = assess_ten_hour_coverage(
        payload, unwrapped, unwrapped.get("windows") if isinstance(unwrapped, Mapping) else None,
        split_role=split_role,
    )
    declared_track = str(track or (payload.get("track") if isinstance(payload, Mapping) else "") or "").lower()
    if pair_basis and declared_track not in ("2", "02", "track02", "02_hedge_arbitrage"):
        raise ValueError("Pair Basis requires Track 02 funding evidence")
    funding_ev = _inspect_funding_evidence(
        unwrapped, split_role=split_role,
        required=declared_track in ("2", "02", "track02", "02_hedge_arbitrage") if declared_track else None,
    )
    funding_required = funding_ev["funding_audit_required"]

    total_net_usd = math.fsum(w["net_cash_usd"] for w in windows) if windows else (
        math.fsum(symbol_nets.values()) if symbol_nets else None
    )
    win_notionals = [float(w["traded_notional_usd"]) for w in windows if w.get("traded_notional_usd") is not None]
    total_notional = math.fsum(win_notionals) if win_notionals else explicit_notional

    raw_neighbors = param_neighborhood
    raw_latency = latency_cohorts
    if isinstance(unwrapped, Mapping):
        if raw_neighbors is None:
            raw_neighbors = unwrapped.get("param_neighborhood") or unwrapped.get("neighbors")
        if raw_latency is None:
            raw_latency = unwrapped.get("latency_cohorts") or unwrapped.get("degraded_cohort")
    if raw_latency is None and suite_siblings is not None:
        mapping_siblings = {k: v for k, v in suite_siblings.items() if isinstance(v, Mapping)}
        if len(mapping_siblings) >= 2:
            # Auto-detect latency cohorts only when keys resemble latency/degradation arms (v5b or 10/310)
            has_latency_arms = any(
                tok in k.lower()
                for k in mapping_siblings
                for tok in ("10_310", "310_310", "10/310", "310/310", "feed250", "baseline", "degraded")
            )
            if has_latency_arms:
                raw_latency = mapping_siblings

    a1 = attack_loso_concentration(symbol_nets, cfg)
    a2 = attack_param_neighborhood(raw_neighbors, total_net_usd, cfg, require_funding=funding_required and cfg.strict,
                                    strict_window_scores=cfg.strict)
    a3 = attack_worst_window(
        windows,
        cfg,
        explicit_max_drawdown_usd=explicit_max_drawdown,
        coverage=coverage,
        funding_evidence=funding_ev,
    )
    a4 = attack_cost_breakeven_sweep(total_net_usd, total_notional, cfg)
    a5 = attack_latency_degradation(
        raw_latency, total_net_usd, cfg,
        require_funding=funding_required and cfg.strict,
        fallback_funding_complete=funding_ev["funding_evidence_complete"] if funding_required else None,
        strict_window_scores=cfg.strict,
    )
    if cfg.strict:
        _, selected_split = select_track03_split_block(unwrapped, split_role) if isinstance(unwrapped, Mapping) else (
            None, None
        )
        center = selected_split if selected_split is not None else unwrapped
        neighbors = _neighbor_items(raw_neighbors, preserve_invalid=True)
        if neighbors:
            _apply_strict_window_binding(
                a2, center, windows, neighbors, carry_mode=cfg.funding_carry_mode,
                require_center_scores=[neighbor for _, neighbor in neighbors if
                                       _first_finite(neighbor, ("perturbation_pct", "delta_pct", "pct")) == 0.0],
            )
        latency_variants = _strict_latency_items(raw_latency)
        if pair_basis:
            from pair_basis_breaker import bind_breaker
            binding = bind_breaker(payload["pair_basis_policy"], center, [*neighbors, *latency_variants])
        if latency_variants:
            baseline, _ = _extract_latency_cohorts(
                raw_latency, total_net_usd, carry_mode=cfg.funding_carry_mode, strict_window_scores=True,
            )
            baseline_rows = baseline.get("windows") if baseline is not None else None
            _apply_strict_window_binding(
                a5, center, windows, latency_variants, carry_mode=cfg.funding_carry_mode,
                require_center_scores=[report for _, report in latency_variants
                                       if isinstance(report, Mapping) and baseline_rows is not None
                                       and report.get("windows") is baseline_rows],
            )

    capacity = None
    if isinstance(unwrapped, dict):
        _, selected_split = select_track03_split_block(unwrapped, split_role)
        capacity_source = dict(selected_split) if selected_split is not None else unwrapped
        if declared_track in ("3", "03", "track03", "03_incentive_turnover") or (
            "capacity" in capacity_source or "capacity_summary" in capacity_source
        ):
            capacity = track03_capacity_evidence(capacity_source)
            if capacity["execution_feasible"] is False:
                a5["status"] = "BREAKER_KILLED"
                a5["passed"] = False
                a5["counterexamples"].append({"type": "infeasible_execution_capacity"})
            elif capacity["execution_feasible"] is None and cfg.strict:
                a5["status"] = "BREAKER_KILLED"
                a5["passed"] = False
                a5["counterexamples"].append({"reason": "missing_execution_capacity"})
            a5["metrics"]["capacity_evidence"] = capacity

    attacks = [a1, a2, a3, a4, a5]
    killed_attacks = [a["attack"] for a in attacks if a["status"] == "BREAKER_KILLED"]
    not_evaluated = [a["attack"] for a in attacks if a["status"] == "NOT_EVALUATED"]
    attacks_passed = sum(1 for a in attacks if a["status"] == "SURVIVED")
    counterexamples = [
        {"attack": a["attack"], **ce}
        for a in attacks
        for ce in a.get("counterexamples", [])
    ]
    if attacks_passed == 0 and not killed_attacks:
        counterexamples.append({"attack": "suite_preflight", "reason": "zero_attacks_evaluated"})

    verdict = "BREAKER_KILLED" if (killed_attacks or attacks_passed == 0) else "SURVIVED"
    return {
        "schema": "alephtx_quant_breaker_report_v1",
        **binding,
        "verdict": verdict,
        "strict": cfg.strict,
        **({"window_tape_binding_required": True} if cfg.strict else {}),
        "capacity_evidence": capacity,
        "split_role": split_role,
        "coverage_sufficient_10h": coverage["coverage_sufficient_10h"],
        "killed_attacks": killed_attacks,
        "not_evaluated_attacks": not_evaluated,
        "counterexamples": counterexamples,
        "summary": {
            "total_net_usd": total_net_usd,
            "total_traded_notional_usd": total_notional,
            "windows": len(windows),
            "symbols": len(symbol_nets),
            "attacks_passed": attacks_passed,
            "attacks_killed": len(killed_attacks),
            "attacks_not_evaluated": len(not_evaluated),
            "coverage_sufficient_10h": coverage["coverage_sufficient_10h"],
            "observed_max_duration_ms": coverage["observed_max_duration_ms"],
            "full_10h_symbol_count": coverage["full_10h_symbol_count"],
            "symbol_count": coverage["symbol_count"],
            "unverified_settlement_slots": funding_ev["unverified_settlement_slots"],
            "funding_evidence_complete": funding_ev["funding_evidence_complete"],
        },
        "attacks": {
            a["attack"]: a for a in attacks
        },
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True, help="Primary strategy JSON report")
    parser.add_argument("--param-grid", type=Path, default=None, help="Optional parameter neighborhood JSON")
    parser.add_argument("--degraded", type=Path, default=None, help="Optional latency / 429 degraded cohort JSON")
    parser.add_argument("--output", type=Path, default=None, help="Output path for breaker_report.json")
    parser.add_argument("--suite", type=str, default=None, help="Optional suite selector for nested v5b JSON")
    parser.add_argument("--arm", type=str, default=None, help="Optional arm selector for multi-arm JSON")
    parser.add_argument(
        "--split-role",
        choices=("selection_dev", "diagnostic", "sealed_holdout"),
        default="selection_dev",
        help="Authorized split selector for Track 03 payloads",
    )
    parser.add_argument("--initial-capital", type=float, default=500.0)
    parser.add_argument("--max-symbol-share", type=float, default=0.50)
    parser.add_argument("--min-neighbor-survival", type=float, default=0.75)
    parser.add_argument("--min-breakeven-bps", type=float, default=0.25)
    parser.add_argument("--max-latency-drop-pct", type=float, default=50.0)
    parser.add_argument("--strict", action="store_true",
                        help="Require all five attacks and matching window IDs and tape SHA-256")
    args = parser.parse_args(argv)

    payload = json.loads(args.input.read_text(encoding="utf-8"))
    param_payload = json.loads(args.param_grid.read_text(encoding="utf-8")) if args.param_grid else None
    degraded_payload = json.loads(args.degraded.read_text(encoding="utf-8")) if args.degraded else None

    thresholds = BreakerThresholds(
        initial_capital_usd=args.initial_capital,
        max_single_symbol_share=args.max_symbol_share,
        min_neighbor_survival_fraction=args.min_neighbor_survival,
        min_breakeven_extra_bps=args.min_breakeven_bps,
        max_latency_drop_pct=args.max_latency_drop_pct,
        strict=args.strict,
    )
    report = run_breaker_suite(
        payload,
        param_neighborhood=param_payload,
        latency_cohorts=degraded_payload,
        arm=args.arm,
        suite=args.suite,
        split_role=args.split_role,
        thresholds=thresholds,
    )
    text = json.dumps(report, indent=2, sort_keys=True, allow_nan=False)
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(text + "\n", encoding="utf-8")
    else:
        print(text)
    return 0 if report["verdict"] == "SURVIVED" else 1


if __name__ == "__main__":
    raise SystemExit(main())
