"""Synthetic metadata only. No exchange, journal or supervisor data."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_inventory as scan


class InventoryTests(unittest.TestCase):
    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.root = Path(td.name).resolve()

    def test_layouts_never_merge_or_open_payloads(self):
        r, s = self.root / "rx", self.root / "tx"
        r.mkdir()
        s.mkdir()
        for part in scan._RECEIVER | scan._SENDER:
            (self.root / f"normal.{part}.json").touch()
            ((r if part in scan._RECEIVER else s) / f"private-sample.{part}.json").touch()
        for path in [
            s / "capture.json",
            s / "e4-index.json",
            r / "lost_receipt.orders.json",
            s / "rate_limit.passive.json",
            r / "opaque.meter.json.part",
        ]:
            path.touch()
        original = os.open

        def directories_only(name, flags, **kwargs):
            self.assertTrue(flags & os.O_DIRECTORY and flags & os.O_NOFOLLOW)
            return original(name, flags, **kwargs)

        with patch.object(os, "open", directories_only), patch("builtins.open", side_effect=AssertionError):
            report = scan.inventory([str(self.root)])
        self.assertEqual(report["status"], "METADATA_ONLY")
        self.assertEqual(
            report["layouts"], dict(case_combined=1, case_fragment=1, trial_receiver=1, trial_supervisor=1)
        )
        self.assertEqual(report["files"]["fragment"], 1)
        self.assertEqual(report["files"]["timing"], 2)
        self.assertEqual(report["files"]["e4-index.json"], 1)
        self.assertNotIn("private-sample", json.dumps(report))
        self.assertNotIn(str(self.root), json.dumps(report))
        self.assertFalse(report["live_authorized"] or report["e4_credit"] or report["provenance_verified"])

    def test_queue_and_upstream(self):
        for name in scan._QUEUE | {
            "upstream-clock.json",
            "node_order_statuses_by_block.tar.zst",
            "synthetic_historicalOrders.jsonl",
            "dispatch.unsigned.json",
            "abc.lock",
            "trial.clock.json",
        }:
            (self.root / name).touch()
        for name in scan._NODE:
            (self.root / name).mkdir()
        report = scan.inventory([self.root])
        self.assertEqual(report["layouts"], {"queue_sets": 1})
        self.assertEqual(report["files"]["clock"], 1)
        for key in ("upstream_clock", "historical_orders", "node_order_statuses_by_block", "unsigned"):
            self.assertEqual(report["files"][key], 1)
        for name in scan._NODE:
            self.assertEqual(report["directories"][name], 1)

    def test_excluded_before_stat_and_no_links(self):
        for name in ("W41", "week-w_42", "w43", "SEALED", "hold-out", "auth", "credential", "private_key"):
            d = self.root / name
            d.mkdir()
            (d / "capture.json").touch()
            self.assertEqual(scan.inventory([d])["status"], "INVALID_ROOTS")
        link = self.root / "shortcut"
        link.symlink_to(self.root / "W41")
        (self.root / "W41" / "nested").mkdir()
        os.mkfifo(self.root / "plan.json")
        report = scan.inventory([self.root])
        self.assertEqual(report["skipped"], dict(excluded=8, symlink=1, special=1))
        self.assertEqual(report["files"], {})
        for path in (link, link / "nested"):
            self.assertEqual(scan.inventory([path])["status"], "PARTIAL")

    def test_bounded_and_partial(self):
        d = self.root / "deeper"
        d.mkdir()
        (d / "plan.json").touch()
        report = scan.inventory([self.root], max_depth=0)
        self.assertEqual(report["skipped"], {"depth_limit": 1})
        self.assertEqual(report["status"], "PARTIAL")
        self.assertEqual(report["files"], {})
        report = scan.inventory([self.root], max_nodes=1)
        self.assertEqual(report["nodes"], 1)
        self.assertEqual(report["skipped"], {"node_limit": 1})
        report = scan.inventory([d, self.root / "absent"])
        self.assertEqual(report["errors"], {"missing": 1})
        self.assertEqual(report["files"], {"plan.json": 1})
        with patch.object(os, "scandir", side_effect=PermissionError):
            self.assertEqual(scan.inventory([d])["errors"], {"permission": 1})

    def test_invalid_arguments_do_not_scan(self):
        with patch.object(os, "scandir", side_effect=AssertionError):
            for roots in (
                [],
                ["/"],
                ["relative"],
                [self.root / ".."],
                [self.root, self.root / "sub"],
                [self.root, self.root],
                ["//root"],
                ["\0"],
            ):
                self.assertEqual(scan.inventory(roots)["status"], "INVALID_ROOTS")
            for limits in (dict(max_depth=-1), dict(max_nodes=True), dict(max_nodes=200001)):
                self.assertEqual(scan.inventory([self.root], **limits)["status"], "INVALID_ROOTS")

    def test_cli_redaction(self):
        for args, expected in [
            (["--root", "private-sample"], 2),
            (["--max-depth", "private-sample"], 2),
            (["--root", str(self.root / "private-sample")], 1),
            (["--root", str(self.root)], 0),
        ]:
            result = subprocess.run([sys.executable, "-B", "-S", scan.__file__, *args], capture_output=True, text=True)
            self.assertEqual(result.returncode, expected)
            self.assertEqual(result.stderr, "")
            self.assertNotIn("private-sample", result.stdout)
            self.assertFalse(json.loads(result.stdout)["e4_credit"])


if __name__ == "__main__":
    unittest.main()
