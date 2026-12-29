"""Synthetic BBO tapes exercise public capture, expiry and causal replay."""

from __future__ import annotations

import asyncio
import json
import ssl
import tempfile
import unittest
from decimal import Decimal
from pathlib import Path
from unittest.mock import AsyncMock, Mock

if __package__:
    from . import pair_basis_public_fx as fx
    from . import pair_basis_public_fx_capture as capture
else:
    import pair_basis_public_fx as fx
    import pair_basis_public_fx_capture as capture

T = 1_700_000_000_000


def leg(name: str, t: int = T, bid: str = "0.9999", ask: str = "1.0001", seq: int = 2) -> dict:
    return {
        "market": name,
        "bid": bid,
        "ask": ask,
        "bid_qty": "2",
        "ask_qty": "4",
        "sequence": seq if "-" in name else None,
        "source_ns": t * fx.NS,
    }


class Prices(unittest.TestCase):
    def setUp(self):
        self.stream = fx.Stream()
        self.events = []
        self.rows = []
        self.put("start")
        for v, markets in fx.MARKETS.items():
            self.put("connect", v)
            for m in markets:
                self.put("quote", v, leg(m))

    def put(self, kind, venue=None, quote=None, reason=None, at=None):
        rx = (at or T + len(self.events)) * fx.NS
        r = {
            "kind": kind,
            "venue": venue,
            "quote": quote,
            "reason": reason,
            "received_ns": rx,
            "received_mono_ns": rx - 500,
            "available_ns": rx + 1,
            "index": len(self.events),
        }
        self.events.append(r)
        price = self.stream.step(r)
        self.rows.append(price)
        return price

    def test_separate_sides_and_visibility(self):
        last = self.rows[-1]
        self.assertIsNone(fx.asof(self.rows, T + 7))
        self.assertIs(fx.asof(self.rows, T + 8), last)
        self.assertEqual(Decimal(last["primary_bid"]), (Decimal(".9999") ** 2 + Decimal(".9999")) / 2)
        self.assertEqual(Decimal(last["hedge_ask"]), (Decimal("1.0001") ** 2 + Decimal("1.0001")) / 2)
        self.assertEqual(Decimal(last["worst_depeg_bps"]), Decimal("2.0001"))
        self.assertIs(fx.asof(self.rows, T + 60000), last)
        self.assertIsNone(fx.asof(self.rows, T + 60001))

    def test_no_gap_carry_or_partial_reconnect(self):
        self.put("disconnect", "okx", reason="timeout")
        self.assertIsNone(fx.asof(self.rows, T + 9))
        self.put("connect", "okx")
        for market in ["USDG-USDT", "USDC-USDT"]:
            self.assertNotEqual(self.put("quote", "okx", leg(market))["status"], "ok")
        self.assertEqual(self.put("quote", "okx", leg("USDT-USD"))["status"], "ok")
        self.assertIsNone(fx.asof(self.rows, T + 60001))

    def test_future_same_time_conflict_and_recovery(self):
        for t, bid in [(T + 200, "0.9999"), (T, "0.9998"), (T - 1, "0.9999"), (T, "0.9999")]:
            self.assertIsNone(self.put("quote", "kraken", leg("USDG/USD", t, bid))["primary_usd"])
        self.assertEqual(self.put("quote", "kraken", leg("USDG/USD", T + 1))["status"], "ok")

    def test_regressed_sequence_and_component_staleness(self):
        self.assertIsNone(self.put("quote", "okx", leg("USDC-USDT", T + 1, seq=1))["hedge_bid"])
        self.assertEqual(self.put("quote", "okx", leg("USDC-USDT", T + 2, seq=3), at=T + 60000)["status"], "expired")

    def test_wide_and_hidden_depeg(self):
        p = self.put("quote", "kraken", leg("USDG/USD", T + 1, "0.9987", "1.0013"))
        self.assertEqual(p["status"], "spread")
        p = self.put("quote", "kraken", leg("USDG/USD", T + 2, "0.9969", "0.9971"))
        self.assertEqual(p["status"], "depeg")
        self.assertIsNone(p["primary_ask"])

    def test_invalid_order_clock_and_bad_sequence(self):
        q = self.events[-1]
        for change in [
            {"index": 3},
            {"available_ns": q["received_ns"] - 1},
            {"received_mono_ns": T * fx.NS + 999 * fx.NS},
        ]:
            with self.assertRaises(ValueError):
                self.stream.step({**q, "index": len(self.events), "received_ns": q["available_ns"], **change})

    def test_sealed_tape_replay_and_gap(self):
        self.put("disconnect", "kraken", reason="closed")
        self.put("end")
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            tape = root / "events.ndjson"
            data = "".join(fx.canonical(r) + "\n" for r in self.events)
            tape.write_text(data)
            proof = fx._summarize(root)
            self.assertEqual(proof["valid_ms"], 1)
            (root / "manifest.json").write_text(fx.canonical(proof))
            self.assertEqual(list(fx.iter_fx(root)), self.rows)
            for changed in [
                data.replace('"bid_qty":"2"', '"bid_qty":"1"'),
                data[: data.rfind("\n", 0, -1) + 1],
                data + data,
            ]:
                tape.write_text(changed)
                with self.assertRaises(ValueError):
                    fx.verify(root)

    def test_kraken_timestamp_quantities_controls(self):
        q = {
            "bid": 1,
            "ask": "1.0001",
            "bid_qty": 3,
            "ask_qty": 4,
            "symbol": "USDG/USD",
            "timestamp": "2023-11-14T22:13:20.123456789Z",
        }

        def decode(**kw):
            return fx.decode("kraken", json.dumps({"channel": "ticker", "type": "update", "data": [{**q, **kw}]}))

        result = decode()
        self.assertIsNotNone(result)
        self.assertEqual((result or {})["source_ns"], T * fx.NS + 123_456_789)
        self.assertIsNone(fx.decode("kraken", '{"channel":"heartbeat"}'))
        for val in [dict(bid=True), dict(ask="NaN"), dict(ask_qty=0), dict(ask="0.5"), dict(symbol="USDG/USDT")]:
            with self.assertRaises(ValueError):
                decode(**val)

    def test_public_subscription_and_one_level(self):
        self.assertEqual(json.loads(capture.subscribe("kraken"))["params"]["event_trigger"], "bbo")
        msg = {
            "arg": json.loads(capture.subscribe("okx"))["args"][0],
            "data": [{"bids": [["1", "2", "0", "1"]], "asks": [["1.0001", "3", "0", "1"]], "seqId": 9, "ts": str(T)}],
        }
        self.assertEqual(fx.decode("okx", json.dumps(msg)), leg("USDG-USDT", bid="1", seq=9) | {"ask_qty": "3"})
        with self.assertRaises(ValueError):
            fx.decode("okx", '{"event":"bad","event":"subscribe"}')


class Network(unittest.IsolatedAsyncioTestCase):
    async def test_disconnect_before_retry(self):
        closed = asyncio.Event()
        ws = AsyncMock()
        ws.recv.return_value = '{"channel":"unknown"}'
        ws.close.side_effect = closed.set
        socket = AsyncMock(return_value=ws)
        with tempfile.TemporaryFile() as handle:
            log = capture.Recorder(handle)
            task = asyncio.create_task(capture.listen("kraken", log, socket, ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)))
            await asyncio.wait_for(closed.wait(), 1)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            handle.seek(0)
            rows = [json.loads(raw) for raw in handle]
            self.assertEqual(
                [(r["kind"], r["reason"]) for r in rows], [("connect", None), ("disconnect", "bad_message")]
            )
        ws.close.assert_awaited_once()

    async def test_storage_fault_does_not_retry(self):
        disk = Mock()
        disk.write.side_effect = OSError("fake write fault")
        ws = AsyncMock()
        socket = AsyncMock(return_value=ws)
        with self.assertRaisesRegex(RuntimeError, "fx_storage_failed"):
            await capture.listen("okx", capture.Recorder(disk), socket, ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT))
        socket.assert_awaited_once()
        ws.close.assert_awaited_once()
