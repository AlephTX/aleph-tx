#!/usr/bin/env python3
"""Unit tests for `scripts/track02_same_event_parity_harness.py`."""

from __future__ import annotations

import json
import os
import stat
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

import sys

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from track02_same_event_parity_harness import build_parity_review_bundle, main  # noqa: E402


def _write_fake_bin(path: Path, body: str) -> None:
    path.write_text("#!/usr/bin/env python3\n" + body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


class Track02SameEventParityHarnessTest(unittest.TestCase):
    def test_deterministic_passing_binary_succeeds(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "cross_venue"
            _write_fake_bin(
                fake_bin,
                """
import json
print(json.dumps({
    "schema": "alephtx_track02_same_event_parity_v1",
    "all_passed": True,
    "scenarios_passed": 4,
    "scenarios_total": 4,
    "scenarios": [{"name": "s1", "passed": True}]
}))
""",
            )
            out = root / "bundle.json"
            rc = main(["--bin", str(fake_bin), "--output", str(out)])
            self.assertEqual(rc, 0)
            bundle = json.loads(out.read_text(encoding="utf-8"))
            self.assertTrue(bundle["passed"])
            self.assertTrue(bundle["deterministic_match"])
            self.assertEqual(bundle["report_sha256_run1"], bundle["report_sha256_run2"])

    def test_fails_when_all_passed_is_false(self) -> None:
        with TemporaryDirectory() as tmp:
            fake_bin = Path(tmp) / "cross_venue"
            _write_fake_bin(
                fake_bin,
                """
import json
print(json.dumps({
    "schema": "alephtx_track02_same_event_parity_v1",
    "all_passed": False,
    "scenarios_passed": 3,
    "scenarios_total": 4,
    "scenarios": []
}))
""",
            )
            bundle = build_parity_review_bundle(bin_path=fake_bin)
            self.assertFalse(bundle["passed"])
            self.assertEqual(main(["--bin", str(fake_bin)]), 1)

    def test_fails_when_nondeterministic_between_runs(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "counter"
            fake_bin = root / "cross_venue"
            _write_fake_bin(
                fake_bin,
                f"""
import json
from pathlib import Path
p = Path({str(state)!r})
n = int(p.read_text()) + 1 if p.exists() else 1
p.write_text(str(n))
print(json.dumps({{
    "schema": "alephtx_track02_same_event_parity_v1",
    "all_passed": True,
    "scenarios_passed": 4,
    "scenarios_total": 4,
    "scenarios": [{{"run": n}}]
}}))
""",
            )
            bundle = build_parity_review_bundle(bin_path=fake_bin)
            self.assertFalse(bundle["deterministic_match"])
            self.assertFalse(bundle["passed"])
            self.assertEqual(main(["--bin", str(fake_bin)]), 1)


if __name__ == "__main__":
    unittest.main()
