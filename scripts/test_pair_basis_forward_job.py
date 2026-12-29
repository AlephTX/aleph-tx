"""Offline commitment and single publication checks. Temporary evidence root only."""

import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from copy import deepcopy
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

    def test_correction_cannot_swap_the_original_verified_window_bytes(self):
        self.register()
        partial = deepcopy(self.bundle)
        partial["evidence"]["complete"] = False
        bind(partial)
        self.assertEqual(job.run_once(partial)["status"], "INCOMPLETE_EVIDENCE")
        replacement = deepcopy(self.bundle)
        windows = dict(WINDOWS)
        windows["w01"], windows["w02"] = windows["w02"], windows["w01"]
        replacement["evidence"]["tape_digest"] = job.tape_digest(windows)
        bind(replacement)
        replacement["receipt"]["verified_windows"] = windows
        with patch.object(job, "evaluate_forward", wraps=job.evaluate_forward) as evaluate:
            with self.assertRaisesRegex(ValueError, "changed_window_receipt"):
                job.run_once(replacement)
            evaluate.assert_not_called()
        self.assertEqual(len(list(self.folder.glob("*.attempt.json"))), 1)
        self.assertEqual(job.run_once(self.bundle)["status"], "REVIEW_READY")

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
            "pair_basis_markouts.py",
            "pair_basis_native.py",
            "pair_basis_journal.py",
            "pair_basis_breaker.py",
            "quant_breaker_suite.py",
            "quant_trial_ledger.py",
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

    def test_corrections_and_disclosure_have_separate_records(self):
        self.register()
        partial = deepcopy(self.bundle)
        del partial["evidence"]["scenarios"]["b"]["portfolio_A"]["fees_usd"]
        bind(partial)
        first = job.run_once(partial)
        self.assertEqual(first["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual(first["scenarios"], [])
        (gap,) = self.folder.glob("*.incomplete.json")
        self.assertEqual((job._read(gap) or {})["reasons"], ["missing_cash_components"])
        self.assertNotIn("portfolio_A", gap.read_text())
        self.assertFalse(list(self.folder.glob("*.complete.json")))
        final = job.run_once(self.bundle)
        self.assertEqual(final["status"], "REVIEW_READY")
        self.assertEqual(job.run_once(self.bundle), final)
        self.assertEqual(len(list(self.folder.glob("*.attempt.json"))), 2)
        (done,) = self.folder.glob("*.complete.json")
        self.assertIn("recorded_ms", job._read(done) or {})
        with self.assertRaises(ValueError):
            job.run_once(partial)

    def test_missing_records_are_repairable_before_any_disclosure(self):
        self.register()
        for fault in ("paired", "outcome", "risk", "days", "daily_net", "slot", "missing_complete"):
            with self.subTest(fault=fault):
                partial = deepcopy(self.bundle)
                case = partial["evidence"]["scenarios"]["b"]
                arm = case["portfolio_A"]
                if fault == "paired":
                    del case["paired"]
                elif fault == "outcome":
                    case["paired"]["A"].pop()
                elif fault == "risk":
                    del arm["max_drawdown_usd"]
                elif fault == "days":
                    arm["complete"] = False
                    del arm["days"]
                elif fault == "daily_net":
                    arm["days"][1]["net_usd"] = None
                elif fault == "slot":
                    del arm["days"][0]["by_slot"]["s0"]
                else:
                    del partial["evidence"]["complete"]
                bind(partial)
                report = job.run_once(partial)
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                self.assertEqual(report["scenarios"], [])
                self.assertFalse(list(self.folder.glob("*.complete.json")))
        self.assertEqual(len(list(self.folder.glob("*.incomplete.json"))), 7)
        self.assertEqual(job.run_once(self.bundle)["status"], "REVIEW_READY")

    def test_stopped_breaker_cannot_be_replaced_after_a_repairable_gap(self):
        self.register()
        partial = deepcopy(self.bundle)
        del partial["evidence"]["complete"]
        bind(partial)
        self.assertEqual(job.run_once(partial)["status"], "INCOMPLETE_EVIDENCE")
        partial["evidence"]["scenarios"]["a"]["breaker"]["status"] = "STOP_RISK"
        bind(partial)
        report = job.run_once(partial)
        self.assertEqual(report["status"], "STOP_RISK")
        self.assertEqual(report["scenarios"], [])
        self.assertEqual(report, job.run_once(partial))
        with self.assertRaisesRegex(ValueError, "risk_stopped"):
            job.run_once(self.bundle)
        self.assertEqual(len(list(self.folder.glob("*.stop.json"))), 1)
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_unexpected_lookup_failure_does_not_issue_a_correction_receipt(self):
        self.register()
        with patch.object(job, "evaluate_forward", side_effect=KeyError), self.assertRaises(KeyError):
            job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.incomplete.json")))
        alternate = deepcopy(self.bundle)
        del alternate["evidence"]["scenarios"]["a"]["paired"]
        bind(alternate)
        with self.assertRaisesRegex(ValueError, "unfinished_attempt"):
            job.run_once(alternate)
        self.assertEqual(job.run_once(self.bundle)["status"], "REVIEW_READY")

    def test_risk_stop_survives_correction_and_incomplete_evidence(self):
        self.register()
        incident = deepcopy(self.bundle)
        incident["evidence"]["complete"] = False
        incident["evidence"]["scenarios"]["b"]["portfolio_A"]["safety_incident"] = True
        bind(incident)
        first = job.run_once(incident)
        self.assertEqual(first["status"], "STOP_RISK")
        self.assertEqual(first["scenarios"], [])
        self.assertEqual(first, job.run_once(incident))
        with self.assertRaisesRegex(ValueError, "risk_stopped"):
            job.run_once(self.bundle)
        self.assertFalse(list(self.folder.glob("*.complete.json")))
        self.assertEqual(len(list(self.folder.glob("*.stop.json"))), 1)
        self.assertEqual(len(list(self.folder.glob("*.attempt.json"))), 1)

    def test_interrupted_evaluation_only_retries_the_same_receipt(self):
        self.register()
        with patch.object(job, "evaluate_forward", side_effect=OSError), self.assertRaises(OSError):
            job.run_once(self.bundle)
        alternate = deepcopy(self.bundle)
        alternate["evidence"]["scenarios"]["a"]["portfolio_A"]["fees_usd"] = None
        bind(alternate)
        with self.assertRaisesRegex(ValueError, "unfinished_attempt"):
            job.run_once(alternate)
        self.assertEqual(job.run_once(self.bundle)["status"], "REVIEW_READY")
        self.assertEqual(len(list(self.folder.glob("*.attempt.json"))), 1)

    def test_interrupted_risk_publication_cannot_be_replaced_by_clean_report(self):
        self.register()
        incident = deepcopy(self.bundle)
        incident["evidence"]["safety_incident"] = True
        bind(incident)
        write = job._publish

        def interrupt(path, payload):
            if path.name.endswith(".stop.json"):
                raise OSError("simulated interruption")
            return write(path, payload)

        with patch.object(job, "_publish", side_effect=interrupt), self.assertRaises(OSError):
            job.run_once(incident)
        with self.assertRaisesRegex(ValueError, "unfinished_attempt"):
            job.run_once(self.bundle)
        self.assertEqual(job.run_once(incident)["status"], "STOP_RISK")
        self.assertFalse(list(self.folder.glob("*.complete.json")))

    def test_old_unindexed_registrations_are_reported_and_untouched(self):
        self.folder.mkdir(mode=0o700, parents=True)
        prior = {"manifest": "1" * 64, "program": "0" * 64, "registered_ms": FIRST - 1}
        path = self.folder / f"{prior['manifest']}.registration.json"
        job._publish(path, prior)
        self.assertEqual(self.register()["legacy_unindexed"], 1)
        self.assertEqual(job._read(path), prior)

    def test_concurrent_registrations_cannot_reserve_a_shared_study_window(self):
        original = self.bundle["registration"]
        revised = dict(original, parent_study="PRIOR   Study", seed=42, allowed_windows=["W01", "w77"])

        def try_register(plan):
            try:
                return job.register(plan)["status"]
            except ValueError as exc:
                return str(exc)

        with patch.object(job, "_now_ms", return_value=FIRST - 1), ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(try_register, [original, revised]))
            self.assertCountEqual(results, ["REGISTERED", "study_window_reserved"])
            self.assertEqual(job.register(dict(original, allowed_windows=["w78"]))["status"], "REGISTERED")
            self.assertEqual(job.register(dict(original, parent_study="other"))["status"], "REGISTERED")

    def test_symlink_root_rejected(self):
        target = self.root / "outside"
        target.mkdir()
        (self.root / ".agent-state").symlink_to(target, target_is_directory=True)
        with self.assertRaises(ValueError):
            self.register()
        self.assertEqual(list(target.iterdir()), [])
