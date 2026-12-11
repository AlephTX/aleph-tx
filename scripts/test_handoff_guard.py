#!/usr/bin/env python3
"""Unit tests for scripts/handoff_guard.py."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import handoff_guard  # noqa: E402


def _make_handoff(*, sec1_pad: int = 0, n_entries: int = 3) -> str:
    sec1_lines = ["# Handoff", "", "## 1. Status"]
    sec1_lines.extend(f"- line {i}" for i in range(sec1_pad))
    sec1_lines.append("")
    sec1_lines.append("## 2. Recent Handoff Log")
    parts = ["\n".join(sec1_lines)]
    for i in range(n_entries):
        parts.append(f"### [2026-12-12 0{i}:00 CST] Entry {i}\n\n- details for entry {i}")
    return "\n\n---\n\n".join(parts) + "\n\n---\n"


class HandoffGuardTest(unittest.TestCase):
    def test_validate_bounds_and_sensitive_scan(self) -> None:
        ok_doc = _make_handoff(sec1_pad=5, n_entries=10)
        res_ok = handoff_guard.validate_handoff(ok_doc)
        self.assertTrue(res_ok["passed"], res_ok)
        self.assertEqual(res_ok["sec2_entries"], 10)
        self.assertLess(res_ok["sec1_lines"], 80)

        # Synthetic commit hashes, 0x1111... test patterns, and 127.0.0.1 must not false-positive.
        with_hashes = ok_doc + "\n- commit 285e2a2b17a792f84aba7729080963bf9d315d2d on 127.0.0.1\n"
        self.assertTrue(handoff_guard.validate_handoff(with_hashes)["passed"])

        bad_sec1 = _make_handoff(sec1_pad=80, n_entries=1)
        res_sec1 = handoff_guard.validate_handoff(bad_sec1)
        self.assertFalse(res_sec1["passed"])
        self.assertTrue(any("section 1" in e for e in res_sec1["errors"]))

        bad_sec2 = _make_handoff(sec1_pad=2, n_entries=11)
        res_sec2 = handoff_guard.validate_handoff(bad_sec2)
        self.assertFalse(res_sec2["passed"])
        self.assertTrue(any("section 2" in e for e in res_sec2["errors"]))

        bad_secret = ok_doc + "\n- leaked account_index=999999 and 10.20.30.40\n"
        res_secret = handoff_guard.validate_handoff(bad_secret)
        self.assertFalse(res_secret["passed"])
        self.assertGreaterEqual(len(res_secret["errors"]), 2)

    def test_prepend_conflict_exit_2_and_overflow_archiving(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            handoff = root / "AGENT_HANDOFF.md"
            archive = root / "overflow.md"
            entry_file = root / "entry.md"
            initial = _make_handoff(sec1_pad=3, n_entries=10)
            handoff.write_text(initial, encoding="utf-8")
            entry_file.write_text("### [2026-12-12 10:00 CST] Newest\n\n- fresh line\n", encoding="utf-8")

            # Wrong expected sha must return exit 2 and leave both files untouched.
            code, conflict = handoff_guard.prepend_handoff_entry(
                handoff,
                archive,
                entry_file.read_text(encoding="utf-8"),
                expect_sha256="0" * 64,
            )
            self.assertEqual(code, 2)
            self.assertTrue(conflict["conflict"])
            self.assertEqual(handoff.read_text(encoding="utf-8"), initial)
            self.assertFalse(archive.exists())

            # Matching sha prepends Newest and moves Entry 9 verbatim into overflow.md.
            right_sha = handoff_guard.validate_handoff(initial)["sha256"]
            code_ok, report = handoff_guard.prepend_handoff_entry(
                handoff,
                archive,
                entry_file.read_text(encoding="utf-8"),
                expect_sha256=right_sha,
            )
            self.assertEqual(code_ok, 0, report)
            self.assertEqual(report["archived_count"], 1)
            self.assertEqual(report["sec2_entries"], 10)
            updated = handoff.read_text(encoding="utf-8")
            self.assertIn("### [2026-12-12 10:00 CST] Newest", updated)
            self.assertNotIn("Entry 9", updated)
            self.assertIn("### [2026-12-12 09:00 CST] Entry 9", archive.read_text(encoding="utf-8"))

            # Verify stdlib-only CLI execution works under python3 -E -S -B.
            proc = subprocess.run(
                [sys.executable, "-E", "-S", "-B", str(Path(__file__).with_name("handoff_guard.py")),
                 "check", "--file", str(handoff)],
                capture_output=True,
                text=True,
                check=True,
            )
            cli_out = json.loads(proc.stdout)
            self.assertTrue(cli_out["passed"])

    def test_internal_divider_worktree_symlink_permissions_sync_and_secrets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            shared_dir = root / "main"
            wt_dir = root / "worktree"
            shared_dir.mkdir()
            wt_dir.mkdir()

            shared_handoff = shared_dir / "AGENT_HANDOFF.md"
            wt_handoff = wt_dir / "AGENT_HANDOFF.md"
            archive = shared_dir / "overflow.md"
            initial = _make_handoff(sec1_pad=3, n_entries=2)
            shared_handoff.write_text(initial, encoding="utf-8")
            shared_handoff.chmod(0o600)
            wt_handoff.symlink_to(shared_handoff)

            # Invalid --sync-dest must reject before mutating local files.
            entry_with_divider = (
                "### [2026-12-12 11:00 CST] Entry With Internal Divider\n\n"
                "- before divider\n\n---\n\n- preserved after divider"
            )
            for bad_dest in ("no_colon", "-oProxyCommand=evil:path", "aleph:", "aleph:dir/"):
                code_bad, err_bad = handoff_guard.prepend_handoff_entry(
                    wt_handoff,
                    archive,
                    entry_with_divider,
                    sync_dest=bad_dest,
                )
                self.assertEqual(code_bad, 1, bad_dest)
                self.assertEqual(shared_handoff.read_text(encoding="utf-8"), initial)

            # Prepending via worktree symlink keeps symlink intact, preserves 0o600, and keeps post-divider text.
            code_ok, rep_ok = handoff_guard.prepend_handoff_entry(
                wt_handoff,
                archive,
                entry_with_divider,
            )
            self.assertEqual(code_ok, 0, rep_ok)
            self.assertTrue(wt_handoff.is_symlink())
            self.assertEqual(shared_handoff.stat().st_mode & 0o777, 0o600)
            self.assertTrue((shared_dir / "AGENT_HANDOFF.md.lock").exists())
            self.assertFalse((wt_dir / "AGENT_HANDOFF.md.lock").exists())

            # Second prepend must parse the first entry losslessly including text after its internal `---`.
            code_ok2, _ = handoff_guard.prepend_handoff_entry(
                wt_handoff,
                archive,
                "### [2026-12-12 12:00 CST] Followup",
                max_sec2_entries=2,
            )
            self.assertEqual(code_ok2, 0)
            self.assertIn("- preserved after divider", shared_handoff.read_text(encoding="utf-8"))

            # Symlinked lock file and dangling archive symlink must fail closed.
            (shared_dir / "AGENT_HANDOFF.md.lock").unlink()
            (shared_dir / "AGENT_HANDOFF.md.lock").symlink_to(shared_dir / "other")
            code_lock, _ = handoff_guard.prepend_handoff_entry(
                wt_handoff,
                archive,
                "### [2026-12-12 13:00 CST] Blocked Lock",
            )
            self.assertEqual(code_lock, 1)
            (shared_dir / "AGENT_HANDOFF.md.lock").unlink()

            dangling_archive = shared_dir / "dangling.md"
            dangling_archive.symlink_to(shared_dir / "does_not_exist.md")
            code_arch, _ = handoff_guard.prepend_handoff_entry(
                wt_handoff,
                dangling_archive,
                "### [2026-12-12 13:05 CST] Blocked Archive",
                max_sec2_entries=1,
            )
            self.assertEqual(code_arch, 1)

            # Lowercase / colon / quoted secrets must be caught.
            for secret_line in (
                'private_key: 0x0123456789abcdef0123',
                '"api_key": "secret_value_12345678"',
            ):
                res_s = handoff_guard.validate_handoff(initial + f"\n- {secret_line}\n")
                self.assertFalse(res_s["passed"], secret_line)

            # Conflict exit 2 must not create missing archive parent directories.
            nonexistent_archive = root / "nested" / "missing" / "overflow.md"
            code_conf, _ = handoff_guard.prepend_handoff_entry(
                wt_handoff,
                nonexistent_archive,
                "### [2026-12-12 13:10 CST] Conflict",
                expect_sha256="0" * 64,
            )
            self.assertEqual(code_conf, 2)
            self.assertFalse((root / "nested").exists())

            # Remote sync quotes remote_path safely and passes `--` option terminators.
            cur_sha = handoff_guard.validate_handoff(shared_handoff.read_text(encoding="utf-8"))["sha256"]
            with mock.patch("handoff_guard.subprocess.run") as mock_run:
                expected_sha: list[str] = []

                def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
                    if cmd[0] == "scp":
                        expected_sha.append(
                            handoff_guard.validate_handoff(shared_handoff.read_text(encoding="utf-8"))["sha256"]
                        )
                        return subprocess.CompletedProcess(cmd, 0, "", "")
                    return subprocess.CompletedProcess(cmd, 0, f"{expected_sha[0]}  remote\n", "")

                mock_run.side_effect = fake_run
                code_sync, rep_sync = handoff_guard.prepend_handoff_entry(
                    wt_handoff,
                    archive,
                    "### [2026-12-12 13:15 CST] Synced",
                    expect_sha256=cur_sha,
                    sync_dest="aleph:sub dir/my handoff.md",
                )
                self.assertEqual(code_sync, 0, rep_sync)
                scp_cmd = mock_run.call_args_list[0].args[0]
                ssh_cmd = mock_run.call_args_list[1].args[0]
                self.assertEqual(scp_cmd[:3], ["scp", "-q", "--"])
                self.assertEqual(ssh_cmd[:3], ["ssh", "--", "aleph"])
                self.assertEqual(ssh_cmd[3], "sha256sum -- 'sub dir/my handoff.md'")


if __name__ == "__main__":
    unittest.main()
