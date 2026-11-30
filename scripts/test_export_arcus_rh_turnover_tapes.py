#!/usr/bin/env python3
"""Stdlib-only tests for the Arcus x Lighter-RH replay tape exporter."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import export_arcus_rh_turnover_tapes as ex  # noqa: E402
import research_arcus_rh_maker_hedge_turnover as m2  # noqa: E402


class TestTapeLines(unittest.TestCase):
    def test_book_rows_map_merged_stream_columns_to_replay_fields(self) -> None:
        line = ex.tape_line((1_000, 0, 99.5, 3.0, 100.5, 4.0))
        self.assertEqual(
            json.loads(line),
            {"kind": "arcus_book", "now_ms": 1000, "bid": 99.5, "ask": 100.5, "bid_sz": 3.0, "ask_sz": 4.0},
        )
        hedge = json.loads(ex.tape_line((1_001, 1, 99.4, 2.0, 100.6, 5.0)))
        self.assertEqual(hedge["kind"], "hedge_book")
        self.assertEqual((hedge["bid"], hedge["bid_sz"], hedge["ask"], hedge["ask_sz"]), (99.4, 2.0, 100.6, 5.0))

    def test_trade_rows_carry_explicit_aggressor(self) -> None:
        buy = json.loads(ex.tape_line((2_000, 2, "BUY", 100.25, 0.5, 0.0)))
        sell = json.loads(ex.tape_line((2_001, 2, "SELL", 100.0, 1.5, 0.0)))
        self.assertEqual(buy, {"kind": "arcus_trade", "now_ms": 2000, "price": 100.25, "size": 0.5, "is_buy_aggressor": True})
        self.assertFalse(sell["is_buy_aggressor"])
        with self.assertRaises(ValueError):
            ex.tape_line((2_002, 2, "", 100.0, 1.0, 0.0))

    def test_floats_round_trip_exactly(self) -> None:
        px = 0.1 + 0.2
        line = json.loads(ex.tape_line((1, 0, px, 1.0, px + 1e-9, 1.0)))
        self.assertEqual(line["bid"], px)
        with self.assertRaises(ValueError):
            ex.tape_line((1, 0, float("nan"), 1.0, 2.0, 1.0))

    def test_research_fixture_exports_in_stream_order(self) -> None:
        _cfg, events, _expected = m2.build_synthetic_parity_fixture()
        stream = m2.normalize_events(events)
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "t.jsonl"
            n, sha = ex.write_tape(path, stream)
            lines = path.read_text(encoding="ascii").splitlines()
        self.assertEqual(n, len(stream))
        self.assertEqual(len(lines), len(stream))
        self.assertEqual(len(sha), 64)
        ts = [json.loads(x)["now_ms"] for x in lines]
        self.assertEqual(ts, sorted(ts))


class TestProfiles(unittest.TestCase):
    def test_canary_example_renders_a_dry_run_replay_profile(self) -> None:
        base = ex.load_base_profile(ex.DEFAULT_BASE_PROFILE)
        overrides = ex.replay_overrides(symbol="AMZN", tick_size=0.01, declared_end_ms=123_456, state_dir="/tmp/x")
        text = ex.render_profile(base, overrides)
        parsed = tomllib.loads(text)
        self.assertEqual(set(parsed), set(base) | set(overrides))
        self.assertIs(parsed["dry_run"], True)
        self.assertIs(parsed["live_enabled"], False)
        self.assertIs(parsed["shm_enabled"], False)
        self.assertEqual(parsed["arcus_symbol"], "AMZN-USD")
        self.assertEqual(parsed["lighter_rh_market_id"], 11)
        self.assertEqual(parsed["declared_end_ms"], 123_456)
        self.assertEqual(parsed["warmup_ms"], m2.DEFAULT_WARMUP_MS)
        self.assertEqual(parsed["journal_path"], "/tmp/x/replay_journal.ndjson")

    def test_live_profiles_are_refused(self) -> None:
        base = ex.load_base_profile(ex.DEFAULT_BASE_PROFILE)
        with self.assertRaises(ValueError):
            ex.render_profile(base, {"dry_run": False})
        with self.assertRaises(ValueError):
            ex.render_profile(base, {"live_enabled": True})


class TestWindowSelection(unittest.TestCase):
    def test_w28_is_never_exported(self) -> None:
        with self.assertRaises(ValueError):
            ex.export_window(None, Path("/nonexistent"), {"campaign_id": "tokyo-rwa-20261127T022954Z-w28", "utc_date": "2026-11-27"}, ["AMZN"], Path("/tmp"), {})
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for cid in ("tokyo-rwa-20261126T161454Z-w27", "tokyo-rwa-20261127T022954Z-w28"):
                (root / "parquet" / "bbo_quotes" / "collector_region=tokyo" / "venue=arcus" / "utc_date=2026-11-26" / f"campaign_id={cid}").mkdir(parents=True)
            camps = ex.select_campaigns(root, min_window=1, max_window=28, windows=None)
        self.assertEqual([c["window"] for c in camps], ["w27"])

    def test_cli_refuses_w28_before_touching_the_lakehouse(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(SystemExit) as ctx:
                ex.main(["export", "--lakehouse", td, "--out-dir", str(Path(td) / "o"), "--windows", "27", "28"])
        self.assertIn("W28", str(ctx.exception))


class TestCompare(unittest.TestCase):
    def test_diff_reports_is_exact(self) -> None:
        a = {"orders_placed": 3, "realized_only_pnl_usd": -1.25, "halted": False}
        self.assertEqual(ex.diff_reports(a, dict(a)), {})
        d = ex.diff_reports(a, a | {"realized_only_pnl_usd": -1.25 + 1e-12, "halted": True})
        self.assertEqual(set(d), {"realized_only_pnl_usd", "halted"})
        self.assertAlmostEqual(d["realized_only_pnl_usd"]["abs_delta"], 1e-12, places=15)
        self.assertNotIn("abs_delta", d["halted"])

    def test_compare_runs_both_binaries_and_flags_differences(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tape = root / "w01_AMZN.jsonl"
            n, sha = ex.write_tape(tape, [(1, 0, 99.0, 1.0, 100.0, 1.0)])
            (root / "w01_AMZN.toml").write_text("dry_run = true\n", encoding="utf-8")
            manifest = {"rows": [{"status": "exported", "window": "w01", "symbol": "AMZN", "tape": tape.name, "profile": "w01_AMZN.toml", "tape_sha256": sha}]}
            (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            fakes = {}
            for name, orders in (("same_a", 2), ("same_b", 2), ("other", 3)):
                fake = root / name
                fake.write_text(f"#!{sys.executable}\nimport json\nprint(json.dumps({{'orders_placed': {orders}}}))\n", encoding="utf-8")
                os.chmod(fake, 0o755)
                fakes[name] = fake
            out = root / "cmp.json"
            rc_same = ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--output", str(out)])
            same = json.loads(out.read_text(encoding="utf-8"))
            rc_diff = ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["other"]), "--output", str(out)])
            diff = json.loads(out.read_text(encoding="utf-8"))
            tape.write_text("tampered\n", encoding="ascii")
            with self.assertRaises(SystemExit):
                ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--output", str(out)])
        self.assertEqual(n, 1)
        self.assertEqual((rc_same, same["identical"], same["different"]), (0, 1, 0))
        self.assertEqual((rc_diff, diff["different"]), (1, 1))
        self.assertEqual(diff["results"][0]["diff"]["orders_placed"]["abs_delta"], 1.0)

    def test_module_imports_without_duckdb(self) -> None:
        code = "import sys\nfor m in ('duckdb','numpy','pyarrow','pandas'):\n    sys.modules[m] = None\nimport export_arcus_rh_turnover_tapes\nprint('ok')\n"
        env = dict(os.environ, PYTHONPATH=str(SCRIPT_DIR))
        proc = subprocess.run([sys.executable, "-S", "-c", code], env=env, capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "ok")


if __name__ == "__main__":
    unittest.main()
