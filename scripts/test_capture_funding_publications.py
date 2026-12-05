import json
import tempfile
import unittest
from pathlib import Path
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

    def test_closed_interval_runs_no_requests(self):
        for offset in (0, publication.OPEN_MS - 1, publication.CLOSE_MS):
            with patch.object(publication, "capture_one") as capture, self.assertRaises(ValueError):
                publication.observe_slot(self.native, self.manifest, self.sidecar, at_ms=self.slot + offset)
            capture.assert_not_called()
        self.assertFalse(self.sidecar.exists())


if __name__ == "__main__":
    unittest.main()
