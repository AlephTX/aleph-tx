#!/usr/bin/env python3
"""Comprehensive regression tests for Batch B1: Track 03 window isolation & artifact provenance."""

from __future__ import annotations

import glob
import json
import os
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
        with (
            mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob,
            mock.patch.object(os, "scandir", side_effect=AssertionError("scandir must not be called")) as m_scan,
        ):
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
            self.assertEqual(m_scan.call_count, 0)

    def test_default_dev_and_holdout_splits_are_disjoint_and_w21_is_holdout_only(self) -> None:
        self.assertNotIn("w21", mv.MULTIVENUE_SPLIT_WINDOWS["selection_dev"])
        self.assertEqual(mv.MULTIVENUE_SPLIT_WINDOWS["selection_dev"], ("w18", "w19", "w20"))
        self.assertFalse(hasattr(mv, "CANONICAL_WINDOWS"))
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

            # Verify Hive walk validates ONLY requested window campaign directories (never touches w28/w33)
            seen_campaigns: list[str] = []
            real_validate = lg._validate_hive_dir

            def _spy_validate(path: Path, **kwargs: object) -> Path | None:
                if kwargs.get("field") == "campaign_path":
                    seen_campaigns.append(path.name)
                return real_validate(path, **kwargs)

            with (
                mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob,
                mock.patch.object(lg, "_validate_hive_dir", side_effect=_spy_validate),
            ):
                got = pf.discover_campaigns_w27(root, "w27_oos", ["w27"])
            self.assertEqual(list(got.keys()), ["w27"])
            self.assertEqual(m_glob.call_count, 0)
            self.assertGreater(len(seen_campaigns), 0)
            self.assertTrue(all(name.endswith("-w27") for name in seen_campaigns), seen_campaigns)

    def test_regime_threshold_import_validation_rejects_w21_and_allows_secondary_reexport(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "thr.json"
            dev_prov = {
                "provenance_version": lg.TRACK03_PROVENANCE_VERSION,
                "source_schema": "track03_multivenue_turnover_v2",
                "training_split": "selection_dev",
                "training_windows": ["w18", "w20"],
                "training_campaigns": [
                    "tokyo-crypto-20261122T200004Z-w18",
                    "tokyo-crypto-20261123T163004Z-w20",
                ],
                "config_source": "opt01_v2:arcus_fee_tier=level_0",
            }
            valid_dev = {
                "schema": "track03_multivenue_turnover_v2",
                "venue_capability_snapshot_version": "opt01_v2",
                "split": "selection_dev",
                "windows": {
                    "w18": {"crypto": {"campaign_id": "tokyo-crypto-20261122T200004Z-w18", "utc_date": "2026-11-22"}},
                    "w20": {"crypto": {"campaign_id": "tokyo-crypto-20261123T163004Z-w20", "utc_date": "2026-11-23"}},
                },
                "regime_thresholds": {"crypto|BTC": [0.85, 1.25]},
                "regime_thresholds_provenance": dev_prov,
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

            # Reject legacy v2 artifact WITHOUT explicit regime_thresholds_provenance (prevents W21->W18 laundering)!
            legacy_no_prov = {k: v for k, v in valid_dev.items() if k != "regime_thresholds_provenance"}
            p.write_text(json.dumps(legacy_no_prov), encoding="utf-8")
            with self.assertRaises(ValueError):
                mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w21"])

            # R3: Reject verbatim 7360bb08-era auto-generated explicit provenance lacking provenance_version=2
            # (or carrying wrong version / bool / string) so old contaminated reports are diagnostic-only!
            legacy_7360_prov = {k: v for k, v in dev_prov.items() if k != "provenance_version"}
            for bad_prov in (
                legacy_7360_prov,
                {**dev_prov, "provenance_version": 1},
                {**dev_prov, "provenance_version": True},
                {**dev_prov, "provenance_version": "2"},
            ):
                p.write_text(json.dumps({**valid_dev, "regime_thresholds_provenance": bad_prov}), encoding="utf-8")
                with self.assertRaises(ValueError, msg=repr(bad_prov)):
                    mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w21"])

            # Reject W21 contamination, campaign/window mismatch, split/window mismatch, bad bounds, sealed tokens!
            for mutated in (
                {**valid_dev, "schema": "legacy_v1"},
                {**valid_dev, "regime_thresholds_provenance": {**dev_prov, "training_split": "holdout"}},
                {**valid_dev, "regime_thresholds_provenance": {**dev_prov, "training_split": "all"}},
                {
                    **valid_dev,
                    "regime_thresholds_provenance": {
                        **dev_prov,
                        "training_windows": ["w18", "w21"],
                        "training_campaigns": [
                            "tokyo-crypto-20261122T200004Z-w18",
                            "tokyo-crypto-20261124T024504Z-w21",
                        ],
                    },
                },
                # Declared w18 only, but campaign is w20 -> MUST FAIL!
                {
                    **valid_dev,
                    "regime_thresholds_provenance": {
                        **dev_prov,
                        "training_windows": ["w18"],
                        "training_campaigns": ["tokyo-crypto-20261123T163004Z-w20"],
                    },
                },
                # Declared w18+w20, but campaign only covers w18 -> MUST FAIL!
                {
                    **valid_dev,
                    "regime_thresholds_provenance": {
                        **dev_prov,
                        "training_windows": ["w18", "w20"],
                        "training_campaigns": ["tokyo-crypto-20261122T200004Z-w18"],
                    },
                },
                # Declared training_split=selection_dev (w18-w20) with w01 -> MUST FAIL!
                {
                    **valid_dev,
                    "regime_thresholds_provenance": {
                        **dev_prov,
                        "training_split": "selection_dev",
                        "training_windows": ["w01"],
                        "training_campaigns": ["tokyo-crypto-20261115T000000Z-w01"],
                    },
                },
                {**valid_dev, "regime_thresholds": {"crypto|BTC": [1.5, 1.2]}},
                {**valid_dev, "regime_thresholds": {"crypto|BTC": [-0.1, 1.2]}},
                {**valid_dev, "regime_thresholds": {"crypto|BTC": [float("nan"), 1.2]}},
                {**valid_dev, "regime_thresholds_provenance": {**dev_prov, "config_source": "opt01_w041"}},
            ):
                p.write_text(json.dumps(mutated), encoding="utf-8")
                with self.assertRaises(ValueError, msg=repr(mutated)):
                    mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w22"])

    def test_top_tier_import_validation_and_chained_reexport(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "top_tier.json"
            stage_a_prov = {
                "provenance_version": lg.TRACK03_PROVENANCE_VERSION,
                "source_schema": "track03_full_universe_speedbump_v1",
                "training_split": "selection_dev",
                "training_windows": ["w01", "w20"],
                "training_campaigns": [
                    "tokyo-rwa-20261115T000000Z-w01",
                    "tokyo-rwa-20261123T162953Z-w20",
                ],
                "config_source": "opt01_v2:mode=stage-a",
            }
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
                "top_tier_provenance": stage_a_prov,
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

            # Reject missing provenance, unversioned 7360bb08-era provenance, bad rule bounds, unknown venue/symbol,
            # empty symbols, and campaign mismatch.
            for bad in (
                {k: v for k, v in stage_a.items() if k != "top_tier_provenance"},
                {
                    **stage_a,
                    "top_tier_provenance": {k: v for k, v in stage_a_prov.items() if k != "provenance_version"},
                },
                {
                    **stage_a,
                    "top_tier_provenance": {**stage_a_prov, "provenance_version": 1},
                },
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
                {
                    **stage_a,
                    "top_tier_provenance": {
                        **stage_a_prov,
                        "training_windows": ["w01"],
                        "training_campaigns": ["tokyo-rwa-20261123T162953Z-w20"],
                    },
                },
            ):
                p.write_text(json.dumps(bad), encoding="utf-8")
                with self.assertRaises(ValueError):
                    fu.load_validated_top_tier_universe(p, eval_split="holdout", eval_windows=["w21"])

    def test_direct_python_eval_rejects_unattributed_or_leaked_external_inputs_before_glob(self) -> None:
        root = Path("/nonexistent-synthetic-lakehouse")
        w21_bad_prov = {
            "provenance_version": lg.TRACK03_PROVENANCE_VERSION,
            "source_schema": "track03_multivenue_turnover_v2",
            "training_split": "selection_dev",
            "training_windows": ["w21"],
            "training_campaigns": ["tokyo-crypto-20261124T024504Z-w21"],
            "config_source": "opt01_v2",
        }
        with (
            mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob,
            mock.patch.object(os, "scandir", side_effect=AssertionError("scandir must not be called")) as m_scan,
        ):
            # Bare external thresholds / top-tier without provenance cannot run independent holdout!
            with self.assertRaises(ValueError):
                mv.run_duckdb_multivenue_eval(root, split="holdout", regime_thresholds={"crypto|BTC": (1.0, 19.0)})
            with self.assertRaises(ValueError):
                mv.run_duckdb_multivenue_eval(
                    root,
                    split="holdout",
                    window_ids=["w21"],
                    regime_thresholds={"crypto|BTC": (1.0, 19.0)},
                    regime_thresholds_provenance=w21_bad_prov,
                )
            with self.assertRaises(ValueError):
                fu.run_duckdb_eval(root, split="holdout", top_tier_by_venue={"lighter_robinhood": ["AAPL"]})
            with self.assertRaises(ValueError):
                fu.run_duckdb_eval(root, split="selection_dev", top_tier_provenance={"source_schema": "x"})
            self.assertEqual(m_glob.call_count, 0)
            self.assertEqual(m_scan.call_count, 0)

    def test_sealed_input_paths_and_sealed_parquet_shards_rejected_with_zero_reads(self) -> None:
        # 1. Sealed JSON paths must never even invoke Path.read_text!
        with mock.patch.object(Path, "read_text", side_effect=AssertionError("read_text must not be called")) as m_read:
            for sealed_path in (
                Path("/tmp/synthetic_w41_thresholds.json"),
                Path("/tmp/holdout_W042_artifact/report.json"),
            ):
                with self.assertRaises(ValueError):
                    mv.load_validated_regime_thresholds(sealed_path, eval_split="holdout", eval_windows=["w21"])
                with self.assertRaises(ValueError):
                    fu.load_validated_top_tier_universe(sealed_path, eval_split="holdout", eval_windows=["w21"])
            self.assertEqual(m_read.call_count, 0)

        # 2. Synthetic W18 directory containing a sealed-token parquet shard fails closed BEFORE DuckDB!
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "tokyo-crypto-20261122T200004Z-w18"
            d1 = _mk_campaign(root, "lighter", "2026-11-22", cid)
            d2 = _mk_campaign(root, "lighter", "2026-11-23", cid)
            (d1 / "part_000.parquet").write_bytes(b"")
            (d2 / "part_001.parquet").write_bytes(b"")
            ok_files = mv._campaign_parquet_files(root, "bbo_quotes", "lighter", "2026-11-22", cid, expected_window="w18")
            self.assertEqual(len(ok_files), 2)
            self.assertEqual(ok_files, fu._campaign_parquet_files(root, "bbo_quotes", "lighter", "2026-11-22", cid))

            # Inject a sealed-token shard inside legitimate w18 partition -> MUST fail entire batch (never skip!)
            (d1 / "leak_w41_shard.parquet").write_bytes(b"")
            with self.assertRaises(ValueError):
                mv._campaign_parquet_files(root, "bbo_quotes", "lighter", "2026-11-22", cid, expected_window="w18")
            with self.assertRaises(ValueError):
                fu._campaign_parquet_files(root, "bbo_quotes", "lighter", "2026-11-22", cid)
            # Also reject mismatched expected_window!
            with self.assertRaises(ValueError):
                lg.campaign_parquet_files(root, "bbo_quotes", "lighter", "2026-11-22", cid, expected_window="w19")

    def test_parquet_symlink_cross_window_cross_venue_outside_and_fee_evidence_rejected_with_zero_reads(self) -> None:
        import track_fee_evidence as tfe

        # 1. Resolved Hive partition ownership rejects cross-window, cross-venue, cross-dataset, and outside symlinks.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "lakehouse"
            outside = Path(tmp) / "outside.parquet"
            outside.write_bytes(b"")

            cid_w18 = "tokyo-crypto-20261122T200004Z-w18"
            cid_w21 = "tokyo-crypto-20261124T024504Z-w21"
            d_w18_d1 = _mk_campaign(root, "lighter", "2026-11-22", cid_w18)
            d_w18_d2 = _mk_campaign(root, "lighter", "2026-11-23", cid_w18)
            (d_w18_d1 / "part_000.parquet").write_bytes(b"")
            (d_w18_d2 / "part_001.parquet").write_bytes(b"")

            # Legitimate cross-midnight shards pass.
            ok = lg.campaign_parquet_files(
                root, "bbo_quotes", "lighter", "2026-11-22", cid_w18, expected_window="w18", allowed_windows=("w18",)
            )
            self.assertEqual(len(ok), 2)

            # Target fixtures inside the same lakehouse.
            w21_dir = _mk_campaign(root, "lighter", "2026-11-24", cid_w21)
            w21_target = w21_dir / "foreign.parquet"
            w21_target.write_bytes(b"")

            arcus_w18_dir = _mk_campaign(root, "arcus", "2026-11-22", cid_w18)
            arcus_target = arcus_w18_dir / "foreign_venue.parquet"
            arcus_target.write_bytes(b"")

            trades_w18_dir = (
                root
                / "parquet"
                / "public_trades"
                / "collector_region=tokyo"
                / "venue=lighter"
                / "utc_date=2026-11-22"
                / f"campaign_id={cid_w18}"
            )
            trades_w18_dir.mkdir(parents=True, exist_ok=True)
            trades_target = trades_w18_dir / "foreign_dataset.parquet"
            trades_target.write_bytes(b"")

            for label, target in (
                ("same_lakehouse_cross_window_w21", w21_target),
                ("same_window_cross_venue_arcus", arcus_target),
                ("same_window_cross_dataset_trades", trades_target),
                ("outside_lakehouse", outside),
            ):
                link = d_w18_d1 / f"bad_{label}.parquet"
                link.symlink_to(target)
                try:
                    with self.assertRaises(ValueError, msg=label):
                        lg.campaign_parquet_files(
                            root,
                            "bbo_quotes",
                            "lighter",
                            "2026-11-22",
                            cid_w18,
                            expected_window="w18",
                            allowed_windows=("w18",),
                        )
                finally:
                    link.unlink()

            # 2. Sealed fee_evidence_path (zero-padded w041/W042 or symlink to w43) rejected with ZERO read_bytes/glob!
            fee_link = Path(tmp) / "benign_fee.json"
            fee_link.symlink_to(Path(tmp) / "sealed_w43_fees.json")
            with (
                mock.patch.object(Path, "read_bytes", side_effect=AssertionError("read_bytes must not be called")) as m_rb,
                mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob,
                mock.patch.object(os, "scandir", side_effect=AssertionError("scandir must not be called")) as m_scan,
            ):
                for bad_fee in (
                    Path("/tmp/synthetic_w041_fee_evidence.json"),
                    Path("/tmp/synthetic_W042_fee_evidence.json"),
                    fee_link,
                ):
                    with self.assertRaises(ValueError):
                        tfe.load_track_fee_evidence(bad_fee)
                    with self.assertRaises(ValueError):
                        mv.run_duckdb_multivenue_eval(root, split="selection_dev", window_ids=["w18"], fee_evidence_path=bad_fee)
                    with self.assertRaises(ValueError):
                        fu.run_duckdb_eval(root, split="selection_dev", window_ids=["w18"], fee_evidence_path=bad_fee)
                    with self.assertRaises(ValueError):
                        pf.run_duckdb_frontier(root, split="selection_dev", window_ids=["w18"], fee_evidence_path=bad_fee)
                    with self.assertRaises(ValueError):
                        c4.run_core4_hold_ablation(root, split="selection_dev", window_ids=["w18"], fee_evidence_path=bad_fee)
                self.assertEqual(m_rb.call_count, 0)
                self.assertEqual(m_glob.call_count, 0)
                self.assertEqual(m_scan.call_count, 0)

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

    def test_stage_a_refit_replaces_stale_incoming_top_tier_provenance(self) -> None:
        stale_prov = {
            "provenance_version": lg.TRACK03_PROVENANCE_VERSION,
            "source_schema": "track03_full_universe_speedbump_v1",
            "training_split": "selection_dev",
            "training_windows": ["w01"],
            "training_campaigns": ["tokyo-rwa-20261115T000000Z-w01"],
            "config_source": "opt01_stale",
        }
        selected = {
            "w18": {"rwa": {"campaign_id": "tokyo-rwa-20261122T200004Z-w18", "utc_date": "2026-11-22"}},
        }
        rwa_row = {
            "win": "w18",
            "campaign_id": "tokyo-rwa-20261122T200004Z-w18",
            "domain": "rwa",
            "venue": "lighter_robinhood",
            "symbol": "AAPL",
            "arm": "G5_microprice_tfi",
            "latency_label": "o200_c300_e330",
        }
        with (
            mock.patch.object(fu, "discover_campaigns", return_value=selected),
            mock.patch.object(fu, "_eval_single_window", return_value=([rwa_row], 0.0, 0.0, 0.0, 0)),
            mock.patch.object(
                fu,
                "derive_top_tier_universe_with_scope",
                return_value=(
                    {
                        "lighter_robinhood": {
                            "rule": {"max_cost_usd_per_m": 10.0, "min_windows": 1},
                            "selected_symbols": ["NVDA"],
                        }
                    },
                    ["w18"],
                    ["tokyo-rwa-20261122T200004Z-w18"],
                ),
            ),
            mock.patch.object(fu, "summarize_cohorts", return_value={}),
        ):
            report = fu.run_duckdb_eval(
                Path("/nonexistent-synthetic-lakehouse"),
                split="selection_dev",
                window_ids=["w18"],
                mode="stage-a",
                top_tier_by_venue={"lighter_robinhood": ["AAPL"]},
                top_tier_provenance=stale_prov,
            )
        self.assertEqual(report["evaluation_class"], "diagnostic_in_sample")
        self.assertEqual(report["top_tier_used"], {"lighter_robinhood": ["NVDA"]})
        self.assertEqual(report["top_tier_provenance"]["provenance_version"], lg.TRACK03_PROVENANCE_VERSION)
        self.assertEqual(report["top_tier_provenance"]["training_windows"], ["w18"])
        self.assertEqual(report["top_tier_provenance"]["training_campaigns"], ["tokyo-rwa-20261122T200004Z-w18"])
        self.assertEqual(report["top_tier_provenance"]["discovered_windows"], ["w18"])
        self.assertEqual(report["top_tier_provenance"]["fit_scope_precision"], "contributing_rows")
        self.assertNotIn("w01", report["top_tier_provenance"]["training_windows"])

    def test_evaluation_class_marks_dev_and_all_as_diagnostic(self) -> None:
        self.assertEqual(lg.classify_track03_evaluation("selection_dev", dev_splits=("selection_dev",)), "diagnostic_in_sample")
        self.assertEqual(lg.classify_track03_evaluation("all", dev_splits=("selection_dev",)), "diagnostic_mixed_all")
        self.assertEqual(lg.classify_track03_evaluation("holdout", dev_splits=("selection_dev",)), "independent_evaluation")
        self.assertEqual(lg.classify_track03_evaluation("w26_oos", dev_splits=("selection_dev",)), "independent_evaluation")

    def test_resolved_sealed_root_and_prereg_shadow_config_rejected_with_zero_fs_reads(self) -> None:
        import builtins
        import hashlib

        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            # 1) Benign symlink whose real target contains sealed w41 must abort BEFORE glob.glob!
            sealed_target = t / "sealed_w41_lakehouse"
            sealed_target.mkdir()
            benign_root = t / "clean_root"
            benign_root.symlink_to(sealed_target)
            with (
                mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob,
                mock.patch.object(os, "scandir", side_effect=AssertionError("scandir must not be called")) as m_scan,
            ):
                for fn in (
                    lambda: mv.discover_campaigns(benign_root, "selection_dev", ["w18"]),
                    lambda: fu.discover_campaigns(benign_root, "selection_dev", ["w18"]),
                    lambda: pf.discover_campaigns_w27(benign_root, "selection_dev", ["w18"]),
                    lambda: c4.main(["--lakehouse", str(benign_root), "--prereg-output", str(t / "p.json")]),
                ):
                    with self.assertRaises(ValueError):
                        fn()
                self.assertEqual(m_glob.call_count, 0)
                self.assertEqual(m_scan.call_count, 0)

            # 2) Sealed --shadow-config (raw AND symlinked) aborts with ZERO is_file/open/glob/scandir on BOTH
            #    standalone prereg AND accompanying evaluation prereg paths!
            real_open = builtins.open
            shadow_link = t / "benign_shadow.toml"
            shadow_link.symlink_to(t / "sealed_w42_shadow.toml")
            existing_lh = t / "existing_lakehouse"
            existing_lh.mkdir()
            with (
                mock.patch.object(glob, "glob", side_effect=AssertionError("glob must not be called")) as m_glob,
                mock.patch.object(os, "scandir", side_effect=AssertionError("scandir must not be called")) as m_scan,
                mock.patch.object(Path, "is_file", side_effect=AssertionError("is_file must not be called")) as m_isf,
                mock.patch.object(builtins, "open", side_effect=AssertionError("open must not be called")) as m_open,
            ):
                for bad_shadow in (Path("/tmp/sealed_w41_shadow.toml"), shadow_link):
                    # Standalone prereg path (lakehouse does not exist)
                    with self.assertRaises(ValueError):
                        c4.main([
                            "--lakehouse", str(t / "missing_lh"),
                            "--prereg-output", str(t / "standalone.json"),
                            "--shadow-config", str(bad_shadow),
                        ])
                    # Accompanying prereg path (lakehouse exists + --output)
                    with self.assertRaises(ValueError):
                        c4.main([
                            "--lakehouse", str(existing_lh),
                            "--split", "selection_dev",
                            "--output", str(t / "ablation.json"),
                            "--prereg-output", str(t / "accompanying.json"),
                            "--shadow-config", str(bad_shadow),
                        ])
                self.assertEqual(m_glob.call_count, 0)
                self.assertEqual(m_scan.call_count, 0)
                self.assertEqual(m_isf.call_count, 0)
                self.assertEqual(m_open.call_count, 0)
            _ = real_open

            # 3) Valid custom --shadow-config binds BOTH custom path AND its exact SHA-256 on standalone & accompanying!
            custom_cfg = t / "custom_shadow.toml"
            custom_bytes = b"max_inventory_hold_ms = 600000\n"
            custom_cfg.write_bytes(custom_bytes)
            expected_sha = hashlib.sha256(custom_bytes).hexdigest()

            standalone_out = t / "standalone_ok.json"
            rc = c4.main([
                "--lakehouse", str(t / "missing_lh"),
                "--prereg-output", str(standalone_out),
                "--shadow-config", str(custom_cfg),
            ])
            self.assertEqual(rc, 0)
            plan1 = json.loads(standalone_out.read_text(encoding="utf-8"))
            self.assertEqual(plan1["capital_and_stop_conditions"]["shadow_config_path"], str(custom_cfg))
            self.assertEqual(plan1["capital_and_stop_conditions"]["shadow_config_sha256"], expected_sha)

            accompanying_out = t / "accompanying_ok.json"
            with mock.patch.object(
                c4,
                "run_core4_hold_ablation",
                return_value={"invariants": {}, "windows": {"w18": {}}},
            ):
                rc2 = c4.main([
                    "--lakehouse", str(existing_lh),
                    "--split", "selection_dev",
                    "--output", str(t / "eval_ok.json"),
                    "--prereg-output", str(accompanying_out),
                    "--shadow-config", str(custom_cfg),
                ])
            self.assertEqual(rc2, 0)
            plan2 = json.loads(accompanying_out.read_text(encoding="utf-8"))
            self.assertEqual(plan2["capital_and_stop_conditions"]["shadow_config_path"], str(custom_cfg))
            self.assertEqual(plan2["capital_and_stop_conditions"]["shadow_config_sha256"], expected_sha)
            self.assertEqual(plan1["plan_sha256"], plan2["plan_sha256"])

    def test_parquet_shard_canonical_dedup_and_hardlink_rejection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "lakehouse"
            cid_w18 = "tokyo-crypto-20261122T200004Z-w18"
            cid_w21 = "tokyo-crypto-20261124T024504Z-w21"
            d_w18_d1 = _mk_campaign(root, "lighter", "2026-11-22", cid_w18)
            d_w18_d2 = _mk_campaign(root, "lighter", "2026-11-23", cid_w18)
            p0 = d_w18_d1 / "part_000.parquet"
            p1 = d_w18_d2 / "part_001.parquet"
            p0.write_bytes(b"a")
            p1.write_bytes(b"b")

            # Same-directory symlink alias resolves to the exact same canonical path -> deduplicated to 2 (not 3)!
            alias = d_w18_d1 / "alias_000.parquet"
            alias.symlink_to(p0)
            got = lg.campaign_parquet_files(
                root, "bbo_quotes", "lighter", "2026-11-22", cid_w18, expected_window="w18"
            )
            self.assertEqual(got, sorted([str(p0.resolve()), str(p1.resolve())]))
            alias.unlink()

            # Cross-window hardlink from W21 into W18 MUST fail closed (st_nlink > 1)!
            w21_dir = _mk_campaign(root, "lighter", "2026-11-24", cid_w21)
            w21_file = w21_dir / "w21_data.parquet"
            w21_file.write_bytes(b"w21")
            hard = d_w18_d1 / "hardlinked_from_w21.parquet"
            os.link(w21_file, hard)
            try:
                with self.assertRaises(ValueError) as ctx:
                    lg.campaign_parquet_files(
                        root, "bbo_quotes", "lighter", "2026-11-22", cid_w18, expected_window="w18"
                    )
                self.assertIn("hardlink", str(ctx.exception))
            finally:
                hard.unlink()

    def test_regime_threshold_fit_scope_distinguishes_discovered_from_contributing_windows(self) -> None:
        # W18 has valid vol, W19 has no rows at all, W20 is skipped -> only W18 contributed to the fit!
        rows = [
            {
                "win": "w18",
                "campaign_id": "tokyo-crypto-20261122T200004Z-w18",
                "domain": "crypto",
                "symbol": "BTC",
                "realized_1s_vol_bps": 1.15,
            },
            {
                "win": "w20",
                "campaign_id": "tokyo-crypto-20261123T163004Z-w20",
                "domain": "crypto",
                "symbol": "BTC",
                "skipped": "too_few_books:0",
                "realized_1s_vol_bps": 9.99,
            },
        ]
        thr, fit_wins, fit_cids = mv.compute_regime_thresholds_with_scope(rows)
        self.assertIn("crypto|BTC", thr)
        self.assertEqual(fit_wins, ["w18"])
        self.assertEqual(fit_cids, ["tokyo-crypto-20261122T200004Z-w18"])

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "fit_scope.json"
            payload = {
                "schema": "track03_multivenue_turnover_v2",
                "split": "selection_dev",
                "discovered_windows": ["w18", "w19", "w20"],
                "regime_thresholds": {k: list(v) for k, v in thr.items()},
                "regime_thresholds_provenance": {
                    "provenance_version": lg.TRACK03_PROVENANCE_VERSION,
                    "source_schema": "track03_multivenue_turnover_v2",
                    "training_split": "selection_dev",
                    "training_windows": fit_wins,
                    "training_campaigns": fit_cids,
                    "discovered_windows": ["w18", "w19", "w20"],
                    "discovered_campaigns": [
                        "tokyo-crypto-20261122T200004Z-w18",
                        "tokyo-crypto-20261123T060004Z-w19",
                        "tokyo-crypto-20261123T163004Z-w20",
                    ],
                    "config_source": "opt01_v2:arcus_fee_tier=level_0",
                },
            }
            p.write_text(json.dumps(payload), encoding="utf-8")
            loaded_thr, loaded_prov = mv.load_validated_regime_thresholds(
                p, eval_split="holdout", eval_windows=["w21"]
            )
            self.assertEqual(loaded_thr, thr)
            self.assertEqual(loaded_prov["training_windows"], ["w18"])
            self.assertEqual(loaded_prov["discovered_windows"], ["w18", "w19", "w20"])

            # Carbon P1-3: non-dev (w21/w26), malformed, disjoint, or incomplete discovered_campaigns MUST fail!
            base_prov = payload["regime_thresholds_provenance"]
            for bad_disc in (
                {
                    **base_prov,
                    "discovered_windows": ["w18"],
                    "discovered_campaigns": [
                        "tokyo-crypto-20261122T200004Z-w18",
                        "tokyo-crypto-20261124T024504Z-w21",
                    ],
                },
                {
                    **base_prov,
                    "discovered_windows": ["w18"],
                    "discovered_campaigns": [
                        "tokyo-crypto-20261122T200004Z-w18",
                        "tokyo-rwa-20261126T000000Z-w26",
                    ],
                },
                {
                    **base_prov,
                    "discovered_windows": ["w18"],
                    "discovered_campaigns": ["tokyo-crypto-20261122T200004Z-w18", "malformed-no-suffix"],
                },
                {
                    **base_prov,
                    "discovered_windows": ["w18"],
                    "discovered_campaigns": ["tokyo-rwa-20261122T200004Z-w18"],
                },
                {
                    **base_prov,
                    "discovered_windows": ["w18", "w19"],
                    "discovered_campaigns": ["tokyo-crypto-20261122T200004Z-w18"],
                },
            ):
                p.write_text(json.dumps({**payload, "regime_thresholds_provenance": bad_disc}), encoding="utf-8")
                with self.assertRaises(ValueError, msg=repr(bad_disc)):
                    mv.load_validated_regime_thresholds(p, eval_split="holdout", eval_windows=["w21"])

    def test_discover_campaigns_rejects_external_and_foreign_partition_symlink_escapes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            root = t / "lakehouse"
            cid = "tokyo-crypto-20261122T200004Z-w18"
            _mk_campaign(root, "lighter", "2026-11-22", cid)

            # 1) External symlink keeping the last two path components (utc_date/campaign_id)
            ext_dir = t / "untrusted" / "utc_date=2026-11-21" / f"campaign_id={cid}"
            ext_dir.mkdir(parents=True)
            link_parent = (
                root / "parquet" / "bbo_quotes" / "collector_region=tokyo" / "venue=lighter" / "utc_date=2026-11-21"
            )
            link_parent.mkdir(parents=True)
            ext_link = link_parent / f"campaign_id={cid}"
            ext_link.symlink_to(ext_dir)
            try:
                with self.assertRaises(ValueError):
                    mv.discover_campaigns(root, "selection_dev", ["w18"])
            finally:
                ext_link.unlink()

            # 2) Foreign dataset/venue symlink inside the same lakehouse
            foreign_dir = (
                root
                / "parquet"
                / "public_trades"
                / "collector_region=tokyo"
                / "venue=arcus"
                / "utc_date=2026-11-21"
                / f"campaign_id={cid}"
            )
            foreign_dir.mkdir(parents=True)
            ext_link.symlink_to(foreign_dir)
            try:
                with self.assertRaises(ValueError):
                    mv.discover_campaigns(root, "selection_dev", ["w18"])
            finally:
                ext_link.unlink()

    def test_intermediate_hive_symlink_never_enumerates_outside_lakehouse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            root = t / "lakehouse"
            root_resolved = root.resolve()
            cid_w18 = "tokyo-crypto-20261122T200004Z-w18"
            # Valid sibling venue so discovery succeeds cleanly without the bad symlink
            _mk_campaign(root, "arcus", "2026-11-22", cid_w18)

            # External directory with BOTH a matching campaign AND an empty external dir variant
            ext_match = t / "outside_with_match"
            (ext_match / "utc_date=2026-11-22" / f"campaign_id={cid_w18}").mkdir(parents=True)
            ext_empty = t / "outside_empty"
            ext_empty.mkdir(parents=True)

            collector = root / "parquet" / "bbo_quotes" / "collector_region=tokyo"
            bad_venue = collector / "venue=lighter"
            real_scandir = os.scandir

            for label, target in (("outside_with_match", ext_match), ("outside_empty", ext_empty)):
                bad_venue.symlink_to(target)
                scanned_outside: list[str] = []

                def _spy_scandir(
                    path: os.PathLike[str] | str = ".",
                    _bucket: list[str] = scanned_outside,
                ):
                    p_res = Path(os.fsdecode(path)).resolve(strict=False)
                    try:
                        p_res.relative_to(root_resolved)
                    except ValueError:
                        _bucket.append(str(p_res))
                    return real_scandir(path)

                try:
                    with mock.patch.object(os, "scandir", side_effect=_spy_scandir):
                        for entry in (
                            lambda: mv.discover_campaigns(root, "selection_dev", ["w18"]),
                            lambda: fu.discover_campaigns(root, "selection_dev", ["w18"]),
                            lambda: pf.discover_campaigns_w27(root, "selection_dev", ["w18"]),
                            lambda: lg.campaign_parquet_files(
                                root, "bbo_quotes", "lighter", "2026-11-22", cid_w18, expected_window="w18"
                            ),
                        ):
                            with self.assertRaises(ValueError, msg=label):
                                entry()
                    self.assertEqual(scanned_outside, [], f"{label}: enumerated outside lakehouse!")
                finally:
                    bad_venue.unlink()

            # Also verify utc_date-level symlink escape fails BEFORE scanning the target directory!
            valid_venue = collector / "venue=lighter"
            valid_venue.mkdir(parents=True)
            bad_date = valid_venue / "utc_date=2026-11-22"
            bad_date.symlink_to(ext_empty)
            scanned_outside_date: list[str] = []

            def _spy_scandir_date(path: os.PathLike[str] | str = "."):
                p_res = Path(os.fsdecode(path)).resolve(strict=False)
                try:
                    p_res.relative_to(root_resolved)
                except ValueError:
                    scanned_outside_date.append(str(p_res))
                return real_scandir(path)

            try:
                with mock.patch.object(os, "scandir", side_effect=_spy_scandir_date):
                    with self.assertRaises(ValueError):
                        mv.discover_campaigns(root, "selection_dev", ["w18"])
                    with self.assertRaises(ValueError):
                        lg.campaign_parquet_files(
                            root, "bbo_quotes", "lighter", "2026-11-22", cid_w18, expected_window="w18"
                        )
                self.assertEqual(scanned_outside_date, [])
            finally:
                bad_date.unlink()

    def test_full_universe_stage_a_fit_scope_excludes_crypto_only_window_and_tags_legacy_v2(self) -> None:
        # 10 RWA windows (w01..w10) + 1 crypto-only window (w11) -> top-tier fit uses ONLY w01..w10!
        def _mk_row(win: str, domain: str, symbol: str, cid: str) -> dict[str, object]:
            return {
                "win": win,
                "campaign_id": cid,
                "domain": domain,
                "venue": "lighter_robinhood" if domain == "rwa" else "lighter",
                "symbol": symbol,
                "arm": "G5_microprice_tfi",
                "latency_label": "o200_c300_e330",
                "order_delay_ms": 200,
                "cancel_delay_ms": 300,
                "exit_delay_ms": 330,
                "settlement": "USDC",
                "account_fee_status": "verified",
                "maker_fee_bps": 0.0,
                "taker_fee_bps": 0.0,
                "rebate_bps": 0.0,
                "cont": True,
                "continuity": {"hours": 10.0},
                "cyc": 10,
                "fills": 20,
                "maker_fills": 15,
                "taker_exits": 5,
                "spr": 1.0,
                "drft": 0.0,
                "pex": 0.0,
                "tslp": 0.0,
                "gross_usd": 1.0,
                "unrealized_mtm_usd": 0.0,
                "mtm_gross_usd": 1.0,
                "fee_usd": 0.0,
                "realized_net_usd": 1.0,
                "mtm_net_usd": 1.0,
                "ntl": 100_000.0,
                "maker_volume_usd": 75_000.0,
                "taker_volume_usd": 25_000.0,
                "terminal_residual_notional_usd": 0.0,
                "depth_clipped_exits": 0,
                "stale_book_cancels": 0,
                "stale_exit_blocks": 0,
                "toxicity_pauses": 0,
                "avg_hold_ms": 1000.0,
                "max_hold_observed_ms": 2000,
            }

        selected: dict[str, dict[str, dict[str, str]]] = {}
        rows_by_win: dict[str, list[dict[str, object]]] = {}
        for i in range(1, 11):
            w = f"w{i:02d}"
            cid_rwa = f"tokyo-rwa-202611{i:02d}T000000Z-{w}"
            selected[w] = {"rwa": {"campaign_id": cid_rwa, "utc_date": f"2026-11-{i:02d}"}}
            rows_by_win[w] = [_mk_row(w, "rwa", "AAPL", cid_rwa)]
        cid_c11 = "tokyo-crypto-20261111T000000Z-w11"
        selected["w11"] = {"crypto": {"campaign_id": cid_c11, "utc_date": "2026-11-11"}}
        rows_by_win["w11"] = [_mk_row("w11", "crypto", "BTC", cid_c11)]

        def _fake_eval(_lh, win_id, *_args, **_kwargs):
            return rows_by_win[win_id], 0.0, 0.0, 0.0, 0

        with (
            mock.patch.object(fu, "discover_campaigns", return_value=selected),
            mock.patch.object(fu, "_eval_single_window", side_effect=_fake_eval),
        ):
            report = fu.run_duckdb_eval(
                Path("/nonexistent-synthetic-lakehouse"),
                split="selection_dev",
                window_ids=[f"w{i:02d}" for i in range(1, 12)],
                mode="stage-a",
                max_workers=1,
            )

        prov = report["top_tier_provenance"]
        self.assertIsNotNone(prov)
        self.assertEqual(prov["training_windows"], [f"w{i:02d}" for i in range(1, 11)])
        self.assertNotIn("w11", prov["training_windows"])
        self.assertNotIn(cid_c11, prov["training_campaigns"])
        self.assertEqual(prov["discovered_windows"], [f"w{i:02d}" for i in range(1, 12)])
        self.assertIn(cid_c11, prov["discovered_campaigns"])
        self.assertEqual(prov["fit_scope_precision"], "contributing_rows")
        self.assertEqual(report["discovered_windows"], [f"w{i:02d}" for i in range(1, 12)])

        # Legacy 40002c31 v2 provenance omitting discovered_* is tagged discovered_or_legacy_unspecified!
        legacy_v2 = {
            "provenance_version": lg.TRACK03_PROVENANCE_VERSION,
            "source_schema": "track03_full_universe_speedbump_v1",
            "training_split": "selection_dev",
            "training_windows": ["w01", "w02"],
            "training_campaigns": [
                "tokyo-rwa-20261101T000000Z-w01",
                "tokyo-rwa-20261102T000000Z-w02",
            ],
            "config_source": "opt01_v2:mode=stage-a",
        }
        validated_legacy = lg.validate_track03_training_provenance(
            legacy_v2,
            expected_schema="track03_full_universe_speedbump_v1",
            dev_splits=("selection_dev",),
            dev_split_windows={"selection_dev": [f"w{i:02d}" for i in range(1, 21)]},
            allowed_dev_windows=[f"w{i:02d}" for i in range(1, 21)],
            eval_split="holdout",
            eval_windows=["w21"],
            artifact_label="top_tier_provenance",
        )
        self.assertEqual(validated_legacy["fit_scope_precision"], "discovered_or_legacy_unspecified")
        # Claiming fit_scope_precision='contributing_rows' without discovered_* MUST fail closed!
        with self.assertRaises(ValueError):
            lg.validate_track03_training_provenance(
                {**legacy_v2, "fit_scope_precision": "contributing_rows"},
                expected_schema="track03_full_universe_speedbump_v1",
                dev_splits=("selection_dev",),
                dev_split_windows={"selection_dev": [f"w{i:02d}" for i in range(1, 21)]},
                allowed_dev_windows=[f"w{i:02d}" for i in range(1, 21)],
                eval_split="holdout",
                eval_windows=["w21"],
                artifact_label="top_tier_provenance",
            )

    def test_core4_rejects_illegal_eval_request_before_touching_valid_shadow_config(self) -> None:
        import builtins

        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            existing_lh = t / "existing_lakehouse"
            existing_lh.mkdir()
            valid_shadow = t / "valid_shadow.toml"
            valid_shadow.write_text("max_inventory_hold_ms = 600000\n", encoding="utf-8")

            with (
                mock.patch.object(Path, "is_file", side_effect=AssertionError("is_file must not be called")) as m_isf,
                mock.patch.object(builtins, "open", side_effect=AssertionError("open must not be called")) as m_open,
            ):
                # Illegal evaluation request (selection_dev + w21) with valid --shadow-config
                # MUST fail on window validation BEFORE opening or stat'ing shadow_config!
                with self.assertRaises(ValueError):
                    c4.main([
                        "--lakehouse", str(existing_lh),
                        "--split", "selection_dev",
                        "--windows", "w21",
                        "--output", str(t / "eval.json"),
                        "--prereg-output", str(t / "prereg.json"),
                        "--shadow-config", str(valid_shadow),
                    ])
                self.assertEqual(m_isf.call_count, 0)
                self.assertEqual(m_open.call_count, 0)

    def test_campaign_parquet_files_excludes_hidden_dotfiles_and_appledouble_shards(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "lakehouse"
            cid = "tokyo-crypto-20261122T200004Z-w18"
            camp = _mk_campaign(root, "lighter", "2026-11-22", cid)
            good = camp / "p.parquet"
            dot_copy = camp / ".p-copy.parquet"
            apple_double = camp / "._p.parquet"
            good.write_bytes(b"ok")
            dot_copy.write_bytes(b"hidden")
            apple_double.write_bytes(b"mac")

            got = lg.campaign_parquet_files(
                root, "bbo_quotes", "lighter", "2026-11-22", cid, expected_window="w18"
            )
            self.assertEqual(got, [str(good.resolve())])
            self.assertFalse(any(Path(p).name.startswith(".") for p in got))

            # Visible symlink pointing to a hidden dotfile inside the same partition MUST also be rejected!
            sneaky = camp / "visible_alias.parquet"
            sneaky.symlink_to(dot_copy)
            try:
                with self.assertRaises(ValueError):
                    lg.campaign_parquet_files(
                        root, "bbo_quotes", "lighter", "2026-11-22", cid, expected_window="w18"
                    )
            finally:
                sneaky.unlink()

            # End-to-end multivenue read_parquet SQL query check via fake duckdb module
            queries: list[str] = []

            class _FakeCursor:
                def fetchall(self) -> list[object]:
                    return []

                def fetchone(self) -> tuple[int, None, None, int]:
                    return (0, None, None, 0)

            class _FakeConn:
                def execute(self, sql: str, *_args: object) -> _FakeCursor:
                    queries.append(sql)
                    return _FakeCursor()

                def close(self) -> None:
                    pass

            fake_duckdb = mock.MagicMock()
            fake_duckdb.connect.return_value = _FakeConn()
            with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                mv.run_duckdb_multivenue_eval(
                    root,
                    split="selection_dev",
                    window_ids=["w18"],
                    domains=("crypto",),
                    symbols=("BTC",),
                )
            parquet_queries = [q for q in queries if "read_parquet" in q]
            self.assertGreater(len(parquet_queries), 0)
            joined = "\n".join(parquet_queries)
            self.assertIn("p.parquet", joined)
            self.assertNotIn(".p-copy.parquet", joined)
            self.assertNotIn("._p.parquet", joined)


if __name__ == "__main__":
    unittest.main()
