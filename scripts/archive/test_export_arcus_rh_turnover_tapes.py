#!/usr/bin/env python3
"""Stdlib-only tests for the Arcus x Lighter-RH replay tape exporter."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest import mock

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

    def test_export_window_records_explicit_10h_input_vs_active_quoting_secs(self) -> None:
        t0 = 1_700_000_000_000
        t1 = t0 + m2.TEN_HOURS_MS + 300_000  # 10h05m overlap
        arcus_books = [(t0, 99.9, 10.0, 100.1, 10.0), (t1, 99.9, 10.0, 100.1, 10.0)]
        rh_books = [(t0, 99.9, 10.0, 100.1, 10.0), (t1, 99.9, 10.0, 100.1, 10.0)]
        arcus_trades = [(t0 + 1000, "BUY", 100.1, 1.0)]
        camp = {
            "window": "w01",
            "window_num": 1,
            "split": "selection_dev",
            "campaign_id": "tokyo-rwa-20261101T000000Z-w01",
            "utc_date": "2026-11-01",
        }
        base = ex.load_base_profile(ex.DEFAULT_BASE_PROFILE)
        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td)
            (out_dir / "state").mkdir()
            with (
                mock.patch.object(ex.m2, "campaign_parquet_files", return_value=["f.parquet"]),
                mock.patch.object(ex.m2, "_load_venue_bbo_events", side_effect=[
                    {"AMZN-USD": (arcus_books, 0.01)},
                    {"11": (rh_books, 0.01)},
                ]),
                mock.patch.object(ex.m2, "_load_venue_trades_events", return_value={"AMZN-USD": arcus_trades}),
            ):
                rows = ex.export_window(None, Path("/lakehouse"), camp, ["AMZN"], out_dir, base)
        self.assertEqual(len(rows), 1)
        row = rows[0]
        self.assertEqual(row["status"], "exported_diagnostic_short")
        self.assertNotIn("covers_full_10h", row)
        self.assertIs(row["input_covers_10h"], True)
        self.assertIs(row["covers_full_10h_active"], False)
        self.assertEqual(row["declared_end_ms"], t1)
        self.assertEqual(row["warmup_secs"], 1800.0)
        self.assertEqual(row["drain_secs"], 60.0)
        self.assertEqual(row["active_quoting_secs"], 34440.0)  # 10h05m - 30m - 1m = 9h34m

    def test_export_window_full_10h_active_quoting_boundary(self) -> None:
        t0 = 1_700_000_000_000
        warmup_ms = int(m2.DEFAULT_WARMUP_MS)
        drain_ms = int(m2.DEFAULT_TERMINAL_DRAIN_MS)
        full_span_ms = warmup_ms + m2.TEN_HOURS_MS + drain_ms
        base = ex.load_base_profile(ex.DEFAULT_BASE_PROFILE)
        camp = {
            "window": "w02",
            "window_num": 2,
            "split": "selection_dev",
            "campaign_id": "tokyo-rwa-20261102T000000Z-w02",
            "utc_date": "2026-11-02",
        }
        for extra_ms, expect_status, expect_full, expect_active in (
            (300_000, "exported", True, 36_000.0),
            (0, "exported", True, 36_000.0),
            (-1_000, "exported_diagnostic_short", False, 35_999.0),
        ):
            t1 = t0 + full_span_ms + extra_ms
            arcus_books = [(t0, 99.9, 10.0, 100.1, 10.0), (t1, 99.9, 10.0, 100.1, 10.0)]
            rh_books = [(t0, 99.9, 10.0, 100.1, 10.0), (t1, 99.9, 10.0, 100.1, 10.0)]
            arcus_trades = [(t0 + 1000, "BUY", 100.1, 1.0)]
            with tempfile.TemporaryDirectory() as td:
                out_dir = Path(td)
                (out_dir / "state").mkdir()
                with (
                    mock.patch.object(ex.m2, "campaign_parquet_files", return_value=["f.parquet"]),
                    mock.patch.object(ex.m2, "_load_venue_bbo_events", side_effect=[
                        {"AMZN-USD": (arcus_books, 0.01)},
                        {"11": (rh_books, 0.01)},
                    ]),
                    mock.patch.object(ex.m2, "_load_venue_trades_events", return_value={"AMZN-USD": arcus_trades}),
                ):
                    rows = ex.export_window(None, Path("/lakehouse"), camp, ["AMZN"], out_dir, base)
            self.assertEqual(len(rows), 1)
            row = rows[0]
            self.assertEqual(row["status"], expect_status)
            self.assertIs(row["covers_full_10h_active"], expect_full)
            self.assertIs(row["input_covers_10h"], True)
            self.assertEqual(row["active_quoting_secs"], expect_active)
            self.assertEqual(row["declared_end_ms"], min(t1, t0 + full_span_ms))


class TestCompare(unittest.TestCase):
    def test_diff_reports_is_exact(self) -> None:
        a = {"orders_placed": 3, "realized_only_pnl_usd": -1.25, "halted": False}
        self.assertEqual(ex.diff_reports(a, dict(a)), {})
        d = ex.diff_reports(a, a | {"realized_only_pnl_usd": -1.25 + 1e-12, "halted": True})
        self.assertEqual(set(d), {"realized_only_pnl_usd", "halted"})
        self.assertAlmostEqual(d["realized_only_pnl_usd"]["abs_delta"], 1e-12, places=15)
        self.assertNotIn("abs_delta", d["halted"])

    def test_diff_reports_distinguishes_missing_vs_none_and_bool_vs_number(self) -> None:
        d_missing = ex.diff_reports({"x": None}, {})
        self.assertEqual(
            d_missing,
            {"x": {"baseline_present": True, "candidate_present": False, "baseline": None}},
        )
        d_missing_rev = ex.diff_reports({}, {"x": None})
        self.assertEqual(
            d_missing_rev,
            {"x": {"baseline_present": False, "candidate_present": True, "candidate": None}},
        )
        self.assertEqual(ex.diff_reports({"x": None}, {"x": None}), {})

        d_bool = ex.diff_reports(
            {"flag0": False, "flag1": True, "num0": 0, "nested": [False]},
            {"flag0": 0, "flag1": 1.0, "num0": False, "nested": [0]},
        )
        self.assertEqual(set(d_bool), {"flag0", "flag1", "num0", "nested"})
        for k in ("flag0", "flag1", "num0"):
            self.assertNotIn("abs_delta", d_bool[k])

    def test_compare_runs_both_binaries_and_flags_differences(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tape = root / "w01_AMZN.jsonl"
            n, sha = ex.write_tape(tape, [(1, 0, 99.0, 1.0, 100.0, 1.0)])
            profile = root / "w01_AMZN.toml"
            profile.write_text("dry_run = true\n", encoding="utf-8")
            profile_sha = hashlib.sha256(profile.read_bytes()).hexdigest()
            manifest = {
                "rows": [
                    {
                        "status": "exported",
                        "window": "w01",
                        "symbol": "AMZN",
                        "tape": tape.name,
                        "profile": profile.name,
                        "tape_sha256": sha,
                        "profile_sha256": profile_sha,
                    }
                ]
            }
            (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            fakes = {}
            scripts = {
                "same_a": 'print(\'{"a": 1, "orders_placed": 2}\')',
                "same_b": 'print(\'{"a": 1, "orders_placed": 2}\')',
                "reordered": 'print(\'{"orders_placed": 2, "a": 1}\')',
                "other": 'print(\'{"a": 1, "orders_placed": 3}\')',
            }
            for name, body in scripts.items():
                fake = root / name
                fake.write_text(f"#!{sys.executable}\n{body}\n", encoding="utf-8")
                os.chmod(fake, 0o755)
                fakes[name] = fake
            out = root / "cmp.json"
            rc_same = ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--output", str(out)])
            same = json.loads(out.read_text(encoding="utf-8"))
            rc_reord = ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["reordered"]), "--output", str(out)])
            reord = json.loads(out.read_text(encoding="utf-8"))
            rc_diff = ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["other"]), "--output", str(out)])
            diff = json.loads(out.read_text(encoding="utf-8"))

            # Profile mismatch fails closed unless --allow-profile-override is passed
            profile.write_text("dry_run = true\n# edited\n", encoding="utf-8")
            edited_sha = hashlib.sha256(profile.read_bytes()).hexdigest()
            with self.assertRaises(SystemExit) as p_err:
                ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--output", str(out)])
            self.assertIn("profile hash mismatch", str(p_err.exception))

            rc_ovr = ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--allow-profile-override", "--output", str(out)])
            ovr = json.loads(out.read_text(encoding="utf-8"))

            # Missing profile_sha256 in manifest also fails closed unless --allow-profile-override
            manifest_no_prof = {"rows": [{k: v for k, v in manifest["rows"][0].items() if k != "profile_sha256"}]}
            (root / "manifest.json").write_text(json.dumps(manifest_no_prof), encoding="utf-8")
            with self.assertRaises(SystemExit) as p_miss:
                ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--output", str(out)])
            self.assertIn("profile hash mismatch", str(p_miss.exception))
            (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")

            # Restore profile and test tape tamper still fails closed even with --allow-profile-override
            profile.write_text("dry_run = true\n", encoding="utf-8")
            tape.write_text("tampered\n", encoding="ascii")
            with self.assertRaises(SystemExit):
                ex.main(["compare", "--tape-dir", td, "--baseline", str(fakes["same_a"]), "--candidate", str(fakes["same_b"]), "--allow-profile-override", "--output", str(out)])
        self.assertEqual(n, 1)
        self.assertEqual((rc_same, same["identical"], same["different"]), (0, 1, 0))
        self.assertTrue(same["results"][0]["stdout_byte_identical"])
        self.assertEqual(
            same["results"][0]["baseline_stdout_sha256"],
            same["results"][0]["candidate_stdout_sha256"],
        )
        self.assertEqual((rc_reord, reord["identical"]), (0, 1))
        self.assertFalse(reord["results"][0]["stdout_byte_identical"])
        self.assertNotEqual(
            reord["results"][0]["baseline_stdout_sha256"],
            reord["results"][0]["candidate_stdout_sha256"],
        )
        self.assertEqual((rc_diff, diff["different"]), (1, 1))
        self.assertEqual(diff["results"][0]["diff"]["orders_placed"]["abs_delta"], 1.0)
        self.assertEqual(rc_ovr, 0)
        self.assertTrue(ovr["allow_profile_override"])
        self.assertTrue(ovr["results"][0]["profile_overridden"])
        self.assertEqual(ovr["results"][0]["expected_profile_sha256"], profile_sha)
        self.assertEqual(ovr["results"][0]["actual_profile_sha256"], edited_sha)

    def test_diff_reports_float_atol_behavior(self) -> None:
        a = {"orders_placed": 2, "pnl": 1.0, "nested": [0.0, {"v": 2.5}], "flag": False}
        b = {"orders_placed": 2, "pnl": 1.0 + 1e-12, "nested": [5e-13, {"v": 2.5 - 5e-13}], "flag": False}
        self.assertEqual(set(ex.diff_reports(a, b)), {"pnl", "nested"})
        self.assertEqual(ex.diff_reports(a, b, float_atol=1e-9), {})

        # Integer counts and bool-vs-number must never be masked by float_atol
        c = {"orders_placed": 3, "pnl": 1.0, "nested": [0.0, {"v": 2.5}], "flag": 0.0}
        d = ex.diff_reports(a, c, float_atol=2.0)
        self.assertEqual(set(d), {"orders_placed", "flag"})

        with self.assertRaises(ValueError):
            ex.diff_reports(a, b, float_atol=-1e-9)

    def test_compare_filters_short_diagnostics_and_supports_float_atol(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            rows = []
            for win, status, extra in (
                ("w01", "exported", {"covers_full_10h_active": True, "input_covers_10h": True, "active_quoting_secs": 36000.0}),
                ("w02", "exported_diagnostic_short", {"covers_full_10h_active": False, "input_covers_10h": True, "active_quoting_secs": 34440.0}),
                ("w03", "exported", {"input_covers_10h": True, "active_quoting_secs": 34140.0}),
            ):
                tape = root / f"{win}_AMZN.jsonl"
                _n, tape_sha = ex.write_tape(tape, [(1, 0, 99.0, 1.0, 100.0, 1.0)])
                profile = root / f"{win}_AMZN.toml"
                profile.write_text("dry_run = true\n", encoding="utf-8")
                profile_sha = hashlib.sha256(profile.read_bytes()).hexdigest()
                rows.append(
                    {
                        "status": status,
                        "window": win,
                        "symbol": "AMZN",
                        "tape": tape.name,
                        "profile": profile.name,
                        "tape_sha256": tape_sha,
                        "profile_sha256": profile_sha,
                        **extra,
                    }
                )
            (root / "manifest.json").write_text(json.dumps({"rows": rows}), encoding="utf-8")

            base_bin = root / "base_bin"
            cand_bin = root / "cand_bin"
            base_bin.write_text(f"#!{sys.executable}\nprint('{{\"pnl\": 1.0, \"orders\": 2}}')\n", encoding="utf-8")
            cand_bin.write_text(f"#!{sys.executable}\nprint('{{\"pnl\": 1.000000000001, \"orders\": 2}}')\n", encoding="utf-8")
            os.chmod(base_bin, 0o755)
            os.chmod(cand_bin, 0o755)

            out = root / "cmp.json"
            rc_strict = ex.main(["compare", "--tape-dir", td, "--baseline", str(base_bin), "--candidate", str(cand_bin), "--output", str(out)])
            strict_rep = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(rc_strict, 1)
            self.assertEqual(strict_rep["runs"], 1)
            self.assertEqual(strict_rep["skipped_short_diagnostics"], 2)
            self.assertEqual([r["window"] for r in strict_rep["results"]], ["w01"])
            self.assertEqual(strict_rep["different"], 1)

            rc_tol = ex.main(["compare", "--tape-dir", td, "--baseline", str(base_bin), "--candidate", str(cand_bin), "--float-atol", "1e-9", "--output", str(out)])
            tol_rep = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(rc_tol, 0)
            self.assertEqual(tol_rep["runs"], 1)
            self.assertEqual(tol_rep["identical"], 1)
            self.assertFalse(tol_rep["results"][0]["stdout_byte_identical"])
            self.assertEqual(tol_rep["float_atol"], 1e-9)

            rc_all = ex.main(["compare", "--tape-dir", td, "--baseline", str(base_bin), "--candidate", str(cand_bin), "--include-short-diagnostics", "--float-atol", "1e-9", "--output", str(out)])
            all_rep = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(rc_all, 0)
            self.assertEqual(all_rep["runs"], 3)
            self.assertEqual(all_rep["skipped_short_diagnostics"], 0)
            self.assertEqual([r["window"] for r in all_rep["results"]], ["w01", "w02", "w03"])

    def test_module_imports_without_duckdb(self) -> None:
        code = "import sys\nfor m in ('duckdb','numpy','pyarrow','pandas'):\n    sys.modules[m] = None\nimport export_arcus_rh_turnover_tapes\nprint('ok')\n"
        env = dict(os.environ, PYTHONPATH=str(SCRIPT_DIR))
        proc = subprocess.run([sys.executable, "-S", "-c", code], env=env, capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(proc.stdout.strip(), "ok")


if __name__ == "__main__":
    unittest.main()
