"""Decode one bounded Rust journal epoch and join its orders to execution outcomes."""

from __future__ import annotations

import hashlib
import re
from bisect import bisect_left
from collections import Counter
from dataclasses import dataclass, field
from decimal import Decimal

if __package__:
    from .pair_basis_evidence import HEX64, amount, canonical, label, natural, require
else:
    from pair_basis_evidence import HEX64, amount, canonical, label, natural, require

LEGS = ("primary", "hedge")
ORDER = re.compile(r"(pb|pf)-([a-f0-9]{16})([a-f0-9]{4})([ph])([ehxpusf])([0-9a-f]{10})")
ZERO = Decimal(0)


def journal_event(row: dict) -> str:
    """Reject the Rust PAIR_BASIS_RECEIPT_CONFLICT marker before discarding any epoch."""
    event = row["event"]
    if event == "intent_accepted202":
        require(row.get("status") != "pair_basis_receipt_conflict_v1", "receipt_conflict")
    return event


def _fields(*values: str) -> bytes:
    encoded = [label(v).encode("utf-8") for v in values]
    return b"".join(len(b).to_bytes(8, "big") + b for b in encoded)


def identity(portfolio_id: str, slot: dict) -> tuple[str, str]:
    """The same role-ordered, length-prefixed fields as OrderIdentityScope::namespace."""
    require(all(re.fullmatch("[A-Za-z0-9_-]+", label(v)) for v in (portfolio_id, slot["pair_id"])))
    p, h = (slot[leg] for leg in LEGS)
    scope = _fields(
        "pair-basis-v1",
        "mainnet",
        "portfolio",
        portfolio_id,
        slot["pair_id"],
        p["venue"],
        p["market"],
        h["venue"],
        h["market"],
    )
    ns = hashlib.sha256(scope).digest()[:8]
    require(all(HEX64.fullmatch(leg["scope"]) for leg in (p, h)), "missing_scope")
    binding = hashlib.sha256(b"pair-session-v1" + ns + _fields(p["scope"], h["scope"])).hexdigest()
    return ns.hex(), f"{p['venue']}_{h['venue']}@v1-{binding}"


@dataclass
class Intent:
    pending: dict
    seq: int
    leg: str
    purpose: str
    side: int
    requested: Decimal
    reduce_only: bool
    oid: str | None = None
    accepted: bool = False
    terminal: dict | None = None
    filled: Decimal = ZERO
    price: Decimal | None = None
    source: str = "unknown"
    inventory: tuple[Decimal, Decimal] | None = None
    matched: bool = False
    single: bool = False

    def finish(self, row: dict) -> None:
        if row["event"] == "intent_cancelled_locally":
            require(self.oid is None and not self.accepted, "local_cancel_after_ack")
        else:
            self.filled = amount(row["filled_qty"])
            require(
                {
                    "filled": self.filled == self.requested,
                    "partial_fill": 0 < self.filled < self.requested,
                    "rejected": self.filled == 0,
                }.get(row["status"]),
                "invalid_terminal_quantity",
            )
            if row.get("avg_price") is not None:
                self.price = amount(row["avg_price"], positive=True)
                self.source = "direct"
        self.terminal = row


def _pending(row: dict, slot: dict, ns: str, epoch: int, emergency: bool) -> Intent:
    match = ORDER.fullmatch(label(row["client_id"]))
    if match is None:
        raise ValueError("malformed_identity")
    prefix, key, session, role, purpose, number = match.groups()
    seq = int(number, 16)
    require(
        ns == key and int(session, 16) == epoch and seq > 0 and (prefix == "pf") == emergency == (purpose == "f"),
        "wrong_order_binding",
    )
    leg = "primary" if role == "p" else "hedge"
    spec = slot[leg]
    kind, tif, scope, market = row["kind"].split(":", 3)
    require(
        row["venue"] == spec["venue"]
        and market == spec["market"]
        and scope == spec["scope"]
        and natural(row["market_id"], zero=True) == natural(spec["market_id"], zero=True) < 2**32
        and row["side"] in ("buy", "sell")
        and tif == ("post_only" if purpose == "p" else "ioc")
        and kind in ("reduce_only", "basis")
        and (purpose == "h" or (kind == "basis") == (purpose == "e")),
        "wrong_wire_binding",
    )
    amount(row["price"], positive=True)
    return Intent(
        row,
        seq,
        leg,
        purpose,
        1 if row["side"] == "buy" else -1,
        amount(row["qty"], positive=True),
        kind == "reduce_only",
    )


def read_journal(
    slot: dict,
    portfolio_id: str,
    start_ms: int,
    cutoff_ms: int,
    counts: Counter,
    gaps: set[str],
    *,
    emergency: bool = False,
) -> list[Intent]:
    ns, venue = identity(portfolio_id, slot)
    prefix = "flatten_" if emergency else ""
    epoch = natural(slot[prefix + "epoch"])
    rows = slot[prefix + "journal"]
    require(epoch <= 65_535 and isinstance(rows, list) and rows, "missing_epoch")
    start = rows[0]
    track = "pair_basis_flatten" if emergency else "track02_pair_basis_portfolio"
    require(
        start["event"] == "session_start"
        and natural(start["session_epoch"]) == epoch
        and (start["track"], start["venue"], start["symbol"]) == (track, venue, slot["pair_id"]),
        "wrong_epoch",
    )
    orders: dict[str, Intent] = {}
    seen: set[str] = set()
    started_ns = natural(start["journal_ns"])
    require(started_ns >= start_ms * 1_000_000)
    owner: dict[tuple[str, str], str] = {}
    last_seq = 0
    seen_seqs: set[int] = set()
    closed = False
    for row in rows:
        ns_time = natural(row["journal_ns"])
        require(started_ns // 1_000_000 <= ns_time // 1_000_000 <= cutoff_ms, "cross_session")
        record = canonical(row)
        if record in seen:
            counts["duplicate_rows"] += 1
            continue
        seen.add(record)
        require(not closed, "record_after_shutdown")
        if row is start:
            continue
        event = journal_event(row)
        if event in ("clean_shutdown", "shutdown_unverified"):
            require(natural(row["session_epoch"]) == epoch)
            closed = event == "clean_shutdown"
            if not closed:
                gaps.add("unverified_shutdown")
            continue
        if event == "recovery_reconciled":
            require(natural(row["recovered_epoch"]) == epoch)
            gaps.add("recovery_requires_separate_evidence")
            continue
        cid = row["client_id"]
        if event == "intent_pending_create":
            order = _pending(row, slot, ns, epoch, emergency)
            if emergency:
                # Emergency flatten dispatches primary (seq=1) and hedge (seq=2)
                # concurrently under tokio::join!, so seq=2 may journal first.
                require(cid not in orders and order.seq not in seen_seqs, "conflicting_order_sequence")
                seen_seqs.add(order.seq)
            else:
                require(cid not in orders and order.seq > last_seq, "conflicting_order_sequence")
                if order.seq > last_seq + 1:
                    counts["unused_sequence_numbers"] += order.seq - last_seq - 1
                last_seq = order.seq
            orders[cid] = order
            continue
        require(
            event in ("intent_terminal", "intent_accepted202", "intent_cancelled_locally") and cid in orders,
            "unmatched_record",
        )
        order = orders[cid]
        require(order.terminal is None and ns_time >= order.pending["journal_ns"], "contradictory_terminal")
        if row.get("order_id") is not None:
            oid = label(row["order_id"])
            require(order.oid in (oid, None), "conflicting_ack")
            require(owner.setdefault((order.leg, oid), cid) == cid, "order_id_reused")
            order.oid = oid
        if event == "intent_accepted202":
            order.accepted = True
        else:
            order.finish(row)
    if emergency and seen_seqs:
        unused = max(seen_seqs) - len(seen_seqs)
        if unused > 0:
            counts["unused_sequence_numbers"] += unused
    if closed:
        require(all(o.terminal for o in orders.values()), "false_clean_shutdown")
    return list(orders.values())


@dataclass
class Step:
    root: Intent
    children: list[Intent] = field(default_factory=list)

    def matches(self, row: dict) -> bool:
        root = self.root
        if "seq_start" in row and not (
            row["seq_start"] <= root.seq and (self.children[-1] if self.children else root).seq < row["seq_end"]
        ):
            return False
        end = self.children[-1] if self.children else root
        if end.inventory != (amount(row["inv_primary"]), amount(row["inv_hedge"])):
            return False
        if "kind" not in row:
            return (
                root.purpose == "x"
                and not self.children
                and row["leg"] == root.leg
                and amount(row["filled"]) == root.filled
            )
        if root.purpose not in "exp":
            return False
        entering = root.purpose == "e"
        orphan = sum((o.filled for o in self.children if o.purpose == "u"), ZERO)
        second = sum((o.filled for o in self.children if o.leg != root.leg), ZERO)
        return (
            (row["kind"], row["first_leg"]) == ("enter" if entering else "exit", root.leg)
            and row["first_leg_passive"] is (root.purpose == "p")
            and root.filled == amount(row["first_filled"])
            and second == amount(row["second_filled"])
            and orphan == amount(row["orphan_unwound"])
            and root.filled >= second + (orphan if entering else ZERO)
            and all(
                o.side == -root.side
                and (o.leg == root.leg) == (o.purpose == "u" and entering)
                and o.reduce_only == (not entering or o.purpose == "u")
                for o in self.children
            )
        )


def _cycle_avg(raw: object) -> Decimal | None:
    # tracing's ?Option<String> as well as typed JSON exports.
    if raw in (None, "None"):
        return None
    if isinstance(raw, str) and raw.startswith('Some("') and raw.endswith('")'):
        raw = raw[6:-2]
    return amount(raw, positive=True)


def _join_vwap(orders: list[Intent], raw: object, gaps: set[str]) -> None:
    price = _cycle_avg(raw)
    if price is None:
        return
    require(orders, "unmatched_vwap")
    if len(orders) == 1:
        order = orders[0]
        if order.price is None:
            order.price = price
            order.source = "cycle"
        else:
            require(order.price == price, "contradictory_price")
    elif any(o.price is None for o in orders):
        # A weighted average across slices is not evidence of each price/FX.
        gaps.add("slice_vwap_only")
    else:
        # Rust Decimal rounds per slice. Treat disagreement as incomplete
        # instead of inferring a missing fill or overwriting the ledger.
        qty = sum(o.filled for o in orders)
        cash = sum(o.filled * o.price for o in orders if o.price is not None)
        if abs(cash - price * qty) > Decimal("1e-24") * abs(cash):
            gaps.add("inconsistent_cycle")


def associate(orders: list[Intent], slot: dict, counts: Counter, gaps: set[str]) -> None:
    """Order-preserving matching. Only equal earliest/latest feasible indices are identifiable."""
    cycles = slot.get("cycles", [])
    require(isinstance(cycles, list))
    rows = []
    main = [o for o in orders if o.purpose not in "sf"]
    seq = [o.seq for o in main]
    last_decision = 0
    last_end = 1
    for row in cycles:
        require(row["pair_id"] == slot["pair_id"], "wrong_slot")
        if any(k in row for k in ("session_epoch", "seq_start", "seq_end", "decision_seq")):
            start, end = natural(row["seq_start"]), natural(row["seq_end"])
            decision = natural(row["decision_seq"])
            require(
                natural(row["session_epoch"]) == slot["epoch"]
                and start >= last_end
                and end > start
                and decision > last_decision,
                "mismatched_decision_key",
            )
            last_end, last_decision = end, decision
            # dispatch_cap_compliant_slices emits one SingleLegReduced for
            # all its x intents, including a first slice with zero fill.
            if "kind" not in row:
                before = bisect_left(seq, start)
                part = main[before : bisect_left(seq, end)]
                if not part:
                    # A pre-before_send local rejection on slice 0 allocates a
                    # sequence number without journaling IntentPendingCreate and
                    # emits SingleLegReduced with filled=0.
                    require(
                        end == start + 1 and row.get("leg") in LEGS and amount(row["filled"]) == ZERO,
                        "inconsistent_single_reduction",
                    )
                    prior = main[before - 1].inventory if before else (
                        amount(slot["primary"]["opening_qty"]), amount(slot["hedge"]["opening_qty"])
                    )
                    if prior != (amount(row["inv_primary"]), amount(row["inv_hedge"])):
                        gaps.add("inconsistent_single_reduction")
                    # A trailing hole is invisible to read_journal's inter-intent check.
                    counts["unlogged_reductions"] += 1
                    counts["single_leg_reductions"] += 1
                    continue
                require(
                    all(o.purpose == "x" and o.leg == row["leg"] and o.side == part[0].side for o in part)
                    and all(o.filled == o.requested for o in part[:-1])
                    and sum((o.filled for o in part), ZERO) == amount(row["filled"])
                    and part[-1].inventory == (amount(row["inv_primary"]), amount(row["inv_hedge"])),
                    "inconsistent_single_reduction",
                )
                for o in part:
                    o.single = True
                counts["single_leg_reductions"] += 1
                continue
        rows.append(row)
    steps: list[Step] = []
    for order in main:
        if order.purpose in "exp":
            steps.append(Step(order))
        elif order.purpose in "hu":
            require(steps and not steps[-1].root.single and steps[-1].root.filled > 0, "orphan_slice")
            steps[-1].children.append(order)
    steps = [s for s in steps if s.root.filled > 0 and not s.root.single]

    def locate(reverse: bool) -> list[int]:
        found = []
        cursor = len(steps) - 1 if reverse else 0
        for row in reversed(rows) if reverse else rows:
            while 0 <= cursor < len(steps) and not steps[cursor].matches(row):
                cursor += -1 if reverse else 1
            if cursor < 0 or cursor >= len(steps):
                return []
            found.append(cursor)
            cursor += -1 if reverse else 1
        return list(reversed(found)) if reverse else found

    first, last = locate(False), locate(True)
    if len(rows) != len(first) or len(first) != len(last):
        gaps.add("inconsistent_cycle")
        return
    for row, a, b in zip(rows, first, last, strict=True):
        if a != b:
            gaps.add("ambiguous_cycle")
            continue
        step = steps[a]
        if "kind" in row:
            _join_vwap([step.root], row.get("first_avg_px"), gaps)
            _join_vwap(
                [o for o in step.children if o.leg != step.root.leg and o.filled], row.get("second_avg_px"), gaps
            )
            counts["paired_steps"] += 1
            counts["entry_steps" if row["kind"] == "enter" else "exit_steps"] += 1
        else:
            counts["single_leg_reductions"] += 1
        for order in [step.root, *step.children]:
            order.matched = True
    if any(not step.root.matched for step in steps):
        gaps.add("missing_cycle")


def verify_routes(
    orders: list[Intent], slot: dict, counts: Counter, gaps: set[str], start_ms: int, end_ms: int
) -> None:
    """Validate optional E5 traces including empty sequence ranges and locally cancelled intents."""
    if "routes" not in slot:
        return
    seq = [o for o in orders if o.purpose not in "sf"]
    by_decision = {row["decision_seq"]: row for row in slot.get("cycles", []) if "kind" in row}
    cursor = 0
    last_decision, last_seq = 0, 1
    require(isinstance(slot["routes"], list))
    reduced = {r["decision_seq"] for r in slot.get("cycles", []) if "kind" not in r}
    for route in slot["routes"]:
        require(route["pair_id"] == slot["pair_id"] and natural(route["session_epoch"]) == slot["epoch"])
        decision = natural(route["decision_seq"])
        start, end = natural(route["seq_start"]), natural(route["seq_end"])
        require(decision > last_decision and last_seq <= start <= end and decision not in reduced)
        require(start_ms <= natural(route["decision_ms"]) <= end_ms)
        last_decision, last_seq = decision, end
        while cursor < len(seq) and seq[cursor].seq < start:
            if not seq[cursor].single:
                gaps.add("missing_route")
            cursor += 1
        seen = []
        while cursor < len(seq) and seq[cursor].seq < end:
            o = seq[cursor]
            require(not o.single, "overlapping_decision_scope")
            if not o.terminal or o.terminal["event"] != "intent_cancelled_locally":
                seen.append(o)
            cursor += 1
        actual = "none" if not seen else "post_only" if seen[0].purpose == "p" else "ioc"
        require(
            route["actual_route"] == actual and route["planned_route"] in ("none", "ioc", "post_only"),
            "route_disagreement",
        )
        if seen:
            first = seen[0]
            require(
                route["planned_route"] == actual
                and route["first_leg"] == first.leg
                and first.purpose in "exp"
                and route["kind"] == ("enter" if first.purpose == "e" else "exit")
                and all(o.purpose in "hu" for o in seen[1:]),
                "wrong_decision_scope",
            )
        else:
            counts["decisions_without_submission"] += 1
        if route["calendar"] == "unknown":
            counts["unknown_calendar_decisions"] += 1
        if route["outcome"] == "executed":
            cycle = by_decision.pop(decision, None)
            if cycle is None:
                gaps.add("missing_cycle")
            else:
                require(
                    seen and all(cycle[key] == route[key] for key in ("seq_start", "seq_end", "first_leg", "kind")),
                    "cycle_route_mismatch",
                )
        counts["route_decisions"] += 1
    if by_decision or any(not o.single for o in seq[cursor:]):
        gaps.add("missing_route")
