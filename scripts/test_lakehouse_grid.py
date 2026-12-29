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
            self._create_parquet_campaign(
                root, "bbo_quotes", "lighter", "2026-11-23", "tokyo-crypto-20261123T061504Z-w19"
            )
            self._create_parquet_campaign(
                root, "bbo_quotes", "lighter", "2026-11-28", "tokyo-crypto-20261128T000000Z-w35"
            )
            self._create_parquet_campaign(
                root, "bbo_quotes", "lighter", "2026-12-01", "tokyo-crypto-20261201T000000Z-w41"
            )
            self._create_parquet_campaign(
                root, "bbo_quotes", "lighter", "2026-12-01", "tokyo-crypto-20261201T101500Z-w42"
            )
            self._create_parquet_campaign(
                root, "bbo_quotes", "lighter", "2026-12-02", "tokyo-crypto-20261202T000000Z-w43"
            )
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
            self._create_parquet_campaign(
                root, "bbo_quotes", "arcus", "2026-11-23", "tokyo-crypto-20261123T061504Z-w19"
            )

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
            self._create_parquet_campaign(
                root, "public_trades", "lighter_robinhood", "2026-12-01", "tokyo-rwa-20261201T000000Z-w410"
            )
            self._create_parquet_campaign(
                root, "public_trades", "lighter_robinhood", "2026-12-01", "tokyo-rwa-20261201T100000Z-w41"
            )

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

    def test_load_bucket_rows_rejects_nonfinite_prices_and_mixed_null_duplicate_conflicts(self) -> None:
        try:
            import duckdb  # type: ignore[import-not-found]
        except ImportError:
            self.skipTest("duckdb not installed")
            return
        con = duckdb.connect(":memory:", config={"threads": 1})
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                # 1. Non-finite +Inf ask price must be filtered out from both cols and stats.
                inf_pq = root / "inf.parquet"
                con.execute(
                    f"""
                    COPY (
                        SELECT '2' AS market, true AS tradable, 1000::BIGINT AS available_at_ms, 1::BIGINT AS sequence,
                               100.0::DOUBLE AS bid_px_f64, 100.1::DOUBLE AS ask_px_f64,
                               5.0::DOUBLE AS bid_sz, 5.0::DOUBLE AS ask_sz, 'ws' AS transport
                        UNION ALL
                        SELECT '2', true, 1100::BIGINT, 2::BIGINT,
                               100.0::DOUBLE, 'inf'::DOUBLE, 5.0::DOUBLE, 5.0::DOUBLE, 'ws'
                    ) TO '{inf_pq}' (FORMAT PARQUET)
                    """
                )
                cols, stats = lg.load_bucket_rows(con, [str(inf_pq)], "2", 100)
                self.assertEqual(stats["raw_events"], 1)
                assert cols is not None
                self.assertEqual(len(cols["b"]), 1)
                self.assertEqual(float(cols["ask"][0]), 100.1)

                # 2. Mixed NULL vs non-NULL on duplicate (available_at_ms, sequence) must raise conflict error.
                for name, conflict_row in (
                    (
                        "venue_seq_null",
                        "SELECT '2', true, 1000::BIGINT, 1::BIGINT, 100.0::DOUBLE, 100.1::DOUBLE, "
                        "'100.0', '100.1', 5.0::DOUBLE, 5.0::DOUBLE, 'lighter', 1000::BIGINT, NULL::BIGINT, 'ws'",
                    ),
                    (
                        "raw_source_null",
                        "SELECT '2', true, 1000::BIGINT, 1::BIGINT, 100.0::DOUBLE, 100.1::DOUBLE, "
                        "'100.0', '100.1', 5.0::DOUBLE, 5.0::DOUBLE, NULL::VARCHAR, 1000::BIGINT, 10::BIGINT, 'ws'",
                    ),
                    (
                        "bid_px_null",
                        "SELECT '2', true, 1000::BIGINT, 1::BIGINT, 100.0::DOUBLE, 100.1::DOUBLE, "
                        "NULL::VARCHAR, '100.1', 5.0::DOUBLE, 5.0::DOUBLE, 'lighter', 1000::BIGINT, 10::BIGINT, 'ws'",
                    ),
                ):
                    bad_pq = root / f"{name}.parquet"
                    con.execute(
                        f"""
                        COPY (
                            SELECT '2' AS market, true AS tradable,
                                   1000::BIGINT AS available_at_ms, 1::BIGINT AS sequence,
                                   100.0::DOUBLE AS bid_px_f64, 100.1::DOUBLE AS ask_px_f64,
                                   '100.0' AS bid_px, '100.1' AS ask_px,
                                   5.0::DOUBLE AS bid_sz, 5.0::DOUBLE AS ask_sz,
                                   'lighter' AS raw_source, 1000::BIGINT AS raw_source_time,
                                   10::BIGINT AS venue_seq, 'ws' AS transport
                            UNION ALL
                            {conflict_row}
                        ) TO '{bad_pq}' (FORMAT PARQUET)
                        """
                    )
                    with self.assertRaisesRegex(Exception, "conflicting BBO on identical collector receipt", msg=name):
                        lg.load_bucket_rows(con, [str(bad_pq)], "2", 100, with_capacity_id=True)

                # 3. Exact identical duplicates (both non-NULL and both NULL) still deduplicate cleanly.
                ok_pq = root / "ok_dup.parquet"
                con.execute(
                    f"""
                    COPY (
                        SELECT '2' AS market, true AS tradable, 1000::BIGINT AS available_at_ms, 1::BIGINT AS sequence,
                               100.0::DOUBLE AS bid_px_f64, 100.1::DOUBLE AS ask_px_f64,
                               '100.0' AS bid_px, '100.1' AS ask_px,
                               5.0::DOUBLE AS bid_sz, 5.0::DOUBLE AS ask_sz,
                               'lighter' AS raw_source, 1000::BIGINT AS raw_source_time,
                               10::BIGINT AS venue_seq, 'ws' AS transport
                        UNION ALL
                        SELECT '2', true, 1000::BIGINT, 1::BIGINT, 100.0::DOUBLE, 100.1::DOUBLE,
                               '100.0', '100.1', 5.0::DOUBLE, 5.0::DOUBLE,
                               'lighter', 1000::BIGINT, 10::BIGINT, 'ws'
                        UNION ALL
                        SELECT '2', true, 1200::BIGINT, 2::BIGINT, 100.2::DOUBLE, 100.3::DOUBLE,
                               NULL::VARCHAR, NULL::VARCHAR, 4.0::DOUBLE, 4.0::DOUBLE,
                               NULL::VARCHAR, NULL::BIGINT, NULL::BIGINT, 'ws'
                        UNION ALL
                        SELECT '2', true, 1200::BIGINT, 2::BIGINT, 100.2::DOUBLE, 100.3::DOUBLE,
                               NULL::VARCHAR, NULL::VARCHAR, 4.0::DOUBLE, 4.0::DOUBLE,
                               NULL::VARCHAR, NULL::BIGINT, NULL::BIGINT, 'ws'
                    ) TO '{ok_pq}' (FORMAT PARQUET)
                    """
                )
                ok_cols, _ = lg.load_bucket_rows(con, [str(ok_pq)], "2", 100, with_capacity_id=True)
                assert ok_cols is not None
                self.assertEqual(len(ok_cols["b"]), 2)
        finally:
            con.close()

    def test_load_bucket_rows_applies_feed_lifecycle_disconnect_barrier_conservatively(self) -> None:
        try:
            import duckdb  # type: ignore[import-not-found]
            import numpy as np  # type: ignore[import-not-found]
        except ImportError:
            self.skipTest("duckdb or numpy not installed")
            return
        con = duckdb.connect(":memory:", config={"threads": 1})
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                bbo_pq = root / "bbo.parquet"
                lfc_pq = root / "lifecycle.parquet"
                con.execute(
                    f"""
                    COPY (
                        SELECT 'NVDA-USD' AS market, true AS tradable, 1000::BIGINT AS available_at_ms,
                               1::BIGINT AS sequence, 100.0::DOUBLE AS bid_px_f64, 100.1::DOUBLE AS ask_px_f64,
                               5.0::DOUBLE AS bid_sz, 5.0::DOUBLE AS ask_sz, 'ws' AS transport
                        UNION ALL
                        SELECT 'NVDA-USD', true, 2000::BIGINT, 2::BIGINT, 100.2::DOUBLE, 100.3::DOUBLE,
                               5.0::DOUBLE, 5.0::DOUBLE, 'ws'
                        UNION ALL
                        SELECT 'NVDA-USD', true, 5000::BIGINT, 3::BIGINT, 100.5::DOUBLE, 100.6::DOUBLE,
                               5.0::DOUBLE, 5.0::DOUBLE, 'ws'
                    ) TO '{bbo_pq}' (FORMAT PARQUET)
                    """
                )
                # Disconnect shares exact (2000, seq=2) with quote -> barrier must win conservatively,
                # masking [2000, 5000) until fresh quote at 5000. Unrelated venue disconnect is ignored.
                con.execute(
                    f"""
                    COPY (
                        SELECT 'arcus' AS venue, 'arcus' AS raw_source, '' AS market,
                               'disconnect' AS event, 2000::BIGINT AS available_at_ms, 2::BIGINT AS sequence
                        UNION ALL
                        SELECT 'lighter', 'lighter', '', 'disconnect', 1000::BIGINT, 10::BIGINT
                    ) TO '{lfc_pq}' (FORMAT PARQUET)
                    """
                )
                cols, stats = lg.load_bucket_rows(
                    con,
                    [str(bbo_pq)],
                    "NVDA-USD",
                    1000,
                    lifecycle_files=[str(lfc_pq)],
                    lifecycle_venue="arcus",
                )
                grid = lg.build_grid(cols, stats, 1000, 6000, 1000)
                assert grid is not None
                # Bucket 0 (1000ms): valid 100.0 (lighter disconnect ignored).
                self.assertAlmostEqual(float(grid.bid[0]), 100.0)
                # Buckets 1..3 (2000, 3000, 4000ms): masked to NaN and i64::MAX age.
                for idx in (1, 2, 3):
                    self.assertTrue(np.isnan(grid.bid[idx]), f"bucket {idx} not masked")
                    self.assertEqual(int(grid.age_steps[idx]), np.iinfo(np.int64).max)
                # Bucket 4 (5000ms): fresh post-reconnect quote restores tradable state.
                self.assertAlmostEqual(float(grid.bid[4]), 100.5)
                self.assertEqual(int(grid.age_steps[4]), 0)
        finally:
            con.close()


if __name__ == "__main__":
    unittest.main()
