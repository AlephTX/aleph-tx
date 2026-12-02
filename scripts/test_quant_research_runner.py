#!/usr/bin/env python3
"""Unit tests for unified 5-stage `quant_research_runner.py`."""

from __future__ import annotations

import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from quant_breaker_suite import BreakerThresholds  # noqa: E402
from quant_research_runner import (  # noqa: E402
    RunnerGateBlockedError,
    run_closed_loop_research_pipeline,
    run_research_pipeline,
)


def _healthy_payload() -> dict[str, object]:
    return {
        "track": "track02",
        "windows": [
            {
                "window_id": f"W{i + 1:02d}",
                "net_cash_usd": 4.0 + (i % 3),
                "traded_notional_usd": 20_000.0,
                "max_drawdown_usd": 5.0,
                "symbols": {"NVDA": 1.6, "AAPL": 1.4, "META": 1.0 + (i % 3)},
            }
            for i in range(6)
        ],
        "param_neighborhood": [
            {"param": "entry_z", "label": "+10%", "net_usd": 28.0},
            {"param": "entry_z", "label": "-10%", "net_usd": 27.0},
            {"param": "half_life", "label": "+20%", "net_usd": 26.0},
            {"param": "half_life", "label": "-20%", "net_usd": 25.0},
        ],
        "latency_cohorts": {
            "10/310": {"net_cash_usd": 30.0, "single_leg_orphans": 1, "entries_filled": 100},
            "310/310_feed250": {"net_cash_usd": 24.0, "single_leg_orphans": 2, "entries_filled": 100},
        },
    }


class QuantResearchRunnerTest(unittest.TestCase):
    def test_blocks_sealed_w41_path_unless_override_set(self) -> None:
        with TemporaryDirectory() as tmp:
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
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inp = root / "report.json"
            inp.write_text(json.dumps(_healthy_payload()), encoding="utf-8")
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
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inp = root / "healthy.json"
            inv = root / "inventory.ndjson"
            out_dir = root / "run1"
            inp.write_text(json.dumps(_healthy_payload()), encoding="utf-8")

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
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inp = root / "killed.json"
            inv = root / "inventory.ndjson"
            bad = _healthy_payload()
            bad["latency_cohorts"]["310/310_feed250"]["net_cash_usd"] = -12.0  # type: ignore[index]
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
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inv = root / "inventory.ndjson"
            fake_bin = root / "cross_venue"
            payload_json = json.dumps(_healthy_payload())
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


if __name__ == "__main__":
    unittest.main()
