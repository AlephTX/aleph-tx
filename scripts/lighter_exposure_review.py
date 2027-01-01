"""Read-only consistency check for one Lighter Core perpetual position.

Inputs are already decoded, scoped API responses in memory. This module has no
network, storage, credential, signing, or strategy-assignment capability. Its
output is deliberately limited to aggregate checks. Never log the input.

The caller must bind requests to the account, market and latest page and
check freshness. Row order and explicit scope conflicts are checked here.
Quantity, cost and cutoff diagnostics describe the supplied execution suffix
back to the last flat position. They cannot prove the feed was complete.
Entry quote comparisons use absolute notionals throughout.
"""

from __future__ import annotations

import re
from fractions import Fraction
from typing import Any

_ZERO = Fraction(0)


def _need(value):
    if not value:
        raise ValueError


def _uint(value):
    _need(type(value) is int and 0 <= value < 2**64)
    return value


def _flag(value):
    _need(type(value) is bool)
    return value


def _amount(value):
    _need(isinstance(value, str) and re.fullmatch(r"-?[0-9]{1,40}(?:\.[0-9]{1,24})?", value))
    return Fraction(value)


def _rows(payload, name) -> list[dict[str, Any]]:
    _need(type(payload) is dict and _uint(payload["code"]) == 200)
    return _records(payload[name])


def _records(rows) -> list[dict[str, Any]]:
    _need(type(rows) is list and len(rows) <= 4096 and all(type(row) is dict for row in rows))
    return rows


def _scope(payload, account, market):
    for key, expected in (
        ("account_index", account),
        ("owner_account_index", account),
        ("market_id", market),
        ("market_index", market),
    ):
        if key in payload:
            _need(_uint(payload[key]) == expected)


def _check_empty(payload):
    _need(not _rows(payload, "orders"))
    _empty_metadata(payload)


def _empty_metadata(payload):
    for key in ("next_cursor", "cursor"):
        _need(payload.get(key) in (None, ""))
    for key in ("has_more", "has_next_page"):
        if key in payload:
            _need(not _flag(payload[key]))
    for key in (
        "total",
        "count",
        "total_orders",
        "order_count",
        "total_order_count",
        "total_isolated_order_count",
        "open_order_count",
        "pending_order_count",
        "position_tied_order_count",
    ):
        if key in payload:
            _need(_uint(payload[key]) == 0)


def _state(payload, account):
    (row,) = _rows(payload, "accounts")
    _need(_uint(row["account_index"]) == _uint(row["index"]) == account)
    stamp = _uint(row["transaction_time"])
    _need(stamp > 0)
    idle = all(_uint(row[k]) == 0 for k in ("total_order_count", "total_isolated_order_count", "pending_order_count"))
    seen, active = set(), []
    for p in _records(row["positions"]):
        key = _uint(p["market_id"])
        _need(key not in seen)
        seen.add(key)
        idle &= all(_uint(p[k]) == 0 for k in ("open_order_count", "pending_order_count", "position_tied_order_count"))
        size = _amount(p["position"])
        _need(size >= 0)
        if size:
            _need(type(p["sign"]) is int and p["sign"] in (-1, 1))
            avg = _amount(p["avg_entry_price"])
            _need(avg > 0 and isinstance(p["symbol"], str) and p["symbol"].strip())
            active.append((key, p["symbol"], size * p["sign"], avg))
    (position,) = active
    return position, stamp, idle


def review_order_snapshots(*, account, before, ws_first, active, market_active, ws_last, after, elapsed_ms):
    """Check a bounded Core incident sample with a single nonzero perpetual position.

    The collector must authenticate the two independent subscriptions, bind
    request scopes, check HTTP dates, reject duplicate keys and time the
    complete bracket on one monotonic clock. Empty samples say nothing about
    other accounts, pending local intents or events between observations.
    """
    blocked = dict(empty_at_samples=False, continuous_coverage=False, provenance_verified=False, live_authorized=False)
    try:
        _need(_uint(account) > 0 and 0 < _uint(elapsed_ms) <= 20_000)
        initial = _state(before, account)
        _need(initial == _state(after, account) and initial[-1])
        market = initial[0][0]
        for payload in (before, ws_first, active, ws_last, after, market_active):
            _need(type(payload) is dict)
            _scope(payload, account, market)
            if payload is not market_active:
                _need("market_id" not in payload and "market_index" not in payload)
            for key in ("error", "errors", "partial", "truncated", "next_page"):
                _need(key not in payload)
            if "chain_id" in payload:
                _need(_uint(payload["chain_id"]) == 304)
        for payload in (active, market_active):
            _check_empty(payload)
        for frame in (ws_first, ws_last):
            _need(frame["type"] == "subscribed/account_all_orders")
            _need(frame["channel"] in (f"account_all_orders:{account}", f"account_all_orders/{account}"))
            _need(type(frame["orders"]) is dict and not frame["orders"])
            _empty_metadata(frame)
            _need(_uint(frame.get("code", 200)) == 200)
        _need(ws_first is not ws_last and active is not market_active and before is not after)
        if "transaction_time" in ws_first or "transaction_time" in ws_last:
            _need(_uint(ws_first["transaction_time"]) <= _uint(ws_last["transaction_time"]))
        return dict(blocked, status="diagnostic_only", empty_at_samples=True)
    except (ValueError, ArithmeticError, TypeError, LookupError, AttributeError):
        return dict(blocked, status="unverified")


def _replay(account, market, position, avg, trades, orders, cutoff, tick, lot):
    """Walk backwards to the most recent zero. Each fill binds the owner's side."""
    prior = None
    needed = position
    seen = set()
    quote_signs = {}
    totals = {}
    path = []
    older_fills = {}
    for f in trades:
        _need(_uint(f["market_id"]) == market)
        trade = _uint(f["trade_id"])
        stamp = (_uint(f["timestamp"]), trade)
        _need(10**12 <= stamp[0] < 10**13 and trade > 0 and trade not in seen and (prior is None or stamp < prior))
        seen.add(trade)
        prior = stamp
        ask = _uint(f["ask_account_id"]) == account
        _need(ask != (_uint(f["bid_account_id"]) == account))
        role = "maker" if ask == _flag(f["is_maker_ask"]) else "taker"
        oid = _uint(f["ask_id" if ask else "bid_id"])
        _need(oid > 0)
        size, price = _amount(f["size"]), _amount(f["price"])
        _need(size > 0 and price > 0 and size % lot == 0 and price % tick == 0)
        if not needed:
            # Older records may predate the order page. Continue validating
            # this page and reject a split order crossing the flat boundary.
            _need(oid not in totals)
            if oid in orders:
                _need(ask == _flag(orders[oid]["is_ask"]))
                base, notional = older_fills.get(oid, (_ZERO, _ZERO))
                older_fills[oid] = base + size, notional + size * price
            continue
        order = orders[oid]
        _need(_flag(order["is_ask"]) == ask)
        flow = -size if ask else size
        prev = _amount(f[role + "_position_size_before"])
        _need(prev + flow == needed)
        if _flag(order["reduce_only"]):
            _need(prev * flow < 0 and abs(flow) <= abs(prev))
        raw_quote = _amount(f[role + "_entry_quote_before"])
        _need(bool(prev) == bool(raw_quote))
        if prev:
            # Do not prescribe the convention. A sign change within the
            # same position direction makes even magnitude comparisons unsafe.
            _need(quote_signs.setdefault(prev > 0, raw_quote > 0) == (raw_quote > 0))
        path.append((prev, abs(raw_quote), flow, price, stamp[0]))
        base, notional = totals.get(oid, (_ZERO, _ZERO))
        totals[oid] = base + size, notional + size * price
        needed = prev
    _need(path and not needed)
    for oid, order in orders.items():
        if oid in totals or not _amount(order["filled_base_amount"]):
            continue
        # An extra filled order is admissible only if its latest possible
        # time predates the current exposure. A seconds field alone is too
        # coarse: require a fully identified set of older trade fragments.
        stamp = _uint(order["timestamp"])
        start = path[-1][-1]
        if 10**9 <= stamp < 10**10:
            _need(stamp * 1000 + 999 < start and oid in older_fills)
        else:
            _need(10**12 <= stamp < start)
        if oid in older_fills:
            _need(older_fills[oid] == (_amount(order["filled_base_amount"]), _amount(order["filled_quote_amount"])))
    quote_fills_exact = True
    for oid, (size, value) in totals.items():
        order = orders[oid]
        initial = _amount(order["initial_base_amount"])
        _need(order["status"] in ("filled", "canceled", "cancelled"))
        remaining = _amount(order["remaining_base_amount"])
        _need(initial % lot == remaining % lot == 0 and 0 <= remaining <= initial - size)
        _need(_amount(order["filled_base_amount"]) == size <= initial)
        if order["status"] == "filled":
            _need(initial == size and remaining == 0)
        quote_fills_exact &= _amount(order["filled_quote_amount"]) == value

    # Two separate checks. Exact suffix arithmetic and the venue's own
    # immediately preceding quote. Never use a tolerance to clear a mismatch.
    cost = _ZERO
    step_quote = _ZERO
    quotes_agree = True
    worst = _ZERO
    flipped = False
    last_creation = 0
    for prev, quote, flow, price, ts in reversed(path):
        quotes_agree &= step_quote == quote
        worst = max(worst, abs(step_quote - quote))
        if not prev or prev * (prev + flow) < 0:
            flipped |= bool(prev)
            cost = price
            step_quote = abs(prev + flow) * price
            last_creation = ts
        elif prev * flow > 0:
            cost = (cost * abs(prev) + price * abs(flow)) / abs(prev + flow)
            step_quote = quote + price * abs(flow)
        else:
            step_quote = quote * abs(prev + flow) / abs(prev)
    from_last = step_quote / abs(position)
    return {
        "quantity_reconciled": True,
        "full_order_quote_matched": quote_fills_exact,
        "all_fills_precede_cutoff": path[0][-1] < cutoff,
        "current_side_predates_cutoff": last_creation < cutoff,
        "crossed_zero": flipped,
        "single_order": len(totals) == 1,
        "average_exact": cost == avg,
        "average_gap_below_one_tick": abs(cost - avg) < tick,
        "before_quotes_exact": quotes_agree,
        "before_quote_gap_below_tick_times_lot": worst < tick * lot,
        "last_step_average_exact": from_last == avg,
        "last_step_gap_below_one_tick": abs(from_last - avg) < tick,
    }


def review(*, account, cutoff_ms, before, active, inactive, history, after, details):
    """An empty order response refers only to this query, never to other venues."""
    blocked = dict(live_authorized=False, origin_strategy_verified=False, provenance_verified=False)
    try:
        _need(_uint(account) > 0 and 10**12 <= _uint(cutoff_ms) < 10**13)
        start = _state(before, account)
        _need(start == _state(after, account))
        (market, symbol, size, avg), _, idle = start
        (book,) = _rows(details, "order_book_details")
        _need(_uint(book["market_id"]) == market and book["market_type"] == "perp" and book["symbol"] == symbol)
        _need(_uint(book["size_decimals"]) <= 12 and _uint(book["price_decimals"]) <= 12)
        tick, lot = Fraction(1, 10 ** book["price_decimals"]), Fraction(1, 10 ** book["size_decimals"])
        _need(idle)
        for payload in (active, inactive, history):
            _scope(payload, account, market)
        _check_empty(active)
        orders = {}
        for order in _rows(inactive, "orders"):
            _need(_uint(order["owner_account_index"]) == account and _uint(order["market_index"]) == market)
            oid = _uint(order["order_index"])
            _need(oid not in orders)
            orders[oid] = order
        stage = _replay(account, market, size, avg, _rows(history, "trades"), orders, cutoff_ms, tick, lot)
        return dict(blocked, status="diagnostic_only", empty_active_response=True, **stage)
    except (ValueError, ArithmeticError, TypeError, LookupError, AttributeError):
        return dict(blocked, status="unverified", quantity_reconciled=False)
