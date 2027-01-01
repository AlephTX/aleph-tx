"""Synthetic two-directory evidence. Never point these helpers at an existing archive."""

import copy
import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_intake as intake
from test_pair_basis_e4_timing import timed_bundle


def _write(root, name, data):
    raw = (json.dumps(data) + "\n").encode()
    path = root / name
    path.write_bytes(raw)
    path.chmod(0o600)
    return hashlib.sha256(raw).hexdigest()


class IntakeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.synthetic = timed_bundle()

    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        base = Path(td.name).resolve()
        self.raw = base / "private-raw"
        self.sender = base / "private-sender"
        self.raw.mkdir(mode=0o700)
        self.sender.mkdir(mode=0o700)

    def seed(self, origin="exercise") -> dict:
        data = copy.deepcopy(self.synthetic)
        capture = data["capture"]
        capture["origin"] = origin
        cases = {}
        index = dict(schema="pair_basis_e4_index_v1", origin=origin,
                     capture_sha256=_write(self.sender, "capture.json", capture), cases=cases)
        for i, (name, parts) in enumerate(data["records"].items()):
            token = f"synthetic-private-{i}"
            checks = {}
            cases[name] = dict(trial=token, sha256=checks)
            for kind, value in parts.items():
                root = self.sender if kind in intake.SENDER else self.raw
                checks[kind] = _write(root, f"{token}.{kind}.json", value)
        _write(self.sender, "e4-index.json", index)
        return index

    def read(self):
        out = intake.review(self.raw, self.sender)
        self.assertFalse(out["live_authorized"] or out["provenance_verified"])
        for hidden in ("synthetic-private", "frame_hex", "sha256", "digest_value", str(self.raw), str(self.sender)):
            self.assertNotIn(hidden, json.dumps(out))
        return out

    def test_exercise_and_fabricated_429_are_not_accepted(self):
        self.seed()
        self.assertEqual(self.read()["status"], "EXERCISE_ONLY")
        self.seed("observed")  # synthetic negative control
        observed = self.read()
        self.assertEqual(observed["status"], "INCOMPLETE_EVIDENCE")
        self.assertTrue(observed["placement_fenced"])
        self.assertTrue(observed["portfolio_deadline_unreachable"])
        self.assertGreater(observed["gaps_by_case"]["rate_limit"], 0)
        self.assertEqual(observed["gaps_by_case"]["normal"], 0)

    def test_each_missing_part_and_digest_blocks_the_bundle(self):
        index = self.seed()
        for kind in intake.PARTS:
            with self.subTest(kind=kind):
                root = self.sender if kind in intake.SENDER else self.raw
                original = root / f"synthetic-private-0.{kind}.json"
                hidden = original.rename(root / "unused")
                out = self.read()
                self.assertEqual(out["missing_parts"], {"normal": [kind]})
                self.assertNotIn("gaps_by_case", out)
                hidden.rename(original)
                updated = copy.deepcopy(index)
                del updated["cases"]["normal"]["sha256"][kind]
                _write(self.sender, "e4-index.json", updated)
                self.assertEqual(self.read()["missing_digests"], {"normal": [kind]})
                _write(self.sender, "e4-index.json", index)
        del index["cases"]["timeout"]
        _write(self.sender, "e4-index.json", index)
        self.assertEqual(self.read()["missing_parts"], {"timeout": ["index_entry"]})

    def test_original_bytes_and_provenance_class_are_bound(self):
        index = self.seed()
        for field in ("origin", "capture_sha256", "sha256"):
            changed = copy.deepcopy(index)
            if field == "origin":
                changed[field] = "observed"
            elif field == "capture_sha256":
                changed[field] = "f" * 64
            else:
                changed["cases"]["timeout"][field]["http"] = "d" * 64
            _write(self.sender, "e4-index.json", changed)
            self.assertEqual(self.read()["status"], "invalid_evidence")
        _write(self.sender, "e4-index.json", index)
        for path in (self.raw / "synthetic-private-1.http.json", self.sender / "synthetic-private-4.timing.json"):
            before = path.read_bytes()
            path.write_bytes(before + b" ")  # still parses as exactly the same JSON
            self.assertEqual(self.read()["status"], "invalid_evidence")
            path.write_bytes(before)

    def test_token_cannot_reuse_omit_or_redirect_a_source(self):
        index = self.seed()
        for key in ("", "../untrusted", "wrong.ext", "/absolute", "SYNTHETIC-PRIVATE-1", "synthetic-private-1"):
            with self.subTest(key=key):
                bad = copy.deepcopy(index)
                bad["cases"]["normal"]["trial"] = key
                _write(self.sender, "e4-index.json", bad)
                self.assertEqual(self.read()["status"], "invalid_evidence")
        _write(self.sender, "e4-index.json", index)
        # Duplicating a sender file into the receiver directory cannot replace it.
        src = self.sender / "synthetic-private-3.faults.json"
        src.rename(self.raw / src.name)
        self.assertEqual(self.read()["missing_parts"], {"timeout": ["faults"]})

    def test_two_closed_distinct_directories_and_unchanged_index_are_required(self):
        self.seed()
        for elsewhere in (self.raw, self.raw / "inside", self.raw.parent):
            self.assertEqual(intake.review(self.raw, elsewhere)["status"], "invalid_evidence")
        self.sender.chmod(0o750)
        self.assertEqual(self.read()["status"], "invalid_evidence")
        self.sender.chmod(0o700)
        real = intake.chain.audit

        def change(data):
            out = real(data)
            (self.sender / "e4-index.json").unlink()
            return out

        with patch.object(intake.chain, "audit", side_effect=change):
            self.assertEqual(self.read()["status"], "invalid_evidence")

    def test_cli_only_reports_fixed_categories_even_without_directories_or_with_bad_index(self):
        def command(raw, sender, expected, reason):
            result = subprocess.run([sys.executable, "-BS", intake.__file__, "--archive", str(raw),
                                     "--supervisor", str(sender)], capture_output=True, text=True)
            self.assertEqual(result.returncode, expected)
            self.assertFalse(result.stderr)
            data = json.loads(result.stdout)
            self.assertEqual(data["reason"], reason)
            self.assertFalse(data["live_authorized"] or data["provenance_verified"])
            for value in (str(raw), str(sender), "private-content", "frame_hex"):
                self.assertNotIn(value, result.stdout)

        absent = self.raw.parent / "absent"
        command(absent, self.sender, 1, "missing_archive_directory")
        command(self.raw, absent, 1, "missing_supervisor_directory")
        self.assertFalse(absent.exists())
        command(self.raw, self.sender, 1, "missing_index")
        _write(self.sender, "e4-index.json", {"private-content": "not an index"})
        command(self.raw, self.sender, 2, "invalid_or_unstable_inputs")
        self.seed()
        command(self.raw, self.sender, 1, "strict_chain")
        (self.sender / "capture.json").unlink()
        command(self.raw, self.sender, 1, "missing_capture")


if __name__ == "__main__":
    unittest.main()
