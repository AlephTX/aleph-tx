"""Validate both continuous Rust coordinator paths before valuing a single fill."""

from __future__ import annotations

from collections import Counter
from dataclasses import dataclass
from decimal import Decimal

if __package__:
    from .pair_basis_evidence import amount, natural, require
    from .pair_basis_public_fees import HOUR, SYMS
else:
    from pair_basis_evidence import amount, natural, require
    from pair_basis_public_fees import HOUR, SYMS

DAY = HOUR * 24
ZERO = Decimal(0)
LEGS = ("primary", "hedge")
SLOTS = {"arcus_xyz_" + sym.lower(): sym for sym in SYMS}
Market = tuple[str, str]


@dataclass(frozen=True)
class Fill:
    slot: str
    leg: str
    at: int
    qty: Decimal  # signed
    price: Decimal
    maker: bool
    unwind: bool

    @property
    def market(self) -> Market:
        return self.slot, self.leg

    @property
    def cash(self) -> Decimal:
        return -self.qty * self.price


def boundaries(start: int, cutoff: int) -> list[int]:
    """All UTC closes, including a short last segment. Endpoints are exclusive."""
    return [*range((start // DAY + 1) * DAY, cutoff, DAY), cutoff]


def _positions(row: dict, inv: list[Decimal]) -> None:
    require([amount(x) for x in row["positions"]] == inv, "held_quantity_mismatch")


def _order(
    o: dict,
    slot: str,
    earliest: int,
    end: int,
    opening: bool,
    inv: list[Decimal],
    counts: Counter,
) -> list[Fill]:
    leg = o["leg"]
    j = LEGS.index(leg)
    buy, reduce = o["buy"], o["reduce_only"]
    require(type(buy) is bool and type(reduce) is bool)
    qty, limit = (amount(o[k], positive=True) for k in ("qty", "limit"))
    if reduce:
        require(qty <= abs(inv[j]) and buy == (inv[j] < 0), "increasing_reduce_only")
    sent, arrival, terminal = (natural(o[k]) for k in ("sent_ms", "arrival_ms", "terminal_ms"))
    require(earliest <= sent and sent + 250 == arrival <= terminal <= end, "order_clock")
    require(arrival + 250 == natural(o["ack_ms"]) <= terminal, "ack_clock")
    require(o["tif"] in ("ioc", "post_only"))
    maker = o["tif"] == "post_only"
    require(not maker or (leg == "hedge" and reduce), "unexpected_passive")
    status, filled = o["status"], amount(o["filled"])
    require(0 <= filled <= qty)
    terminal_states = {
        "filled": filled == qty,
        "miss": not maker and not filled,
        "partial": not maker and 0 < filled < qty,
        "post_cross": maker and not filled,
        "cancelled": maker and filled < qty,
        "unknown": True,
    }
    require(terminal_states[status], "inconsistent_terminal")
    cancel = o["cancel_effective_ms"]
    require(status != "cancelled" or cancel is not None, "missing_cancel_clock")
    if cancel is not None:
        require(maker and arrival < natural(cancel) <= terminal - 250, "cancel_clock")
    source, received = arrival, arrival
    fills = []
    for (available, size, px), at in zip(o["fills"], o["fill_source_ms"], strict=True):
        require(source <= natural(at) <= natural(available) <= terminal and received <= available, "fill_clock")
        source, received = at, available
        require(maker or at == arrival, "ioc_execution_time")
        if maker and (at == arrival or (cancel is not None and at >= cancel)):
            counts["ambiguous_order_boundary"] += 1
        if maker and cancel is not None and at > cancel:
            raise ValueError("fill_after_cancel")
        size, px = amount(size, positive=True), amount(px, positive=True)
        require(px == limit if maker else (px <= limit if buy else px >= limit), "fill_price")
        signed = size if buy else -size
        inv[j] += signed
        fills.append(Fill(slot, leg, at, signed, px, maker, opening and reduce))
    require(sum(abs(f.qty) for f in fills) == filled, "incomplete_fills")
    if filled:
        turnover = sum(abs(f.cash) for f in fills)
        require(abs(turnover / filled - amount(o["avg_px"], positive=True)) <= Decimal("1e-18"), "fill_vwap")
    else:
        require(o["avg_px"] is None)
    counts["orders"] += 1
    counts["unknown_orders"] += int(status == "unknown")
    counts["partial_orders"] += int(0 < filled < qty)
    counts["fills"] += len(fills)
    counts["unwind_fills"] += sum(f.unwind for f in fills)
    return fills


def parse_arm(arm: dict, name: str, start: int, cutoff: int) -> tuple[list[Fill], Counter]:
    """Use source execution time for cash and settlement, receipt time for availability."""
    require(arm["scorable"] is False and arm["disable_rth_passive_exit"] is (name == "B"))
    inventory = {slot: [ZERO, ZERO] for slot in SLOTS}
    gross = {slot: [ZERO, ZERO] for slot in SLOTS}
    counts: Counter = Counter(orders=0, fills=0, unwind_fills=0, partial_orders=0, unknown_orders=0)
    open_after = [0]
    fills: list[Fill] = []
    prev = start
    for event in arm["events"]:
        slot = event["pair_id"]
        inv = inventory[slot]
        decision, end = natural(event["decision_ms"]), natural(event["end_ms"])
        require(prev <= decision < cutoff and decision <= end, "event_clock")
        require([amount(v) for v in event["before"]] == inv, "opening_inventory_mismatch")
        earliest = decision
        opening = not any(inv)
        for order in event["orders"]:
            rows = _order(order, slot, earliest, end, opening, inv, counts)
            for f in rows:
                gross[slot][LEGS.index(f.leg)] += f.cash
            fills.extend(rows)
            earliest = order["terminal_ms"]
        _positions(event, inv)
        open_after.append(sum(any(held) for held in inventory.values()))
        prev = end
    require(prev <= natural(arm["end_ms"]), "session_clock")
    require(counts["orders"] == natural(arm["orders"], zero=True), "missing_order")
    for row in arm["slots"]:
        slot = row["pair_id"]
        _positions(row, inventory.pop(slot))
        require([amount(v) for v in row["simulated_native_gross_cash"]] == gross[slot], "native_cash_mismatch")
        counts["slot_bridges"] += 1
    require(not inventory, "missing_terminal_positions")
    expected = boundaries(start, cutoff)[:-1]
    checks = arm["boundaries"]
    require(isinstance(checks, list) and len(checks) <= len(expected), "extra_boundary")
    for i, check in enumerate(checks):
        count = natural(check["event_count"], zero=True)
        poll = natural(check["first_poll_ms"])
        require(expected[i] == natural(check["boundary_ms"]) <= poll <= arm["end_ms"] and poll < cutoff)
        require(natural(check["open_slots"], zero=True) == open_after[count], "overnight_inventory_mismatch")
        require(type(check["risk_mark_available"]) is bool)
        prior_end = arm["events"][count - 1]["end_ms"] if count else start
        require(prior_end <= poll <= max(expected[i], prior_end) + 100, "overnight_clock")
        if count < len(arm["events"]):
            require(poll <= arm["events"][count]["decision_ms"], "overnight_event_count")
    counts["overnight_bridges"] = len(checks)
    if arm["stop"] is None and (len(checks) != len(expected) or arm["end_ms"] < cutoff - 100):
        counts["truncated_trace"] += 1
    counts["risk_stop"] = int(arm["stop"] in ("risk_limit", "halted_risk"))
    counts["stopped"] = int(arm["stop"] is not None)
    counts["after_cutoff"] = int(prev >= cutoff or any(f.at >= cutoff for f in fills))
    require(all(a.at <= b.at for a, b in zip(fills, fills[1:], strict=False)), "source_regression")
    return [f for f in fills if f.at < cutoff], counts
