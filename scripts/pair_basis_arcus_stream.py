"""Anonymous Arcus depth and print snapshots for the offline paired study.

Only public, allowlisted fields leave Wire. Every L2 message replaces the whole
visible book. Sequence gaps on this channel are normal, unlike book deltas.
See https://docs.arcus.xyz/api-reference/websocket#resyncing-the-order-book
"""

from __future__ import annotations

import asyncio
import importlib
import json
import math
import re
import ssl
import time
from collections.abc import Callable
from decimal import Decimal

ENDPOINT = "wss://api.arcus.xyz/v1/ws"
SYMBOLS = tuple("AMZN COIN HOOD MSFT PLTR TSLA AMD GOOGL META MSTR".split())
MARKETS = {f"{s}-USD": s for s in SYMBOLS}
L2 = "l2Orderbook"
TRADES = "trades"
CHANNELS = (L2, TRADES)
RECEIPT_MAX_MS = 250
SOURCE_MAX_MS = 1250
MS = 1_000_000
BASE = {"kind", "wall_ns", "mono_ns", "available_ns"}
SOURCE = {"symbol", "source_ms", "source_us"}
FIELDS = {
    "connected": set(),
    "ack": {"symbol", "channel"},
    "book": SOURCE | {"bids", "asks", "last_sequence", "global_sequence"},
    "trade": SOURCE | {"px", "qty", "side"},
    "excluded": {"symbol", "reason", "count"},
    "disconnect": {"reason"},
}
GAPS = {"transport", "timeout", "missing_ack", "missing_book", "invalid_frame"}
SKIPS = {"trade_snapshot", "duplicate_book", "duplicate_trade", "before_subscription"}


def _check(condition: object) -> None:
    if not condition:
        raise ValueError("invalid_arcus_evidence")


def _positive(x) -> int:
    _check(type(x) is int and 0 < x < 2**63)
    return x


def _amount(token) -> str:
    _check(isinstance(token, str) and re.fullmatch(r"(?:0|[1-9][0-9]{0,14})(?:\.[0-9]{1,18})?", token))
    _check(Decimal(token) > 0)
    return token


def _unique(pairs):
    obj = dict(pairs)
    _check(len(obj) == len(pairs))
    return obj


def _levels(rows: list, descending: bool) -> list:
    _check(type(rows) is list and 1 <= len(rows) <= 20)
    previous = None
    for row in rows:
        _check(type(row) is list and len(row) == 2)
        price = Decimal(_amount(row[0]))
        _amount(row[1])
        if previous is not None:
            _check(previous > price if descending else previous < price)
        previous = price
    return rows


def _book(e: dict, previous: dict | None) -> bool:
    """Return false on an exact retransmission. Never refresh its receive age."""
    b, a = _levels(e["bids"], True), _levels(e["asks"], False)
    _check(Decimal(b[0][0]) < Decimal(a[0][0]))
    seq, global_id = _positive(e["last_sequence"]), _positive(e["global_sequence"])
    if previous is None:
        return True
    _check(seq >= previous["last_sequence"] and global_id >= previous["global_sequence"])
    old, new = previous["source_us"], e["source_us"]
    if old is not None and new is not None:
        _check(new >= old)
    if seq == previous["last_sequence"]:
        _check(b == previous["bids"] and a == previous["asks"])
    if global_id == previous["global_sequence"]:
        _check(seq == previous["last_sequence"] and new == old)
        return False
    return True


def _source(source_us: int | None, wall_ns: int) -> dict:
    if source_us is None:
        return dict(source_us=None, source_ms=None)
    _check(10**15 <= _positive(source_us) < 10**16 and source_us * 1000 <= wall_ns)
    return dict(source_us=source_us, source_ms=source_us // 1000)


def _exclude(symbol: str, reason: str, count: int = 1) -> dict:
    return dict(kind="excluded", symbol=symbol, reason=reason, count=count)


class Wire:
    """One socket, one subscription epoch. No raw identifiers persist."""

    def __init__(self):
        self.connected = False
        self.acks: dict[tuple[str, str], int] = {}
        self.books: dict[str, dict] = {}
        self.trades: dict[str, int] = {}
        self.seen: dict[str, dict] = {}
        self.market_ids: dict[str, int] = {}

    def decode(self, wire: str | bytes, wall_ns: int) -> list[dict]:
        packet = json.loads(wire, object_pairs_hook=_unique)
        kind = packet["type"]
        if kind == "connected":
            _check(not self.connected)
            self.connected = True
            return [dict(kind="connected")]
        _check(self.connected and kind in ("subscribed", "channel_data"))
        symbol, channel = MARKETS[packet["id"]], packet["channel"]
        _check(channel in CHANNELS)
        payload = packet["contents"]
        result = []
        key = symbol, channel
        if kind == "subscribed":
            _check(key not in self.acks)
            self.acks[key] = wall_ns
            result.append(dict(kind="ack", symbol=symbol, channel=channel))
            if channel == TRADES:
                # An initial list, if supplied, is history and not eligible for execution.
                _check(payload == {} or isinstance(payload, list))
                if payload:
                    result.append(_exclude(symbol, "trade_snapshot", len(payload)))
                return result
        _check(key in self.acks)
        if channel == L2:
            _check(packet.get("sigFigs") is None and packet.get("roundStep") is None)
            e = dict(
                kind="book",
                symbol=symbol,
                last_sequence=payload["lastSequenceId"],
                global_sequence=payload["globalSequenceId"],
                bids=payload["bids"],
                asks=payload["asks"],
                **_source(payload.get("timestamp"), wall_ns),
            )
            if _book(e, self.books.get(symbol)):
                self.books[symbol] = e
                result.append(e)
            else:
                result.append(_exclude(symbol, "duplicate_book"))
            return result
        _check(isinstance(payload, list) and payload)
        for trade in payload:
            result.append(self._trade(symbol, trade, wall_ns))
        return result

    def _trade(self, symbol: str, trade: dict, wall_ns: int) -> dict:
        _check(MARKETS[trade["marketDisplayName"]] == symbol)
        market_id = _positive(trade["marketId"])
        _check(self.market_ids.setdefault(symbol, market_id) == market_id)
        _check(len(set(self.market_ids.values())) == len(self.market_ids))
        # For equal timestamps only, use the venue trade identity in memory.
        tid = trade["tradeId"]
        _check(isinstance(tid, str) and 0 < len(tid) <= 128)
        us = _positive(trade["timestamp"])
        row = dict(
            kind="trade",
            symbol=symbol,
            side={"BUY": "buy", "SELL": "sell"}[trade["side"]],
            px=_amount(trade["price"]),
            qty=_amount(trade["size"]),
            **_source(us, wall_ns),
        )
        if us * 1000 < self.acks[symbol, TRADES]:
            return _exclude(symbol, "before_subscription")
        _check(us >= self.trades.get(symbol, 0))
        if us > self.trades.get(symbol, 0):
            self.seen[symbol] = {}
            self.trades[symbol] = us
        if tid in self.seen[symbol]:
            _check(row == self.seen[symbol][tid])
            return _exclude(symbol, "duplicate_trade")
        self.seen[symbol][tid] = row
        return row


class ArcusState:
    """Consume every event in receipt order through a cut, including disconnects."""

    def __init__(self):
        self.at = self.wall = self.mono = self.ready = 0
        self.online = False
        self.offset: int | None = None
        self.books: dict[str, dict] = {}
        self.acks: dict[tuple[str, str], int] = {}
        self.trades: dict[str, int] = {}

    def push(self, e: dict) -> None:
        kind = e["kind"]
        _check(kind in FIELDS and set(e) == BASE | FIELDS[kind])
        wall, mono, ready = map(_positive, (e["wall_ns"], e["mono_ns"], e["available_ns"]))
        _check(wall >= self.wall and mono >= self.mono and ready >= max(wall, self.ready))
        if self.offset is None:
            self.offset = wall - mono
        _check(abs(wall - mono - self.offset) <= 100 * MS)
        self.wall, self.mono, self.ready = wall, mono, ready
        self.at = (ready + MS - 1) // MS
        if kind in ("connected", "disconnect"):
            if kind == "connected":
                _check(not self.online)
            else:
                _check(e["reason"] in GAPS)
            self.online = kind == "connected"
            self.books.clear()
            self.acks.clear()
            self.trades.clear()
            return
        symbol = e["symbol"]
        _check(self.online and symbol in SYMBOLS)
        if kind == "ack":
            key = symbol, e["channel"]
            _check(e["channel"] in CHANNELS and key not in self.acks)
            self.acks[key] = wall
            return
        if kind == "excluded":
            _check(e["reason"] in SKIPS and _positive(e["count"]))
            _check((symbol, L2 if e["reason"] == "duplicate_book" else TRADES) in self.acks)
            return
        _check(e["source_ms"] is None or type(e["source_ms"]) is int)
        _check(_source(e["source_us"], wall)["source_ms"] == e["source_ms"])
        if kind == "book":
            _check((symbol, L2) in self.acks and _book(e, self.books.get(symbol)))
            self.books[symbol] = e
        else:
            _check((symbol, TRADES) in self.acks and _positive(e["source_us"]))
            _check(e["source_us"] * 1000 >= self.acks[symbol, TRADES])
            _check(e["source_us"] >= self.trades.get(symbol, 0))
            _check(e["side"] in ("buy", "sell") and _amount(e["px"]) and _amount(e["qty"]))
            self.trades[symbol] = e["source_us"]

    def book_at(self, symbol: str, arrival_ms: int) -> tuple[dict | None, str | None]:
        _check(symbol in SYMBOLS and _positive(arrival_ms) >= self.at)
        if not self.online:
            return None, "disconnected"
        if (symbol, TRADES) not in self.acks:
            return None, "missing_trade_subscription"
        book = self.books.get(symbol)
        if book is None:
            return None, "missing_depth"
        if book["source_us"] is None:
            return None, "missing_source"
        if arrival_ms * MS - book["wall_ns"] > RECEIPT_MAX_MS * MS:
            return None, "stale_receipt"
        if arrival_ms - book["source_ms"] > SOURCE_MAX_MS:
            return None, "stale_source"
        return book, None


def _stamp(row: dict, clock: tuple[int, int]) -> dict:
    return dict(row, wall_ns=clock[0], mono_ns=clock[1], available_ns=time.time_ns())


def _requests():
    for market in MARKETS:
        for channel in CHANNELS:
            message: dict[str, object] = {"type": "subscribe", "channel": channel, "id": market}
            if channel == L2:
                message["nLevels"] = 20
            yield json.dumps(message)


def _publish(emit, event, clock):
    # Storage or consumer exceptions must escape the reconnect loop, even OSError.
    try:
        emit(_stamp(event, clock))
    except Exception as exc:
        raise RuntimeError("arcus_sink_failed") from exc


async def _session(ws, end, emit) -> str | None:
    # One busy stream must not keep missing subscriptions alive indefinitely.
    loop = asyncio.get_running_loop()
    parser = Wire()
    for request in _requests():
        await ws.send(request)
    handshake_by = loop.time() + 12
    active = {symbol: loop.time() for symbol in SYMBOLS}
    while loop.time() < end:
        ready = len(parser.acks) == len(CHANNELS) * len(SYMBOLS)
        watchdog = min(active.values()) + 5 if ready else handshake_by
        if loop.time() >= watchdog:
            return "missing_book" if ready else "missing_ack"
        try:
            async with asyncio.timeout_at(watchdog):
                wire = await ws.recv()
                clock = time.time_ns(), time.monotonic_ns()
        except TimeoutError:
            return "missing_book" if ready else "missing_ack"
        try:
            batch = parser.decode(wire, clock[0])
        except (ValueError, LookupError, AttributeError, TypeError, ArithmeticError, RecursionError):
            return "invalid_frame"
        for event in batch:
            _publish(emit, event, clock)
            if event["kind"] == "book":
                active[event["symbol"]] = loop.time()
    return None


async def capture(end: float, emit: Callable[[dict], None]) -> None:
    """Stop at absolute asyncio time end. Never retry a failed evidence sink."""
    _check(math.isfinite(end))
    connect = importlib.import_module("websockets.asyncio.client").connect
    ws_error = importlib.import_module("websockets.exceptions").WebSocketException
    context = ssl.create_default_context()
    if not context.cert_store_stats()["x509_ca"]:
        context.load_verify_locations(cafile=importlib.import_module("certifi").where())
    loop = asyncio.get_running_loop()
    delay = 1
    while loop.time() < end:
        started = loop.time()
        ws = None
        try:
            try:
                async with asyncio.timeout_at(end):
                    ws = await connect(
                        ENDPOINT,
                        ssl=context,
                        proxy=None,
                        open_timeout=8,
                        close_timeout=1,
                        max_size=1 << 20,
                        max_queue=64,
                        ping_interval=10,
                        ping_timeout=5,
                    )
                    reason = await _session(ws, end, emit)
                    if reason is None:
                        return
            except TimeoutError:
                if loop.time() >= end:
                    return
                reason = "timeout"
            except (OSError, EOFError, ws_error):
                reason = "transport"
            # A close handshake can take seconds. Invalidate depth before it begins.
            _publish(emit, dict(kind="disconnect", reason=reason), (time.time_ns(), time.monotonic_ns()))
        finally:
            if ws is not None:
                try:
                    await ws.close()
                except (OSError, EOFError, ws_error):
                    pass
        if loop.time() - started > 60:
            delay = 1
        await asyncio.sleep(max(0, min(end - loop.time(), delay)))
        delay = min(30, delay * 2)
