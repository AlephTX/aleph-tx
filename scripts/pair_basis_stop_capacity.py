"""Offline replay of redacted shared-IP attempt weights and bounded stop outcomes."""

from __future__ import annotations

from collections import Counter, deque

if __package__:
    from .pair_basis_evidence import natural, require, run_stdin
else:
    from pair_basis_evidence import natural, require, run_stdin

# Mirror ShutdownBudget's IP limits and terminal sweep reserves, including retries.
LIMIT = {"hl": 1200, "arcus": 1500}
RESERVE = {"hl": 128, "arcus": 168}
CASES = ("normal", "lost_receipt", "rate_limit", "timeout", "partial_fill")
SLOTS = set(range(38))
# Both TradeXYZ and Entropy consume the HL IP bucket.
PRIMARY_BUCKETS = {"hl": 15, "arcus": 23}


def _trial(case: str, trial: dict) -> tuple[dict, dict[int, str]]:
    gaps = set()
    if trial.get("shared_ip_complete") is not True or trial.get("attempts_complete") is not True:
        gaps.add("missing_shared_load")
    if natural(trial["initial_paired_slots"]) != len(SLOTS):
        gaps.add("incomplete_target_load")
    done = natural(trial["verification_finished_ms"])
    if done >= 40_000:
        gaps.add("proof_deadline")
    if natural(trial["dependent_writes_without_proof"], zero=True):
        gaps.add("dependent_write_unverified")
    for name in ("open_orders", "unresolved_intents", "remaining_positions"):
        if natural(trial[name], zero=True):
            gaps.add("unverified_stop")
    verified = [natural(i, zero=True) for i in trial["flat_verified_slots"]]
    if len(verified) != len(SLOTS) or set(verified) != SLOTS:
        gaps.add("missing_flat_proof")

    active: deque[tuple[int, str, int]] = deque()
    used = dict.fromkeys(LIMIT, 0)
    peak = dict.fromkeys(LIMIT, 0)
    previous = -60_000
    last_write = None
    final_started = False
    primary_by_slot: dict[int, str] = {}
    ordered, cancelled_venues, verified_venues, faults = set(), set(), set(), set()
    require(isinstance(trial["attempts"], list))
    for row in trial["attempts"]:
        ms, venue, kind = row["offset_ms"], row["venue"], row["kind"]
        require(type(ms) is int and previous <= ms <= done and venue in LIMIT, "invalid_timeline")
        require(kind in ("external", "runner", "order", "final_cancel", "final_verify"), "unknown_attempt")
        if row.get("fault") is not None:
            require(kind in ("order", "runner") and ms >= 0 and row["fault"] in CASES[1:], "wrong_fault")
            faults.add(row["fault"])
        previous = ms
        weight = natural(row["weight"], zero=True)
        if weight == 0:
            if venue == "arcus" and kind in ("order", "final_cancel"):
                gaps.add("unverified_subaccount_pool")
            elif kind in ("external", "runner"):
                gaps.add("unpriced_attempt")
            else:
                require(False, "non_positive_ip_weight")
        while active and active[0][0] < ms - 60_000:
            _, v, old = active.popleft()
            used[v] -= old
        active.append((ms, venue, weight))
        used[venue] += weight
        # All pre-stop rows still count at t=0, even if their weight
        # expires before the first post-stop attempt.
        if ms < 0:
            require(kind in ("external", "runner"))
        if kind == "order":
            if final_started or ms >= 30_000:
                gaps.add("write_deadline_or_phase")
            last_write = ms
            slot = natural(row["slot"], zero=True)
            require(slot in SLOTS)
            leg = row["leg"]
            require(leg in ("primary", "hedge"))
            expected = primary_by_slot.setdefault(slot, venue) if leg == "primary" else "hl"
            if venue != expected:
                gaps.add("venue_mismatch")
            ordered.add((slot, leg))
        if kind in ("final_cancel", "final_verify"):
            if verified_venues and kind == "final_cancel":
                gaps.add("cancel_after_verification")
            final_started = True
            if kind == "final_cancel":
                cancelled_venues.add(venue)
            else:
                verified_venues.add(venue)
        for v, limit in LIMIT.items():
            peak[v] = max(peak[v], used[v])
            if used[v] > limit:
                gaps.add("shared_limit")
            if not final_started and used[v] > limit - RESERVE[v]:
                gaps.add("sweep_reserve")
    if faults != (set() if case == "normal" else {case}):
        gaps.add("missing_or_wrong_fault")
    if len(ordered) != 2 * len(SLOTS) or cancelled_venues != LIMIT.keys() or verified_venues != LIMIT.keys():
        gaps.add("incomplete_attempts")
    if len(primary_by_slot) == len(SLOTS) and Counter(primary_by_slot.values()) != PRIMARY_BUCKETS:
        gaps.add("venue_mismatch")
    return {
        "gaps": sorted(gaps),
        "peak_weight": peak,
        "last_order_ms": last_write,
        "proof_ms": done,
        "slots_attempted": len({slot for slot, _ in ordered}),
    }, primary_by_slot


def check_capacity(data: dict) -> dict:
    require(data["schema"] == "pair_basis_stop_capacity_v1")
    trials = data["trials"]
    require(isinstance(trials, dict) and set(trials) <= set(CASES))
    # Redacted slot numbers must keep the same venue binding across all trials.
    results = {}
    reference = None
    for key in CASES:
        if key not in trials:
            continue
        result, binding = _trial(key, trials[key])
        if not result["gaps"]:
            if reference is None:
                reference = binding
            elif binding != reference:
                result["gaps"].append("venue_mismatch")
        results[key] = result
    missing = sorted(set(CASES) - results.keys())
    complete = not missing and not any(r["gaps"] for r in results.values())
    return {
        "status": "TRACES_CONSISTENT" if complete else "INCOMPLETE_EVIDENCE",
        "missing_cases": missing,
        "results": results,
        "live_authorized": False,
    }


if __name__ == "__main__":
    raise SystemExit(run_stdin(check_capacity))
