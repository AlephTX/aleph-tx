#!/usr/bin/env python3
"""Unit tests for repository hygiene, Claude settings policy, signer SHA-256, and LOC ratchet."""

from __future__ import annotations

import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from check_repo_hygiene import EXPECTED_SIGNER_SHA256, run_hygiene_checks  # noqa: E402


class RepoHygieneTests(unittest.TestCase):
    def test_real_repository_passes_hygiene_checks(self) -> None:
        violations = run_hygiene_checks(REPO_ROOT)
        self.assertEqual(violations, [])

    def test_ratchet_blocks_file_growth_and_oversized_new_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src" / "native").mkdir(parents=True)
            shutil.copy2(
                REPO_ROOT / "src" / "native" / "lighter-signer-linux-amd64.so",
                root / "src" / "native" / "lighter-signer-linux-amd64.so",
            )
            (root / ".claude").mkdir(parents=True)
            (root / ".claude" / "settings.json").write_text(
                json.dumps({"permissions": {"allow": ["Bash(make test)"], "deny": ["Read(.env*)"]}}),
                encoding="utf-8",
            )
            (root / "scripts").mkdir(parents=True)
            (root / "scripts" / "file_size_ratchet.json").write_text(
                json.dumps(
                    {
                        "max_new_file_lines": 5,
                        "grandfathered_ceilings": {"src/big.rs": 10},
                    }
                ),
                encoding="utf-8",
            )
            (root / "src" / "big.rs").write_text("fn a() {}\n" * 11, encoding="utf-8")
            (root / "src" / "new_huge.rs").write_text("fn b() {}\n" * 6, encoding="utf-8")

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), 2)
            self.assertIn("src/big.rs", violations[0])
            self.assertIn("src/new_huge.rs", violations[1])

    def test_blocks_forbidden_claude_allow_rules_and_signer_mismatch(self) -> None:
        self.assertEqual(len(EXPECTED_SIGNER_SHA256), 64)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src" / "native").mkdir(parents=True)
            (root / "src" / "native" / "lighter-signer-linux-amd64.so").write_bytes(b"corrupted")
            (root / ".claude").mkdir(parents=True)
            (root / ".claude" / "settings.json").write_text(
                json.dumps({"permissions": {"allow": ["Bash(make:*)"], "deny": []}}),
                encoding="utf-8",
            )
            (root / "scripts").mkdir(parents=True)
            (root / "scripts" / "file_size_ratchet.json").write_text(
                json.dumps({"max_new_file_lines": 800, "grandfathered_ceilings": {}}),
                encoding="utf-8",
            )
            violations = run_hygiene_checks(root)
            joined = "\n".join(violations)
            self.assertIn("SHA-256 mismatch", joined)
            self.assertIn("permissions.deny must be non-empty", joined)
            self.assertIn("Bash(make:*)", joined)


if __name__ == "__main__":
    unittest.main()
