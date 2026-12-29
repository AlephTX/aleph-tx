"""Synthetic AE43 and AE47 recovery links with no accounts or live transport."""

import copy
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_chain as chain
import pair_basis_e4_orders as orders
import pair_basis_egress as wire
from test_pair_basis_e4_timing import timed_bundle
from test_pair_basis_e4_witness import _both, _change
from test_pair_basis_stop_capacity import synthetic

CASES = ("lost_receipt", "timeout")


def _arcus_gaps(*, lookup=4, observed=5):
    """Dispute the synthetic final primary and retain the subsequent healthy hedge."""
    data = timed_bundle()
    for case in CASES:
        record = data["records"][case]
        rows = data["capture"]["trials"][case]["streams"][0]["events"]
        idx = next(i for i, r in enumerate(rows) if r.get("fault") == case)
        parent, read, hedge = rows[idx - 2:idx + 1]
        parent["fault"] = hedge.pop("fault")
        ns, seq = parent["ns"], parent["seq"]
        read["ns"] = ns + lookup
        event, = record["faults"]
        event.update(seq=seq, attempt_ns=ns, observed_ns=ns + 2)
        event["terminals"][0].update(seq=seq, terminal_ns=ns + 7)

        # Place the exact child sequence in the independently recorded channels.
        attempt, = (f for f in record["meter"]["window"]["frames"]
                    if f["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] == read["seq"])
        packet = wire.FRAME.pack(b"AE41", read["seq"], read["ns"], 4, 2)
        attempt.update(frame_hex=packet.hex(), received_ns=read["ns"])
        _both(record, -5, attempt_ns=read["ns"], observed_ns=ns + observed)

        frames = record["orders"]["frames"]
        for frame in frames:
            raw = bytes.fromhex(frame["frame_hex"])
            if len(raw) != orders.ORDER.size:
                continue
            magic, old, at, stamp, kind, slot, leg, phase, qty, fill = orders.ORDER.unpack(raw)
            if old == seq and phase == 5:
                phase, stamp = 6, ns + 7
            elif old == hedge["seq"] and phase in (2, 3):
                old, at, stamp, kind, leg = seq, ns, ns + 3, 12, 0
            elif old == hedge["seq"] and phase == 6:
                phase = 5
            else:
                continue
            blob = orders.ORDER.pack(magic, old, at, stamp, kind, slot, leg, phase, qty, fill)
            frame.update(frame_hex=blob.hex(), received_ns=stamp)
        frames.sort(key=lambda f: f["received_ns"])
    return data


class RecoveryTests(unittest.TestCase):
    def check_cases(self, data, accepted, gap=None):
        result = chain.audit(data)
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])
        self.assertIn("normal", result["consistent_cases"])
        self.assertNotIn("rate_limit", result["consistent_cases"])
        for case in CASES:
            self.assertEqual(case in result["consistent_cases"], accepted, result["coverage_gaps"][case])
            if gap:
                self.assertIn(gap, result["coverage_gaps"][case])
        return result

    def test_recovery_requires_an_actual_bound_read(self):
        plan = synthetic()
        for case in CASES:
            rows = plan["trials"][case]["attempts"]
            rows[-6]["fault"] = rows[-5].pop("fault")
        with patch("test_pair_basis_e4_http.synthetic", return_value=plan):
            data = timed_bundle()
        self.check_cases(data, False, "unverified_arcus_recovery_terminal")
        data["schema"] = chain.SCHEMA_V2
        self.check_cases(data, True)
        # The existing HL cases do not depend on the Arcus HTTP channel.
        self.check_cases(timed_bundle(), True)

    def test_recovery_requires_the_same_parent_and_a_complete_response(self):
        seed = _arcus_gaps()
        for status in (200, 202):
            data = copy.deepcopy(seed)
            for case in CASES:
                _both(data["records"][case], -6, status=status)
            result = chain.audit(data)
            self.assertIn("lost_receipt", result["consistent_cases"])
            self.assertNotIn("timeout", result["consistent_cases"])
            self.assertIn("unreachable_arcus_timeout_binding", result["coverage_gaps"]["timeout"])
            for case in CASES:
                self.assertEqual(result["witness_diagnostics"][case]["recovery_reads"], 1)
            # Only a synthetic protocol control can retain this expired ID.
            data["capture"]["origin"] = "exercise"
            control = chain.audit(data)
            self.assertIn("timeout", control["consistent_cases"])
            self.assertEqual(control["status"], "EXERCISE_ONLY")
        for status in (202, 204, 206, 301, 404, 429, 500):
            with self.subTest(status=status):
                data = copy.deepcopy(seed)
                for case in CASES:
                    _both(data["records"][case], -5, status=status)
                self.check_cases(data, False)
        for fields in (dict(parent_seq=1), dict(slot=36), dict(leg=1), dict(endpoint=5),
                       dict(scope=0, parent_seq=0, slot=255, leg=255)):
            with self.subTest(fields=fields):
                data = copy.deepcopy(seed)
                for case in CASES:
                    _change(data["records"][case]["witness"]["frames"][-5], **fields)
                self.check_cases(data, False)

    def test_timing_does_not_create_a_recovery_link(self):
        # The receipt must be distinct from an earlier submission poll.
        for at, seen in ((1, 2), (1, 5), (3, 5), (4, 7), (4, 8)):
            with self.subTest(at=at, seen=seen):
                self.check_cases(_arcus_gaps(lookup=at, observed=seen), False)
        data = _arcus_gaps()
        for case in CASES:
            record = data["records"][case]
            _change(record["witness"]["frames"][-5], scope=0, parent_seq=0, slot=255, leg=255)
            _both(record, -5, endpoint=3)
        self.check_cases(data, False, "unverified_arcus_recovery_terminal")

    def test_recovery_cannot_cross_source_placement_or_rate_limit_fence(self):
        for change in ("wrong_source", "unconfirmed_parent", "limited"):
            with self.subTest(change=change):
                data = _arcus_gaps()
                for case in CASES:
                    record = data["records"][case]
                    seq = record["faults"][0]["seq"]
                    if change == "wrong_source":
                        attempt, = (
                            f for f in record["meter"]["window"]["frames"]
                            if f["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] == seq + 1
                        )
                        attempt["source"] = 1
                    if change == "unconfirmed_parent":
                        _both(record, -6, status=206)
                    if change == "limited":
                        for frame in record["orders"]["frames"]:
                            raw = bytes.fromhex(frame["frame_hex"])
                            if len(raw) != orders.ORDER.size:
                                continue
                            event = list(orders.ORDER.unpack(raw))
                            if event[1] == seq and event[7] in (2, 3):
                                event[7] = 4
                                frame["frame_hex"] = orders.ORDER.pack(*event).hex()
                self.check_cases(data, False, "inconsistent_http_witness")

    def test_failed_recovery_preserves_real_429_diagnostic(self):
        data = _arcus_gaps()
        for case in CASES:
            record = data["records"][case]
            _both(record, -5, status=429)
            frames = record["orders"]["frames"]
            frames.remove(next(f for f in frames if len(f["frame_hex"]) == 2 * orders.ORDER.size
                               and orders.ORDER.unpack(bytes.fromhex(f["frame_hex"]))[7] == 6))
        report = self.check_cases(data, False, "unexpected_http_429")
        for case in CASES:
            counts = report["witness_diagnostics"][case]
            self.assertEqual((counts["recovery_reads"], counts["receipt_429"]), (1, 1))


if __name__ == "__main__":
    unittest.main()
