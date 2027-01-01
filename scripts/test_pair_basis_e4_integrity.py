"""Synthetic retained files only. No service, account, or machine identity reads."""

import copy
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_archive as archive
import pair_basis_e4_chain as chain
import pair_basis_e4_collector as meter
import pair_basis_e4_fence as fence
from pair_basis_stop_capture import _reused_stops
from test_pair_basis_e4_fence import _cut
from test_pair_basis_e4_timing import timed_bundle


def _write(root, name, value):
    path = root / name
    path.write_text(json.dumps(value) + "\n")
    path.chmod(0o600)


def _save(root, data):
    _write(root, "capture.json", data["capture"])
    for case, record in data["records"].items():
        for part, value in record.items():
            _write(root, f"{case}.{part}.json", value)


class IndependentTrials(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.seed = timed_bundle()

    def assert_conflict(self, result, gap, *, pair=("normal", "lost_receipt")):
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        for name in pair:
            self.assertNotIn(name, result["consistent_cases"])
            self.assertIn(gap, result["coverage_gaps"][name])
        self.assertIn("partial_fill", result["consistent_cases"])

    def test_lonely_surviving_part_still_identifies_a_reused_lifetime(self):
        for part in ("meter", "source_zero", "timing", "journal", "orders", "http", "witness"):
            with self.subTest(part=part):
                data = copy.deepcopy(self.seed)
                identity = data["records"]["normal"]["orders"]["runner_epoch_digest"]
                row = {"runner_epoch_digest": identity}
                if part == "meter":
                    row = {"diagnostics": row}
                if part == "source_zero":
                    row = {"diagnostics": {"sources": [{"source": 0, "epoch_digest": identity}]}}
                data["records"]["lost_receipt"] = {"meter" if part == "source_zero" else part: row}
                self.assert_conflict(chain.audit(data), "reused_runner_epoch")

    def test_diagnostics_do_not_skip_the_observed_429_when_headers_are_missing(self):
        data = copy.deepcopy(self.seed)
        del data["records"]["rate_limit"]["http"]
        data["records"]["rate_limit"]["journal"]["sessions_digest"] = (
            data["records"]["normal"]["journal"]["sessions_digest"]
        )
        report = chain.audit(data)
        self.assert_conflict(report, "reused_journal_session", pair=("normal", "rate_limit"))
        self.assertIn("missing_http_evidence", report["coverage_gaps"]["rate_limit"])

    def test_partial_peer_in_private_archive_disqualifies_a_reused_session(self):
        data = copy.deepcopy(self.seed)
        data["records"]["lost_receipt"] = {"journal": data["records"]["normal"]["journal"]}
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            _save(root, data)
            result = archive.review(root, require_timing=True)
        self.assertIn("timing", result["missing_parts"]["lost_receipt"])
        self.assert_conflict(result, "reused_journal_session")
        self.assert_conflict(result, "reused_runner_epoch")
        self.assertNotIn(data["records"]["normal"]["journal"]["sessions_digest"], json.dumps(result))

    def test_different_stop_keys_and_sequences_do_not_disambiguate_overlapping_stops(self):
        def trial(start, end):
            return dict(stop_ns=start, verified_ns=end, streams=[])

        for lo, hi, expected in [(100, 101, True), (100, 300, True), (97, 105, True), (99, 100, True),
                                 (99, 99, False), (200, 300, True), (201, 301, False)]:
            with self.subTest(lo=lo, hi=hi):
                cases = dict(normal=trial(100, 200), timeout=trial(lo, hi), partial_fill=trial(400, 500))
                self.assertEqual(_reused_stops(cases), {"normal", "timeout"} if expected else set())

    def test_two_service_generations_cannot_share_an_active_instant(self):
        # The later source-zero AE45 proves that the second invocation
        # was already running. A long tail of another receiver is legal.
        for delta in (-1, 0, 999, 1000):
            with self.subTest(delta=delta):
                data = copy.deepcopy(self.seed)
                previous = data["records"]["normal"]["meter"]["diagnostics"]["runner_exit_ns"]
                start = previous + delta
                raw = data["records"]["lost_receipt"]["meter"]
                raw["window"]["start_ns"] = start - 100
                packet = next(frame for frame in raw["boundaries"] if frame["source"] == 0)
                magic, phase, _, seq, lost, pending = meter.BOUNDARY.unpack(bytes.fromhex(packet["frame_hex"]))
                packet.update(frame_hex=meter.BOUNDARY.pack(magic, phase, start, seq, lost, pending).hex(),
                              received_ns=start)
                raw["boundaries"].sort(key=lambda item: item["received_ns"])
                data["capture"]["trials"]["lost_receipt"]["streams"][0]["start_ns"] = start
                result = chain.audit(data)
                if delta < 1000:
                    self.assert_conflict(result, "overlapping_runner_lifetimes")
                else:
                    self.assertIn("normal", result["consistent_cases"])
                    self.assertIn("lost_receipt", result["consistent_cases"])

    def test_overlapping_receiver_tail_does_not_prove_overlapping_producers(self):
        data = copy.deepcopy(self.seed)
        normal = data["records"]["normal"]
        normal["meter"]["window"]["end_ns"] = data["capture"]["trials"]["lost_receipt"]["stop_ns"]
        result = chain.audit(data)
        self.assertEqual(result["consistent_cases"], ["normal", "lost_receipt", "partial_fill"])
        self.assertEqual(result["coverage_gaps"]["timeout"], ["unreachable_portfolio_deadline"])

    def test_replacement_or_in_place_change_during_review_is_not_a_stable_archive(self):
        for kind in ("replace", "edit", "unlink", "permissions", "directory"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as td:
                base = Path(td).resolve()
                root = base / "retained"
                root.mkdir(mode=0o700)
                _save(root, self.seed)
                path = root / "normal.journal.json"

                def change(data, kind=kind, path=path, base=base, root=root):
                    result = chain.audit(data)
                    if kind == "replace":
                        _write(base, "replacement", self.seed["records"]["normal"]["journal"])
                        (base / "replacement").replace(path)
                    elif kind == "edit":
                        updated = path.read_bytes().replace(b'"clean_slots": 38', b'"clean_slots": 37')
                        self.assertNotEqual(path.read_bytes(), updated)
                        path.write_bytes(updated)
                    elif kind == "unlink":
                        path.unlink()
                    elif kind == "permissions":
                        path.chmod(0o640)
                    else:
                        root.rename(base / "moved")
                        root.mkdir(mode=0o700)
                    return result

                with patch.object(archive, "audit", side_effect=change), self.assertRaises((OSError, ValueError)):
                    archive.review(root, require_timing=True)

    def test_failed_stop_diagnostic_also_requires_a_stable_archive(self):
        failed = _cut(self.seed["records"]["normal"], 15)
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            for part, value in failed.items():
                _write(root, f"rate_limit.{part}.json", value)
            original = fence.diagnose

            def change(record):
                result = original(record)
                (root / "rate_limit.meter.json").unlink()
                return result

            with patch.object(fence, "diagnose", side_effect=change), self.assertRaises((OSError, ValueError)):
                fence.review(root)


if __name__ == "__main__":
    unittest.main()
