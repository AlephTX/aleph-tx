#!/usr/bin/env python3
"""Shared stdlib-only Track 03 maker matching and markout calculations.

Extracted from the duplicated `activate_arrivals` and `handle_trade` closures in
`research_track03_core4_hold_ablation.py` and
`research_track03_full_universe_speedbump_mm.py` while keeping every arm-specific
parameter (queue-ahead fraction, tick tolerances, cancel-in-flight delay, and
fill-recording ledger callback) owned by the caller.
"""

from __future__ import annotations

import math
from itertools import pairwise
from typing import Any, Callable, Sequence


def tick_warmup(books: Sequence[tuple[int, float, float, float, float]]) -> tuple[float, int] | None:
    """Freeze a quote precision proxy before replay. Rows are ordered by availability.

    A sparse first minute never extends calibration. The first subsequent book
    starts replay, including references and trades. No post-warmup book means
    the market cannot be evaluated.
    """
    if not books:
        return None
    if any(earlier[0] > later[0] for earlier, later in pairwise(books)):
        raise ValueError("tick warmup books must be ordered by availability")
    end = books[0][0] + 60_000
    tick = 1.0
    for at, bid, _, ask, _ in books:
        if at >= end:
            return tick, at
        if not math.isfinite(bid) or bid <= 0:
            raise ValueError("invalid tick warmup bid")
        if not math.isfinite(ask) or ask <= bid:
            raise ValueError("invalid tick warmup ask")
        decimals = max(len(f"{px:.8f}".rstrip("0").partition(".")[2]) for px in (bid, ask))
        tick = min(tick, 10.0 ** -min(decimals, 6))
    return None


def admit_reference_books(
    books: Sequence[tuple[int, float, float, float, float]],
    start_ms: int,
    end_ms: int,
) -> tuple[int, list[tuple[int, float, float, float, float]]]:
    """Count valid scored buckets and emit quotes from the 200th valid observation.

    The lakehouse loaders order each market by availability. A later bucket can
    qualify the venue only from its own availability onward.
    """
    scoped = [
        row
        for row in books
        if start_ms <= row[0] <= end_ms and math.isfinite(row[1]) and math.isfinite(row[3]) and 0.0 < row[1] < row[3]
    ]
    return len(scoped), scoped[199:]


def normalize_public_trade(price: Any, size: Any, side: Any) -> tuple[str, float, float] | None:
    """Validate finite positive trade price/size and canonical BUY/SELL side."""
    try:
        px = float(price)
        sz = float(size)
    except (TypeError, ValueError):
        return None
    if not (math.isfinite(px) and math.isfinite(sz)) or px <= 0.0 or sz <= 0.0:
        return None
    s_up = str(side).strip().upper()
    if s_up in ("BUY", "B", "BID"):
        return ("BUY", px, sz)
    if s_up in ("SELL", "S", "ASK"):
        return ("SELL", px, sz)
    return None


def weighted_markout_bps(rows: Sequence[dict[str, Any]], bps_key: str, den_key: str) -> float | None:
    """Weight observed markouts by their positive denominators in source order."""
    numerator = denominator = 0.0
    for row in rows:
        value = row.get(bps_key)
        weight = float(row.get(den_key) or 0.0)
        if value is not None and weight > 0.0:
            numerator += float(value) * weight
            denominator += weight
    return round(numerator / denominator, 6) if denominator > 0.0 else None


def activate_resting_arrivals(
    bid_ord: Any,
    ask_ord: Any,
    now_ms: int,
    *,
    book_fresh: bool,
    cur_bb: float,
    cur_ba: float,
    cur_bsz: float,
    cur_asz: float,
    tol_tick_25: float,
    queue_ahead_fraction: float,
    previous: tuple[int, float, float, float, float] | None = None,
    max_age_ms: int | None = None,
) -> tuple[Any, Any, int]:
    """Seed FIFO once at activation. Later absolute sizes can already include
    a delayed print, so only matching prints advance a resting queue.
    """
    if not book_fresh:
        return bid_ord, ask_ord, 0
    alo_rejected = 0
    # No timer callback is required at activation. Keep crossing checks on
    # the incoming prices, but avoid seeding FIFO from a later depletion.
    if previous is not None:
        ts, bb, bsz, ba, asz = previous
        end = min(now_ms - 1, ts + max_age_ms) if max_age_ms is not None else now_ms - 1
        if bid_ord is not None and bb == cur_bb and ts <= bid_ord.active_at_ms <= end:
            cur_bsz = bsz
        if ask_ord is not None and ba == cur_ba and ts <= ask_ord.active_at_ms <= end:
            cur_asz = asz
    if bid_ord is not None and not bid_ord.activated and now_ms >= bid_ord.active_at_ms:
        if bid_ord.price >= cur_ba - 1e-12:
            bid_ord = None
            alo_rejected += 1
        else:
            if abs(bid_ord.price - cur_bb) <= tol_tick_25 or bid_ord.price <= cur_bb + tol_tick_25:
                bid_ord.queue_ahead = queue_ahead_fraction * cur_bsz
            else:
                bid_ord.queue_ahead = 0.0
            bid_ord.activated = True
    if ask_ord is not None and not ask_ord.activated and now_ms >= ask_ord.active_at_ms:
        if ask_ord.price <= cur_bb + 1e-12:
            ask_ord = None
            alo_rejected += 1
        else:
            if abs(ask_ord.price - cur_ba) <= tol_tick_25 or ask_ord.price >= cur_ba - tol_tick_25:
                ask_ord.queue_ahead = queue_ahead_fraction * cur_asz
            else:
                ask_ord.queue_ahead = 0.0
            ask_ord.activated = True
    return bid_ord, ask_ord, alo_rejected


def process_maker_trade(
    bid_ord: Any,
    ask_ord: Any,
    ts_ms: int,
    tr_side: str,
    tr_px: float,
    tr_sz: float,
    *,
    book_fresh: bool,
    cur_bb: float,
    cur_ba: float,
    tol_tick_10: float,
    record_fill: Callable[..., None],
) -> tuple[Any, Any]:
    """Match an aggressive public trade print against resting FIFO maker quotes."""
    if not book_fresh:
        return bid_ord, ask_ord
    if tr_side == "BUY":
        order = ask_ord
        if order is None or not order.activated:
            return bid_ord, ask_ord
        filled_qty = 0.0
        if tr_px > order.price + tol_tick_10:
            filled_qty = min(order.remaining, tr_sz)
        elif abs(tr_px - order.price) <= tol_tick_10:
            if tr_sz > order.queue_ahead:
                overflow = tr_sz - order.queue_ahead
                order.queue_ahead = 0.0
                filled_qty = min(order.remaining, overflow)
            else:
                order.queue_ahead -= tr_sz
        if filled_qty > 1e-12:
            cif = order.cancel_effective_ms is not None and ts_ms < order.cancel_effective_ms
            record_fill(
                ts_ms,
                "SELL",
                order.price,
                filled_qty,
                "maker",
                0.5 * (cur_bb + cur_ba),
                was_cancel_in_flight=cif,
            )
            order.remaining -= filled_qty
            if order.remaining <= 1e-12:
                ask_ord = None
    elif tr_side == "SELL":
        order = bid_ord
        if order is None or not order.activated:
            return bid_ord, ask_ord
        filled_qty = 0.0
        if tr_px < order.price - tol_tick_10:
            filled_qty = min(order.remaining, tr_sz)
        elif abs(tr_px - order.price) <= tol_tick_10:
            if tr_sz > order.queue_ahead:
                overflow = tr_sz - order.queue_ahead
                order.queue_ahead = 0.0
                filled_qty = min(order.remaining, overflow)
            else:
                order.queue_ahead -= tr_sz
        if filled_qty > 1e-12:
            cif = order.cancel_effective_ms is not None and ts_ms < order.cancel_effective_ms
            record_fill(
                ts_ms,
                "BUY",
                order.price,
                filled_qty,
                "maker",
                0.5 * (cur_bb + cur_ba),
                was_cancel_in_flight=cif,
            )
            order.remaining -= filled_qty
            if order.remaining <= 1e-12:
                bid_ord = None
    else:
        raise ValueError(f"unsupported trade side: {tr_side!r}")
    return bid_ord, ask_ord
