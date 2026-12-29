"""Synthetic failed windows with an unresolved Arcus primary. No network or runner."""

import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_fence as fence
import pair_basis_e4_http as http
import pair_basis_e4_orders as orders
import pair_basis_e4_witness as witness
import pair_basis_egress as wire
from test_pair_basis_e4_timing import timed_bundle
from test_pair_basis_e4_witness import _both, _packet


def _parts(record):
    return {key: copy.deepcopy(record[key]) for key in fence.PARTS}


def _cut(record, slot, *, receipt=False, recovery=False, residual=False):
    """Stop the synthetic runner on a POST, bound direct GET or recovery GET."""
    record = _parts(record)
    headers = list(witness.replay(record["witness"]).values())
    index = [i for i, h in enumerate(headers) if h.scope == witness.PLACEMENT and h.slot == slot][int(residual)]
    parent = headers[index]
    index += int(receipt or recovery)
    cut = headers[index]
    _both(record, index, status=429)
    for side in ("http", "witness"):
        del record[side]["frames"][index + 1:]
    raw = record["meter"]
    attempts = raw["window"]["frames"]
    attempts[:] = [f for f in attempts if f["source"] != 0
                   or wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] <= cut.seq]
    if recovery:
        # The existing successful receipt is replaced by an actual post-gap
        # attempt. Its AE41, AE46 and AE47 agree on the attempt instant.
        later = cut.attempt_ns + 3
        _both(record, index, attempt_ns=later, observed_ns=later + 1)
        for f in attempts:
            magic, seq, _, code, weight = wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))
            if f["source"] == 0 and seq == cut.seq:
                f.update(_packet(wire.FRAME.pack(magic, seq, later, code, weight), later))
        attempts.sort(key=lambda f: f["received_ns"])
    # No AE45 final, successful exit, journal witness, or claimed verified_ns.
    raw["boundaries"] = [f for f in raw["boundaries"] if f["source"] != 0
                         or fence.meter.BOUNDARY.unpack(bytes.fromhex(f["frame_hex"]))[1] == 1]
    diag = raw["diagnostics"]
    diag["runner_exit_ns"] = None
    diag["sources"][0].update(last_seq=cut.seq, process_unstable=True,
                              last_attempt_ns=cut.attempt_ns + (3 if recovery else 0))
    diag["errors"].update(producer_changed_or_exited=1, runner_exit_unverified=1, checkpoint_failed=2)
    raw["window"]["errors"] += 4
    stop = record["orders"]["frames"]
    stop[:] = [f for f in stop if f["received_ns"] <= parent.attempt_ns]
    gap = parent.attempt_ns + 2
    frame = orders.ORDER.pack(b"AE43", parent.seq, parent.attempt_ns, gap, 12, slot, 0, 2 if recovery else 4, 0, 0)
    stop.append(_packet(frame, gap))
    stop.append(_packet(orders.MARK.pack(b"AE44", gap + 50, 3), gap + 51))
    return record


class FenceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.records = timed_bundle()["records"]
        cls.seed = cls.records["normal"]

    def test_all_23_arcus_primaries_at_three_failure_stages(self):
        for kind, opts in (("placement", {}), ("direct_receipt", {"receipt": True}),
                           ("recovery_receipt", {"recovery": True})):
            for idx in range(15, 38):
                with self.subTest(slot=idx, **opts):
                    record = _cut(self.seed, idx, **opts)
                    report = fence.diagnose(record)
                    self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                    self.assertEqual(report["trigger"], kind)
                    self.assertEqual(report["arcus_primary_slots_through_trigger"], idx - 14)
                    self.assertEqual(report["other_arcus_slots_blocked"], 37 - idx)
                    self.assertEqual(report["slot_ceiling_with_open_intent"], idx)
                    self.assertEqual(report["slot_ceiling_if_current_pair_independently_closed"], idx + 1)
                    self.assertTrue(report["runner_unstable"])
                    self.assertFalse(report["live_authorized"] or report["flat_verified"]
                                     or report["provenance_verified"] or report["claimed_terminal_after_fence"])
                    self.assertEqual(report["subsequent_arcus_submissions"], 0)
                    self.assertEqual(report["dependent_hedges_after_trigger"], 0)

    def test_residual_submission_of_partial_pair_counts_once(self):
        report = fence.diagnose(_cut(self.records["partial_fill"], 37, residual=True))
        self.assertEqual(report["arcus_primary_slots_through_trigger"], 23)
        self.assertEqual(report["slot_ceiling_with_open_intent"], 37)
        self.assertEqual(report["dependent_hedges_after_trigger"], 0)

    def test_only_runner_failure_explains_one_or_two_failed_checkpoints(self):
        for checkpoints, unstable in ((1, True), (2, True), (3, True), (1, False)):
            rec = _cut(self.seed, 15)
            meter = rec["meter"]
            diag = meter["diagnostics"]
            diag["sources"][0]["process_unstable"] = unstable
            diag["errors"]["checkpoint_failed"] = checkpoints
            meter["window"]["errors"] += checkpoints - 2
            if not unstable:
                del diag["errors"]["producer_changed_or_exited"]
                meter["window"]["errors"] -= 1
            if checkpoints <= 2 and unstable:
                self.assertTrue(fence.diagnose(rec)["runner_unstable"])
            else:
                with self.assertRaises(ValueError):
                    fence.diagnose(rec)

    def test_unreachable_submitted_terminal_is_never_trusted(self):
        record = _parts(self.records["rate_limit"])
        report = fence.diagnose(record)
        self.assertTrue(report["claimed_terminal_after_fence"])
        self.assertEqual(report["dependent_hedges_after_trigger"], 1)
        self.assertEqual(report["slot_ceiling_with_open_intent"], 37)
        self.assertFalse(report["flat_verified"] or report["live_authorized"])

    def test_unchanged_same_pool_writes_after_fence_never_raise_ceiling(self):
        record = _parts(self.seed)
        _both(record, 1, status=429)
        # A POST 429 cannot also supply the 200/202 parent required for a
        # direct lookup. Put a receipt 429 on the original 200 instead.
        with self.assertRaises(ValueError):
            fence.diagnose(record)
        _both(record, 1, status=200)
        _both(record, 2, status=429)
        frames = record["orders"]["frames"]
        for frame in frames:
            blob = bytes.fromhex(frame["frame_hex"])
            if len(blob) == orders.ORDER.size:
                fields = orders.ORDER.unpack(blob)
                if fields[5:8] == (15, 0, 5):
                    frame["frame_hex"] = orders.ORDER.pack(*fields[:7], 4, 0, 0).hex()
        report = fence.diagnose(record)
        self.assertEqual(report["slot_ceiling_with_open_intent"], 15)
        self.assertEqual(report["subsequent_arcus_submissions"], 22)
        self.assertEqual(report["other_arcus_slots_blocked"], 22)

    def test_no_bound_from_ambiguous_or_invalid_capture(self):
        for fault in ("normal", "unbound", "two", "no_anchor", "missing", "mismatch", "epoch", "reordered",
                      "truncated", "missing_phase", "missing_scope", "bad_weight", "pulse", "missing_epoch",
                      "collector_error", "deadline_recovery"):
            with self.subTest(fault=fault):
                rec = _cut(self.seed, 16)
                raw = rec["meter"]
                frames = raw["window"]["frames"]
                pos = [i for i, frame in enumerate(frames) if frame["source"] == 0]
                if fault == "normal":
                    rec = _parts(self.seed)
                if fault == "unbound":
                    _both(rec, -1, status=200)
                    _both(rec, 0, status=429)
                if fault == "two":
                    _both(rec, 0, status=429)
                if fault == "no_anchor":
                    raw["boundaries"] = [f for f in raw["boundaries"] if f["source"] != 0]
                if fault == "missing":
                    del frames[pos[0]]
                if fault == "mismatch":
                    f = rec["http"]["frames"][-1]
                    header = http.decode(bytes.fromhex(f["frame_hex"]), f["received_ns"])
                    f["frame_hex"] = http.HEADER.pack(b"AE46", *header._replace(status=200)).hex()
                if fault == "epoch":
                    rec["orders"]["runner_epoch_digest"] = "0" * 64
                if fault == "reordered":
                    frames[pos[0]], frames[pos[1]] = frames[pos[1]], frames[pos[0]]
                if fault == "truncated":
                    rec["http"]["end_ns"] = rec["http"]["frames"][-1]["received_ns"] - 1
                if fault == "missing_phase":
                    del rec["orders"]["frames"][-2]
                if fault == "missing_scope":
                    rec["witness"]["frames"].pop()
                if fault == "bad_weight":
                    f = frames[pos[-1]]
                    fields = wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))
                    f["frame_hex"] = wire.FRAME.pack(*fields[:-1], 99).hex()
                if fault == "pulse":
                    at = frames[pos[-1]]["received_ns"] + 20
                    seq = raw["diagnostics"]["sources"][0]["last_seq"] + 1
                    frame = fence.meter.BOUNDARY.pack(b"AE45", 1, at, seq, 0, 0)
                    raw["boundaries"].append(dict(_packet(frame, at), source=0))
                    raw["boundaries"].sort(key=lambda f: f["received_ns"])
                if fault == "missing_epoch":
                    del raw["diagnostics"]["sources"][0]["epoch_digest"]
                if fault == "collector_error":
                    raw["diagnostics"]["errors"]["collector_clock"] = 1
                    raw["window"]["errors"] += 1
                if fault == "deadline_recovery":
                    rec = _cut(self.seed, 16, recovery=True)
                    f = rec["orders"]["frames"][-2]
                    fields = orders.ORDER.unpack(bytes.fromhex(f["frame_hex"]))
                    f["frame_hex"] = orders.ORDER.pack(*fields[:7], 3, 0, 0).hex()
                with self.assertRaises((ValueError, KeyError)):
                    fence.diagnose(rec)

    def test_archive_without_clean_exit_or_capture_is_diagnostic_only(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d).resolve()
            record = _cut(self.seed, 15)
            for part, body in record.items():
                f = path / f"rate_limit.{part}.json"
                f.write_text(json.dumps(body))
                f.chmod(0o600)
            cmd = [sys.executable, "-BS", fence.__file__, "--archive", str(path)]
            good = subprocess.run(cmd, text=True, capture_output=True)
            self.assertEqual(good.returncode, 1, good.stderr)
            self.assertEqual(json.loads(good.stdout), fence.diagnose(record))
            self.assertNotIn(record["orders"]["runner_epoch_digest"], good.stdout)
            f = path / "rate_limit.http.json"
            f.write_text('{"secret":"never_show","secret":"duplicate"}')
            bad = subprocess.run(cmd, text=True, capture_output=True)
            self.assertEqual(bad.returncode, 2)
            self.assertEqual(json.loads(bad.stdout), {"status": "unavailable", "live_authorized": False})
            self.assertFalse(bad.stderr)
            f.unlink()
            f.symlink_to(path / "rate_limit.witness.json")
            with self.assertRaises(OSError):
                fence.review(path)


if __name__ == "__main__":
    unittest.main()
