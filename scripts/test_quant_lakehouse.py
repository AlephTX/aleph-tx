import gzip
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from archive_public_capture import ingest, records
from quant_lakehouse import (
    WithheldBookScope,
    ZeroSizeTradeScope,
    audit_same_ms_bbo_collisions,
    build_duckdb_lakehouse,
    bundle_directory_tar,
    create_catalog_snapshot,
    deterministic_bbo_bucket_sql,
    evict_local_capture,
    generate_duckdb_sql,
    normalize_capture,
    repair_window_lakehouse,
    seal_bronze_capture,
    seal_bronze_segment_chain,
    unpack_bundle_tar,
    verify_catalog_snapshot,
)


def _read_gz_ndjson(path: Path) -> list[dict]:
    with gzip.open(path, "rt", encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


class QuantLakehouseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.t0 = 1_800_000_000_000
        self.origin_ns = self.t0 * 1_000_000 - 50_000_000
        self.run_id = "a1b2c3d4e5f60718293a4b5c6d7e8f90"

    def _timed_row(
        self,
        seq: int,
        source: str,
        event: str,
        offset_ms: int,
        *,
        avail_sub_ns: int = 250_000,
        epoch: int = 1,
        market: str | None = None,
        payload: dict | None = None,
        request_sent_at_ms: int | None = None,
    ) -> dict:
        recv_ms = self.t0 + offset_ms
        avail_ms = recv_ms + 1
        recv_wall_ns = recv_ms * 1_000_000 + 100_000
        avail_wall_ns = avail_ms * 1_000_000 + avail_sub_ns
        row = {
            "source": source,
            "event": event,
            "received_at_ms": recv_ms,
            "available_at_ms": avail_ms,
            "capture_timing": {
                "run_id": self.run_id,
                "sequence": seq,
                "connection_epoch": 0 if source == "collector" else epoch,
                "receipt_wall_ns": recv_wall_ns,
                "receipt_monotonic_ns": recv_wall_ns - self.origin_ns,
                "available_wall_ns": avail_wall_ns,
                "available_monotonic_ns": avail_wall_ns - self.origin_ns,
            },
        }
        if market is not None:
            row["market"] = market
        if payload is not None:
            row["payload"] = payload
        if request_sent_at_ms is not None:
            row["request_sent_at_ms"] = request_sent_at_ms
        return row

    def _write_gz_capture(self, name: str, rows: list[dict]) -> Path:
        out = self.root / name
        with gzip.open(out, "wt", encoding="utf-8", compresslevel=3) as handle:
            for item in rows:
                handle.write(json.dumps(item, separators=(",", ":")) + "\n")
        return out

    def test_lighter_clock_probe_preserves_archive_and_primary_book_continuity(self) -> None:
        row = self._timed_row

        def book(offset, nonce, begin_nonce):
            return {
                "type": "subscribed/order_book" if begin_nonce == 0 else "update/order_book",
                "channel": "order_book:0",
                "timestamp": self.t0 + offset,
                "order_book": {
                    "nonce": nonce,
                    "begin_nonce": begin_nonce,
                    "last_updated_at": (self.t0 + offset) * 1000,
                    "bids": [{"price": "1999.90", "size": "4"}],
                    "asks": [{"price": "2000.10", "size": "5"}],
                },
            }

        probe = {"type": "subscribed/market_stats", "channel": "market_stats:0",
                 "timestamp": self.t0 + 10, "market_stats": {"market_id": 0}}
        rows = [
            row(1, "lighter", "connected", 0),
            row(2, "lighter", "message", 10, payload=book(10, 10, 0)),
            row(3, "lighter", "clock_probe", 20, payload=probe, request_sent_at_ms=self.t0 + 18),
            row(4, "lighter", "clock_probe", 40, epoch=2, payload=probe),
            row(5, "lighter", "message", 60, payload=book(60, 11, 10)),
            row(6, "collector", "end", 70),
        ]
        source = self._write_gz_capture("clock-probe.ndjson.gz", rows)
        metadata = {"campaign_id": "clock-probe", "collector_region": "tokyo"}
        bronze = seal_bronze_capture(source, split_role="selection_dev", **metadata)
        self.assertEqual(bronze["records"], 6)
        archive = self.root / "archive"
        self.assertEqual(ingest(source, archive)["records"], 6)
        with gzip.open(source, "rb") as stream:
            self.assertEqual(b"".join(records(archive)), stream.read())
        silver = self.root / "silver"
        tables = normalize_capture(archive, silver, precise_times=True, **metadata)["tables"]
        self.assertEqual([tables[name]["rows"] for name in (
            "bbo_quotes", "public_trades", "funding_and_ctx", "feed_lifecycle")], [2, 0, 0, 4])
        lifecycle = _read_gz_ndjson(silver / "feed_lifecycle.ndjson.gz")
        probes = [item for item in lifecycle if item["event"] == "clock_probe"]
        self.assertEqual([(item["connection_epoch"], item["request_sent_at_ms"]) for item in probes],
                         [(1, self.t0 + 18), (2, None)])

        for label, replacement, error in (
            ("wrong-source", dict(rows[3], source="binance"), "unexpected clock probe source"),
            ("missing-payload", {k: v for k, v in rows[3].items() if k != "payload"}, "missing clock probe payload"),
            ("future-send", dict(rows[3], request_sent_at_ms=self.t0 + 41), "invalid clock probe request bracket"),
        ):
            with self.subTest(label=label):
                bad = self._write_gz_capture(f"{label}.ndjson.gz", [*rows[:3], replacement, *rows[4:]])
                with self.assertRaisesRegex(ValueError, error):
                    seal_bronze_capture(bad, split_role="selection_dev", **metadata)
                with self.assertRaisesRegex(ValueError, error):
                    ingest(bad, self.root / f"archive-{label}")
                with self.assertRaisesRegex(ValueError, error):
                    normalize_capture(bad, self.root / f"silver-{label}", precise_times=True, **metadata)

        for label, first_epoch, last_epoch, index in (
            ("primary-regression", 2, 1, (1, 4)),
            ("probe-regression", 2, 1, (2, 3)),
        ):
            with self.subTest(label=label):
                bad_rows = [dict(item, capture_timing=dict(item["capture_timing"])) for item in rows]
                first, last = index
                bad_rows[first]["capture_timing"]["connection_epoch"] = first_epoch
                bad_rows[last]["capture_timing"]["connection_epoch"] = last_epoch
                bad = self._write_gz_capture(f"{label}.ndjson.gz", bad_rows)
                with self.assertRaisesRegex(ValueError, "epoch or clock continuity failed"):
                    seal_bronze_capture(bad, split_role="selection_dev", **metadata)
                with self.assertRaisesRegex(ValueError, "epoch or clock continuity failed"):
                    normalize_capture(bad, self.root / f"silver-{label}", precise_times=True, **metadata)

    def test_lighter_source_time_regression_retires_depth_until_next_snapshot(self) -> None:
        def book(source, seq, nonce, begin, elapsed_us):
            return self._timed_row(seq, source, "message", seq * 10, payload={
                "type": "update/order_book" if begin else "subscribed/order_book",
                "channel": "order_book:0",
                "timestamp": self.t0 + seq * 10,
                "order_book": {
                    "nonce": nonce, "begin_nonce": begin,
                    "last_updated_at": self.t0 * 1_000 + elapsed_us,
                    "bids": [{"price": "100", "size": str(nonce)}],
                    "asks": [] if begin else [{"price": "101", "size": "1"}],
                },
            })

        for source in ("lighter", "lighter_robinhood"):
            for second_us in (900, 1_100, 1_899, 1_900, 1_910):
                with self.subTest(source=source, second_us=second_us):
                    capture = self._write_gz_capture("depth.ndjson.gz", [
                        book(source, 1, 100, 0, 1_900),
                        book(source, 2, 101, 100, second_us),
                        book(source, 3, 102, 101, 2_000),
                        book(source, 4, 200, 0, 3_000),
                        self._timed_row(5, "collector", "end", 50),
                    ])
                    stage = self.root / f"{source}-{second_us}"
                    normalize_capture(capture, stage, campaign_id="depth-us", collector_region="local",
                                      precise_times=True)
                    quotes = _read_gz_ndjson(stage / "bbo_quotes.ndjson.gz")
                    events = _read_gz_ndjson(stage / "feed_lifecycle.ndjson.gz")
                    regressed = second_us < 1_900
                    expected = [100, 200] if regressed else [100, 101, 102, 200]
                    self.assertEqual([q["venue_seq"] for q in quotes], expected)
                    self.assertEqual(sum(e["event"] == "sequence_gap" for e in events), int(regressed))
                    self.assertEqual(quotes[0]["raw_source_time"], self.t0 * 1_000 + 1_900)
                    self.assertEqual(quotes[0]["source_time_ms"], self.t0 + 1)

    def test_arcus_funding_epoch_isolated_from_arcus_ws_and_normalizes_identically(self) -> None:
        ctx_payload = {
            "channel": "funding_and_ctx",
            "type": "message",
            "id": "BTC-USD",
            "contents": {
                "ctxKind": "market_ctx",
                "marketDisplayName": "BTC-USD",
                "oraclePrice": "95000.5",
                "markPrice": "95010.0",
                "fundingRate": "0.00015",
            },
        }
        ws_bbo = {
            "channel": "bbo",
            "type": "channel_data",
            "id": "BTC-USD",
            "contents": {"timestamp": self.t0, "bidPrice": "95000", "bidSize": "1.0", "askPrice": "95002", "askSize": "1.0"},
        }
        rows = [
            self._timed_row(1, "arcus", "message", 10, payload=ws_bbo, market="BTC-USD"),
            self._timed_row(2, "arcus_funding", "disconnect", 20, epoch=2),
            self._timed_row(3, "arcus", "message", 30, payload=ws_bbo, market="BTC-USD", epoch=1),
            self._timed_row(
                4,
                "arcus_funding",
                "message",
                40,
                payload=ctx_payload,
                market="BTC-USD",
                request_sent_at_ms=self.t0 + 35,
                epoch=3,
            ),
            self._timed_row(5, "collector", "end", 50),
        ]
        for epoch in (1, 2):
            old = [dict(row, capture_timing=dict(row["capture_timing"])) for row in rows]
            old[3]["capture_timing"]["connection_epoch"] = epoch
            old_cap = self._write_gz_capture(f"funding-old-epoch-{epoch}.ndjson.gz", old)
            with self.assertRaisesRegex(ValueError, "epoch or clock continuity failed"):
                seal_bronze_capture(old_cap, split_role="selection_dev", campaign_id="fixture", collector_region="tokyo")
            with self.assertRaisesRegex(ValueError, "epoch or clock continuity failed"):
                normalize_capture(old_cap, self.root / f"old-funding-{epoch}", precise_times=True,
                                  campaign_id="fixture", collector_region="tokyo")
        cap = self._write_gz_capture("arcus-funding-isolated.ndjson.gz", rows)
        meta = dict(campaign_id="arcus-isolation", collector_region="tokyo")
        sealed = seal_bronze_capture(cap, split_role="selection_dev", **meta)
        self.assertEqual(sealed["precise_timing_records"], 5)
        stage = self.root / "silver-arcus-funding"
        manifest = normalize_capture(cap, stage, precise_times=True, **meta)
        self.assertEqual(manifest["tables"]["funding_and_ctx"]["rows"], 1)
        fnd_rows = [json.loads(line) for line in gzip.open(stage / manifest["tables"]["funding_and_ctx"]["file"], "rt")]
        self.assertEqual(fnd_rows[0]["raw_source"], "arcus_funding")
        self.assertEqual(fnd_rows[0]["venue"], "arcus")
        self.assertEqual(fnd_rows[0]["market"], "BTC-USD")

        # Multiplexed sources (hyperliquid, hyperliquid_funding, arcus_trades) also require epoch >= 2
        # after disconnect, whereas per-market binance keeps BTCUSDT disconnects isolated from ETHUSDT.
        from scripts.capture_timing import ClockAudit

        for src, mkt in (
            ("hyperliquid_funding", "ETH"),
            ("hyperliquid", "ETH"),
            ("arcus_trades", "NVDA-USD"),
        ):
            good = ClockAudit()
            good.observe(self._timed_row(1, src, "disconnect", 10, epoch=1))
            good.observe(self._timed_row(2, src, "message", 20, market=mkt, epoch=2))
            stale = ClockAudit()
            stale.observe(self._timed_row(1, src, "disconnect", 10, epoch=1))
            with self.assertRaisesRegex(ValueError, "epoch or clock continuity failed"):
                stale.observe(self._timed_row(2, src, "message", 20, market=mkt, epoch=1))

        per_market = ClockAudit()
        per_market.observe(self._timed_row(1, "binance", "disconnect", 10, market="BTCUSDT", epoch=1))
        per_market.observe(self._timed_row(2, "binance", "message", 20, market="ETHUSDT", epoch=1))
        self.assertAlmostEqual(fnd_rows[0]["funding_rate_bps_f64"], 1.5)

    def test_bronze_and_silver_enforce_legacy_receipt_order(self) -> None:
        metadata = dict(campaign_id="receipt-test", collector_region="local")
        row = {"source": "binance", "event": "connected", "received_at_ms": self.t0}
        end = {"source": "collector", "event": "end", "available_at_ms": self.t0 + 1, "received_at_ms": self.t0 + 1}
        early = self._write_gz_capture("early.ndjson.gz", [{**row, "available_at_ms": self.t0 - 1}, end])
        equal = self._write_gz_capture("equal.ndjson.gz", [{**row, "available_at_ms": self.t0}, end])
        with self.assertRaises(ValueError):
            seal_bronze_capture(early, split_role="selection_dev", **metadata)
        self.assertEqual(seal_bronze_capture(equal, split_role="selection_dev", **metadata)["records"], 2)
        for precise in (False, True):
            with self.subTest(precise=precise):
                stage = self.root / f"early-{precise}"
                with self.assertRaises(ValueError):
                    normalize_capture(early, stage, precise_times=precise, **metadata)
                self.assertFalse((stage / "silver_manifest.json").exists())
                stage = self.root / f"equal-{precise}"
                normalize_capture(equal, stage, precise_times=precise, **metadata)
                observed = _read_gz_ndjson(stage / "feed_lifecycle.ndjson.gz")[0]
                self.assertEqual(observed["received_at_ms"], observed["available_at_ms"])

    def test_duckdb_rejects_incomplete_or_misbound_table_manifest_before_output(self) -> None:
        capture = self._write_gz_capture("public.ndjson.gz", [self._timed_row(1, "collector", "end", 10)])
        stage = self.root / "silver"
        manifest = normalize_capture(capture, stage, campaign_id="example-integrity", collector_region="tokyo")
        tables = manifest["tables"]
        trades = tables["public_trades"]
        invalid = {
            "missing": {name: info for name, info in tables.items() if name != "public_trades"},
            "extra": {**tables, "other": trades},
            "wrong-file": {**tables, "public_trades": tables["bbo_quotes"]},
            "boolean-rows": {**tables, "public_trades": {**trades, "rows": False}},
            "negative-rows": {**tables, "public_trades": {**trades, "rows": -1}},
        }
        for case, invalid_tables in invalid.items():
            with self.subTest(case=case):
                (stage / "silver_manifest.json").write_text(json.dumps({**manifest, "tables": invalid_tables}))
                destination = self.root / case
                with self.assertRaises(ValueError):
                    build_duckdb_lakehouse(stage, destination / "parquet", destination / "lake.duckdb")
                self.assertFalse(destination.exists())
        (stage / "silver_manifest.json").write_text(json.dumps({**manifest, "artifact_kind": "unknown"}))
        destination = self.root / "unknown-kind"
        with self.assertRaisesRegex(ValueError, "unknown Silver staging artifact kind"):
            build_duckdb_lakehouse(stage, destination / "parquet", destination / "lake.duckdb")
        self.assertFalse(destination.exists())

    def test_duckdb_checks_digest_of_zero_row_table_before_writing(self) -> None:
        capture = self._write_gz_capture("public-empty.ndjson.gz", [self._timed_row(1, "collector", "end", 10)])
        stage = self.root / "silver"
        manifest = normalize_capture(capture, stage, campaign_id="example-integrity", collector_region="tokyo")
        table = manifest["tables"]["public_trades"]
        self.assertEqual(table["rows"], 0)
        path = stage / table["file"]
        # Alter the gzip timestamp. The uncompressed data and byte length still match.
        contents = bytearray(path.read_bytes())
        contents[4] ^= 1
        path.write_bytes(contents)

        destination = self.root / "catalog"
        with self.assertRaisesRegex(ValueError, "public_trades failed hash check"):
            build_duckdb_lakehouse(stage, destination / "parquet", destination / "lake.duckdb")
        self.assertFalse(destination.exists())

    def test_arcus_projection_keeps_unaffected_market_sequence_and_strict_default(self) -> None:
        def event(seq, market, trade_timestamp=None):
            payload = {"id": market, "channel": "trades"}
            if trade_timestamp is not None:
                payload["contents"] = [{"marketDisplayName": market, "tradeId": "1",
                                        "timestamp": trade_timestamp, "price": "10", "size": "2", "side": "BUY"}]
            return self._timed_row(seq + 1, "arcus_trades", "subscribed" if trade_timestamp is None else "message",
                                   seq + 10, market=market, payload=payload)

        source_us = self.t0 * 1000
        rows = [event(0, "SPY-USD"), event(1, "QQQ-USD"), event(2, "SPY-USD", source_us),
                event(3, "SPY-USD", source_us + 13), event(4, "QQQ-USD", source_us + 5),
                self._timed_row(6, "arcus", "subscribed", 17, market="SPY-USD"),
                self._timed_row(7, "collector", "end", 20)]
        capture = self._write_gz_capture("public-projection.ndjson.gz", rows)
        args = dict(campaign_id="example-projection", collector_region="tokyo", precise_times=True)
        with self.assertRaisesRegex(ValueError, "conflicting duplicate Arcus trade"):
            normalize_capture(capture, self.root / "strict", **args)
        with self.assertRaisesRegex(ValueError, "conflicting duplicate Arcus trade"):
            normalize_capture(capture, self.root / "other-market",
                              withheld_arcus_trade_markets=frozenset({"QQQ-USD"}), **args)
        dest = self.root / "partial"
        result = normalize_capture(capture, dest, withheld_arcus_trade_markets=frozenset({"SPY-USD"}), **args)
        self.assertEqual(result["artifact_kind"], "silver_partial_market_projection")
        self.assertEqual(result["withheld_arcus_trade_messages"], {"SPY-USD": 3})
        trades = _read_gz_ndjson(dest / "public_trades.ndjson.gz")
        self.assertEqual([(t["market"], t["sequence"], t["transaction_time_us"]) for t in trades],
                         [("QQQ-USD", 4, source_us + 5)])
        lifecycle = _read_gz_ndjson(dest / "feed_lifecycle.ndjson.gz")
        self.assertFalse(any(r["market"] == "SPY-USD" and r["raw_source"] == "arcus_trades"
                             and r["event"] == "subscribed" for r in lifecycle))
        db = self.root / "isolated" / "lake.duckdb"
        parquet = db.parent / "parquet"
        with self.assertRaisesRegex(ValueError, "--allow-partial-projection"):
            build_duckdb_lakehouse(dest, parquet, db)
        self.assertFalse(db.parent.exists())
        receipt = build_duckdb_lakehouse(dest, parquet, db, allow_partial_projection=True)
        self.assertEqual(receipt["withheld_arcus_trade_messages"], {"SPY-USD": 3})
        self.assertEqual(receipt["artifact_kind"], "silver_partial_market_projection")
        if receipt["engine"] == "python_duckdb":
            import duckdb

            with duckdb.connect(str(db), read_only=True) as conn:
                subscriptions = dict(conn.execute(
                    "SELECT market, arcus_trade_subscriptions FROM v_stream_health WHERE venue = 'arcus'"
                ).fetchall())
                self.assertEqual(subscriptions, {"QQQ-USD": 1, "SPY-USD": 0})
        rows[0]["market"] = "QQQ-USD"
        ambiguous = self._write_gz_capture("ambiguous-projection.ndjson.gz", rows)
        with self.assertRaisesRegex(ValueError, "ambiguous Arcus market"):
            normalize_capture(ambiguous, self.root / "ambiguous",
                              withheld_arcus_trade_markets=frozenset({"SPY-USD"}), **args)

    def test_withhold_lighter_book_preserves_other_books_and_checks_exact_count(self) -> None:
        def book(seq, source, market, nonce):
            return self._timed_row(seq, source, "message", seq * 10, request_sent_at_ms=self.t0, payload={
                "type": "subscribed/order_book", "channel": f"order_book:{market}",
                "order_book": {"nonce": nonce, "last_updated_at": self.t0 * 1000,
                               "bids": [{"price": "10", "size": "2"}], "asks": [{"price": "11", "size": "1"}]},
            })

        capture = self._write_gz_capture("public-books.ndjson.gz", [
            book(1, "lighter", 139, 0), book(2, "lighter", 139, 7),
            book(3, "lighter_robinhood", 139, 8), book(4, "lighter", 26, 10),
            self._timed_row(5, "collector", "end", 60),
        ])
        args = dict(campaign_id="book-review", collector_region="tokyo", precise_times=True)
        for i, rule in enumerate((None, WithheldBookScope("lighter_robinhood", "139", 1),
                                  WithheldBookScope("lighter", "26", 1))):
            with self.assertRaisesRegex(ValueError, "nonce must be positive"):
                normalize_capture(capture, self.root / f"strict-{i}", withheld_book=rule, **args)
        stage = self.root / "partial"
        with self.assertRaisesRegex(ValueError, "count differs"):
            normalize_capture(capture, stage, withheld_book=WithheldBookScope("lighter", "139", 2), **args)
        self.assertFalse(stage.exists())
        result = normalize_capture(capture, stage, withheld_book=WithheldBookScope("lighter", "139", 1), **args)
        scope = {"source": "lighter", "market": "139", "invalid_nonces": 1, "snapshots": 2, "updates": 0}
        self.assertEqual(result["withheld_lighter_book"], scope)
        for table in ("bbo_quotes", "feed_lifecycle"):
            rows = _read_gz_ndjson(stage / f"{table}.ndjson.gz")
            self.assertEqual([(r["raw_source"], r["market"], r["sequence"]) for r in rows
                              if r["raw_source"] != "collector"], [("lighter_robinhood", "139", 2), ("lighter", "26", 3)])
        dest = self.root / "isolated"
        with self.assertRaisesRegex(ValueError, "--allow-partial-projection"):
            build_duckdb_lakehouse(stage, dest / "parquet", dest / "lake.duckdb")
        self.assertFalse(dest.exists())
        checked = build_duckdb_lakehouse(stage, dest / "parquet", dest / "lake.duckdb", allow_partial_projection=True)
        self.assertEqual(checked["withheld_lighter_book"], scope)
        result["withheld_lighter_book"]["updates"] = -1
        (stage / "silver_manifest.json").write_text(json.dumps(result))
        with self.assertRaisesRegex(ValueError, "invalid partial Silver book counts"):
            build_duckdb_lakehouse(stage, dest / "parquet", dest / "new.duckdb", allow_partial_projection=True)

    def _lighter_trade_message(self, seq, market, trades=(), *, source="lighter_robinhood_trades",
                               kind="update/trade"):
        return self._timed_row(seq, source, "message", seq * 10, payload={
            "type": kind,
            "channel": f"trade:{market}",
            "trades": [
                {"trade_id": tid, "market_id": market, "timestamp": self.t0, "price": price,
                 "size": size, "is_maker_ask": True}
                for tid, price, size in trades
            ],
        })

    def test_book_scope_retains_same_market_trades_and_funding_through_cli(self) -> None:
        source, market = "lighter", 139
        payload = {"type": "subscribed/order_book", "channel": "order_book/139",
                   "order_book": {"nonce": 0, "last_updated_at": 0, "asks": [], "bids": []}}
        rows = [self._timed_row(1, source, "message", 10, payload=payload),
                self._lighter_trade_message(2, market, source="lighter_trades", kind="subscribed/trade"),
                self._lighter_trade_message(3, market, [("1", "100", "2")], source="lighter_trades"),
                self._timed_row(4, source, "message", 40, payload={
                    "type": "update/market_stats", "channel": "market_stats:139",
                    "market_stats": {"index_price": "100", "mark_price": "101", "current_funding_rate": "0.0012"},
                }),
                self._timed_row(5, "collector", "end", 50)]
        capture = self._write_gz_capture("public-scope.ndjson.gz", rows)
        stage = self.root / "isolated"
        subprocess.run([sys.executable, str(Path(__file__).with_name("quant_lakehouse.py")), "normalize",
                        str(capture), "--output-dir", str(stage), "--campaign-id", "book-scope-cli",
                        "--collector-region", "tokyo", "--precise-times", "--withhold-lighter-book",
                        source, str(market), "1"], check=True, capture_output=True)
        trades = _read_gz_ndjson(stage / "public_trades.ndjson.gz")
        funding = _read_gz_ndjson(stage / "funding_and_ctx.ndjson.gz")
        self.assertEqual([(r["market"], r["raw_source"], r["sequence"]) for r in trades],
                         [("139", "lighter_trades", 2)])
        self.assertEqual([(r["market"], r["raw_source"], r["sequence"]) for r in funding],
                         [("139", "lighter", 3)])
        self.assertEqual(_read_gz_ndjson(stage / "bbo_quotes.ndjson.gz"), [])

    def test_zero_quantity_projection_preserves_observations_identity_and_other_markets(self) -> None:
        message = self._lighter_trade_message
        zero = ("1", "100", "0")
        rows = [message(1, 32, kind="subscribed/trade"),
                message(2, 32, [zero, ("2", "0", "5"), ("3", "10", "2")]),
                message(3, 32, [zero]), message(4, 25, kind="subscribed/trade"),
                message(5, 25, [("1", "5", "3")]), self._timed_row(6, "collector", "end", 80)]
        capture = self._write_gz_capture("public-scope.ndjson.gz", rows)
        for combined in (False, True):
            stage = self.root / f"silver-{combined}"
            cmd = [sys.executable, str(Path(__file__).with_name("quant_lakehouse.py")), "normalize",
                   str(capture), "--output-dir", str(stage), "--campaign-id", "test-projection",
                   "--collector-region", "tokyo", "--precise-times", "--quarantine-zero-size-trade",
                   "lighter_robinhood_trades", "32", "2"]
            if combined:
                cmd.extend(["--withhold-arcus-trade-market", "GOOGL-USD"])
            subprocess.run(cmd, capture_output=True, check=True)
            manifest_path = stage / "silver_manifest.json"
            manifest = json.loads(manifest_path.read_text())
            expected = {"source": "lighter_robinhood_trades", "market": "32", "observations": 2}
            self.assertEqual(manifest["quarantined_zero_quantity"], expected)
            trades = _read_gz_ndjson(stage / "public_trades.ndjson.gz")
            self.assertEqual([(t["market"], t["trade_id"], t["size"], t["is_zero_price_transfer"]) for t in trades],
                             [("32", "2", "5", True), ("32", "3", "2", False), ("25", "1", "3", False)])
            database = self.root / f"catalog-{combined}" / "lake.duckdb"
            parquet = database.parent / "parquet"
            with self.assertRaisesRegex(ValueError, "--allow-partial-projection"):
                build_duckdb_lakehouse(stage, parquet, database)
            self.assertFalse(database.parent.exists())
            receipt = build_duckdb_lakehouse(stage, parquet, database, allow_partial_projection=True)
            self.assertEqual(receipt["artifact_kind"], "silver_partial_market_projection")
            self.assertEqual(receipt["quarantined_zero_quantity"], expected)
            if combined:
                self.assertEqual(receipt["withheld_arcus_trade_messages"], {"GOOGL-USD": 0})
            if receipt["engine"] == "python_duckdb":
                import duckdb

                with duckdb.connect(str(database), read_only=True) as conn:
                    self.assertEqual(conn.execute(
                        "SELECT COUNT(*), SUM(size_f64), MIN(size_f64) FROM v_public_trades"
                    ).fetchone(), (3, 10, 2))
            manifest["quarantined_zero_quantity"]["observations"] = True
            manifest_path.write_text(json.dumps(manifest))
            with self.assertRaisesRegex(ValueError, "positive count"):
                build_duckdb_lakehouse(stage, parquet, database, allow_partial_projection=True)
            manifest["quarantined_zero_quantity"] = None
            manifest_path.write_text(json.dumps(manifest))
            with self.assertRaisesRegex(ValueError, "invalid partial Silver"):
                build_duckdb_lakehouse(stage, parquet, database, allow_partial_projection=True)

    def test_zero_quantity_exceptions_are_scoped_and_counted_before_publication(self) -> None:
        source = "lighter_robinhood_trades"
        scope = ZeroSizeTradeScope(source, "32", 1)
        zero = ("1", "100", "0")
        message = self._lighter_trade_message
        cases = [
            (None, [], [zero], "non-positive"),
            (ZeroSizeTradeScope(source, "25", 1), [], [zero], "non-positive"),
            (ZeroSizeTradeScope("lighter_trades", "32", 1), [], [zero], "non-positive"),
            (ZeroSizeTradeScope(source, "32", 2), [], [zero], "observation count"),
            (scope, [], [], "observation count"), (scope, [zero], [], "non-positive"),
            (scope, [], [("1", "0", "0")], "non-positive"),
            (scope, [], [("1", "100", "-1")], "non-positive"),
            (scope, [], [zero, ("1", "100", "1")], "conflicting duplicate"),
            (scope, [("1", "100", "1")], [zero], "conflicting duplicate"),
        ]
        for n, (rule, initial, updates, error) in enumerate(cases):
            with self.subTest(n=n):
                rows = [message(1, 32, initial, kind="subscribed/trade"), message(2, 32, updates),
                        self._timed_row(3, "collector", "end", 40)]
                capture = self._write_gz_capture(f"case-{n}.ndjson.gz", rows)
                stage = self.root / f"case-{n}"
                with self.assertRaisesRegex(ValueError, error):
                    normalize_capture(capture, stage, campaign_id="test-scope", collector_region="tokyo",
                                      zero_size_trade_scope=rule)
                self.assertFalse((stage / "silver_manifest.json").exists())

    def test_zero_quantity_count_mismatch_allows_retry_in_same_directory(self) -> None:
        source = "lighter_robinhood_trades"
        capture = self._write_gz_capture("retry.ndjson.gz", [
            self._lighter_trade_message(1, 32, [], kind="subscribed/trade"),
            self._lighter_trade_message(2, 32, [("1", "100", "0"), ("2", "100", "1")]),
            self._timed_row(3, "collector", "end", 40),
        ])
        stage = self.root / "retry"
        args = {"campaign_id": "test-scope", "collector_region": "tokyo"}
        with self.assertRaisesRegex(ValueError, "observation count"):
            normalize_capture(capture, stage, zero_size_trade_scope=ZeroSizeTradeScope(source, "32", 2), **args)
        self.assertFalse(stage.exists())
        scope = ZeroSizeTradeScope(source, "32", 1)
        manifest = normalize_capture(capture, stage, zero_size_trade_scope=scope, **args)
        self.assertEqual(manifest["tables"]["public_trades"]["rows"], 1)
        with self.assertRaises(FileExistsError):
            normalize_capture(capture, stage, zero_size_trade_scope=scope, **args)
        self.assertEqual(json.loads((stage / "silver_manifest.json").read_text()), manifest)

    def test_seal_and_normalize_priority_venues_preserve_causality_and_fees(self) -> None:
        rows = [
            # 1. Binance USD-M BBO with sub-ms precise timing (avail_sub_ns=250_000 -> ceil +1 ms)
            self._timed_row(
                1,
                "binance",
                "message",
                10,
                market="ETHUSDT",
                payload={
                    "e": "bookTicker",
                    "s": "ETHUSDT",
                    "u": 9001,
                    "E": self.t0 + 8,
                    "T": self.t0 + 7,
                    "b": "2499.90",
                    "B": "12.5",
                    "a": "2500.10",
                    "A": "8.25",
                },
            ),
            # 2. Arcus WS L2 book + public trades on NVDA-USD (microsecond wire timestamps)
            self._timed_row(
                2,
                "arcus",
                "message",
                20,
                payload={
                    "type": "subscribed",
                    "channel": "l2Orderbook",
                    "id": "NVDA-USD",
                    "contents": {
                        "timestamp": (self.t0 + 18) * 1_000 + 456,
                        "bids": [["139.95", "50"]],
                        "asks": [["140.05", "40"]],
                    },
                },
            ),
            self._timed_row(
                3,
                "arcus_trades",
                "subscribed",
                22,
                market="NVDA-USD",
                payload={"channel": "trades", "id": "NVDA-USD"},
            ),
            self._timed_row(
                4,
                "arcus_trades",
                "message",
                25,
                market="NVDA-USD",
                payload={
                    "channel": "trades",
                    "id": "NVDA-USD",
                    "contents": [
                        {
                            "marketDisplayName": "NVDA-USD",
                            "marketId": 28,
                            "side": "BUY",
                            "price": "140.02",
                            "size": "0.5",
                            "tradeId": "901",
                            "timestamp": (self.t0 + 24) * 1_000 + 321,
                            "sequenceNumber": 11976995605,
                        }
                    ],
                },
            ),
            # 3. Entropy (io:NVDA) L2 book + activeAssetCtx (missing source clock stays None)
            self._timed_row(
                5,
                "hyperliquid",
                "message",
                30,
                market="io:NVDA",
                payload={
                    "channel": "l2Book",
                    "data": {
                        "coin": "io:NVDA",
                        "time": self.t0 + 27,
                        "levels": [[{"px": "139.90", "sz": "25"}], [{"px": "140.00", "sz": "30"}]],
                    },
                },
            ),
            self._timed_row(
                6,
                "hyperliquid",
                "message",
                35,
                market="io:NVDA",
                payload={
                    "channel": "activeAssetCtx",
                    "data": {
                        "coin": "io:NVDA",
                        "ctx": {"oraclePx": "139.96", "markPx": "139.95", "funding": "0.0000125"},
                    },
                },
            ),
            # 4. TradeXYZ (xyz:NVDA) trade subscription + cached print (filtered) + live print (kept)
            self._timed_row(
                7,
                "hyperliquid_trades",
                "subscribed",
                40,
                market="xyz:NVDA",
                payload={"type": "trades", "coin": "xyz:NVDA"},
            ),
            self._timed_row(
                8,
                "hyperliquid_trades",
                "message",
                45,
                market="xyz:NVDA",
                payload={
                    "channel": "trades",
                    "data": [
                        {"coin": "xyz:NVDA", "side": "B", "px": "140.01", "sz": "2", "tid": 11, "time": self.t0 + 39},
                        {"coin": "xyz:NVDA", "side": "A", "px": "139.98", "sz": "5", "tid": 12, "time": self.t0 + 44},
                    ],
                },
            ),
            # 5. Lighter Robinhood book snapshot -> delta update -> nonce gap
            self._timed_row(
                9,
                "lighter_robinhood",
                "message",
                50,
                request_sent_at_ms=self.t0 + 46,
                payload={
                    "type": "subscribed/order_book",
                    "channel": "order_book:0",
                    "timestamp": self.t0 + 49,
                    "order_book": {
                        "nonce": 100,
                        "begin_nonce": 99,
                        "last_updated_at": (self.t0 + 48) * 1_000,
                        "bids": [{"price": "2499.50", "size": "4.0"}],
                        "asks": [{"price": "2500.50", "size": "3.0"}],
                    },
                },
            ),
            self._timed_row(
                10,
                "lighter_robinhood",
                "message",
                55,
                payload={
                    "type": "update/order_book",
                    "channel": "order_book:0",
                    "timestamp": self.t0 + 54,
                    "order_book": {
                        "nonce": 101,
                        "begin_nonce": 100,
                        "last_updated_at": (self.t0 + 53) * 1_000,
                        "bids": [{"price": "2499.80", "size": "6.0"}],
                        "asks": [],
                    },
                },
            ),
            self._timed_row(
                11,
                "lighter_robinhood",
                "message",
                58,
                payload={
                    "type": "update/order_book",
                    "channel": "order_book:0",
                    "timestamp": self.t0 + 57,
                    "order_book": {
                        "nonce": 105,
                        "begin_nonce": 103,
                        "last_updated_at": (self.t0 + 56) * 1_000,
                        "bids": [{"price": "2499.90", "size": "1.0"}],
                        "asks": [],
                    },
                },
            ),
            self._timed_row(
                12,
                "lighter_robinhood",
                "message",
                59,
                payload={
                    "type": "update/market_stats",
                    "channel": "market_stats:0",
                    "timestamp": self.t0 + 58,
                    "market_stats": {
                        "symbol": "ETH",
                        "index_price": "2500.10",
                        "mark_price": "2500.15",
                        "current_funding_rate": "0.0012",
                        "funding_timestamp": self.t0,
                    },
                },
            ),
            # 6. Lighter Robinhood trades: subscription snapshot ignored, zero-price bankruptcy flagged, fees preserved
            self._timed_row(
                13,
                "lighter_robinhood_trades",
                "message",
                60,
                payload={
                    "type": "subscribed/trade",
                    "channel": "trade:0",
                    "fee_fields_version": 1,
                    "trades": [
                        {
                            "trade_id": "500",
                            "market_id": 0,
                            "timestamp": self.t0 + 50,
                            "price": "2500.00",
                            "size": "1.0",
                            "is_maker_ask": True,
                        }
                    ],
                },
            ),
            self._timed_row(
                14,
                "lighter_robinhood_trades",
                "message",
                65,
                payload={
                    "type": "update/trade",
                    "channel": "trade:0",
                    "fee_fields_version": 1,
                    "trades": [
                        {
                            "trade_id": "501",
                            "market_id": 0,
                            "timestamp": self.t0 + 63,
                            "price": "0.00",
                            "size": "0.25",
                            "is_maker_ask": False,
                        },
                        {
                            "trade_id": "502",
                            "market_id": 0,
                            "timestamp": self.t0 + 64,
                            "price": "2500.25",
                            "size": "2.0",
                            "is_maker_ask": True,
                            "maker_fee": 0,
                            "taker_fee": 20,
                            "transaction_time": (self.t0 + 64) * 1_000 + 777,
                            "block_height": 123456,
                        },
                    ],
                },
            ),
            # 7. BULK REST snapshot with nanosecond wire timestamp + late source clock (still ordered by available_at_ms)
            self._timed_row(
                15,
                "bulk_snapshot",
                "message",
                70,
                payload={
                    "market": "SOL-USD",
                    "data": {
                        "symbol": "SOL-USD",
                        "updateType": "snapshot",
                        "timestamp": (self.t0 + 12) * 1_000_000 + 999,
                        "levels": [[{"px": "150.10", "sz": "10"}], [{"px": "150.20", "sz": "12"}]],
                    },
                },
            ),
            self._timed_row(16, "collector", "end", 80),
        ]

        capture_path = self._write_gz_capture("2026-11-15-tokyo-priority.ndjson.gz", rows)
        manifest_path = self.root / "2026-11-15-tokyo-priority.manifest.json"
        bronze = seal_bronze_capture(
            capture_path,
            campaign_id="2026-11-15-tokyo-priority",
            collector_region="tokyo",
            split_role="selection_dev",
            manifest_out=manifest_path,
        )
        self.assertEqual(bronze["records"], 16)
        self.assertEqual(bronze["precise_timing_records"], 16)
        self.assertFalse(bronze["meets_ten_hour_validation_unit"])
        self.assertEqual(bronze["coverage_class"], "diagnostic_short_window")
        self.assertIn("arcus:mainnet:NVDA-USD", bronze["markets_observed"])
        self.assertIn("entropy:hip3-io:io:NVDA", bronze["markets_observed"])
        self.assertIn("trade_xyz:hip3-xyz:xyz:NVDA", bronze["markets_observed"])
        self.assertIn("lighter_robinhood:robinhood:0", bronze["markets_observed"])

        silver_dir = self.root / "silver_staging"
        silver = normalize_capture(
            capture_path,
            silver_dir,
            campaign_id="2026-11-15-tokyo-priority",
            collector_region="tokyo",
            precise_times=True,
        )
        self.assertEqual(silver["tables"]["bbo_quotes"]["rows"], 6)
        self.assertEqual(silver["tables"]["public_trades"]["rows"], 4)
        self.assertEqual(silver["tables"]["funding_and_ctx"]["rows"], 2)

        bbos = _read_gz_ndjson(silver_dir / "bbo_quotes.ndjson.gz")
        # Ceil of available_wall_ns (+250_000 ns) adds +1 ms over truncated available_at_ms
        self.assertEqual(bbos[0]["venue"], "binance")
        self.assertEqual(bbos[0]["available_at_ms"], self.t0 + 12)
        self.assertEqual(bbos[1]["venue"], "arcus")
        self.assertEqual(bbos[1]["source_time_ms"], self.t0 + 18)
        self.assertEqual(bbos[2]["venue"], "entropy")
        self.assertEqual(bbos[2]["domain"], "hip3-io")
        # Reconstructed Lighter Robinhood delta updated best bid to 2499.80 while retaining ask 2500.50
        self.assertEqual(bbos[4]["venue"], "lighter_robinhood")
        self.assertEqual(bbos[4]["bid_px"], "2499.8")
        self.assertEqual(bbos[4]["ask_px"], "2500.5")
        # Late BULK source_time_ms (t0+12) still preserves its causal arrival sequence at the end!
        self.assertEqual(bbos[5]["venue"], "bulk")
        self.assertEqual(bbos[5]["source_time_ms"], self.t0 + 12)
        self.assertGreater(bbos[5]["available_at_ms"], bbos[4]["available_at_ms"])

        ctxs = _read_gz_ndjson(silver_dir / "funding_and_ctx.ndjson.gz")
        self.assertIsNone(ctxs[0]["source_time_ms"])
        self.assertEqual(ctxs[0]["venue"], "entropy")
        self.assertEqual(ctxs[0]["funding_rate_bps"], "0.125")
        self.assertEqual(ctxs[1]["venue"], "lighter_robinhood")
        self.assertEqual(ctxs[1]["funding_rate_raw"], "0.0012")
        self.assertEqual(ctxs[1]["funding_rate_bps"], "0.12")

        trades = _read_gz_ndjson(silver_dir / "public_trades.ndjson.gz")
        self.assertEqual([t["trade_id"] for t in trades], ["901", "12", "501", "502"])
        self.assertEqual(trades[0]["venue"], "arcus")
        self.assertEqual(trades[0]["aggressor_side"], "buy")
        self.assertEqual(trades[0]["source_time_ms"], self.t0 + 24)
        self.assertEqual(trades[0]["transaction_time_us"], (self.t0 + 24) * 1_000 + 321)
        self.assertTrue(trades[2]["is_zero_price_transfer"])
        self.assertFalse(trades[3]["is_zero_price_transfer"])
        self.assertEqual(trades[3]["maker_fee_raw"], 0)
        self.assertEqual(trades[3]["taker_fee_raw"], 20)
        self.assertEqual(trades[3]["transaction_time_us"], (self.t0 + 64) * 1_000 + 777)

        lifecycle = _read_gz_ndjson(silver_dir / "feed_lifecycle.ndjson.gz")
        gaps = [row for row in lifecycle if row["event"] == "sequence_gap"]
        self.assertEqual(len(gaps), 1)
        self.assertEqual(gaps[0]["venue"], "lighter_robinhood")

        parquet_root = self.root / "parquet"
        db_path = self.root / "lakehouse.duckdb"
        duck = build_duckdb_lakehouse(silver_dir, parquet_root, db_path)
        sql_text = Path(duck["sql_path"]).read_text(encoding="utf-8")
        self.assertIn("ORDER BY venue, domain, market, available_at_ms, sequence", sql_text)
        self.assertIn("PARTITION_BY (collector_region, venue, utc_date, campaign_id)", sql_text)
        self.assertIn("COMPRESSION ZSTD", sql_text)
        self.assertIn("DECIMAL(38, 12)", sql_text)

    def test_eviction_retries_after_tombstone_write_with_matching_evidence(self) -> None:
        capture = self.root / "test-capture.ndjson.gz"
        payload = b"synthetic closed capture"
        capture.write_bytes(payload)
        digest = sha256(payload).hexdigest()
        manifest_path = self.root / "manifest.json"
        manifest_path.write_text(
            json.dumps({
                "campaign_id": "test-archive",
                "capture_sha256": digest,
                "capture_bytes": len(payload),
            }),
            encoding="utf-8",
        )
        receipt_path = self.root / "receipt.json"
        receipt = {"remote_uri": "gdrive://test-fixture", "sha256": digest, "bytes": len(payload)}
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")

        def evict():
            return evict_local_capture(capture, manifest_path=manifest_path, remote_receipt_path=receipt_path)

        for invalid in ({"remote_uri": "gdrive://"}, {"remote_uri": "rclone://   "},
                        {"bytes": float(len(payload))}):
            with self.subTest(invalid=invalid):
                receipt_path.write_text(json.dumps({**receipt, **invalid}), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "refusing eviction"):
                    evict()
                self.assertTrue(capture.exists())
                self.assertFalse(capture.with_name(f"{capture.name}.evicted.json").exists())
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
        unlink = Path.unlink

        def interrupt_capture_unlink(path, *args, **kwargs):
            if path == capture:
                raise OSError("simulated interruption")
            return unlink(path, *args, **kwargs)

        with mock.patch.object(Path, "unlink", interrupt_capture_unlink):
            with self.assertRaisesRegex(OSError, "simulated interruption"):
                evict()
        self.assertTrue(capture.exists())
        tombstone_path = capture.with_name(f"{capture.name}.evicted.json")
        original_tombstone = tombstone_path.read_bytes()

        receipt_path.write_text(json.dumps({**receipt, "remote_uri": "gdrive://other-fixture"}), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "conflicting eviction tombstone"):
            evict()
        self.assertTrue(capture.exists())
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
        self.assertEqual(evict(), json.loads(original_tombstone))
        self.assertEqual(tombstone_path.read_bytes(), original_tombstone)
        self.assertFalse(capture.exists())

    def test_rejects_partial_and_private_paths_and_verifies_eviction_and_bundles(self) -> None:
        partial = self.root / "capture.ndjson.gz.partial"
        partial.write_bytes(b"incomplete")
        with self.assertRaisesRegex(ValueError, "incomplete"):
            seal_bronze_capture(
                partial,
                campaign_id="2026-11-15-bad",
                collector_region="tokyo",
                split_role="selection_dev",
            )

        private_file = self.root / "2026-11-15-private-orders.ndjson.gz"
        private_file.write_bytes(b"secret")
        with self.assertRaisesRegex(ValueError, "private-indicating"):
            seal_bronze_capture(
                private_file,
                campaign_id="2026-11-15-clean",
                collector_region="tokyo",
                split_role="selection_dev",
            )

        rows = [
            {
                "source": "binance",
                "event": "message",
                "received_at_ms": self.t0,
                "available_at_ms": self.t0 + 1,
                "market": "BTCUSDT",
                "payload": {"e": "bookTicker", "s": "BTCUSDT", "b": "90000", "B": "1", "a": "90001", "A": "1"},
            },
            {
                "source": "collector",
                "event": "end",
                "received_at_ms": self.t0 + 36_000_005,
                "available_at_ms": self.t0 + 36_000_005,
            },
        ]
        capture = self._write_gz_capture("2026-11-15-ten-hour.ndjson.gz", rows)
        manifest_path = self.root / "2026-11-15-ten-hour.manifest.json"
        bronze = seal_bronze_capture(
            capture,
            campaign_id="2026-11-15-ten-hour",
            collector_region="tokyo",
            split_role="holdout_vault",
            manifest_out=manifest_path,
        )
        self.assertTrue(bronze["meets_ten_hour_validation_unit"])

        # Bad remote receipt must fail closed without deleting local capture.
        bad_receipt = self.root / "bad_receipt.json"
        bad_receipt.write_text(
            json.dumps({"remote_uri": "gdrive://1XZPU/file", "sha256": "0" * 64, "bytes": bronze["capture_bytes"]}),
            encoding="utf-8",
        )
        with self.assertRaisesRegex(ValueError, "refusing eviction"):
            evict_local_capture(capture, manifest_path=manifest_path, remote_receipt_path=bad_receipt)
        self.assertTrue(capture.exists())

        # Valid remote receipt evicts local blob and leaves tombstone + manifest.
        good_receipt = self.root / "good_receipt.json"
        good_receipt.write_text(
            json.dumps(
                {
                    "remote_uri": "gdrive://1XZPU/2026-11-15-ten-hour.ndjson.gz",
                    "sha256": bronze["capture_sha256"],
                    "bytes": bronze["capture_bytes"],
                }
            ),
            encoding="utf-8",
        )
        tombstone = evict_local_capture(capture, manifest_path=manifest_path, remote_receipt_path=good_receipt)
        self.assertFalse(capture.exists())
        self.assertTrue(manifest_path.exists())
        self.assertTrue((self.root / f"{capture.name}.evicted.json").exists())
        self.assertEqual(tombstone["capture_sha256"], bronze["capture_sha256"])

        # Deterministic TAR bundle round-trip + traversal defense.
        src_dir = self.root / "sample_parquet"
        (src_dir / "collector_region=tokyo/venue=binance").mkdir(parents=True)
        (src_dir / "collector_region=tokyo/venue=binance/part0.parquet").write_bytes(b"PAR1-mock-bytes-PAR1")
        bundle_a = self.root / "bundle_a.tar"
        bundle_b = self.root / "bundle_b.tar"
        man_a = bundle_directory_tar(src_dir, bundle_a, campaign_id="2026-11-15-ten-hour")
        man_b = bundle_directory_tar(src_dir, bundle_b, campaign_id="2026-11-15-ten-hour")
        self.assertEqual(man_a["bundle_sha256"], man_b["bundle_sha256"])

        unpacked = self.root / "unpacked"
        res = unpack_bundle_tar(bundle_a, bundle_a.with_suffix(".manifest.json"), unpacked)
        self.assertEqual(res["files_verified"], 1)
        self.assertEqual(
            (unpacked / "collector_region=tokyo/venue=binance/part0.parquet").read_bytes(),
            b"PAR1-mock-bytes-PAR1",
        )

        # Path traversal tar must be rejected before writing outside target_dir.
        evil_tar = self.root / "evil.tar"
        with tarfile.open(evil_tar, "w") as tf:
            info = tarfile.TarInfo(name="../escape.txt")
            info.size = 4
            tf.addfile(info, fileobj=__import__("io").BytesIO(b"nope"))
        from quant_lakehouse import digest_unchanged

        evil_sha, evil_bytes = digest_unchanged(evil_tar)
        evil_man = self.root / "evil.manifest.json"
        evil_man.write_text(
            json.dumps(
                {
                    "campaign_id": "2026-11-15-ten-hour",
                    "bundle_sha256": evil_sha,
                    "bundle_bytes": evil_bytes,
                    "files": [{"path": "../escape.txt", "sha256": "0" * 64, "bytes": 4}],
                }
            ),
            encoding="utf-8",
        )
        with self.assertRaisesRegex(ValueError, "traversal"):
            unpack_bundle_tar(evil_tar, evil_man, self.root / "safe_target")

    def test_rolling_chain_keeps_clock_and_disconnect_state_across_files(self) -> None:
        row = self._timed_row
        meta = dict(campaign_id="clock-rotation", collector_region="local", split_role="selection_dev")
        first = self._write_gz_capture("clock.seg0000.ndjson.gz", [
            row(1, "collector", "segment_start", 0, payload={"segment_index": 0}),
            row(2, "hyperliquid", "disconnect", 100),
            row(3, "collector", "segment_end", 18_000_000, payload={"segment_index": 0, "continued": True}),
        ])
        for case in ("healthy", "reused_epoch", "shifted_origin", "sub_ms_regression", "untimed_insert", "new_run"):
            with self.subTest(case=case):
                rows = [
                    row(4, "collector", "segment_start", 18_000_000,
                        avail_sub_ns=10_000 if case == "sub_ms_regression" else 250_000,
                        payload={"segment_index": 1, "prev_segment": first.name}),
                    row(5, "hyperliquid", "connected", 18_000_010, epoch=1 if case == "reused_epoch" else 2),
                    row(6, "collector", "segment_end", 36_300_000, payload={"segment_index": 1, "continued": False}),
                    row(7, "collector", "end", 36_300_001),
                ]
                if case == "untimed_insert":
                    extra = row(6, "binance", "connected", 18_000_100)
                    del extra["capture_timing"]
                    rows.insert(2, extra)
                elif case == "shifted_origin":
                    for entry in rows:
                        for field in ("receipt_monotonic_ns", "available_monotonic_ns"):
                            entry["capture_timing"][field] += 10_000_000
                elif case == "new_run":
                    for entry in rows:
                        entry["capture_timing"]["run_id"] = "b" * 32
                second = self._write_gz_capture("clock.seg0001.ndjson.gz", rows)
                out = self.root / f"{case}.json"
                if case == "healthy":
                    chain = seal_bronze_segment_chain([first, second], manifest_out=out, **meta)
                    self.assertEqual(chain["coverage_class"], "ten_hour_candidate")
                    self.assertEqual([(s["first_sequence"], s["last_sequence"]) for s in chain["segments"]],
                                     [(1, 3), (4, 7)])
                    self.assertEqual(seal_bronze_capture(second, **meta)["first_sequence"], 4)
                else:
                    with self.assertRaises(ValueError):
                        seal_bronze_segment_chain([first, second], manifest_out=out, **meta)
                    self.assertFalse(out.exists())

    def test_mixing_precise_and_legacy_rows_cannot_publish_precise_output(self) -> None:
        meta = dict(campaign_id="clock-mixed", collector_region="local")
        row = self._timed_row
        for position in (0, 1, 2):
            rows = [row(1, "binance", "connected", 0), row(2, "binance", "disconnect", 20),
                    row(3, "collector", "end", 36_300_001)]
            del rows[position]["capture_timing"]
            for entry in rows[position + 1:]:
                entry["capture_timing"]["sequence"] -= 1
            source = self._write_gz_capture("mixed.ndjson.gz", rows)
            with self.subTest(position=position, stage="bronze"):
                with self.assertRaisesRegex(ValueError, "mixed precise and legacy"):
                    seal_bronze_capture(source, split_role="selection_dev", **meta)
            with self.subTest(position=position, stage="silver"):
                stage = self.root / f"stage-{position}"
                with self.assertRaisesRegex(ValueError, "mixed precise and legacy"):
                    normalize_capture(source, stage, precise_times=True, **meta)
                self.assertFalse((stage / "silver_manifest.json").exists())

    def test_rolling_segments_seal_chain_and_stateful_book_continuity(self) -> None:
        # Segment 0: opens Lighter Robinhood L2 snapshot (nonce=100) and rotates at +5h.
        seg0_rows = [
            self._timed_row(
                1,
                "collector",
                "segment_start",
                0,
                payload={"segment_index": 0},
            ),
            self._timed_row(
                2,
                "lighter_robinhood",
                "message",
                10,
                request_sent_at_ms=self.t0 + 5,
                payload={
                    "type": "subscribed/order_book",
                    "channel": "order_book:0",
                    "timestamp": self.t0 + 9,
                    "order_book": {
                        "nonce": 100,
                        "begin_nonce": 99,
                        "last_updated_at": (self.t0 + 9) * 1_000,
                        "bids": [{"price": "140.00", "size": "10.0"}],
                        "asks": [{"price": "140.20", "size": "12.0"}],
                    },
                },
            ),
            self._timed_row(
                3,
                "collector",
                "segment_end",
                18_000_000,
                payload={"segment_index": 0, "continued": True},
            ),
        ]
        # Segment 1: continues same run_id at sequence=4, applies delta update (100 -> 101)
        # without re-snapshot, and seals at +10h05m!
        seg1_rows = [
            self._timed_row(
                4,
                "collector",
                "segment_start",
                18_000_001,
                payload={
                    "segment_index": 1,
                    "prev_segment": "2026-11-16-flywheel.seg0000.ndjson.gz",
                },
            ),
            self._timed_row(
                5,
                "lighter_robinhood",
                "message",
                18_000_010,
                payload={
                    "type": "update/order_book",
                    "channel": "order_book:0",
                    "timestamp": self.t0 + 18_000_009,
                    "order_book": {
                        "nonce": 101,
                        "begin_nonce": 100,
                        "last_updated_at": (self.t0 + 18_000_009) * 1_000,
                        "bids": [{"price": "140.10", "size": "8.0"}],
                        "asks": [],
                    },
                },
            ),
            self._timed_row(
                6,
                "collector",
                "segment_end",
                36_300_000,
                payload={"segment_index": 1, "continued": False},
            ),
            self._timed_row(7, "collector", "end", 36_300_001),
        ]

        seg0 = self._write_gz_capture("2026-11-16-flywheel.seg0000.ndjson.gz", seg0_rows)
        seg1 = self._write_gz_capture("2026-11-16-flywheel.seg0001.ndjson.gz", seg1_rows)

        # Individual segments must NEVER certify a 10h validation unit on their own.
        m0 = seal_bronze_capture(
            seg0,
            campaign_id="2026-11-16-flywheel",
            collector_region="tokyo",
            split_role="selection_dev",
        )
        m1 = seal_bronze_capture(
            seg1,
            campaign_id="2026-11-16-flywheel",
            collector_region="tokyo",
            split_role="selection_dev",
        )
        self.assertEqual(m0["artifact_kind"], "bronze_public_segment")
        self.assertEqual(m0["coverage_class"], "rolling_segment")
        self.assertFalse(m0["meets_ten_hour_validation_unit"])
        self.assertFalse(m1["meets_ten_hour_validation_unit"])

        # Mid-chain non-terminal segment cannot be normalized standalone.
        with self.assertRaisesRegex(ValueError, "terminal collector/end"):
            normalize_capture(
                seg0,
                self.root / "bad_single_seg_silver",
                campaign_id="2026-11-16-flywheel",
                collector_region="tokyo",
                precise_times=True,
            )

        # Contiguous unbroken chain certifies 10h validation unit and preserves delta book state.
        chain_manifest_path = self.root / "2026-11-16-flywheel.chain_manifest.json"
        chain = seal_bronze_segment_chain(
            [seg0, seg1],
            campaign_id="2026-11-16-flywheel",
            collector_region="tokyo",
            split_role="selection_dev",
            manifest_out=chain_manifest_path,
        )
        self.assertTrue(chain["meets_ten_hour_validation_unit"])
        self.assertEqual(chain["coverage_class"], "ten_hour_candidate")
        self.assertEqual(chain["first_sequence"], 1)
        self.assertEqual(chain["last_sequence"], 7)

        chain_silver = self.root / "chain_silver"
        norm = normalize_capture(
            chain_manifest_path,
            chain_silver,
            campaign_id="2026-11-16-flywheel",
            collector_region="tokyo",
            precise_times=True,
        )
        self.assertEqual(norm["tables"]["bbo_quotes"]["rows"], 2)
        bbos = _read_gz_ndjson(chain_silver / "bbo_quotes.ndjson.gz")
        # Segment 1's delta (nonce 100->101) retained Segment 0's ask=140.2 while updating bid=140.1!
        self.assertEqual(bbos[1]["bid_px"], "140.1")
        self.assertEqual(bbos[1]["ask_px"], "140.2")

        # Tampered sequence gap or run_id reset across segments must be rejected!
        gap_rows = [json.loads(json.dumps(r)) for r in seg1_rows]
        for idx, r in enumerate(gap_rows):
            r["capture_timing"]["sequence"] = 5 + idx  # skips sequence 4
        seg1_gap = self._write_gz_capture("2026-11-16-gap.seg0001.ndjson.gz", gap_rows)
        with self.assertRaisesRegex(ValueError, "sequence gap"):
            seal_bronze_segment_chain(
                [seg0, seg1_gap],
                campaign_id="2026-11-16-flywheel",
                collector_region="tokyo",
                split_role="selection_dev",
            )

    def test_arcus_bbo_normalizes_two_sided_one_sided_and_coexists_with_l2(self) -> None:
        ts_bbo_1 = (self.t0 + 18) * 1_000 + 456
        ts_l2 = (self.t0 + 20) * 1_000 + 123
        ts_bbo_2 = (self.t0 + 25) * 1_000 + 789
        ts_bbo_3 = (self.t0 + 30) * 1_000 + 999
        rows = [
            # Non-data subscribed ack without contents and empty contents dict must be skipped cleanly.
            self._timed_row(
                1,
                "arcus",
                "message",
                10,
                payload={"type": "subscribed", "channel": "bbo", "id": "BTC-USD"},
            ),
            self._timed_row(
                2,
                "arcus",
                "message",
                12,
                payload={"type": "channel_data", "channel": "bbo", "id": "BTC-USD", "contents": {}},
            ),
            # Normal two-sided Arcus BBO quote.
            self._timed_row(
                3,
                "arcus",
                "message",
                20,
                payload={
                    "type": "channel_data",
                    "channel": "bbo",
                    "id": "BTC-USD",
                    "contents": {
                        "bestBid": {"price": "60415.1", "size": "0.08408347"},
                        "bestAsk": {"price": "60415.2", "size": "0.01058685"},
                        "timestamp": ts_bbo_1,
                        "lastSequenceId": 980274961,
                        "globalSequenceId": 16893834613,
                    },
                },
            ),
            # Coexisting l2Orderbook publication keeps existing behavior (venue_seq=None, multi-level depth).
            self._timed_row(
                4,
                "arcus",
                "message",
                22,
                payload={
                    "type": "channel_data",
                    "channel": "l2Orderbook",
                    "id": "BTC-USD",
                    "contents": {
                        "timestamp": ts_l2,
                        "globalSequenceId": 16893834620,
                        "bids": [["60415.0", "1.5"], ["60414.5", "2.0"]],
                        "asks": [["60415.5", "1.25"]],
                    },
                },
            ),
            # One-sided quote with null bestBid.
            self._timed_row(
                5,
                "arcus",
                "message",
                27,
                payload={
                    "type": "channel_data",
                    "channel": "bbo",
                    "id": "BTC-USD",
                    "contents": {
                        "bestBid": None,
                        "bestAsk": {"price": "60415.4", "size": "1"},
                        "timestamp": ts_bbo_2,
                        "globalSequenceId": 16893834640,
                    },
                },
            ),
            # One-sided quote with zero-size bestAsk treated as empty.
            self._timed_row(
                6,
                "arcus",
                "message",
                32,
                payload={
                    "type": "channel_data",
                    "channel": "bbo",
                    "id": "BTC-USD",
                    "contents": {
                        "bestBid": {"price": "60415.0", "size": "2.5"},
                        "bestAsk": {"price": "60416.0", "size": "0"},
                        "timestamp": ts_bbo_3,
                    },
                },
            ),
            self._timed_row(7, "collector", "end", 40),
        ]
        capture = self._write_gz_capture("arcus-bbo.ndjson.gz", rows)
        bronze = seal_bronze_capture(
            capture,
            campaign_id="arcus-bbo-test",
            collector_region="tokyo",
            split_role="selection_dev",
        )
        self.assertEqual(bronze["records"], 7)
        self.assertEqual(bronze["markets_observed"], ["arcus:mainnet:BTC-USD"])

        silver_dir = self.root / "arcus_silver"
        silver = normalize_capture(
            capture,
            silver_dir,
            campaign_id="arcus-bbo-test",
            collector_region="tokyo",
            precise_times=True,
        )
        self.assertEqual(silver["tables"]["bbo_quotes"]["rows"], 4)
        bbos = _read_gz_ndjson(silver_dir / "bbo_quotes.ndjson.gz")

        # 1. Two-sided Arcus BBO
        self.assertEqual(bbos[0]["venue"], "arcus")
        self.assertEqual(bbos[0]["transport"], "ws")
        self.assertEqual(bbos[0]["bid_px"], "60415.1")
        self.assertEqual(bbos[0]["bid_sz"], "0.08408347")
        self.assertEqual(bbos[0]["ask_px"], "60415.2")
        self.assertEqual(bbos[0]["ask_sz"], "0.01058685")
        self.assertEqual(bbos[0]["source_time_ms"], self.t0 + 18)
        self.assertEqual(bbos[0]["raw_source_time"], ts_bbo_1)
        self.assertEqual(bbos[0]["venue_seq"], 16893834613)
        self.assertEqual((bbos[0]["depth_levels_bid"], bbos[0]["depth_levels_ask"]), (1, 1))
        self.assertTrue(bbos[0]["tradable"])

        # 2. Coexisting l2Orderbook
        self.assertIsNone(bbos[1]["venue_seq"])
        self.assertEqual((bbos[1]["depth_levels_bid"], bbos[1]["depth_levels_ask"]), (2, 1))
        self.assertEqual(bbos[1]["raw_source_time"], ts_l2)

        # 3. Null bestBid
        self.assertIsNone(bbos[2]["bid_px"])
        self.assertIsNone(bbos[2]["bid_sz"])
        self.assertEqual(bbos[2]["ask_px"], "60415.4")
        self.assertEqual(bbos[2]["ask_sz"], "1")
        self.assertEqual((bbos[2]["depth_levels_bid"], bbos[2]["depth_levels_ask"]), (0, 1))
        self.assertEqual(bbos[2]["venue_seq"], 16893834640)
        self.assertFalse(bbos[2]["tradable"])
        self.assertIsNone(bbos[2]["mid_px_f64"])

        # 4. Zero-size bestAsk
        self.assertEqual(bbos[3]["bid_px"], "60415")
        self.assertEqual(bbos[3]["bid_sz"], "2.5")
        self.assertIsNone(bbos[3]["ask_px"])
        self.assertIsNone(bbos[3]["ask_sz"])
        self.assertEqual((bbos[3]["depth_levels_bid"], bbos[3]["depth_levels_ask"]), (1, 0))
        self.assertIsNone(bbos[3]["venue_seq"])
        self.assertFalse(bbos[3]["tradable"])

        duck = build_duckdb_lakehouse(silver_dir, self.root / "arcus_pq", self.root / "arcus.duckdb")
        if duck["engine"] == "python_duckdb":
            import duckdb

            with duckdb.connect(str(self.root / "arcus.duckdb"), read_only=True) as conn:
                got = conn.execute(
                    "SELECT sequence, venue_seq, depth_levels_bid, depth_levels_ask, tradable "
                    "FROM v_bbo_quotes ORDER BY sequence"
                ).fetchall()
                self.assertEqual(
                    got,
                    [(2, 16893834613, 1, 1, True), (3, None, 2, 1, True), (4, 16893834640, 0, 1, False), (5, None, 1, 0, False)],
                )

    def test_hyperliquid_tradexyz_entropy_bbo_and_l2_coexistence(self) -> None:
        rows = [
            # Hyperliquid Core BTC two-sided BBO
            self._timed_row(
                1,
                "hyperliquid",
                "message",
                10,
                market="BTC",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "BTC",
                        "time": self.t0 + 9,
                        "bbo": [{"px": "90000.5", "sz": "1.25", "n": 2}, {"px": "90001.0", "sz": "0.75", "n": 1}],
                    },
                },
            ),
            # TradeXYZ (xyz:NVDA) two-sided BBO
            self._timed_row(
                2,
                "hyperliquid",
                "message",
                20,
                market="xyz:NVDA",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "xyz:NVDA",
                        "time": self.t0 + 19,
                        "bbo": [{"px": "150.08", "sz": "261.5", "n": 1}, {"px": "150.09", "sz": "415.9", "n": 12}],
                    },
                },
            ),
            # Entropy (io:NVDA) two-sided BBO + coexisting l2Book
            self._timed_row(
                3,
                "hyperliquid",
                "message",
                30,
                market="io:NVDA",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "io:NVDA",
                        "time": self.t0 + 29,
                        "bbo": [{"px": "149.90", "sz": "10", "n": 1}, {"px": "150.00", "sz": "20", "n": 2}],
                    },
                },
            ),
            self._timed_row(
                4,
                "hyperliquid",
                "message",
                35,
                market="io:NVDA",
                payload={
                    "channel": "l2Book",
                    "data": {
                        "coin": "io:NVDA",
                        "time": self.t0 + 34,
                        "levels": [
                            [{"px": "149.85", "sz": "15"}, {"px": "149.80", "sz": "30"}],
                            [{"px": "150.05", "sz": "25"}],
                        ],
                    },
                },
            ),
            # Null bid side on BTC + missing time
            self._timed_row(
                5,
                "hyperliquid",
                "message",
                40,
                market="BTC",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "BTC",
                        "bbo": [None, {"px": "90002.0", "sz": "2.0", "n": 3}],
                    },
                },
            ),
            # Zero-size ask side on xyz:NVDA
            self._timed_row(
                6,
                "hyperliquid",
                "message",
                50,
                market="xyz:NVDA",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "xyz:NVDA",
                        "time": self.t0 + 49,
                        "bbo": [{"px": "150.10", "sz": "5", "n": 1}, {"px": "150.20", "sz": "0", "n": 0}],
                    },
                },
            ),
            self._timed_row(7, "collector", "end", 60),
        ]
        capture = self._write_gz_capture("hl-bbo.ndjson.gz", rows)
        bronze = seal_bronze_capture(
            capture,
            campaign_id="hl-bbo-test",
            collector_region="tokyo",
            split_role="selection_dev",
        )
        self.assertEqual(
            bronze["markets_observed"],
            ["entropy:hip3-io:io:NVDA", "hyperliquid:core:BTC", "trade_xyz:hip3-xyz:xyz:NVDA"],
        )

        silver_dir = self.root / "hl_silver"
        silver = normalize_capture(
            capture,
            silver_dir,
            campaign_id="hl-bbo-test",
            collector_region="tokyo",
            precise_times=True,
        )
        self.assertEqual(silver["tables"]["bbo_quotes"]["rows"], 6)
        bbos = _read_gz_ndjson(silver_dir / "bbo_quotes.ndjson.gz")

        self.assertEqual((bbos[0]["venue"], bbos[0]["domain"], bbos[0]["market"]), ("hyperliquid", "core", "BTC"))
        self.assertEqual((bbos[0]["bid_px"], bbos[0]["ask_px"]), ("90000.5", "90001"))
        self.assertEqual((bbos[0]["depth_levels_bid"], bbos[0]["depth_levels_ask"]), (1, 1))
        self.assertEqual(bbos[0]["source_time_ms"], self.t0 + 9)
        self.assertEqual(bbos[0]["transport"], "ws")
        self.assertTrue(bbos[0]["tradable"])

        self.assertEqual((bbos[1]["venue"], bbos[1]["domain"], bbos[1]["market"]), ("trade_xyz", "hip3-xyz", "xyz:NVDA"))
        self.assertEqual((bbos[1]["bid_px"], bbos[1]["ask_px"]), ("150.08", "150.09"))
        self.assertEqual((bbos[1]["depth_levels_bid"], bbos[1]["depth_levels_ask"]), (1, 1))
        self.assertTrue(bbos[1]["tradable"])

        self.assertEqual((bbos[2]["venue"], bbos[2]["domain"], bbos[2]["market"]), ("entropy", "hip3-io", "io:NVDA"))
        self.assertEqual((bbos[2]["depth_levels_bid"], bbos[2]["depth_levels_ask"]), (1, 1))
        self.assertEqual((bbos[3]["venue"], bbos[3]["domain"], bbos[3]["market"]), ("entropy", "hip3-io", "io:NVDA"))
        self.assertEqual((bbos[3]["depth_levels_bid"], bbos[3]["depth_levels_ask"]), (2, 1))

        # Null bid side and missing time
        self.assertIsNone(bbos[4]["bid_px"])
        self.assertIsNone(bbos[4]["bid_sz"])
        self.assertEqual((bbos[4]["ask_px"], bbos[4]["ask_sz"]), ("90002", "2"))
        self.assertEqual((bbos[4]["depth_levels_bid"], bbos[4]["depth_levels_ask"]), (0, 1))
        self.assertIsNone(bbos[4]["source_time_ms"])
        self.assertIsNone(bbos[4]["raw_source_time"])
        self.assertFalse(bbos[4]["tradable"])

        # Zero-size ask side
        self.assertEqual((bbos[5]["bid_px"], bbos[5]["bid_sz"]), ("150.1", "5"))
        self.assertIsNone(bbos[5]["ask_px"])
        self.assertIsNone(bbos[5]["ask_sz"])
        self.assertEqual((bbos[5]["depth_levels_bid"], bbos[5]["depth_levels_ask"]), (1, 0))
        self.assertFalse(bbos[5]["tradable"])

        build_duckdb_lakehouse(silver_dir, self.root / "hl_pq", self.root / "hl.duckdb")

    def test_arcus_funding_and_ctx_normalization_and_sql(self) -> None:
        row = self._timed_row
        rows = [
            row(1, "collector", "start", 0),
            row(
                2,
                "arcus",
                "message",
                10,
                market="NVDA-USD",
                payload={
                    "type": "channel_data",
                    "channel": "funding_and_ctx",
                    "id": "NVDA-USD",
                    "contents": {
                        "ctxKind": "market_ctx",
                        "oraclePrice": "135.50",
                        "markPrice": "135.62",
                        "fundingRate": "0.000125",
                        "nextFundingAt": self.t0 + 3_600_000,
                    },
                },
            ),
            row(
                3,
                "arcus",
                "message",
                20,
                market="NVDA-USD",
                payload={
                    "type": "subscribed",
                    "channel": "funding_and_ctx",
                    "id": "NVDA-USD",
                    "contents": {
                        "ctxKind": "hourly_funding_history",
                        "fundingRates": [
                            {"time": (self.t0 - 1_800_000) * 1_000, "fundingRate": "0.000100"},
                            {"time": self.t0, "fundingRate": "-0.000050"},
                        ],
                    },
                },
            ),
            row(4, "collector", "end", 30),
        ]
        capture = self._write_gz_capture("arcus-funding-ctx.ndjson.gz", rows)
        silver_dir = self.root / "arcus_ctx_silver"
        silver = normalize_capture(
            capture,
            silver_dir,
            campaign_id="arcus-ctx-test",
            collector_region="tokyo",
            precise_times=True,
        )
        self.assertEqual(silver["tables"]["funding_and_ctx"]["rows"], 3)
        ctx_rows = _read_gz_ndjson(silver_dir / "funding_and_ctx.ndjson.gz")
        self.assertEqual(ctx_rows[0]["ctx_kind"], "market_ctx")
        self.assertEqual(ctx_rows[0]["venue"], "arcus")
        self.assertEqual(ctx_rows[0]["domain"], "mainnet")
        self.assertEqual(ctx_rows[0]["oracle_px"], "135.5")
        self.assertEqual(ctx_rows[0]["mark_px"], "135.62")
        self.assertEqual(ctx_rows[0]["funding_rate_raw"], "0.000125")
        self.assertEqual(ctx_rows[0]["funding_rate_bps"], "1.25")
        self.assertEqual(ctx_rows[0]["funding_slot_ms"], self.t0 + 3_600_000)

        self.assertEqual(ctx_rows[1]["ctx_kind"], "hourly_funding_history")
        self.assertEqual(ctx_rows[1]["source_time_ms"], self.t0 - 1_800_000)
        self.assertEqual(ctx_rows[1]["funding_rate_bps"], "1")
        self.assertEqual(ctx_rows[2]["ctx_kind"], "hourly_funding_history")
        self.assertEqual(ctx_rows[2]["source_time_ms"], self.t0)
        self.assertEqual(ctx_rows[2]["funding_rate_bps"], "-0.5")

        sql_text = generate_duckdb_sql(silver_dir, self.root / "arcus_ctx_pq")
        self.assertIn("CAST(trade_index AS BIGINT) AS trade_index", sql_text)
        self.assertIn("ORDER BY venue, domain, market, available_at_ms, sequence, trade_index", sql_text)
        duck = build_duckdb_lakehouse(silver_dir, self.root / "arcus_ctx_pq", self.root / "arcus_ctx.duckdb")
        if duck["engine"] == "python_duckdb":
            import duckdb  # type: ignore

            con = duckdb.connect(str(self.root / "arcus_ctx.duckdb"), read_only=True)
            try:
                cnt = con.execute("SELECT COUNT(*) FROM v_funding_and_ctx").fetchone()[0]
            finally:
                con.close()
            self.assertEqual(cnt, 3)

    def test_trade_index_persists_explicit_and_fallback_ordering(self) -> None:
        row = self._timed_row
        rows = [
            row(1, "collector", "start", 0),
            row(
                2,
                "arcus_trades",
                "subscribed",
                5,
                market="BTC-USD",
                payload={"type": "subscribed", "channel": "trades", "id": "BTC-USD", "contents": []},
            ),
            row(
                3,
                "arcus_trades",
                "message",
                10,
                market="BTC-USD",
                payload={
                    "type": "channel_data",
                    "channel": "trades",
                    "id": "BTC-USD",
                    "contents": [
                        {
                            "marketDisplayName": "BTC-USD",
                            "tradeId": "t-a1",
                            "side": "BUY",
                            "price": "70000.0",
                            "size": "0.1",
                            "timestamp": (self.t0 + 10) * 1000,
                            "tradeIndex": 7,
                        },
                        {
                            "marketDisplayName": "BTC-USD",
                            "tradeId": "t-a2",
                            "side": "SELL",
                            "price": "70001.0",
                            "size": "0.2",
                            "timestamp": (self.t0 + 10) * 1000,
                        },
                    ],
                },
            ),
            row(
                4,
                "lighter_trades",
                "message",
                15,
                market="0",
                payload={"channel": "trade:0", "type": "subscribed/trade", "trades": []},
            ),
            row(
                5,
                "lighter_trades",
                "message",
                20,
                market="0",
                payload={
                    "channel": "trade:0",
                    "type": "update/trade",
                    "trades": [
                        {
                            "market_id": 0,
                            "trade_id": 9001,
                            "is_maker_ask": True,
                            "price": "3000.5",
                            "size": "1.0",
                            "timestamp": self.t0 + 20,
                            "trade_index": 42,
                        },
                        {
                            "market_id": 0,
                            "trade_id": 9002,
                            "is_maker_ask": False,
                            "price": "3000.0",
                            "size": "0.5",
                            "timestamp": self.t0 + 20,
                        },
                    ],
                },
            ),
            row(6, "collector", "end", 30),
        ]
        capture = self._write_gz_capture("trades-idx.ndjson.gz", rows)
        silver_dir = self.root / "trades_idx_silver"
        normalize_capture(
            capture,
            silver_dir,
            campaign_id="trades-idx-test",
            collector_region="tokyo",
            precise_times=True,
        )
        trades = _read_gz_ndjson(silver_dir / "public_trades.ndjson.gz")
        self.assertEqual([t["trade_id"] for t in trades], ["t-a1", "t-a2", "9001", "9002"])
        self.assertEqual([t["trade_index"] for t in trades], [7, 1, 42, 1])

    def test_w29_same_ms_collision_audit_deterministic_sql_and_repair_cli(self) -> None:
        row = self._timed_row
        # Place two tradable BBO updates in the same millisecond (avail_ms = self.t0 + 10 + 1)
        # via identical offset_ms=10 and advancing sub-ms avail_sub_ns timestamps.
        rows = [
            row(1, "collector", "start", 0),
            row(
                2,
                "hyperliquid",
                "message",
                10,
                avail_sub_ns=100_000,
                market="BTC",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "BTC",
                        "time": self.t0 + 10,
                        "bbo": [{"px": "100.0", "sz": "2.0", "n": 1}, {"px": "100.2", "sz": "3.0", "n": 1}],
                    },
                },
            ),
            row(
                3,
                "hyperliquid",
                "message",
                10,
                avail_sub_ns=400_000,
                market="BTC",
                payload={
                    "channel": "bbo",
                    "data": {
                        "coin": "BTC",
                        "time": self.t0 + 10,
                        "bbo": [{"px": "101.0", "sz": "4.0", "n": 1}, {"px": "101.2", "sz": "5.0", "n": 1}],
                    },
                },
            ),
            row(4, "collector", "end", 300),
        ]
        capture = self._write_gz_capture("w29-collision.ndjson.gz", rows)
        sql_preview = deterministic_bbo_bucket_sql("read_parquet(['x.parquet'])", bucket_ms=250)
        self.assertNotIn("arg_min(", sql_preview)
        self.assertIn("QUALIFY ROW_NUMBER() OVER", sql_preview)
        self.assertIn("ORDER BY available_at_ms ASC, sequence ASC", sql_preview)

        staging = self.root / "w29_repair_silver"
        receipt = repair_window_lakehouse(
            capture,
            staging_dir=staging,
            campaign_id="tokyo-crypto-20261128T000000Z-w29",
            collector_region="tokyo",
            precise_times=True,
            bucket_ms=250,
            parquet_root=self.root / "w29_pq",
            db_path=self.root / "w29.duckdb",
            require_duckdb=False,
        )
        self.assertEqual(receipt["artifact_kind"], "silver_window_repair_receipt")
        self.assertTrue(receipt["trade_index_persisted"])
        audit = receipt["same_ms_bbo_audit"]
        self.assertEqual(audit["tradable_rows_scanned"], 2)
        self.assertEqual(audit["same_ms_collision_buckets"], 1)
        self.assertEqual(audit["same_ms_divergent_quote_buckets"], 1)
        self.assertEqual(audit["deterministic_order_key"], ["available_at_ms", "sequence"])
        self.assertTrue((staging / "repair_manifest.json").exists())

        # Verify standalone audit helper and CLI entrypoint (`repair-window`).
        direct_audit = audit_same_ms_bbo_collisions(staging / "bbo_quotes.ndjson.gz", bucket_ms=250)
        self.assertEqual(direct_audit, audit)

        cli_staging = self.root / "w29_repair_cli_silver"
        proc = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).with_name("quant_lakehouse.py")),
                "repair-window",
                str(capture),
                "--staging-dir",
                str(cli_staging),
                "--campaign-id",
                "tokyo-crypto-20261128T000000Z-w29",
                "--collector-region",
                "tokyo",
                "--precise-times",
                "--bucket-ms",
                "250",
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        cli_receipt = json.loads(proc.stdout)
        self.assertEqual(cli_receipt["same_ms_bbo_audit"], audit)
        self.assertTrue((cli_staging / "repair_manifest.json").exists())

    def test_normalize_mid_failure_retry_preexisting_and_concurrent_publish(self) -> None:
        row = self._timed_row
        meta = {"campaign_id": "staging-retry-test", "collector_region": "tokyo"}
        bad_rows = [
            row(1, "hyperliquid", "connected", 0),
            row(2, "lighter", "clock_probe", 10, payload={"bad": True}, request_sent_at_ms=self.t0 + 50),
            row(3, "collector", "end", 20),
        ]
        good_rows = [
            row(1, "hyperliquid", "connected", 0),
            row(2, "collector", "end", 20),
        ]
        bad_src = self._write_gz_capture("bad-mid-fail.ndjson.gz", bad_rows)
        good_src = self._write_gz_capture("good-retry.ndjson.gz", good_rows)
        silver = self.root / "silver-retry"

        # 1. Mid-stream validation failure cleans staging and leaves destination absent for retry.
        with self.assertRaisesRegex(ValueError, "invalid clock probe request bracket"):
            normalize_capture(bad_src, silver, precise_times=True, **meta)
        self.assertFalse(os.path.lexists(silver))
        self.assertEqual([p.name for p in self.root.glob(".silver-retry.staging.*")], [])

        # 2. Same-path retry with valid input succeeds cleanly.
        summary = normalize_capture(good_src, silver, precise_times=True, **meta)
        self.assertEqual(summary["tables"]["feed_lifecycle"]["rows"], 2)
        self.assertTrue((silver / "silver_manifest.json").is_file())
        self.assertEqual([p.name for p in self.root.glob(".silver-retry.staging.*")], [])

        # 3. Pre-existing finished output is refused and preserved intact.
        before_manifest = (silver / "silver_manifest.json").read_bytes()
        with self.assertRaises(FileExistsError):
            normalize_capture(good_src, silver, precise_times=True, **meta)
        self.assertEqual((silver / "silver_manifest.json").read_bytes(), before_manifest)
        self.assertEqual([p.name for p in self.root.glob(".silver-retry.staging.*")], [])

        # 4. Concurrent normalization to the same destination: exactly one succeeds, zero debris.
        race_silver = self.root / "silver-concurrent"
        barrier = threading.Barrier(2)
        outcomes: list[str] = []
        lock = threading.Lock()

        def worker() -> None:
            barrier.wait()
            try:
                normalize_capture(good_src, race_silver, precise_times=True, **meta)
                res = "ok"
            except FileExistsError:
                res = "exists"
            with lock:
                outcomes.append(res)

        threads = [threading.Thread(target=worker) for _ in range(2)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertEqual(sorted(outcomes), ["exists", "ok"])
        self.assertTrue((race_silver / "silver_manifest.json").is_file())
        self.assertEqual([p.name for p in self.root.glob(".silver-concurrent.staging.*")], [])

    def test_normalize_provenance_atomic_duckdb_replace_and_catalog_snapshot(self) -> None:
        rows = [
            self._timed_row(1, "hyperliquid", "connected", 0),
            self._timed_row(2, "collector", "end", 20),
        ]
        src = self._write_gz_capture("prov.ndjson.gz", rows)
        bronze_sha = sha256(src.read_bytes()).hexdigest()
        silver = self.root / "silver-prov"
        summary = normalize_capture(
            src,
            silver,
            campaign_id="tokyo-rwa-20261229-w35",
            collector_region="tokyo",
            precise_times=True,
            split_role="selection_dev",
            bronze_capture_sha256=bronze_sha,
        )
        self.assertEqual(summary["split_role"], "selection_dev")
        self.assertEqual(summary["bronze_capture_sha256"], bronze_sha)

        parquet_root = self.root / "parquet"
        db_path = self.root / "lakehouse.duckdb"
        db_path.write_bytes(b"ORIGINAL_DB")

        # Simulated CLI DuckDB failure must leave existing live db_path untouched and clean tmp files.
        with mock.patch("quant_lakehouse.shutil.which", return_value="/usr/bin/duckdb"), mock.patch(
            "quant_lakehouse.subprocess.run", side_effect=subprocess.CalledProcessError(1, "duckdb")
        ), mock.patch.dict(sys.modules, {"duckdb": None}):
            with self.assertRaises(subprocess.CalledProcessError):
                build_duckdb_lakehouse(silver, parquet_root, db_path, memory_limit="2GB", threads=2)
        self.assertEqual(db_path.read_bytes(), b"ORIGINAL_DB")
        self.assertEqual(list(self.root.glob(".lakehouse.duckdb.tmp.*")), [])

        # Simulated CLI DuckDB success writes into tmp_db, swaps atomically, and emits parquet_manifest.
        shard = (
            parquet_root
            / "feed_lifecycle"
            / "collector_region=tokyo"
            / "venue=hyperliquid"
            / "utc_date=2027-01-15"
            / "campaign_id=tokyo-rwa-20261229-w35"
            / "data_0.parquet"
        )
        seen_sql: list[str] = []

        def fake_cli(cmd: list[str], *, input: bytes, check: bool) -> subprocess.CompletedProcess:
            seen_sql.append(input.decode("utf-8"))
            Path(cmd[1]).write_bytes(b"UPDATED_DB")
            shard.parent.mkdir(parents=True, exist_ok=True)
            shard.write_bytes(b"PAR1fake")
            return subprocess.CompletedProcess(cmd, 0)

        with mock.patch("quant_lakehouse.shutil.which", return_value="/usr/bin/duckdb"), mock.patch(
            "quant_lakehouse.subprocess.run", side_effect=fake_cli
        ), mock.patch.dict(sys.modules, {"duckdb": None}):
            res = build_duckdb_lakehouse(silver, parquet_root, db_path, memory_limit="2GB", threads=2)
        self.assertEqual(db_path.read_bytes(), b"UPDATED_DB")
        self.assertIn("SET memory_limit = '2GB';", seen_sql[0])
        self.assertIsNotNone(res["parquet_manifest_path"])
        pm = json.loads(Path(res["parquet_manifest_path"]).read_text(encoding="utf-8"))
        self.assertEqual(pm["split_role"], "selection_dev")
        self.assertEqual(pm["bronze_capture_sha256"], bronze_sha)
        self.assertEqual(pm["file_count"], 1)

        # Immutable 00_catalog snapshot locks shards, rejects sealed holdout mix, and detects tampering.
        with self.assertRaisesRegex(ValueError, "refusing sealed holdout"):
            create_catalog_snapshot(
                parquet_root,
                "bad-snap",
                campaign_ids=["tokyo-rwa-20261229-w41"],
                split_role="selection_dev",
            )
        snap = create_catalog_snapshot(
            parquet_root,
            "dev-snap-v1",
            campaign_ids=["tokyo-rwa-20261229-w35"],
            split_role="selection_dev",
        )
        snap_path = Path(snap["snapshot_path"])
        self.assertTrue(snap_path.is_file())
        verified = verify_catalog_snapshot(snap_path, parquet_root)
        self.assertTrue(verified["verified"])
        with self.assertRaises(FileExistsError):
            create_catalog_snapshot(
                parquet_root,
                "dev-snap-v1",
                campaign_ids=["tokyo-rwa-20261229-w35"],
                split_role="selection_dev",
            )
        shard.write_bytes(b"PAR1tampered")
        with self.assertRaisesRegex(ValueError, "integrity mismatch"):
            verify_catalog_snapshot(snap_path, parquet_root)


if __name__ == "__main__":
    unittest.main()
