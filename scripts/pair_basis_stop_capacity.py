"""Offline replay of redacted shared-IP attempt weights and bounded stop outcomes."""

from __future__ import annotations

from collections import Counter, deque

if __package__:
    from .pair_basis_egress_history import charge
    from .pair_basis_evidence import natural, require, run_stdin
else:
    from pair_basis_egress_history import charge
    from pair_basis_evidence import natural, require, run_stdin

# Mirror ShutdownBudget's IP limits and terminal sweep reserves, including retries.
LIMIT = {"hl": 1200, "arcus": 1500}
RESERVE = {"hl": 128, "arcus": 168}
CASES = ("normal", "lost_receipt", "rate_limit", "timeout", "partial_fill")
SLOTS = set(range(38))
# Both TradeXYZ and Entropy consume the HL IP bucket.
PRIMARY_BUCKETS = {"hl": 15, "arcus": 23}


def _verified_proof_header(proof: object) -> bool:
    return (
        isinstance(proof, dict)
        and proof.get("verified") is True
        and isinstance(proof.get("verification_source"), str)
        and bool(proof["verification_source"].strip())
    )


def validate_arcus_pool_proof(pools_raw: object, pool_events: dict[str, list[tuple[int, int]]]) -> set[str]:
    """Validate per-pool Arcus subaccount headroom over each pool's rolling window.

    When pool evidence is absent or unverified, any zero-IP-weight Arcus subaccount
    action fails closed with `unverified_subaccount_pool`.
    """
    gaps: set[str] = set()
    used_pools = {name: evs for name, evs in pool_events.items() if evs}
    if not used_pools:
        return gaps
    if not isinstance(pools_raw, dict):
        gaps.add("unverified_subaccount_pool")
        return gaps
    for pool_name, events in used_pools.items():
        entry = pools_raw.get(pool_name)
        if not _verified_proof_header(entry):
            gaps.add("unverified_subaccount_pool")
            continue
        assert isinstance(entry, dict)
        try:
            window_ms = natural(entry.get("window_ms"))
            limit = natural(entry.get("limit"))
            initial_available = natural(entry.get("initial_available"), zero=True)
            external_used = natural(entry.get("external_used"), zero=True)
        except ValueError:
            gaps.add("unverified_subaccount_pool")
            continue
        if initial_available > limit:
            gaps.add("unverified_subaccount_pool")
            continue
        headroom = min(initial_available, limit)
        active: deque[tuple[int, int]] = deque()
        rolling = 0
        for ms, units in sorted(events):
            while active and active[0][0] < ms - window_ms:
                _, old_units = active.popleft()
                rolling -= old_units
            active.append((ms, units))
            rolling += units
            if external_used + rolling > headroom:
                gaps.add("subaccount_pool_limit")
    return gaps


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

    history_billing = trial.get("history_billing")
    history_billing_ok = (
        _verified_proof_header(history_billing)
        and isinstance(history_billing, dict)
        and history_billing.get("debit_timing_bound") == "conservative_attempt_and_receipt"
    )

    active: deque[tuple[int, str, int]] = deque()
    used = dict.fromkeys(LIMIT, 0)
    peak = dict.fromkeys(LIMIT, 0)
    receipt_timed_charges: list[tuple[int, str, int, bool]] = []
    previous = -60_000
    last_write = None
    final_started = False
    first_final_ms: int | None = None
    primary_by_slot: dict[int, str] = {}
    primary_seen_ms: dict[int, int] = {}
    primary_proven_ms: dict[int, int] = {}
    arcus_pool_events: dict[str, list[tuple[int, int]]] = {"order": [], "cancel": [], "schedule_calls": []}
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
        receipt_ms: int | None = None
        if weight == 0:
            if venue == "arcus" and kind in ("order", "final_cancel"):
                pool = "order" if kind == "order" else "cancel"
                units = natural(row["pool_units"]) if "pool_units" in row else 1
                arcus_pool_events[pool].append((ms, units))
            elif kind in ("external", "runner"):
                raw_rows = row.get("history_rows")
                if history_billing_ok and type(raw_rows) is int and 0 <= raw_rows <= 1000:
                    weight = charge(venue, raw_rows)[1]
                    if "receipt_offset_ms" in row:
                        r_ms = row["receipt_offset_ms"]
                        require(type(r_ms) is int and ms <= r_ms <= done, "invalid_receipt_offset")
                        receipt_ms = r_ms
                else:
                    gaps.add("unpriced_attempt")
            else:
                require(False, "non_positive_ip_weight")
        while active and active[0][0] < ms - 60_000:
            _, v, old = active.popleft()
            used[v] -= old
        active.append((ms, venue, weight))
        used[venue] += weight
        is_final_kind = kind in ("final_cancel", "final_verify")
        receipt_timed_charges.append((ms if receipt_ms is None else receipt_ms, venue, weight, is_final_kind))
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
            if leg == "primary":
                primary_seen_ms.setdefault(slot, ms)
                if "terminal_proof_ms" in row:
                    proof_ms = natural(row["terminal_proof_ms"], zero=True)
                    require(ms <= proof_ms <= done, "invalid_terminal_proof")
                    primary_proven_ms[slot] = max(primary_proven_ms.get(slot, proof_ms), proof_ms)
            else:
                if slot not in primary_seen_ms:
                    gaps.add("hedge_before_primary")
                elif slot in primary_proven_ms and ms < primary_proven_ms[slot]:
                    gaps.add("dependent_write_unverified")
            ordered.add((slot, leg))
        if is_final_kind:
            if verified_venues and kind == "final_cancel":
                gaps.add("cancel_after_verification")
            if not final_started:
                first_final_ms = ms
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
    if history_billing_ok and receipt_timed_charges:
        r_active: deque[tuple[int, str, int]] = deque()
        r_used = dict.fromkeys(LIMIT, 0)
        for r_ms, r_venue, r_weight, r_is_final in sorted(receipt_timed_charges, key=lambda x: (x[0], x[3])):
            while r_active and r_active[0][0] < r_ms - 60_000:
                _, rv, old_w = r_active.popleft()
                r_used[rv] -= old_w
            r_active.append((r_ms, r_venue, r_weight))
            r_used[r_venue] += r_weight
            r_pre_final = first_final_ms is None or (r_ms < first_final_ms and not r_is_final)
            for v, limit in LIMIT.items():
                peak[v] = max(peak[v], r_used[v])
                if r_used[v] > limit:
                    gaps.add("shared_limit")
                if r_pre_final and r_used[v] > limit - RESERVE[v]:
                    gaps.add("sweep_reserve")
    gaps.update(validate_arcus_pool_proof(trial.get("arcus_subaccount_pools"), arcus_pool_events))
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
