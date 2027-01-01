"""Independent in-memory shutdown quantities from the last portfolio journal sessions.

The caller supplies trusted configuration order and journal lines. No discovery
or output of identifiers. Journal wall clocks do not identify AE41 attempts.
"""

from __future__ import annotations

import hashlib
import json
import math
import re
from fractions import Fraction

if __package__:
    from .pair_basis_evidence import HEX64, _unique, label, natural, require
    from .pair_basis_journal import LEGS, ORDER, _fields, _pending, identity, journal_event
    from .pair_basis_stop_capacity import SLOTS
else:
    from pair_basis_evidence import HEX64, _unique, label, natural, require
    from pair_basis_journal import LEGS, ORDER, _fields, _pending, identity, journal_event
    from pair_basis_stop_capacity import SLOTS


def _last_session(lines):
    rows = []
    epoch = 0
    unresolved = set()
    closed = False
    for raw in lines:
        row = raw if isinstance(raw, dict) else json.loads(raw, object_pairs_hook=_unique)
        require(isinstance(row, dict))
        event = journal_event(row)
        if event == "session_start":
            next_epoch = natural(row["session_epoch"])
            require(epoch < next_epoch <= 65535 and (not epoch or closed) and not unresolved)
            epoch = next_epoch
            rows = []
            closed = False
        else:
            require(epoch and not closed)
            if event in ("intent_pending_create", "intent_accepted202"):
                unresolved.add(label(row["client_id"]))
            elif event in ("intent_terminal", "intent_cancelled_locally"):
                unresolved.discard(label(row["client_id"]))
            elif event == "clean_shutdown":
                require(natural(row["session_epoch"]) == epoch and not unresolved)
                closed = True
            elif event == "shutdown_unverified":
                require(natural(row["session_epoch"]) == epoch)
            elif event == "recovery_reconciled":
                # A past recovery can precede a new session. It cannot stand
                # in for the clean_shutdown required for this stop.
                require(natural(row["recovered_epoch"]) == epoch and isinstance(row["resolved_client_ids"], list))
                unresolved.difference_update(label(cid) for cid in row["resolved_client_ids"])
                closed = not unresolved
            else:
                raise ValueError("unknown_event")
        rows.append(row)
    require(closed and rows[-1]["event"] == "clean_shutdown")
    return rows, epoch


def _session(symbol, rows, epoch):
    header = rows[0]
    require(header["symbol"] == symbol and header["track"] == "track02_pair_basis_portfolio")
    slot = {"pair_id": symbol}
    namespace = None
    pending, seen, owners, shutdown = {}, set(), {}, []
    sides = {}
    seq = 0
    started = natural(header["journal_ns"]) // 1_000_000
    finished = natural(rows[-1]["journal_ns"]) // 1_000_000
    last_stop_ms = started
    for row in rows[1:-1]:
        ms = natural(row["journal_ns"]) // 1_000_000
        require(started <= ms <= finished)
        event = row["event"]
        cid = label(row["client_id"])
        if event == "intent_pending_create":
            match = ORDER.fullmatch(cid)
            if match is None:
                raise ValueError("invalid_identity")
            require(cid not in seen)
            seen.add(cid)
            _, key, _, role, purpose, _ = match.groups()
            namespace = namespace or key
            leg = "primary" if role == "p" else "hedge"
            _, _, scope, market = row["kind"].split(":", 3)
            require(HEX64.fullmatch(scope))
            slot.setdefault(
                leg,
                dict(
                    venue=label(row["venue"]),
                    market=label(market),
                    scope=scope,
                    market_id=row["market_id"],
                ),
            )
            intent = _pending(row, slot, namespace, epoch, False)
            require(intent.seq > seq)
            seq = intent.seq
            if purpose == "s":
                require(not pending and intent.reduce_only)
                require(sides.setdefault(leg, intent.side) == intent.side)
                shutdown.append(intent)
            else:
                require(not shutdown)
            pending[cid] = intent
        else:
            require(cid in pending)
            intent = pending[cid]
            require(row["journal_ns"] >= intent.pending["journal_ns"])
            if row.get("order_id") is not None:
                oid = label(row["order_id"])
                require(intent.oid in (None, oid) and owners.setdefault((intent.leg, oid), cid) == cid)
                intent.oid = oid
            if event == "intent_accepted202":
                require(not intent.accepted and intent.oid and row["status"] in ("resting", "uncertain"))
                require(row["status"] != "resting" or intent.purpose == "p")
                intent.accepted = True
            else:
                require(event == "intent_terminal" or (intent.purpose != "s" and event == "intent_cancelled_locally"))
                if intent.accepted and intent.purpose == "s":
                    require(row.get("order_id") == intent.oid)
                intent.finish(row)
                del pending[cid]
        if shutdown:
            require(ms >= last_stop_ms)
            last_stop_ms = ms
    require(not pending and {o.leg for o in shutdown} == set(LEGS) and shutdown[0].leg == "primary")
    if namespace is None:
        raise ValueError("missing_namespace")
    scopes = _fields(*(slot[k]["scope"] for k in LEGS))
    binding = hashlib.sha256(b"pair-session-v1" + bytes.fromhex(namespace) + scopes).hexdigest()
    require(header["venue"] == f"{slot['primary']['venue']}_{slot['hedge']['venue']}@v1-{binding}")
    return slot, namespace, shutdown, started, finished


def _check_config(portfolio, idx, slot, namespace, header):
    expected = portfolio["pairs"][idx]
    require(expected["pair_id"].strip() == slot["pair_id"])
    for leg in LEGS:
        venue = expected.get(leg + "_venue", portfolio["base"][leg]["venue"])
        require(slot[leg]["venue"] == venue and slot[leg]["market"] == expected[leg + "_market"].strip())
    require(identity(portfolio["portfolio_id"].strip(), slot) == (namespace, header["venue"]))


def _parts(idx, orders):
    # A single integer lattice for ALL retries on one slot/leg. Reducing
    # each order separately would discard the relative size of later slices.
    units = {}
    for leg in LEGS:
        values = [Fraction(v) for o in orders if o.leg == leg for v in (o.requested, o.filled)]
        denominator = math.lcm(*(v.denominator for v in values))
        units[leg] = Fraction(math.gcd(*(int(v * denominator) for v in values)), denominator)
    for order in orders:
        requested = int(Fraction(order.requested) / units[order.leg])
        filled = int(Fraction(order.filled) / units[order.leg])
        yield dict(
            slot=idx,
            leg=order.leg,
            requested_parts=natural(requested),
            filled_parts=natural(filled, zero=True),
        )


def journal_proof(slots, *, portfolio=None):
    """Consume (expected pair_id, iterable of lines) in unmodified portfolio order.

    A trusted parsed portfolio is necessary for independent namespace binding.
    Symbol-only checks are diagnostic and never sufficient for chain matching.
    """
    try:
        if portfolio is not None:
            require(isinstance(portfolio["pairs"], list) and len(portfolio["pairs"]) == len(SLOTS))
        symbols, namespaces, orders = set(), set(), []
        latest_start, earliest_finish = 0, 2**64
        first_stop, last_stop = 2**64, 0
        for idx, (symbol, lines) in enumerate(slots):
            require(idx in SLOTS and re.fullmatch(r"[A-Za-z0-9_-]+", symbol) and symbol not in symbols)
            rows, epoch = _last_session(lines)
            slot, namespace, shutdown, start, finish = _session(symbol, rows, epoch)
            require(namespace not in namespaces)
            if portfolio is not None:
                _check_config(portfolio, idx, slot, namespace, rows[0])
            symbols.add(symbol)
            namespaces.add(namespace)
            latest_start, earliest_finish = max(latest_start, start), min(earliest_finish, finish)
            first_stop = min(first_stop, shutdown[0].pending["journal_ns"] // 1_000_000)
            last_stop = max(last_stop, shutdown[-1].terminal["journal_ns"] // 1_000_000)
            orders.extend(_parts(idx, shutdown))
        # start_sessions completes all slots before any dispatch. The common
        # final sweep starts after every shutdown order has been resolved.
        require(len(symbols) == len(SLOTS) and latest_start <= first_stop <= last_stop <= earliest_finish)
        return dict(
            schema="pair_basis_e4_journal_v1",
            config_verified=portfolio is not None,
            clean_slots=len(symbols),
            orders=orders,
        )
    except (ValueError, TypeError, LookupError, AttributeError, ArithmeticError, RecursionError, OSError):
        raise ValueError("invalid_e4_journal") from None
