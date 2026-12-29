"""Offline tests only. Synthetics do not use private orders or exchange connectivity."""

import io
import json
import unittest
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory

if __package__:
    from . import pair_basis_public_queue as q
else:
    import pair_basis_public_queue as q

SYMBOL = "xyz:AMZN"
T = 50_000
MS = q.MS


def packet(channel, data):
    return json.dumps({"channel": channel, "data": data})


def subscribe(wire, channel, **extra):
    sub = dict(type=channel, coin=SYMBOL, **extra)
    return wire.decode(packet("subscriptionResponse", dict(method="subscribe", subscription=sub)), T)


def level(px):
    return dict(px=px, sz="0.1", n=3)


def book(ts=T):
    return packet("l2Book", dict(coin=SYMBOL, time=ts, levels=[[level("10"), level("8")], [level("11"), level("12")]]))


def trade(ts=T + 200, side="sell", px="10"):
    return dict(kind="trade", coin=SYMBOL, source_ms=ts, aggressor=side, px=px, qty="0.08")


def tape(*extra):
    w = q.Wire()
    stream = io.BytesIO()
    writer = q.Writer(stream)

    def emit(dt, row):
        n = (T + dt) * MS
        writer.emit(row, (n, n - 100), (n + 1, n - 99))

    emit(-10, dict(kind="start"))
    emit(-9, dict(kind="connected"))
    for channel in q.CHANNELS:
        emit(-8, subscribe(w, channel)[0])
    emit(0, w.decode(book(), T)[0])
    for t, row in extra:
        emit(t, row)
    emit(600, dict(kind="end"))
    return [json.loads(line) for line in stream.getvalue().splitlines()]


class Queue(unittest.TestCase):
    def test_native_ack(self):
        w = q.Wire(True)
        with self.assertRaises(ValueError):
            subscribe(w, "l2Book", fast=False)
        with self.assertRaises(ValueError):
            subscribe(w, "l2Book", fast=True, nSigFigs=5)
        subscribe(w, "l2Book", fast=True, nSigFigs=None, mantissa=None)
        self.assertEqual(w.decode(book(), T)[0]["bids"][0][2], 3)
        with self.assertRaises(ValueError):
            subscribe(w, "l2Book", fast=True)

    def test_duplicate_book_does_not_refresh_on_reconnect(self):
        w = q.Wire()
        subscribe(w, "l2Book")
        w.decode(book(), T)
        new = q.Wire()
        new.books = w.books
        subscribe(new, "l2Book")
        self.assertEqual(new.decode(book(), T + 1)[0]["reason"], "duplicate_book")
        with self.assertRaises(ValueError):
            new.decode(book(T - 1), T + 2)
        with self.assertRaises(ValueError):
            new.decode(book().replace('"10"', '"11"'), T + 2)

    def test_redaction_dedup_and_old_trades(self):
        w = q.Wire()
        subscribe(w, "trades")
        x = dict(coin=SYMBOL, time=T + 1, tid=32, side="A", px="10", sz="0.08", users=["mock"], hash="mock")
        older = dict(x, time=T - 1)
        r = w.decode(packet("trades", [older, x, x]), T + 1)
        self.assertEqual(r[0], trade(T + 1))
        self.assertEqual({z["reason"] for z in r[1:]}, {"duplicate_trade", "before_subscription"})
        self.assertNotIn(b"mock", q.packed(r[0]))
        with self.assertRaises(ValueError):
            w.decode(packet("trades", [dict(x, side="B")]), T + 2)

    def test_visibility(self):
        rows = tape()
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "8", T + 2)["visible_ahead"], "0.1")
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "9", T + 2)["visible_ahead"], "0")
        self.assertEqual(q.queue_at(rows, SYMBOL, "sell", "11", T + 2)["visible_ahead"], "0.1")
        for side, px in [("buy", "7"), ("sell", "13")]:
            view = q.queue_at(rows, SYMBOL, side, px, T + 2)
            self.assertEqual(view["reason"], "unknown_queue")
            self.assertIsNone(view["visible_ahead"])
            self.assertIsNone(view["actual_priority"])
            self.assertEqual(view["zero_ahead"], "0")
        self.assertEqual(q.queue_at(rows, SYMBOL, "sell", "10", T + 2)["reason"], "post_cross")

    def test_age_and_decode_delay(self):
        rows = tape()
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "8", T)["reason"], "missing_depth")
        self.assertIsNone(q.queue_at(rows, SYMBOL, "buy", "8", T + 500)["reason"])
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "8", T + 501)["reason"], "stale_receipt")
        rows[4]["source_ms"] -= 1501
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "8", T + 1)["reason"], "stale_source")

    def test_missing_ack_gap_reconnect(self):
        rows = tape((30, dict(kind="gap", reason="idle")), (40, dict(kind="connected")))
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "10", T + 32)["reason"], "disconnected")
        self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "10", T + 42)["reason"], "missing_trade_subscription")
        self.assertIn("disconnected", q.audit_window(rows, SYMBOL, "buy", "10", T + 10, T + 50)["evidence_gaps"])

    def test_reject_temporal_or_schema_corruption(self):
        for changes in [
            dict(source_ms=T + 1),
            dict(available_ms=T),
            dict(seq=8),
            dict(extra="untrusted"),
            dict(available_ns=(T + 150) * MS, available_ms=T + 150),
            dict(bids=[["10", "1", True]]),
        ]:
            rows = tape()
            rows[4].update(changes)
            with self.assertRaises(ValueError):
                q.queue_at(rows, SYMBOL, "buy", "10", T + 250)

    def test_only_exact_opposite_prints_and_never_actual_fills(self):
        rows = tape((210, trade()), (211, trade(side="buy")), (212, trade(px="11")))
        ms, row = q.replay_print(rows[5])
        self.assertEqual((ms, row["slot"], row["seq"]), (T + 211, "arcus_xyz_amzn", 6))
        result = q.audit_window(rows, SYMBOL, "buy", "10", T + 50, T + 350)
        self.assertEqual(result["observed_opposite_at_price"], "0.08")
        self.assertEqual(result["evidence_gaps"], [])
        self.assertIsNone(result["actual_filled_qty"])
        self.assertIsNone(result["complete_prints"])

    def test_shared_millisecond_does_not_rewind_or_change_arrival_queue(self):
        update = dict(
            kind="book", coin=SYMBOL, source_ms=T + 180, bids=[["10", "7", 3], ["9", "4", 2]], asks=[["11", "0.1", 1]]
        )
        for batch in ((trade(), update, trade()), (update, trade(), trade())):
            rows = tape(*[(210, row) for row in batch])
            r = q.audit_window(rows, SYMBOL, "buy", "10", T + 100, T + 400)
            self.assertEqual(r["initial_visible_ahead"], "0.1")
            self.assertEqual(r["observed_opposite_at_price"], "0.16")
            self.assertEqual(r["evidence_gaps"], [])
            self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "9", T + 210)["visible_ahead"], "0")
            self.assertEqual(q.queue_at(rows, SYMBOL, "buy", "9", T + 211)["visible_ahead"], "4")

    def test_boundary_prints_and_through_trade(self):
        for t, row, reason in [
            (105, trade(T + 100), "ambiguous_print_at_arrival"),
            (310, trade(T + 300), "ambiguous_print_at_cancel"),
            (205, trade(px="9"), "unmodeled_through_trade"),
            (350, trade(), "late_cancel_print"),
        ]:
            r = q.audit_window(tape((t, row)), SYMBOL, "buy", "10", T + 100, T + 300)
            self.assertEqual(r["evidence_gaps"], [reason])
            self.assertEqual(r["observed_opposite_at_price"], "0")

    def test_tape_integrity(self):
        rows = tape((210, trade()))
        with TemporaryDirectory() as dest:
            p = Path(dest) / "public.ndjson"
            p.write_bytes(b"".join(map(q.packed, rows)))
            d = q.summary(Path(dest))
            self.assertFalse(d["scorable"])
            self.assertEqual(d["coins"][SYMBOL]["fresh_with_subscriptions_ms"], 500)
            self.assertFalse(d["all_symbols_observed"])
            changed = deepcopy(rows)
            changed[5]["users"] = ["mock"]
            for v in [rows[:-1], changed, rows[:3] + rows[4:]]:
                p.write_bytes(b"".join(map(q.packed, v)))
                with self.assertRaises(ValueError):
                    q.summary(Path(dest))


if __name__ == "__main__":
    unittest.main()
