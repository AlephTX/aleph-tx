#!/usr/bin/env python3
"""Unit tests for scripts/lakehouse_grid.py."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import lakehouse_grid as lg


class LakehouseGridTests(unittest.TestCase):
    def _create_parquet_campaign(
        self,
        root: Path,
        dataset: str,
        venue: str,
        utc_date: str,
        campaign_id: str,
        filename: str = "part-000.parquet",
    ) -> Path:
        camp_dir = (
            root
            / "parquet"
            / dataset
            / "collector_region=tokyo"
            / f"venue={venue}"
            / f"utc_date={utc_date}"
            / f"campaign_id={campaign_id}"
        )
        camp_dir.mkdir(parents=True, exist_ok=True)
        pq = camp_dir / filename
        pq.write_bytes(b"PAR1synthetic")
        return pq

    def test_existing_windows_and_helpers_preserved(self) -> None:
        self.assertEqual(set(lg.WINDOWS.keys()), {"w19", "w23", "w24"})
        self.assertEqual(lg.WINDOWS["w19"]["split"], "selection_dev")
        self.assertTrue(callable(lg.campaign_files))
        self.assertTrue(callable(lg.load_bucket_rows))
        self.assertTrue(callable(lg.build_grid))
        self.assertTrue(callable(lg.campaign_span))
        self.assertTrue(callable(lg.load_trades))
        self.assertTrue(callable(lg.ema_causal))

    def test_discover_campaigns_excludes_sealed_by_default_and_includes_when_disabled(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._create_parquet_campaign(root, "bbo_quotes", "lighter", "2026-11-23", "tokyo-crypto-20261123T061504Z-w19")
            self._create_parquet_campaign(root, "bbo_quotes", "lighter", "2026-11-28", "tokyo-crypto-20261128T000000Z-w35")
            self._create_parquet_campaign(root, "bbo_quotes", "lighter", "2026-12-01", "tokyo-crypto-20261201T000000Z-w41")
            self._create_parquet_campaign(root, "bbo_quotes", "lighter", "2026-12-01", "tokyo-crypto-20261201T101500Z-w42")
            self._create_parquet_campaign(root, "bbo_quotes", "lighter", "2026-12-02", "tokyo-crypto-20261202T000000Z-w43")
            # Empty campaign directory without parquet files must be ignored.
            (
                root
                / "parquet"
                / "bbo_quotes"
                / "collector_region=tokyo"
                / "venue=lighter"
                / "utc_date=2026-11-29"
                / "campaign_id=tokyo-crypto-20261129T000000Z-w36"
            ).mkdir(parents=True, exist_ok=True)
            # Different venue must be ignored.
            self._create_parquet_campaign(root, "bbo_quotes", "arcus", "2026-11-23", "tokyo-crypto-20261123T061504Z-w19")

            default_camps = lg.discover_campaigns(root, "bbo_quotes", "lighter")
            self.assertEqual([c["window"] for c in default_camps], ["w19", "w35"])
            self.assertTrue(all(not c["sealed"] for c in default_camps))
            self.assertEqual(len(default_camps[0]["files"]), 1)

            all_camps = lg.discover_campaigns(root, "bbo_quotes", "lighter", exclude_sealed=False)
            self.assertEqual([c["window"] for c in all_camps], ["w19", "w35", "w41", "w42", "w43"])
            self.assertEqual([c["sealed"] for c in all_camps], [False, False, True, True, True])

    def test_discover_campaigns_custom_sealed_and_token_boundary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # w410 should NOT be matched by "w41"
            self._create_parquet_campaign(root, "public_trades", "lighter_robinhood", "2026-12-01", "tokyo-rwa-20261201T000000Z-w410")
            self._create_parquet_campaign(root, "public_trades", "lighter_robinhood", "2026-12-01", "tokyo-rwa-20261201T100000Z-w41")

            default_camps = lg.discover_campaigns(root, "public_trades", "lighter_robinhood")
            self.assertEqual([c["window"] for c in default_camps], ["w410"])

            custom_camps = lg.discover_campaigns(
                root,
                "public_trades",
                "lighter_robinhood",
                exclude_sealed=True,
                sealed_windows=("w410",),
            )
            self.assertEqual([c["window"] for c in custom_camps], ["w41"])


if __name__ == "__main__":
    unittest.main()
