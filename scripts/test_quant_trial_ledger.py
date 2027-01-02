"""Only synthetic inputs and isolated inventories."""
import json
import subprocess
import sys
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import quant_research_runner as runner
from _research_test_fixtures import _audited_funding, attach_tape_binding, healthy_metrics
from _test_tmp import non_sealed_tempdir
from quant_breaker_suite import BreakerThresholds
from quant_trial_ledger import TrialLedgerError, audit_budget


class TrialAccountingTests(unittest.TestCase):
    def setUp(self):
        root = non_sealed_tempdir()
        self.addCleanup(root.cleanup)
        self.root = Path(root.name)
        self.inv = self.root / "inventory.ndjson"
        self.journal = self.root / "inventory.ndjson.trials.ndjson"
        self.sample = healthy_metrics(with_duration=True)
        self.sample["trials"] = {"a": [4, 5, 6] * 2, "b": [2, 1, 4] * 2}

    def evaluate(self, name="test", *, arm: str | None = "a", env=None, record=True, sample=None):
        source = self.root / (name + ".json")
        source.write_text(json.dumps(self.sample if sample is None else sample))
        return runner.run_research_pipeline(
            family="demo", input_path=source, out_dir=self.root / name,
            inventory_path=self.inv, record_inventory_path=self.inv if record else None,
            thresholds=BreakerThresholds(strict=True), arm=arm, bootstrap_n=16,
            env={} if env is None else env,
        )

    def events(self):
        return [json.loads(line) for line in self.journal.read_text().splitlines()]

    def test_reservation_precedes_score_and_replay_is_not_another_search(self):
        def inspect(*args, **kwargs):
            self.assertEqual(self.events()[-1]["event"], "RESERVED")
            return original(*args, **kwargs)

        original = runner.run_breaker_suite
        with patch.object(runner, "run_breaker_suite", side_effect=inspect):
            run = self.evaluate()
        self.assertEqual(run["trial_accounting"]["new_trials"], 2)
        self.assertEqual(run["m_cum_effective"], 2)
        self.assertEqual(run["selection_binding"]["status"], "BOUND")
        self.assertFalse(run["live_authorized"])
        self.assertEqual([r["event"] for r in self.events()], ["RESERVED", "DISCLOSURE", "PUBLISHED"])
        record = json.loads(self.inv.read_text())
        self.assertEqual(record["statistical_verdict"], run["statistical_verdict"]["status"])
        self.assertEqual(record["trial_accounting"], run["trial_accounting"])
        self.assertNotIn("net_cash", self.journal.read_text())
        again = self.evaluate("repeat")
        self.assertEqual(again["trial_accounting"]["new_trials"], 0)
        self.assertEqual(again["m_cum_effective"], 2)
        self.sample["trials"]["b"][0] += 1
        self.assertEqual(self.evaluate("changed")["m_cum_effective"], 4)

    def test_cash_and_score_match_for_the_two_equal_total_arms(self):
        # Same total, materially different Sharpe. Only A matches the reported series.
        trial = healthy_metrics(with_duration=True)
        trial["trials"] = {"A": [1, 9] * 3, "B": [2, 8] * 3}
        for row, amount in zip(trial["windows"], trial["trials"]["A"], strict=True):
            row.update(net_cash_usd=amount, **_audited_funding(amount))
            for sym, weight in zip(row["symbols"], (.375, .375, .25), strict=True):
                part = amount * weight
                sym["report"].update(net_cash_usd=part, **_audited_funding(part))
        attach_tape_binding(trial)
        floor = {"ALEPH_MCUM_TRIALS": "20"}
        for arm in ("absent", "B"):
            with self.assertRaises(runner.RunnerGateBlockedError):
                self.evaluate(arm=arm, sample=trial, env=floor)
        run = self.evaluate(arm="A", sample=trial, env=floor)
        self.assertEqual(run["recommended_status"], "CANDIDATE")
        self.assertEqual(run["statistical_verdict"]["status"], "NOT_PROVEN")
        self.assertEqual(run["research_review"], "NOT_READY")
        sheet = json.loads((self.root / "test" / "tearsheet.json").read_text())
        # Includes W7.2 null sampling variance floor 1/(T-1)=1/5 on expected_max_sharpe.
        self.assertAlmostEqual(sheet["statistics"]["dsr"]["dsr_effective"], .74242636, places=6)
        diag = self.evaluate("explore", arm=None, sample=trial, env=floor)
        self.assertEqual(diag["research_review"], "DIAGNOSTIC_ONLY")
        self.assertEqual(audit_budget(self.inv)["min_m_cum_trials"], 20)

    def test_incorrect_label_is_recorded_without_any_score(self):
        with self.assertRaises(runner.RunnerGateBlockedError):
            self.evaluate(arm="absent")
        self.assertFalse(self.inv.exists())
        self.assertFalse((self.root / "test").exists())
        self.assertEqual([row["event"] for row in self.events()], ["RESERVED", "FAILED"])
        self.assertEqual(self.evaluate()["m_cum_effective"], 2)

    def test_bad_inventory_or_damaged_sidecar_never_lowers_the_floor(self):
        self.inv.write_text('{"family":"one"}\n{"family":"two"}\n')
        self.assertEqual(self.evaluate()["m_cum_effective"], 4)
        self.journal.write_text("")
        with self.assertRaises(runner.RunnerGateBlockedError):
            self.evaluate("missing")
        self.inv.write_text("invalid\n")
        with self.assertRaises(runner.RunnerGateBlockedError):
            self.evaluate("bad")

    def test_failed_publication_consumes_budget_without_claiming_success(self):
        with patch.object(runner, "_publish_reports", side_effect=OSError), self.assertRaises(OSError):
            self.evaluate()
        self.assertEqual([e["event"] for e in self.events()], ["RESERVED", "DISCLOSURE", "FAILED"])
        self.assertEqual(self.evaluate()["m_cum_effective"], 2)

    def test_floor_counts_and_no_record_is_diagnostic(self):
        result = self.evaluate(env={"ALEPH_MCUM_TRIALS": "20"})
        self.assertEqual(result["m_cum_effective"], 20)
        self.sample["trials"]["b"][0] += 1
        self.assertEqual(self.evaluate("next")["m_cum_effective"], 22)
        events = self.events()
        diag = self.evaluate("diag", record=False)
        self.assertEqual(diag["research_review"], "DIAGNOSTIC_ONLY")
        self.assertEqual(self.events(), events)
        with self.assertRaises(runner.RunnerGateBlockedError):
            self.evaluate(env={"ALEPH_MCUM_TRIALS": "-1"})

    def test_concurrent_batches_distinct_and_duplicate(self):
        def submit(i):
            data = dict(self.sample, variant=i % 2)
            return self.evaluate(f"batch_{i}", sample=data)["trial_accounting"]

        with ThreadPoolExecutor(max_workers=4) as pool:
            accounts = list(pool.map(submit, range(4)))
        self.assertEqual(sum(a["new_trials"] for a in accounts), 4)
        self.assertEqual(max(a["cumulative_trials"] for a in accounts), 4)
        self.assertEqual(len({a["attempt_id"] for a in accounts}), 4)

    def test_stale_report_and_interrupted_attempt_have_no_free_reset(self):
        self.inv.write_text('{"family":"past","m_cum_effective":100}\n')
        original = self.evaluate("first")
        self.assertEqual(original["m_cum_effective"], 102)
        first = self.root / "first" / "run_manifest.json"
        self.assertTrue(audit_budget(self.inv, first)["current_budget"])
        self.sample["trials"]["b"][0] += 1
        with self.assertRaises(runner.RunnerGateBlockedError):
            self.evaluate("failed", arm="unknown")
        self.assertEqual(audit_budget(self.inv)["min_m_cum_trials"], 104)
        self.assertTrue(audit_budget(self.inv, first)["needs_rescore"])
        # Emulate a process death between fsync of the reservation and evaluation.
        self.journal.write_text("\n".join(self.journal.read_text().splitlines()[:-1]) + "\n")
        self.assertEqual(audit_budget(self.inv)["unfinished"], 1)
        self.assertEqual(self.evaluate("retry")["m_cum_effective"], 104)
        first.write_bytes(first.read_bytes() + b" ")
        with self.assertRaises(TrialLedgerError):
            audit_budget(self.inv, first)

    def test_replaced_inventory_status_blocks_scoring_even_when_trial_count_matches(self):
        self.evaluate()
        row = json.loads(self.inv.read_text())
        row["status"] = "PASSED"
        self.inv.write_text(json.dumps(row) + "\n")
        with self.assertRaises(runner.RunnerGateBlockedError):
            self.evaluate("other")

    def test_isolated_budget_cli_checks_current_stale_and_replaced_artifacts(self):
        self.evaluate("first")
        report = self.root / "first"
        manifest = report / "run_manifest.json"
        script = Path(__file__).resolve().with_name("quant_trial_ledger.py")

        def audit(expected):
            proc = subprocess.run(
                [sys.executable, "-I", "-B", "-S", script, "--inventory", self.inv, "--manifest", manifest],
                capture_output=True, text=True, check=False, cwd=self.root,
            )
            self.assertEqual(proc.returncode, expected)
            self.assertFalse(proc.stderr)
            self.assertNotIn("net_cash", proc.stdout)
            self.assertNotIn(str(self.root), proc.stdout)
            result = json.loads(proc.stdout)
            self.assertFalse(result["live_authorized"])
            return result

        self.assertTrue(audit(0)["current_budget"])
        self.sample["trials"]["b"][0] += 1
        self.evaluate("second")
        self.assertTrue(audit(1)["needs_rescore"])
        for filename in ("tearsheet.json", "tearsheet.html", "breaker_report.json"):
            target = report / filename
            original = target.read_bytes()
            target.write_bytes(original + b" ")
            self.assertEqual(audit(2)["status"], "INVALID_HISTORY")
            target.write_bytes(original)
        self.assertEqual(audit(1)["min_m_cum_trials"], 4)

    def test_conflicting_destinations_never_overwrite_inventory(self):
        self.inv = self.root / "test" / "run_manifest.json"
        with self.assertRaisesRegex(runner.RunnerGateBlockedError, "distinct paths"):
            self.evaluate()
        self.assertFalse(self.inv.exists())

    def test_suites_use_the_resolved_identity_for_retries(self):
        report = healthy_metrics(with_duration=True)
        payload = {"suites": {"first": {"a": report, "b": report}, "second": {"c": report, "d": report}}}
        result = self.evaluate("first", arm="a", sample=payload)
        self.assertEqual(result["suite"], "first")
        self.assertEqual(result["m_cum_effective"], 2)
        self.assertEqual(self.evaluate("sibling", arm="b", sample=payload)["m_cum_effective"], 2)
        self.assertEqual(self.evaluate("second", arm="c", sample=payload)["m_cum_effective"], 4)

    def test_separate_write_inventory_cannot_reset_the_review_budget(self):
        self.inv.write_text('{"family":"past","m_cum_effective":100}\n')
        source = self.root / "single.json"
        source.write_text(json.dumps(healthy_metrics(with_duration=True)))
        result = runner.run_research_pipeline(
            family="demo", input_path=source, out_dir=self.root / "out", inventory_path=self.inv,
            record_inventory_path=self.root / "new.ndjson", thresholds=BreakerThresholds(strict=True),
            bootstrap_n=16, env={},
        )
        self.assertEqual(result["research_review"], "DIAGNOSTIC_ONLY")
        self.assertIn("different_inventories", result["review_limits"])
        self.assertFalse(result["live_authorized"])

    def test_declared_diagnostic_series_cannot_be_upgraded_to_selection(self):
        sample = dict(healthy_metrics(with_duration=True), split_role="diagnostic")
        for payload in (sample, {"suites": {"first": {"a": sample}}}):
            with self.assertRaisesRegex(runner.RunnerGateBlockedError, "split"):
                self.evaluate(sample=payload)
        data = healthy_metrics(with_duration=True)
        data["windows"][0]["split"] = "diagnostic"
        with self.assertRaisesRegex(runner.RunnerGateBlockedError, "split"):
            self.evaluate(sample=data)
        self.assertFalse(self.inv.exists())

    def test_unbound_search_cannot_be_reviewed_even_with_complete_breaker(self):
        run = self.evaluate(arm=None)
        self.assertEqual(run["selection_binding"]["status"], "UNBOUND")
        self.assertEqual(run["statistical_verdict"]["status"], "DIAGNOSTIC_ONLY")
        self.assertEqual(run["research_review"], "DIAGNOSTIC_ONLY")
        self.assertFalse(run["live_authorized"])

    def test_duplicate_json_keys_cannot_hide_candidates(self):
        src = self.root / "duplicate"
        src.write_text('{"trials":{"a":[1],"a":[2]}}')
        with self.assertRaisesRegex(runner.RunnerGateBlockedError, "duplicate"):
            runner.run_research_pipeline(family="synthetic", input_path=src, out_dir=self.root / "out",
                                         inventory_path=self.inv, record_inventory_path=self.inv, env={})


if __name__ == "__main__":
    unittest.main()
