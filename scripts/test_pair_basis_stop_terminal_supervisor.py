"""Synthetic signed 429 windows with a delayed stop handler. No signal or network."""

import importlib.util
import re
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_e4_http as http
import pair_basis_e4_orders as orders
import pair_basis_e4_witness as witness
import pair_basis_egress as wire
from test_pair_basis_e4_witness import _both, _packet
from test_pair_basis_stop_terminal import Synthetic, timed_bundle


def _delay_handler(record):
    start = record["timing"]["before_ns"]
    mark = record["orders"]["frames"][0]
    assert orders.MARK.unpack(bytes.fromhex(mark["frame_hex"])) == (b"AE44", start, 1)
    mark.update(_packet(orders.MARK.pack(b"AE44", start + 100, 1), start + 100))
    return start


def _earlier_attempt(record, *, crossing=False, headers=True, status=200, action=False):
    """Move one synthetic runner attempt before AE44, optionally spanning dispatch."""
    start = _delay_handler(record)
    attempt = start - 1 if crossing else start + 10
    observed = start + 20
    frames = record["meter"]["window"]["frames"]
    first = next(f for f in frames if f["source"] == 0)
    magic, seq, _, kind, cost = wire.FRAME.unpack(bytes.fromhex(first["frame_hex"]))
    assert (magic, kind, cost) == (b"AE41", 4, 2)
    method, endpoint = (2, 4) if action else (1, 5)
    if action:
        kind, cost = 12, 0
    first.update(_packet(wire.FRAME.pack(magic, seq, attempt, kind, cost), attempt))
    frames.sort(key=lambda f: f["received_ns"])
    if headers:
        reply = http.HEADER.pack(b"AE46", seq, attempt, observed, kind, endpoint, status)
        sibling = witness.HEADER.pack(b"AE47", seq, attempt, observed, 0, kind, method, endpoint, 0, 255, 255, status)
        record["http"]["frames"].insert(0, _packet(reply, observed + 1))
        record["witness"]["frames"].insert(0, _packet(sibling, observed + 2))


def _move_receipt_after_gap(record, index, receipt):
    """Turn an earlier slot's direct confirmation into a phase 2 recovery."""
    at = receipt.attempt_ns
    frames = record["meter"]["window"]["frames"]
    (frame,) = [
        f for f in frames if f["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] == receipt.seq
    ]
    frame.update(_packet(wire.FRAME.pack(b"AE41", receipt.seq, at + 2, 4, 2), at + 2))
    frames.sort(key=lambda f: f["received_ns"])
    _both(record, index, attempt_ns=at + 2, observed_ns=at + 3)
    frames = record["orders"]["frames"]
    for frame in frames:
        raw = bytes.fromhex(frame["frame_hex"])
        if len(raw) != orders.ORDER.size:
            continue
        magic, seq, sent, _, code, slot, leg, phase, qty, fill = orders.ORDER.unpack(raw)
        if seq == receipt.parent_seq and phase == 5:
            gap = orders.ORDER.pack(magic, seq, sent, at, code, slot, leg, 2, 0, 0)
            final = orders.ORDER.pack(magic, seq, sent, at + 4, code, slot, leg, 6, qty, fill)
            frame.update(_packet(final, at + 4))
            frames.append(_packet(gap, at))
            frames.sort(key=lambda f: f["received_ns"])
            return
    raise AssertionError("missing synthetic terminal")


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional external signature library")
class SupervisorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.records = timed_bundle()["records"]

    def evidence(self, *, residual=False):
        for _ in range(4):
            tmp = tempfile.TemporaryDirectory()
            self.addCleanup(tmp.cleanup)
            root = Path(tmp.name).resolve()
            if not re.search(r"(?i)w4[1-3]|sealed|holdout", str(root)):
                seed = self.records["partial_fill" if residual else "normal"]
                return Synthetic(root, seed, residual=residual)
        self.fail("unsuitable synthetic directory")

    def test_fenced_ws_labels_cannot_supply_or_overrule_independent_terminal(self):
        marker = "; arcus_fenced_ws_observation_only:primary:"
        for status, count, left, tag in (
            ("full", 2, "0", "filled"),
            ("partial", 1, "0.008", "partial"),
            ("zero", 0, "0.018", "canceled_zero"),
        ):
            s = self.evidence()
            if count < 2:
                s.order.update(status="CANCELED", remainingSize=left)
                del s.streams["fills"]["events"][count:]
                s.streams["fills"]["count"] = count
            s.session[-1]["reason"] += marker + "unproven:" + tag
            s.save()
            result = s.check()
            self.assertEqual(result["private_terminal"], status)
            self.assertFalse(any(result[k] for k in ("e4_credit", "live_authorized", "flat_verified")))
            s.streams["orders"]["events"].clear()
            s.streams["orders"]["count"] = 0
            s.save()
            with self.assertRaises(ValueError):
                s.check()

    def test_failed_stop_rejects_forged_duplicate_and_conflicting_local_labels(self):
        marker = "; arcus_fenced_ws_observation_only:"
        s = self.evidence()
        reason = s.session[-1]["reason"]
        for label in (
            "hedge:filled:filled",
            "primary:filled:partial",
            "primary:partial:partial",
            "primary:fake:filled",
            "primary:filled:filled; other",
            "primary:filled:filled" + marker + "primary:filled:filled",
        ):
            s.session[-1]["reason"] = reason + marker + label
            s.save()
            with self.assertRaises(ValueError):
                s.check()

    def test_signed_position_requires_strictly_completed_supervisor_dispatch(self):
        for residual in (False, True):
            s = self.evidence(residual=residual)
            stamp = s.record["timing"]
            stamp["after_ns"] = stamp["before_ns"] + 500
            for offset in (-1, 0, 1):
                with self.subTest(residual=residual, offset=offset):
                    s.ctx["initial_positions"]["observed_ns"] = stamp["after_ns"] + offset
                    s.save()
                    if offset <= 0:
                        with self.assertRaises(ValueError):
                            s.check()
                    else:
                        self.assertEqual(s.check()["private_terminal"], "full")

    def test_signed_supervisor_prefix_cannot_hide_earlier_throttle_or_pending_read(self):
        cases: tuple[dict[str, Any], ...] = (dict(status=429), dict(crossing=True), dict(headers=False))
        for opts in cases:
            with self.subTest(**opts):
                s = self.evidence()
                _earlier_attempt(s.record, **opts)
                s.save()
                with self.assertRaises(ValueError):
                    s.check()

    def test_supervisor_prefix_cannot_omit_an_unbound_single_order(self):
        s = self.evidence()
        _earlier_attempt(s.record, action=True)
        s.save()
        with self.assertRaises(ValueError):
            s.check()

    def test_supervisor_prefix_requires_all_receivers_already_listening(self):
        for side in ("orders", "http", "witness"):
            with self.subTest(side=side):
                s = self.evidence()
                s.record[side]["start_ns"] = _delay_handler(s.record) + 1
                s.save()
                with self.assertRaises(ValueError):
                    s.check()

    def test_supervisor_prefix_coherent_read_still_cannot_establish_flatness(self):
        s = self.evidence()
        _earlier_attempt(s.record)
        s.save()
        report = s.check()
        self.assertEqual(report["private_terminal"], "full")
        self.assertEqual(report["other_arcus_slots_blocked"], 22)
        self.assertFalse(any(report[k] for k in ("flat_verified", "e4_credit", "live_authorized")))

    def test_disputed_residual_cannot_borrow_a_missing_direct_or_recovery_receipt(self):
        for slot, recovery in ((37, False), (15, True)):
            s = self.evidence(residual=True)
            rows = witness.replay(s.record["witness"])
            index, receipt = next(
                (i, r) for i, r in enumerate(rows.values()) if r.scope == witness.RECEIPT and r.slot == slot
            )
            if recovery:
                _move_receipt_after_gap(s.record, index, receipt)
            s.save()
            self.assertEqual(s.check()["private_terminal"], "full")
            for status in (206, 404):
                with self.subTest(slot=slot, recovery=recovery, status=status):
                    _both(s.record, index, status=status)
                    s.save()
                    with self.assertRaises(ValueError):
                        s.check()
