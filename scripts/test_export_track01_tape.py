import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from export_track01_tape import export_tape, write_tape


class Track01TapeTests(unittest.TestCase):
    def test_invalidation_and_pre_window_priming(self):
        out = io.StringIO()
        rows = [
            (100, 4, 1, 0, 99, True, 100.0, 101.0, 1.0, 1.0),
            (101, 5, 1, 1, 101, True, 101.0, 102.0, 2.0, 3.0),
            (101, 6, 1, 1, 101, False, None, None, None, None),
            (102, 7, 1, 0, 102, True, 110.0, 111.0, 1.0, 1.0),
        ]
        self.assertEqual(write_tape(rows, out, {1}, 101), 3)
        first, invalid, following = map(json.loads, out.getvalue().splitlines())
        self.assertEqual((first["ref_recv_ms"], first["tgt_ask"]), (99, 102.0))
        self.assertEqual((invalid["tgt_ask"], following["tgt_bid_sz"]), (0, 0))

    def test_ambiguous_order_is_rejected(self):
        row = (100, 4, 1, 0, 99, True, 100.0, 101.0, 1.0, 1.0)
        with self.assertRaisesRegex(ValueError, "collector order"):
            write_tape([row, row], io.StringIO(), {1}, 100)

    def test_cli_checks_sealed_campaign_before_reading_parquet(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "out"
            res = subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).with_name("export_track01_tape.py")),
                    "--campaign",
                    "synthetic-w42",
                    "--region",
                    "tokyo",
                    "--pair",
                    "1",
                    "r",
                    "d",
                    "x",
                    "t",
                    "d",
                    "y",
                    "--start-ms",
                    "1",
                    "--end-ms",
                    "2",
                    "--output",
                    str(output),
                    str(Path(tmp) / "absent.parquet"),
                ],
                env={"PATH": os.environ.get("PATH", "")},
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("RunnerGateBlockedError", res.stderr)
            self.assertFalse(output.exists())

    def test_parquet_single_campaign_collector_order_wins_over_venue_order(self):
        try:
            import duckdb
        except ImportError:
            self.skipTest("DuckDB Parquet extra is unavailable")
        with tempfile.TemporaryDirectory() as temp, duckdb.connect() as con:
            con.execute("""CREATE TABLE raw(campaign_id VARCHAR, collector_region VARCHAR, venue VARCHAR,
                domain VARCHAR, market VARCHAR, available_at_ms BIGINT, sequence BIGINT, received_at_ms BIGINT,
                tradable BOOLEAN, bid_px_f64 DOUBLE, ask_px_f64 DOUBLE, bid_sz DOUBLE, ask_sz DOUBLE)""")
            for campaign, venue, ts, seq, bid in [
                ("w", "r", 100, 1, 10),
                ("w", "t", 100, 2, 20),
                ("w", "r", 101, 4, 12),
                ("w", "t", 101, 3, 22),
                ("other", "r", 101, 3, 99),
            ]:
                con.execute(
                    "INSERT INTO raw VALUES(?, 'tokyo', ?, 'perp', 'x', ?, ?, ?, true, ?, ?, 1, 1)",
                    [campaign, venue, ts, seq, ts, bid, bid + 1],
                )
            path = Path(temp) / "bbo.parquet"
            con.execute("COPY raw TO ? (FORMAT PARQUET)", [str(path)])
            out = io.StringIO()
            export_tape(con, [path], "w", "tokyo", [["1", "r", "perp", "x", "t", "perp", "x"]], 101, 101, out)
            pairs = [(v["ref_bid"], v["tgt_bid"]) for v in map(json.loads, out.getvalue().splitlines())]
            self.assertEqual(pairs, [(10, 22), (12, 22)])


if __name__ == "__main__":
    unittest.main()
