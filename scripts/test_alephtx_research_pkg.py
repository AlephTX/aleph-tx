#!/usr/bin/env python3
"""Unit tests for the typed `alephtx_research` Python package."""

from __future__ import annotations

import json
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from _research_test_fixtures import healthy_metrics  # noqa: E402

from alephtx_research import (  # noqa: E402
    ResearchRunConfig,
    RunnerGateBlockedError,
    evaluate_sealed_guard,
    run_metrics_pipeline,
)


class AlephTxResearchPkgTest(unittest.TestCase):
    def test_sealed_guard_blocks_w41_and_allows_dev_window(self) -> None:
        ok, _ = evaluate_sealed_guard(["/lakehouse/20_silver_normalized/w37/data.parquet"], env={})
        self.assertTrue(ok)

        blocked, reason = evaluate_sealed_guard(["/lakehouse/20_silver_normalized/w41/data.parquet"], env={})
        self.assertFalse(blocked)
        self.assertIn("w41", reason.lower())

    def test_run_metrics_pipeline_happy_path_and_dead_hypothesis_block(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            input_path = root / "metrics.json"
            input_path.write_text(json.dumps(healthy_metrics(with_duration=True)), encoding="utf-8")

            inventory_path = root / "inventory.ndjson"
            inventory_path.write_text("", encoding="utf-8")

            cfg = ResearchRunConfig(
                family="track02_basis_smoke",
                out_dir=root / "out",
                track="track02",
                inventory_path=inventory_path,
            )
            result = run_metrics_pipeline(cfg, input_path=input_path, env={})
            self.assertEqual(result.strategy_family, "track02_basis_smoke")
            self.assertEqual(result.track, "track02")
            self.assertEqual(result.window_count, 6)
            self.assertEqual(result.recommended_status, "CANDIDATE")
            self.assertTrue((cfg.out_dir / "run_manifest.json").is_file())

            dead_inventory = root / "dead_inventory.ndjson"
            dead_inventory.write_text(
                json.dumps({"strategy_family": "track02_dead_family", "status": "DEAD"}) + "\n",
                encoding="utf-8",
            )
            dead_cfg = ResearchRunConfig(
                family="track02_dead_family",
                out_dir=root / "out_dead",
                inventory_path=dead_inventory,
            )
            with self.assertRaises(RunnerGateBlockedError):
                run_metrics_pipeline(dead_cfg, input_path=input_path, env={})


if __name__ == "__main__":
    unittest.main()
