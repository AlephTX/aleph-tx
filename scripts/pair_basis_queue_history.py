"""Offline reconciliation of historical HL maker outcomes on one caller-bound account.

Inputs are complete local (intent, resting receipt, terminal) triples for
either positive maker exits or zero-fill cancellations, unaggregated userFillsByTime,
and orderStatus responses or paired historicalOrders events. Archives may
overlap but must not be spliced. Positive fills may include native public prints. Validate
account, scope, pagination, source independence and file identity externally.
No network, discovery, journal updates, queue scoring or release decisions.
"""

from __future__ import annotations

import hashlib
import re
from bisect import bisect_left, bisect_right
from collections import defaultdict
from fractions import Fraction
from typing import Any

if __package__:
    from . import pair_basis_queue_calibration as qc
else:
    import pair_basis_queue_calibration as qc


def _require(ok):
    if not ok:
        raise ValueError("inconsistent_history")


def _amount(value):
    _require(type(value) is str)
    return Fraction(qc._decimal(value))


def _local(triple, account_scope, *, zero=False):
    intent, ack, terminal = triple
    _require([r["event"] for r in triple] == ["intent_pending_create", "intent_accepted202", "intent_terminal"])
    cid = intent["client_id"]
    match = qc._ID.fullmatch(cid)
    _require(match and qc._route(intent, qc._int(int(match[1], 16))) == "post_only_exit")
    _require(intent["venue"] in ("hyperliquid", "trade_xyz", "entropy"))
    _require(ack["client_id"] == terminal["client_id"] == cid and ack["status"] == "resting")
    http = ack.get("http_status")
    _require(http is None or (type(http) is int and 200 <= http < 300))
    raw = ack["order_id"]
    _require(re.fullmatch("[1-9][0-9]{0,19}", raw) and raw == terminal["order_id"])
    oid = qc._int(int(raw))
    start, admitted, end = (qc._int(r["journal_ns"]) for r in triple)
    _require(start <= admitted <= end)
    qty, price = _amount(intent["qty"]), _amount(intent["price"])
    filled = _amount(terminal["filled_qty"])
    if zero:
        # The journal uses "rejected" for a zero final quantity even after
        # admission. Only the venue can prove that a resting order was canceled.
        _require(qty > 0 and filled == 0 and terminal["status"] == "rejected" and terminal.get("avg_price") is None)
    else:
        _require(0 < filled <= qty and terminal["status"] == ("filled" if filled == qty else "partial_fill"))
        if terminal.get("avg_price") is not None:
            _require(_amount(terminal["avg_price"]) == price)
    wire = "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32]
    _, _, scope, market = intent["kind"].split(":", 3)
    _require(scope == account_scope)
    _require(re.fullmatch(r"(xyz|io):[A-Za-z0-9_.-]{1,40}", market))
    _require(intent["venue"] in ("hyperliquid", "trade_xyz" if market.startswith("xyz:") else "entropy"))
    return oid, wire, market, "B" if intent["side"] == "buy" else "A", qty, price, filled, start, end


def _identity(row, oid, wire, market, side):
    _require(qc._int(row["oid"]) == oid and row["cloid"] == wire and row["coin"] == market and row["side"] == side)


def _execution(row):
    # Reject explicit contradictions before any history-only projection.
    _require(row.get("liquidation") is None and row.get("twapId") is None)
    _require(row.get("reduceOnly", True) is True and row.get("tif", "Alo") in ("Alo", "ALO"))
    _require(row.get("orderType", "Limit") == "Limit" and row.get("crossed", False) is False)
    _require(row.get("children", []) == [] and row.get("triggerCondition", "N/A") == "N/A")
    _require(_amount(row.get("triggerPx", "0")) == 0)
    _require(row.get("isTrigger", False) is False and row.get("isPositionTpsl", False) is False)


def _close_position(row, size):
    """Unsigned inventory before a reduction. Require both fields to count it."""
    short = row["side"] == "B"
    direction = "Close Short" if short else "Close Long"
    _require(row.get("dir", direction) == direction)
    if "startPosition" not in row:
        return None
    position = row["startPosition"]
    _require(type(position) is str and position.startswith("-") == short)
    magnitude = _amount(position.removeprefix("-"))
    _require(magnitude >= size)
    return magnitude if "dir" in row else None


def _continuous(rows, market_times):
    # History can be returned newest first. Do not order tied timestamps by
    # trade ID or position to manufacture a sequence. A gap can reflect an
    # intervening trade, so withhold this count without discarding fill truth.
    ordered = sorted(rows, key=lambda x: x[0])
    first = bisect_left(market_times, ordered[0][0])
    last = bisect_right(market_times, ordered[-1][0])
    if last - first != len(rows):
        return False
    prior = None
    for stamp, before, qty in ordered:
        if before is None or (prior and (stamp == prior[0] or before != prior[1])):
            return False
        prior = (stamp, before - qty)
    return True


def _public_index(trades: Any):
    if trades is None:
        return {}
    _require(type(trades) is list and len(trades) <= 100_000)
    trades_list: list[Any] = trades
    result = {}
    for row in trades_list:
        key = row["coin"], qc._int(row["tid"])
        _require(type(key[0]) is str and key[0] and key not in result)
        _require(row["side"] in ("B", "A") and "oid" not in row and "cloid" not in row)
        result[key] = row
    return result


def _public_match(trade, fill):
    if trade is None:
        return False
    _require(trade["side"] != fill["side"] and qc._int(trade["time"]) == fill["time"])
    _require(_amount(trade["px"]) == _amount(fill["px"]) and _amount(trade["sz"]) == _amount(fill["sz"]))
    for row in (trade, fill):
        if "hash" in row:
            _require(re.fullmatch("0x[0-9a-f]{64}", row["hash"]) and int(row["hash"], 16) > 0)
    if "hash" not in fill or "hash" not in trade:
        return False
    _require(trade["hash"] == fill["hash"])
    return True


def _terminal(replies: Any, order: Any):
    """Allow an explicit unknown response. Never use one to infer a cancellation."""
    oid, wire, market, side, qty, price, filled, _, _ = order
    _require(type(replies) is list and 1 <= len(replies) <= 2)
    replies_list: list[Any] = replies
    confirmed = None
    for reply in replies_list:
        if reply == {"status": "unknownOid"}:
            continue
        _require(reply.keys() == {"status", "order"} and reply["status"] == "order")
        event = reply["order"]
        _require(event.keys() == {"status", "statusTimestamp", "order"})
        row = event["order"]
        _require("status" not in row and "statusTimestamp" not in row)
        for layer in (event, row):
            _execution(layer)
            _require("dir" not in layer and "startPosition" not in layer)
        _identity(row, oid, wire, market, side)
        _require(row["reduceOnly"] is True and row["tif"] == "Alo")
        _require(_amount(row["origSz"]) == qty and _amount(row["limitPx"]) == price)
        _require(_amount(row["sz"]) == qty - filled)
        _require(event["status"] == ("filled" if filled == qty else "canceled"))
        opened, closed = qc._int(row["timestamp"]), qc._int(event["statusTimestamp"])
        _require(opened <= closed)
        _require(confirmed is None or confirmed == (opened, closed))
        confirmed = (opened, closed)
    return confirmed


def _status(confirmed, order, times):
    if confirmed is None:
        return False, False
    _, _, _, _, qty, _, filled, start, end = order
    opened, closed = confirmed
    _require(opened <= min(times) <= max(times) <= closed)
    # Mirror the necessary source-time conditions in queue_join. Even a
    # compatible interval says nothing about receipt time or book coverage.
    aligned = start % 1_000_000 == end % 1_000_000 == 0
    ordered = start // 1_000_000 < opened < min(times) <= closed <= end // 1_000_000
    final_fill = max(times) == closed if filled == qty else max(times) < closed
    return True, aligned and ordered and final_fill


def _blocked():
    return dict(
        status="UNVERIFIED",
        fitted=False,
        scorable=False,
        coverage_verified=False,
        e4_credit=False,
        live_authorized=False,
    )


def _local_orders(triples, fills, account_scope, *, zero):
    _require(type(triples) is list and 0 < len(triples) <= 10_000)
    _require(type(fills) is list and len(fills) <= 10_000)
    _require(re.fullmatch("[0-9a-f]{64}", account_scope) and int(account_scope, 16))
    orders = [_local(t, account_scope, zero=zero) for t in triples]
    ids = {o[0] for o in orders}
    wires = {o[1] for o in orders}
    _require(len(ids) == len(wires) == len(orders))
    return orders, ids, wires


def _inputs(triples, fills, responses, account_scope, *, zero):
    orders, ids, wires = _local_orders(triples, fills, account_scope, zero=zero)
    _require(type(responses) is dict and all(type(k) is int for k in responses) and responses.keys() == ids)
    return orders, ids, wires


def _zero_report(orders, ids, wires, fills, intervals, horizon_ms):
    for row in fills:
        _require(qc._int(row["oid"]) not in ids)
        wire = row.get("cloid")
        if wire is not None:
            _require(re.fullmatch("0x[0-9a-f]{32}", wire.lower()) and wire.lower() not in wires)
    confirmed = compatible = beyond = 0
    for order in orders:
        oid, _, _, _, _, _, _, start, end = order
        interval = intervals.get(oid)
        if interval is None:
            continue
        opened, closed = interval
        confirmed += 1
        if start % 1_000_000 or end % 1_000_000:
            continue
        if start // 1_000_000 < opened < closed <= end // 1_000_000:
            compatible += 1
            beyond += int(closed - opened > horizon_ms)
    return dict(
        _blocked(),
        status="HISTORICAL_ZERO_ONLY" if compatible == len(orders) else "INCOMPLETE",
        zero_orders=len(orders),
        cancellations_matched=confirmed,
        terminal_unknown=len(orders) - confirmed,
        compatible_clock_intervals=compatible,
        resting_beyond_horizon=beyond,
    )


def review_hl_zero_cancels(triples, fills, responses, *, account_scope, horizon_ms=1000):
    """Check resting zero-fill controls. An empty fill list alone proves nothing."""
    blocked = _blocked()
    try:
        qc._int(horizon_ms)
        orders, ids, wires = _inputs(triples, fills, responses, account_scope, zero=True)
        intervals = {order[0]: _terminal(responses[order[0]], order) for order in orders}
        return _zero_report(orders, ids, wires, fills, intervals, horizon_ms)
    except (ValueError, TypeError, KeyError, IndexError, ArithmeticError, AttributeError):
        return blocked


_HISTORY_FIELDS = frozenset(
    "oid cloid coin side origSz limitPx sz timestamp tif reduceOnly orderType "
    "triggerCondition isTrigger triggerPx children isPositionTpsl".split()
)


def _history_pairs(orders: Any, ids: Any, wires: Any, historical_orders: Any, *, observed: Any = None):
    """Match native events within one archive. Missing either side supplies no interval."""
    _require(type(historical_orders) is list and len(historical_orders) <= 10_000)
    history_list: list[Any] = historical_orders
    targets = {order[0]: order for order in orders}
    events = defaultdict(dict)
    for event in history_list:
        _require(event.keys() == {"order", "status", "statusTimestamp"})
        row = event["order"]
        _require(row.keys() <= _HISTORY_FIELDS)
        oid = qc._int(row["oid"])
        wire = row.get("cloid")
        if wire is not None:
            _require(re.fullmatch("0x[0-9a-f]{32}", wire.lower()))
        if oid not in ids:
            _require(wire is None or wire.lower() not in wires)
            continue
        _, expected, market, side, qty, price, filled, _, _ = targets[oid]
        _identity(row, oid, expected, market, side)
        _execution(row)
        _require(row["reduceOnly"] is True and row["tif"] == "Alo")
        _require(_amount(row["origSz"]) == qty and _amount(row["limitPx"]) == price)
        opened, stamp = qc._int(row["timestamp"]), qc._int(event["statusTimestamp"])
        phase = event["status"]
        final = "filled" if qty == filled else "canceled"
        _require(phase in ("open", final) and phase not in events[oid])
        if phase == "open":
            _require(stamp == opened)
        else:
            # A positive execution can have both venue events and every
            # private fill in the same millisecond. _status checks containment
            # and withholds clock compatibility. Zero controls stay strict.
            _require(stamp > opened or (filled > 0 and stamp == opened))
        _require(_amount(row["sz"]) == (qty if phase == "open" else qty - filled))
        events[oid][phase] = event
        if observed is not None:
            # Keep single events as vetoes. Only the local events map is
            # allowed to establish a complete pair, never this shared map.
            facts = observed.setdefault(oid, {})
            _require(facts.setdefault(phase, event) == event)
            for prior in facts.values():
                other = prior["order"]
                _require(other == row or (filled and dict(other, sz=row["sz"]) == row))
    intervals = {}
    for oid, group in events.items():
        if len(group) == 2:
            start = group["open"]
            end = group["filled"] if "filled" in group else group["canceled"]
            initial, final_row = start["order"], end["order"]
            # An actual execution is the only reason to accept a size change.
            if targets[oid][6]:
                initial = dict(initial, sz=final_row["sz"])
            _require(initial == final_row)
            intervals[oid] = (start["statusTimestamp"], end["statusTimestamp"])
    return intervals


def review_hl_zero_history(triples, fills, historical_orders, *, account_scope, horizon_ms=1000):
    """Require both historicalOrders events. A snapshot or a missing row cannot replace either event."""
    try:
        qc._int(horizon_ms)
        orders, ids, wires = _local_orders(triples, fills, account_scope, zero=True)
        intervals = _history_pairs(orders, ids, wires, historical_orders)
        return _zero_report(orders, ids, wires, fills, intervals, horizon_ms)
    except (ValueError, TypeError, KeyError, IndexError, ArithmeticError, AttributeError):
        return _blocked()


def review_hl_history(triples, fills, responses, *, account_scope, public_trades=None):
    """Count exact, positive matches only. Return no quantities, times or identifiers."""
    return _positive(triples, fills, responses, account_scope, public_trades, archive=False)


def review_hl_fill_history(triples, fills, historical_orders, *, account_scope, public_trades=None):
    """Independently check positive exits using historicalOrders plus unaggregated fills."""
    return _positive(triples, fills, historical_orders, account_scope, public_trades, archive=True)


def _positive(triples, fills, responses, account_scope, public_trades, *, archive):
    blocked = _blocked()
    try:
        if archive:
            orders, ids, wires = _local_orders(triples, fills, account_scope, zero=False)
            intervals = _history_pairs(orders, ids, wires, responses)
        else:
            orders, ids, wires = _inputs(triples, fills, responses, account_scope, zero=False)
            intervals = {order[0]: _terminal(responses[order[0]], order) for order in orders}
        return _positive_report(orders, ids, wires, fills, intervals, public_trades)
    except (ValueError, TypeError, KeyError, IndexError, ArithmeticError, AttributeError):
        return blocked


def _positive_report(orders, ids, wires, fills, intervals, public_trades, *, observed=None):
    blocked = _blocked()
    _require(fills)
    groups = defaultdict(list)
    market_times = {order[2]: [] for order in orders}
    other_ids = set()
    for row in fills:
        oid = qc._int(row["oid"])
        market = row.get("coin")
        if market in market_times:
            market_times[market].append(qc._int(row["time"]))
            if oid not in ids:
                other_ids.add((market, qc._int(row["tid"])))
        client = row.get("cloid")
        if client is not None:
            _require(re.fullmatch("0x[0-9a-f]{32}", client.lower()))
        if oid in ids or (client is not None and client.lower() in wires):
            _require(oid in ids)
            groups[oid].append(row)
    for stamps in market_times.values():
        stamps.sort()
    prints = _public_index(public_trades)
    seen = set()
    full = confirmed = canceled = clock_fit = tied = 0
    reductions = continuous = clock_close = 0
    public_fragments = public_orders = combined = 0
    price_time_candidates = candidate_orders = 0
    for order in orders:
        oid, wire, market, side, qty, price, filled, _, _ = order
        total = Fraction()
        times = []
        positions = []
        matches = candidates = 0
        for row in groups[oid]:
            _identity(row, oid, wire, market, side)
            identity = market, qc._int(row["tid"])
            _execution(row)
            _require(identity not in seen and identity not in other_ids and row["crossed"] is False)
            seen.add(identity)
            size = _amount(row["sz"])
            _require(size > 0 and _amount(row["px"]) == price)
            total += size
            times.append(qc._int(row["time"]))
            position = _close_position(row, size)
            reductions += int(position is not None)
            positions.append((times[-1], position, size))
            trade = prints.get(identity)
            matches += int(_public_match(trade, row))
            # perp-capture drops transaction hashes for privacy. Keep
            # exact native trade candidates apart from hash matches.
            candidates += int(trade is not None)
        _require(total == filled)
        if observed:
            for event in observed.get(oid, {}).values():
                _require(event["order"]["timestamp"] <= min(times))
                if event["status"] != "open":
                    _require(max(times) <= event["statusTimestamp"])
        interval = intervals.get(oid)
        terminal, compatible = _status(interval, order, times)
        tied += int(interval is not None and interval[0] == interval[1])
        closed = _continuous(positions, market_times[market])
        continuous += int(closed)
        clock_close += int(closed and compatible)
        price_time_candidates += candidates
        candidate_orders += int(candidates == len(times))
        public_fragments += matches
        public_orders += int(matches == len(times))
        combined += int(closed and compatible and matches == len(times))
        full += int(qty == filled)
        confirmed += int(terminal)
        canceled += int(terminal and qty > filled)
        clock_fit += int(compatible)
    return dict(
        blocked,
        status="HISTORICAL_MATCH_ONLY",
        matched_orders=len(orders),
        matched_fragments=len(seen),
        full=full,
        partial=len(orders) - full,
        terminal_matches=confirmed,
        same_ms_terminals=tied,
        cancellations_matched=canceled,
        terminal_unknown=len(orders) - confirmed,
        compatible_clock_intervals=clock_fit,
        close_consistent_fragments=reductions,
        close_consistent_orders=continuous,
        clock_and_close_orders=clock_close,
        public_candidate_fragments=price_time_candidates,
        public_candidate_orders=candidate_orders,
        public_matched_fragments=public_fragments,
        public_matched_orders=public_orders,
        clock_close_and_print_orders=combined,
    )


def review_hl_archives(
    triples, fills, archives, responses, *, account_scope, zero=False, horizon_ms=1000, public_trades=None
):
    """Reconcile overlapping account-bound archives and sparse independent lookups.

    Each element of archives is one complete historicalOrders result set.
    Index the subset actually queried by integer order ID in responses. A
    missing key means unqueried, an explicit unknownOid means no evidence.
    Validate custody, account, completeness and pagination before this call.
    Single historical events can invalidate a match but never complete one.
    """
    try:
        _require(type(zero) is bool and (not zero or public_trades is None))
        _require(type(archives) is list and 1 <= len(archives) <= 100)
        orders, ids, wires = _local_orders(triples, fills, account_scope, zero=zero)
        _require(type(responses) is dict and all(type(k) is int for k in responses) and responses.keys() <= ids)
        responses_map: dict[int, list[Any]] = responses
        observed = {}
        archived = {}
        for rows in archives:
            paired = _history_pairs(orders, ids, wires, rows, observed=observed)
            for oid, pair in paired.items():
                _require(archived.setdefault(oid, pair) == pair)

        looked_up = {}
        for order in orders:
            oid = order[0]
            if oid not in responses_map:
                continue
            interval = _terminal(responses_map[oid], order)
            if interval is None:
                continue
            for reply in responses_map[oid]:
                if reply["status"] == "order":
                    _require(reply["order"]["order"].keys() <= _HISTORY_FIELDS)
            opened, closed = interval
            for event in observed.get(oid, {}).values():
                _require(event["order"]["timestamp"] == opened)
                _require(event["status"] == "open" or event["statusTimestamp"] == closed)
            looked_up[oid] = interval

        # Each interval is complete within at least one input. An overlapping
        # order only contributes once. Never add per-source aggregate counts.
        intervals = archived | looked_up
        if zero:
            qc._int(horizon_ms)
            report = _zero_report(orders, ids, wires, fills, intervals, horizon_ms)
        else:
            report = _positive_report(orders, ids, wires, fills, intervals, public_trades, observed=observed)
        return dict(
            report,
            archive_only=len(archived.keys() - looked_up.keys()),
            lookup_only=len(looked_up.keys() - archived.keys()),
            both_sources=len(looked_up.keys() & archived.keys()),
            archive_fragments_only=len(observed.keys() - intervals.keys()),
            not_queried=len(ids - responses.keys()),
        )
    except (ValueError, TypeError, KeyError, IndexError, ArithmeticError, AttributeError):
        return _blocked()
