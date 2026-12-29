"""Offline synthetic Arcus messages. No private payloads or live connections."""

import asyncio
import json
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

if __package__:
    from . import pair_basis_arcus_stream as a
else:
    import pair_basis_arcus_stream as a

BASE = 1_800_000_000_000
RX = BASE * a.MS
US = BASE * 1000
SYMBOL = "AMZN"
HELLO = '{"type":"connected"}'


def frame(channel, payload, kind="channel_data", market="AMZN-USD", **extra):
    return json.dumps(dict(type=kind, channel=channel, id=market, contents=payload, **extra))


def snapshot(**changes):
    data = dict(
        timestamp=US - 200_000,
        bids=[["10", "2"], ["9.5", "3"]],
        asks=[["11", "0.5"], ["11.01", "3"]],
        lastSequenceId=10,
        globalSequenceId=40,
    )
    return {**data, **changes}


def trade(**changes):
    data = dict(
        marketDisplayName="AMZN-USD",
        marketId=1,
        side="BUY",
        price="10.5",
        size="0.1",
        timestamp=US + 10,
        tradeId="synthetic",
        makerAddress="redacted",
        takerOrderId="redacted",
    )
    return {**data, **changes}


def admit(book: dict | None = None):
    w = a.Wire()
    rows = w.decode(HELLO, RX)
    rows.extend(w.decode(frame(a.L2, snapshot() if book is None else book, "subscribed"), RX))
    rows.extend(w.decode(frame(a.TRADES, {}, "subscribed"), RX))
    return w, rows


def stamp(row: dict, wall=RX, delay=0):
    return dict(row, wall_ns=wall, mono_ns=wall - 1_000, available_ns=wall + delay)


class Projection(unittest.TestCase):
    def test_public_fields_only(self):
        requests = [json.loads(r) for r in a._requests()]
        self.assertEqual(len(requests), 20)
        self.assertEqual({q["id"] for q in requests}, set(a.MARKETS))
        for q in requests:
            self.assertEqual(q["type"], "subscribe")
            self.assertIn(q["channel"], a.CHANNELS)
            self.assertEqual(q.get("nLevels"), 20 if q["channel"] == a.L2 else None)
        w, rows = admit()
        self.assertEqual([row["kind"] for row in rows], ["connected", "ack", "book", "ack"])
        trades = w.decode(frame(a.TRADES, [trade(), trade(tradeId="second")]), RX + a.MS)
        self.assertEqual(len(trades), 2)
        for t in trades:
            self.assertEqual(set(t), {"symbol", "kind", "source_us", "source_ms", "px", "qty", "side"})
            self.assertEqual(t["source_ms"], BASE)
        self.assertNotIn("redacted", json.dumps(trades))
        self.assertNotIn("synthetic", json.dumps(trades))

    def test_snapshot_and_pre_subscription_prints_excluded(self):
        w = a.Wire()
        w.decode(HELLO, RX)
        batch = w.decode(frame(a.TRADES, [trade()], "subscribed"), RX)
        self.assertEqual([r["kind"] for r in batch], ["ack", "excluded"])
        older = w.decode(frame(a.TRADES, [trade(timestamp=US - 1)]), RX)
        self.assertEqual(older[0]["reason"], "before_subscription")

    def test_duplicate_and_conflict(self):
        w, _ = admit()
        self.assertEqual(w.decode(frame(a.L2, snapshot()), RX)[0]["reason"], "duplicate_book")
        printed = frame(a.TRADES, [trade()])
        w.decode(printed, RX + a.MS)
        self.assertEqual(w.decode(printed, RX + a.MS)[0]["reason"], "duplicate_trade")
        for f in [
            frame(a.TRADES, [trade(size="0.2")]),
            frame(a.TRADES, [trade(timestamp=US + 2)]),
            frame(a.TRADES, [trade(marketDisplayName="META-USD")]),
            frame(a.TRADES, [trade(marketId=2)]),
            frame(a.TRADES, [trade(timestamp=US + 1001)]),
            frame(a.L2, snapshot(asks=[["12", "2"]])),
        ]:
            with self.assertRaises(ValueError):
                w.decode(f, RX + a.MS)

    def test_no_unsolicited_book_or_empty_subscription(self):
        for bad in [
            frame(a.L2, snapshot()),
            frame(a.TRADES, [trade()]),
            frame(a.L2, {}, "subscribed"),
            frame(a.L2, snapshot(), "subscribed", sigFigs=3),
            frame(a.L2, snapshot(), "subscribed", market="NVDA-USD"),
            '{"type":"channel_data","type":"subscribed"}',
            HELLO,
        ]:
            w = a.Wire()
            w.decode(HELLO, RX)
            with self.assertRaises((ValueError, KeyError)):
                w.decode(bad, RX)

    def test_monotone_full_snapshots_may_jump(self):
        w, _ = admit()
        row = w.decode(
            frame(a.L2, snapshot(lastSequenceId=88, globalSequenceId=405, timestamp=US - 5000, bids=[["10", "3"]])), RX
        )[0]
        self.assertEqual(row["bids"], [["10", "3"]])
        for changes in ({"lastSequenceId": 87}, {"globalSequenceId": 404}, {"timestamp": US - 6000}):
            data = dict(lastSequenceId=89, globalSequenceId=408, timestamp=US)
            data.update(changes)
            with self.assertRaises(ValueError):
                w.decode(frame(a.L2, snapshot(**data)), RX)

    def test_bad_values_reject_entire_snapshot(self):
        for changes in (
            {"bids": [["10", "1"], ["10", "2"]]},
            {"asks": []},
            {"asks": [["10", "1"]]},
            {"asks": [["99", "0"]]},
            {"timestamp": US + 1},
            {"timestamp": BASE},
            {"timestamp": True},
            {"bids": [["10", "NaN"]]},
            {"bids": [["10", "1", "2"]]},
            {"bids": [["-1", "1"]]},
            {"asks": [[str(i), "2"] for i in range(11, 32)]},
        ):
            with self.assertRaises(ValueError):
                admit(snapshot(**changes))


class Causality(unittest.TestCase):
    def test_repeated_snapshot_never_extends_receipt_lifetime(self):
        wire, events = admit()
        state = a.ArcusState()
        for e in events:
            state.push(stamp(e))
        for e in wire.decode(frame(a.L2, snapshot()), RX + 249 * a.MS):
            state.push(stamp(e, RX + 249 * a.MS))
        self.assertEqual(state.book_at(SYMBOL, BASE + 251)[1], "stale_receipt")

    def test_same_local_sequence_with_new_exchange_clock_is_new_snapshot(self):
        wire, events = admit()
        state = a.ArcusState()
        for e in events:
            state.push(stamp(e))
        update = frame(a.L2, snapshot(globalSequenceId=60, timestamp=US + 10_000))
        for e in wire.decode(update, RX + 249 * a.MS):
            state.push(stamp(e, RX + 249 * a.MS))
        self.assertIsNone(state.book_at(SYMBOL, BASE + 251)[1])

    def test_both_acks_and_decode_clock_required(self):
        _, events = admit()
        state = a.ArcusState()
        for row in events[:-1]:
            state.push(stamp(row))
        self.assertEqual(state.book_at(SYMBOL, BASE)[1], "missing_trade_subscription")
        state.push(stamp(events[-1], delay=1))
        with self.assertRaises(ValueError):
            state.book_at(SYMBOL, BASE)
        self.assertIsNotNone(state.book_at(SYMBOL, BASE + 250)[0])
        self.assertEqual(state.book_at(SYMBOL, BASE + 251)[1], "stale_receipt")

    def test_source_age_unknown_and_expired(self):
        for source, expected in [(None, "missing_source"), (US - 1_250_000, None), (US - 1_250_001, "stale_source")]:
            state = a.ArcusState()
            for row in admit(snapshot(timestamp=source))[1]:
                state.push(stamp(row))
            self.assertEqual(state.book_at(SYMBOL, BASE)[1], expected)

    def test_reconnect_drops_books_and_acks(self):
        _, rows = admit()
        state = a.ArcusState()
        for row in rows:
            state.push(stamp(row))
        state.push(stamp(dict(kind="disconnect", reason="timeout")))
        self.assertEqual(state.book_at(SYMBOL, BASE)[1], "disconnected")
        state.push(stamp(rows[0]))
        state.push(stamp(rows[-1]))
        self.assertEqual(state.book_at(SYMBOL, BASE)[1], "missing_depth")
        with self.assertRaises(ValueError):
            state.push(stamp(rows[2]))

    def test_reject_added_keys_clock_error_and_mismatched_source(self):
        _, rows = admit()
        for changes in ({"extra": "bad"}, {"available_ns": RX - 1}, {"mono_ns": 1}, {"source_ms": BASE}):
            state = a.ArcusState()
            for event in rows[:2]:
                state.push(stamp(event))
            with self.assertRaises(ValueError):
                state.push({**stamp(rows[2]), **changes})


class Socket(unittest.IsolatedAsyncioTestCase):
    async def test_silent_single_book_ends_socket(self):
        handshake = [HELLO]
        for market in a.MARKETS:
            handshake.append(frame(a.L2, snapshot(), "subscribed", market))
            handshake.append(frame(a.TRADES, {}, "subscribed", market))
        receive = AsyncMock(side_effect=[*handshake, TimeoutError()])
        socket = SimpleNamespace(send=AsyncMock(), recv=receive)
        tape = []
        with patch.object(a.time, "time_ns", return_value=RX):
            reason = await a._session(socket, asyncio.get_running_loop().time() + 5, tape.append)
        self.assertEqual(reason, "missing_book")
        self.assertEqual(sum(e["kind"] == "ack" for e in tape), 20)
        self.assertEqual(sum(e["kind"] == "book" for e in tape), 10)

    async def test_handshake_requires_full_ack_set(self):
        socket = SimpleNamespace(send=AsyncMock(), recv=AsyncMock(side_effect=[HELLO, TimeoutError()]))
        tape = []
        reason = await a._session(socket, asyncio.get_running_loop().time() + 5, tape.append)
        self.assertEqual(reason, "missing_ack")
        self.assertEqual([e["kind"] for e in tape], ["connected"])

    async def _run(self, connect, emit):
        # Synthetic socket connectors keep these tests independent of websocket installations.
        client = SimpleNamespace(connect=connect, WebSocketException=EOFError)
        tls = SimpleNamespace(cert_store_stats=lambda: {"x509_ca": 1})
        slowdown = AsyncMock()
        with (
            patch.object(a.ssl, "create_default_context", return_value=tls),
            patch.object(a.asyncio, "sleep", slowdown),
            patch.object(a.importlib, "import_module", return_value=client),
        ):
            await a.capture(asyncio.get_running_loop().time() + 1, emit)

    async def test_disconnect_before_close_and_reconnect(self):
        events = []
        first = SimpleNamespace(
            send=AsyncMock(),
            recv=AsyncMock(side_effect=[HELLO, "{}"]),
            close=AsyncMock(side_effect=lambda: events.append("closed")),
        )
        second = SimpleNamespace(
            send=AsyncMock(), recv=AsyncMock(side_effect=asyncio.CancelledError), close=AsyncMock()
        )
        connector = AsyncMock(side_effect=[first, second])
        with self.assertRaises(asyncio.CancelledError):
            await self._run(connector, lambda e: events.append(e["kind"]))
        self.assertEqual(events, ["connected", "disconnect", "closed"])
        self.assertEqual(first.send.await_count, 20)
        self.assertEqual(second.send.await_count, 20)
        second.close.assert_awaited_once()

    async def test_storage_failure_never_reconnects(self):
        socket = SimpleNamespace(send=AsyncMock(), recv=AsyncMock(return_value=HELLO), close=AsyncMock())
        connector = AsyncMock(return_value=socket)

        def fail(_):
            raise OSError("synthetic")

        with self.assertRaisesRegex(RuntimeError, "arcus_sink_failed"):
            await self._run(connector, fail)
        connector.assert_awaited_once()
        socket.close.assert_awaited_once()


if __name__ == "__main__":
    unittest.main()
