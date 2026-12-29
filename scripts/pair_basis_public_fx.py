"""Causal, read-only USDG/USD and USDC/USD quotes for public pair-basis research.

Always verify the complete segment before consuming it. A quote's advertised expiry
is an upper bound. Every newer row, including a gap, supersedes the previous row.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from collections import Counter
from collections.abc import Iterable, Iterator
from datetime import UTC, datetime
from decimal import Decimal, localcontext
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from .pair_basis_evidence import _unique, amount, canonical, natural, require
else:
    from pair_basis_evidence import _unique, amount, canonical, natural, require

MARKETS = {"kraken": ("USDG/USD", "USDC/USD"), "okx": ("USDG-USDT", "USDC-USDT", "USDT-USD")}
SCHEMA = "pair_basis_public_fx_v1"
NS = 1_000_000
MAX_AGE_MS = 60_000
MAX_SPREAD_BP = Decimal(25)
MAX_DEPEG_BP = Decimal(30)
MAX_WALL_SLIP_NS = 250 * NS
QUOTE_KEYS = ("bid", "ask", "bid_qty", "ask_qty")
CONTROL_REASONS = ("timeout", "closed", "bad_message", "transport", "service", "stopped")
VALUES = ("primary_bid", "primary_ask", "primary_usd", "hedge_bid", "hedge_ask", "hedge_usd", "worst_depeg_bps")
FIELDS = {"index", "kind", "received_ns", "received_mono_ns", "available_ns", "venue", "reason", "quote"}


def _positive(x: object) -> Decimal:
    n = amount(x, positive=True)
    require(len(n.as_tuple().digits) <= 18 and -18 <= n.adjusted() <= 18, "oversize_number")
    return n


def _validate(venue: str, q: dict) -> None:
    require(set(q) == {"market", "source_ns", "sequence", *QUOTE_KEYS})
    require(q["market"] in MARKETS[venue])
    natural(q["source_ns"])
    if venue == "okx":
        natural(q["sequence"], zero=True)
    else:
        require(q["sequence"] is None)
    for k in QUOTE_KEYS:
        require(isinstance(q[k], str))
        _positive(q[k])
    require(Decimal(q["ask"]) >= Decimal(q["bid"]), "crossed_fx")


def _kraken_ns(timestamp: str) -> int:
    match = re.fullmatch(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?Z", timestamp)
    require(match is not None, "ticker_time")
    assert match is not None
    dt = datetime.fromisoformat(match[1]).replace(tzinfo=UTC)
    return int(dt.timestamp()) * 1_000_000_000 + int((match[2] or "").ljust(9, "0"))


def decode(venue: str, wire: str | bytes) -> dict | None:
    """Whitelist normalized market fields. Controls never refresh price timestamps."""
    msg = json.loads(wire, parse_float=Decimal, parse_constant=Decimal, object_pairs_hook=_unique)
    require(isinstance(msg, dict) and venue in MARKETS)
    q: dict
    if venue == "kraken":
        if msg.get("method") == "subscribe":
            result = msg["result"]
            require(msg["success"] is True and result["channel"] == "ticker")
            require(result["symbol"] in MARKETS[venue] and result["event_trigger"] == "bbo")
            return None
        if msg.get("channel") == "heartbeat":
            return None
        if msg.get("channel") == "status":
            require(msg["data"][0]["system"] == "online", "service")
            return None
        require(msg["channel"] == "ticker" and msg["type"] in ("snapshot", "update"))
        (row,) = msg["data"]
        q = {"market": row["symbol"], "source_ns": _kraken_ns(row["timestamp"]), "sequence": None}
        q = {**q, **{k: str(_positive(row[k])) for k in QUOTE_KEYS}}
    else:
        arg = msg["arg"]
        require(arg["channel"] == "bbo-tbt" and arg["instId"] in MARKETS[venue])
        if msg.get("event") == "subscribe":
            return None
        require("event" not in msg and msg.get("action", "snapshot") == "snapshot")
        (row,) = msg["data"]
        (bid,), (ask,) = row["bids"], row["asks"]
        require(re.fullmatch(r"[1-9]\d{12}", row["ts"]))
        q = {"market": arg["instId"], "source_ns": int(row["ts"]) * NS, "sequence": row["seqId"]}
        q = {**q, **{k: str(_positive(x)) for k, x in zip(QUOTE_KEYS, (bid[0], ask[0], bid[1], ask[1]), strict=True)}}
    _validate(venue, q)
    return q


def _spread(bid: Decimal, ask: Decimal) -> bool:
    return (ask - bid) * 20000 <= MAX_SPREAD_BP * (bid + ask)


def _calculate(book: dict, at: int) -> dict:
    nulls = dict.fromkeys(VALUES)
    if len(book) != 5:
        return dict(status="missing", valid_until_ms=None, observed_ms=None, **nulls)
    oldest = min(row["source_ns"] for row in book.values()) // NS
    until = oldest + MAX_AGE_MS

    def reject(reason: str) -> dict:
        return dict(status=reason, observed_ms=oldest, valid_until_ms=None, **nulls)

    if at > until:
        return reject("expired")
    levels = {name: (Decimal(q["bid"]), Decimal(q["ask"])) for name, q in book.items()}
    if not all(_spread(*q) for q in levels.values()):
        return reject("spread")
    prices: dict[str, str] = {}
    worst = Decimal(0)
    with localcontext() as ctx:
        ctx.prec = 80
        for prefix, asset in (("primary", "USDG"), ("hedge", "USDC")):
            direct = levels[asset + "/USD"]
            cross = tuple(x * z for x, z in zip(levels[asset + "-USDT"], levels["USDT-USD"], strict=True))
            if not _spread(*cross):
                return reject("spread")
            # Evaluate each USD side before aggregation. A median can otherwise conceal a depeg.
            worst = max(worst, *(abs(px - 1) * 10000 for px in (*direct, *cross)))
            bid, ask = ((x + y) / 2 for x, y in zip(direct, cross, strict=True))
            prices.update({prefix + "_bid": str(bid), prefix + "_ask": str(ask), prefix + "_usd": str((bid + ask) / 2)})
    if worst > MAX_DEPEG_BP:
        return reject("depeg")
    return dict(status="ok", observed_ms=oldest, valid_until_ms=until, worst_depeg_bps=str(worst), **prices)


class Stream:
    """Replay connection generations. A disconnect removes all affected legs."""

    def __init__(self) -> None:
        self.last = self.mono = self.index = 0
        self.online: set[str] = set()
        self.book: dict[str, dict] = {}
        self.high: dict[str, dict] = {}
        self.blocked: set[str] = set()
        self.ended = False
        self.counts: Counter = Counter()

    def step(self, row: dict) -> dict:
        require(set(row) == FIELDS and not self.ended)
        require(natural(row["index"], zero=True) == self.index, "sequence_gap")
        rx, mono, available = [natural(row[k]) for k in ("received_ns", "received_mono_ns", "available_ns")]
        require(self.last <= rx <= available and self.mono <= mono, "clock_regression")
        if self.index == 0:
            self.epoch = rx - mono
        require(abs(rx - mono - self.epoch) <= MAX_WALL_SLIP_NS, "clock_step")
        self.last, self.mono = available, mono
        venue, kind, why, q = (row[k] for k in ("venue", "kind", "reason", "quote"))
        require((self.index == 0) == (kind == "start"))
        require((q is not None) == (kind == "quote") and (why is not None) == (kind == "disconnect"))
        if kind in ("start", "end"):
            require(venue is None)
            self.book.clear()
            self.ended = kind == "end"
        else:
            require(venue in MARKETS)
            if kind == "connect":
                require(venue not in self.online)
                self.online.add(venue)
            elif kind == "disconnect":
                require(why in CONTROL_REASONS)
                self.counts["gap_" + venue + "_" + why] += 1
                self.online.discard(venue)
                for m in MARKETS[venue]:
                    self.book.pop(m, None)
            else:
                require(kind == "quote" and venue in self.online)
                _validate(venue, q)
                self._quote(q, rx)
        self.counts[kind] += 1
        self.index += 1
        at = (available + NS - 1) // NS
        return dict(available_ms=at, **_calculate(self.book, at))

    def _quote(self, q: dict, rx: int) -> None:
        market = q["market"]
        self.counts[market] += 1
        prior = self.high.get(market)
        reason = None
        if q["source_ns"] > rx:
            reason = "future_source"
        elif prior is not None:
            current = q["source_ns"], q["sequence"]
            previous = prior["source_ns"], prior["sequence"]
            if current < previous:
                reason = "source_regression"
            elif current == previous:
                if market in self.blocked or any(Decimal(prior[k]) != Decimal(q[k]) for k in QUOTE_KEYS):
                    reason = "source_conflict"
                else:
                    self.counts["duplicate"] += 1
            elif q["sequence"] is not None and q["sequence"] <= prior["sequence"]:
                reason = "sequence_regression"
        if reason:
            self.counts[reason] += 1
            self.blocked.add(market)
            self.book.pop(market, None)
            return
        self.blocked.discard(market)
        self.high[market] = self.book[market] = q


def _lines(directory: Path, stream: Stream, hasher) -> Iterator[dict]:
    path = directory / "events.ndjson"
    require(path.is_file() and not path.is_symlink())
    with path.open("rb") as f:
        for line in f:
            hasher.update(line)
            data = json.loads(line, object_pairs_hook=_unique)
            require(line == (canonical(data) + "\n").encode(), "encoding")
            yield stream.step(data)
    require(stream.ended, "unclosed")


def _summarize(directory: Path) -> dict:
    stream = Stream()
    h = hashlib.sha256()
    start = end = valid = 0
    prev = None
    gaps: Counter = Counter()
    for row in _lines(directory, stream, h):
        end = row["available_ms"]
        if prev is None:
            start = end
        else:
            delta = end - prev["available_ms"]
            if prev["status"] == "ok":
                good = max(0, min(end, prev["valid_until_ms"] + 1) - prev["available_ms"])
                valid += good
                gaps["expired"] += delta - good
            else:
                gaps[prev["status"]] += delta
        prev = row
    require(end > start and sum(gaps.values()) + valid == end - start)
    return {
        "schema": SCHEMA,
        "events_sha256": h.hexdigest(),
        "events": stream.index,
        "counts": dict(stream.counts),
        "start_ms": start,
        "end_ms": end,
        "valid_ms": valid,
        "unavailable_ms": dict(gaps),
        "coverage_pct": round(100 * valid / (end - start), 6),
        "clock_sync_error_ns": None,
        "live_authorized": False,
        "execution_verified": False,
    }


def verify(directory: Path) -> dict:
    path = directory / "manifest.json"
    require(path.is_file() and not path.is_symlink())
    manifest = json.loads(path.read_bytes(), object_pairs_hook=_unique)
    summary = _summarize(directory)
    require(canonical(manifest) == canonical(summary), "manifest_mismatch")
    return summary


def iter_fx(directory: Path) -> Iterator[dict]:
    """Replay a sealed capture. Keep the last event at an identical availability millisecond."""
    proof = verify(directory)
    prev = None
    h = hashlib.sha256()
    for row in _lines(directory, Stream(), h):
        if prev is not None and prev["available_ms"] != row["available_ms"]:
            yield prev
        prev = row
    require(h.hexdigest() == proof["events_sha256"], "modified_during_read")
    if prev is not None:
        yield prev


def asof(rows: Iterable[dict], at_ms: int) -> dict | None:
    """Materialize iter_fx first when checking multiple timestamps on a sealed capture."""
    natural(at_ms)
    prev = None
    for row in rows:
        if row["available_ms"] > at_ms:
            break
        require(prev is None or row["available_ms"] > prev["available_ms"])
        prev = row
    return prev if prev is not None and prev["status"] == "ok" and at_ms <= prev["valid_until_ms"] else None


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify", type=Path, required=True)
    try:
        print(canonical(verify(parser.parse_args().verify)))
    except (ValueError, TypeError, OSError, ArithmeticError, LookupError, RecursionError, AttributeError):
        raise SystemExit("invalid_fx_evidence") from None
