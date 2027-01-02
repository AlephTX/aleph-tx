#!/usr/bin/env python3
"""Unit tests for unified 5-stage `quant_research_runner.py`."""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
import unittest
from contextlib import chdir
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from _research_test_fixtures import healthy_metrics  # noqa: E402
from _test_tmp import non_sealed_tempdir  # noqa: E402
from quant_breaker_suite import BreakerThresholds, run_breaker_suite  # noqa: E402
from quant_research_runner import (  # noqa: E402
    RunnerGateBlockedError,
    run_closed_loop_research_pipeline,
    run_research_pipeline,
)
from quant_research_runner import (  # noqa: E402
    main as runner_main,
)
from quant_tearsheet import format_tearsheet_summary  # noqa: E402


def _exec_safe_tempdir() -> TemporaryDirectory[str]:
    """Delegate to shared executable-safe temporary directory helper."""
    from _test_tmp import exec_safe_tempdir

    return exec_safe_tempdir(SCRIPT_DIR)


class QuantResearchRunnerTest(unittest.TestCase):
    def test_write_inventory_refusal_never_publishes_candidate(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            source, out, inv = root / "input", root / "out", root / "write"
            source.write_text(json.dumps(healthy_metrics(with_duration=True)))
            block = json.dumps({"family": "demo", "status": "FROZEN"}) + "\n"
            inv.write_text(block)

            def run():
                return run_research_pipeline(
                    family="demo", input_path=source, out_dir=out, inventory_path=root / "read",
                    record_inventory_path=inv, env={}, bootstrap_n=16,
                )

            with self.assertRaises(RunnerGateBlockedError):
                run()
            self.assertFalse(out.exists())
            inv.write_text("")
            run()
            previous = {p.name: p.read_bytes() for p in out.iterdir()}
            first = inv.read_text()
            source.write_text(json.dumps(healthy_metrics()))
            def freeze(*args, **kwargs):
                inv.write_text(first + block)
                return run_breaker_suite(*args, **kwargs)

            with mock.patch("quant_research_runner.run_breaker_suite", side_effect=freeze):
                with self.assertRaises(RunnerGateBlockedError):
                    run()
            self.assertEqual(inv.read_text(), first + block)
            self.assertEqual(previous, {p.name: p.read_bytes() for p in out.iterdir()})

    def test_interrupted_publication_restores_previous_reports_and_allows_retry(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            source, out, inv = root / "input", root / "out", root / "inventory"

            def run():
                return run_research_pipeline(
                    family="demo", input_path=source, out_dir=out,
                    inventory_path=inv, record_inventory_path=inv, env={}, bootstrap_n=16,
                )

            source.write_text(json.dumps(healthy_metrics()))
            run()
            previous = {p.name: p.read_bytes() for p in out.iterdir()}
            source.write_text(json.dumps(healthy_metrics(with_duration=True)))
            replace = Path.replace

            def fail_last(path, target):
                if target == out / "run_manifest.json":
                    raise OSError("manifest unavailable")
                return replace(path, target)

            with mock.patch.object(Path, "replace", fail_last), self.assertRaises(OSError):
                run()
            self.assertEqual(previous, {p.name: p.read_bytes() for p in out.iterdir()})
            result = run()
            for entry in result["artifacts"].values():
                self.assertEqual(hashlib.sha256(Path(entry["path"]).read_bytes()).hexdigest(), entry["sha256"])

    def test_input_hash_uses_the_parsed_utf8_bytes_only(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            source = root / "metrics.json"
            output = root / "out"
            payload = dict(healthy_metrics(with_duration=True), note="测试")
            original = (json.dumps(payload, ensure_ascii=False) + "\r\n").encode()
            digest = hashlib.sha256(original).hexdigest()
            source.write_bytes(original)

            def run():
                return run_research_pipeline(
                    family="example", input_path=source, out_dir=output,
                    inventory_path=root / "inventory", bootstrap_n=16, env={},
                )

            original_open = Path.open
            reads = []

            def switch(path, mode="r", *args, **kwargs):
                handle = original_open(path, mode, *args, **kwargs)
                if path == source and mode.startswith("r"):
                    reads.append(mode)
                    replacement = root / "replacement"
                    replacement.write_bytes(b'{"windows":[]}')
                    replacement.replace(source)
                return handle

            with mock.patch.object(Path, "open", switch):
                result = run()
            self.assertEqual(len(reads), 1)
            self.assertEqual(result["summary"]["window_count"], 6)
            self.assertEqual(result["input_sha256"], digest)
            self.assertEqual(result["artifacts"]["input"]["sha256"], digest)
            self.assertEqual(json.loads((output / "tearsheet.json").read_bytes())["input_sha256"], digest)
            for bad in (b"", b"{", b'"\xff"'):
                source.write_bytes(bad)
                with self.assertRaises((UnicodeDecodeError, json.JSONDecodeError)):
                    run()

    def test_closed_loop_replays_checked_snapshot_and_preserves_path_precedence(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            parent, cwd = root / "suite", root / "cwd"
            parent.mkdir()
            cwd.mkdir()
            for p in (parent / "cfg", parent / "tape", cwd / "tape"):
                p.touch()
            source, fake = parent / "config.json", root / "mock"
            fake.write_bytes(b"dummy")
            payload = {"entries": [{"config_path": "cfg", "tape_path": "tape"}]}
            raw = (json.dumps(payload) + "\r\n").encode()
            source.write_bytes(raw)
            seen = []

            def run_simulation(cmd, **kwargs):
                source.write_text('{"entries":[]}')
                seen.append(Path(cmd[-1]).read_bytes())
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(healthy_metrics(with_duration=True)))

            with chdir(cwd), mock.patch("quant_research_runner.subprocess.run", side_effect=run_simulation):
                result = run_closed_loop_research_pipeline(
                    family="example", replay_suite_config=source, cross_venue_bin=fake,
                    out_dir=root / "out", inventory_path=root / "inventory", env={}, bootstrap_n=16,
                )
            entry = json.loads(seen[0])["entries"][0]
            self.assertEqual(cwd / entry["tape_path"], cwd / "tape")
            self.assertEqual(cwd / entry["config_path"], parent / "cfg")
            meta = result["closed_loop"]
            self.assertEqual(meta["replay_suite_config_sha256"], hashlib.sha256(raw).hexdigest())
            self.assertEqual(meta["executed_config_sha256"], hashlib.sha256(seen[0]).hexdigest())
            self.assertEqual(json.loads((root / "out/run_manifest.json").read_bytes()), result)

            source.write_bytes(raw)
            parent.chmod(0o555)
            try:
                with chdir(cwd), mock.patch("quant_research_runner.subprocess.run") as replay:
                    replay.return_value = subprocess.CompletedProcess([], 0, stdout=json.dumps(healthy_metrics()))
                    readonly = run_closed_loop_research_pipeline(
                        family="demo", replay_suite_config=source, cross_venue_bin=fake,
                        out_dir=root / "readonly", inventory_path=root / "inventory", env={}, bootstrap_n=16,
                    )
                    self.assertEqual(readonly["closed_loop"]["executed_config_sha256"], meta["executed_config_sha256"])
            finally:
                parent.chmod(0o755)

    def test_diagnostic_and_admission_have_distinct_reasons(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            source, out = root / "input", root / "out"
            payload = healthy_metrics(with_duration=True)
            del payload["windows"][0]["terminal_drain_verified"]
            source.write_text(json.dumps(payload))
            result = run_research_pipeline(
                family="demo", input_path=source, out_dir=out, inventory_path=root / "inv", bootstrap_n=16, env={},
            )
            sheet = json.loads((out / "tearsheet.json").read_bytes())
            self.assertEqual(sheet["recommended_status"], result["recommended_status"])
            self.assertEqual(sheet["recommended_status"], "INCOMPLETE_EVIDENCE")
            self.assertEqual(sheet["verdict_reasons"], ["missing_terminal_evidence"])
            self.assertEqual(sheet["statistical_verdict"]["status"], "ADMISSION_READY")
            self.assertTrue(sheet["statistical_verdict"]["reasons"])
            for display in (format_tearsheet_summary(sheet), (out / "tearsheet.html").read_text()):
                self.assertIn("INCOMPLETE_EVIDENCE", display)
                self.assertIn("missing_terminal_evidence", display)
                self.assertIn("ADMISSION_READY", display)

    def test_capacity_and_coverage_control_candidate_status(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            inp = root / "fixture.json"
            payload = healthy_metrics(with_funding=False)
            payload["track"] = "track03"
            windows = payload["windows"]
            assert isinstance(windows, list)
            for idx, win in enumerate(windows):
                win.update({
                    "eval_start_ms": idx * 36_000_000, "eval_end_ms": (idx + 1) * 36_000_000, "max_gap_ms": 100,
                    "capacity": {
                        "quota_feasible": True, "peak_1m_budget_weight": 39, "budget_max_weight_per_window": 40,
                        "budget_overflow_dispatches": 0,
                        "orders_before_declared_start": 0, "fills_before_declared_start": 0,
                        "qualified_maker_volume_usd": None, "unverified_maker_volume_usd": 15000,
                    },
                })

            def evaluate() -> dict:
                inp.write_text(json.dumps(payload), encoding="utf-8")
                return run_research_pipeline(
                    family="synthetic_capacity", input_path=inp, out_dir=root / "out",
                    inventory_path=root / "inventory", bootstrap_n=16, env={},
                )

            qualified = evaluate()
            self.assertEqual(qualified["recommended_status"], "CANDIDATE")
            for win in windows:
                win.pop("portfolio_unverified_settlement_slots")
            self.assertEqual(evaluate()["recommended_status"], "CANDIDATE")
            report = json.loads((root / "out" / "breaker_report.json").read_text())
            self.assertIsNone(report["summary"]["funding_evidence_complete"])
            self.assertIsNone(qualified["capacity_evidence"]["qualified_maker_volume_usd"])
            self.assertEqual(qualified["capacity_evidence"]["unverified_maker_volume_usd"], 90000)
            del windows[0]["terminal_drain_verified"]
            self.assertEqual(evaluate()["kill_reason"], "missing_terminal_evidence")
            windows[0]["terminal_drain_verified"] = True
            # An aggregate summary cannot override a known infeasible window.
            payload["capacity_summary"] = {"quota_feasible_all_windows": True}
            cap = windows[0]["capacity"]
            cap["peak_1m_budget_weight"] = 55
            self.assertEqual(evaluate()["recommended_status"], "REJECTED_EXECUTION_CAPACITY")
            sheet = json.loads((root / "out" / "tearsheet.json").read_text(encoding="utf-8"))
            self.assertEqual(sheet["recommended_status"], "REJECTED_EXECUTION_CAPACITY")
            cap["budget_window_ms"] = 10000
            self.assertEqual(evaluate()["recommended_status"], "CANDIDATE")
            windows[0]["terminal_state_flat"] = False
            self.assertEqual(evaluate()["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            windows[0]["terminal_state_flat"] = True
            cap["peak_1m_budget_weight"] = 39
            cap["portfolio_cap_usd"] = 400
            self.assertEqual(evaluate()["recommended_status"], "INCOMPLETE_EVIDENCE")
            for win in windows[1:]:
                win["capacity"].update(portfolio_cap_usd=400, peak_admitted_entry_exposure_usd=395)
            self.assertEqual(evaluate()["recommended_status"], "INCOMPLETE_EVIDENCE")
            cap["peak_admitted_entry_exposure_usd"] = 401
            self.assertEqual(evaluate()["recommended_status"], "REJECTED_EXECUTION_CAPACITY")
            cap["peak_admitted_entry_exposure_usd"] = 400
            cap["peak_portfolio_worst_case_exposure_usd"] = 401
            self.assertEqual(evaluate()["recommended_status"], "CANDIDATE")
            cap["fills_before_declared_start"] = 1
            self.assertEqual(evaluate()["recommended_status"], "REJECTED_EXECUTION_CAPACITY")
            cap["fills_before_declared_start"] = 0
            cap["quota_feasible"] = None
            self.assertEqual(evaluate()["recommended_status"], "INCOMPLETE_EVIDENCE")
            cap["quota_feasible"] = True
            windows[0]["funding_attribution"] = {"unverified_settlement_slots": 1}
            unverified_slots = evaluate()
            self.assertEqual(unverified_slots["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            self.assertIn("unverified_funding_settlement_slots", unverified_slots["kill_reason"])
            windows[0].pop("funding_attribution")
            windows[0].pop("eval_end_ms")
            self.assertEqual(evaluate()["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            html = (root / "out" / "tearsheet.html").read_text(encoding="utf-8")
            self.assertIn("unverified_duration_window", html)
            self.assertIn("REJECTED_INCOMPLETE_COVERAGE", html)

    def test_unrun_parameter_arm_and_unaudited_arm_have_distinct_inventory_status(self) -> None:
        with non_sealed_tempdir() as tmp:
            path = Path(tmp)
            inputs = path / "metrics.json"
            inventory = path / "inventory.ndjson"

            def evaluate(report):
                inputs.write_text(json.dumps(report))
                return run_research_pipeline(
                    family="synthetic_separate_arm_audits", input_path=inputs, out_dir=path / "out",
                    inventory_path=inventory, record_inventory_path=inventory,
                    thresholds=BreakerThresholds(strict=True), bootstrap_n=16, env={},
                )

            report = healthy_metrics(with_duration=True)
            missing_neighbors = dict(report)
            del missing_neighbors["param_neighborhood"]
            unrun = evaluate(missing_neighbors)
            self.assertEqual(unrun["recommended_status"], "INCOMPLETE_EVIDENCE")
            self.assertIn("missing_param_neighborhood", unrun["kill_reason"])

            unbound = healthy_metrics(with_duration=True)
            unbound["latency_cohorts"]["310/310_feed250"]["windows"][0]["tape_sha256"] = "0" * 64
            rejected = evaluate(unbound)
            self.assertEqual(rejected["recommended_status"], "INCOMPLETE_EVIDENCE")
            self.assertIn("missing_matching_window_tape_evidence", rejected["kill_reason"])

            for arm in [report["param_neighborhood"][0], report["latency_cohorts"]["310/310_feed250"]]:
                del arm["funding_evidence_complete"], arm["funding_attribution"]
                for row in arm["windows"]:
                    del row["funding_evidence_complete"]
                    # Negative pre-funding amounts alone cannot establish an economic loss.
                    row["net_cash_usd"] = -1.0
            uncovered = evaluate(report)
            self.assertEqual(uncovered["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            self.assertIn("incomplete_neighbor_funding", uncovered["kill_reason"])
            self.assertIn("incomplete_latency_cohort_funding", uncovered["kill_reason"])
            self.assertEqual(evaluate(healthy_metrics(with_duration=True))["recommended_status"], "CANDIDATE")

    def test_blocks_sealed_w41_path_unless_override_set(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            sealed = root / "10_bronze_raw" / "tokyo-crypto-w41.ndjson.gz"
            sealed.parent.mkdir(parents=True, exist_ok=True)
            sealed.write_text("{}", encoding="utf-8")

            with self.assertRaises(RunnerGateBlockedError):
                run_research_pipeline(
                    family="fresh_candidate_a",
                    input_path=sealed,
                    out_dir=root / "out",
                    env={},
                )
            self.assertFalse((root / "out").exists())

    def test_blocks_dead_hypothesis_before_artifact_creation(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            inp = root / "report.json"
            inp.write_text(json.dumps(healthy_metrics()), encoding="utf-8")
            proc = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "quant_research_runner.py"),
                    "--family",
                    "B0_simultaneous_taker",
                    "--input",
                    str(inp),
                    "--out-dir",
                    str(root / "out"),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertFalse((root / "out").exists())

    def test_healthy_run_writes_artifacts_and_hashes(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            inp = root / "healthy.json"
            inv = root / "inventory.ndjson"
            out_dir = root / "run1"
            healthy_10h = healthy_metrics()
            healthy_10h["duration_hours"] = 10.0
            for win in healthy_10h["windows"]:  # type: ignore[attr-defined]
                win["eval_duration_ms"] = 36_000_000
            inp.write_text(json.dumps(healthy_10h), encoding="utf-8")

            manifest = run_research_pipeline(
                family="fresh_candidate_healthy",
                input_path=inp,
                out_dir=out_dir,
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(manifest["breaker_verdict"], "SURVIVED")
            self.assertEqual(manifest["recommended_status"], "CANDIDATE")
            for key in ("breaker_report_json", "tearsheet_json", "tearsheet_html"):
                art = Path(manifest["artifacts"][key]["path"])
                self.assertTrue(art.is_file())
            self.assertTrue((out_dir / "run_manifest.json").is_file())
            lines = inv.read_text(encoding="utf-8").strip().splitlines()
            self.assertEqual(len(lines), 1)
            self.assertEqual(json.loads(lines[0])["status"], "CANDIDATE")

    def test_killed_run_records_dead_status_and_blocks_repeat_without_reopen(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            inp = root / "killed.json"
            inv = root / "inventory.ndjson"
            bad = healthy_metrics()
            for row in bad["latency_cohorts"]["310/310_feed250"]["windows"]:
                row["net_cash_usd"] = -2.0
            inp.write_text(json.dumps(bad), encoding="utf-8")

            proc_kill = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "quant_research_runner.py"),
                    "--family",
                    "volatile_candidate_b",
                    "--input",
                    str(inp),
                    "--out-dir",
                    str(root / "run_kill"),
                    "--inventory",
                    str(inv),
                    "--record-inventory",
                    str(inv),
                    "--strict",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_kill.returncode, 1)
            manifest = json.loads((root / "run_kill" / "run_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["breaker_verdict"], "BREAKER_KILLED")
            self.assertEqual(manifest["recommended_status"], "DEAD")

            # Subsequent attempt without --reopen-reason must fail closed at Stage 2 (rc=2).
            proc_repeat = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_DIR / "quant_research_runner.py"),
                    "--family",
                    "volatile_candidate_b",
                    "--input",
                    str(inp),
                    "--out-dir",
                    str(root / "run_repeat"),
                    "--inventory",
                    str(inv),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_repeat.returncode, 2)
            self.assertFalse((root / "run_repeat").exists())

    def test_closed_loop_invokes_binary_and_blocks_nested_sealed_tape_path(self) -> None:
        with _exec_safe_tempdir() as tmp:
            root = Path(tmp)
            inv = root / "inventory.ndjson"
            fake_bin = root / "cross_venue"
            payload_json = json.dumps(healthy_metrics())
            fake_bin.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "assert len(sys.argv) == 3 and sys.argv[1] == 'basis-portfolio-replay'\n"
                f"print({payload_json!r})\n",
                encoding="utf-8",
            )
            fake_bin.chmod(0o755)

            sealed_cfg = root / "suite_sealed.json"
            sealed_cfg.write_text(
                json.dumps({"entries": [{"tape_path": "/lakehouse/20_silver_normalized/w41/nvda.parquet"}]}),
                encoding="utf-8",
            )
            with self.assertRaises(RunnerGateBlockedError):
                run_closed_loop_research_pipeline(
                    family="closed_loop_sealed_test",
                    replay_suite_config=sealed_cfg,
                    out_dir=root / "blocked_out",
                    cross_venue_bin=fake_bin,
                    inventory_path=inv,
                    env={},
                )
            self.assertFalse((root / "blocked_out").exists())

            ok_cfg = root / "suite_ok.json"
            ok_cfg.write_text(
                json.dumps({"entries": [{"tape_path": "/lakehouse/20_silver_normalized/w39/nvda.parquet"}]}),
                encoding="utf-8",
            )
            out_dir = root / "closed_ok"
            manifest = run_closed_loop_research_pipeline(
                family="closed_loop_candidate",
                replay_suite_config=ok_cfg,
                out_dir=out_dir,
                cross_venue_bin=fake_bin,
                inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(manifest["breaker_verdict"], "SURVIVED")
            self.assertEqual(manifest["closed_loop"]["replay_subcommand"], "basis-portfolio-replay")
            self.assertTrue((out_dir / "rust_replay_raw.json").is_file())
            ts_obj = json.loads((out_dir / "tearsheet.json").read_text(encoding="utf-8"))
            self.assertEqual(ts_obj.get("input_sha256"), manifest.get("input_sha256"))
            self.assertEqual(ts_obj.get("input_sha256"), manifest["artifacts"]["input"]["sha256"])

    def test_split_role_default_inventory_recording_and_mcum_passthrough(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            inp = root / "healthy.json"
            payload = healthy_metrics()
            payload["trials"] = {
                "arm_a": [4.0, 5.0, 6.0, 4.0, 5.0, 6.0],
                "arm_b": [1.0, 2.0, 0.5, 1.5, 2.0, 1.0],
            }
            inp.write_text(json.dumps(payload), encoding="utf-8")

            mock_default_inv = root / "isolated_default_inventory.ndjson"
            out_sel = root / "out_sel"
            with (
                mock.patch("quant_research_runner.DEFAULT_INVENTORY_PATH", mock_default_inv),
                mock.patch.dict(os.environ, {"ALEPH_MCUM_TRIALS": "18"}),
            ):
                rc = runner_main(
                    [
                        "--family",
                        "sel_dev_auto_rec",
                        "--input",
                        str(inp),
                        "--out-dir",
                        str(out_sel),
                        "--inventory",
                        str(mock_default_inv),
                        "--strict",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertTrue(mock_default_inv.is_file())
            lines = mock_default_inv.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 1)
            rec = json.loads(lines[0])
            self.assertEqual(rec["strategy_family"], "sel_dev_auto_rec")
            self.assertEqual(rec["split_role"], "selection_dev")
            self.assertEqual(rec["m_cum_effective"], 18)

            manifest = json.loads((out_sel / "run_manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["split_role"], "selection_dev")
            self.assertEqual(manifest["m_cum_effective"], 18)
            self.assertEqual(manifest["m_cum_env_applied"], 18)
            self.assertEqual(manifest["summary"]["dsr_effective_trials"], 18)
            tearsheet = json.loads((out_sel / "tearsheet.json").read_text(encoding="utf-8"))
            self.assertEqual(tearsheet["summary"]["dsr_effective_trials"], 18)
            self.assertEqual(tearsheet["summary"]["m_cum_env_applied"], 18)

            # `--no-record-inventory` suppresses auto-recording in selection_dev mode.
            mock_no_rec_inv = root / "should_not_exist_1.ndjson"
            with mock.patch("quant_research_runner.DEFAULT_INVENTORY_PATH", mock_no_rec_inv):
                rc_no_rec = runner_main(
                    [
                        "--family",
                        "sel_dev_no_rec",
                        "--input",
                        str(inp),
                        "--out-dir",
                        str(root / "out_no_rec"),
                        "--inventory",
                        str(mock_no_rec_inv),
                        "--no-record-inventory",
                        "--strict",
                    ]
                )
            self.assertEqual(rc_no_rec, 0)
            self.assertFalse(mock_no_rec_inv.exists())

            # `--split-role diagnostic` does not auto-record to DEFAULT_INVENTORY_PATH.
            mock_diag_inv = root / "should_not_exist_2.ndjson"
            with mock.patch("quant_research_runner.DEFAULT_INVENTORY_PATH", mock_diag_inv):
                rc_diag = runner_main(
                    [
                        "--family",
                        "diag_run",
                        "--input",
                        str(inp),
                        "--out-dir",
                        str(root / "out_diag"),
                        "--inventory",
                        str(mock_diag_inv),
                        "--split-role",
                        "diagnostic",
                        "--strict",
                    ]
                )
            self.assertEqual(rc_diag, 0)
            self.assertFalse(mock_diag_inv.exists())

    def test_runner_enforces_selection_dev_over_holdout_and_rejects_sub_10h_candidate(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            dual_path = root / "dual.json"
            dual_path.write_text(
                json.dumps({
                    "schema": "wp_r_g4_audit_redesign_v1",
                    "wp_r2_redesign": {
                        "canary_45_60": {
                            "selection_dev": {"windows": 4, "ntl": 500_000.0, "net": -20.0},
                            "holdout": {"windows": 4, "ntl": 500_000.0, "net": 100.0},
                        }
                    },
                }),
                encoding="utf-8",
            )
            inv = root / "inv.ndjson"
            m_dual = run_research_pipeline(
                family="dual_split_fam",
                input_path=dual_path,
                out_dir=root / "out_dual",
                suite="wp_r2_redesign",
                arm="canary_45_60",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                env={},
            )
            self.assertAlmostEqual(m_dual["summary"]["total_pnl_usd"], -20.0)
            self.assertEqual(m_dual["breaker_verdict"], "BREAKER_KILLED")
            self.assertEqual(m_dual["recommended_status"], "DEAD")

            short_path = root / "short.json"
            short_path.write_text(
                json.dumps({
                    "track": "track02",
                    "symbol_count": 3,
                    "full_10h_symbol_count": 0,
                    "portfolio_net_cash_usd": 18.0,
                    "portfolio_traded_notional_usd": 45_000.0,
                    "symbols": [
                        {
                            "symbol": s,
                            "report": {
                                "net_cash_usd": 6.0,
                                "traded_notional_usd": 15_000.0,
                                "eval_duration_ms": 9_000,
                                "is_full_10h_continuous": False,
                            },
                        }
                        for s in ("NVDA", "AAPL", "MSFT")
                    ],
                }),
                encoding="utf-8",
            )
            m_short = run_research_pipeline(
                family="short_sub10h_fam",
                input_path=short_path,
                out_dir=root / "out_short",
                split_role="diagnostic",
                inventory_path=inv,
                record_inventory_path=None,
                env={},
            )
            self.assertEqual(m_short["decision_unit"], "sub_10h_diagnostic_window")
            self.assertFalse(m_short["coverage_sufficient_10h"])
            self.assertEqual(m_short["breaker_verdict"], "BREAKER_KILLED")
            self.assertNotEqual(m_short["recommended_status"], "CANDIDATE")

    def test_strict_rejects_missing_duration_and_missing_evidence_maps_to_incomplete(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            p_missing_cov = root / "no_dur.json"
            p_missing_cov.write_text(json.dumps(healthy_metrics()), encoding="utf-8")
            inv = root / "inv.ndjson"
            m_cov = run_research_pipeline(
                family="missing_cov_fam",
                input_path=p_missing_cov,
                out_dir=root / "out_cov",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(m_cov["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            self.assertEqual(m_cov["kill_reason"], "incomplete_10h_coverage")

            p_missing_ev = root / "missing_ev.json"
            missing_arms = healthy_metrics(with_duration=True)
            del missing_arms["param_neighborhood"], missing_arms["latency_cohorts"]
            p_missing_ev.write_text(json.dumps(missing_arms), encoding="utf-8")
            m_ev = run_research_pipeline(
                family="missing_ev_fam",
                input_path=p_missing_ev,
                out_dir=root / "out_ev",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(m_ev["breaker_verdict"], "BREAKER_KILLED")
            self.assertEqual(m_ev["recommended_status"], "INCOMPLETE_EVIDENCE")

            # Strict gate must reject when only W01 reports 10h and W02..W06 omit duration.
            p_partial = root / "partial_windows.json"
            partial = healthy_metrics()
            partial["windows"][0]["eval_duration_ms"] = 36_000_000  # type: ignore[index]
            p_partial.write_text(json.dumps(partial), encoding="utf-8")
            m_partial = run_research_pipeline(
                family="partial_cov_fam",
                input_path=p_partial,
                out_dir=root / "out_partial",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(m_partial["decision_unit"], "unverified_duration_window")
            self.assertIsNone(m_partial["coverage_sufficient_10h"])
            self.assertEqual(m_partial["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            self.assertEqual(m_partial["kill_reason"], "incomplete_10h_coverage")

            # Coverage/overlap-only BREAKER_KILLED must record REJECTED_INCOMPLETE_COVERAGE, NOT DEAD,
            # so subsequent clean 6-window validation for the same family is NOT blocked!
            p_overlap = root / "overlap_cov.json"
            overlap_payload = healthy_metrics()
            for idx, win in enumerate(overlap_payload["windows"]):  # type: ignore[attr-defined]
                win["first_frame_ms"] = idx * 10_000_000
                win["last_frame_ms"] = idx * 10_000_000 + 36_000_000
                win["max_gap_ms"] = 100
            p_overlap.write_text(json.dumps(overlap_payload), encoding="utf-8")
            m_overlap = run_research_pipeline(
                family="cov_only_reusable_fam",
                input_path=p_overlap,
                out_dir=root / "out_overlap",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(m_overlap["breaker_verdict"], "BREAKER_KILLED")
            self.assertEqual(m_overlap["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")

            # Now run clean non-overlapping 6x10h windows for the SAME family without reopen_reason: must succeed!
            p_clean = root / "clean_six.json"
            clean_payload = healthy_metrics()
            clean_payload["duration_hours"] = 10.0
            for idx, win in enumerate(clean_payload["windows"]):  # type: ignore[attr-defined]
                win["first_frame_ms"] = idx * 40_000_000
                win["last_frame_ms"] = idx * 40_000_000 + 36_000_000
                win["max_gap_ms"] = 100
            p_clean.write_text(json.dumps(clean_payload), encoding="utf-8")
            m_clean = run_research_pipeline(
                family="cov_only_reusable_fam",
                input_path=p_clean,
                out_dir=root / "out_clean",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(m_clean["recommended_status"], "CANDIDATE")

            # Strict Track 02 payload with complete 10h coverage but unverified settlement slots
            # must reject as REJECTED_INCOMPLETE_COVERAGE with the funding slot reason (not incomplete_10h_coverage).
            p_unverified_funding = root / "unverified_funding.json"
            unverified_payload = healthy_metrics()
            unverified_payload["duration_hours"] = 10.0
            for idx, win in enumerate(unverified_payload["windows"]):  # type: ignore[attr-defined]
                win["first_frame_ms"] = idx * 40_000_000
                win["last_frame_ms"] = idx * 40_000_000 + 36_000_000
                win["max_gap_ms"] = 100
            unverified_payload["windows"][0]["funding_attribution"] = {  # type: ignore[index]
                "realized_funding_net_usd": 0.0,
                "unverified_settlement_slots": 3,
            }
            p_unverified_funding.write_text(json.dumps(unverified_payload), encoding="utf-8")
            m_unverified = run_research_pipeline(
                family="unverified_funding_fam",
                input_path=p_unverified_funding,
                out_dir=root / "out_unverified_funding",
                split_role="selection_dev",
                inventory_path=inv,
                record_inventory_path=inv,
                thresholds=BreakerThresholds(strict=True),
                env={},
            )
            self.assertEqual(m_unverified["breaker_verdict"], "BREAKER_KILLED")
            self.assertEqual(m_unverified["recommended_status"], "REJECTED_INCOMPLETE_COVERAGE")
            self.assertIn("unverified_funding_settlement_slots", m_unverified["kill_reason"])
            self.assertNotIn("incomplete_10h_coverage", m_unverified["kill_reason"])

    def test_purged_cv_none_purged_kfold_and_cpcv_with_embargo_and_pbo(self) -> None:
        with non_sealed_tempdir() as tmp:
            root = Path(tmp)
            inv = root / "inv.ndjson"
            payload = healthy_metrics(with_duration=True)
            # Expand to 24 overlapping-horizon samples (6 groups x 4 samples) so every CPCV split
            # exercises real purging + embargoing while retaining non-empty training folds.
            n_samples = 24
            payload["cv_samples"] = [
                {
                    "event_start_ms": i * 10_000,
                    "label_end_ms": i * 10_000 + 15_000,
                    "net_cash_usd": 2.0 + (i % 3) * 0.5,
                }
                for i in range(n_samples)
            ]
            # Candidate A has genuine persistent edge across all samples; Candidate B is noisy.
            payload["candidate_matrix"] = {
                "alpha_stable": [3.0 + 0.1 * (i % 4) for i in range(n_samples)],
                "noise_arm": [(-1.0 if i % 2 == 0 else 1.5) for i in range(n_samples)],
            }
            inp = root / "cv_fixture.json"
            inp.write_text(json.dumps(payload), encoding="utf-8")

            # 1. Backward compatibility: --cv-mode none omits purged_cv block and artifact.
            m_none = run_research_pipeline(
                family="cv_compat_none",
                input_path=inp,
                out_dir=root / "out_none",
                inventory_path=inv,
                bootstrap_n=16,
                env={},
            )
            self.assertNotIn("purged_cv", m_none)
            self.assertNotIn("purged_cv_json", m_none["artifacts"])
            self.assertFalse((root / "out_none" / "purged_cv.json").exists())

            # 2. PurgedKFold mode via CLI flags: verifies embargo isolation and fold summaries.
            out_kf = root / "out_kf"
            rc_kf = runner_main(
                [
                    "--family",
                    "cv_purged_kfold",
                    "--input",
                    str(inp),
                    "--out-dir",
                    str(out_kf),
                    "--inventory",
                    str(inv),
                    "--no-record-inventory",
                    "--bootstrap-n",
                    "16",
                    "--cv-mode",
                    "purged_kfold",
                    "--cv-splits",
                    "4",
                    "--cv-embargo-ms",
                    "5000",
                ]
            )
            self.assertEqual(rc_kf, 0)
            m_kf = json.loads((out_kf / "run_manifest.json").read_text(encoding="utf-8"))
            self.assertIn("purged_cv", m_kf)
            pcv_kf = m_kf["purged_cv"]
            self.assertEqual(pcv_kf["mode"], "purged_kfold")
            self.assertEqual(pcv_kf["n_splits"], 4)
            self.assertEqual(pcv_kf["embargo_ms"], 5000)
            self.assertTrue(pcv_kf["isolation_verified"])
            self.assertGreater(pcv_kf["summary"]["total_purged"], 0)
            self.assertGreater(pcv_kf["summary"]["total_embargoed"], 0)
            self.assertEqual(pcv_kf["summary"]["positive_oos_fraction"], 1.0)
            self.assertIsNone(pcv_kf["cpcv_pbo"])
            self.assertTrue((out_kf / "purged_cv.json").is_file())

            # 3. CPCV mode via CLI flags: verifies C(6,2)=15 splits, 5 paths, isolation, and PBO.
            out_cpcv = root / "out_cpcv"
            rc_cpcv = runner_main(
                [
                    "--family",
                    "cv_cpcv_pbo",
                    "--input",
                    str(inp),
                    "--out-dir",
                    str(out_cpcv),
                    "--inventory",
                    str(inv),
                    "--no-record-inventory",
                    "--bootstrap-n",
                    "16",
                    "--cv-mode",
                    "cpcv",
                    "--cv-groups",
                    "6",
                    "--cv-test-groups",
                    "2",
                    "--cv-embargo-ms",
                    "5000",
                ]
            )
            self.assertEqual(rc_cpcv, 0)
            m_cpcv = json.loads((out_cpcv / "run_manifest.json").read_text(encoding="utf-8"))
            pcv_c = m_cpcv["purged_cv"]
            self.assertEqual(pcv_c["mode"], "cpcv")
            self.assertEqual(pcv_c["n_splits"], 15)
            self.assertEqual(pcv_c["params"]["n_paths"], 5)
            self.assertTrue(pcv_c["isolation_verified"])
            self.assertGreater(pcv_c["summary"]["total_purged"], 0)
            self.assertIsNotNone(pcv_c["cpcv_pbo"])
            self.assertEqual(pcv_c["cpcv_pbo"]["strategies"], 2)
            self.assertGreater(pcv_c["cpcv_pbo"]["evaluated_splits"], 0)
            self.assertEqual(pcv_c["cpcv_pbo"]["pbo"], 0.0)
            self.assertEqual(m_cpcv["summary"]["purged_cv_pbo"], 0.0)

            # 4. Invalid CV configuration fails closed with RunnerGateBlockedError.
            with self.assertRaises(RunnerGateBlockedError):
                run_research_pipeline(
                    family="cv_bad_embargo",
                    input_path=inp,
                    out_dir=root / "out_bad",
                    inventory_path=inv,
                    bootstrap_n=16,
                    cv_mode="purged_kfold",
                    cv_embargo_ms=-1,
                    env={},
                )

            # 5. Orbit P1-3 hardening: empty-train purged fold, corrupt candidate_matrix,
            #    partial window timestamps, synthetic_ordinal + embargo > 0, constant-arm Sharpe ranking,
            #    and symmetric PBO tie weight (0.5 on logit == 0).
            # 5a. Huge embargo purges all training indices -> fails closed (no vacuous isolation_verified).
            with self.assertRaises(RunnerGateBlockedError):
                run_research_pipeline(
                    family="cv_empty_train",
                    input_path=inp,
                    out_dir=root / "out_empty_train",
                    inventory_path=inv,
                    bootstrap_n=16,
                    cv_mode="purged_kfold",
                    cv_splits=4,
                    cv_embargo_ms=10_000_000,
                    env={},
                )

            # 5b. Corrupt candidate_matrix (NaN / length mismatch) fails closed instead of silently dropping.
            bad_matrix_payload = json.loads(inp.read_text(encoding="utf-8"))
            bad_matrix_payload["candidate_matrix"]["corrupt_arm"] = [1.0] * (n_samples - 1)
            bad_mat_path = root / "bad_matrix.json"
            bad_mat_path.write_text(json.dumps(bad_matrix_payload), encoding="utf-8")
            with self.assertRaises(RunnerGateBlockedError):
                run_research_pipeline(
                    family="cv_bad_matrix",
                    input_path=bad_mat_path,
                    out_dir=root / "out_bad_mat",
                    inventory_path=inv,
                    bootstrap_n=16,
                    cv_mode="cpcv",
                    cv_groups=6,
                    cv_test_groups=2,
                    env={},
                )

            # 5c. Partially populated window timestamps fail closed; synthetic_ordinal + embargo > 0 fails closed.
            partial_ts_payload = healthy_metrics(with_duration=False)
            partial_ts_payload["windows"][0]["first_frame_ms"] = 1_000
            partial_ts_payload["windows"][0]["last_frame_ms"] = 2_000
            partial_ts_path = root / "partial_ts.json"
            partial_ts_path.write_text(json.dumps(partial_ts_payload), encoding="utf-8")
            with self.assertRaises(RunnerGateBlockedError):
                run_research_pipeline(
                    family="cv_partial_ts",
                    input_path=partial_ts_path,
                    out_dir=root / "out_partial_ts",
                    inventory_path=inv,
                    bootstrap_n=16,
                    cv_mode="purged_kfold",
                    cv_splits=3,
                    env={},
                )

            synth_payload = healthy_metrics(with_duration=False)
            synth_path = root / "synth.json"
            synth_path.write_text(json.dumps(synth_payload), encoding="utf-8")
            with self.assertRaises(RunnerGateBlockedError):
                run_research_pipeline(
                    family="cv_synth_embargo",
                    input_path=synth_path,
                    out_dir=root / "out_synth_embargo",
                    inventory_path=inv,
                    bootstrap_n=16,
                    cv_mode="purged_kfold",
                    cv_splits=3,
                    cv_embargo_ms=1000,
                    env={},
                )

            # 5d. Constant positive arm outranks noisy small arm on >=2-sample folds,
            #     and all-tied arms yield exact symmetric PBO = 0.5.
            const_vs_noisy = json.loads(inp.read_text(encoding="utf-8"))
            const_vs_noisy["candidate_matrix"] = {
                "constant_50bps": [0.005] * n_samples,
                "noisy_1bp": [0.0001 + 0.0001 * (i % 2) for i in range(n_samples)],
            }
            const_path = root / "const_vs_noisy.json"
            const_path.write_text(json.dumps(const_vs_noisy), encoding="utf-8")
            m_const = run_research_pipeline(
                family="cv_const_arm",
                input_path=const_path,
                out_dir=root / "out_const",
                inventory_path=inv,
                bootstrap_n=16,
                cv_mode="cpcv",
                cv_groups=6,
                cv_test_groups=2,
                env={},
            )
            self.assertEqual(m_const["purged_cv"]["cpcv_pbo"]["pbo"], 0.0)

            tied_payload = json.loads(inp.read_text(encoding="utf-8"))
            tied_payload["candidate_matrix"] = {
                "arm_1": [0.002] * n_samples,
                "arm_2": [0.002] * n_samples,
            }
            tied_path = root / "tied.json"
            tied_path.write_text(json.dumps(tied_payload), encoding="utf-8")
            m_tied = run_research_pipeline(
                family="cv_tied_arms",
                input_path=tied_path,
                out_dir=root / "out_tied",
                inventory_path=inv,
                bootstrap_n=16,
                cv_mode="cpcv",
                cv_groups=6,
                cv_test_groups=2,
                env={},
            )
            self.assertEqual(m_tied["purged_cv"]["cpcv_pbo"]["pbo"], 0.5)


if __name__ == "__main__":
    unittest.main()
