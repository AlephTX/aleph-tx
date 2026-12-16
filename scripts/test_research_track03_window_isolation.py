#!/usr/bin/env python3
"""Comprehensive regression tests for Batch B1: Track 03 window isolation & artifact provenance."""

from __future__ import annotations

import glob
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import lakehouse_grid as lg
import research_track03_core4_hold_ablation as c4
import research_track03_full_universe_speedbump_mm as fu
import research_track03_multivenue_turnover as mv
import research_track03_patient_profit_frontier as pf


def _mk_campaign(root: Path, venue: str, utc_date: str, cid: str) -> Path:
    d = root / "parquet" / "bbo_quotes" / "collector_region=tokyo" / f"venue={venue}" / f"utc_date={utc_date}" / f"campaign_id={cid}"
    d.mkdir(parents=True, exist_ok=True)
    return d


class Track03WindowIsolationTests(unittest.TestCase):
    def test_mixed_illegal_window_request_rejected_with_zero_fs_or_duckdb_calls(self) -> None:
        """B1 counterexample: selection_dev + [w18, w23, w33] must fail before ANY glob/discovery/read."""
        root = Path("/nonexistent-synthetic-lakehouse")
        with mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob:
            for fn in (
                lambda: mv.discover_campaigns(root, "selection_dev", ["w18", "w23", "w33"]),
                lambda: fu.discover_campaigns(root, "selection_dev", ["w18", "w23", "w33"]),
                lambda: pf.discover_campaigns_w27(root, "selection_dev", ["w18", "w23", "w33"]),
                lambda: mv.run_duckdb_multivenue_eval(root, split="selection_dev", window_ids=["w18", "w23", "w33"]),
                lambda: fu.run_duckdb_eval(root, split="selection_dev", window_ids=["w18", "w23", "w33"]),
                lambda: pf.run_duckdb_frontier(root, split="selection_dev", window_ids=["w18", "w23", "w33"]),
                lambda: c4.run_core4_hold_ablation(root, split="selection_dev", window_ids=["w18", "w23", "w33"]),
                lambda: c4.run_core4_qualitative_audit(root, split="selection_dev", window_ids=["w18", "w23", "w33"]),
            ):
                with self.assertRaises(ValueError):
                    fn()
            self.assertEqual(m_glob.call_count, 0)

    def test_default_dev_and_holdout_splits_are_disjoint_and_w21_is_holdout_only(self) -> None:
        self.assertNotIn("w21", mv.MULTIVENUE_SPLIT_WINDOWS["selection_dev"])
        self.assertEqual(mv.MULTIVENUE_SPLIT_WINDOWS["selection_dev"], ("w18", "w19", "w20"))
        self.assertNotIn("w21", mv.CANONICAL_WINDOWS["selection_dev"])
        self.assertIn("w21", mv.MULTIVENUE_SPLIT_WINDOWS["holdout"])
        self.assertTrue(
            set(mv.MULTIVENUE_SPLIT_WINDOWS["selection_dev"]).isdisjoint(mv.MULTIVENUE_SPLIT_WINDOWS["holdout"])
        )
        self.assertTrue(
            set(mv.MULTIVENUE_SPLIT_WINDOWS["full_dev"]).isdisjoint(mv.MULTIVENUE_SPLIT_WINDOWS["holdout"])
        )
        self.assertTrue(
            set(fu.FULL_UNIVERSE_SPLIT_WINDOWS["selection_dev"]).isdisjoint(fu.FULL_UNIVERSE_SPLIT_WINDOWS["holdout"])
        )
        self.assertTrue(
            set(pf.FRONTIER_SPLIT_WINDOWS["selection_dev"]).isdisjoint(pf.FRONTIER_SPLIT_WINDOWS["holdout"])
        )
        self.assertEqual(fu.FULL_UNIVERSE_SPLIT_WINDOWS["w26_oos"], ("w26",))
        self.assertEqual(pf.FRONTIER_SPLIT_WINDOWS["w27_oos"], ("w27",))
        self.assertEqual(pf.FRONTIER_SPLIT_WINDOWS["w26_w27_oos"], ("w26", "w27"))

    def test_strict_cli_and_python_window_argument_rejections(self) -> None:
        self.assertIsNone(lg.parse_cli_windows_arg(None))
        self.assertEqual(lg.parse_cli_windows_arg("w18, W19"), ["w18", "w19"])
        for bad_cli in ("", "   ", "w18,", ",w18", "w18, ,w19", "w18,W18", "w018,w18", "w0", "w18a", "foo"):
            with self.assertRaises(ValueError, msg=bad_cli):
                lg.parse_cli_windows_arg(bad_cli)

        # Direct Python calls reject empty list, bare string, whitespace-padded, dupes, and out-of-split
        for bad_py in ([], "", "w18", [" w18 "], ["w18", "W18"], ["w18", "w21"], ["w26"]):
            with self.assertRaises(ValueError, msg=repr(bad_py)):
                lg.resolve_track03_windows(
                    "selection_dev",
                    bad_py,  # type: ignore[arg-type]
                    split_windows=mv.MULTIVENUE_SPLIT_WINDOWS,
                    max_window_num=25,
                )

    def test_sealed_holdout_w41_w43_rejected_across_case_padding_suffix_and_provenance(self) -> None:
        for sealed in ("w41", "W41", "w041", "W0042", "w43", "w41a", "w42_extra", "tokyo-rwa-2026-w043"):
            with self.assertRaises(ValueError, msg=sealed):
                lg.assert_no_sealed_reference(sealed)
            with self.assertRaises(ValueError, msg=sealed):
                lg.parse_strict_window_id(sealed)
        # Preserve w410 non-sealed boundary
        lg.assert_no_sealed_reference("tokyo-rwa-2026-w410")
        self.assertEqual(lg.parse_strict_window_id("w410"), "w410")

        # Sealed reference inside nested provenance dict must be rejected
        with self.assertRaises(ValueError):
            lg.assert_no_sealed_reference({"config_source": "from_W042_artifact"})

    def test_synthetic_lakehouse_narrowed_discovery_boundaries_and_missing_requested_window(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for w in (18, 19, 20, 21, 23, 26, 27, 28, 33):
                _mk_campaign(root, "lighter", "2026-11-23", f"tokyo-crypto-20261123T000000Z-w{w:02d}")
                if w != 19:
                    _mk_campaign(root, "arcus", "2026-11-23", f"tokyo-rwa-20261123T000000Z-w{w:02d}")
                _mk_campaign(root, "bulk", "2026-11-23", f"tokyo-bulk-20261123T000000Z-w{w:02d}")

            # Multivenue selection_dev only discovers w18..w20 (excludes w21!)
            mv_sel = mv.discover_campaigns(root, "selection_dev")
            self.assertEqual(list(mv_sel.keys()), ["w18", "w19", "w20"])
            self.assertIn("bulk", mv_sel["w18"])
            # Single missing stream (rwa absent in w19) keeps crypto+bulk
            self.assertNotIn("rwa", mv_sel["w19"])
            self.assertIn("crypto", mv_sel["w19"])

            # Legal explicit subset works
            self.assertEqual(list(mv.discover_campaigns(root, "selection_dev", ["w18", "w20"]).keys()), ["w18", "w20"])
            # Missing requested window errors
            with self.assertRaises(ValueError):
                mv.discover_campaigns(root, "holdout", ["w21", "w22"])

            # Full universe respects w26_oos and rejects w27/w28
            self.assertEqual(list(fu.discover_campaigns(root, "w26_oos").keys()), ["w26"])
            with self.assertRaises(ValueError):
                fu.discover_campaigns(root, "all", ["w27"])

            # Frontier respects w26_w27_oos and rejects w28
            self.assertEqual(list(pf.discover_campaigns_w27(root, "w26_w27_oos").keys()), ["w26", "w27"])
            with self.assertRaises(ValueError):
                pf.discover_campaigns_w27(root, "all", ["w28"])

            # Core4 requires rwa stream on explicit requested window (w19 lacks rwa -> errors!)
            with self.assertRaises(ValueError):
                pf.discover_campaigns_w27(root, "selection_dev", ["w18", "w19"], required_streams=("rwa",))
            # Core4 default split skips missing-rwa w19 without erroring
            rwa_only = pf.discover_campaigns_w27(root, "selection_dev", required_streams=("rwa",))
            self.assertEqual(list(rwa_only.keys()), ["w18", "w20"])

            # Verify globbing is narrowed strictly to requested window suffix (never scans w28/w33)
            seen_patterns: list[str] = []
            real_glob = glob.glob

            def _spy_glob(pattern: str, *args: object, **kwargs: object) -> list[str]:
                seen_patterns.append(pattern)
                return real_glob(pattern)

            with mock.patch.object(glob, "glob", side_effect=_spy_glob):
                got = pf.discover_campaigns_w27(root, "w27_oos", ["w27"])
            self.assertEqual(list(got.keys()), ["w27"])
            self.assertTrue(all(p.endswith("-w27") for p in seen_patterns), seen_patterns)

    def test_regime_threshold_import_validation_rejects_w21_and_allows_secondary_reexport(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "thr.json"
            valid_dev = {
                "schema": "track03_multivenue_turnover_v2",
                "venue_capability_snapshot_version": "opt01_v2",
                "split": "selection_dev",
                "windows": {
                    "w18": {"crypto": {"campaign_id": "tokyo-crypto-20261122T200004Z-w18", "utc_date": "2026-11-22"}},
                    "w20": {"crypto": {"campaign_id": "tokyo-crypto-20261123T163004Z-w20", "utc_date": "2026-11-23"}},
                },
                "regime_thresholds": {"crypto|BTC": [0.85, 1.25]},
            }
            p.write_text(json.dumps(valid_dev), encoding="utf-8")
            thr, prov = mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w21", "w25"])
            self.assertEqual(thr, {"crypto|BTC": (0.85, 1.25)})
            self.assertEqual(prov["training_windows"], ["w18", "w20"])

            # Secondary/chained import from a holdout artifact that re-exported dev provenance succeeds on w23..w25!
            reexported = {
                "schema": "track03_multivenue_turnover_v2",
                "split": "holdout",
                "windows": {"w21": {"crypto": {"campaign_id": "tokyo-crypto-20261124T024504Z-w21", "utc_date": "2026-11-24"}}},
                "regime_thresholds": {"crypto|BTC": [0.85, 1.25]},
                "regime_thresholds_provenance": prov,
            }
            p.write_text(json.dumps(reexported), encoding="utf-8")
            thr2, prov2 = mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w23", "w24"])
            self.assertEqual(thr2, thr)
            self.assertEqual(prov2, prov)

            # Reject legacy W18-W21 artifact containing W21!
            bad_w21 = dict(valid_dev)
            bad_w21["windows"] = {
                **valid_dev["windows"],
                "w21": {"crypto": {"campaign_id": "tokyo-crypto-20261124T024504Z-w21", "utc_date": "2026-11-24"}},
            }
            p.write_text(json.dumps(bad_w21), encoding="utf-8")
            with self.assertRaises(ValueError):
                mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w22", "w23"])

            # Reject wrong schema, holdout-trained source, unordered/NaN bounds, and sealed provenance
            for mutated in (
                {**valid_dev, "schema": "legacy_v1"},
                {**valid_dev, "split": "holdout"},
                {**valid_dev, "split": "all"},
                {**valid_dev, "regime_thresholds": {"crypto|BTC": [1.5, 1.2]}},
                {**valid_dev, "regime_thresholds": {"crypto|BTC": [-0.1, 1.2]}},
                {**valid_dev, "regime_thresholds": {"crypto|BTC": [float("nan"), 1.2]}},
                {**valid_dev, "venue_capability_snapshot_version": "opt01_w041"},
            ):
                p.write_text(json.dumps(mutated), encoding="utf-8")
                with self.assertRaises(ValueError):
                    mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w21"])

    def test_top_tier_import_validation_and_chained_reexport(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "top_tier.json"
            stage_a = {
                "schema": "track03_full_universe_speedbump_v1",
                "mode": "stage-a",
                "venue_capability_snapshot_version": "opt01_v2",
                "split": "selection_dev",
                "windows": {
                    "w01": {"rwa": {"campaign_id": "tokyo-rwa-20261115T000000Z-w01", "utc_date": "2026-11-15"}},
                    "w20": {"rwa": {"campaign_id": "tokyo-rwa-20261123T162953Z-w20", "utc_date": "2026-11-23"}},
                },
                "top_tier_discovery": {
                    "lighter_robinhood": {
                        "rule": {"max_cost_usd_per_m": 10.0, "min_windows": 10},
                        "selected_symbols": ["AAPL", "META"],
                    }
                },
            }
            p.write_text(json.dumps(stage_a), encoding="utf-8")
            tt, prov = fu.load_validated_top_tier_universe(p, eval_split="holdout", eval_windows=["w21", "w25"])
            self.assertEqual(tt, {"lighter_robinhood": ["AAPL", "META"]})
            self.assertEqual(prov["training_windows"], ["w01", "w20"])

            # Chained re-export from Stage B holdout into w26_oos succeeds
            stage_b = {
                "schema": "track03_full_universe_speedbump_v1",
                "mode": "stage-b",
                "split": "holdout",
                "windows": {"w21": {"rwa": {"campaign_id": "tokyo-rwa-20261124T024453Z-w21", "utc_date": "2026-11-24"}}},
                "top_tier_used": tt,
                "top_tier_provenance": prov,
            }
            p.write_text(json.dumps(stage_b), encoding="utf-8")
            tt2, prov2 = fu.load_validated_top_tier_universe(p, eval_split="w26_oos", eval_windows=["w26"])
            self.assertEqual(tt2, tt)
            self.assertEqual(prov2, prov)

            # Reject bad rule bounds, unknown venue/symbol, empty symbols, or missing provenance
            for bad in (
                {
                    **stage_a,
                    "top_tier_discovery": {
                        "lighter_robinhood": {"rule": {"max_cost_usd_per_m": -1.0, "min_windows": 10}, "selected_symbols": ["AAPL"]}
                    },
                },
                {
                    **stage_a,
                    "top_tier_discovery": {
                        "lighter_robinhood": {"rule": {"max_cost_usd_per_m": 10.0, "min_windows": 0}, "selected_symbols": ["AAPL"]}
                    },
                },
                {**stage_a, "top_tier_discovery": {"unknown_venue": {"selected_symbols": ["AAPL"]}}},
                {**stage_a, "top_tier_discovery": {"lighter_robinhood": {"selected_symbols": ["FAKE_SYM"]}}},
                {**stage_a, "top_tier_discovery": {"lighter_robinhood": {"selected_symbols": []}}},
                {**stage_a, "windows": {}},
            ):
                p.write_text(json.dumps(bad), encoding="utf-8")
                with self.assertRaises(ValueError):
                    fu.load_validated_top_tier_universe(p, eval_split="holdout", eval_windows=["w21"])

    def test_cli_main_validates_windows_before_loading_thresholds_or_lakehouse(self) -> None:
        # Passing invalid --windows alongside a non-existent threshold file must fail on window validation FIRST!
        for main_fn, extra in (
            (mv.main, ["--split", "selection_dev", "--windows", "w18,w21", "--regime-thresholds-from", "/no/such/file.json"]),
            (fu.main, ["--split", "selection_dev", "--windows", "w18,w23", "--top-tier-from", "/no/such/file.json"]),
            (pf.main, ["--split", "selection_dev", "--windows", "w18,w28"]),
            (c4.main, ["--split", "selection_dev", "--windows", ""]),
        ):
            with self.assertRaises(ValueError):
                main_fn(["--lakehouse", "/no/such/lakehouse", *extra])

    def test_evaluation_class_marks_dev_and_all_as_diagnostic(self) -> None:
        self.assertEqual(lg.classify_track03_evaluation("selection_dev", dev_splits=("selection_dev",)), "diagnostic_in_sample")
        self.assertEqual(lg.classify_track03_evaluation("all", dev_splits=("selection_dev",)), "diagnostic_mixed_all")
        self.assertEqual(lg.classify_track03_evaluation("holdout", dev_splits=("selection_dev",)), "independent_evaluation")
        self.assertEqual(lg.classify_track03_evaluation("w26_oos", dev_splits=("selection_dev",)), "independent_evaluation")


if __name__ == "__main__":
    unittest.main()
