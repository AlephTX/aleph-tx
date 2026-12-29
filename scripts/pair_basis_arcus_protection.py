"""Synthetic Arcus protection races under the E4 write fence. No network or account input."""

from __future__ import annotations

import sys
from dataclasses import dataclass
from itertools import product

if __package__:
    from .pair_basis_evidence import canonical, natural, require
    from .pair_basis_stop_capacity import PRIMARY_BUCKETS, SLOTS
else:
    from pair_basis_evidence import canonical, natural, require
    from pair_basis_stop_capacity import PRIMARY_BUCKETS, SLOTS

# Two opposite two-lot legs per synthetic pair. One lot represents a partial fill.
LOTS = 2
TIMINGS = ("cancel_first", "match_first")
TIFS = ("IOC", "GTT")
PHASES = ("no_sweep", "before_trigger", "in_flight", "after_match")


@dataclass(frozen=True)
class Outcome:
    """One synthetic primary and its unchanged opposing hedge at the observation cut."""

    filled: int
    live_order: bool

    @property
    def residual_legs(self) -> int:
        return 1 + int(self.filled < LOTS)

    @property
    def imbalanced(self) -> bool:
        return self.filled > 0


def protection(tif: str, timing: str, phase: str, depth: int | None) -> Outcome:
    """A pre-armed two-lot reduce-only trigger with no new local writes.

    None means the mark never crosses. Otherwise depth is executable lots at
    the bounded price. The in-flight branch considers BOTH possible orderings
    of a cancellation and a triggered order. See docs/ARCUS_NATIVE_PROTECTION.md.
    """
    require(tif in TIFS and timing in TIMINGS and phase in PHASES)
    if depth is None:
        require(phase in ("no_sweep", "before_trigger"))
        return Outcome(0, phase == "no_sweep")
    require(natural(depth, zero=True) <= LOTS)
    if phase == "before_trigger" or (phase == "in_flight" and timing == "cancel_first"):
        return Outcome(0, False)
    # For GTT assume a successful sweep of any resting remainder. An IOC
    # remainder cancels itself, even if the in-flight cancel had no effect.
    return Outcome(depth, tif == "GTT" and depth < LOTS and phase == "no_sweep")


def reachable(tif: str, timing: str) -> dict[str, set[Outcome]]:
    result: dict[str, set[Outcome]] = {}
    for phase in PHASES:
        result[phase] = {protection(tif, timing, phase, depth) for depth in range(LOTS + 1)}
        if phase in ("before_trigger", "no_sweep"):
            result[phase].add(protection(tif, timing, phase, None))
    return result


def ambiguity(outcomes: set[Outcome], slots: int) -> dict:
    """Compose the same possible local states across distinct markets.

    Keep per-market balances. Summing signed positions across markets can
    conceal a broken hedge. Counts are possible vectors, never probabilities.
    """
    require(natural(slots) <= PRIMARY_BUCKETS["arcus"] and outcomes)
    require(all(natural(o.filled, zero=True) <= LOTS and type(o.live_order) is bool for o in outcomes))
    fills = {o.filled for o in outcomes}
    # A reduction of h on each hedge leaves imbalance f - h on that market.
    # A guaranteed match needs h == f under *every* compatible primary fill.
    exact = [h for h in range(LOTS + 1) if all(h == f for f in fills)]
    return dict(
        possible_filled_lots=sorted(fills),
        possible_fill_vectors=len(fills) ** slots,
        possible_exact_match_lots=exact,
        residual_legs_range=[slots * g(o.residual_legs for o in outcomes) for g in (min, max)],
        imbalanced_pairs_range=[slots * g(int(o.imbalanced) for o in outcomes) for g in (min, max)],
    )


def unattributed_fills(position_left: int) -> list[int]:
    """Same empty book and position, with a second possible reduction source.

    A separate reduction (e.g. a different owned order) can explain any
    remaining decline. Restrict this counterexample to no new exposure.
    """
    require(natural(position_left, zero=True) <= LOTS)
    return [f for f, other in product(range(LOTS + 1), repeat=2) if LOTS - f - other == position_left]


def terminal_lots(
    *,
    tif: str,
    status: str,
    state: str,
    remaining: int,
    trades: tuple[tuple[int, int], ...],
    cancel_reason: str | None = None,
) -> int | None:
    """Strict synthetic terminal control after identity, time and sequence binding.

    Models a two-lot order with no resizing. Trades are (unique ordinal, lots)
    for that order. Missing/contradictory data never imply a zero fill.
    """
    if tif not in (*TIFS, "GTC") or cancel_reason not in (None, "MARKET_HALTED"):
        return None
    if type(remaining) is not int or not 0 <= remaining <= LOTS:
        return None
    if any(type(i) is not int or type(q) is not int or min(i, q) <= 0 for i, q in trades):
        return None
    filled = LOTS - remaining
    if len({i for i, _ in trades}) != len(trades) or sum(q for _, q in trades) != filled:
        return None
    if status == state == "CANCELED" and remaining > 0:
        return filled
    if cancel_reason is not None:
        return None
    if status == state == "FILLED" and remaining == 0:
        return filled
    if status == "CANCELED" and state == "PARTIALLY_FILLED" and tif == "IOC" and 0 < filled < LOTS:
        return filled
    return None


def exercise() -> dict:
    """A 429 on the first Arcus primary, under the unchanged serial protocol."""
    blocked = PRIMARY_BUCKETS["arcus"] - 1
    require(len(SLOTS) == sum(PRIMARY_BUCKETS.values()) and blocked > 0)
    routes = {}
    for tif, timing in product(TIFS, TIMINGS):
        races = reachable(tif, timing)
        empty = {o for o in set.union(*races.values()) if not o.live_order}
        routes[f"{tif}_{timing}"] = dict(
            # In-flight means the sweep is already queued at match time.
            in_flight_fills=sorted({o.filled for o in races["in_flight"]}),
            swept_before_mark_fills=sorted({o.filled for o in races["before_trigger"]}),
            empty_listing_only=ambiguity(empty, blocked),
        )
    # Independent, complete terminal and trade controls on the DISPUTED
    # primary. No simulation of submission, recovery or a hedge write.
    controls = {}
    for filled, status, state in (
        (0, "CANCELED", "CANCELED"),
        (1, "CANCELED", "PARTIALLY_FILLED"),
        (2, "FILLED", "FILLED"),
    ):
        lots = terminal_lots(
            tif="IOC",
            status=status,
            state=state,
            remaining=LOTS - filled,
            trades=tuple((i + 1, 1) for i in range(filled)),
        )
        require(lots == filled)
        controls[state] = dict(
            fills_consistent_with_position_alone=unattributed_fills(LOTS - filled),
            filled_lots=lots,
            primary_lots_left=LOTS - filled,
            hedge_lots_left=LOTS,
        )

    return dict(
        schema="pair_basis_arcus_protection_exercise_v1",
        status="INCOMPLETE_EVIDENCE",
        synthetic=True,
        live_authorized=False,
        flat_verified=False,
        arcus_submissions_after_fence=0,
        e4_observations=0,
        untouched_pairs=blocked,
        ceiling_with_pending_intent=len(SLOTS) - blocked - 1,
        no_prearmed_orders=ambiguity({Outcome(0, False)}, blocked),
        hypothetical_prearmed_orders=routes,
        disputed_ioc_controls=controls,
    )


def main() -> int:
    if sys.argv[1:] != ["--synthetic"]:
        print('{"status":"synthetic_only","live_authorized":false}')
        return 2
    print(canonical(exercise()))
    return 1  # A synthetic counterexample always leaves E4 incomplete.


if __name__ == "__main__":
    raise SystemExit(main())
