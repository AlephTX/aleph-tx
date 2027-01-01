"""Aggregate-only mechanism diagnostics for confirmed controls and unknown local outcomes.

Inputs are historical controls and projected public depth/trade rows. The caller
checks archive identity, complete streams and cancellation evidence separately.
No inference about other orders, live coverage, returns or parameter selection.
"""

from __future__ import annotations

import re
from collections import Counter, defaultdict
from decimal import Decimal, localcontext
from typing import Any

if __package__:
    from .pair_basis_replay_market import Book, Order
else:
    from pair_basis_replay_market import Book, Order

# Public projection
_UNSCORED = dict(live_authorized=False, e4_credit=False, fitted=False, scorable=False, coverage_verified=False)
_CONTROL = frozenset("window market side price qty arrival_ms cancel_ms".split())
_LOCAL = frozenset("window market side price qty intent_ms resting_ms terminal_ms other_qty".split())
_NUMBER = re.compile(r"[0-9]{1,40}(?:\.[0-9]{1,40})?")
_UNUSED: Any = None  # No contract economics or portfolio state in this queue-only projection.


def _check(ok):
    if not ok:
        raise ValueError("invalid_projection")


def _uint(x: Any, allow_zero: bool = False) -> int:
    _check(type(x) is int and (0 if allow_zero else 1) <= x < 2**64)
    return int(x)


def _positive(x: Any) -> Decimal:
    _check(type(x) is str and _NUMBER.fullmatch(x))
    n = Decimal(x)
    _check(n > 0)
    return n


def _book(source: Any, levels: Any):
    _check(type(levels) is list and len(levels) == 2)
    levels_list: list[Any] = levels
    sides = []
    for sign, side in zip((-1, 1), levels_list, strict=True):
        _check(type(side) is list and 0 < len(side) <= 128)
        side_list: list[Any] = side
        depth = {}
        for pair in side_list:
            _check(type(pair) is list and len(pair) == 2)
            pair_list: list[Any] = pair
            px, size = map(_positive, pair_list)
            _check(not depth or sign * (px - next(reversed(depth))) > 0)
            depth[px] = size
        sides.append(depth)
    bids, asks = sides
    _check(max(bids) < min(asks))
    return Book(_UNUSED, _uint(source), source, Decimal(1), bids, asks)


def _controls(orders: Any, *, local: bool = False):
    _check(type(orders) is list and 0 < len(orders) <= 10_000)
    orders_list: list[Any] = orders
    indexed, markets = defaultdict(list), defaultdict(list)
    for i, raw_row in enumerate(orders_list):
        _check(type(raw_row) is dict and raw_row.keys() == (_LOCAL if local else _CONTROL))
        row: dict[str, Any] = raw_row
        market: Any = row["market"]
        _check(
            type(market) is str
            and re.fullmatch(r"(xyz|io):[A-Za-z0-9_.-]{1,40}", market)
            and row["side"] in ("buy", "sell")
        )
        if local:
            opened, closed = _uint(row["intent_ms"]), _uint(row["terminal_ms"])
            _check(opened <= _uint(row["resting_ms"]) < closed)
            other_qty: Any = row["other_qty"]
            _check(type(other_qty) is str and _NUMBER.fullmatch(other_qty))
        else:
            opened, closed = _uint(row["arrival_ms"]), _uint(row["cancel_ms"])
            _check(opened < closed)
        _positive(row["price"])
        _positive(row["qty"])
        indexed[_uint(row["window"], True), market].append((opened, closed, i))
        markets[market].append((opened, closed, i))
    # Overlapping self-orders can alter displayed size or consume the same print.
    overlaps, previous_cancel = set(), {}
    for intervals in markets.values():
        active = None
        for interval in sorted(intervals):
            if active:
                previous_cancel[interval[2]] = active[1]
            if active and active[1] >= interval[0]:
                overlaps.update((active[2], interval[2]))
            if not active or interval[1] > active[1]:
                active = interval
    return indexed, overlaps, previous_cancel


def _index(indexed, events, age):
    streams, prior, seen, conflicts = defaultdict(list), {}, {}, set()
    older = {}
    for row in events:
        _check(type(row) is list and len(row) in (7, 8))
        window, market, event, received, now, seq = row[:6]
        key = _uint(window, True), market
        if key not in indexed:
            continue
        _uint(received)
        _uint(now)
        _uint(seq, True)
        channel = key, len(row)
        if seq <= prior.get(channel, -1):
            conflicts.add(key)
        if (window, seq) in seen:
            conflicts.update((key, seen[window, seq]))
        prior[channel] = seq
        seen[window, seq] = key
        _check(type(event) is str)
        book = None
        trades = []
        if event == "message":
            if len(row) == 8:
                book = _book(row[6], row[7])
            else:
                raw_ticks: Any = row[6]
                _check(type(raw_ticks) is list)
                ticks: list[Any] = raw_ticks
                for tick in ticks:
                    _check(type(tick) is list and len(tick) == 5)
                    tid, source, side, px, qty = tick
                    _check(side in ("B", "A"))
                    trades.append(
                        (_uint(tid, True), _uint(source), 1 if side == "B" else -1, _positive(px), _positive(qty))
                    )
        observation = (seq, received, now, event, book, trades)
        for start, end, i in indexed[key]:
            # An arbitrarily late print must still veto an earlier horizon.
            if start - age <= now <= end + age or any(start <= t[1] <= end for t in trades):
                streams[i].append(observation)
            elif now < start - age and book is not None:
                # Retain a stale last image for the raw diagnostic only.
                older[i] = observation
    for i, observation in older.items():
        streams[i].append(observation)
    return streams, conflicts


def _count():
    return dict(
        orders=0,
        eligible=0,
        entry_ahead=0,
        raw_ahead_and_print=0,
        eligible_ahead_and_print=0,
        visible_preprint_and_ahead=0,
        visible_positive=0,
        risk_averse_positive=0,
        zero_positive=0,
        risk_less_than_zero_ahead=0,
        raw_exclusions=Counter(),
        excluded=Counter(),
    )


def _evaluate(stats, order, events, age, first_second, issues, previous_cancel):
    start, canceled = order["arrival_ms"], order["cancel_ms"]
    stop = canceled
    if first_second:
        if canceled <= start + 1000:
            issues.add("short_lifetime")
        stop = min(canceled, start + 1000)
    direction = 1 if order["side"] == "buy" else -1
    px, qty = _positive(order["price"]), _positive(order["qty"])
    stats["orders"] += 1
    entry = next((j for j in reversed(range(len(events))) if events[j][2] < start and events[j][4]), None)
    if entry is None:
        stats["excluded"].update(issues | {"missing_entry"})
        return
    seq0, recv0, at0, _, initial, _ = events[entry]
    if not initial.source <= recv0 <= at0:
        issues.add("entry_clock")
    if initial.source <= previous_cancel:
        issues.add("earlier_self_display")
    images = [row[4].source for row in events[: entry + 1] if row[4] is not None]
    if any(a >= b for a, b in zip(images, images[1:], strict=False)):
        issues.add("entry_clock")
    if start - initial.source > age:
        issues.add("stale_entry")
    ahead = initial.queue(direction, px, displayed=True)
    if ahead is None or direction * (px - initial.touch(direction)) >= 0:
        issues.add("entry_visibility")
    ahead = ahead or Decimal(0)
    stats["entry_ahead"] += int(ahead > 0)
    models = [
        Order(_UNUSED, True, direction, qty, (px, px), "post_only", px, start, start, queue=q)
        for q in (ahead, ahead, Decimal(0))
    ]
    book, last_trade = initial, 0
    raw = preprint = tail = False
    trades_seen = set()
    for seq, received, now, kind, image, prints in events:
        if seq < seq0 and not prints:
            continue
        if kind != "message":
            if now <= stop + age:
                issues.add("stream_break")
            continue
        if image is not None:
            if now == start:
                issues.add("entry_tie")
            if now >= stop:
                if stop <= now <= stop + age and stop <= image.source <= received <= now:
                    tail = True
                continue
            if seq == seq0:
                continue
            if not start < image.source:
                issues.add("delayed_entry_book")
            if not book.source < image.source <= received <= now:
                issues.add("book_clock")
            if now - book.source > age:
                issues.add("stale_book")
            visible = image.queue(direction, px, displayed=True)
            if visible is None or direction * (px - image.touch(direction)) >= 0:
                issues.add("window_visibility")
            elif not issues:
                models[1].observe_depth(image.source, visible)
            book = image
        for tid, source, aggressor, price, amount in prints:
            if not start <= source <= stop:
                continue
            if seq < seq0:
                issues.add("trade_clock")
            if not last_trade <= source <= received <= now:
                issues.add("trade_clock")
            if (source, tid) in trades_seen:
                issues.add("duplicate_print")
            trades_seen.add((source, tid))
            last_trade = source
            if aggressor != -direction or direction * (price - px) > 0:
                continue
            if price != px:
                issues.add("through_price")
                continue
            if not start < source < stop:
                issues.add("print_tie")
                continue
            raw = True
            if now >= stop or now - source > age:
                issues.add("late_print")
            if now - book.source > age:
                issues.add("stale_book")
            if issues:
                continue
            # A snapshot with the same source stamp may already include
            # this execution. Never count it as pre-print depth.
            if book.source < source and book.queue(direction, px, displayed=True):
                preprint = True
            for idx, model in enumerate(models):
                model.filled += model.print_qty(aggressor, price, amount, source=source if idx == 1 else None)
    if not tail:
        issues.add("missing_tail")
    if stop - book.source > age:
        issues.add("stale_book")
    candidate = raw and ahead > 0
    stats["raw_ahead_and_print"] += int(candidate)
    if issues:
        stats["excluded"].update(issues)
        if candidate:
            stats["raw_exclusions"].update(issues)
        return
    visible, risk, zero = (model.filled for model in models)
    _check(visible <= risk <= zero <= qty)
    stats["eligible"] += 1
    stats["eligible_ahead_and_print"] += int(candidate)
    stats["visible_preprint_and_ahead"] += int(candidate and preprint)
    stats["visible_positive"] += int(visible > 0)
    stats["risk_averse_positive"] += int(risk > 0)
    stats["zero_positive"] += int(zero > 0)
    stats["risk_less_than_zero_ahead"] += int(risk < zero)


def review_zero_depth(orders, events, *, max_book_age_ms=1000) -> dict:
    """Compare two horizons independently, without scoring or exposing per-order evidence."""
    try:
        with localcontext() as ctx:
            ctx.prec = 120
            age = _uint(max_book_age_ms)
            indexed, overlaps, previous = _controls(orders)
            streams, conflicts = _index(indexed, events, age)
            first, full = _count(), _count()
            for i, order in enumerate(orders):
                rows = sorted(streams[i], key=lambda row: row[0])
                bad = set()
                if i in overlaps:
                    bad.add("overlapping_controls")
                if (order["window"], order["market"]) in conflicts:
                    bad.add("duplicate_or_reversed_seq")
                if any(a[1] > b[1] or a[2] > b[2] for a, b in zip(rows, rows[1:], strict=False)):
                    bad.add("receipt_clock")
                _evaluate(first, order, rows, age, True, bad.copy(), previous.get(i, 0))
                _evaluate(full, order, rows, age, False, bad.copy(), previous.get(i, 0))
            return dict(_UNSCORED, status="DIAGNOSTIC_ONLY", one_second=first, full_lifetime=full)
    except (ValueError, TypeError, KeyError, IndexError, AttributeError, ArithmeticError, OSError):
        return dict(_UNSCORED, status="UNVERIFIED")


# Local clocks delimit a sensitivity experiment only. Neither endpoint attests
# exchange arrival, cancellation, fill or the completeness of private events.
_LOCAL_FLAGS = dict(_UNSCORED, terminal_verified=False, exchange_clocks_verified=False)


def _local_prints(rows, order, direction, px, age, issues):
    start, ack, end = (order[k] for k in ("intent_ms", "resting_ms", "terminal_ms"))
    seen, last = set(), 0
    matches = []
    for seq, received, now, _, _, prints in rows:
        for tid, source, side, price, amount in prints:
            if not start <= source <= end:
                continue
            if not last <= source <= received <= now:
                issues.add("trade_clock")
            last = source
            if (source, tid) in seen:
                issues.add("duplicate_print")
            seen.add((source, tid))
            if side != -direction or direction * (price - px) > 0:
                continue
            if px != price:
                issues.add("through_price")
            elif source <= ack or source == end:
                issues.add("outside_ack_interval")
            else:
                matches.append((seq, source, now, amount))
                if now >= end or now - source > age:
                    issues.add("late_print")
    if not matches:
        issues.add("no_post_ack_print")
    return matches


def _local_ladder(rows, order, direction, px, age, matches, issues):
    """Admit only images known before each print, through the last matching print."""
    start = order["intent_ms"]
    last = matches[-1][0]
    entry = next((i for i in reversed(range(len(rows))) if rows[i][2] < start and rows[i][4]), None)
    if entry is None:
        issues.add("missing_entry")
        return []
    previous = 0
    for _, received, now, _, image, _ in rows[: entry + 1]:
        if image is not None:
            if not previous < image.source <= received <= now:
                issues.add("entry_clock")
            previous = image.source
    levels = []
    for seq, received, now, event, image, _ in rows[entry:]:
        if seq >= last:
            break
        if event != "message":
            issues.add("stream_break")
        if image is None:
            continue
        if not image.source <= received <= now:
            issues.add("book_clock")
        if levels:
            if now == start or image.source <= start:
                issues.add("delayed_entry_book")
            if image.source <= levels[-1][1]:
                issues.add("book_clock")
            if now - levels[-1][1] > age:
                issues.add("stale_book")
        elif start - image.source > age:
            issues.add("stale_entry")
        visible = image.queue(direction, px, displayed=True)
        if visible is None or direction * (px - image.touch(direction)) >= 0:
            issues.add("visibility")
        levels.append((seq, image.source, now, visible or Decimal(0)))
    if not levels or levels[0][0] >= matches[0][0]:
        issues.add("missing_entry")
    return levels


def _known_self(orders, row, initial_source):
    # This only checks the supplied subset. The caller still needs the full
    # account inventory, including orders outside the candidate set.
    return sum(
        _positive(other["qty"])
        for other in orders
        if other["market"] == row["market"]
        and other["side"] == row["side"]
        and initial_source <= other["terminal_ms"] < row["intent_ms"]
        and Decimal(other["price"]) == Decimal(row["price"])
    )


def _local_stress(counts, row, direction, price, age, levels, matches, issues):
    start = row["intent_ms"]
    qty, others = _positive(row["qty"]), Decimal(row["other_qty"])
    initial = levels[0][3]
    # Stress every image with both the old and new sizes, even the pre-intent
    # image. This is a hypothetical haircut, never a proven FIFO lower bound.
    haircut = others + qty
    models = [
        Order(_UNUSED, True, direction, qty, (price, price), "post_only", price, start, start, queue=q)
        for q in (initial, initial, max(Decimal(0), initial - haircut), max(Decimal(0), initial - haircut))
    ]
    index = 0
    for seq, source, now, amount in matches:
        while index + 1 < len(levels) and levels[index + 1][0] < seq:
            index += 1
            _, stamp, _, displayed = levels[index]
            models[1].observe_depth(stamp, displayed)
            models[3].observe_depth(stamp, max(Decimal(0), displayed - haircut))
        _, stamp, available, _ = levels[index]
        if stamp >= source or available >= now:
            issues.add("ambiguous_preprint")
            return
        if now - stamp > age:
            issues.add("stale_book")
            return
        for j, model in enumerate(models):
            model.filled += model.print_qty(-direction, price, amount, source=source if j % 2 else None)
    gross, capped, stress, stress_capped = (m.filled for m in models)
    _check(0 <= gross <= capped <= stress_capped <= qty and gross <= stress <= stress_capped)
    traded = sum(t[3] for t in matches)
    minimum = min(level[3] for level in levels)
    counts["diagnosed"] += 1
    counts["after_first_second_only"] += int(all(t[1] > row["resting_ms"] + 1000 for t in matches))
    counts["multiple_prints"] += int(len(matches) > 1)
    counts["prior_self_possible"] += int(others > 0)
    counts["entry_above_prior_self"] += int(initial > others)
    counts["entry_above_prior_and_trades"] += int(initial > others + traded)
    counts["minimum_above_all_self"] += int(minimum > haircut)
    counts["minimum_above_all_self_and_trades"] += int(minimum > haircut + traded)
    counts["fixed_positive"] += int(gross > 0)
    counts["capped_positive"] += int(capped > 0)
    counts["stress_fixed_positive"] += int(stress > 0)
    counts["stress_capped_positive"] += int(stress_capped > 0)
    counts["stress_changes_hit"] += int((gross > 0) != (stress > 0) or (capped > 0) != (stress_capped > 0))
    counts["stress_models_disagree"] += int(stress != stress_capped)


def review_local_depth(orders, events, *, max_book_age_ms=1000) -> dict:
    """Recheck public depth under local time bounds and caller-audited self-size maxima."""
    try:
        with localcontext() as ctx:
            ctx.prec = 120
            age = _uint(max_book_age_ms)
            indexed, overlaps, _ = _controls(orders, local=True)
            streams, conflicts = _index(indexed, events, age)
            counts, excluded = Counter(orders=len(orders), diagnosed=0), Counter()
            for i, row in enumerate(orders):
                rows = sorted(streams[i], key=lambda x: x[0])
                issues = set()
                if i in overlaps:
                    issues.add("overlap")
                if (row["window"], row["market"]) in conflicts:
                    issues.add("duplicate_or_reversed_seq")
                if any(a[1] > b[1] or a[2] > b[2] for a, b in zip(rows, rows[1:], strict=False)):
                    issues.add("receipt_clock")
                direction, px = (1 if row["side"] == "buy" else -1), _positive(row["price"])
                matches = _local_prints(rows, row, direction, px, age, issues)
                counts["raw_post_ack_print"] += int(bool(matches))
                if matches:
                    levels = _local_ladder(rows, row, direction, px, age, matches, issues)
                    counts["raw_nonzero_and_print"] += int(bool(levels and levels[0][3] > 0))
                    if levels and _known_self(orders, row, levels[0][1]) > Decimal(row["other_qty"]):
                        issues.add("understated_other_qty")
                    if not issues:
                        _local_stress(counts, row, direction, px, age, levels, matches, issues)
                excluded.update(issues)
            return dict(_LOCAL_FLAGS, status="LOCAL_DIAGNOSTIC_ONLY", counts=counts, excluded=excluded)
    except (ValueError, TypeError, KeyError, IndexError, AttributeError, ArithmeticError, OSError):
        return dict(_LOCAL_FLAGS, status="UNVERIFIED")
