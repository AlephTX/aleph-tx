"""TradeXYZ public native L2 and trades. Project before persistence. Never access accounts."""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import importlib
import json
import os
import re
import ssl
import time
from collections import Counter
from collections.abc import Iterable, Iterator
from decimal import Decimal
from pathlib import Path

COINS = tuple("xyz:" + s for s in "AMZN COIN HOOD MSFT PLTR TSLA AMD GOOGL META MSTR".split())
CHANNELS = ("l2Book", "trades")
ENDPOINT = "wss://api.hyperliquid.xyz/ws"
RECEIPT_MAX_MS = 500
SOURCE_MAX_MS = 1500
BASE = {"seq", "receipt_ns", "monotonic_ns", "available_ns", "available_mono_ns", "available_ms", "kind"}
KEYS = {
    "start": set(),
    "connected": set(),
    "ack": {"coin", "channel"},
    "book": {"coin", "source_ms", "bids", "asks"},
    "trade": {"coin", "source_ms", "px", "qty", "aggressor"},
    "excluded": {"coin", "count", "reason"},
    "gap": {"reason"},
    "end": set(),
}
GAPS = {"socket_error", "invalid_frame", "idle", "missing_ack"}
EXCLUDED = {"before_subscription", "duplicate_book", "duplicate_trade"}
MS = 1_000_000


def check(ok: object) -> None:
    if not ok:
        raise ValueError("invalid_public_queue_evidence")


def natural(x):
    check(type(x) is int and 0 < x < 2**64)
    return x


def positive(token) -> str:
    check(isinstance(token, str) and re.fullmatch(r"(?:0|[1-9][0-9]{0,14})(?:\.[0-9]{1,12})?", token))
    check(Decimal(token) > 0)
    return token


def unique(pairs):
    result = dict(pairs)
    check(len(result) == len(pairs))
    return result


def packed(item: dict) -> bytes:
    return (json.dumps(item, allow_nan=False, separators=(",", ":"), sort_keys=True) + "\n").encode()


def parse_book(data: dict) -> dict:
    bids, asks = data["levels"]

    def levels(raw, sign):
        check(isinstance(raw, list) and 1 <= len(raw) <= 128)
        out = [[positive(x["px"]), positive(x["sz"]), natural(x["n"])] for x in raw]
        check(all(sign * (Decimal(b[0]) - Decimal(a[0])) > 0 for a, b in zip(out, out[1:], strict=False)))
        return out

    b, a = levels(bids, -1), levels(asks, 1)
    check(Decimal(b[0][0]) < Decimal(a[0][0]))
    return dict(kind="book", coin=data["coin"], source_ms=natural(data["time"]), bids=b, asks=a)


class Wire:
    """Socket-local state. Discard all subscription state and depth on reconnect."""

    def __init__(self, fast=False):
        self.fast = fast
        self.acks = {}
        self.books = {}
        self.latest = {}
        self.seen = {}

    def decode(self, raw, available_ms: int) -> list[dict]:
        packet = json.loads(raw, object_pairs_hook=unique)
        ch, data = packet["channel"], packet["data"]
        if ch == "subscriptionResponse":
            sub = data["subscription"]
            channel, coin = sub["type"], sub["coin"]
            check(channel in CHANNELS and coin in COINS and data["method"] == "subscribe")
            check((coin, channel) not in self.acks)
            check(set(sub) <= {"type", "coin", "nSigFigs", "mantissa", "fast"})
            check(sub.get("nSigFigs") is None and sub.get("mantissa") is None)
            if channel == "l2Book":
                check(sub.get("fast", False) is self.fast)
            else:
                check(sub.get("fast", False) is False)
            self.acks[coin, channel] = available_ms
            return [dict(kind="ack", channel=channel, coin=coin)]
        if ch == "l2Book":
            coin = data["coin"]
            check((coin, ch) in self.acks)
            row = parse_book(data)
            prev = self.books.get(coin)
            if prev and row["source_ms"] <= prev["source_ms"]:
                check(prev == row)
                return [dict(kind="excluded", coin=coin, reason="duplicate_book", count=1)]
            self.books[coin] = row
            return [row]
        check(ch == "trades" and isinstance(data, list))
        out = []
        ignored = Counter()
        for item in data:
            coin, ts = item["coin"], natural(item["time"])
            check((coin, ch) in self.acks)
            # Admission snapshots often include hours-old trades. Never
            # present those rows to either treatment as post-enrolment prints.
            if ts < self.acks[coin, ch]:
                ignored[coin, "before_subscription"] += 1
                continue
            row = dict(
                kind="trade",
                coin=coin,
                source_ms=ts,
                px=positive(item["px"]),
                qty=positive(item["sz"]),
                aggressor={"B": "buy", "A": "sell"}[item["side"]],
            )
            # The venue identifier is used only in memory, never in the tape.
            tid = natural(item["tid"])
            check(ts >= self.latest.get(coin, 0))
            if ts > self.latest.get(coin, 0):
                self.seen[coin] = {}
                self.latest[coin] = ts
            if tid in self.seen[coin]:
                check(self.seen[coin][tid] == row)
                ignored[coin, "duplicate_trade"] += 1
            else:
                self.seen[coin][tid] = row
                out.append(row)
        return out + [dict(kind="excluded", coin=c, reason=r, count=n) for (c, r), n in ignored.items()]


class QueueState:
    """Consume events through a cut in receipt order, without a future cursor."""

    def __init__(self):
        self.seq = self.at = self.wall = self.mono = 0
        self.online = self.ended = False
        self.books: dict[str, dict] = {}
        self.acks = {}
        self.last_trade = {}
        self.last_book_source = {}
        self.offset = None
        self.latest_available = 0
        self.latest_available_mono = 0

    def push(self, e: dict) -> None:
        k = e["kind"]
        if k == "start" and "fast" in e:
            check(e["fast"] is True and set(e) == BASE | {"fast"})
        else:
            check(not self.ended and set(e) == BASE | KEYS[k])
        check(natural(e["seq"]) == self.seq + 1 and (self.seq == 0) == (k == "start"))
        check(natural(e["receipt_ns"]) >= self.wall and natural(e["monotonic_ns"]) >= self.mono)
        at = natural(e["available_ms"])
        ready, mono_ready = natural(e["available_ns"]), natural(e["available_mono_ns"])
        check((ready + MS - 1) // MS == at and ready >= max(e["receipt_ns"], self.latest_available))
        check(mono_ready >= max(e["monotonic_ns"], self.latest_available_mono))
        offset = e["receipt_ns"] - e["monotonic_ns"]
        if self.offset is None:
            self.offset = offset
        check(max(abs(offset - self.offset), abs(ready - mono_ready - self.offset)) <= 100 * MS)
        self.latest_available, self.latest_available_mono = ready, mono_ready
        self.seq, self.at, self.wall, self.mono = e["seq"], at, e["receipt_ns"], e["monotonic_ns"]
        if k == "start":
            return
        if k in ("connected", "end", "gap"):
            if k == "gap":
                check(e["reason"] in GAPS)
            if k == "connected":
                check(not self.online)
            self.ended = k == "end"
            self.online = k == "connected"
            self.books.clear()
            self.acks.clear()
            self.last_trade.clear()
            return
        coin = e["coin"]
        check(self.online and coin in COINS)
        if k == "ack":
            check(e["channel"] in CHANNELS and (coin, e["channel"]) not in self.acks)
            self.acks[coin, e["channel"]] = at
            return
        if k == "excluded":
            check(e["reason"] in EXCLUDED and natural(e["count"]))
            check((coin, "l2Book" if e["reason"] == "duplicate_book" else "trades") in self.acks)
            return
        source = natural(e["source_ms"])
        check(source * MS <= e["receipt_ns"])
        if k == "book":
            check((coin, "l2Book") in self.acks)
            check(source > self.last_book_source.get(coin, 0))
            self.last_book_source[coin] = source
            for name, sign in (("bids", -1), ("asks", 1)):
                levels = e[name]
                check(isinstance(levels, list) and 0 < len(levels) <= 128)
                prev = None
                for px, qty, n in levels:
                    q = Decimal(positive(px))
                    check(prev is None or sign * (q - prev) > 0)
                    check(positive(qty) and natural(n))
                    prev = q
            check(Decimal(e["bids"][0][0]) < Decimal(e["asks"][0][0]))
            self.books[coin] = e
        else:
            check((coin, "trades") in self.acks)
            check(source >= self.last_trade.get(coin, self.acks[coin, "trades"]))
            check(e["aggressor"] in ("buy", "sell") and positive(e["px"]) and positive(e["qty"]))
            self.last_trade[coin] = source

    def book_at(self, symbol: str, arrival_ms: int) -> tuple[dict | None, str | None]:
        check(symbol in COINS and natural(arrival_ms) >= self.at)
        if not self.online:
            return None, "disconnected"
        if (symbol, "trades") not in self.acks:
            return None, "missing_trade_subscription"
        if (symbol, "l2Book") not in self.acks or symbol not in self.books:
            return None, "missing_depth"
        book = self.books[symbol]
        if arrival_ms * MS - book["receipt_ns"] > RECEIPT_MAX_MS * MS:
            return None, "stale_receipt"
        if arrival_ms - book["source_ms"] > SOURCE_MAX_MS:
            return None, "stale_source"
        return book, None


def queue_at(events: Iterable[dict], symbol: str, side: str, limit: str, arrival_ms: int) -> dict:
    """Both hypothetical queues at arrival. Missing L2 is not evidence of an empty level."""
    check(side in ("buy", "sell"))
    px = Decimal(positive(limit))
    state = QueueState()
    for event in events:
        if event["available_ms"] > arrival_ms:
            break
        state.push(event)
    book, reason = state.book_at(symbol, arrival_ms)
    result = dict(reason=reason, visible_ahead=None, zero_ahead=None, actual_priority=None, complete_prints=None)
    if book is None:
        return result
    buy = side == "buy"
    own, opposite = (book["bids"], book["asks"]) if buy else (book["asks"], book["bids"])
    sign = 1 if buy else -1
    if sign * (px - Decimal(opposite[0][0])) >= 0:
        return dict(result, reason="post_cross")
    if sign * (px - Decimal(own[-1][0])) < 0:
        return dict(result, reason="unknown_queue", zero_ahead="0")
    visible = next((qty for p, qty, _ in own if Decimal(p) == px), "0")
    return dict(result, visible_ahead=visible, zero_ahead="0")


def replay_print(e: dict) -> tuple[int, dict]:
    """Project a validated print onto the replay frame clock. Never assert prints_complete."""
    check(e["kind"] == "trade" and e["coin"] in COINS)
    slot = "arcus_xyz_" + e["coin"].split(":")[1].lower()
    return e["available_ms"], dict(slot=slot, **{k: e[k] for k in ("seq", "source_ms", "aggressor", "px", "qty")})


def audit_window(events: Iterable[dict], symbol: str, side: str, limit: str, arrival_ms: int, cancel_ms: int) -> dict:
    """Offline only. Scan past cancel for late prints. Report observed flow, never fills."""
    check(natural(cancel_ms) > natural(arrival_ms) and symbol in COINS and side in ("buy", "sell"))
    price = Decimal(positive(limit))
    state = QueueState()
    errors = set()
    observed = Decimal(0)
    ahead = None
    sign = 1 if side == "buy" else -1
    for e in events:
        t = e["available_ms"]
        if t > arrival_ms and state.at <= arrival_ms:
            book, reason = state.book_at(symbol, arrival_ms)
            if book is None:
                errors.add(reason)
            else:
                # Check the exact arrival view. Later updates cannot populate this observation.
                own, opposite = (book["bids"], book["asks"]) if sign > 0 else (book["asks"], book["bids"])
                if sign * (price - Decimal(opposite[0][0])) >= 0:
                    errors.add("post_cross")
                elif sign * (price - Decimal(own[-1][0])) < 0:
                    errors.add("unknown_queue")
                else:
                    ahead = next((q for px, q, _ in own if Decimal(px) == price), "0")
        # Consecutive rows with the same available millisecond have an
        # empty interval between them. Rewinding would also leak later L2.
        if arrival_ms < t and state.at < min(t, cancel_ms):
            _, issue = state.book_at(symbol, min(t, cancel_ms) - 1)
            if issue:
                errors.add(issue)
        state.push(e)
        if arrival_ms < t < cancel_ms:
            if e["kind"] in ("gap", "end"):
                errors.add("disconnected")
            if e["kind"] == "book" and e["coin"] == symbol:
                if e["source_ms"] <= arrival_ms:
                    errors.add("late_queue_book")
                levels = e["bids"] if sign > 0 else e["asks"]
                if sign * (price - Decimal(levels[-1][0])) < 0:
                    errors.add("unknown_queue")
        if e["kind"] != "trade" or e["coin"] != symbol or side == e["aggressor"]:
            continue
        src = e["source_ms"]
        delta = sign * (Decimal(e["px"]) - price)
        if delta > 0 or not arrival_ms <= src <= cancel_ms:
            continue
        if src == arrival_ms:
            errors.add("ambiguous_print_at_arrival")
        elif src == cancel_ms:
            errors.add("ambiguous_print_at_cancel")
        elif t >= cancel_ms:
            errors.add("late_cancel_print")
        elif delta < 0:
            errors.add("unmodeled_through_trade")
        else:
            observed += Decimal(e["qty"])
    if not state.ended or state.at < cancel_ms:
        errors.add("incomplete_window")
    return dict(
        initial_visible_ahead=ahead,
        observed_opposite_at_price=format(observed, "f"),
        evidence_gaps=sorted(errors),
        complete_prints=None,
        actual_priority=None,
        actual_filled_qty=None,
        scorable=False,
    )


def read_events(path: Path) -> Iterator[dict]:
    state = QueueState()
    with (path / "public.ndjson").open("rb") as src:
        for line in src:
            event = json.loads(line, object_pairs_hook=unique)
            check(packed(event) == line)
            state.push(event)
            yield event
    check(state.ended)


class Writer:
    def __init__(self, stream):
        self.seq = 0
        self.stream = stream

    def emit(self, payload, clocks=None, ready=None):
        wall, mono = clocks or (time.time_ns(), time.monotonic_ns())
        self.seq += 1
        avail, avail_mono = ready or (time.time_ns(), time.monotonic_ns())
        row = dict(
            seq=self.seq,
            receipt_ns=wall,
            monotonic_ns=mono,
            available_ns=avail,
            available_mono_ns=avail_mono,
            available_ms=(avail + MS - 1) // MS,
            **payload,
        )
        self.stream.write(packed(row))


async def collect(writer: Writer, seconds: int, fast=False) -> None:
    # Import only for acquisition. Offline verification uses the standard library.
    connect = importlib.import_module("websockets.asyncio.client").connect
    tls = ssl.create_default_context(cafile=importlib.import_module("certifi").where())
    writer.emit(dict(kind="start", fast=True) if fast else dict(kind="start"))
    end = time.monotonic() + seconds
    delay = 1
    seen_books = {}
    while time.monotonic() < end:
        reason = "socket_error"
        wire = Wire(fast)
        wire.books = seen_books
        try:
            async with asyncio.timeout(end - time.monotonic()):
                async with connect(
                    ENDPOINT, ssl=tls, proxy=None, open_timeout=8, close_timeout=2, max_size=2**21, max_queue=8
                ) as ws:
                    writer.emit(dict(kind="connected"))
                    for coin in COINS:
                        for channel in CHANNELS:
                            sub: dict[str, object] = dict(type=channel, coin=coin)
                            if fast and channel == "l2Book":
                                sub["fast"] = True
                            await ws.send(json.dumps(dict(method="subscribe", subscription=sub)))
                    opened = time.monotonic()
                    while True:
                        reason = "socket_error"
                        try:
                            raw = await asyncio.wait_for(ws.recv(), timeout=10)
                        except TimeoutError:
                            reason = "idle"
                            raise
                        clocks = (time.time_ns(), time.monotonic_ns())
                        at = (clocks[0] + MS - 1) // MS
                        reason = "invalid_frame"
                        rows = wire.decode(raw, at)
                        check(all(r.get("source_ms", 0) * MS <= clocks[0] for r in rows))
                        ready = (time.time_ns(), time.monotonic_ns())
                        for row in rows:
                            if row["kind"] == "ack":
                                wire.acks[row["coin"], row["channel"]] = (ready[0] + MS - 1) // MS
                            writer.emit(row, clocks, ready)
                        if time.monotonic() - opened > 10:
                            reason = "missing_ack"
                            check(len(wire.acks) == len(COINS) * len(CHANNELS))
                            delay = 1
        except Exception:
            # The WebSocket exception and raw payload can contain private fields.
            if time.monotonic() >= end:
                break
            writer.emit(dict(kind="gap", reason=reason))
            await asyncio.sleep(min(delay, max(0, end - time.monotonic())))
            delay = min(30, delay * 2)
    writer.emit(dict(kind="end"))


def summary(path: Path) -> dict:
    h = hashlib.sha256()
    state = QueueState()
    counts, gaps, excluded = Counter(), Counter(), Counter()
    per_coin = {c: Counter() for c in COINS}
    windows = {c: 0 for c in COINS}
    previous = 0
    start = 0
    fast = False
    for e in read_events(path):
        h.update(packed(e))
        kind, at = e["kind"], e["available_ms"]
        if not start:
            start = at
            fast = e.get("fast", False)
        if previous and previous < at:
            for coin in COINS:
                book, _ = state.book_at(coin, previous)
                if book:
                    valid_until = min(book["receipt_ns"] // MS + RECEIPT_MAX_MS, book["source_ms"] + SOURCE_MAX_MS)
                    windows[coin] += min(at, valid_until + 1) - previous
        previous = at
        state.push(e)
        counts[kind] += 1
        if kind == "book":
            c = per_coin[e["coin"]]
            c["books"] += 1
            c["both_sides_5plus"] += min(len(e["bids"]), len(e["asks"])) >= 5
            c["both_sides_20plus"] += min(len(e["bids"]), len(e["asks"])) >= 20
        if kind == "trade":
            per_coin[e["coin"]]["trades"] += 1
        if kind == "ack":
            per_coin[e["coin"]][e["channel"] + "_acks"] += 1
        if kind == "gap":
            gaps[e["reason"]] += 1
        if kind == "excluded":
            excluded[e["reason"]] += e["count"]
    check(0 < start < previous)
    for coin in COINS:
        per_coin[coin]["fresh_with_subscriptions_ms"] = windows[coin]
    return dict(
        **({"fast": True} if fast else {}),
        schema="pair_basis_public_queue_v1",
        live_authorized=False,
        complete_prints=None,
        actual_priority=None,
        private_fills=None,
        scorable=False,
        start_ms=start,
        end_ms=previous,
        duration_ms=previous - start,
        counts=counts,
        excluded=excluded,
        gaps=gaps,
        coins=per_coin,
        sha256=h.hexdigest(),
        all_symbols_observed=all(windows.values()),
        source_age_ms=SOURCE_MAX_MS,
        receipt_age_ms=RECEIPT_MAX_MS,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--verify", type=Path)
    mode.add_argument("--output", type=Path)
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--fast", action="store_true", help="request and require fast L2 acknowledgment")
    args = parser.parse_args()
    try:
        if args.output is not None:
            check(1 <= args.seconds <= 86400)
            args.output.mkdir(mode=0o700)
            with (args.output / "public.ndjson").open("xb", buffering=0) as stream:
                asyncio.run(collect(Writer(stream), args.seconds, args.fast))
                os.fsync(stream.fileno())
            result = summary(args.output)
            with (args.output / "summary.json").open("xb") as dest:
                dest.write(packed(result))
        else:
            result = summary(args.verify)
            check((args.verify / "summary.json").read_bytes() == packed(result))
        print(json.dumps({k: result[k] for k in ("counts", "gaps", "excluded", "all_symbols_observed", "scorable")}))
        return 0 if result["all_symbols_observed"] and not result["gaps"] else 1
    except Exception:
        print('{"status":"invalid_public_queue_evidence","live_authorized":false}')
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
