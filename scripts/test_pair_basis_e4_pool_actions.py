"""Synthetic AE41 pool charges before shutdown and during its initial cancellation."""

import copy
import sys
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_boundaries as boundaries
import pair_basis_e4_chain as chain
import pair_basis_e4_http as http
import pair_basis_e4_witness as witness
import pair_basis_egress as wire
from pair_basis_stop_capacity import check_capacity
from pair_basis_stop_capture import AttemptRecorder, PairedAttemptEmitter, audit_capture
from test_pair_basis_e4_boundaries import bundle_v2
from test_pair_basis_e4_chain import records
from test_pair_basis_e4_timing import timed_bundle
from test_pair_basis_stop_capacity import synthetic


def add_action(data, code, *, initial=False, wire_code=None):
    """Replace a synthetic runner read. Keep the original absolute sequence."""
    trial = data["capture"]["trials"]["normal"]
    window = (data["records"]["normal"]["meter"] if "records" in data else data["windows"]["normal"]["record"])[
        "window"
    ]
    events = trial["streams"][0]["events"]
    action = events[0]
    assert action["kind"] == "runner"
    if initial:
        action["ns"] = trial["stop_ns"] + 1
    pool, units = wire.ARCUS_POOLS[code]
    action.update(kind="arcus_pool", venue="arcus", weight=0, pool_units=units, pool_code=code)
    for frame in window["frames"]:
        if frame["source"]:
            continue
        magic, seq, _, _, _ = wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))
        if seq == action["seq"]:
            payload = wire.FRAME.pack(magic, seq, action["ns"], wire_code or code, 0)
            frame.update(received_ns=action["ns"], frame_hex=payload.hex())
            break
    else:
        raise AssertionError("missing synthetic attempt")
    window["frames"].sort(key=lambda r: r["received_ns"])
    limit = units + (23 if pool == "order" else 0)
    proof = dict(
        verified=True,
        verification_source="synthetic",
        window_ms=60_000,
        limit=limit,
        initial_available=limit,
        external_used=0,
    )
    trial["arcus_subaccount_pools"][pool] = proof
    return action, proof


class PoolActionTests(unittest.TestCase):
    def test_observed_charges_require_more_than_a_matching_ae41_and_claimed_headroom(self):
        seed = timed_bundle()
        for code, gap in ((12, None), (13, None), (14, "unverified_arcus_cancel_all_charge"),
                          (15, "unverified_arcus_schedule_cancel_charge")):
            with self.subTest(code=code):
                data = copy.deepcopy(seed)
                _, proof = add_action(data, code)
                proof.update(limit=50_000, initial_available=50_000)
                result = chain.audit(data)
                self.assertEqual("normal" in result["consistent_cases"], gap is None)
                self.assertEqual(result["coverage_gaps"]["normal"], [gap] if gap else [])
                self.assertFalse(result["live_authorized"] or result["provenance_verified"])
                data["capture"]["origin"] = "exercise"
                result = chain.audit(data)
                self.assertIn("normal", result["consistent_cases"])

    def test_observed_initial_cancel_cannot_hide_conflicting_charge_behind_pool_code(self):
        for code in (13, 14):
            with self.subTest(code=code):
                data = timed_bundle()
                row, _ = add_action(data, code, initial=True)
                record = data["records"]["normal"]
                seq, ns = row["seq"], row["ns"]
                ae46 = http.HEADER.pack(b"AE46", seq, ns, ns + 1, code, 4, 202)
                ae47 = witness.HEADER.pack(b"AE47", seq, ns, ns + 1, 0, code, 2, 4, 0, 255, 255, 202)
                record["http"]["frames"].insert(0, dict(frame_hex=ae46.hex(), received_ns=ns + 2))
                record["witness"]["frames"].insert(0, dict(frame_hex=ae47.hex(), received_ns=ns + 3))
                result = chain.audit(data)
                self.assertEqual("normal" in result["consistent_cases"], code == 13)
                expected = ["unverified_arcus_cancel_all_charge"] if code == 14 else []
                self.assertEqual(result["coverage_gaps"]["normal"], expected)

    def test_v2_charges_each_pre_stop_pool_and_preserves_absolute_sequences(self):
        for code in wire.ARCUS_POOLS:
            with self.subTest(code=code):
                data = bundle_v2()
                event, proof = add_action(data, code)
                original = copy.deepcopy(event)
                result = boundaries.audit_boundaries(data)
                self.assertEqual(result["status"], "EXERCISE_ONLY", result)
                self.assertEqual(event, original)
                self.assertFalse(result["live_authorized"])
                available = proof["initial_available"]
                assert type(available) is int
                proof["initial_available"] = available - 1
                result = boundaries.audit_boundaries(data)
                self.assertIn("subaccount_pool_limit", result["results"]["normal"]["gaps"])
                self.assertNotIn("normal", result["consistent_cases"])

    def test_v1_initial_cancel_requires_an_exact_meter_receipt_and_pool_headroom(self):
        for code in (13, 14):
            with self.subTest(code=code):
                data = records()
                _, proof = add_action(data, code, initial=True)
                self.assertEqual(chain.audit(data)["status"], "EXERCISE_ONLY")
                capture = data["capture"]
                assert isinstance(capture, dict)
                self.assertIn("unverified_pool_action", audit_capture(capture)["coverage_gaps"]["normal"])
                proof["verified"] = False
                result = chain.audit(data)
                self.assertIn("unverified_subaccount_pool", result["results"]["normal"]["gaps"])
                self.assertNotIn("normal", result["consistent_cases"])

    def test_equal_units_cannot_relabel_a_pool_or_replace_a_post_stop_order(self):
        for build, audit in ((records, chain.audit), (bundle_v2, boundaries.audit_boundaries)):
            data = build()
            add_action(data, 13, wire_code=12)
            result = audit(data)
            self.assertNotIn("normal", result["consistent_cases"])
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        for code in (12, 15):
            data = records()
            add_action(data, code, initial=True)
            with self.assertRaises(ValueError):
                chain.audit(data)
        data = records()
        action, _ = add_action(data, 13, initial=True)
        capture = data["capture"]
        assert isinstance(capture, dict)
        action["ns"] = capture["trials"]["normal"]["streams"][0]["events"][1]["ns"]
        with self.assertRaises(ValueError):
            audit_capture(capture)

    def test_pool_actions_cannot_self_attest_or_carry_other_evidence(self):
        data = synthetic()
        trial = data["trials"]["normal"]
        trial["attempts"][1].update(kind="arcus_pool", weight=0, pool_code=14, pool_units=1000)
        self.assertIn("unverified_pool_action", check_capacity(data)["results"]["normal"]["gaps"])
        with self.assertRaises(ValueError):
            AttemptRecorder(1).record("arcus", 0, "arcus_pool", pool_code=13, pool_units=1)
        for extra in (
            dict(pool_units=1),
            dict(pool_code=6),
            dict(fault="timeout"),
            dict(slot=0, leg="primary"),
            dict(history_rows=0),
            dict(pool_code=True),
            dict(pool_units=None),
        ):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                kwargs: dict[str, Any] = dict(pool_code=14, pool_units=1000) | extra
                AttemptRecorder(0).record("arcus", 0, "arcus_pool", **kwargs)

    def test_paired_emitter_retains_exact_codes(self):
        packets = []
        emitter = PairedAttemptEmitter(0, wire_sink=lambda raw, _: packets.append(wire.FRAME.unpack(raw)))
        for code in wire.ARCUS_POOLS:
            emitter.emit("arcus", code, 0, "arcus_pool")
        stream, _ = emitter.finish()
        for row, packet in zip(stream["events"], packets, strict=True):
            self.assertEqual(packet, (b"AE41", row["seq"], row["ns"], row["pool_code"], 0))
            self.assertEqual(row["pool_units"], wire.ARCUS_POOLS[row["pool_code"]][1])


if __name__ == "__main__":
    unittest.main()
