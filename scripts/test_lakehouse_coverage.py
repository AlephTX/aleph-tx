#!/usr/bin/env python3
"""Unit and security-isolation tests for `scripts/lakehouse_coverage.py`."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from lakehouse_coverage import (  # noqa: E402
    TEN_HOUR_MS,
    build_dev_coverage_summary,
    is_forbidden_scope_text,
)
from lakehouse_coverage import (  # noqa: E402
    main as coverage_main,
)


class LakehouseCoverageTests(unittest.TestCase):
    def test_healthy_degraded_missing_fixtures_and_schema(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dev_bronze = root / "10_bronze_raw" / "tokyo_selection_dev"
            dev_bronze.mkdir(parents=True)

            # Explicit per-stream coverage manifest (healthy + degraded + missing).
            (dev_bronze / "tokyo-crypto-w35.coverage.json").write_text(
                json.dumps(
                    {
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-20261128T000000Z-w35",
                        "window": "w35",
                        "streams": [
                            {
                                "venue": "lighter",
                                "stream": "bbo_quotes",
                                "coverage_pct": 99.4,
                                "gap_count": 1,
                                "max_gap_ms": 1200,
                                "row_count": 123456,
                            },
                            {
                                "venue": "arcus",
                                "stream": "public_trades",
                                "coverage_pct": 96.8,
                                "gap_count": 4,
                                "max_gap_ms": 15000,
                                "row_count": 8200,
                            },
                            {
                                "venue": "entropy",
                                "stream": "funding_and_ctx",
                                "coverage_pct": 0.0,
                                "gap_count": 0,
                                "max_gap_ms": 0,
                                "row_count": 0,
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            # Standard `quant_lakehouse.py` Bronze capture manifest for w36.
            (dev_bronze / "tokyo-rwa-20261129T000000Z-w36.manifest.json").write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "artifact_kind": "bronze_public_capture",
                        "campaign_id": "tokyo-rwa-20261129T000000Z-w36",
                        "collector_region": "tokyo",
                        "split_role": "selection_dev",
                        "span_ms": TEN_HOUR_MS,
                        "max_gap_ms": 500,
                        "stream_record_counts": {
                            "lighter:core:lighter": 50000,
                            "lighter:core:lighter_trades": 1200,
                            "arcus:core:arcus_funding": 240,
                        },
                        "disconnect_counts": {"lighter": 1},
                    }
                ),
                encoding="utf-8",
            )

            summary = build_dev_coverage_summary(root)
            self.assertEqual(summary["scope"], "selection_dev_only")
            self.assertTrue(summary["sealed_holdout_excluded"])
            self.assertTrue(summary["generated_at"].endswith("Z"))

            by_key = {(r["window"], r["venue"], r["stream"]): r for r in summary["rows"]}
            self.assertEqual(
                by_key[("w35", "lighter", "bbo_quotes")],
                {
                    "window": "w35",
                    "venue": "lighter",
                    "stream": "bbo_quotes",
                    "coverage_pct": 99.4,
                    "gap_count": 1,
                    "max_gap_ms": 1200,
                    "row_count": 123456,
                    "status": "healthy",
                },
            )
            self.assertEqual(by_key[("w35", "arcus", "public_trades")]["status"], "degraded")
            self.assertEqual(by_key[("w35", "entropy", "funding_and_ctx")]["status"], "missing")
            self.assertEqual(by_key[("w36", "lighter", "bbo_quotes")]["status"], "missing")
            self.assertEqual(by_key[("w36", "lighter", "bbo_quotes")]["coverage_pct"], 0.0)
            self.assertEqual(by_key[("w36", "lighter", "bbo_quotes")]["gap_count"], 1)
            self.assertEqual(by_key[("w36", "lighter", "public_trades")]["row_count"], 1200)
            self.assertEqual(by_key[("w36", "arcus", "funding_and_ctx")]["row_count"], 240)

            # Filtering with allowed_windows keeps only w35.
            w35_only = build_dev_coverage_summary(root, allowed_windows=["w35"])
            self.assertEqual({r["window"] for r in w35_only["rows"]}, {"w35"})

            # CLI writes deterministic JSON output file and runs cleanly under `python3 -S`.
            out_file = root / "out" / "coverage.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-S",
                    str(SCRIPT_DIR / "lakehouse_coverage.py"),
                    "--lakehouse",
                    str(root),
                    "--output",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            written = json.loads(out_file.read_text(encoding="utf-8"))
            self.assertEqual(written["scope"], "selection_dev_only")
            self.assertEqual(len(written["rows"]), 6)

    def test_disconnect_only_bronze_cannot_claim_quote_coverage(self) -> None:
        from quant_lakehouse import seal_bronze_capture

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            capture = root / "synthetic.ndjson"
            with capture.open("w", encoding="utf-8") as f:
                for source, event, offset in (
                    ("hyperliquid", "connected", 0),
                    ("hyperliquid", "disconnect", 50),
                    ("collector", "end", 36_300_001),
                ):
                    ms = 1_800_000_000_000 + offset
                    row = dict(source=source, event=event, received_at_ms=ms, available_at_ms=ms)
                    f.write(json.dumps(row) + "\n")
            dev = root / "selection_dev"
            dev.mkdir()
            manifest = seal_bronze_capture(
                capture,
                campaign_id="synthetic-stale",
                collector_region="local",
                split_role="selection_dev",
                manifest_out=dev / "stale.json",
            )
            self.assertGreater(manifest["span_ms"], TEN_HOUR_MS)
            (result,) = build_dev_coverage_summary(root)["rows"]
            self.assertEqual(result["stream"], "bbo_quotes")
            self.assertEqual(result["row_count"], 2)  # Raw records include connect and disconnect.
            self.assertEqual(result["gap_count"], 1)
            self.assertEqual(result["coverage_pct"], 0.0)
            self.assertEqual(result["status"], "missing")

    def test_only_measured_per_stream_evidence_can_be_healthy(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dev = root / "selection_dev"
            dev.mkdir()
            # Good global metrics must not substitute for missing stream observations.
            common = dict(
                split_role="selection_dev",
                window="w35",
                span_ms=TEN_HOUR_MS,
                last_available_ms=TEN_HOUR_MS,
                coverage_pct=100,
                gap_count=2,
                max_gap_ms=50,
                venue="lighter",
            )
            measured = dict(rows=90, coverage_pct=99.5, gap_count=1, max_gap_ms=500, status="healthy")
            for fmt in ("streams", "tables"):
                for patch, expected in (
                    ({}, "healthy"),
                    (dict(rows=0), "missing"),
                    (dict(messages=0), "missing"),
                    (dict(coverage_pct=None), "missing"),
                    (dict(coverage_pct=101), "missing"),
                    (dict(coverage_pct=98.999), "degraded"),
                    (dict(coverage_pct=0), "missing"),
                    (dict(gap_count=None), "missing"),
                    (dict(gap_count=0, max_gap_ms=0), "healthy"),
                    (dict(max_gap_ms=None), "missing"),
                    (dict(max_gap_ms=-1), "missing"),
                    (dict(max_gap_ms=0), "missing"),
                    (dict(max_gap_ms=60_000), "healthy"),
                    (dict(max_gap_ms=60_001), "degraded"),
                    (dict(unrecovered_disconnects=1), "missing"),
                    (dict(last_available_ms=TEN_HOUR_MS - 90_000), "degraded"),
                    (dict(status="degraded"), "degraded"),
                    (dict(status="missing"), "missing"),
                ):
                    with self.subTest(fmt=fmt, patch=patch):
                        item = {k: v for k, v in (measured | patch).items() if v is not None}
                        content = (
                            [dict(venue="lighter", stream="bbo_quotes", **item)]
                            if fmt == "streams"
                            else {"bbo_quotes": item}
                        )
                        (dev / "stream.json").write_text(json.dumps({**common, fmt: content}), encoding="utf-8")
                        (record,) = build_dev_coverage_summary(root)["rows"]
                        self.assertEqual(record["status"], expected)
                        if "last_available_ms" in item:
                            self.assertEqual(record["max_gap_ms"], 90_000)
                        for key in ("gap_count", "max_gap_ms"):
                            if key not in item:
                                self.assertEqual(record[key], common[key])
                        if "coverage_pct" not in item or not item["rows"] or item.get("messages") == 0:
                            self.assertEqual(record["coverage_pct"], 0.0)

            # A count-only source cannot be upgraded by another manifest for that key.
            (dev / "raw.json").write_text(
                json.dumps(dict(common, stream_record_counts={"lighter:core:lighter": 200})), encoding="utf-8"
            )
            (dev / "stream.json").write_text(
                json.dumps(dict(common, tables={"bbo_quotes": measured})), encoding="utf-8"
            )
            (merged,) = build_dev_coverage_summary(root)["rows"]
            self.assertEqual((merged["status"], merged["coverage_pct"], merged["row_count"]), ("missing", 0.0, 290))

    def test_security_planted_holdout_sealed_and_w41_manifests_are_never_read_or_emitted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dev_dir = root / "10_bronze_raw" / "tokyo_selection_dev"
            dev_dir.mkdir(parents=True)

            # Valid selection_dev manifest.
            (dev_dir / "tokyo-crypto-w35.manifest.json").write_text(
                json.dumps(
                    {
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-w35",
                        "streams": [
                            {
                                "venue": "lighter",
                                "stream": "bbo_quotes",
                                "coverage_pct": 99.9,
                                "gap_count": 0,
                                "max_gap_ms": 200,
                                "row_count": 10000,
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )

            # Planted forbidden directories/files outside and inside tokyo_selection_dev.
            planted_paths = [
                root / "10_bronze_raw" / "holdout_vault" / "tokyo-crypto-w41.manifest.json",
                root / "10_bronze_raw" / "tokyo_holdout_vault" / "manifest.json",
                root / "10_bronze_raw" / "sealed_holdout" / "w42.manifest.json",
                root / "sealed_holdout" / "w43.json",
                root / "holdout_vault" / "w44.json",
                dev_dir / "tokyo-crypto-w41.manifest.json",
                dev_dir / "tokyo_w42_rwa.manifest.json",
                dev_dir / "sealed_subdir" / "w35.manifest.json",
            ]
            for path in planted_paths:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(
                    json.dumps(
                        {
                            "split_role": "selection_dev",
                            "campaign_id": "tokyo-crypto-w41",
                            "window": "w41",
                            "streams": [
                                {
                                    "venue": "lighter",
                                    "stream": "bbo_quotes",
                                    "coverage_pct": 100.0,
                                    "gap_count": 0,
                                    "max_gap_ms": 0,
                                    "row_count": 999999,
                                }
                            ],
                        }
                    ),
                    encoding="utf-8",
                )

            # Plant a symlink inside tokyo_selection_dev pointing to a forbidden file.
            symlink_trap = dev_dir / "benign_name_link.json"
            symlink_trap.symlink_to(planted_paths[0])

            # Plant neutrally named JSONs inside selection_dev whose JSON body declares holdout_vault or w43/w_41.
            (dev_dir / "neutral_manifest_role.json").write_text(
                json.dumps(
                    {
                        "split_role": "holdout_vault",
                        "campaign_id": "tokyo-crypto-w35",
                        "streams": [
                            {
                                "venue": "arcus",
                                "stream": "bbo_quotes",
                                "coverage_pct": 99.9,
                                "gap_count": 0,
                                "max_gap_ms": 100,
                                "row_count": 5000,
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            (dev_dir / "neutral_manifest_body.json").write_text(
                json.dumps(
                    {
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-window-43",
                        "streams": [
                            {
                                "venue": "arcus",
                                "stream": "bbo_quotes",
                                "coverage_pct": 99.9,
                                "gap_count": 0,
                                "max_gap_ms": 100,
                                "row_count": 5000,
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            (dev_dir / "neutral_manifest_sep_row.json").write_text(
                json.dumps(
                    {
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-w35",
                        "streams": [
                            {
                                "window": "w_41",
                                "venue": "arcus",
                                "stream": "bbo_quotes",
                                "coverage_pct": 99.9,
                                "gap_count": 0,
                                "max_gap_ms": 100,
                                "row_count": 5000,
                            },
                            {
                                "window": "w35",
                                "venue": "hold_out_venue",
                                "stream": "bbo_quotes",
                                "coverage_pct": 99.9,
                                "gap_count": 0,
                                "max_gap_ms": 100,
                                "row_count": 5000,
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            opened_paths: list[str] = []
            real_open = os.open

            def spy_open(path: object, flags: int, *args: object, **kwargs: object) -> int:
                opened_paths.append(os.fspath(path))  # type: ignore[arg-type]
                return real_open(path, flags, *args, **kwargs)  # type: ignore[arg-type]

            with mock.patch("lakehouse_coverage.os.open", side_effect=spy_open):
                summary = build_dev_coverage_summary(root)

            # Prove ZERO planted holdout/sealed/vault/w41-w46 or symlink paths were ever opened!
            for opened in opened_paths:
                opened_str = str(opened)
                self.assertFalse(
                    is_forbidden_scope_text(opened_str),
                    msg=f"Forbidden path was opened: {opened_str}",
                )
                self.assertNotEqual(Path(opened_str).name, symlink_trap.name)

            # Prove ONLY the legitimate w35 selection_dev row was emitted.
            self.assertEqual(len(summary["rows"]), 1)
            self.assertEqual(summary["rows"][0]["window"], "w35")
            self.assertEqual(summary["rows"][0]["venue"], "lighter")

            # Orbit P0-1: ancestor symlink into sealed holdout, direct forbidden root,
            # and camelCase / dot / whitespace / zero-padded tokens must ALL fail closed.
            sealed_root = root / "sealed_holdout_vault" / "w41_mirror"
            sealed_dev = sealed_root / "selection_dev"
            sealed_dev.mkdir(parents=True)
            (sealed_dev / "m.json").write_text(
                (dev_dir / "tokyo-crypto-w35.manifest.json").read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            self.assertEqual(build_dev_coverage_summary(sealed_root)["rows"], [])
            benign_link = root / "benign_mount"
            benign_link.symlink_to(root / "sealed_holdout_vault", target_is_directory=True)
            self.assertEqual(build_dev_coverage_summary(benign_link / "w41_mirror")["rows"], [])
            for obfuscated in (
                "w.41",
                "window.41",
                "window 41",
                "hold.out",
                "hold out",
                "w041",
                "window_041",
                "tokyoW41",
                "cryptoW42",
                "rwaWindow43",
            ):
                self.assertTrue(is_forbidden_scope_text(obfuscated), msg=f"missed {obfuscated}")

            # Orbit P2-1: duplicate merge preserves worst explicit status and Format B
            # does not double-count venue-level disconnect fallbacks across sub-streams.
            p2_root = root / "p2_checks"
            p2_dev = p2_root / "selection_dev"
            p2_dev.mkdir(parents=True)
            for idx in (1, 2):
                (p2_dev / f"dup_{idx}.json").write_text(
                    json.dumps(
                        {
                            "split_role": "selection_dev",
                            "window": "w35",
                            "streams": [
                                {
                                    "venue": "lighter",
                                    "stream": "bbo_quotes",
                                    "coverage_pct": 99.8,
                                    "gap_count": 0,
                                    "max_gap_ms": 100,
                                    "row_count": 5000,
                                    "status": "degraded",
                                }
                            ],
                        }
                    ),
                    encoding="utf-8",
                )
            (p2_dev / "fmt_b_w38.json").write_text(
                json.dumps(
                    {
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-w38",
                        "span_ms": TEN_HOUR_MS,
                        "stream_record_counts": {
                            "lighter:core:bbo_a": 1000,
                            "lighter:core:bbo_b": 2000,
                        },
                        "disconnect_counts": {"lighter": 3},
                    }
                ),
                encoding="utf-8",
            )
            p2_sum = build_dev_coverage_summary(p2_root)
            p2_by_key = {(r["window"], r["venue"], r["stream"]): r for r in p2_sum["rows"]}
            self.assertEqual(p2_by_key[("w35", "lighter", "bbo_quotes")]["status"], "degraded")
            self.assertEqual(p2_by_key[("w38", "lighter", "bbo_quotes")]["gap_count"], 3)

            # Requesting a forbidden window in allowed_windows fails closed!
            for bad_win in ("w41", "W42", "w_41", "window-43", "w46", "holdout_vault", "hold_out", "sealed_holdout"):
                with self.assertRaises(ValueError):
                    build_dev_coverage_summary(root, allowed_windows=[bad_win])
            self.assertEqual(
                coverage_main(["--lakehouse", str(root), "--allowed-windows", "w41"]),
                2,
            )

    def test_silver_manifest_and_conservative_duplicate_merge(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            silver_dir = root / "20_silver_normalized" / "tokyo_selection_dev"
            silver_dir.mkdir(parents=True)
            (silver_dir / "silver_w37.json").write_text(
                json.dumps(
                    {
                        "artifact_kind": "silver_normalized_staging",
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-w37",
                        "venue": "lighter",
                        "span_ms": TEN_HOUR_MS,
                        "tables": {
                            "bbo_quotes": {"rows": 25000, "coverage_pct": 99.6, "max_gap_ms": 800, "gap_count": 1},
                            "public_trades": {"rows": 500, "coverage_pct": 97.5, "max_gap_ms": 5000, "gap_count": 2},
                        },
                    }
                ),
                encoding="utf-8",
            )
            (silver_dir / "silver_w37_part2.json").write_text(
                json.dumps(
                    {
                        "artifact_kind": "silver_normalized_staging",
                        "split_role": "selection_dev",
                        "campaign_id": "tokyo-crypto-w37",
                        "venue": "lighter",
                        "span_ms": TEN_HOUR_MS,
                        "tables": {
                            "bbo_quotes": {"rows": 15000, "coverage_pct": 99.2, "max_gap_ms": 1500, "gap_count": 2},
                        },
                    }
                ),
                encoding="utf-8",
            )
            summary = build_dev_coverage_summary(root)
            by_key = {(r["window"], r["venue"], r["stream"]): r for r in summary["rows"]}
            self.assertEqual(by_key[("w37", "lighter", "bbo_quotes")]["row_count"], 40000)
            self.assertEqual(by_key[("w37", "lighter", "bbo_quotes")]["gap_count"], 3)
            self.assertEqual(by_key[("w37", "lighter", "bbo_quotes")]["max_gap_ms"], 1500)
            self.assertEqual(by_key[("w37", "lighter", "bbo_quotes")]["coverage_pct"], 99.2)
            self.assertEqual(by_key[("w37", "lighter", "bbo_quotes")]["status"], "healthy")
            self.assertEqual(by_key[("w37", "lighter", "public_trades")]["status"], "degraded")


if __name__ == "__main__":
    unittest.main()
