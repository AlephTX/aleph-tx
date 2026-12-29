"""Synthetic v2 windows only. Producers can outlive a stop without restarting."""

import copy
import json
import socket
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_boundaries as boundaries
import pair_basis_e4_collector as collector
import pair_basis_egress as wire
from pair_basis_e4_reaudit import reaudit
from test_pair_basis_e4_collector import NAMES
from test_pair_basis_e4_reaudit import bundle

ROSTER = {
    **NAMES,
    **{("/synthetic", 200 + i): unit + "/child-1" for i, unit in enumerate(collector.UNITS)
       if unit.startswith("aleph-perp-capture-")},
}
HISTORY = "aleph-perp-capture-crypto/child-1"
CHILD = collector._sources(list(ROSTER.values()))[HISTORY]


def pulse(source: int, phase: int, ns: int, seq: int, failures: int = 0, pending: int = 0) -> dict:
    payload = collector.BOUNDARY.pack(b"AE45", phase, ns, seq, failures, pending)
    return dict(source=source, received_ns=ns + 10, frame_hex=payload.hex())


def bundle_v2(*, history=HISTORY, roster=None) -> dict:
    if roster is None:
        roster = ROSTER
    data = bundle()
    data["schema"] = boundaries.SCHEMA
    capture = data["capture"]
    capture["schema"] = boundaries.CAPTURE
    capture["sources"] = list(range(len(roster)))
    for index, (case, trial) in enumerate(capture["trials"].items()):
        raw = data["windows"][case]
        del trial["lifecycle_proofs"]
        lo = raw["start_ns"] - 1_000_000_000
        hi = raw["end_ns"] + 1_000_000_000
        record = collector.Recorder(roster, lo - 100, boundary_path=Path("/synthetic/pulses"))
        record.checks = 2
        record.boot = "a" * 64
        record.ticks = {pid: 1000 + index if pid == 101 else 123 for pid in record.labels}
        record.epoch = collector.runner_epoch_digest(record.boot, 101, record.ticks[101])
        record.exit_ns = hi + 1000
        pids = {record.source_map[label]: pid for pid, label in record.labels.items()}
        # The two-source exercise's history belongs to the recording child.
        # Rolling parents only publish fixed zero AE45 declarations.
        active = record.source_map[history]
        trial["streams"][1]["source"] = active
        for frame in raw["frames"]:
            if frame["source"] == 1:
                frame["source"] = active
        baseline = {0: 200, active: 1000 + index}
        for label, src in record.source_map.items():
            if src not in baseline:
                baseline[src] = 0 if label.startswith("aleph-perp-capture-") and "/" not in label else 400
                trial["streams"].append(dict(source=src, count=0, events=[]))
        trial["streams"].sort(key=lambda stream: stream["source"])
        for stream in trial["streams"]:
            src = stream["source"]
            stream.update(start_ns=lo, end_ns=hi)
            for event in stream["events"]:
                event["seq"] += baseline[src]
            record.boundaries.append(pulse(src, 1, lo, baseline[src]))
            record.boundaries.append(pulse(src, 2 if not src else 1, hi, baseline[src] + stream["count"]))
        record.boundaries.sort(key=lambda row: row["received_ns"])
        for row in raw["frames"]:
            src = row["source"]
            magic, seq, ns, kind, amount = wire.FRAME.unpack(bytes.fromhex(row["frame_hex"]))
            raw_frame = wire.FRAME.pack(magic, seq + baseline[src], ns, kind, amount)
            record.accept(pids[src], raw_frame, row["received_ns"])
        for fault in raw["faults"]:
            fault["seq"] += baseline[0]
            for terminal in fault.get("terminals", []):
                terminal["seq"] += baseline[0]
        data["windows"][case] = dict(record=record.archive(hi + 10_000), faults=raw["faults"])
    return data


class BoundaryTests(unittest.TestCase):
    def test_absolute_sequence_and_silent_producers_preserve_exercise_and_v1(self):
        seed = json.loads(json.dumps(bundle_v2()))
        trial = seed["capture"]["trials"]["normal"]
        raw = seed["windows"]["normal"]["record"]
        spans = boundaries.window_bounds(raw, trial["stop_ns"], trial["verified_ns"])
        self.assertEqual((spans[CHILD]["lo_seq"], spans[CHILD]["hi_seq"]), (1000, 1001))
        for src in (1, 3, 5):
            self.assertEqual((spans[src]["lo_seq"], spans[src]["hi_seq"]), (0, 0))
        self.assertEqual(spans[2]["lo_seq"], spans[2]["hi_seq"])
        result = boundaries.audit_boundaries(seed)
        self.assertEqual(result["status"], "EXERCISE_ONLY", result["coverage_gaps"])
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])
        seed["capture"]["origin"] = "observed"
        before = copy.deepcopy(seed)
        result = boundaries.audit_boundaries(seed)
        self.assertEqual(result["status"], "TRACES_CONSISTENT")
        self.assertEqual(len(result["consistent_cases"]), 5)
        self.assertEqual(seed, before)
        self.assertEqual(trial["streams"][0]["events"][0]["seq"], 201)
        with self.assertRaises(ValueError):
            reaudit(seed)
        with self.assertRaises(ValueError):
            collector.reaudit_window(raw, faults=[], lifecycle_proofs={})

    def test_observed_requires_exact_recorder_roster(self):
        for change in ("missing_child", "extra_child", "unknown_helper"):
            with self.subTest(change=change):
                roster = dict(ROSTER)
                if change == "missing_child":
                    del roster[next(k for k, name in roster.items() if name == "aleph-perp-capture-rwa/child-1")]
                else:
                    roster["/synthetic", 301] = (
                        "aleph-perp-capture-rwa/child-2" if change == "extra_child" else "aleph-tx-monitor/child-1"
                    )
                data = bundle_v2(roster=roster)
                self.assertEqual(boundaries.audit_boundaries(data)["status"], "EXERCISE_ONLY")
                data["capture"]["origin"] = "observed"
                out = boundaries.audit_boundaries(data)
                self.assertEqual(out["consistent_cases"], [])
                self.assertIn("producer_role_mismatch", out["coverage_gaps"]["normal"])
                self.assertEqual(out["status"], "INCOMPLETE_EVIDENCE")

    def test_observed_rejects_parent_frame_even_after_last_selected_boundary(self):
        seed = bundle_v2()
        raw = seed["windows"]["normal"]["record"]
        src = raw["source_map"]["aleph-perp-capture-crypto"]
        state = raw["diagnostics"]["sources"][src]
        ns = raw["window"]["end_ns"] - 1
        frame = wire.FRAME.pack(b"AE41", 1, ns, 1, 2)
        raw["window"]["frames"].append(dict(source=src, received_ns=ns, frame_hex=frame.hex()))
        state.update(first_seq=1, last_seq=1, last_attempt_ns=ns, silent=False)
        self.assertEqual(boundaries.audit_boundaries(seed)["status"], "EXERCISE_ONLY")
        seed["capture"]["origin"] = "observed"
        out = boundaries.audit_boundaries(seed)
        self.assertNotIn("normal", out["consistent_cases"])
        self.assertIn("producer_role_mismatch", out["coverage_gaps"]["normal"])
        self.assertEqual(len(out["consistent_cases"]), 4)

    def test_each_boundary_loss_and_unresolved_history_is_fatal(self):
        seed = bundle_v2()
        for mode in ("no_start", "no_end", "no_seal", "fake_idle", "hidden_tail", "loss", "pending",
                     "before_lower", "at_verification", "unexpected_seal", "interior_lie", "time_regression"):
            with self.subTest(mode=mode):
                data = copy.deepcopy(seed)
                record = data["windows"]["normal"]["record"]
                frames = record["boundaries"]
                n = len(ROSTER)
                end = n + CHILD
                lo, hi = frames[0]["received_ns"] - 10, frames[-1]["received_ns"] - 10
                if mode == "no_start":
                    frames.pop(2)
                elif mode == "no_end":
                    frames.pop()
                elif mode == "no_seal":
                    frames[n] = pulse(0, 1, hi, 281)
                elif mode == "fake_idle":
                    frames[CHILD] = pulse(CHILD, 1, lo, 1001)
                elif mode == "hidden_tail":
                    frames[end] = pulse(CHILD, 1, hi, 1002)
                elif mode == "loss":
                    frames[end] = pulse(CHILD, 1, hi, 1001, failures=1)
                elif mode == "pending":
                    frames[end] = pulse(CHILD, 1, hi, 1001, pending=1)
                elif mode == "before_lower":
                    frames[n - 1] = pulse(n - 1, 1, lo + 1_000_000_000, 400)
                elif mode == "at_verification":
                    frames[end] = pulse(CHILD, 1, hi - 1_000_000_000, 1001)
                    frames.sort(key=lambda f: f["received_ns"])
                elif mode == "unexpected_seal":
                    frames[end] = pulse(CHILD, 2, hi, 1001)
                elif mode == "interior_lie":
                    frames.insert(n, pulse(CHILD, 1, lo + 2_000_000_000, 1000))
                else:
                    frames[n]["received_ns"] = lo
                report = boundaries.audit_boundaries(data)
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                self.assertNotIn("normal", report["consistent_cases"])
                self.assertIn("boundary_unverified", report["coverage_gaps"]["normal"])

    def test_cannot_relabel_fault_overwrite_health_or_change_epoch(self):
        seed = bundle_v2()
        seed["capture"]["origin"] = "observed"
        for mode in ("no_witness", "wrong_terminal", "drop", "prefix_edit", "same_runner", "restart",
                     "boot_change", "legacy_exit", "swapped_stream", "missing_frame", "false_silence",
                     "counter_rewind"):
            with self.subTest(mode=mode):
                data = copy.deepcopy(seed)
                entry = data["windows"]["partial_fill"]
                record = entry["record"]
                diag = record["diagnostics"]
                trial = data["capture"]["trials"]["partial_fill"]
                if mode == "no_witness":
                    entry["faults"] = []
                elif mode == "wrong_terminal":
                    entry["faults"][0]["terminals"][-1]["seq"] -= 200
                elif mode == "drop":
                    diag["errors"]["kernel_drop"] = 1
                    record["window"]["errors"] += 1
                elif mode == "prefix_edit":
                    diag["errors"].clear()
                    record["window"]["errors"] = len(ROSTER)
                elif mode == "same_runner":
                    original = data["windows"]["normal"]["record"]["diagnostics"]
                    diag["runner_epoch_digest"] = original["runner_epoch_digest"]
                    diag["sources"][0]["epoch_digest"] = diag["runner_epoch_digest"]
                elif mode == "restart":
                    diag["sources"][2]["process_unstable"] = True
                elif mode == "boot_change":
                    diag["boot_domain"] = "b" * 64
                elif mode == "legacy_exit":
                    trial["lifecycle_proofs"] = {}
                elif mode == "swapped_stream":
                    trial["streams"][0]["events"][0]["seq"] = 1
                elif mode == "false_silence":
                    diag["sources"][CHILD]["silent"] = True
                elif mode == "counter_rewind":
                    # Both endpoints still agree on an idle period, but a
                    # continuing producer had already passed that sequence.
                    for index in (2, 2 + len(ROSTER)):
                        ns = record["boundaries"][index]["received_ns"] - 10
                        record["boundaries"][index] = pulse(2, 1, ns, 399)
                else:
                    record["window"]["frames"].pop()
                report = boundaries.audit_boundaries(data)
                self.assertNotIn("partial_fill", report["consistent_cases"])
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")

    def test_in_flight_history_requires_a_valid_counter_on_each_cut(self):
        seed = bundle_v2()
        record = seed["windows"]["normal"]["record"]
        trial = seed["capture"]["trials"]["normal"]
        request = trial["streams"][CHILD]["events"][0]
        # A history receipt arrives after the producer reported an in-flight
        # request. Both frames are kept in their original receive order.
        ns = request["ns"]
        request["receipt_ns"] = ns + 30
        receipt = record["window"]["frames"][1]
        receipt["received_ns"] = ns + 30
        receipt["frame_hex"] = wire.FRAME.pack(b"AE42", request["seq"], ns + 30, 8, 3).hex()
        record["boundaries"].insert(len(ROSTER), pulse(CHILD, 1, ns + 10, request["seq"], pending=1))
        self.assertEqual(boundaries.audit_boundaries(seed)["status"], "EXERCISE_ONLY")
        record["boundaries"][len(ROSTER)] = pulse(CHILD, 1, ns + 10, request["seq"], pending=0)
        self.assertIn("boundary_unverified", boundaries.audit_boundaries(seed)["coverage_gaps"]["normal"])

    def test_private_channel_accepts_only_credentials_and_original_frame(self):
        r = collector.Recorder(NAMES, 100, boundary_path=Path("/synthetic/pulses"))
        record = pulse(0, 1, 150, 0)
        raw = bytes.fromhex(record["frame_hex"])
        sender = (socket.SOL_SOCKET, 777, wire.CRED.pack(101, 901, 901))
        listener = Mock()
        with (patch.object(socket, "SCM_CREDENTIALS", 777, create=True),
              patch.object(collector.time, "monotonic_ns", return_value=160)):
            for payload, controls in ((raw, []), (raw[:-1], [sender]), (raw, [sender] * 2),
                                      (b"TEST" + raw[4:], [sender]), (raw, [sender])):
                listener.recvmsg.return_value = payload, controls, 0, None
                r.receive_boundary(listener)
        self.assertEqual(r.boundaries, [record])
        self.assertEqual(r.errors["invalid_boundary_sender"], 3)
        self.assertEqual(r.errors["invalid_boundary"], 1)


if __name__ == "__main__":
    unittest.main()
