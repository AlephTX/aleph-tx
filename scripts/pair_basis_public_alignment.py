"""Cross-check anonymous prints and select one causally available book at order arrival.

Never sum the two duplicate trade streams. Missing or conflicting observations stay unknown.
"""

from __future__ import annotations

import argparse
import sys
from collections import Counter
from collections.abc import Iterable
from decimal import Decimal
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from . import pair_basis_public_observation as observation
    from . import pair_basis_public_queue as depth
    from .pair_basis_evidence import canonical, natural, require
else:
    import pair_basis_public_observation as observation
    import pair_basis_public_queue as depth
    from pair_basis_evidence import canonical, natural, require


def levels_match(a: dict, b: dict) -> bool:
    return all(
        (Decimal(x[0]), Decimal(x[1]), x[2]) == (Decimal(y[0]), Decimal(y[1]), y[2])
        for key in ("bids", "asks")
        for x, y in zip(a[key], b[key], strict=False)
    )


def arrival(fast: depth.QueueState, regular: depth.QueueState, coin: str, side: str, limit: str, at: int) -> dict:
    """States must already include every row available through at and no later rows."""
    require(side in ("buy", "sell"))
    price = Decimal(depth.positive(limit))
    short, sf = fast.book_at(coin, at)
    full, rf = regular.book_at(coin, at)
    result = dict(
        actual_priority=None,
        complete_prints=None,
        visible_ahead=None,
        zero_ahead=None,
        fast_issue=sf,
        regular_issue=rf,
        source=None,
        reason=None,
    )
    if full is None and short is None:
        return dict(result, reason="no_fresh_depth")
    if short and full and short["source_ms"] == full["source_ms"] and not levels_match(short, full):
        return dict(result, reason="conflicting_snapshot")
    # A deeper but earlier update cannot repair a price outside the most recent native observation.
    mode, book = ("fast", short)
    if full is not None and (short is None or full["source_ms"] >= short["source_ms"]):
        mode, book = "regular", full
    assert book is not None
    result["source"] = mode
    buy = side == "buy"
    own, other = (book["bids"], book["asks"]) if buy else (book["asks"], book["bids"])
    sign = 1 if buy else -1
    if sign * (price - Decimal(other[0][0])) >= 0:
        return dict(result, reason="post_cross")
    if sign * (price - Decimal(own[-1][0])) < 0:
        return dict(result, reason="unknown_queue", zero_ahead="0")
    ahead = next((q for p, q, _ in own if Decimal(p) == price), "0")
    return dict(result, visible_ahead=ahead, zero_ahead="0")


def print_multiset(rows: Iterable[dict], start: int, end: int) -> tuple[Counter, Counter]:
    """Compare projected prints by source AND availability within [start,end)."""
    require(natural(start) < natural(end))
    counts: Counter = Counter()
    excluded: Counter = Counter()
    for e in rows:
        if e["kind"] != "trade":
            continue
        t = e["source_ms"]
        if t < start:
            excluded["before_both_subscribed"] += 1
        elif t >= end or e["available_ms"] >= end:
            excluded["outside_common_end"] += 1
        else:
            require(t <= e["available_ms"])
            key = (e["coin"], t, e["aggressor"], Decimal(e["px"]), Decimal(e["qty"]))
            counts[key] += 1
    return counts, excluded


def audit(path: Path) -> dict:
    joint = observation.verify(path)
    require("fast_queue" in joint)
    groups = ("queue", "fast")
    start = joint["overlap"]["start_ms"]
    end = joint["overlap"]["end_ms"]
    grid = joint["overlap"]["counts"]
    hashes = [joint[key]["sha256"] for key in ("queue", "fast_queue")]
    result = dict(
        status="INCOMPLETE_EVIDENCE",
        complete_prints=None,
        actual_priority=None,
        scorable=False,
        live_authorized=False,
        multiset_match=None,
        comparison=None,
        event_hashes=hashes,
        fx_digest=joint["fx"]["events_sha256"],
        polls=grid["polls"],
    )
    for group in groups:
        acks = set()
        for e in depth.read_events(path / group):
            if e["kind"] == "gap":
                return dict(result, reason="disconnected")
            if e["kind"] == "ack":
                acks.add((e["coin"], e["channel"]))
                start = max(start, e["available_ms"] + 1)
        if acks != {(coin, ch) for coin in depth.COINS for ch in depth.CHANNELS}:
            return dict(result, reason="missing_subscriptions")
    if start >= end:
        return dict(result, reason="no_common_interval")
    (a, ao), (b, bo) = [print_multiset(depth.read_events(path / g), start, end) for g in groups]
    # Boundary sensitivity only. Never use it to remove a disagreement from the main counts.
    boundary = None
    if end - start > depth.RECEIPT_MAX_MS:
        x, y = [print_multiset(depth.read_events(path / g), start, end - depth.RECEIPT_MAX_MS)[0] for g in groups]
        boundary = dict(
            matched=sum((x & y).values()), regular_only=sum((x - y).values()), fast_only=sum((y - x).values())
        )
    for group, fingerprint in zip(groups, hashes, strict=True):
        observation.verify_hash(path / group / "public.ndjson", fingerprint)
    return dict(
        result,
        multiset_match=(a == b if a or b else None),
        excluding_final_500ms_diagnostic=boundary,
        comparison=dict(
            start_ms=start,
            end_ms=end,
            matched=sum((a & b).values()),
            regular_only=sum((a - b).values()),
            fast_only=sum((b - a).values()),
            regular_excluded=ao,
            fast_excluded=bo,
        ),
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify", type=Path, required=True)
    try:
        print(canonical(audit(parser.parse_args().verify)))
    except (AttributeError, LookupError, ArithmeticError, OSError, TypeError, ValueError):
        raise SystemExit("invalid_public_alignment") from None
