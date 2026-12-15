import hashlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import capture_funding_publications as publication


class FundingPublicationsTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.manifest = self.root / "manifest.json"
        self.manifest.write_text(json.dumps([{"venue": "hyperliquid", "policy": "io.json"}]))
        self.policy = {"coin": "io:NVDA"}
        (self.root / "io.json").write_text(json.dumps(self.policy))
        self.sidecar = self.root / "sidecar"
        self.slot = 1_000 * publication.HOUR_MS
        self.native = self.root / "fake-native"
        self.native.write_text("""#!/usr/bin/env python3
import json, sys
with open(sys.argv[3]) as file:
    policy = json.load(file)
slot = int(sys.argv[4])
print(json.dumps({'policy': policy, 'publication': {'slot_ms': slot},
    'audit': {'witnessed_settlements': [{'at_ms': slot}]}}))
""")
        self.native.chmod(0o700)

    def observe(self):
        return publication.observe_slot(self.native, self.manifest, self.sidecar, at_ms=self.slot + publication.OPEN_MS)

    def test_real_subprocess_publishes_once_and_preserves_the_first_proof(self):
        self.assertEqual(self.observe()["results"], {"newly_verified": 1})
        (proof,) = (self.sidecar / str(self.slot)).glob("*.json")
        body = proof.read_bytes()
        self.native.unlink()
        self.assertEqual(self.observe()["results"], {"previously_verified": 1})
        self.assertEqual(proof.read_bytes(), body)

    def test_missing_witness_does_not_freeze_the_slot(self):
        program = self.native.read_text()
        self.native.write_text(program.replace("[{'at_ms': slot}]", "[]"))
        self.assertEqual(self.observe()["results"], {"awaiting_witness": 1})
        self.native.write_text(program)
        self.assertEqual(self.observe()["results"], {"newly_verified": 1})
        self.assertEqual(len(list((self.sidecar / str(self.slot)).glob("*.json"))), 2)

    def test_wrong_slot_never_reaches_the_archive(self):
        self.native.write_text(self.native.read_text().replace("int(sys.argv[4])", "int(sys.argv[4]) - 1"))
        self.assertEqual(self.observe()["results"], {"attempt_failed": 1})
        self.assertFalse(list((self.sidecar / str(self.slot)).glob("*.json")))

    def test_cli_reports_venue_failure_counts_without_subprocess_output(self):
        (self.root / "lighter.json").write_text(json.dumps({"market_id": 110}))
        rows = json.loads(self.manifest.read_text())
        rows.append({"venue": "lighter", "policy": "lighter.json"})
        self.manifest.write_text(json.dumps(rows))
        marker = "SYNTHETIC_SUBPROCESS_ERROR_BODY_NEVER_EXPORT"
        source = self.native.read_text()
        header = "import json, sys\n"
        self.native.write_text(source.replace(
            header, header + f"if sys.argv[2] == 'lighter':\n"
            f"    print({marker!r}, file=sys.stderr)\n"
            f"    print({marker!r})\n"
            f"    raise SystemExit(3)\n"
        ))
        args = [
            "observe", "--binary", str(self.native), "--policies", str(self.manifest),
            "--output", str(self.sidecar),
        ]
        stdout = io.StringIO()
        with patch.object(sys, "argv", args), patch.object(
            publication, "now_ms", return_value=self.slot + publication.OPEN_MS
        ), redirect_stdout(stdout):
            self.assertEqual(publication.main(), 1)
        self.assertNotIn(marker, stdout.getvalue())
        result = json.loads(stdout.getvalue())
        self.assertEqual(result["results"], {"attempt_failed": 1, "newly_verified": 1})
        self.assertEqual(result["failure_reasons"], {"lighter": {"native_nonzero_exit": 1}})
        self.assertEqual(len(list((self.sidecar / str(self.slot)).glob("*.json"))), 1)

    def test_native_size_and_malformed_proofs_have_separate_counts(self):
        baseline = self.native.read_text()
        cases = [
            ('', "native_output_size"),
            ('print("x" * 1500000)', "native_output_size"),
            ('print("{")', "native_proof_invalid"),
            ('print("[]")', "native_proof_invalid"),
            ('print("[" * 10000 + "]" * 10000)', "native_proof_invalid"),
            (baseline.replace(
                "int(sys.argv[4])", "int(sys.argv[4]) - 1",
            ).split("\n", 1)[1], "native_proof_invalid"),
            (baseline.replace("[{'at_ms': slot}]", "{}").split("\n", 1)[1], "native_proof_invalid"),
        ]
        for body, category in cases:
            with self.subTest(category=category, sample=body[:40]), patch.object(
                publication, "MAX_PROOF_BYTES", 1024 * 1024
            ):
                self.native.write_text("#!/usr/bin/env python3\n" + body + "\n")
                result = self.observe()
                self.assertEqual(result["results"], {"attempt_failed": 1})
                self.assertEqual(result["failure_reasons"], {"hyperliquid": {category: 1}})
        self.assertFalse(list((self.sidecar / str(self.slot)).glob("*.json")))

    def test_timeout_start_and_local_failures_report_only_fixed_codes(self):
        cases = [
            (subprocess.TimeoutExpired("private-marker", 65), "native_timeout"),
            (PermissionError("private-marker"), "native_start_failed"),
        ]
        for error, category in cases:
            with self.subTest(category=category), patch.object(
                publication.subprocess, "run", side_effect=error
            ):
                result = self.observe()
                self.assertEqual(result["results"], {"attempt_failed": 1})
                self.assertEqual(result["failure_reasons"], {"hyperliquid": {category: 1}})
        with patch.object(publication.os, "link", side_effect=PermissionError("private-marker")):
            result = self.observe()
        self.assertEqual(result["results"], {"attempt_failed": 1})
        self.assertEqual(result["failure_reasons"], {"hyperliquid": {"local_io": 1}})
        self.assertFalse(list((self.sidecar / str(self.slot)).glob("*.json")))

    def test_invalid_stored_proof_is_kept_and_never_overwritten(self):
        self.assertEqual(self.observe()["failure_reasons"], {})
        (proof,) = (self.sidecar / str(self.slot)).glob("*.json")
        for body in (b"synthetic-malformed-upload", b"[" * 10000 + b"]" * 10000):
            with self.subTest(size=len(body)):
                proof.write_bytes(body)
                with patch.object(publication.subprocess, "run") as native:
                    result = self.observe()
                    native.assert_not_called()
                self.assertEqual(result["results"], {"attempt_failed": 1})
                self.assertEqual(result["failure_reasons"], {"hyperliquid": {"stored_proof_invalid": 1}})
                self.assertEqual(proof.read_bytes(), body)

    def test_awaiting_witness_rejects_non_file_destination_collision(self):
        policies = publication.load_policies(self.manifest)
        (name, (_, policy_sha, policy)) = next(iter(policies.items()))
        unverified_body = json.dumps(
            {
                "policy": policy,
                "publication": {"slot_ms": self.slot},
                "audit": {"witnessed_settlements": []},
            }
        ).encode("utf-8")
        digest = hashlib.sha256(unverified_body).hexdigest()
        publication.private_directory(self.sidecar)
        slot_dir = self.sidecar / str(self.slot)
        publication.private_directory(slot_dir)
        colliding_dir = slot_dir / f"{name}.{policy_sha}.{digest}.unverified.json"
        colliding_dir.mkdir()

        def fake_run(_cmd, *, stdout, **_kwargs):
            stdout.write(unverified_body)
            stdout.flush()
            return SimpleNamespace(returncode=0)

        with patch.object(publication.subprocess, "run", side_effect=fake_run):
            result = self.observe()
        self.assertEqual(result["results"], {"attempt_failed": 1})
        self.assertEqual(result["failure_reasons"], {"hyperliquid": {"stored_proof_invalid": 1}})

    def test_closed_interval_runs_no_requests(self):
        for offset in (0, publication.OPEN_MS - 1, publication.CLOSE_MS):
            with patch.object(publication, "capture_one") as capture, self.assertRaises(ValueError):
                publication.observe_slot(self.native, self.manifest, self.sidecar, at_ms=self.slot + offset)
            capture.assert_not_called()
        self.assertFalse(self.sidecar.exists())


if __name__ == "__main__":
    unittest.main()
