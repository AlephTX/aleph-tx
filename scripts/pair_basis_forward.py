"""Manual offline review of preregistered whole-portfolio replay evidence.

This sidecar does not fetch windows, synthesize fill paths, change the existing
five-attack verdict, write a registry, or authorize live trading. An operator
must independently verify the frozen manifest, calendar, replay and ledger.
Only the anonymized result goes to stdout.
"""

from __future__ import annotations

import math
import random
from decimal import Decimal, localcontext
from typing import Any

if __package__:
    from .lakehouse_grid import assert_no_sealed_reference, parse_strict_window_id
    from .pair_basis_breaker import tape_digest
    from .pair_basis_comparison import DAY_MS, ROUTES, _calendar, _regime, compare_exit_paths
    from .pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin
    from .quant_research_runner import _evidence_rejection
else:
    from lakehouse_grid import assert_no_sealed_reference, parse_strict_window_id
    from pair_basis_breaker import tape_digest
    from pair_basis_comparison import DAY_MS, ROUTES, _calendar, _regime, compare_exit_paths
    from pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin
    from quant_research_runner import _evidence_rejection

ATTACKS = {
    "attack_1_loso",
    "attack_2_param_neighborhood",
    "attack_3_worst_window",
    "attack_4_cost_sweep",
    "attack_5_latency_degradation",
}
QUEUES = {"zero_ahead", "visible_ahead"}
ZERO = Decimal(0)
BPS = Decimal(10_000)


def _windows(rows: list) -> set[str]:
    require(isinstance(rows, list))
    unique = {parse_strict_window_id(w) for w in rows}
    require(len(unique) == len(rows), "duplicate_window")
    return unique


def validate_registration(m: dict) -> str:
    """Return a digest to freeze externally before the first eligible decision."""
    assert_no_sealed_reference(m)
    require(m["schema"] == "pair_basis_forward_plan_v1" and m["mode"] == "manual_offline")
    require(m["endpoint"] == "portfolio_net_delta_bp" and m["change"] == "disable_rth_passive_equity_arcus_xyz")
    require(m["missing"] == "incomplete_evidence" and m["risk_margin"] == "zero")
    for name in (
        "hypothesis",
        "parent_study",
        "builder",
        "reviewer",
        "family",
        "calendar_version",
        "engine_version",
        "holding_rule",
        "stop_rule",
        "cost_policy",
        "latency_policy",
    ):
        label(m[name])
    require(m["builder"] != m["reviewer"], "self_review")
    for name in ("code_digest", "config_digest", "calibration_digest", "slot_map_digest"):
        require(HEX64.fullmatch(m[name]))
    require(m["calendar_version"] == "nyse_2024_2028", "calendar_version")
    mapping = m["slot_map"]
    require(isinstance(mapping, dict) and digest(mapping) == m["slot_map_digest"])
    require(len(mapping) == natural(m["slot_count"]), "slot_count")
    for key, row in mapping.items():
        label(key)
        label(row["primary_market"])
        label(row["hedge_market"])
        require(row["route"] in ROUTES and type(row["equity"]) is bool)
    windows = _windows(m["allowed_windows"])
    require(windows and not windows.intersection(_windows(m["consumed_windows"])), "reused_sample")
    start, end = natural(m["start_ms"]), natural(m["cutoff_ms"])
    require(start % DAY_MS == 0 and end % DAY_MS == 0 and end > start)
    require(natural(m["registered_ms"]) < start < natural(m["entry_end_ms"]) <= end - DAY_MS)
    require(end <= natural(m["decision_due_ms"]))
    require(amount(m["minimum_gain_bp"]) >= 0)
    amount(m["equity_usd"], positive=True)
    for name in (
        "min_active_days",
        "min_blocks",
        "min_tail_blocks",
        "block_days",
        "family_size",
        "max_scenarios",
        "slot_count",
    ):
        natural(m[name])
    natural(m["seed"], zero=True)
    require(m["min_blocks"] >= 2 and m["family_size"] <= 100 and m["max_scenarios"] <= 16)
    require((end - start) // DAY_MS <= 730 and m["block_days"] >= 2)
    scenarios = m["scenarios"]
    require(isinstance(scenarios, dict) and len(scenarios) <= m["max_scenarios"])
    require({v["queue"] for v in scenarios.values()} == QUEUES, "queue_scenarios")
    for key, scenario in scenarios.items():
        label(key)
        require(HEX64.fullmatch(scenario["policy_digest"]))
    require(len({v["policy_digest"] for v in scenarios.values()}) == len(scenarios), "duplicate_policy")
    return digest(m)


def _bootstrap(days: list[Decimal], block: int, seed: int, family: int) -> tuple[Decimal, Decimal]:
    """Paired circular moving blocks. Sample all slots together. Keep horizon fixed."""
    n = len(days)
    require(1 <= block <= n)
    full, remainder = divmod(n, block)
    series = days + days
    blocks = [sum(series[i : i + block], ZERO) for i in range(n)]
    tails = [sum(series[i : i + remainder], ZERO) for i in range(n)]
    rng = random.Random(seed)
    values = []
    for _ in range(10_000):
        total = sum((blocks[rng.randrange(n)] for _ in range(full)), ZERO)
        if remainder:
            total += tails[rng.randrange(n)]
        values.append(total)
    values.sort()
    # Bonferroni-adjusted one-sided 95% limits for the frozen family.
    order = max(1, len(values) // (20 * family))
    return values[order - 1], values[-order]


def _breaker(report: Any, m: dict, tape: str, case: dict, gaps: set[str], rejects: set[str]) -> None:
    if not isinstance(report, dict):
        gaps.add("inconsistent_breaker")
        return
    summary = report.get("summary")
    if not isinstance(summary, dict):
        gaps.add("inconsistent_breaker")
        return
    try:
        breaker_windows = _windows(report.get("windows"))  # type: ignore[arg-type]
        tapes = report.get("window_tapes", {})
        if tape_digest(tapes) != tape or set(tapes) != breaker_windows:
            gaps.add("breaker_binding_mismatch")
    except (TypeError, ValueError):
        breaker_windows = None
    expected_windows = _windows(m["allowed_windows"])
    raw_summary_windows = summary.get("windows")
    if (
        report.get("family") != m["family"]
        or report.get("tape_digest") != tape
        or report.get("policy_digest") != case.get("policy_digest")
        or report.get("queue") != case.get("queue")
        or breaker_windows != expected_windows
        or (
            raw_summary_windows is not None
            and (type(raw_summary_windows) is not int or raw_summary_windows != len(expected_windows))
        )
    ):
        gaps.add("breaker_binding_mismatch")
    if (
        report.get("schema") != "alephtx_quant_breaker_report_v1"
        or report.get("strict") is not True
        or report.get("window_tape_binding_required") is not True
        or report.get("coverage_sufficient_10h") is not True
        or summary.get("coverage_sufficient_10h") is not True
        or summary.get("funding_evidence_complete") is not True
    ):
        gaps.add("breaker_coverage")
    attacks = report.get("attacks")
    if not isinstance(attacks, dict) or set(attacks) != ATTACKS or report.get("not_evaluated_attacks") != []:
        gaps.add("missing_attack")
        return
    killed = []
    for name, attack in attacks.items():
        if not isinstance(attack, dict):
            gaps.add("inconsistent_breaker")
            continue
        if attack.get("attack") != name:
            gaps.add("inconsistent_breaker")
        if attack.get("status") == "BREAKER_KILLED":
            killed.append(name)
            if attack.get("passed") is not False or not attack.get("counterexamples"):
                gaps.add("breaker_missing_evidence")
        elif attack.get("status") != "SURVIVED" or attack.get("passed") is not True or attack.get("counterexamples"):
            gaps.add("unevaluated_attack")
    raw_killed = report.get("killed_attacks")
    killed_list = (
        raw_killed if isinstance(raw_killed, list) and all(isinstance(item, str) for item in raw_killed) else None
    )
    if (
        killed_list is None
        or sorted(killed) != sorted(killed_list)
        or report.get("verdict") != ("BREAKER_KILLED" if killed else "SURVIVED")
        or bool(report.get("counterexamples")) != bool(killed)
        or summary.get("attacks_passed") != len(ATTACKS) - len(killed)
        or summary.get("attacks_killed") != len(killed)
        or summary.get("attacks_not_evaluated") != 0
    ):
        gaps.add("inconsistent_breaker")
    if killed and killed_list is not None:
        if _evidence_rejection(report) is not None:
            gaps.add("breaker_missing_evidence")
        else:
            rejects.add("breaker_failed")


def _daily(arm: dict, m: dict, tape: str, gaps: set[str]) -> tuple[list[Decimal], dict[str, Decimal], dict]:
    start, end = m["start_ms"], m["cutoff_ms"]
    capital = amount(m["equity_usd"], positive=True)
    require(arm["start_ms"] == start and arm["cutoff_ms"] == end and arm["tape_digest"] == tape)
    require(amount(arm["opening_equity_usd"]) == capital)
    if arm.get("safety_incident") is not False:
        gaps.add("missing_safety_status")
    if any(
        arm.get(k) is not True
        for k in (
            "causal_verified",
            "coverage_complete",
            "stateful_portfolio",
            "fx_complete",
            "funding_complete",
            "all_costs_verified",
            "risk_checks_complete",
            "branch_trace_verified",
        )
    ):
        gaps.add("portfolio_evidence")
    days = []
    equity = peak = capital
    drawdown = ZERO
    slots = {}
    for i, row in enumerate(arm["days"]):
        require(natural(row["day_ms"]) == start + i * DAY_MS < end, "noncontiguous_days")
        net = amount(row["net_usd"])
        by_slot = row["by_slot"]
        if by_slot.keys() != m["slot_map"].keys():
            gaps.add("unregistered_slot")
        require(sum((amount(v) for v in by_slot.values()), ZERO) == net, "slot_conservation")
        for slot, value in by_slot.items():
            label(slot)
            slots[slot] = slots.get(slot, ZERO) + amount(value)
        days.append(net)
        equity += net
        peak = max(peak, equity)
        drawdown = max(drawdown, peak - equity)
    if len(days) * DAY_MS != end - start:
        gaps.add("daily_coverage")
    require(amount(arm["ending_equity_usd"]) == equity, "equity_bridge")
    fields = ("gross_cash_usd", "fees_usd", "funding_usd", "inventory_change_usd")
    if not all(key in arm and arm[key] is not None for key in fields):
        gaps.add("missing_cash_components")
    else:
        cash, fees, funding, inventory = (amount(arm[key]) for key in fields)
        if capital + cash - fees + funding + inventory != equity:
            gaps.add("inconsistent_cash_components")
    risk = {
        name: amount(arm[name])
        for name in (
            "max_drawdown_usd",
            "peak_net_exposure_usd",
            "ending_open_notional_usd",
            "longest_exposure_ms",
        )
    }
    for extra in ("longest_unpaired_ms", "peak_gross_usd"):
        if arm.get(extra) is None:
            gaps.add("inconsistent_risk")
        else:
            risk[extra] = amount(arm[extra])
    require(all(v >= 0 for v in risk.values()) and risk["max_drawdown_usd"] >= drawdown, "inconsistent_risk")
    if "peak_gross_usd" in risk and risk["peak_gross_usd"] < max(
        risk["ending_open_notional_usd"], risk["peak_net_exposure_usd"]
    ):
        gaps.add("inconsistent_risk")
    if days:
        n = math.ceil(len(days) / 20)
        worst = sorted(max(-v, ZERO) for v in days)[-n:]
        risk.update(worst_day_usd=worst[-1], expected_shortfall_usd=sum(worst, ZERO) / n)
    return days, slots, risk


def _case(case: dict, m: dict, tape: str, gaps: set[str], rejects: set[str], unstable: set[str]) -> dict:
    paired = case["paired"]
    require(
        paired["tape_digest"] == tape and paired["start_ms"] == m["start_ms"] and paired["cutoff_ms"] == m["cutoff_ms"],
        "different_tape",
    )
    for root in paired["roots"]:
        require(root["decision_ms"] < m["entry_end_ms"], "late_enrollment")
        spec = m["slot_map"].get(root["slot"])
        if spec is None or any(root[key] != spec[key] for key in ("route", "equity")):
            gaps.add("unregistered_slot")
    pair = compare_exit_paths(paired)
    gaps.update(pair["reasons"])
    result: dict[str, Any] = {"paired": pair}
    if not case.get("portfolio_A") or not case.get("portfolio_B"):
        gaps.add("missing_continuous_replay")
        return result
    a, a_slots, ra = _daily(case["portfolio_A"], m, tape, gaps)
    b, b_slots, rb = _daily(case["portfolio_B"], m, tape, gaps)
    require(a_slots.keys() == b_slots.keys(), "different_slots")
    if len(a) != len(b) or not a:
        gaps.add("daily_coverage")
        return result
    if not all(r["slot"] in a_slots for r in paired["roots"]):
        gaps.add("unregistered_slot")
    active = pair["actual_switch_days"]
    block_days = m["block_days"]
    if active < m["min_active_days"] or len(a) // block_days < m["min_blocks"]:
        gaps.add("insufficient_independent_blocks")
    if (len(a) // block_days) // 20 < m["min_tail_blocks"]:
        gaps.add("insufficient_tail")
    if any(k in rb and rb[k] > value for k, value in ra.items()):
        rejects.add("risk_deteriorated")
    usd_delta = [y - x for x, y in zip(a, b, strict=True)]
    slot_delta = [b_slots[s] - v for s, v in a_slots.items()]
    scale = BPS / amount(m["equity_usd"], positive=True)
    delta = sum(usd_delta, ZERO)
    require(sum(slot_delta, ZERO) == delta)
    divergence = case.get("first_route_divergence_ms")
    if divergence is None:
        if active or any(usd_delta) or any(slot_delta):
            gaps.add("missing_route_divergence")
    elif not m["start_ms"] <= natural(divergence) < m["cutoff_ms"] or _regime(divergence, *_calendar()) != "us_rth":
        gaps.add("invalid_route_divergence")
    else:
        for x, y in zip(case["portfolio_A"]["days"], case["portfolio_B"]["days"], strict=True):
            if x["day_ms"] + DAY_MS > divergence:
                break
            if {k: amount(v) for k, v in x["by_slot"].items()} != {k: amount(v) for k, v in y["by_slot"].items()}:
                gaps.add("difference_before_divergence")
                break
    traces = [case[k].get("trace_digest") for k in ("portfolio_A", "portfolio_B")]
    if any(not isinstance(t, str) or not HEX64.fullmatch(t) for t in traces):
        gaps.add("missing_trace")
    elif traces[0] == traces[1] and (divergence is not None or any(usd_delta) or any(slot_delta)):
        gaps.add("inconsistent_trace")
    if "model_delta_bp" in case and (case["model_delta_bp"] is None or amount(case["model_delta_bp"]) != delta * scale):
        gaps.add("inconsistent_model_delta")
    residual = min(delta - max(usd_delta), delta - max(slot_delta))
    if delta > 0 and residual <= 0:
        unstable.add("day_or_slot_concentration")
    result.update(
        delta_bp=delta * scale,
        active_days=active,
        calendar_days=len(a),
        excluding_top_day_bp=(delta - max(usd_delta)) * scale,
        excluding_top_slot_bp=(delta - max(slot_delta)) * scale,
        risk_A=ra,
        risk_B=rb,
    )
    if not gaps:
        lower, upper = _bootstrap(usd_delta, block_days, m["seed"], m["family_size"])
        result.update(lower_bp=lower * scale, upper_bp=upper * scale)
    return result


def _evaluate(bundle: dict) -> dict:
    m, evidence = bundle["registration"], bundle["evidence"]
    require(bundle["schema"] == "pair_basis_forward_input_v1")
    manifest = validate_registration(m)
    require(manifest == bundle["registration_digest"], "registration_mismatch")
    assert_no_sealed_reference(evidence)
    fingerprint = digest(evidence)
    report: dict[str, Any] = {
        "schema": "pair_basis_forward_report_v1",
        "registration_digest": manifest,
        "evidence_digest": fingerprint,
        "scenarios": [],
        "live_authorized": False,
    }
    gaps: set[str] = set()
    rejects: set[str] = set()
    unstable: set[str] = set()
    cases = evidence.get("scenarios", {})
    levels = [evidence]
    for case in cases.values():
        levels.append(case)
        levels.extend(case.get(k) or {} for k in ("paired", "portfolio_A", "portfolio_B"))
    if any(level.get("safety_incident") is True or level.get("status") == "STOP_RISK" for level in levels):
        return dict(report, status="STOP_RISK", reasons=["safety_incident"])
    if any(
        level.get("status", "COMPLETE") != "COMPLETE" or level.get("complete", True) is not True for level in levels
    ):
        gaps.add("unresolved_evidence")
    if any(level.get("safety_incident") is not False for level in (evidence, *cases.values())):
        gaps.add("missing_safety_status")
    if any(level.get("gaps", []) != [] or level.get("reasons", []) != [] for level in levels):
        gaps.add("unresolved_evidence")
    if evidence.get("synthetic") is not False or any(level.get("synthetic", False) is not False for level in levels):
        gaps.add("unverified_market_data")
    if evidence.get("registration_digest") != manifest:
        gaps.add("unbound_replay")
    if bundle.get("replica_digest") != fingerprint:
        gaps.add("independent_recheck_missing_or_different")
    if evidence.get("complete") is not True or natural(bundle["as_of_ms"]) < m["decision_due_ms"]:
        return dict(report, status="INCOMPLETE_EVIDENCE", reasons=["not_final"])
    if _windows(evidence["windows"]) != _windows(m["allowed_windows"]):
        gaps.add("window_mismatch")
    tape = evidence["tape_digest"]
    require(HEX64.fullmatch(tape))
    if cases.keys() != m["scenarios"].keys():
        gaps.add("missing_scenario")
    root_hash = None
    for name in sorted(cases):
        case = cases[name]
        if (
            name not in m["scenarios"]
            or case.get("policy_digest") != m["scenarios"][name]["policy_digest"]
            or case.get("queue") != m["scenarios"][name]["queue"]
        ):
            gaps.add("policy_mismatch")
            continue
        roots = digest({"roots": case["paired"]["roots"]})
        if root_hash is not None and root_hash != roots:
            gaps.add("different_roots")
        root_hash = roots
        _breaker(case.get("breaker", {}), m, tape, case, gaps, rejects)
        comparison = _case(case, m, tape, gaps, rejects, unstable)
        report["scenarios"].append(dict(comparison, queue=m["scenarios"][name]["queue"]))
    if not gaps:
        threshold = amount(m["minimum_gain_bp"])
        results = report["scenarios"]
        if all(c["upper_bp"] <= threshold for c in results):
            rejects.add("below_economic_hurdle")
        elif any(c["lower_bp"] <= threshold for c in results):
            unstable.add("queue_or_interval_dependence")
    if gaps:
        status = "INCOMPLETE_EVIDENCE"
    elif rejects:
        status = "REJECT"
    elif unstable:
        status = "INCONCLUSIVE"
    else:
        status = "REVIEW_READY"
    return dict(report, status=status, reasons=sorted(gaps | rejects | unstable))


def evaluate_forward(bundle: dict) -> dict:
    with localcontext() as ctx:
        ctx.prec = 160
        return _evaluate(bundle)


if __name__ == "__main__":
    raise SystemExit(run_stdin(evaluate_forward))
