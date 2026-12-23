"""Offline commitment and single publication checks. Temporary evidence root only."""

import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_forward_job as job
from pair_basis_evidence import digest
from test_pair_basis_forward import FIRST, LAST, WINDOWS, experiment


def bind(data):
    data["replica_digest"] = digest(data["evidence"])
    data["receipt"] = {
        "complete": True,
        "tape_digest": data["evidence"]["tape_digest"],
        "evidence_digest": data["replica_digest"],
        "reviewer": data["registration"]["reviewer"],
        "verified_windows": dict(WINDOWS),
    }


class ForwardJobTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.folder = self.root / ".agent-state" / "research" / "pair_basis_forward"
        for p in (
            patch.object(job, "ROOT", self.root),
            patch.object(job, "_now_ms", return_value=LAST + 2 * 86_400_000),
        ):
            p.start()
            self.addCleanup(p.stop)
        self.bundle = experiment()
        bind(self.bundle)

    def register(self):
        with patch.object(job, "_now_ms", return_value=FIRST - 1):
            return job.register(self.bundle["registration"])

    def test_two_concurrent_invocations_publish_once(self):
        self.assertEqual(self.register(), self.register())
        with patch.object(job, "evaluate_forward", wraps=job.evaluate_forward) as evaluate:
            with ThreadPoolExecutor(max_workers=2) as pool:
                a, b = pool.map(job.run_once, [self.bundle, self.bundle])
            self.assertEqual(a, b)
            self.assertEqual(a["status"], "REVIEW_READY")
            self.assertEqual(evaluate.call_count, 1)
        self.assertEqual(len(list(self.folder.glob("*.complete.json"))), 1)
        self.bundle["receipt"]["verified_windows"]["w01"] = "d" * 64
        with self.assertRaises(ValueError):
            job.run_once(self.bundle)

    def test_rejects_swapped_tapes_before_first_publication(self):
        self.register()
        windows = self.bundle["receipt"]["verified_windows"]
        windows["w01"], windows["w02"] = windows["w02"], windows["w01"]
        with self.assertRaisesRegex(ValueError, "window_receipt_mismatch"):
            job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_no_late_registration_no_substituted_evidence(self):
        with self.assertRaisesRegex(ValueError, "late_registration"):
            job.register(self.bundle["registration"])
        with self.assertRaisesRegex(ValueError, "not_registered"):
            job.run_once(self.bundle)
        self.register()
        self.bundle["evidence"]["tape_digest"] = "d" * 64
        with self.assertRaises(ValueError):
            job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_partial_registration_role_and_stale_implementation(self):
        self.register()
        with patch.object(job, "_program_digest", return_value="c" * 64), self.assertRaises(ValueError):
            job.run_once(self.bundle)
        self.bundle["receipt"]["reviewer"] = "one"
        with self.assertRaises(ValueError):
            job.run_once(self.bundle)
        bind(self.bundle)
        self.bundle["receipt"]["complete"] = False
        with self.assertRaises(ValueError):
            job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_registration_freezes_execution_and_cash_accounting(self):
        self.register()
        read = Path.read_bytes
        for dependency in (
            "pair_basis_replay_market.py",
            "pair_basis_native.py",
            "pair_basis_journal.py",
            "pair_basis_breaker.py",
            "quant_breaker_suite.py",
        ):

            def altered(path, name=dependency):
                return read(path) + (b"# changed" if path.name == name else b"")

            with (
                self.subTest(dependency=dependency),
                patch.object(Path, "read_bytes", altered),
                self.assertRaises(ValueError),
            ):
                job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_interrupted_publication_does_not_become_a_cached_result(self):
        self.register()
        with patch.object(job.os, "replace", side_effect=OSError), self.assertRaises(OSError):
            job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.complete.json")))
        self.assertEqual(job.run_once(self.bundle)["status"], "REVIEW_READY")

    def test_missing_evidence_bypasses_publication(self):
        self.register()
        del self.bundle["evidence"]["scenarios"]["a"]["portfolio_A"]
        bind(self.bundle)
        self.assertEqual(job.run_once(self.bundle)["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_symlink_root_rejected(self):
        target = self.root / "outside"
        target.mkdir()
        (self.root / ".agent-state").symlink_to(target, target_is_directory=True)
        with self.assertRaises(ValueError):
            self.register()
        self.assertEqual(list(target.iterdir()), [])
