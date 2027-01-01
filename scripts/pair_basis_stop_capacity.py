"""Offline replay of redacted shared-IP attempt weights and bounded stop outcomes."""

from __future__ import annotations

import re
from collections import Counter
from heapq import heappop, heappush
from typing import Any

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
# AE41 maps each action to its own subaccount pool, even when IP weight is zero.
ARCUS_POOLS = {12: ("order", 1), 13: ("cancel", 1), 14: ("cancel", 1000), 15: ("schedule_calls", 1)}

# An attempt proves the operation class, not the effective cancel-all
# charge or the combined cancel-pool and scheduled-action quotas.
UNVERIFIED_ARCUS_CHARGES = {
    14: "unverified_arcus_cancel_all_charge",
    15: "unverified_arcus_schedule_cancel_charge",
}


def arcus_pool_action(row: dict) -> tuple[str, int]:
    """Non-flattening actions require an explicit class and exact native charge."""
    code = natural(row.get("pool_code"))
    require(row["venue"] == "arcus" and natural(row["weight"], zero=True) == 0 and code in ARCUS_POOLS)
    pool, units = ARCUS_POOLS[code]
    require(natural(row.get("pool_units")) == units, "pool_charge_mismatch")
    return pool, units


def _verified_proof_header(proof: object) -> bool:
    return (
        isinstance(proof, dict)
        and proof.get("verified") is True
        and isinstance(proof.get("verification_source"), str)
        and bool(proof["verification_source"].strip())
    )


def verified_history_billing(proof: object) -> bool:
    return (
        isinstance(proof, dict)
        and _verified_proof_header(proof)
        and proof.get("debit_timing_bound") == "conservative_attempt_and_receipt"
    )


class RollingCharges:
    """Upper bound at each attempt, in chronological order, for an inclusive 60s window."""

    def __init__(self) -> None:
        self._active: list[tuple[int, str, int]] = []
        self._used: Counter[str] = Counter()

    def add(self, ms: int, venue: str, weight: int, receipt_ms: int | None = None) -> int:
        # A debit can fall anywhere from attempt to receipt. Count it once
        # while that interval intersects [ms - 60_000, ms]. Receipts can
        # arrive out of order, so expiry must follow the latest debit time.
        while self._active and self._active[0][0] < ms - 60_000:
            _, key, old = heappop(self._active)
            self._used[key] -= old
        heappush(self._active, (ms if receipt_ms is None else receipt_ms, venue, weight))
        self._used[venue] += weight
        return self._used[venue]


def order_pool_snapshot(snapshot: Any, *, address: Any, account_index: Any, elapsed_ns: Any, other_debits: Any):
    """Compare a scoped /v1/rateLimit observation with the 38-slot stress workload.

    The caller binds the current request and clocks. Other debits include
    both intervening action charges and competing activity in the scenario.
    This projection never clears a prior 429 or claims future availability.
    """
    require(type(snapshot) is dict and type(address) is str and re.fullmatch(r"0x[0-9a-fA-F]{40}", address))
    snap: dict[str, Any] = snapshot
    addr: str = address
    snap_addr: Any = snap["address"]
    require(type(snap_addr) is str and snap_addr.lower() == addr.lower())
    require(natural(snap["accountIndex"], zero=True) == natural(account_index, zero=True) < 256)
    require(0 < natural(elapsed_ns) < 750_000_000)
    for key in ("order", "cancel"):
        raw_pool: Any = snap[key]
        require(type(raw_pool) is dict)
        pool: dict[str, Any] = raw_pool
        used = pool["used"]
        require(type(used) is int and -(2**63) <= used < 2**63)
        cap = natural(pool["cap"])
        delay = natural(pool["nextAvailableMs"], zero=True)
        require(max(cap, delay) < 2**63 and (used >= cap or delay == 0))
    order_pool: dict[str, Any] = snap["order"]
    # Like the adapter, ignore bonus credit and never spend beyond the cap.
    available = max(0, order_pool["cap"] - max(0, order_pool["used"]) - natural(other_debits, zero=True))
    slots = PRIMARY_BUCKETS["arcus"]
    return dict(
        status="SNAPSHOT_ONLY",
        zero_delay=order_pool["nextAvailableMs"] == 0,
        covers_primaries=available >= slots,
        covers_one_residual=available >= slots + 1,
        covers_one_residual_per_slot=available >= 2 * slots,
        fence_released=False,
        e4_credit=False,
        live_authorized=False,
    )


def validate_arcus_pool_proof(pools_raw: object, pool_events: dict[str, list[tuple[int, int]]]) -> set[str]:
    """One cumulative, no-refill budget per pool for the entire retained trace.

    Initial availability must predate the first covered action. External usage
    bounds additional debits across the trace. A v1 proof has no independently
    timed credit ledger, so elapsed time cannot restore capacity. Only the IP
    charges in RollingCharges use the rolling minute.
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
            natural(entry.get("window_ms"))  # Required legacy metadata only.
            limit = natural(entry.get("limit"))
            initial_available = natural(entry.get("initial_available"), zero=True)
            external_used = natural(entry.get("external_used"), zero=True)
        except ValueError:
            gaps.add("unverified_subaccount_pool")
            continue
        if initial_available > limit:
            gaps.add("unverified_subaccount_pool")
            continue
        # Positive debits make the final sum the largest prefix. Include
        # pre-stop activity and every retry, even across producers/markets.
        if external_used + sum(units for _, units in events) > initial_available:
            gaps.add("subaccount_pool_limit")
    return gaps


def _trial(case: str, trial: dict, *, pool_actions_matched: bool = False) -> tuple[dict, dict[int, str]]:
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

    history_billing_ok = verified_history_billing(trial.get("history_billing"))
    charges = RollingCharges()
    peak = dict.fromkeys(LIMIT, 0)
    previous = -60_000
    last_write = None
    final_started = False
    primary_by_slot: dict[int, str] = {}
    primary_seen_ms: dict[int, int] = {}
    primary_proven_ms: dict[int, int] = {}
    arcus_pool_events: dict[str, list[tuple[int, int]]] = {"order": [], "cancel": [], "schedule_calls": []}
    ordered, cancelled_venues, verified_venues, faults = set(), set(), set(), set()
    require(isinstance(trial["attempts"], list))
    for row in trial["attempts"]:
        ms, venue, kind = row["offset_ms"], row["venue"], row["kind"]
        require(type(ms) is int and previous <= ms <= done and venue in LIMIT, "invalid_timeline")
        require(kind in ("external", "runner", "arcus_pool", "order", "final_cancel", "final_verify"),
                "unknown_attempt")
        require(("pool_code" in row) == (kind == "arcus_pool"), "unexpected_pool_code")
        if row.get("fault") is not None:
            require(kind in ("order", "runner") and ms >= 0 and row["fault"] in CASES[1:], "wrong_fault")
            if row["fault"] == "partial_fill" and kind != "order":
                gaps.add("partial_fill_without_order")
            faults.add(row["fault"])
        previous = ms
        weight = natural(row["weight"], zero=True)
        if "history_rows" in row or "receipt_offset_ms" in row:
            require(kind in ("external", "runner") and weight == 0, "history_rows_requires_zero_weight_history")
        receipt_ms: int | None = None
        if kind == "arcus_pool":
            require(set(row) == {"kind", "venue", "weight", "offset_ms", "pool_code", "pool_units"})
            pool, units = arcus_pool_action(row)
            # During stop only the initial cancellation sweep precedes all
            # reductions. It cannot substitute for the final cancellation.
            require(ms < 0 or (pool == "cancel" and last_write is None and not final_started),
                    "unexpected_stop_pool_action")
            if not pool_actions_matched:
                gaps.add("unverified_pool_action")
            arcus_pool_events[pool].append((ms, units))
        elif weight == 0:
            if venue == "arcus" and kind in ("order", "final_cancel"):
                pool = "order" if kind == "order" else "cancel"
                units = natural(row["pool_units"]) if "pool_units" in row else 1
                arcus_pool_events[pool].append((ms, units))
            elif kind in ("external", "runner"):
                raw_rows = row.get("history_rows")
                if (history_billing_ok and type(raw_rows) is int and 0 <= raw_rows <= 1000
                        and "receipt_offset_ms" in row):
                    r_ms = row["receipt_offset_ms"]
                    require(type(r_ms) is int and ms <= r_ms <= done, "invalid_receipt_offset")
                    receipt_ms = r_ms
                    weight = charge(venue, raw_rows)[1]
                else:
                    gaps.add("unpriced_attempt")
            else:
                require(False, "non_positive_ip_weight")
        used = charges.add(ms, venue, weight, receipt_ms)
        is_final_kind = kind in ("final_cancel", "final_verify")
        # All pre-stop rows still count at t=0, even if their weight
        # expires before the first post-stop attempt.
        if ms < 0:
            require(kind in ("external", "runner", "arcus_pool"))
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
            final_started = True
            if kind == "final_cancel":
                cancelled_venues.add(venue)
            else:
                verified_venues.add(venue)
        peak[venue] = max(peak[venue], used)
        if used > LIMIT[venue]:
            gaps.add("shared_limit")
        if not final_started and used > LIMIT[venue] - RESERVE[venue]:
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
    return _check_capacity(data, frozenset())


def _check_capacity(data: dict, matched_pool_cases: frozenset[str]) -> dict:
    """Only the capture verifier can supply independently matched pool actions."""
    require(data["schema"] == "pair_basis_stop_capacity_v1")
    trials = data["trials"]
    require(isinstance(trials, dict) and set(trials) <= set(CASES))
    # Redacted slot numbers must keep the same venue binding across all trials.
    results = {}
    reference = None
    for key in CASES:
        if key not in trials:
            continue
        result, binding = _trial(key, trials[key], pool_actions_matched=key in matched_pool_cases)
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
