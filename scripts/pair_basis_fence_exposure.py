"""Conditional 38-slot stop stress test. No venue access, order sizing or clearance.

Use a redacted post-cancel projection. Both legs must be aligned to their own
steps on the SAME signed base-quantity lattice within each pair. The common
risk mark per atom converts different pairs to one integer valuation unit.
Only slot counts and portfolio ratios leave this process. No provenance or
execution assumption in this model constitutes evidence for an actual stop.
"""

from __future__ import annotations

import sys
from collections import Counter
from dataclasses import dataclass, replace
from math import gcd
from typing import Any

if sys.flags.isolated and not __package__:
    from pathlib import Path

    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from .pair_basis_e4_timing import VERIFY_NS, WRITE_NS
    from .pair_basis_evidence import natural, require, run_stdin
    from .pair_basis_stop_capacity import PRIMARY_BUCKETS, SLOTS
else:
    from pair_basis_e4_timing import VERIFY_NS, WRITE_NS
    from pair_basis_evidence import natural, require, run_stdin
    from pair_basis_stop_capacity import PRIMARY_BUCKETS, SLOTS

SCHEMA = "pair_basis_fence_exposure_v1"
LOCAL_SCHEMA = "pair_basis_fence_exposure_v2"


@dataclass(frozen=True)
class Pair:
    slot: int
    primary_bucket: str
    primary: int
    hedge: int
    primary_step: int
    hedge_step: int
    risk_per_atom: int
    priority_score: int
    needs_confirmation: bool = False

    @classmethod
    def parse(cls, row: dict, *, with_local: bool = False) -> Pair:
        require(type(row) is dict)
        fields = cls.__annotations__.keys() - {"needs_confirmation"}
        local = {"local_primary", "local_hedge"} if with_local else set()
        require(row.keys() == fields | local)
        pair = cls(**{k: row[k] for k in fields})
        require(natural(pair.slot, zero=True) in SLOTS and pair.primary_bucket in PRIMARY_BUCKETS)
        for value, step in ((pair.primary, pair.primary_step), (pair.hedge, pair.hedge_step)):
            require(type(value) is int and abs(value) < 2**63 and value % natural(step) == 0)
        natural(pair.risk_per_atom)
        require(natural(pair.priority_score, zero=True) < 2**63)
        require(pair.primary != 0 or pair.hedge != 0 or pair.priority_score == 0)
        if with_local:
            p, h = row["local_primary"], row["local_hedge"]
            for value, step in ((p, pair.primary_step), (h, pair.hedge_step)):
                require(type(value) is int and abs(value) < 2**63 and value % step == 0)
            # Match flatten_with_prepared_positions in portfolio mode. A
            # changed held pair or a newly discovered imbalance needs the
            # two-venue position probe before *any* reduction, even excess.
            check = bool(p or h or pair.primary + pair.hedge) and (p, h) != (pair.primary, pair.hedge)
            return replace(pair, needs_confirmation=check)
        return pair

    def key(self) -> tuple[int, int, int]:
        # Mirror pair_basis_portfolio_shutdown.rs. Caller retains the runner's
        # integer score before negation, avoiding f64 reconstruction at ties.
        tier = 0 if self.primary + self.hedge else 1 if self.primary else 2
        return tier, -self.priority_score, self.slot


@dataclass(frozen=True)
class Residue:
    primary: int
    hedge: int
    sweepable: bool

    @property
    def flat(self) -> bool:
        return self.primary == self.hedge == 0


def _healthy(left: int, locked: int, step: int) -> int:
    # safe_single_leg_flatten_qty followed by downward step quantization.
    # Only opposing inventory is matched. No cross-slot netting is allowed.
    protected = min(abs(left), abs(locked)) if left * locked < 0 else 0
    excess = abs(left) - protected
    return left - (1 if left > 0 else -1) * (excess // step * step)


def _suffix(pair: Pair, bucket: str) -> Residue:
    p, h = pair.primary, pair.hedge
    p_locked, h_locked = pair.primary_bucket == bucket, bucket == "hl"
    if not (p_locked or h_locked):
        return Residue(0, 0, True)
    if pair.needs_confirmation:
        # ShutdownBudget::rate_limited zeroes one read balance. A required
        # fresh_stop_positions probe then fails before the first request.
        # Final-sweep reserves cannot be borrowed for an earlier reduction.
        return Residue(p, h, False)
    if not p_locked:
        p = _healthy(p, h, pair.primary_step)
    if not h_locked:
        h = _healthy(h, p, pair.hedge_step)
    # After any dispatch the final sweep skips the fenced leg of every
    # undispatched slot. Even an initially flat pair then lacks proof.
    dispatched = (p, h) != (pair.primary, pair.hedge)
    return Residue(p, h, dispatched)


def _cut(order: list[Pair], rank: int, leg: str, gross: int) -> dict:
    """All preceding writes and all later legal reductions succeed in this experiment."""
    head = order[rank]
    primary = leg == "primary"
    bucket = head.primary_bucket if primary else "hl"
    # A hedge cut is tested after a completed primary. Under an unresolved
    # primary there is no dependent hedge. Every partial fill lies between
    # these two endpoints in signed quantity, even for a short primary.
    hedge = head.hedge
    delta = head.primary if primary else hedge
    other = hedge if primary else 0
    tail = order[rank + 1 :]
    states = [_suffix(pair, bucket) for pair in tail]
    tail_flat = sum(s.flat for s in states)
    proof = rank + sum(s.flat and s.sweepable for s in states)
    # One mark per pair, shared valuation unit across pairs. A sum of
    # absolute pair-wise imbalances avoids canceling independent risks.
    tail_gross = sum((abs(s.primary) + abs(s.hedge)) * pair.risk_per_atom for s, pair in zip(states, tail, strict=True))
    tail_net = sum(abs(s.primary + s.hedge) * pair.risk_per_atom for s, pair in zip(states, tail, strict=True))
    original_tail = sum((abs(pair.primary) + abs(pair.hedge)) * pair.risk_per_atom for pair in tail)
    locked = sum(
        ((abs(pair.primary) if pair.primary_bucket == bucket else 0) + (abs(pair.hedge) if bucket == "hl" else 0))
        * pair.risk_per_atom
        for pair in tail
    )
    blocked = [
        (pair, _suffix(replace(pair, needs_confirmation=False), bucket))
        for pair in tail
        if pair.needs_confirmation and (pair.primary_bucket == bucket or bucket == "hl")
    ]
    missed = sum(
        (abs(pair.primary) + abs(pair.hedge) - abs(s.primary) - abs(s.hedge)) * pair.risk_per_atom
        for pair, s in blocked
    )
    tail_legs = sum(bool(s.primary) + bool(s.hedge) for s in states)
    before = abs(delta + other)
    after = abs(other)

    def upper_bps(value: int) -> int:
        return (value * 10_000 + gross - 1) // gross

    locked_legs = sum(
        int(bool(pair.primary) and pair.primary_bucket == bucket) + int(bool(pair.hedge) and bucket == "hl")
        for pair in tail
    )
    result = dict[str, object](
        dispatch_rank=rank + 1,
        leg=leg,
        bucket=bucket,
        untouched_nonzero_locked_legs=locked_legs,
        omitted_flat_pairs=sum(s.flat and not s.sweepable for s in states),
        physical_flat_ceiling=rank + tail_flat + int(not other),
        verified_ceiling_pending=proof,
        verified_ceiling_if_proven_full=proof + int(not other or bucket != "hl"),
        legs_remaining_zero_fill=tail_legs + 1 + int(bool(other)),
        legs_remaining_full_fill=tail_legs + int(bool(other)),
        tail_gross_floor_bps=tail_gross * 10_000 // gross,
        tail_fenced_gross_bps=upper_bps(locked),
        tail_protected_or_step_bound_bps=upper_bps(tail_gross - locked - missed),
        confirmation_blocked_slots=len(blocked),
        tail_confirmation_blocked_bps=upper_bps(missed),
        tail_gross_relief_ceiling_bps=upper_bps(original_tail - tail_gross),
        imbalance_zero_fill_bps=upper_bps(tail_net + before * head.risk_per_atom),
        imbalance_full_fill_bps=upper_bps(tail_net + after * head.risk_per_atom),
        disputed_increment_peak_bps=upper_bps(max(0, after - before) * head.risk_per_atom),
    )
    if not primary and head.primary:
        # A hedge 429 may also follow a *partial* primary. In the matched
        # branch reduce_matched preserves the remaining primary. Its smallest
        # positive remainder is one primary step. The hedge needs a full
        # step of excess, and its own full execution still leaves both legs.
        p, h = abs(head.primary), abs(head.hedge)
        ps, hs = head.primary_step, head.hedge_step
        opposed = head.primary * head.hedge < 0
        if p > ps and (not opposed or h - ps >= hs):
            # Opposed signs leave a mismatch strictly below a hedge step
            # and divisible by gcd(ps, hs). Same-sign legs are independent.
            zero_peak = h - ps if opposed else h + p - ps
            full_bound = hs - gcd(ps, hs) if opposed else p - ps
            result["after_partial_primary"] = dict(
                physical_flat_ceiling=rank + tail_flat,
                verified_ceiling_if_proven_full=proof,
                legs_remaining_zero_fill=tail_legs + 2,
                legs_remaining_full_fill=tail_legs + int(opposed) + 1,
                imbalance_zero_fill_peak_bps=upper_bps(tail_net + zero_peak * head.risk_per_atom),
                imbalance_full_fill_bound_bps=upper_bps(tail_net + full_bound * head.risk_per_atom),
            )
    if bucket == "arcus":
        # Even allowing one immediate action, an empty pool with no new
        # credits needs a further ten seconds per remaining ordinary order.
        # This conditional estimate cannot lift the actual write fence.
        floor_ns = max(0, locked_legs - 1) * 10_000_000_000
        result.update(
            depleted_no_credits_floor_ms=floor_ns // 1_000_000,
            exceeds_e4_write_even_from_signal=floor_ns >= WRITE_NS,
        )
    return result


def analyze(data: dict[str, Any]) -> dict[str, Any]:
    require(type(data) is dict and data.keys() == {"schema", "slots", "post_cancel", "no_pending", "no_orders"})
    require(data["schema"] in (SCHEMA, LOCAL_SCHEMA))
    require(all(data[k] is True for k in ("post_cancel", "no_pending", "no_orders")))
    with_local = data["schema"] == LOCAL_SCHEMA
    raw_slots: Any = data["slots"]
    require(type(raw_slots) is list and len(raw_slots) == len(SLOTS))
    slots: list[Any] = raw_slots
    pairs = [Pair.parse(raw, with_local=with_local) for raw in slots]
    require({p.slot for p in pairs} == SLOTS and Counter(p.primary_bucket for p in pairs) == PRIMARY_BUCKETS)
    order = sorted(pairs, key=Pair.key)
    gross = sum((abs(p.primary) + abs(p.hedge)) * p.risk_per_atom for p in pairs)
    curve = [
        _cut(order, i, leg, gross)
        for i, pair in enumerate(order)
        for leg, qty in (("primary", pair.primary), ("hedge", pair.hedge))
        if qty
    ]
    if not with_local:
        # v1 has no local inventory. Keep its optimistic curve separate
        # from the stress where every locked slot with a potential excess
        # requires confirmation, for example after a cold local start.
        cold = [replace(p, needs_confirmation=bool(p.primary + p.hedge)) for p in order]
        for cut in curve:
            stressed = _cut(cold, cut["dispatch_rank"] - 1, cut["leg"], gross)
            cut["cold_local_tail"] = {
                k: stressed[k]
                for k in (
                    "confirmation_blocked_slots",
                    "tail_confirmation_blocked_bps",
                    "tail_gross_floor_bps",
                    "tail_gross_relief_ceiling_bps",
                    "physical_flat_ceiling",
                    "verified_ceiling_pending",
                    "legs_remaining_zero_fill",
                    "legs_remaining_full_fill",
                    "imbalance_zero_fill_bps",
                    "imbalance_full_fill_bps",
                )
            }
    return dict(
        local_inventory_supplied=with_local,
        status="CONDITIONAL_STRESS_ONLY" if curve else "NO_SUBMISSION_CUT",
        live_authorized=False,
        e4_credit=False,
        flat_verified=False,
        provenance_verified=False,
        e4_write_ms=WRITE_NS // 1_000_000,
        e4_verify_ms=VERIFY_NS // 1_000_000,
        cuts=curve,
    )


if __name__ == "__main__":
    raise SystemExit(run_stdin(analyze) or 1)  # A stress model never passes E4.
