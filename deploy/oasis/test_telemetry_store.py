"""Unit tests for telemetry_store. Run: python3 -m unittest discover deploy/oasis"""

from __future__ import annotations

import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import alerts, monitor, sync_monitor_env, telemetry_store
    from .telemetry_store import TelemetryStore, apply_fill, prune_telemetry_dir
else:
    import alerts
    import monitor
    import sync_monitor_env
    import telemetry_store
    from telemetry_store import TelemetryStore, apply_fill, prune_telemetry_dir


def _exec_safe_tempdir():
    import sys

    scripts_dir = str(Path(__file__).resolve().parents[2] / "scripts")
    if scripts_dir not in sys.path:
        sys.path.insert(0, scripts_dir)
    from _test_tmp import exec_safe_tempdir

    return exec_safe_tempdir(Path(__file__).resolve().parent)


def fill(ts, side, price, size, fee, trade_id, coid=1, remaining=0.0, fee_source=None):
    """A Lighter fill line; without `fee_source` it is a legacy writer's."""
    record = {"type": "order", "ts_ms": ts, "kind": "filled", "client_order_id": coid,
              "order_index": 9, "side": side, "fill_price": price, "fill_size": size,
              "fee": fee, "trade_id": trade_id, "remaining": remaining}
    if fee_source is not None:
        record["fee_source"] = fee_source
    return record


class AverageCostTest(unittest.TestCase):
    def test_open_add_reduce_flip(self):
        pos, avg, r = apply_fill(0.0, 0.0, 1, 100.0, 1.0)
        self.assertEqual((pos, avg, r), (1.0, 100.0, 0.0))
        pos, avg, r = apply_fill(pos, avg, 1, 110.0, 1.0)
        self.assertAlmostEqual(avg, 105.0)
        pos, avg, r = apply_fill(pos, avg, -1, 115.0, 0.5)
        self.assertAlmostEqual(r, 5.0)
        self.assertAlmostEqual(pos, 1.5)
        pos, avg, r = apply_fill(pos, avg, -1, 95.0, 2.0)
        self.assertAlmostEqual(r, -15.0)
        self.assertAlmostEqual(pos, -0.5)
        self.assertAlmostEqual(avg, 95.0)
        pos, avg, r = apply_fill(pos, avg, 1, 90.0, 0.5)
        self.assertAlmostEqual(r, 2.5)
        self.assertEqual((pos, avg), (0.0, 0.0))


class StoreTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.file = self.dir / "s1.jsonl"
        self.store = TelemetryStore(":memory:", self.dir)

    def tearDown(self):
        self.store.db.close()
        self.tmp.cleanup()

    def write(self, *records, partial=""):
        with self.file.open("a") as handle:
            for record in records:
                handle.write(json.dumps(record) + "\n")
            handle.write(partial)

    def test_round_trip_summary_and_idempotent_reingest(self):
        self.write({"type": "session", "ts_ms": 1000, "network": "Mainnet", "exchange": "lighter",
                    "symbol": "ETH", "market_id": 0, "account": 7},
                   {"type": "order", "ts_ms": 1100, "kind": "created", "client_order_id": 1,
                    "order_index": 9, "side": "buy", "price": 2000.0, "size": 0.1},
                   {"type": "order", "ts_ms": 1150, "kind": "created", "client_order_id": 2,
                    "order_index": 10, "side": "sell", "price": 2010.0, "size": 0.1},
                   fill(1200, "buy", 2000.0, 0.1, 0.02, 501),
                   fill(1300, "sell", 2010.0, 0.1, -0.01, 502, coid=2),
                   fill(1300, "sell", 2010.0, 0.1, -0.01, 502, coid=2),  # duplicate trade id
                   {"type": "snapshot", "ts_ms": 1400, "equity": 1001.0, "session_start_equity": 1000.0,
                    "mid": 2005.0, "dropped": 0})
        self.assertEqual(self.store.ingest(), 7)
        self.assertEqual(self.store.ingest(), 0)
        summary = self.store.summary(now_ms=2000)
        session = summary["session"]
        self.assertEqual(session["fills"], 2)
        self.assertAlmostEqual(session["realized"], 1.0)
        self.assertAlmostEqual(session["fees"], 0.01)
        self.assertAlmostEqual(session["net_pnl"], 0.99)
        self.assertAlmostEqual(session["volume"], 401.0)
        self.assertAlmostEqual(session["equity_change"], 1.0)
        self.assertEqual(session["open_orders"], 0)
        self.assertAlmostEqual(summary["windows"]["all"]["rebates"], 0.01)
        self.assertEqual(summary["windows"]["all"]["win_rate"], 1.0)
        orders = {o["client_order_id"]: o for o in self.store.orders(status="all")}
        self.assertEqual(orders[1]["status"], "filled")
        self.assertAlmostEqual(orders[1]["price"], 2000.0)
        self.assertEqual(len(self.store.fills()), 2)

    def test_zero_cursor_is_an_exclusive_bound_for_both_ledgers(self):
        self.write({"type": "session", "ts_ms": 1}, fill(2, "buy", 10, 1, 0, 1),
                   {"type": "hedge_fill", "ts_ms": 2, "side": "sell", "price": 10,
                    "size": 1, "client_order_id": "synthetic"})
        self.store.ingest()
        for query in (self.store.fills, self.store.hedge_fills):
            self.assertEqual(len(query(before_ms=3)), 1)
            self.assertEqual(query(before_ms=2), [])
            self.assertEqual(query(before_ms=0), [])

    def test_held_history_stays_out_of_console_queries_but_preserves_evidence(self):
        self.write({"type": "session", "ts_ms": 1}, fill(2, "buy", 10, 1, 0, 1),
                   {"type": "hedge_fill", "ts_ms": 2, "side": "sell", "price": 10,
                    "size": 1, "client_order_id": "synthetic"})
        self.store.ingest()
        self.store.db.execute("INSERT INTO held_history VALUES ('s1')")
        self.assertEqual(self.store.sessions(), [])
        self.assertEqual(self.store.summary()["windows"]["all"]["fills"], 0)
        self.assertEqual(self.store.pnl_series()["pnl"], [])
        for query in (self.store.summary, self.store.pnl_series):
            with self.assertRaisesRegex(ValueError, "unknown session"):
                query(session_id="s1")
        self.assertEqual(self.store.orders("all", session_id="s1"), [])
        for query in (self.store.fills, self.store.hedge_fills):
            self.assertEqual(query(), [])
            self.assertEqual(query(session_id="s1"), [])
        self.store.db.execute("DELETE FROM held_history")
        self.assertEqual(len(self.store.fills()), 1)
        self.assertEqual(len(self.store.hedge_fills()), 1)
        self.assertEqual(len(self.store.orders("all")), 1)

    def test_queue_events_hold_their_checkpoint_without_claiming_inventory(self):
        self.write({"type": "session", "ts_ms": 1000})
        for event in ("fill", "markout", "session_summary"):
            path = self.dir / f"queue_{event}.jsonl"
            path.write_text(json.dumps({"event": event, "ts_ms": 2000}) + "\n")
        with self.assertLogs(telemetry_store.__name__) as logs:
            self.assertEqual(self.store.ingest(), 1)
        self.assertEqual(len(logs.output), 3)
        latest = self.store.latest_session()
        assert latest is not None
        self.assertEqual(latest["session_id"], "s1")
        units = self.store.alert_summary(3000)["unit_sessions"]
        self.assertEqual(units["aleph-tx-live"]["session"]["session_id"], "s1")
        offsets = self.store.ingested_offsets()
        for event in ("fill", "markout", "session_summary"):
            self.assertEqual(offsets[f"queue_{event}.jsonl"][1], 0)
        with patch.object(telemetry_store, "_read_record_batch", wraps=telemetry_store._read_record_batch) as read:
            self.write({"type": "stopped", "ts_ms": 4000})
            self.assertEqual(self.store.ingest(), 1)
            self.assertEqual(read.call_count, 1)
        inventory = self.store.session("s1")
        assert inventory is not None
        self.assertEqual(inventory["stopped_ms"], 4000)
        restored = self.dir / "restored"
        restored.write_text(json.dumps({"type": "session", "ts_ms": 5000}) + "\n")
        restored.replace(self.dir / "queue_fill.jsonl")
        self.assertEqual(self.store.ingest(), 1)
        recovered = self.store.session("queue_fill")
        assert recovered is not None
        self.assertEqual(recovered["started_ms"], 5000)

    def test_already_consumed_queue_files_do_not_claim_alerts_or_become_prunable(self):
        db = self.dir / "previous.db"
        legacy = TelemetryStore(db, self.dir)
        paths = {}
        try:
            self.write({"type": "session", "ts_ms": 1})
            legacy.ingest()
            # Reproduce the old reader's committed rows, including a malformed
            # prefix and mixed files with Queue events around a stop.
            start = {"type": "session", "ts_ms": 2}
            event = {"event": "fill", "ts_ms": 3}
            stop = {"type": "stopped", "ts_ms": 4}
            for sid, records in (("raw", (event,)), ("tail", (start, stop, event)), ("mixed", (start, event, stop))):
                path = self.dir / f"{sid}.jsonl"
                with path.open("wb") as handle:
                    if sid == "raw":
                        handle.write(b"bad\n")
                    for record in records:
                        legacy._apply(sid, handle.tell(), record)
                        handle.write(json.dumps(record).encode() + b"\n")
                size = path.stat().st_size
                paths[path] = size
                legacy.db.execute("INSERT INTO ingest_offsets VALUES (?,?,?)", (path.name, path.stat().st_ino, size))
        finally:
            legacy.db.close()
        now = self.file.stat().st_mtime + 100_000
        for cap in (-1, 0):
            upgraded = TelemetryStore(db, self.dir)
            try:
                self.assertEqual(upgraded.ingest(), 0)
                current = upgraded.alert_summary(1000)["unit_sessions"]["aleph-tx-live"]["session"]
                self.assertEqual(current["session_id"], "s1")
                stats = telemetry_store.prune_telemetry_dir(
                    self.dir, max_age_days=1 if cap < 0 else 0, max_total_bytes=cap,
                    now_secs=now, require_ingested=True,
                    ingested_offsets=upgraded.ingested_offsets(),
                )
                self.assertEqual(set(stats["skipped_uningested"]), {path.name for path in paths})
                self.assertEqual(upgraded.prune_expired(retention_days=1, now_ms=100_000_000)["sessions"], 0)
                for path, offset in paths.items():
                    self.assertTrue(path.exists())
                    prior = upgraded.db.execute("SELECT offset FROM ingest_offsets WHERE file=?", (path.name,))
                    self.assertEqual(prior.fetchone()[0], offset)
                    with path.open("a") as out:
                        out.write('{"event":"session_summary"}\n')
            finally:
                upgraded.db.close()

    def test_prune_tolerates_consumed_corrupt_line_but_still_scans_to_eof(self):
        regular = b'{"type":"session","ts_ms":1}\n{damaged\n{"type":"stopped","ts_ms":2}\n'
        for days, cap in ((1, -1), (0, 0)):
            path = self.dir / f"regular{days}.jsonl"
            path.write_bytes(regular)
            self.assertEqual(self.store.ingest(), 2)
            offsets = self.store.ingested_offsets()
            self.assertEqual(offsets[path.name], (path.stat().st_ino, len(regular)))
            result = telemetry_store.prune_telemetry_dir(
                self.dir, max_age_days=days, max_total_bytes=cap, now_secs=path.stat().st_mtime + 100_000,
                ingested_offsets=offsets, require_ingested=True,
            )
            self.assertEqual(result["deleted"], [path.name])
        self.assertEqual(self.store.corrupt_lines, 2)

        # A legacy EOF checkpoint alone cannot identify an unreadable file
        # or rule out a later Queue event, partial line, or oversized record.
        for payload in (b"{damaged\n", b'{"event":"unknown"}\n{damaged\n', b'{"type":1}\n{damaged\n',
                        regular + b'{"event":"fill"}\n', regular + b"partial", regular + b"x" * 64 + b"\n"):
            self.file.write_bytes(payload)
            st = self.file.stat()
            with patch.object(telemetry_store, "MAX_RECORD_BYTES", 64):
                result = telemetry_store.prune_telemetry_dir(
                    self.dir, max_age_days=1, now_secs=st.st_mtime + 100_000,
                    ingested_offsets={self.file.name: (st.st_ino, st.st_size)}, require_ingested=True,
                )
            self.assertEqual(result["skipped_uningested"], [self.file.name])
            self.assertEqual(self.file.read_bytes(), payload)

    def test_verified_prune_keeps_truncated_file_even_on_record_boundary(self):
        first = b'{"type":"session","ts_ms":1}\n'
        self.file.write_bytes(first + b'{"type":"stopped","ts_ms":2}\n')
        self.assertEqual(self.store.ingest(), 2)
        for prefix in (first, b""):
            self.file.write_bytes(prefix)
            self.assertEqual(self.store.ingest(), 0)
            result = telemetry_store.prune_telemetry_dir(
                self.dir, max_age_days=1, now_secs=self.file.stat().st_mtime + 100_000,
                ingested_offsets=self.store.ingested_offsets(), require_ingested=True,
            )
            self.assertEqual(result["skipped_uningested"], [self.file.name])
            self.assertEqual(self.file.read_bytes(), prefix)

    def test_prune_rechecks_only_candidates_including_deep_queue_records(self):
        normal = b'{"type":"snapshot","ts_ms":2}\n' * 200
        self.file.write_bytes(normal + b'{"event":"fill"}\n' + normal)
        stats = self.file.stat()
        offsets = {self.file.name: (stats.st_ino, stats.st_size)}
        now = stats.st_mtime + 100_000
        with patch.object(telemetry_store, "_is_queue_event", side_effect=AssertionError("not a candidate")):
            telemetry_store.prune_telemetry_dir(self.dir, now_secs=now, ingested_offsets=offsets)
        for days, cap in ((1, -1), (0, 0)):
            result = telemetry_store.prune_telemetry_dir(
                self.dir, max_age_days=days, max_total_bytes=cap, now_secs=now, ingested_offsets=offsets,
            )
            self.assertEqual(result["skipped_uningested"], [self.file.name])
            self.assertTrue(self.file.exists())

    def test_verified_prune_detects_replacement_append_and_mtime_change_during_scan(self):
        import os

        for mutation in ("replace", "append", "touch"):
            self.file.write_bytes(b'{"type":"session"}\n')
            original = self.file.stat()

            def change(record, mutation=mutation, original=original):
                if mutation == "touch":
                    os.utime(self.file, ns=(original.st_atime_ns, original.st_mtime_ns + 1_000_000_000))
                else:
                    if mutation == "replace":
                        replacement = self.dir / "replacement"
                        replacement.write_bytes(self.file.read_bytes())
                        replacement.replace(self.file)
                    else:
                        self.write({"event": "fill"})
                    os.utime(self.file, ns=(original.st_atime_ns, original.st_mtime_ns))
                return False

            with patch.object(telemetry_store, "_is_queue_event", side_effect=change):
                result = telemetry_store.prune_telemetry_dir(
                    self.dir, max_age_days=1, now_secs=original.st_mtime + 100_000,
                    ingested_offsets={self.file.name: (original.st_ino, original.st_size)},
                )
            self.assertEqual(result["skipped_uningested"], [self.file.name], mutation)
            self.assertTrue(self.file.exists())

    def test_history_probe_failure_holds_eof_until_another_reader_can_verify(self):
        db = self.dir / "previous.db"
        self.write({"type": "session", "ts_ms": 1})
        legacy = TelemetryStore(db, self.dir)
        try:
            legacy.ingest()
        finally:
            legacy.db.close()
        with patch.object(Path, "open", side_effect=PermissionError):
            unavailable = TelemetryStore(db, self.dir)
        try:
            self.assertIsNone(unavailable.latest_session_for_unit("aleph-tx-live"))
            self.assertNotIn(self.file.name, unavailable.ingested_offsets())
            (self.dir / "other.jsonl").write_text('{"type":"session","ts_ms":2}\n')
            self.assertEqual(unavailable.ingest(), 1)
        finally:
            unavailable.db.close()
        recovered = TelemetryStore(db, self.dir)
        try:
            self.assertIn(self.file.name, recovered.ingested_offsets())
        finally:
            recovered.db.close()

    def test_mixed_file_keeps_the_consumed_prefix_and_cannot_be_pruned(self):
        self.write({"type": "session", "ts_ms": 1000})
        prefix = self.file.stat().st_size
        self.write({"event": "fill", "ts_ms": 2000}, {"type": "stopped", "ts_ms": 3000})
        with self.assertLogs(telemetry_store.__name__):
            self.assertEqual(self.store.ingest(), 1)
        offsets = self.store.ingested_offsets()
        self.assertEqual(offsets[self.file.name][1], prefix)
        stats = telemetry_store.prune_telemetry_dir(
            self.dir, max_age_days=1, now_secs=self.file.stat().st_mtime + 100_000,
            require_ingested=True, ingested_offsets=offsets,
        )
        self.assertEqual(stats["skipped_uningested"], ["s1.jsonl"])
        self.assertTrue(self.file.exists())

    def test_lighter_alerts_accept_legacy_or_owned_sessions_only(self):
        for ts, unit in enumerate((None, "aleph-tx-live", "aleph-tx-live.service"), start=1):
            self.file = self.dir / f"live_{ts}.jsonl"
            self.write({"type": "session", "ts_ms": ts, "exchange": "lighter_robinhood", "systemd_unit": unit})
            self.store.ingest()
            inventory = self.store.latest_session_for_unit("aleph-tx-live")
            assert inventory is not None
            self.assertEqual(inventory["session_id"], self.file.stem)
        for index, exchange in enumerate((None, "lighter", "lighter_robinhood")):
            self.file = self.dir / f"other_{index}.jsonl"
            self.write({"type": "session", "ts_ms": 100 + index, "exchange": exchange, "systemd_unit": "another-unit"})
            self.store.ingest()
            inventory = self.store.latest_session_for_unit("aleph-tx-live")
            latest = self.store.latest_session()
            assert inventory is not None and latest is not None
            self.assertEqual(inventory["session_id"], "live_3")
            self.assertEqual(latest["session_id"], self.file.stem)

    def test_stopped_requires_session_and_keeps_latest_observation_on_replay(self):
        self.write({"type": "stopped", "ts_ms": 1})
        self.assertEqual(self.store.ingest(), 1)
        self.assertIsNone(self.store.session("s1"))
        self.write({"type": "session", "ts_ms": 10},
                   {"type": "snapshot", "ts_ms": 40},
                   {"type": "stopped", "ts_ms": 30},
                   {"type": "stopped", "ts_ms": 30})
        self.assertEqual(self.store.ingest(), 4)
        self.assertEqual(self.store.ingest(), 0)
        row = self.store.session("s1")
        assert row is not None
        self.assertEqual((row["last_ms"], row["stopped_ms"]), (40, 30))
        self.assertEqual(self.store.ingested_offsets()[self.file.name][1], self.file.stat().st_size)

    def test_partial_line_waits_for_newline(self):
        self.write({"type": "session", "ts_ms": 1, "symbol": "ETH"}, partial='{"type":"order","ts')
        self.assertEqual(self.store.ingest(), 1)
        with self.file.open("a") as handle:
            handle.write('_ms":5,"kind":"stream_lost"}\n')
        self.assertEqual(self.store.ingest(), 1)
        latest = self.store.latest_session()
        assert latest is not None
        self.assertEqual(latest["stream_lost"], 1)

    def test_ingest_finishes_one_long_record_and_waits_for_a_partial_line(self):
        self.write({"type": "session", "network": "test", "padding": "x" * 150})
        first_end = self.file.stat().st_size
        order = json.dumps({"type": "order", "kind": "stream_lost", "padding": "x" * 100})
        self.write(partial=order)
        self.assertEqual(self.store.ingest(max_bytes=32), 1)
        self.assertEqual(self.store.ingested_offsets()[self.file.name][1], first_end)
        self.assertEqual(self.store.ingest(max_bytes=32), 0)
        self.write(partial="\n")
        self.assertEqual(self.store.ingest(max_bytes=32), 1)
        self.assertEqual(self.store.ingested_offsets()[self.file.name][1], self.file.stat().st_size)
        self.assertEqual(self.store.ingest(max_bytes=32), 0)
        session = self.store.session("s1")
        assert session is not None
        self.assertEqual(session["stream_lost"], 1)

    def test_oversize_record_keeps_checkpoint_and_other_files_progress(self):
        self.write({"type": "session"})
        first_end = self.file.stat().st_size
        self.write({"type": "snapshot", "padding": "sensitive-row-body" * 15})
        self.assertEqual(self.store.ingest(max_bytes=first_end), 1)
        (self.dir / "s2.jsonl").write_bytes(b'{"type":"session"}\n')
        with patch.object(telemetry_store, "MAX_RECORD_BYTES", 64), self.assertLogs(telemetry_store.__name__) as logs:
            self.assertEqual(self.store.ingest(max_bytes=1024), 1)
        self.assertIn("s1.jsonl", logs.output[0])
        self.assertIn(str(first_end), logs.output[0])
        self.assertNotIn("sensitive-row-body", logs.output[0])
        self.assertEqual(self.store.ingested_offsets()[self.file.name][1], first_end)
        self.assertIsNotNone(self.store.session("s2"))

    def test_pnl_series_is_cumulative(self):
        self.write({"type": "session", "ts_ms": 0, "symbol": "ETH"},
                   fill(10_000, "buy", 100.0, 1.0, 0.0, 1),
                   fill(70_000, "sell", 101.0, 1.0, 0.0, 2),
                   fill(130_000, "buy", 100.0, 1.0, 0.0, 3),
                   fill(190_000, "sell", 102.0, 1.0, 0.0, 4))
        self.store.ingest()
        series = self.store.pnl_series("1m")["pnl"]
        self.assertEqual([row["cumulative"] for row in series], [0.0, 1.0, 1.0, 3.0])

    def test_pnl_series_nulls_pnl_when_the_arcus_primary_ledger_is_missing(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "arcus_xyz_basis"},
                   fill(10_000, "buy", 100.0, 1.0, 0.0, 1),
                   fill(70_000, "sell", 101.0, 1.0, 0.0, 2),
                   {"type": "snapshot", "ts_ms": 75_000, "equity": 1001.0, "session_start_equity": 1000.0})
        self.store.ingest()
        window = self.store.summary(now_ms=200_000, session_id="s1")["windows"]["all"]
        self.assertIsNone(window["net_pnl"])
        # The series must agree with the window, scoped and unscoped alike.
        for series in (self.store.pnl_series("1m", session_id="s1"), self.store.pnl_series("1m")):
            self.assertEqual([row["net"] for row in series["pnl"]], [None, None])
            self.assertEqual([row["cumulative"] for row in series["pnl"]], [None, None])
            # Volume, fills and equity are not PnL and stay reported.
            self.assertEqual([row["fills"] for row in series["pnl"]], [1, 1])
            self.assertEqual([row["volume"] for row in series["pnl"]], [100.0, 101.0])
            self.assertEqual([row["equity"] for row in series["equity"]], [1001.0])

    def test_pnl_series_keeps_pnl_for_a_scoped_session_without_an_arcus_gap(self):
        (self.dir / "s2.jsonl").write_text("".join(json.dumps(r) + "\n" for r in (
            {"type": "session", "ts_ms": 500, "exchange": "arcus_xyz_basis"},
            fill(5_000, "buy", 50.0, 1.0, 0.0, 9))))
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter"},
                   fill(10_000, "buy", 100.0, 1.0, 0.0, 1),
                   fill(70_000, "sell", 101.0, 1.0, 0.0, 2))
        self.store.ingest()
        scoped = self.store.pnl_series("1m", session_id="s1")["pnl"]
        self.assertEqual([row["net"] for row in scoped], [0.0, 1.0])
        self.assertEqual([row["cumulative"] for row in scoped], [0.0, 1.0])
        # Unscoped, the window spans the Arcus session, so its PnL is unknown.
        self.assertEqual([row["cumulative"] for row in self.store.pnl_series("1m")["pnl"]], [None, None])

        later = self.store.pnl_series("1m", since_ms=60_000)
        self.assertEqual([row["net"] for row in later["pnl"]], [1.0])
        self.assertEqual([row["cumulative"] for row in later["pnl"]], [None])
        self.assertTrue(later["cumulative_ledger_missing"])
        empty_arcus = self.store.pnl_series("1m", since_ms=60_000, session_id="s2")
        self.assertFalse(empty_arcus["pnl"])
        self.assertTrue(empty_arcus["cumulative_ledger_missing"])
        self.assertFalse(self.store.pnl_series("1m", session_id="s1")["cumulative_ledger_missing"])

    def test_replaced_file_does_not_reapply_fills_or_event_counters(self):
        self.write({"type": "session", "ts_ms": 1},
                   fill(2, "buy", 100.0, 1.0, 0.1, 0),
                   {"type": "order", "ts_ms": 3, "kind": "stream_lost"},
                   {"type": "order", "ts_ms": 4, "kind": "rejected", "client_order_id": 2})
        self.store.ingest()
        before = self.store.latest_session()
        replacement = self.dir / "replacement"
        replacement.write_bytes(self.file.read_bytes())
        replacement.replace(self.file)
        self.store.ingest()
        self.assertEqual(self.store.latest_session(), before)
        self.assertEqual(len(self.store.fills()), 1)

        # An explicit full replay is also idempotent for every event kind.
        self.store.db.execute("DELETE FROM ingest_offsets")
        self.store.ingest()
        self.assertEqual(self.store.latest_session(), before)

    def test_existing_checkpoint_survives_upgrade_and_inode_change(self):
        self.write({"type": "session", "ts_ms": 1},
                   {"type": "order", "ts_ms": 2, "kind": "stream_lost"})
        self.store.ingest()
        # Old databases had a file checkpoint but no per-record registry.
        self.store.db.execute("DELETE FROM ingest_records")
        replacement = self.dir / "replacement"
        replacement.write_bytes(self.file.read_bytes())
        replacement.replace(self.file)
        self.write({"type": "order", "ts_ms": 3, "kind": "stream_lost"})
        self.store.ingest()
        latest = self.store.latest_session()
        assert latest is not None
        self.assertEqual(latest["stream_lost"], 2)

    def test_integer_identifiers_are_not_rounded_through_float(self):
        first = 2**53
        self.write({"type": "session", "ts_ms": 1},
                   fill(2, "buy", 100.0, 1.0, 0.0, first, coid=first),
                   fill(3, "sell", 101.0, 1.0, 0.0, first + 1, coid=first + 1))
        self.store.ingest()
        self.assertEqual({r["trade_id"] for r in self.store.fills()}, {first, first + 1})
        self.assertEqual({r["client_order_id"] for r in self.store.orders("all")},
                         {first, first + 1})
        latest = self.store.latest_session()
        assert latest is not None
        self.assertAlmostEqual(latest["realized"], 1.0)

    def test_late_create_does_not_reopen_a_canceled_order(self):
        self.write({"type": "session", "ts_ms": 1},
                   {"type": "order", "ts_ms": 2, "kind": "canceled", "client_order_id": 1,
                    "order_index": 9, "side": "buy", "price": 0.0, "size": 0.0},
                   {"type": "order", "ts_ms": 3, "kind": "created", "client_order_id": 1,
                    "order_index": 9, "side": "sell", "price": 100.0, "size": 1.0})
        self.store.ingest()
        self.assertEqual(self.store.orders(), [])
        order = self.store.orders("all")[0]
        self.assertEqual(order["status"], "canceled")
        self.assertEqual(order["side"], "sell")

    def test_late_create_preserves_partial_fill_state(self):
        self.write({"type": "session", "ts_ms": 1},
                   fill(2, "sell", 100.0, 0.5, 0.0, 1, remaining=0.5),
                   {"type": "order", "ts_ms": 3, "kind": "created", "client_order_id": 1,
                    "order_index": 9, "side": "sell", "price": 100.0, "size": 1.0})
        self.store.ingest()
        order = self.store.orders()[0]
        self.assertEqual(order["status"], "partial")
        self.assertEqual(order["filled"], 0.5)

    def test_basis_hedge_roundtrip_does_not_imply_combined_pnl(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "arcus_xyz_basis"},
                   *[{"type": "hedge_fill", "ts_ms": ts, "side": side, "size": 1, "price": price,
                      "client_order_id": str(ts), "price_source": "fill", "fee": 0}
                     for ts, side, price in [(1100, "buy", 100), (1200, "sell", 105)]])
        self.store.ingest()
        summary = self.store.summary(now_ms=2000)
        session = summary["session"]
        self.assertEqual(session["hedge_net_pnl"], 5)
        for field in ("combined_pnl", "total_pnl", "realized", "fees", "net_pnl"):
            self.assertIsNone(session[field])
        self.assertIn("arcus_fill_ledger", session["valuation"]["missing"])
        self.assertIsNone(summary["windows"]["today"]["net_pnl"])

    def test_hedge_fills_track_a_separate_leg_and_dedupe_by_cloid(self):
        def hedge(ts, side, price, size, cloid):
            return {
                "type": "hedge_fill", "ts_ms": ts, "venue": "hyperliquid", "client_order_id": cloid,
                "side": side, "size": size, "price": price, "price_source": "fill",
                "fee": price * size * 4.5e-4, "position_after": 0.0,
            }
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   fill(1100, "buy", 2000.0, 0.1, 0.0, 601),
                   hedge(1200, "sell", 2001.0, 0.1, "0xa"),
                   hedge(1200, "sell", 2001.0, 0.1, "0xa"),  # duplicate cloid
                   fill(1300, "sell", 2010.0, 0.1, 0.0, 602, coid=2),
                   hedge(1400, "buy", 2008.0, 0.1, "0xb"),
                   {"type": "hedge_fill", "ts_ms": 1450, "side": "buy", "size": 0.1, "price": 0},
                   {"type": "snapshot", "ts_ms": 1500, "mid": 2009.0, "session_start_equity": 1.0})
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        # Lighter-only figures are unchanged by the hedge leg.
        self.assertAlmostEqual(session["net_pnl"], 1.0)
        self.assertEqual(session["hedge_fills"], 2)
        self.assertAlmostEqual(session["hedge_position"], 0.0)
        self.assertAlmostEqual(session["hedge_realized"], -0.7)
        fees = (2001.0 + 2008.0) * 0.1 * 4.5e-4
        self.assertAlmostEqual(session["hedge_net_pnl"], -0.7 - fees)
        self.assertAlmostEqual(session["combined_pnl"], 1.0 - 0.7 - fees)
        self.assertEqual(len(self.store.hedge_fills()), 2)

    def test_snapshot_markout_fields_are_stored_with_null_until_warm(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   {"type": "snapshot", "ts_ms": 1100, "equity": 1.0, "markout_marked": 0,
                    "markout_expired": 2, "markout_ewma_bps": None},
                   {"type": "snapshot", "ts_ms": 1200, "equity": 1.0, "markout_marked": 9,
                    "markout_expired": 2, "markout_last_delay_ms": 120.5,
                    "markout_ewma_bps": -1.25})
        self.store.ingest()
        rows = self.store.db.execute("SELECT ts_ms, markout_marked, markout_expired,"
                                     " markout_last_delay_ms, markout_ewma_bps FROM snapshots"
                                     " ORDER BY ts_ms").fetchall()
        self.assertEqual(tuple(rows[0]), (1100, 0, 2, None, None))
        self.assertEqual(tuple(rows[1]), (1200, 9, 2, 120.5, -1.25))

    def test_old_database_gains_hedge_columns(self):
        import sqlite3
        path = self.dir / "old.sqlite3"
        db = sqlite3.connect(path)
        db.execute("CREATE TABLE sessions (session_id TEXT PRIMARY KEY, network TEXT, exchange TEXT,"
                   " symbol TEXT, market_id INTEGER, account INTEGER, hedge_account TEXT,"
                   " started_ms INTEGER, last_ms INTEGER, stopped_ms INTEGER,"
                   " position REAL NOT NULL DEFAULT 0, avg_cost REAL NOT NULL DEFAULT 0,"
                   " realized REAL NOT NULL DEFAULT 0, fees REAL NOT NULL DEFAULT 0,"
                   " volume REAL NOT NULL DEFAULT 0, fills INTEGER NOT NULL DEFAULT 0,"
                   " buy_volume REAL NOT NULL DEFAULT 0, sell_volume REAL NOT NULL DEFAULT 0,"
                   " stream_lost INTEGER NOT NULL DEFAULT 0, rejected INTEGER NOT NULL DEFAULT 0)")
        db.execute("INSERT INTO sessions (session_id, started_ms) VALUES ('old', 1)")
        db.commit()
        db.close()
        store = TelemetryStore(str(path), self.dir)
        try:
            row = store.sessions()[0]
            self.assertEqual((row["hedge_fills"], row["hedge_net_pnl"]), (0, 0.0))
        finally:
            store.db.close()

    def hedge(
        self,
        ts,
        side,
        price,
        size,
        cloid,
        price_source: str | None = "fill",
        fee_source: str | None = "configured_rate",
    ):
        record = {"type": "hedge_fill", "ts_ms": ts, "venue": "hyperliquid",
                  "client_order_id": cloid, "side": side, "size": size, "price": price,
                  "fee": price * size * 4.5e-4, "position_after": 0.0}
        if price_source is not None:
            record["price_source"] = price_source
        if fee_source is not None:
            record["fee_source"] = fee_source
        return record

    def test_writer_fixture_labels_every_cost_and_keeps_missing_mark_unknown(self):
        # Produced by the Rust TelemetrySink (cost_fixture_matches_the_writer).
        fixture = Path(__file__).parent / "fixtures" / "cost_session.jsonl"
        self.file.write_text(fixture.read_text())
        self.store.ingest()
        self.store.ingest()  # duplicate ingest changes nothing
        session = self.store.summary(now_ms=2000)["session"]
        self.assertEqual(session["fills"], 2)
        self.assertAlmostEqual(session["net_pnl"], 1.004)
        self.assertEqual(session["unrealized"], 0.0)  # flat, so exact
        self.assertAlmostEqual(session["total_pnl"], 1.004)
        self.assertEqual(session["hedge_fills"], 3)
        self.assertAlmostEqual(session["hedge_position"], -0.05)
        self.assertAlmostEqual(session["hedge_realized"], -1.1)
        self.assertAlmostEqual(session["hedge_fees"], 0.2257875)
        # Open hedge with mid 0: valuation is unknown, never zero.
        self.assertIsNone(session["hedge_unrealized"])
        self.assertIsNone(session["hedge_total_pnl"])
        self.assertIsNone(session["combined_pnl"])
        self.assertAlmostEqual(session["hedge_net_pnl"], -1.1 - 0.2257875)
        v = session["valuation"]
        # Both Lighter fees are declared rates times notional: estimates.
        self.assertEqual((v["lighter"]["fees"], v["lighter"]["quality"]), ("estimated", "estimated"))
        self.assertEqual(v["lighter"]["fee_sources"],
                         {"rate_derived": 2, "explicit_zero": 0, "missing": 0, "invalid": 0,
                          "role_unknown": 0, "unknown": 0})
        self.assertEqual(v["hedge"]["price_sources"], {"fill": 2, "limit": 1, "unknown": 0})
        self.assertEqual(v["hedge"]["fee_sources"], {"configured_rate": 3, "unknown": 0})
        self.assertEqual((v["hedge"]["realized"], v["hedge"]["fees"], v["hedge"]["unrealized"]),
                         ("estimated", "estimated", "missing"))
        self.assertEqual(v["combined_quality"], "missing")
        self.assertIsNone(v["mark"]["price"])
        self.assertEqual(v["missing"], ["mark_price", "lighter_actual_fee", "hedge_fill_price",
                                        "hedge_actual_fee", "funding"])
        sources = [(r["price_source"], r["fee_source"]) for r in self.store.hedge_fills()]
        self.assertEqual(sorted(sources), [("fill", "configured_rate"), ("fill", "configured_rate"),
                                           ("limit", "configured_rate")])

    def test_open_hedge_without_snapshot_has_no_combined_value(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   self.hedge(1100, "sell", 2000.0, 0.1, "0xa"))
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        self.assertIsNone(session["combined_pnl"])
        self.assertIsNone(session["hedge_unrealized"])
        self.assertEqual(session["total_pnl"], 0.0)  # Lighter leg is flat
        self.assertIn("mark_price", session["valuation"]["missing"])

    def test_marked_open_position_is_estimated_and_flat_control_is_exact(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   fill(1100, "buy", 2000.0, 0.1, 0.0, 701),
                   {"type": "snapshot", "ts_ms": 1200, "mid": 2005.0})
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        self.assertAlmostEqual(session["unrealized"], 0.5)
        self.assertAlmostEqual(session["combined_pnl"], 0.5)
        v = session["valuation"]
        self.assertEqual(v["lighter"]["unrealized"], "estimated")
        self.assertEqual(v["hedge"]["quality"], "reported")  # no hedge fills: nothing estimated
        self.assertEqual(v["hedge"]["realized"], "none")
        # Hand-written legacy snapshot: only its write time is known.
        self.assertEqual((v["mark"]["price"], v["mark"]["source"], v["mark"]["snapshot_ms"]),
                         (2005.0, "unknown", 1200))
        self.assertEqual((v["mark"]["sampled_ms"], v["mark"]["feed_ms"], v["mark"]["feed_age_ms"],
                          v["mark"]["freshness"]), (None, None, None, "unknown"))
        self.assertNotIn("mark_price", v["missing"])
        self.assertIn("mark_time", v["missing"])
        self.write(fill(1300, "sell", 2010.0, 0.1, 0.0, 702, coid=2),
                   {"type": "snapshot", "ts_ms": 1400, "mid": 0.0})
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        self.assertEqual(session["unrealized"], 0.0)  # flat: no mark needed
        self.assertAlmostEqual(session["combined_pnl"], 1.0)
        v = session["valuation"]
        self.assertEqual((v["lighter"]["unrealized"], v["hedge"]["unrealized"]), ("flat", "flat"))
        self.assertNotIn("mark_price", v["missing"])
        # The mark plays no part; only these legacy fills' fee source is unknown.
        self.assertEqual((v["lighter"]["fees"], v["combined_quality"]), ("unknown", "unknown"))

    def test_hedge_reversal_with_mixed_and_legacy_sources_is_never_reported(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   self.hedge(1100, "buy", 2000.0, 0.1, "0xa"),
                   self.hedge(1200, "buy", 2004.0, 0.1, "0xb"),          # add
                   self.hedge(1300, "sell", 2010.0, 0.3, "0xc", price_source="limit"),  # reverse
                   {"type": "snapshot", "ts_ms": 1400, "mid": 2008.0})
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        self.assertAlmostEqual(session["hedge_realized"], (2010.0 - 2002.0) * 0.2)
        self.assertAlmostEqual(session["hedge_position"], -0.1)
        self.assertAlmostEqual(session["hedge_unrealized"], -0.1 * (2008.0 - 2010.0))
        v = session["valuation"]["hedge"]
        self.assertEqual((v["realized"], v["quality"]), ("estimated", "estimated"))
        # Legacy lines without provenance (and unrecognized labels) are unknown.
        self.write(self.hedge(1500, "buy", 2008.0, 0.1, "0xd", price_source=None, fee_source=None),
                   self.hedge(1600, "buy", 2008.0, 0.1, "0xe", price_source="venue",
                              fee_source="exact"))
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        v = session["valuation"]
        self.assertEqual(v["hedge"]["price_sources"], {"fill": 2, "limit": 1, "unknown": 2})
        self.assertEqual(v["hedge"]["fee_sources"], {"configured_rate": 3, "unknown": 2})
        self.assertEqual((v["hedge"]["realized"], v["hedge"]["fees"]), ("unknown", "unknown"))
        self.assertEqual(v["combined_quality"], "unknown")
        self.assertIn("hedge_price_source", v["missing"])
        self.assertIn("hedge_fee_source", v["missing"])

    def test_old_hedge_fill_table_gains_fee_source_as_unknown(self):
        import sqlite3
        path = self.dir / "old_hedge.sqlite3"
        old = TelemetryStore(str(path), self.dir)
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   self.hedge(1100, "sell", 2000.0, 0.1, "0xa"))
        old.ingest()
        old.db.close()
        db = sqlite3.connect(path)
        db.execute("ALTER TABLE hedge_fills DROP COLUMN fee_source")
        db.commit()
        db.close()
        store = TelemetryStore(str(path), self.dir)
        try:
            store.ingest()
            self.assertIsNone(store.hedge_fills()[0]["fee_source"])
            session = store.summary(now_ms=2000)["session"]
            self.assertEqual(session["hedge_fills"], 1)
            self.assertEqual(session["valuation"]["hedge"]["fees"], "unknown")
        finally:
            store.db.close()

    def test_writer_fee_sources_keep_missing_apart_from_explicit_zero(self):
        # Feeder bytes from the real processTradeFast (Go fixture test), read by
        # the Rust V2 reader and written by TelemetrySink.
        self.load_fixture("fee_source_session.jsonl")
        self.assertEqual(self.store.ingest(), 0)  # duplicate ingest changes nothing
        rows = {r["trade_id"]: (r["fee"], r["fee_source"]) for r in self.store.fills()}
        # Same fee number, different evidence: a known zero vs. no rate.
        self.assertEqual((rows[503], rows[505], rows[508]),
                         ((0.0, "explicit_zero"), (0.0, "missing"), (0.0, None)))
        self.assertEqual([rows[t][1] for t in sorted(rows)],
                         ["rate_derived", "rate_derived", "explicit_zero", "rate_derived",
                          "missing", "invalid", "role_unknown", None])
        session = self.store.summary(now_ms=20_000)["session"]
        # Fees are booked as before; the label never changes a number.
        self.assertEqual(session["fills"], 8)
        self.assertAlmostEqual(session["fees"],
                               0.0004001 + 0.008002 - 0.000500125 + 0.0000500125 + 0.0004001)
        v = session["valuation"]["lighter"]
        self.assertEqual(v["fee_sources"], {"rate_derived": 3, "explicit_zero": 1, "missing": 1,
                                            "invalid": 1, "role_unknown": 1, "unknown": 1})
        self.assertEqual((v["realized"], v["fees"]), ("reported", "unknown"))
        missing = session["valuation"]["missing"]
        for key in ("lighter_actual_fee", "lighter_fee_rate", "lighter_fee_source"):
            self.assertIn(key, missing)

    def test_lighter_fees_are_estimated_only_when_every_fill_declares_a_rate(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   fill(1100, "buy", 2000.0, 0.1, 0.008, 601, fee_source="rate_derived"),
                   fill(1200, "sell", 2010.0, 0.1, 0.0, 602, coid=2, fee_source="explicit_zero"))
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        v = session["valuation"]
        self.assertEqual((v["lighter"]["fees"], v["lighter"]["quality"]), ("estimated", "estimated"))
        self.assertIn("lighter_actual_fee", v["missing"])
        self.assertNotIn("lighter_fee_rate", v["missing"])
        self.assertNotIn("lighter_fee_source", v["missing"])
        # A replayed trade at a new offset neither books again nor relabels.
        self.write(fill(1250, "buy", 2000.0, 0.1, 0.008, 601, fee_source="missing"))
        self.store.ingest()
        session = self.store.summary(now_ms=2000)["session"]
        self.assertEqual(session["fills"], 2)
        self.assertAlmostEqual(session["fees"], 0.008)
        self.assertEqual(session["valuation"]["lighter"]["fee_sources"],
                         {"rate_derived": 1, "explicit_zero": 1, "missing": 0, "invalid": 0,
                          "role_unknown": 0, "unknown": 0})
        self.assertEqual(session["valuation"]["lighter"]["fees"], "estimated")
        # An unrecognized label is stored as unknown, never promoted.
        self.write(fill(1300, "buy", 2000.0, 0.1, 0.0, 603, coid=3, fee_source="exact"))
        self.store.ingest()
        self.assertIsNone(self.store.fills()[0]["fee_source"])
        v = self.store.summary(now_ms=2000)["session"]["valuation"]
        self.assertEqual((v["lighter"]["fee_sources"]["unknown"], v["lighter"]["fees"]), (1, "unknown"))
        self.assertIn("lighter_fee_source", v["missing"])

    def test_old_fill_table_gains_fee_source_as_unknown(self):
        import sqlite3
        path = self.dir / "old_fills.sqlite3"
        old = TelemetryStore(str(path), self.dir)
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   fill(1100, "buy", 2000.0, 0.1, 0.0, 951, fee_source="explicit_zero"))
        old.ingest()
        old.db.close()
        db = sqlite3.connect(path)
        db.execute("ALTER TABLE fills DROP COLUMN fee_source")
        db.commit()
        db.close()
        store = TelemetryStore(str(path), self.dir)
        try:
            self.write(fill(1200, "sell", 2000.0, 0.1, 0.0, 952, coid=2, fee_source="explicit_zero"))
            store.ingest()
            self.assertEqual({r["trade_id"]: r["fee_source"] for r in store.fills()},
                             {951: None, 952: "explicit_zero"})
            session = store.summary(now_ms=2000)["session"]
            self.assertEqual(session["fills"], 2)
            lighter = session["valuation"]["lighter"]
            self.assertEqual((lighter["fee_sources"]["unknown"], lighter["fees"]), (1, "unknown"))
        finally:
            store.db.close()

    def load_fixture(self, name):
        # Produced by the Rust TelemetrySink (see check_fixture in telemetry_sink.rs).
        self.file.write_text((Path(__file__).parent / "fixtures" / name).read_text())
        self.store.ingest()

    def test_writer_mark_evidence_ages_across_repeated_snapshots(self):
        self.load_fixture("mark_session.jsonl")
        early = self.store.summary(now_ms=6_000)["session"]
        late = self.store.summary(now_ms=3_606_000)["session"]
        for session in (early, late):
            self.assertAlmostEqual(session["unrealized"], 0.5)
            mark = session["valuation"]["mark"]
            # The newest snapshot (written at 4000) re-exported the 1400 sample.
            self.assertEqual((mark["source"], mark["snapshot_ms"], mark["sampled_ms"],
                              mark["feed_ms"]), ("external_median", 4000, 1500, 1400))
            self.assertEqual(mark["freshness"], "historical")  # session stopped
            self.assertNotIn("mark_time", session["valuation"]["missing"])
        self.assertEqual(early["valuation"]["mark"]["feed_age_ms"], 4_600)
        self.assertEqual(late["valuation"]["mark"]["feed_age_ms"], 3_604_600)
        self.assertEqual(late["valuation"]["mark"]["sample_age_ms"], 3_604_500)

    def test_mark_evidence_clock_mismatch_and_garbage_are_never_fresh(self):
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   fill(1100, "buy", 2000.0, 0.1, 0.0, 801),
                   {"type": "snapshot", "ts_ms": 1200, "mid": 2005.0,
                    "mark_source": "external_median", "mark_sampled_ms": 1150,
                    "mark_feed_ms": 9_000})
        self.store.ingest()
        mark = self.store.summary(now_ms=5_000)["session"]["valuation"]["mark"]
        self.assertEqual((mark["freshness"], mark["feed_age_ms"]), ("clock_mismatch", None))
        self.write({"type": "snapshot", "ts_ms": 1300, "mid": 2005.0, "mark_source": "made_up",
                    "mark_sampled_ms": "1200", "mark_feed_ms": -5})
        self.store.ingest()
        mark = self.store.summary(now_ms=5_000)["session"]["valuation"]["mark"]
        self.assertEqual((mark["source"], mark["sampled_ms"], mark["feed_ms"], mark["freshness"]),
                         ("unknown", None, None, "unknown"))
        self.write({"type": "snapshot", "ts_ms": 1400, "mid": 2005.0,
                    "mark_source": "lighter_book", "mark_sampled_ms": 1350, "mark_feed_ms": 1300})
        self.store.ingest()
        mark = self.store.summary(now_ms=5_000)["session"]["valuation"]["mark"]
        self.assertEqual((mark["source"], mark["freshness"], mark["feed_age_ms"]),
                         ("lighter_book", "observed", 3_700))
        self.write({"type": "snapshot", "ts_ms": 1500, "mid": 2005.0,
                    "mark_source": "local_touch_micro", "mark_sampled_ms": 1450, "mark_feed_ms": 1400})
        self.store.ingest()
        mark = self.store.summary(now_ms=5_000)["session"]["valuation"]["mark"]
        self.assertEqual((mark["source"], mark["freshness"], mark["feed_age_ms"]),
                         ("local_touch_micro", "observed", 3_600))

    def test_every_contradicting_clock_order_is_a_mismatch_without_ages(self):
        now = 5_000
        cases = [  # (sampled, feed, stopped) -> freshness, sample age, feed age
            ((6_000, 4_000, False), ("clock_mismatch", None, None)),  # feed <= now < sample
            ((4_000, 4_500, False), ("clock_mismatch", None, None)),  # feed > sample
            ((4_000, 9_000, False), ("clock_mismatch", None, None)),  # feed > now
            ((9_000, 9_500, True), ("clock_mismatch", None, None)),   # stopped still checked
            ((None, 4_000, False), ("unknown", None, 1_000)),          # sample time missing
            ((4_500, None, False), ("unknown", 500, None)),            # feed time missing
            ((4_500, 4_000, False), ("observed", 500, 1_000)),
            ((4_500, 4_000, True), ("historical", 500, 1_000)),
            ((5_000, 5_000, False), ("observed", 0, 0)),               # equal is consistent
        ]
        for (sampled, feed, stopped), expected in cases:
            with self.subTest(sampled=sampled, feed=feed, stopped=stopped):
                self.tearDown()
                self.setUp()
                records = [{"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                           fill(1100, "buy", 2000.0, 0.1, 0.0, 811),
                           {"type": "snapshot", "ts_ms": 1200, "mid": 2005.0,
                            "mark_source": "lighter_book", "mark_sampled_ms": sampled,
                            "mark_feed_ms": feed}]
                if stopped:
                    records.append({"type": "stopped", "ts_ms": 1300})
                self.write(*records)
                self.store.ingest()
                session = self.store.summary(now_ms=now)["session"]
                mark = session["valuation"]["mark"]
                self.assertEqual((mark["freshness"], mark["sample_age_ms"], mark["feed_age_ms"]),
                                 expected)
                # Raw evidence is kept for diagnosis; valuation is unchanged.
                self.assertEqual((mark["sampled_ms"], mark["feed_ms"]), (sampled, feed))
                self.assertAlmostEqual(session["unrealized"], 0.5)

    def test_old_snapshot_table_gains_mark_and_daily_loss_columns_as_unknown(self):
        import sqlite3
        path = self.dir / "old_mark.sqlite3"
        old = TelemetryStore(str(path), self.dir)
        self.write({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
                   fill(1100, "buy", 2000.0, 0.1, 0.0, 901),
                   {"type": "snapshot", "ts_ms": 1200, "mid": 2005.0})
        old.ingest()
        old.db.close()
        db = sqlite3.connect(path)
        daily_loss = ("daily_loss_day_start_ms", "daily_loss_start_equity", "daily_loss_limit_pct")
        for name in ("mark_source", "mark_sampled_ms", "mark_feed_ms", *daily_loss):
            db.execute(f"ALTER TABLE snapshots DROP COLUMN {name}")
        db.commit()
        db.close()
        store = TelemetryStore(str(path), self.dir)
        try:
            summary = store.summary(now_ms=2_000)
            session = summary["session"]
            self.assertTrue(all(summary["snapshot"][name] is None for name in daily_loss))
            mark = session["valuation"]["mark"]
            self.assertEqual((mark["snapshot_ms"], mark["feed_ms"], mark["freshness"]),
                             (1200, None, "unknown"))
            self.assertAlmostEqual(session["unrealized"], 0.5)
            self.assertIn("mark_time", session["valuation"]["missing"])
        finally:
            store.db.close()

    def test_snapshot_ingests_quota_and_defense_regime_and_keeps_unknown_as_null(self):
        self.write(
            {"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
            {"type": "snapshot", "ts_ms": 1100, "mid": 2000.0,
             "volume_quota_remaining": 180, "defense_regime": "reduce_only"},
            {"type": "snapshot", "ts_ms": 1200, "mid": 2001.0,
             "volume_quota_remaining": True, "defense_regime": "bogus_regime"},
        )
        self.store.ingest()
        rows = self.store.db.execute(
            "SELECT ts_ms, volume_quota_remaining, defense_regime FROM snapshots ORDER BY ts_ms"
        ).fetchall()
        self.assertEqual(
            [(r["ts_ms"], r["volume_quota_remaining"], r["defense_regime"]) for r in rows],
            [(1100, 180, "reduce_only"), (1200, None, None)],
        )

DASHBOARD_FIXTURES = Path(__file__).resolve().parents[2] / "dashboard" / "src" / "fixtures"


class DashboardContractTest(unittest.TestCase):
    """Real summaries the React tests consume; regenerate with ALEPH_WRITE_FIXTURES=1.

    Inputs are the Rust-written session fixtures (plus one legacy session
    without mark evidence); `now_ms` is fixed so ages are deterministic.
    """
    LEGACY = [{"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH",
               "account": 7, "network": "Testnet", "hedge_account": "0xaa"},
              fill(1100, "buy", 2000.0, 0.1, 0.0, 1),
              {"type": "snapshot", "ts_ms": 1200, "mid": 2005.0, "equity": 1000.0,
               "session_start_equity": 1000.0}]
    # Strategy clock ahead of the monitor: feed 4000 <= now 5000 < sample 6000.
    # A current writer's fill, so only the mark's freshness is unknown.
    SKEWED = [LEGACY[0], fill(1100, "buy", 2000.0, 0.1, 0.0, 1, fee_source="explicit_zero"),
              {"type": "snapshot", "ts_ms": 6_100, "mid": 2005.0, "equity": 1000.0,
               "session_start_equity": 1000.0, "mark_source": "lighter_book",
               "mark_sampled_ms": 6_000, "mark_feed_ms": 4_000}]
    PAIR = [
        {"type": "session", "ts_ms": 1000, "exchange": "pair_basis_portfolio",
         "symbol": "SYNTH", "network": "Testnet", "hedge_account": "multi_venue", "account": 0},
        {"type": "snapshot", "ts_ms": 2000, "equity": 1002, "session_start_equity": 1000,
         "available_balance": 501, "margin_usage": 0.5, "confirmed_position": 0.125, "pending_exposure": 450,
         "active_orders": 3, "orders_placed": 17, "orders_rejected": 2, "fill_count": 9, "total_fees": 0.375,
         "defense_regime": "normal", "exchange_position": 0, "dropped": 0},
    ]
    CASES = {"portfolio": (PAIR, 3000),
             "cost": ("cost_session.jsonl", 10_000), "mark": ("mark_session.jsonl", 3_606_000),
             "legacy": (LEGACY, 10_000), "skewed": (SKEWED, 5_000)}

    def query(self, source, ask):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "s.jsonl"
            if isinstance(source, str):
                path.write_text((Path(__file__).parent / "fixtures" / source).read_text())
            else:
                path.write_text("".join(json.dumps(r) + "\n" for r in source))
            store = TelemetryStore(":memory:", Path(tmp))
            try:
                store.ingest()
                return json.loads(json.dumps(ask(store)))
            finally:
                store.db.close()

    def check(self, name, produced):
        import os
        path = DASHBOARD_FIXTURES / f"{name}.json"
        if os.environ.get("ALEPH_WRITE_FIXTURES"):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(produced, indent=1, sort_keys=True) + "\n")
        expected = json.loads(path.read_text())
        with self.subTest(name):
            self.assertEqual(produced, expected)

    def test_portfolio_counters_are_not_a_fill_ledger(self):
        session = self.query(self.PAIR, lambda store: store.sessions(now_ms=3000)[0])
        summary = self.query(self.PAIR, lambda store: store.summary(now_ms=3000))
        self.assertEqual(session, summary["session"])
        self.assertEqual(session["execution_source"], "snapshots")
        self.assertEqual(session["basis_activity"], {
            "abs_net_imbalance": 0.125, "open_notional_usd": 450, "open_slots": 3,
            "signals": 17, "executions": 9, "orphan_unwinds": 2, "estimated_fees_usd": 0.375,
        })
        self.assertEqual(summary["snapshot"]["confirmed_position"], 0.125)
        for field in ("position", "hedge_position", "volume", "hedge_volume", "fills", "hedge_fills",
                      "open_orders", "rejected", "fees", "hedge_fees", "hedge_total_pnl", "combined_pnl"):
            self.assertIsNone(session[field], field)
        self.assertEqual(session["valuation"]["hedge"]["quality"], "unknown")
        self.assertEqual(session["equity_change"], 2)
        missing = self.query(self.PAIR[:1], lambda store: store.summary())
        self.assertIsNone(missing["session"]["basis_activity"])
        partial = self.query([self.PAIR[0], {"type": "snapshot", "ts_ms": 2000, "active_orders": 0}],
                             lambda store: store.summary())
        self.assertEqual(partial["session"]["basis_activity"]["open_slots"], 0)
        self.assertIsNone(partial["session"]["basis_activity"]["orphan_unwinds"])

    def test_single_pair_snapshot_has_no_slot_count_or_portfolio_unit(self):
        records = [{**self.PAIR[0], "exchange": "pair_basis"}, {**self.PAIR[1], "active_orders": 0}]
        summary = self.query(records, lambda store: store.summary())
        session = summary["session"]
        self.assertEqual(session["execution_source"], "snapshots")
        self.assertNotIn("open_slots", session["basis_activity"])
        self.assertEqual(session["basis_activity"]["orphan_unwinds"], 2)
        self.assertIsNone(session["hedge_total_pnl"])
        self.assertIsNone(summary["windows"]["all"]["net_pnl"])
        self.assertIsNone(self.query(records, lambda store: store.latest_session_for_unit("aleph-tx-pair-basis")))

    def test_arcus_preserves_hedge_observations_without_adding_unrelated_positions(self):
        for route in ("arcus_xyz_portfolio", "arcus_xyz_basis"):
            records = [
                {"type": "session", "ts_ms": 1000, "exchange": route},
                {"type": "hedge_fill", "ts_ms": 1100, "side": "sell", "price": 5, "size": 2,
                 "client_order_id": "example", "price_source": "fill"},
                {"type": "snapshot", "ts_ms": 1200, "exchange_position": 2, "confirmed_position": 0},
            ]
            session, scoped, unscoped = self.query(records, lambda store: (
                store.summary()["session"], store.hedge_fills(session_id="s"), store.hedge_fills(),
            ))
            self.assertEqual(session["execution_source"], "hedge_fills")
            self.assertEqual(session["hedge_fills"], 1)
            self.assertEqual(scoped, unscoped)
            self.assertNotIn("_invalid_cost", scoped[0])
            self.assertEqual(scoped[0]["realized_delta"], None if route == "arcus_xyz_portfolio" else 0)
            self.assertIsNone(session["volume"])
            if route == "arcus_xyz_portfolio":
                self.assertEqual(session["basis_activity"], {"abs_net_imbalance": None})
                self.assertIsNone(session["hedge_position"])
                self.assertIsNone(session["hedge_total_pnl"])
            else:
                self.assertEqual((session["position"], session["hedge_position"]), (2, -2))

    def test_portfolio_snapshot_scope_is_required_to_claim_a_flat_book(self):
        for scope, expected in (("portfolio", 0), ("slot", None), (None, None)):
            records = [
                {"type": "session", "ts_ms": 1000, "exchange": "arcus_xyz_portfolio", "snapshot_scope": scope},
                {"type": "snapshot", "ts_ms": 1100, "confirmed_position": 0, "exchange_position": 1,
                 "mid": 100, "equity": 2500},
            ]
            session, series = self.query(records, lambda store: (store.sessions()[0], store.pnl_series()))
            self.assertEqual(session["basis_activity"]["abs_net_imbalance"], expected)
            self.assertIsNone(series["equity"][0]["position"])
            self.assertIsNone(series["equity"][0]["mid"])
            self.assertEqual(series["equity"][0]["equity"], 2500)

    def test_arcus_single_uses_same_frame_positions_despite_missing_hedge_fill(self):
        records = [
            {"type": "session", "ts_ms": 1000, "exchange": "arcus_xyz_basis"},
            {"type": "snapshot", "ts_ms": 1100, "confirmed_position": 0, "exchange_position": 2,
             "mid": 100, "available_balance": 0, "margin_usage": 0, "dropped": 1},
        ]
        result = self.query(records, lambda store: store.summary())
        session = result["session"]
        self.assertEqual((session["position"], session["hedge_position"]), (2, -2))
        self.assertIsNone(session["hedge_total_pnl"])
        self.assertIsNone(session["hedge_avg_cost"])
        self.assertIn("hedge_inventory_reconciliation", session["valuation"]["missing"])
        self.assertIsNone(result["snapshot"]["available_balance"])
        self.assertIsNone(result["snapshot"]["margin_usage"])

    def test_tracker_fill_gap_invalidates_session_windows_and_cumulative_pnl(self):
        for exchange in ("lighter", "lighter_robinhood"):
            records = [
                {"type": "session", "ts_ms": 1000, "exchange": exchange},
                fill(1100, "buy", 100, 1, 0, 1, fee_source="explicit_zero"),
                {"type": "snapshot", "ts_ms": 1200, "mid": 110, "fill_count": 2,
                 "equity": 1020, "session_start_equity": 1000},
            ]
            for sid in ("s", None):
                summary, series, rows = self.query(records, lambda store, sid=sid: (
                    store.summary(session_id=sid), store.pnl_series(session_id=sid), store.fills(session_id=sid),
                ))
                self.assertEqual(rows[0]["price"], 100)
                for column in ("realized_delta", "position_after", "avg_cost_after", "net_pnl_after"):
                    self.assertIsNone(rows[0][column])
                session = summary["session"]
                self.assertEqual(session["inventory_fill_gap"], 1)
                self.assertEqual(session["fills"], 1)
                self.assertIsNone(session["total_pnl"])
                self.assertIsNone(session["position"])
                self.assertEqual(session["equity_attribution"]["drift_flag"], "incomplete")
                self.assertIsNone(summary["windows"]["all"]["net_pnl"])
                self.assertIsNone(series["pnl"][0]["cumulative"])
                self.assertIsNone(series["pnl"][0]["net"])
            # An older counter can legitimately trail an incoming fill.
            records[-1]["fill_count"] = 0
            result = self.query(records, lambda store: store.summary())
            self.assertEqual(result["session"]["total_pnl"], 10)
            self.assertNotIn("inventory_fill_gap", result["session"])

    def test_dashboard_fixtures_match_the_store(self):
        for name, (source, now_ms) in self.CASES.items():
            self.check(f"summary_{name}",
                       self.query(source, lambda store, now_ms=now_ms: store.summary(now_ms=now_ms)))

    def test_fill_fixture_matches_the_store(self):
        # The feeder's fee-source session as /api/fills returns it.
        self.check("fills_fee_sources",
                   self.query("fee_source_session.jsonl", lambda store: store.fills()))


class MultiSessionAndMarketsTest(unittest.TestCase):
    def test_session_scoped_summary_and_pnl_series_isolate_multi_scenario_sessions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "s_quant.jsonl").write_text("\n".join(json.dumps(r) for r in (
                {"type": "session", "ts_ms": 1_000, "exchange": "lighter", "symbol": "ETH", "account": 10},
                fill(10_000, "buy", 2000.0, 0.1, 0.0, 101, fee_source="explicit_zero"),
                fill(70_000, "sell", 2020.0, 0.1, 0.0, 102, coid=2, fee_source="explicit_zero"),
                {"type": "snapshot", "ts_ms": 75_000, "equity": 1002.0, "session_start_equity": 1000.0,
                 "mid": 2020.0, "daily_loss_day_start_ms": 0, "daily_loss_start_equity": 1000.0,
                 "daily_loss_limit_pct": 0.03},
            )) + "\n")
            (root / "s_hedge.jsonl").write_text("\n".join(json.dumps(r) for r in (
                {"type": "session", "ts_ms": 80_000, "exchange": "lighter", "symbol": "BTC",
                 "account": 20, "hedge_account": "0x1111111111111111111111111111111111111111"},
                fill(90_000, "buy", 68000.0, 0.01, 0.0, 201, fee_source="explicit_zero"),
                fill(130_000, "sell", 68100.0, 0.01, 0.0, 202, coid=2, fee_source="explicit_zero"),
                {"type": "snapshot", "ts_ms": 135_000, "equity": 501.0, "session_start_equity": 500.0,
                 "mid": 68100.0},
            )) + "\n")
            store = TelemetryStore(":memory:", root)
            try:
                store.ingest()
                # Default summary points to latest session (`s_hedge`) with global windows.
                latest = store.summary(now_ms=140_000)
                self.assertEqual(latest["session"]["session_id"], "s_hedge")
                self.assertEqual(latest["windows"]["all"]["fills"], 4)
                combined = store.pnl_series("1m")
                self.assertEqual(combined["equity_session_id"], "s_hedge")
                self.assertEqual(combined["equity"], store.pnl_series("1m", session_id="s_hedge")["equity"])
                self.assertEqual(sum(row["fills"] for row in combined["pnl"]), 4)

                # Scoped summary isolates `s_quant` session, snapshot, and windows.
                quant = store.summary(now_ms=140_000, session_id="s_quant")
                self.assertEqual(quant["session"]["session_id"], "s_quant")
                self.assertAlmostEqual(quant["session"]["net_pnl"], 2.0)
                self.assertEqual(quant["windows"]["all"]["fills"], 2)
                self.assertAlmostEqual(quant["windows"]["all"]["net_pnl"], 2.0)
                self.assertAlmostEqual(quant["snapshot"]["daily_loss_limit_pct"], 0.03)

                # Scoped PnL series isolates `s_quant` buckets and equity snapshots.
                series_q = store.pnl_series("1m", since_ms=0, session_id="s_quant")
                self.assertEqual([r["cumulative"] for r in series_q["pnl"]], [0.0, 2.0])
                self.assertEqual([r["equity"] for r in series_q["equity"]], [1002.0])

                series_h = store.pnl_series("1m", since_ms=0, session_id="s_hedge")
                self.assertEqual([r["cumulative"] for r in series_h["pnl"]], [0.0, 1.0])
                self.assertEqual([r["equity"] for r in series_h["equity"]], [501.0])

                with self.assertRaises(ValueError):
                    store.summary(now_ms=140_000, session_id="missing_session")
                with self.assertRaises(ValueError):
                    store.pnl_series("1m", session_id="missing_session")

                # /api/sessions returns full per-session valuation, open_orders, and equity_change
                # matching /api/summary?session=<id> (`MON-H1`) without coercing missing marks to 0.
                rows = {row["session_id"]: row for row in store.sessions(now_ms=140_000)}
                self.assertEqual(set(rows), {"s_quant", "s_hedge"})
                self.assertEqual(rows["s_quant"], quant["session"])
                self.assertEqual(rows["s_hedge"], latest["session"])
                self.assertAlmostEqual(rows["s_quant"]["total_pnl"], 2.0)
                self.assertAlmostEqual(rows["s_quant"]["equity_change"], 2.0)
                self.assertEqual(rows["s_quant"]["valuation"]["lighter"]["unrealized"], "flat")
            finally:
                store.db.close()

    def test_monitor_markets_reads_binance_lighter_hyperliquid_shm_slots(self):
        import os

        self.assertIn(("Binance", "ETH", 6, 1002), monitor.MARKETS)
        self.assertIn(("Binance", "BTC", 6, 1001), monitor.MARKETS)
        self.assertIn(("Lighter", "BTC", 2, 1001), monitor.MARKETS)

        with tempfile.TemporaryDirectory() as tmp:
            shm_path = Path(tmp) / "matrix"
            now_ns = 1_700_000_000 * 10**9
            max_offset = monitor.NUM_SYMBOLS * 8 + (1004 * monitor.NUM_EXCHANGES) * monitor.BBO.size
            shm_path.write_bytes(b"\x00" * max_offset)
            fd = os.open(shm_path, os.O_RDWR)
            try:
                # Write valid Binance ETH BBO (exchange=6, symbol=1002) with even seqlock seq=4
                offset = monitor.NUM_SYMBOLS * 8 + (1002 * monitor.NUM_EXCHANGES + 6) * monitor.BBO.size
                packed = monitor.BBO.pack(4, 1, 6, 1002, now_ns - 25_000_000, 2500.0, 12.5, 2500.1, 8.0)
                os.pwrite(fd, packed, offset)
                quote = monitor.read_quote(fd, 6, 1002, now_ns)
                assert quote is not None
                self.assertEqual(quote["state"], "live")
                self.assertEqual(quote["age_ms"], 25)
                self.assertAlmostEqual(quote["bid"], 2500.0)
                self.assertAlmostEqual(quote["ask"], 2500.1)

                # Write valid Arcus NVDA (exchange=7, symbol=1003) and TradeXYZ NVDA (exchange=10, symbol=1003)
                samples = ((7, 145.10, 145.15), (8, 2501.0, 2501.2), (9, 145.00, 145.10), (10, 145.05, 145.12))
                for exch_id, bid_px, ask_px in samples:
                    sym_id = 1002 if exch_id == 8 else 1003
                    slot_off = monitor.NUM_SYMBOLS * 8 + (sym_id * monitor.NUM_EXCHANGES + exch_id) * monitor.BBO.size
                    msg = monitor.BBO.pack(2, 1, exch_id, sym_id, now_ns - 10_000_000, bid_px, 5.0, ask_px, 6.0)
                    os.pwrite(fd, msg, slot_off)
                    q = monitor.read_quote(fd, exch_id, sym_id, now_ns)
                    assert q is not None
                    self.assertEqual(q["state"], "live")
                    self.assertAlmostEqual(q["bid"], bid_px)

                # Odd seqlock sequence (write in progress) is rejected
                odd_packed = monitor.BBO.pack(5, 1, 6, 1002, now_ns - 25_000_000, 2500.0, 12.5, 2500.1, 8.0)
                os.pwrite(fd, odd_packed, offset)
                self.assertIsNone(monitor.read_quote(fd, 6, 1002, now_ns))

                # Configured feeder.toml parses all multi-venue sections cleanly
                feeder_toml = Path(__file__).resolve().parent / "feeder.toml"
                cfg_rows = monitor.configured_markets(feeder_toml)
                venues = {(v, s, e) for v, s, e, _, _ in cfg_rows}
                self.assertIn(("Arcus", "NVDA", 7), venues)
                self.assertIn(("LighterRH", "ETH", 8), venues)
                self.assertIn(("Entropy", "NVDA", 9), venues)
                self.assertIn(("TradeXYZ", "NVDA", 10), venues)

                # Primary non-BTC/ETH symbols (e.g. SOL) on core venues must stay non-optional,
                # whereas feeder_public_symbols and RWA/USDG sections stay optional.
                sol_cfg = Path(tmp) / "feeder_sol.toml"
                sol_cfg.write_text(
                    '[symbols]\nSOL = 1005\nNVDA = 1003\n\n'
                    '[lighter]\nfeeder_enabled = true\n'
                    'feeder_symbols = { SOL = 2 }\n'
                    'feeder_public_symbols = { NVDA = 110 }\n\n'
                    '[binance]\nfeeder_enabled = true\n'
                    'feeder_symbols = { SOL = "SOLUSDT" }\n\n'
                    '[arcus]\nfeeder_enabled = true\n'
                    'feeder_symbols = { SOL = "SOL-USD" }\n',
                    encoding="utf-8",
                )
                sol_rows: dict[tuple[str, str], bool] = {
                    (str(v), str(s)): bool(opt)
                    for v, s, _, _, opt in monitor.configured_markets(sol_cfg)
                }
                self.assertIs(sol_rows[("Lighter", "SOL")], False)
                self.assertIs(sol_rows[("Binance", "SOL")], False)
                self.assertIs(sol_rows[("Lighter", "NVDA")], True)
                self.assertIs(sol_rows[("Arcus", "SOL")], True)
            finally:
                os.close(fd)

    def test_prune_expired_removes_old_stopped_sessions_and_preserves_latest_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            day_ms = 86_400_000
            now_ms = 30 * day_ms
            (root / "old_stopped.jsonl").write_text("\n".join(json.dumps(r) for r in (
                {"type": "session", "ts_ms": 1_000, "exchange": "lighter", "symbol": "ETH", "account": 1},
                fill(10_000, "buy", 2000.0, 0.1, 0.0, 101, fee_source="explicit_zero"),
                {"type": "snapshot", "ts_ms": 15_000, "equity": 1000.0, "session_start_equity": 1000.0, "mid": 2000.0},
                {"type": "stopped", "ts_ms": 20_000},
            )) + "\n")
            (root / "active_long.jsonl").write_text("\n".join(json.dumps(r) for r in (
                {"type": "session", "ts_ms": 1_000, "exchange": "arcus_xyz_basis", "symbol": "ANT-USD", "account": 0},
                {"type": "snapshot", "ts_ms": 15_000, "equity": 500.0, "session_start_equity": 500.0, "mid": 88.5},
                {"type": "snapshot", "ts_ms": 25_000, "equity": 502.0, "session_start_equity": 500.0, "mid": 88.6},
            )) + "\n")
            store = TelemetryStore(":memory:", root)
            try:
                store.ingest()
                noop = store.prune_expired(retention_days=0, now_ms=now_ms)
                self.assertEqual(noop["sessions"], 0)
                stats = store.prune_expired(retention_days=14, now_ms=now_ms)
                self.assertEqual(stats["sessions"], 1)
                self.assertEqual(stats["fills"], 1)
                self.assertEqual(stats["snapshots"], 2)  # old_stopped snap + active_long's older snap
                self.assertIsNone(store.session("old_stopped"))
                self.assertIsNotNone(store.session("active_long"))
                # Latest snapshot on surviving session stays intact even when older than cutoff.
                active_summary = store.summary(now_ms=now_ms, session_id="active_long")
                self.assertAlmostEqual(active_summary["snapshot"]["equity"], 502.0)
                # Checkpoint was retained while old_stopped.jsonl stays on disk -> zero re-ingest.
                self.assertEqual(store.ingest(), 0)
                self.assertIsNone(store.session("old_stopped"))
            finally:
                store.db.close()

    def test_arcus_xyz_portfolio_session_resolves_for_unit_and_marks_primary_ledger(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            records = (
                {"type": "session", "ts_ms": 1_000, "exchange": "arcus_xyz_portfolio", "symbol": "MU-USD"},
                {"type": "snapshot", "ts_ms": 15_000, "equity": 150.2, "session_start_equity": 150.0, "mid": 100.0},
            )
            (root / "arcus-xyz-portfolio-1000.jsonl").write_text(
                "\n".join(json.dumps(r) for r in records) + "\n"
            )
            store = TelemetryStore(":memory:", root)
            try:
                store.ingest()
                sess = store.latest_session_for_unit("aleph-tx-arcus-xyz")
                self.assertIsNotNone(sess)
                assert sess is not None
                self.assertEqual(sess["session_id"], "arcus-xyz-portfolio-1000")
                summary = store.summary(now_ms=20_000, session_id=sess["session_id"])
                self.assertAlmostEqual(summary["snapshot"]["equity"], 150.2)
                self.assertIn("arcus_fill_ledger", summary["session"]["valuation"]["missing"])
                self.assertIsNone(summary["windows"]["today"]["net_pnl"])
            finally:
                store.db.close()

    def test_pair_basis_portfolio_session_is_isolated_from_legacy_units(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            records = (
                {
                    "type": "session",
                    "ts_ms": 2_000,
                    "exchange": "pair_basis_portfolio",
                    "symbol": "multivenue_38sym",
                    "hedge_account": "multi_venue",
                },
                {
                    "type": "snapshot",
                    "ts_ms": 16_000,
                    "equity": 173.55,
                    "session_start_equity": 173.50,
                    "confirmed_position": 0.0,
                    "defense_regime": "normal",
                },
            )
            (root / "pair-basis-multivenue-2000.jsonl").write_text(
                "\n".join(json.dumps(r) for r in records) + "\n"
            )
            store = TelemetryStore(":memory:", root)
            try:
                store.ingest()
                self.assertIsNone(store.latest_session_for_unit("aleph-tx-live"))
                self.assertIsNone(store.latest_session_for_unit("aleph-tx-arcus-xyz"))
                sess = store.latest_session_for_unit("aleph-tx-pair-basis")
                self.assertIsNotNone(sess)
                assert sess is not None
                self.assertEqual(sess["session_id"], "pair-basis-multivenue-2000")
                summary = store.summary(now_ms=20_000, session_id=sess["session_id"])
                self.assertAlmostEqual(summary["snapshot"]["equity"], 173.55)
                self.assertIn("pair_basis_fill_ledger", summary["session"]["valuation"]["missing"])
                self.assertIsNone(summary["windows"]["today"]["net_pnl"])
            finally:
                store.db.close()

    def test_prune_telemetry_dir_enforces_age_max_bytes_and_active_grace(self):
        import os

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            now_secs = 2_000_000.0
            specs = (
                ("too_old.jsonl", 50, now_secs - 8 * 86_400),
                ("closed_oldest.jsonl", 60, now_secs - 2 * 86_400),
                ("closed_newer.jsonl", 60, now_secs - 3_600),
                ("still_active.jsonl", 80, now_secs - 60),
            )
            for name, size, mtime in specs:
                p = root / name
                p.write_bytes(b"x" * size)
                os.utime(p, (mtime, mtime))

            res = prune_telemetry_dir(
                root, max_age_days=7, max_total_bytes=150, active_grace_secs=600, now_secs=now_secs
            )
            self.assertEqual(res["deleted"], ["too_old.jsonl", "closed_oldest.jsonl"])
            self.assertEqual(res["deleted_bytes"], 110)
            self.assertEqual(res["remaining_bytes"], 140)
            self.assertFalse((root / "too_old.jsonl").exists())
            self.assertFalse((root / "closed_oldest.jsonl").exists())
            self.assertTrue((root / "closed_newer.jsonl").exists())
            self.assertTrue((root / "still_active.jsonl").exists())

    def test_monitor_multivenue_parsers_accounts_and_disk_status(self):
        import unittest.mock

        hl_addr = "0x1111111111111111111111111111111111111111"
        arc_addr = "0x2222222222222222222222222222222222222222"
        bulk_key = "2" * 44

        accts = monitor.Accounts({
            "ALEPH_MONITOR_LIGHTER_INDEX": "42",
            "ALEPH_MONITOR_LIGHTER_RH_INDEX": "43",
            "ALEPH_MONITOR_HL_ADDRESS": hl_addr,
            "ALEPH_MONITOR_ARCUS_ADDRESS": arc_addr,
            "ALEPH_MONITOR_ARCUS_INDEX": "1",
            "ALEPH_MONITOR_BULK_PUBKEY": bulk_key,
        })
        self.assertEqual(
            set(accts.snapshots),
            {"Lighter", "LighterRH", "Hyperliquid", "TradeXYZ", "Entropy", "Arcus", "BULK"},
        )
        self.assertTrue(all(v["state"] == "waiting" for v in accts.snapshots.values()))
        # TradeXYZ & Entropy inherit ALEPH_MONITOR_HL_ADDRESS automatically when omitted.
        by_name = {name: target for name, target, _ in accts.sources}
        self.assertEqual(by_name["TradeXYZ"], hl_addr)
        self.assertEqual(by_name["Entropy"], hl_addr)
        self.assertEqual(by_name["Arcus"], f"{arc_addr}:1")

        def fake_request(url, body=None):
            if "api.rh.lighter.xyz" in url:
                return {"code": 200, "accounts": [{"index": 43, "positions": [
                    {"symbol": "ETH", "position": "0.5", "sign": -1,
                     "avg_entry_price": "3000", "unrealized_pnl": "12.5"}
                ]}]}
            if "api.hyperliquid.xyz" in url:
                assert body is not None
                coin = f"{body['dex']}:ANT"
                return {"assetPositions": [{"position": {
                    "coin": coin, "szi": "-10", "entryPx": "88.5", "unrealizedPnl": "3.2"
                }}]}
            if "api.arcus.xyz" in url:
                return {"positions": {"88": {"marketId": 88, "marketDisplayName": "ANT-USD", "size": "10"}}}
            if "bulk.trade" in url:
                return [{"fullAccount": {"positions": [
                    {"symbol": "NVDA-USD", "size": "2.0", "entryPrice": "129.0", "unrealizedPnl": "1.5"},
                    {"symbol": "BTC-USD", "size": "0", "entryPrice": "0", "unrealizedPnl": "0"},
                ]}}]
            raise AssertionError(f"unexpected url: {url}")

        with unittest.mock.patch.object(monitor, "request_json", side_effect=fake_request):
            rh_rows = monitor.lighter_positions("43", "https://api.rh.lighter.xyz")
            self.assertEqual(rh_rows[0]["size"], "-0.5")
            xyz_rows = monitor.hyperliquid_positions(hl_addr, "xyz")
            self.assertEqual(xyz_rows[0]["symbol"], "xyz:ANT")
            arc_rows = monitor.arcus_positions(f"{arc_addr}:1")
            self.assertEqual(arc_rows[0]["symbol"], "ANT-USD")
            self.assertIsNone(arc_rows[0]["unrealized_pnl"])
            bulk_rows = monitor.bulk_positions(bulk_key)
            self.assertEqual(len(bulk_rows), 1)
            self.assertEqual(bulk_rows[0]["symbol"], "NVDA-USD")

        disk = monitor.disk_status(("/",))
        assert disk is not None
        total_gib = disk["total_gib"]
        assert isinstance(total_gib, (int, float))
        self.assertGreater(total_gib, 0.0)

    def test_sync_monitor_env_extracts_public_ids_and_preserves_operational_keys(self):
        import os

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / ".env.private"
            dst = root / "monitor.env"
            priv_tag = "PRIVATE_" + "KEY"
            src.write_text(
                "\n".join([
                    "ARCUS_ACCOUNT_ADDRESS=0x2222222222222222222222222222222222222222",
                    "ARCUS_ACCOUNT_INDEX=2",
                    f"ARCUS_API_{priv_tag}=" + "ab" * 32,
                    "HYPERLIQUID_ACCOUNT_ADDRESS=0x1111111111111111111111111111111111111111",
                    f"HYPERLIQUID_AGENT_{priv_tag}=" + "cd" * 32,
                    "HYPERLIQUID_VAULT_ADDRESS=0x3333333333333333333333333333333333333333",
                    "LIGHTER_ACCOUNT_INDEX=77",
                    f"LIGHTER_{priv_tag}=" + "ef" * 40,
                    "LIGHTER_RH_ACCOUNT_INDEX=88",
                    f"LIGHTER_RH_{priv_tag}=" + "12" * 40,
                    "BULK_ACCOUNT_PUBKEY=" + "2" * 44,
                    f"BULK_{priv_tag}=syntheticbase58token",
                    "OKX_API_SECRET=nevercopy",
                ]) + "\n",
                encoding="utf-8",
            )
            dst.write_text(
                "\n".join([
                    "ALEPH_MONITOR_CONTROL_TOKEN=keep-me-123",
                    "ALEPH_MONITOR_HEARTBEAT_URL=https://hc-ping.com/keep-hb-uuid-456",
                    "ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC=45",
                    "ALEPH_MONITOR_PORT=8765",
                    "ALEPH_MONITOR_HL_XYZ_ADDRESS=0x9999999999999999999999999999999999999999",
                    "ALEPH_MONITOR_HL_IO_ADDRESS=0x4444444444444444444444444444444444444444",
                ]) + "\n",
                encoding="utf-8",
            )
            rendered = sync_monitor_env.sync_monitor_env_file(src, dst)
            mode = os.stat(dst).st_mode & 0o777
            self.assertEqual(mode, 0o600)
            self.assertIn("ALEPH_MONITOR_CONTROL_TOKEN=keep-me-123", rendered)
            self.assertIn("ALEPH_MONITOR_HEARTBEAT_URL=https://hc-ping.com/keep-hb-uuid-456", rendered)
            self.assertIn("ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC=45", rendered)
            self.assertIn("ALEPH_MONITOR_LIGHTER_INDEX=77", rendered)
            self.assertIn("ALEPH_MONITOR_LIGHTER_RH_INDEX=88", rendered)
            self.assertIn("ALEPH_MONITOR_HL_ADDRESS=0x1111111111111111111111111111111111111111", rendered)
            self.assertIn("ALEPH_MONITOR_HL_XYZ_ADDRESS=0x3333333333333333333333333333333333333333", rendered)
            self.assertNotIn("0x9999999999999999999999999999999999999999", rendered)
            self.assertIn("ALEPH_MONITOR_HL_IO_ADDRESS=0x4444444444444444444444444444444444444444", rendered)
            self.assertEqual(rendered.count("ALEPH_MONITOR_HL_XYZ_ADDRESS="), 1)
            self.assertIn("ALEPH_MONITOR_ARCUS_ADDRESS=0x2222222222222222222222222222222222222222", rendered)
            self.assertIn("ALEPH_MONITOR_ARCUS_INDEX=2", rendered)
            self.assertIn("ALEPH_MONITOR_BULK_PUBKEY=" + "2" * 44, rendered)
            forbidden_items = (
                "ab" * 8, "cd" * 8, "ef" * 8, "12" * 8,
                "syntheticbase58token", "nevercopy", "PRIVATE", "SECRET",
            )
            for forbidden in forbidden_items:
                self.assertNotIn(forbidden, rendered)

    def test_sync_monitor_env_keeps_disabled_control_and_coverage_only_from_destination(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "source.env"
            dst = Path(tmp) / "monitor.env"
            src.write_text(
                "LIGHTER_ACCOUNT_INDEX=77\n"
                "ALEPH_MONITOR_CONTROL_TOKEN=ignored-source-value\n"
                "ALEPH_DEV_COVERAGE_PATH=/ignored-source.json\n",
                encoding="utf-8",
            )
            # A first install has no destination settings to carry forward.
            sync_monitor_env.sync_monitor_env_file(src, dst)
            self.assertEqual(sync_monitor_env.parse_dotenv(dst), {"ALEPH_MONITOR_LIGHTER_INDEX": "77"})

            dst.write_text(
                "ALEPH_MONITOR_CONTROL_TOKEN=\n"
                "ALEPH_DEV_COVERAGE_PATH=/synthetic/selection.json\n",
                encoding="utf-8",
            )
            sync_monitor_env.sync_monitor_env_file(src, dst)
            expected = dst.read_bytes()
            self.assertIn(b"ALEPH_MONITOR_CONTROL_TOKEN=\n", expected)
            self.assertEqual(sync_monitor_env.parse_dotenv(dst), {
                "ALEPH_MONITOR_LIGHTER_INDEX": "77",
                "ALEPH_MONITOR_CONTROL_TOKEN": "",
                "ALEPH_DEV_COVERAGE_PATH": "/synthetic/selection.json",
            })
            sync_monitor_env.sync_monitor_env_file(src, dst)
            self.assertEqual(dst.read_bytes(), expected)

    def test_sync_monitor_env_dry_run_redacts_tokens_webhooks_and_coverage_path(self):
        import subprocess
        import sys

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / ".env.private"
            dst = root / "monitor.env"
            src.write_text("HYPERLIQUID_ACCOUNT_ADDRESS=0x1111111111111111111111111111111111111111\n", encoding="utf-8")
            tok = "tok_should_never_leak_to_stdout"
            hook = "https://hooks.example.com/services/SECRET_WEBHOOK"
            hb_url = "https://hc-ping.com/SECRET_HEARTBEAT_UUID"
            coverage_path = "/synthetic/selection.json"
            dst.write_text(
                f"ALEPH_MONITOR_CONTROL_TOKEN={tok}\n"
                f"ALEPH_MONITOR_ALERT_WEBHOOK={hook}\n"
                f"ALEPH_MONITOR_HEARTBEAT_URL={hb_url}\n"
                f"ALEPH_DEV_COVERAGE_PATH={coverage_path}\n"
                "ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC=60\n"
                "ALEPH_MONITOR_PORT=8765\n",
                encoding="utf-8",
            )
            original = dst.read_bytes()
            preview = sync_monitor_env.sync_monitor_env_file(src, dst, dry_run=True)
            self.assertIn("ALEPH_MONITOR_CONTROL_TOKEN=<redacted>", preview)
            self.assertIn("ALEPH_MONITOR_ALERT_WEBHOOK=<redacted>", preview)
            self.assertIn("ALEPH_MONITOR_HEARTBEAT_URL=<redacted>", preview)
            self.assertIn("ALEPH_DEV_COVERAGE_PATH=<redacted>", preview)
            self.assertIn("ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC=60", preview)
            self.assertIn("ALEPH_MONITOR_HL_ADDRESS=0x1111111111111111111111111111111111111111", preview)
            self.assertNotIn(tok, preview)
            self.assertNotIn(hook, preview)
            self.assertNotIn(hb_url, preview)
            self.assertNotIn(coverage_path, preview)

            script = Path(__file__).resolve().parent / "sync_monitor_env.py"
            proc = subprocess.run(
                [sys.executable, str(script), "--source", str(src), "--output", str(dst), "--dry-run"],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(proc.stdout, preview)
            self.assertEqual(proc.stderr, "")
            self.assertEqual(dst.read_bytes(), original)

    def test_sync_monitor_env_preserves_e4_sockets_only_from_destination_and_redacts_dry_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "source.env"
            dst = root / "monitor.env"
            src.write_text(
                "LIGHTER_ACCOUNT_INDEX=77\n"
                "ALEPH_E4_SOCKET=/ignored/from/source/rest.sock\n"
                "ALEPH_E4_BOUNDARY_SOCKET=/ignored/from/source/boundary.sock\n",
                encoding="utf-8",
            )
            sync_monitor_env.sync_monitor_env_file(src, dst)
            self.assertEqual(sync_monitor_env.parse_dotenv(dst), {"ALEPH_MONITOR_LIGHTER_INDEX": "77"})

            dst.write_text(
                "ALEPH_E4_SOCKET=/run/aleph-e4/rest.sock\n"
                "ALEPH_E4_BOUNDARY_SOCKET=/run/aleph-e4/boundary.sock\n",
                encoding="utf-8",
            )
            rendered = sync_monitor_env.sync_monitor_env_file(src, dst)
            self.assertIn("ALEPH_E4_SOCKET=/run/aleph-e4/rest.sock", rendered)
            self.assertIn("ALEPH_E4_BOUNDARY_SOCKET=/run/aleph-e4/boundary.sock", rendered)
            preview = sync_monitor_env.sync_monitor_env_file(src, dst, dry_run=True)
            self.assertIn("ALEPH_E4_SOCKET=<redacted>", preview)
            self.assertIn("ALEPH_E4_BOUNDARY_SOCKET=<redacted>", preview)
            self.assertNotIn("/run/aleph-e4/rest.sock", preview)
            self.assertNotIn("/run/aleph-e4/boundary.sock", preview)

    def test_run_alert_pass_samples_clock_after_alert_summary_lock(self):
        from unittest import mock

        class RacingStore:
            def __init__(self):
                self.calls = 0

            def ingest_health(self):
                return {"corrupt_lines": 0, "truncated_files": 0}

            def alert_summary(self, now_ms=None):
                self.calls += 1
                self.seen_now_ms = now_ms
                # Simulate ingest_loop committing a heartbeat 5ms after run_alert_pass entered.
                ts = 1_796_525_000_005
                return {
                    "session": None,
                    "snapshot": None,
                    "unit_sessions": {
                        "aleph-tx-pair-basis": {
                            "session": {
                                "session_id": "s1",
                                "network": "mainnet",
                                "exchange": "pair_basis_portfolio",
                                "started_ms": ts - 10_000,
                                "last_ms": ts,
                                "stopped_ms": None,
                                "snapshot_scope": "portfolio",
                            },
                            "snapshot": {
                                "ts_ms": ts,
                                "confirmed_position": 0.0,
                            },
                        }
                    },
                }

        store = RacingStore()
        alerter = alerts.Alerter()
        # First time.time() is inside run_alert_pass AFTER store.alert_summary() returns!
        with (
            mock.patch.object(monitor, "markets", return_value=[]),
            mock.patch.object(monitor, "services", return_value={}),
            mock.patch.object(monitor, "source_digest", return_value={}),
            mock.patch.object(monitor, "disk_status", return_value={}),
            mock.patch.object(monitor, "flywheel_status", return_value={}),
            mock.patch.object(monitor.time, "time", return_value=1_796_525_000.010),
        ):
            active = monitor.run_alert_pass(store, alerter)
        self.assertIsNone(store.seen_now_ms)
        self.assertFalse(any("telemetry_stale" in a["key"] for a in active), active)

    def test_tmpfiles_leaves_telemetry_expiry_to_ingest_offsets(self):
        config = Path(__file__).with_name("aleph-tx-telemetry.conf").read_text().splitlines()
        entries = [line.split() for line in config if line.startswith("d /var/lib/aleph-tx-telemetry ")]
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0][5], "-")

    def test_installer_requires_authoritative_unit_state(self):
        import os
        import subprocess
        with _exec_safe_tempdir() as tmp:
            fake = Path(tmp) / "systemctl"
            fake.write_text('#!/bin/sh\nprintf "%s\\n" "$PROPERTY_REPLY"\nexit "$PROPERTY_RC"\n')
            fake.chmod(0o700)
            for rc, props, allowed in [
                (0, "LoadState=loaded\nActiveState=inactive", True),
                (0, "LoadState=loaded\nActiveState=failed", True),
                (0, "LoadState=masked\nActiveState=inactive", True),
                (0, "LoadState=masked\nActiveState=failed", True),
                (4, "LoadState=not-found\nActiveState=inactive", True),
                (0, "ActiveState=active\nLoadState=loaded", False),
                (0, "LoadState=masked\nActiveState=active", False),
                (0, "LoadState=masked\nActiveState=deactivating", False),
                (1, "LoadState=masked\nActiveState=inactive", False),
                (1, "", False), (0, "", False),
                (1, "LoadState=loaded\nActiveState=inactive", False),
            ]:
                env = {**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"],
                       "PROPERTY_RC": str(rc), "PROPERTY_REPLY": props}
                result = subprocess.run(["bash", str(Path(__file__).with_name("check-stopped-units.sh")), "synthetic"],
                                        env=env, capture_output=True)
                self.assertEqual(result.returncode == 0, allowed, (rc,props))

    def test_restore_unit_archive_preserves_masked_units_and_updates_active_units(self):
        import os
        import shutil
        import subprocess
        import sys

        oasis_dir = Path(__file__).resolve().parent
        with _exec_safe_tempdir() as tmp:
            root = Path(tmp)
            sysd = root / "etc_systemd"
            run_sysd = root / "run_systemd"
            sysd.mkdir()
            run_sysd.mkdir()
            rel_old = root / "releases" / "20261215-aaaaaaaaaaaa"
            rel_new = root / "releases" / "20261216-bbbbbbbbbbbb"
            (rel_old / "systemd").mkdir(parents=True)
            (rel_new / "systemd").mkdir(parents=True)
            (rel_old / "release.json").write_text(json.dumps({"id": rel_old.name}), encoding="utf-8")
            (rel_new / "release.json").write_text(json.dumps({"id": rel_new.name}), encoding="utf-8")

            # Exercise ALL systemd.unit(5) mask forms simultaneously:
            # 1) persistent /dev/null symlink in /etc/systemd/system
            # 2) persistent 0-byte regular file in /etc/systemd/system
            # 3) runtime /dev/null symlink in /run/systemd/system (no /etc file)
            # 4) runtime 0-byte regular file in /run/systemd/system (no /etc file)
            (sysd / "aleph-tx-live.service").symlink_to("/dev/null")
            (sysd / "aleph-tx-arcus-xyz.service").write_bytes(b"")
            (run_sysd / "aleph-tx-flywheel.service").symlink_to("/dev/null")
            (run_sysd / "aleph-tx-flywheel.timer").write_bytes(b"")

            (sysd / "aleph-tx-pair-basis.service").write_text("[Unit]\nDescription=old\n", encoding="utf-8")
            (sysd / "aleph-tx-feeder.service").write_text("[Unit]\nDescription=old-feeder\n", encoding="utf-8")
            (sysd / "aleph-tx-monitor.service").write_text("[Unit]\nDescription=old-monitor\n", encoding="utf-8")
            (sysd / "aleph-tx-alert@.service").write_text("[Unit]\nDescription=old-alert\n", encoding="utf-8")

            for rel, tag in ((rel_old, "old"), (rel_new, "new")):
                for unit in (
                    "aleph-tx-live.service",
                    "aleph-tx-arcus-xyz.service",
                    "aleph-tx-flywheel.service",
                    "aleph-tx-flywheel.timer",
                    "aleph-tx-pair-basis.service",
                    "aleph-tx-feeder.service",
                    "aleph-tx-monitor.service",
                    "aleph-tx-alert@.service",
                ):
                    (rel / "systemd" / unit).write_text(f"[Unit]\nDescription={tag}-{unit}\n", encoding="utf-8")

            # Remove arcus-xyz + flywheel.service from rel_old to exercise the rollback removal branch against masks.
            (rel_old / "systemd" / "aleph-tx-arcus-xyz.service").unlink()
            (rel_old / "systemd" / "aleph-tx-flywheel.service").unlink()

            # Smart mock systemctl that mirrors real systemd.unit(5) precedence, rejects raw template queries,
            # and supports injecting unknown mask sources or masked/active faults via FAKE_UNIT_OVERRIDES.
            fake_bin = root / "bin"
            fake_bin.mkdir()
            calls_log = root / "systemctl_show_calls.log"
            fake_ctl = fake_bin / "systemctl"
            fake_ctl.write_text(
                f"#!{sys.executable}\n"
                "import json, os, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "unit = args[-1] if args else ''\n"
                f"with open({str(calls_log)!r}, 'a', encoding='utf-8') as f:\n"
                "    f.write(unit + '\\n')\n"
                "if '@.' in unit:\n"
                "    sys.stderr.write(f'Unit name {unit} is neither a valid invocation ID nor unit name.\\n')\n"
                "    sys.exit(1)\n"
                "overrides = json.loads(os.environ.get('FAKE_UNIT_OVERRIDES', '{}'))\n"
                "if unit in overrides:\n"
                "    ov = overrides[unit]\n"
                "    if ov.get('props'):\n"
                "        print(ov['props'])\n"
                "    sys.exit(int(ov.get('rc', 0)))\n"
                "etc_dir = pathlib.Path(os.environ['ALEPH_SYSTEMD_DIR'])\n"
                "run_dir = pathlib.Path(os.environ['ALEPH_RUNTIME_SYSTEMD_DIR'])\n"
                "def is_mask(p: pathlib.Path) -> bool:\n"
                "    if p.is_symlink():\n"
                "        return os.readlink(p) == '/dev/null' or str(p.resolve(strict=False)) == '/dev/null'\n"
                "    return p.is_file() and p.stat().st_size == 0\n"
                "lookup = unit.replace('@aleph-mask-probe.', '@.')\n"
                "ep, rp = etc_dir / lookup, run_dir / lookup\n"
                "if is_mask(ep):\n"
                "    print('LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked')\n"
                "elif not ep.exists() and not ep.is_symlink() and is_mask(rp):\n"
                "    print('LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked-runtime')\n"
                "elif ep.is_file():\n"
                "    print('LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled')\n"
                "else:\n"
                "    print('LoadState=not-found\\nActiveState=inactive\\nUnitFileState=')\n",
                encoding="utf-8",
            )
            fake_ctl.chmod(0o700)

            base_env = {
                **os.environ,
                "PATH": str(fake_bin) + os.pathsep + os.environ["PATH"],
                "ALEPH_SYSTEMD_DIR": str(sysd),
                "ALEPH_RUNTIME_SYSTEMD_DIR": str(run_sysd),
            }

            cmd = (
                f'set -euo pipefail; '
                f'systemd_dir="{sysd}"; '
                f'run_priv() {{ "$@"; }}; '
                f'source "{oasis_dir / "release-state.sh"}"; '
                f'restore_unit_archive "{rel_new}" "{rel_old}"; '
                f'restore_unit_archive "{rel_old}" "{rel_new}"'
            )
            subprocess.run(["bash", "-c", cmd], env=base_env, check=True)

            # Template unit must have been queried via instantiated probe, never raw `@.`.
            queried = calls_log.read_text(encoding="utf-8").splitlines()
            self.assertIn("aleph-tx-alert@aleph-mask-probe.service", queried)
            self.assertNotIn("aleph-tx-alert@.service", queried)

            # 1) Persistent /dev/null symlink preserved.
            live_path = sysd / "aleph-tx-live.service"
            self.assertTrue(live_path.is_symlink(), "aleph-tx-live.service was unmasked!")
            self.assertEqual(os.readlink(live_path), "/dev/null")

            # 2) Persistent 0-byte regular file mask preserved (still regular, still 0 bytes, never replaced/deleted!).
            arcus_path = sysd / "aleph-tx-arcus-xyz.service"
            self.assertTrue(arcus_path.is_file() and not arcus_path.is_symlink(), "0-byte mask altered!")
            self.assertEqual(arcus_path.stat().st_size, 0, "0-byte mask was overwritten with unit content!")

            # 3 & 4) Runtime masks preserved AND NOT shadowed by creating units in /etc/systemd/system!
            for runtime_unit in ("aleph-tx-flywheel.service", "aleph-tx-flywheel.timer"):
                etc_unit = sysd / runtime_unit
                self.assertFalse(etc_unit.exists() or etc_unit.is_symlink(), f"{runtime_unit} was shadowed!")
            self.assertTrue((run_sysd / "aleph-tx-flywheel.service").is_symlink())
            self.assertEqual((run_sysd / "aleph-tx-flywheel.timer").stat().st_size, 0)

            # Active unmasked units (including template unit) must be updated by restore_unit_archive.
            self.assertIn("old-aleph-tx-pair-basis.service", (sysd / "aleph-tx-pair-basis.service").read_text())
            self.assertIn("old-aleph-tx-feeder.service", (sysd / "aleph-tx-feeder.service").read_text())
            self.assertIn("old-aleph-tx-alert@.service", (sysd / "aleph-tx-alert@.service").read_text())

            # Fail-closed #1: unknown mask source (systemd reports masked, but neither /etc nor /run has a mask)
            # AND Fail-closed #2: masked unit with ActiveState=active -> MUST abort BEFORE mutating ANY unit!
            before_feeder = (sysd / "aleph-tx-feeder.service").read_text(encoding="utf-8")
            for label, overrides in (
                (
                    "unknown_mask_source",
                    {
                        "aleph-perp-capture-bulk.service": {
                            "rc": 0,
                            "props": "LoadState=masked\nActiveState=inactive\nUnitFileState=masked",
                        }
                    },
                ),
                (
                    "masked_active",
                    {
                        "aleph-tx-live.service": {
                            "rc": 0,
                            "props": "LoadState=masked\nActiveState=active\nUnitFileState=masked",
                        }
                    },
                ),
            ):
                fail_cmd = (
                    f'set -euo pipefail; '
                    f'systemd_dir="{sysd}"; '
                    f'run_priv() {{ "$@"; }}; '
                    f'source "{oasis_dir / "release-state.sh"}"; '
                    f'restore_unit_archive "{rel_new}" "{rel_old}"'
                )
                fail_proc = subprocess.run(
                    ["bash", "-c", fail_cmd],
                    env={**base_env, "FAKE_UNIT_OVERRIDES": json.dumps(overrides)},
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(fail_proc.returncode, 0, f"{label} should have failed closed!")
                # Two-pass atomicity: feeder unit must NOT have been partially updated to rel_new!
                self.assertEqual((sysd / "aleph-tx-feeder.service").read_text(encoding="utf-8"), before_feeder, label)

            # Fail-closed #3: mid-scan TOCTOU mask created after pair-basis was scanned must be preserved & abort!
            toctou_ctl = fake_bin / "systemctl"
            orig_ctl_src = toctou_ctl.read_text(encoding="utf-8")
            toctou_hook = (
                "if os.environ.get('INJECT_TOCTOU_MASK') == '1' and unit == 'aleph-perp-capture-bulk.service':\n"
                "    pb = pathlib.Path(os.environ['ALEPH_SYSTEMD_DIR']) / 'aleph-tx-pair-basis.service'\n"
                "    if pb.exists() or pb.is_symlink():\n"
                "        pb.unlink()\n"
                "    pb.symlink_to('/dev/null')\n"
            )
            toctou_ctl.write_text(
                orig_ctl_src.replace(
                    "overrides = json.loads(",
                    toctou_hook + "overrides = json.loads(",
                ),
                encoding="utf-8",
            )
            toctou_cmd = (
                f'set -euo pipefail; '
                f'systemd_dir="{sysd}"; '
                f'run_priv() {{ "$@"; }}; '
                f'source "{oasis_dir / "release-state.sh"}"; '
                f'restore_unit_archive "{rel_new}" "{rel_old}"'
            )
            toctou_proc = subprocess.run(
                ["bash", "-c", toctou_cmd],
                env={**base_env, "INJECT_TOCTOU_MASK": "1"},
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(toctou_proc.returncode, 0, toctou_proc.stdout)
            self.assertIn("Mask appeared for aleph-tx-pair-basis.service", toctou_proc.stderr)
            pb_path = sysd / "aleph-tx-pair-basis.service"
            self.assertTrue(pb_path.is_symlink(), "newly created TOCTOU mask was overwritten!")
            self.assertEqual(os.readlink(pb_path), "/dev/null")
            # Restore pair-basis regular file for the standalone rollback checks below.
            pb_path.unlink()
            pb_path.write_text("[Unit]\nDescription=old-aleph-tx-pair-basis.service\n", encoding="utf-8")

            # Verify standalone rollback.sh (without sibling check-stopped-units.sh) honors all masks and fails closed.
            standalone_dir = root / "standalone"
            standalone_dir.mkdir()
            shutil.copy2(oasis_dir / "rollback.sh", standalone_dir / "rollback.sh")
            shutil.copy2(oasis_dir / "release-state.sh", standalone_dir / "release-state.sh")
            shutil.copy2(oasis_dir / "preflight_node.py", standalone_dir / "preflight_node.py")
            (rel_old / ".verified").write_text(f"{rel_old.name}\n", encoding="utf-8")
            (rel_old / "release.json").write_text(json.dumps({"id": rel_old.name}), encoding="utf-8")
            (rel_old / "bin").mkdir(exist_ok=True)
            for bname in ("feeder-app", "perp-capture", "cross_venue", "lighter_inventory_mm"):
                (rel_old / "bin" / bname).write_bytes(b"#!/bin/sh\n")
                (rel_old / "bin" / bname).chmod(0o755)
            (rel_old / "lib").mkdir(exist_ok=True)
            (rel_old / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"ELF")
            (root / "current").symlink_to(rel_new)

            for overrides, ok in [
                ({}, True),
                (
                    {
                        "aleph-tx-live.service": {
                            "rc": 0,
                            "props": "LoadState=masked\nActiveState=active\nUnitFileState=masked",
                        }
                    },
                    False,
                ),
                (
                    {
                        "aleph-perp-capture-bulk.service": {
                            "rc": 0,
                            "props": "LoadState=masked\nActiveState=inactive\nUnitFileState=masked",
                        }
                    },
                    False,
                ),
                (
                    {
                        "aleph-tx-monitor.service": {
                            "rc": 7,
                            "props": "",
                        }
                    },
                    False,
                ),
            ]:
                env = {
                    **base_env,
                    "ALEPH_ROOT": str(root),
                    "ALEPH_NO_SUDO": "1",
                    "ALEPH_PYTHON_BIN": sys.executable,
                    "FAKE_UNIT_OVERRIDES": json.dumps(overrides),
                }
                proc = subprocess.run(
                    ["bash", str(standalone_dir / "rollback.sh"), "--dry-run"],
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(proc.returncode == 0, ok, (overrides, proc.stdout, proc.stderr))
                if not ok:
                    self.assertNotIn("[dry-run]", proc.stdout)

    def test_prune_telemetry_dir_verifies_ingest_offsets_before_unlink(self):
        import os
        import subprocess
        import sys

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db_path = root / "monitor.sqlite3"
            now_secs = 2_000_000.0
            old_ts = now_secs - 10 * 86_400

            pending = root / "pending.jsonl"
            session_line = json.dumps(
                {"type": "session", "ts_ms": 1_000, "exchange": "lighter", "symbol": "ETH", "account": 1}
            )
            fill_line = json.dumps(fill(2_000, "buy", 2000.0, 0.2, 0.0, 501, fee_source="explicit_zero"))
            pending.write_text(session_line + "\n" + fill_line + "\n", encoding="utf-8")
            os.utime(pending, (old_ts, old_ts))

            # Direct offset guard refuses to delete an uningested expired file.
            blocked = prune_telemetry_dir(
                root, max_age_days=7, now_secs=now_secs, ingested_offsets={}, require_ingested=True
            )
            self.assertEqual(blocked["deleted"], [])
            self.assertEqual(blocked["skipped_uningested"], ["pending.jsonl"])
            self.assertTrue(pending.is_file())

            # Partial offset also refuses deletion.
            st = os.stat(pending)
            partial = prune_telemetry_dir(
                root,
                max_age_days=7,
                now_secs=now_secs,
                ingested_offsets={"pending.jsonl": (st.st_ino, st.st_size - 5)},
                require_ingested=True,
            )
            self.assertEqual(partial["deleted"], [])
            self.assertTrue(pending.is_file())

            # CLI `--db` flushes ingest BEFORE deleting so fills survive in SQLite.
            cli = Path(__file__).resolve().parent / "telemetry_store.py"
            subprocess.run(
                [sys.executable, str(cli), "prune", "--dir", str(root), "--db", str(db_path),
                 "--max-age-days", "7", "--retention-days", "14"],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertFalse(pending.exists())
            store = TelemetryStore(db_path, root)
            try:
                self.assertEqual(len(store.fills()), 1)
                self.assertEqual(store.fills()[0]["trade_id"], 501)
            finally:
                store.db.close()

    def test_parse_retention_days_handles_invalid_env_gracefully(self):
        self.assertEqual(monitor.parse_retention_days("14"), 14.0)
        self.assertEqual(monitor.parse_retention_days("0"), 0.0)
        self.assertEqual(monitor.parse_retention_days("not-a-number"), 14.0)
        self.assertEqual(monitor.parse_retention_days("nan"), 14.0)
        self.assertEqual(monitor.parse_retention_days("-3"), 14.0)
        self.assertEqual(monitor.parse_retention_days(""), 14.0)

    def test_unit_summaries_reports_no_session_for_managed_basis_units(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            db_path = root / "telemetry.sqlite3"
            (root / "live.jsonl").write_text(
                json.dumps({
                    "type": "session",
                    "ts_ms": 1_000_000,
                    "exchange": "lighter",
                    "symbol": "ETH",
                    "account": 1,
                    "hedge_account": "0xhl",
                }) + "\n",
                encoding="utf-8",
            )
            store = TelemetryStore(db_path, root)
            try:
                store.ingest()
                units = store.unit_summaries(now_ms=1_005_000)
                self.assertEqual(units["aleph-tx-live"]["telemetry_status"], "ok")
                self.assertIsNotNone(units["aleph-tx-live"]["session"])
                self.assertNotIn("aleph-tx-arcus-xyz", units)
                for unit in ("aleph-tx-arcus-core-mu", "aleph-tx-xyz-lighter"):
                    self.assertEqual(units[unit]["telemetry_status"], "awaiting_session")
                    self.assertIsNone(units[unit]["session"])
                    self.assertIsNone(units[unit]["snapshot"])

                summary = store.alert_summary(now_ms=1_005_000)
                self.assertEqual(summary["unit_sessions"], units)
                res = alerts.evaluate(
                    {"services": {"aleph-tx-arcus-core-mu": {"ActiveState": "active"}}, "markets": []},
                    summary,
                    1_005_000,
                )
                self.assertIsInstance(res, list)
            finally:
                store.db.close()


class ExpandOnlyMigrationAndDeployTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.file = self.dir / "s1.jsonl"

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, *records):
        with self.file.open("a", encoding="utf-8") as handle:
            for record in records:
                handle.write(json.dumps(record) + "\n")

    def test_expand_only_ddl_and_migrations_forbid_drop_or_rename(self):
        ddl_blocks = [telemetry_store.SCHEMA]
        migration_groups = (
            telemetry_store.SESSION_MIGRATIONS,
            telemetry_store.SNAPSHOT_MIGRATIONS,
            telemetry_store.MARK_MIGRATIONS,
            telemetry_store.DAILY_LOSS_MIGRATIONS,
            telemetry_store.GUARD_MIGRATIONS,
            telemetry_store.ATTRIBUTION_MIGRATIONS,
            telemetry_store.HEDGE_FILL_MIGRATIONS,
            telemetry_store.FILL_MIGRATIONS,
        )
        for group in migration_groups:
            for name, col_ddl in group:
                ddl_blocks.append(f"{name} {col_ddl}")
        for block in ddl_blocks:
            self.assertIsNone(re.search(r"\b(DROP|RENAME)\b", block, re.IGNORECASE), block)
        store_src = Path(telemetry_store.__file__).read_text(encoding="utf-8")
        # TelemetryStore.__init__ and schema definitions must only expand tables, never drop/rename.
        init_src = store_src.split("def __init__", 1)[1].split("def ingest", 1)[0]
        self.assertIsNone(re.search(r"\b(DROP|RENAME)\b", init_src, re.IGNORECASE))

    def test_expand_only_lossless_upgrade_from_legacy_v1_schema(self):
        path = self.dir / "legacy_v1.sqlite3"
        db = sqlite3.connect(path)
        db.executescript(
            """
            CREATE TABLE ingest_offsets (file TEXT PRIMARY KEY, inode INTEGER NOT NULL, offset INTEGER NOT NULL);
            CREATE TABLE ingest_records (
                session_id TEXT NOT NULL, offset INTEGER NOT NULL, PRIMARY KEY (session_id, offset)
            ) WITHOUT ROWID;
            CREATE TABLE sessions (
                session_id TEXT PRIMARY KEY, network TEXT, exchange TEXT, symbol TEXT,
                market_id INTEGER, account INTEGER, hedge_account TEXT,
                started_ms INTEGER, last_ms INTEGER, stopped_ms INTEGER,
                position REAL NOT NULL DEFAULT 0, avg_cost REAL NOT NULL DEFAULT 0,
                realized REAL NOT NULL DEFAULT 0, fees REAL NOT NULL DEFAULT 0,
                volume REAL NOT NULL DEFAULT 0, fills INTEGER NOT NULL DEFAULT 0,
                buy_volume REAL NOT NULL DEFAULT 0, sell_volume REAL NOT NULL DEFAULT 0,
                stream_lost INTEGER NOT NULL DEFAULT 0, rejected INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE fills (
                session_id TEXT NOT NULL, offset INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
                exchange_ts_ns INTEGER, client_order_id INTEGER, side TEXT NOT NULL,
                price REAL NOT NULL, size REAL NOT NULL, notional REAL NOT NULL,
                fee REAL NOT NULL, trade_id INTEGER NOT NULL, realized_delta REAL NOT NULL,
                position_after REAL NOT NULL, avg_cost_after REAL NOT NULL,
                net_pnl_after REAL NOT NULL, PRIMARY KEY (session_id, offset)
            );
            CREATE TABLE hedge_fills (
                session_id TEXT NOT NULL, offset INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
                venue TEXT NOT NULL, client_order_id TEXT NOT NULL, side TEXT NOT NULL,
                price REAL NOT NULL, price_source TEXT, size REAL NOT NULL, notional REAL NOT NULL,
                fee REAL NOT NULL, realized_delta REAL NOT NULL, position_after REAL NOT NULL,
                PRIMARY KEY (session_id, offset)
            );
            CREATE TABLE snapshots (
                session_id TEXT NOT NULL, ts_ms INTEGER NOT NULL, equity REAL,
                session_start_equity REAL, available_balance REAL, margin_usage REAL,
                exchange_position REAL, quote_position REAL, confirmed_position REAL,
                pending_exposure REAL, worst_case_long REAL, worst_case_short REAL,
                mid REAL, spread_bps REAL, adverse_selection REAL, trade_cash_flow REAL,
                total_fees REAL, fill_count INTEGER, orders_placed INTEGER,
                orders_rejected INTEGER, active_orders INTEGER, dropped INTEGER,
                PRIMARY KEY (session_id, ts_ms)
            );
            """
        )
        db.execute(
            "INSERT INTO sessions (session_id, network, exchange, symbol, started_ms, last_ms, position, fills)"
            " VALUES ('v1_sess', 'Mainnet', 'lighter', 'ETH', 1000, 1200, 0.1, 1)"
        )
        db.execute(
            "INSERT INTO fills (session_id, offset, ts_ms, client_order_id, side, price, size, notional,"
            " fee, trade_id, realized_delta, position_after, avg_cost_after, net_pnl_after)"
            " VALUES ('v1_sess', 0, 1100, 1, 'buy', 2000.0, 0.1, 200.0, 0.0, 777, 0.0, 0.1, 2000.0, 0.0)"
        )
        db.execute(
            "INSERT INTO snapshots (session_id, ts_ms, equity, mid) VALUES ('v1_sess', 1200, 1000.0, 2010.0)"
        )
        db.commit()
        db.close()

        store = TelemetryStore(str(path), self.dir)
        try:
            self.write(
                {"type": "session", "ts_ms": 2000, "exchange": "lighter", "symbol": "BTC"},
                fill(2100, "buy", 50_000.0, 0.01, 0.0, 888, fee_source="explicit_zero"),
                {"type": "snapshot", "ts_ms": 2200, "mid": 50_100.0, "defense_regime": "normal"},
            )
            self.assertEqual(store.ingest(), 3)
            v1 = store.session("v1_sess")
            assert v1 is not None
            self.assertEqual(v1["fills"], 1)
            self.assertEqual(v1["hedge_fills"], 0)
            v1_fills = store.fills(session_id="v1_sess")
            self.assertEqual(len(v1_fills), 1)
            self.assertEqual(v1_fills[0]["trade_id"], 777)
            self.assertIsNone(v1_fills[0]["fee_source"])
            latest_v2 = store.latest_snapshot("s1")
            assert latest_v2 is not None
            self.assertEqual(latest_v2["defense_regime"], "normal")
        finally:
            store.db.close()

    def test_expand_only_forward_compatible_read_after_extra_columns_exist(self):
        path = self.dir / "forward_compat.sqlite3"
        store = TelemetryStore(str(path), self.dir)
        self.write(
            {"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"},
            fill(1100, "buy", 2000.0, 0.1, 0.0, 991, fee_source="explicit_zero"),
            {"type": "snapshot", "ts_ms": 1200, "equity": 1000.0, "mid": 2005.0},
        )
        store.ingest()
        # Simulate a newer release expanding the schema with extra nullable/defaulted columns.
        store.db.execute("ALTER TABLE sessions ADD COLUMN future_flag INTEGER DEFAULT 7")
        store.db.execute("ALTER TABLE snapshots ADD COLUMN future_metric REAL")
        store.db.execute("ALTER TABLE fills ADD COLUMN future_note TEXT")
        store.db.execute("ALTER TABLE hedge_fills ADD COLUMN future_note TEXT")
        store.db.execute("UPDATE snapshots SET future_metric = 42.5 WHERE session_id = 's1'")
        store.db.close()

        # Reopen with current store (simulating rollback) and continue reading & ingesting.
        rolled_back = TelemetryStore(str(path), self.dir)
        try:
            self.write(
                fill(1300, "sell", 2010.0, 0.1, 0.0, 992, coid=2, fee_source="explicit_zero"),
                {"type": "snapshot", "ts_ms": 1400, "equity": 1001.0, "mid": 2010.0},
            )
            self.assertEqual(rolled_back.ingest(), 2)
            summary = rolled_back.summary(now_ms=2000)
            session = summary["session"]
            assert session is not None
            self.assertEqual(session["future_flag"], 7)
            self.assertAlmostEqual(session["realized"], 1.0)
            self.assertEqual(len(rolled_back.fills(session_id="s1")), 2)
            snap = rolled_back.latest_snapshot("s1")
            assert snap is not None
            self.assertAlmostEqual(snap["equity"], 1001.0)
        finally:
            rolled_back.db.close()

    def test_check_stopped_units_defaults_and_rollback_dry_run(self):
        import os
        import subprocess

        with _exec_safe_tempdir() as tmp:
            root = Path(tmp)
            fake_bin = root / "bin"
            fake_bin.mkdir()
            calls_log = root / "systemctl_calls.log"
            fake_systemctl = fake_bin / "systemctl"
            fake_systemctl.write_text(
                "#!/bin/sh\n"
                f'printf "%s\\n" "$*" >> "{calls_log}"\n'
                'printf "LoadState=loaded\\nActiveState=inactive\\n"\n'
                "exit 0\n",
                encoding="utf-8",
            )
            fake_systemctl.chmod(0o700)

            env = {**os.environ, "PATH": str(fake_bin) + os.pathsep + os.environ["PATH"]}
            check_script = Path(__file__).with_name("check-stopped-units.sh")
            subprocess.run(["bash", str(check_script)], env=env, capture_output=True, text=True, check=True)
            calls = calls_log.read_text(encoding="utf-8")
            for unit in (
                "aleph-tx-live.service",
                "aleph-tx-arcus-xyz.service",
                "aleph-tx-pair-basis.service",
                "aleph-tx-entropy-lighter.service",
                "aleph-tx-arcus-rh.service",
                "aleph-tx-arcus-core-mu.service",
                "aleph-tx-xyz-lighter.service",
                "aleph-tx-lighter-queue-mm.service",
            ):
                self.assertIn(unit, calls)

            # Verify rollback.sh --dry-run resolves previous release and validates systemd archive.
            oasis_root = root / "opt"
            rel1 = oasis_root / "releases" / "20261201-aaaaaaaaaaaa"
            rel2 = oasis_root / "releases" / "20261202-bbbbbbbbbbbb"
            (rel1 / "systemd").mkdir(parents=True)
            (rel2 / "systemd").mkdir(parents=True)
            (rel1 / "systemd" / "aleph-tx-monitor.service").write_text("[Unit]\n", encoding="utf-8")
            (rel1 / ".verified").write_text("20261201-aaaaaaaaaaaa\n", encoding="utf-8")
            (rel2 / "systemd" / "aleph-tx-monitor.service").write_text("[Unit]\n", encoding="utf-8")
            (rel2 / ".verified").write_text("20261202-bbbbbbbbbbbb\n", encoding="utf-8")
            (rel1 / "systemd" / "aleph-tx-feeder.service").write_text("[Unit]\n", encoding="utf-8")
            (rel1 / "release.json").write_text(json.dumps({"id": rel1.name}), encoding="utf-8")
            (rel1 / "bin").mkdir(exist_ok=True)
            for bname in ("feeder-app", "perp-capture", "cross_venue", "lighter_inventory_mm"):
                (rel1 / "bin" / bname).write_bytes(b"#!/bin/sh\n")
                (rel1 / "bin" / bname).chmod(0o755)
            (rel1 / "lib").mkdir(exist_ok=True)
            (rel1 / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"ELF")
            (oasis_root / "current").symlink_to(rel2)

            rollback_script = Path(__file__).with_name("rollback.sh")
            systemd_dir = root / "systemd"
            systemd_dir.mkdir()
            env.update(ALEPH_NO_SUDO="1", ALEPH_SYSTEMD_DIR=str(systemd_dir))
            dry_proc = subprocess.run(
                ["bash", str(rollback_script), "--dry-run"],
                env={**env, "ALEPH_ROOT": str(oasis_root), "ALEPH_PYTHON_BIN": sys.executable},
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("20261201-aaaaaaaaaaaa", dry_proc.stdout)
            self.assertIn("aleph-tx-feeder.service aleph-tx-monitor.service", dry_proc.stdout)
            self.assertEqual((oasis_root / "current").resolve(), rel2.resolve())

    def test_install_portable_rpath_prereg_and_cpu_affinity_layout(self):
        oasis_dir = Path(__file__).resolve().parent
        install_src = (oasis_dir / "install.sh").read_text(encoding="utf-8")
        release_state_src = (oasis_dir / "release-state.sh").read_text(encoding="utf-8")
        self.assertIn("/etc/aleph-tx/prereg", install_src)
        self.assertIn("${ALEPH_VERIFY_PORTABLE_RPATH:-1}", install_src)
        self.assertIn("pair_basis", install_src)
        self.assertIn("lighter_queue_mm", install_src)
        self.assertIn("aleph-tx-pair-basis.service", release_state_src)
        self.assertIn("aleph-tx-lighter-queue-mm.service", release_state_src)

        live_unit = (oasis_dir / "aleph-tx-live.service").read_text(encoding="utf-8")
        arcus_unit = (oasis_dir / "aleph-tx-arcus-xyz.service").read_text(encoding="utf-8")
        pair_unit = (oasis_dir / "aleph-tx-pair-basis.service").read_text(encoding="utf-8")
        self.assertIn("CPUAffinity=1", live_unit)
        self.assertIn("CPUAffinity=2", arcus_unit)
        self.assertNotIn("CPUAffinity=1\n", arcus_unit)
        self.assertIn("CPUAffinity=2", pair_unit)
        self.assertNotIn("CPUAffinity=1\n", pair_unit)
        self.assertIn("--portfolio-check", pair_unit)
        self.assertIn("--portfolio-canary", pair_unit)
        self.assertNotIn("--portfolio-preflight", pair_unit)

    def test_ingest_tracks_corrupt_lines_and_truncated_files_strictly_on_jsonl(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Non-.jsonl files (e.g. *.ndjson) must remain untouched by TelemetryStore.ingest().
            (root / "ignored_journal.ndjson").write_text("{corrupt\n", encoding="utf-8")
            sess_path = root / "s_corrupt.jsonl"
            lines = [
                json.dumps({"type": "session", "ts_ms": 1_000, "exchange": "lighter", "symbol": "ETH", "account": 1}),
                "{not-valid-json",
                "[1, 2, 3]",
                '"bare-string"',
                "null",
                json.dumps(fill(2_000, "buy", 2000.0, 0.1, 0.0, 101, fee_source="explicit_zero")),
            ]
            sess_path.write_text("\n".join(lines) + "\n", encoding="utf-8")

            store = TelemetryStore(":memory:", root)
            try:
                ingested = store.ingest()
                self.assertEqual(ingested, 2)
                self.assertEqual(store.corrupt_lines, 4)
                self.assertEqual(store.truncated_files, 0)
                self.assertEqual(store.ingest_health(), {"corrupt_lines": 4, "truncated_files": 0})

                # Idle re-ingest (st_size == offset) must NOT count as file truncation.
                self.assertEqual(store.ingest(), 0)
                self.assertEqual(store.truncated_files, 0)
                self.assertEqual(store.corrupt_lines, 4)

                # Truncating the file (st_size < offset) increments truncated_files once per event.
                sess_path.write_text("{}\n", encoding="utf-8")
                self.assertEqual(store.ingest(), 0)
                self.assertEqual(store.truncated_files, 1)
                self.assertEqual(store.ingest_health(), {"corrupt_lines": 4, "truncated_files": 1})

                # Re-polling the same unchanged truncated file does not runaway-increment.
                self.assertEqual(store.ingest(), 0)
                self.assertEqual(store.truncated_files, 1)

                # Truncating further to empty triggers a distinct truncation observation.
                sess_path.write_text("", encoding="utf-8")
                self.assertEqual(store.ingest(), 0)
                self.assertEqual(store.truncated_files, 2)
            finally:
                store.db.close()


class EquityAttributionTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.file = self.dir / "s_attr.jsonl"
        self.store = TelemetryStore(":memory:", self.dir)

    def tearDown(self):
        self.store.db.close()
        self.tmp.cleanup()

    def write(self, *records):
        with self.file.open("a", encoding="utf-8") as handle:
            for record in records:
                handle.write(json.dumps(record) + "\n")

    def test_balanced_session_reports_ok_and_null_absent_flows(self):
        self.write(
            {"type": "session", "ts_ms": 1_000, "network": "Mainnet", "exchange": "lighter",
             "symbol": "ETH", "market_id": 0, "account": 7},
            fill(1_100, "buy", 2000.0, 1.0, 0.25, 1, fee_source="rate_derived"),
            fill(1_200, "sell", 2015.0, 1.0, 0.25, 2, coid=2, fee_source="rate_derived"),
            {"type": "snapshot", "ts_ms": 1_300, "equity": 1014.5, "session_start_equity": 1000.0,
             "mid": 2015.0},
        )
        self.store.ingest()
        summary = self.store.summary(now_ms=2_000)
        snap = summary["snapshot"]
        assert snap is not None
        self.assertIsNone(snap["funding_usd"])
        self.assertIsNone(snap["transfer_usd"])

        attr = summary["session"]["equity_attribution"]
        self.assertEqual(attr, {
            "equity_change_usd": 14.5,
            "realized_pnl_usd": 15.0,
            "unrealized_pnl_usd": 0.0,
            "fees_usd": -0.5,
            "funding_usd": None,
            "transfers_usd": None,
            "explained_pnl_usd": 14.5,
            "unexplained_drift_usd": 0.0,
            "drift_flag": "ok",
        })

    def test_unexplained_deposit_or_funding_drift_flags_warning(self):
        self.write(
            {"type": "session", "ts_ms": 1_000, "network": "Mainnet", "exchange": "lighter",
             "symbol": "ETH", "market_id": 0, "account": 7},
            fill(1_100, "buy", 2000.0, 1.0, 0.5, 1, fee_source="rate_derived"),
            fill(1_200, "sell", 2010.0, 1.0, 0.5, 2, coid=2, fee_source="rate_derived"),
            # Trading PnL is +9.0, but equity jumped by +259.0 (unrecorded +250 deposit).
            {"type": "snapshot", "ts_ms": 1_300, "equity": 1259.0, "session_start_equity": 1000.0,
             "mid": 2010.0},
        )
        self.store.ingest()
        attr = self.store.summary(now_ms=2_000)["session"]["equity_attribution"]
        self.assertEqual(attr["equity_change_usd"], 259.0)
        self.assertEqual(attr["explained_pnl_usd"], 9.0)
        self.assertIsNone(attr["funding_usd"])
        self.assertIsNone(attr["transfers_usd"])
        self.assertEqual(attr["unexplained_drift_usd"], 250.0)
        self.assertEqual(attr["drift_flag"], "transfer_or_funding_drift")

        # Exact threshold boundary: max(1.0, 0.02 * abs(equity_change_usd)).
        at_floor = telemetry_store.compute_equity_attribution(
            {"equity_change": 10.0, "realized": 9.0, "unrealized": 0.0, "fees": 0.0, "total_pnl": 9.0},
            None,
        )
        assert at_floor is not None
        self.assertEqual(at_floor["unexplained_drift_usd"], 1.0)
        self.assertEqual(at_floor["drift_flag"], "ok")

        above_floor = telemetry_store.compute_equity_attribution(
            {"equity_change": 10.0, "realized": 8.99, "unrealized": 0.0, "fees": 0.0, "total_pnl": 8.99},
            None,
        )
        assert above_floor is not None
        self.assertEqual(above_floor["unexplained_drift_usd"], 1.01)
        self.assertEqual(above_floor["drift_flag"], "transfer_or_funding_drift")

        at_pct = telemetry_store.compute_equity_attribution(
            {"equity_change": 200.0, "realized": 196.0, "unrealized": 0.0, "fees": 0.0, "total_pnl": 196.0},
            None,
        )
        assert at_pct is not None
        self.assertEqual(at_pct["unexplained_drift_usd"], 4.0)
        self.assertEqual(at_pct["drift_flag"], "ok")

        above_pct = telemetry_store.compute_equity_attribution(
            {"equity_change": 200.0, "realized": 195.99, "unrealized": 0.0, "fees": 0.0, "total_pnl": 195.99},
            None,
        )
        assert above_pct is not None
        self.assertEqual(above_pct["unexplained_drift_usd"], 4.01)
        self.assertEqual(above_pct["drift_flag"], "transfer_or_funding_drift")

    def test_explicit_funding_and_transfer_explain_equity_jump(self):
        self.write(
            {"type": "session", "ts_ms": 1_000, "network": "Mainnet", "exchange": "lighter",
             "symbol": "ETH", "market_id": 0, "account": 7},
            fill(1_100, "buy", 2000.0, 1.0, 0.25, 1, fee_source="rate_derived"),
            fill(1_200, "sell", 2010.0, 1.0, 0.25, 2, coid=2, fee_source="rate_derived"),
            # Trading PnL = +9.5, funding = -1.5, transfer = +500.0 -> equity delta = +508.0.
            {"type": "snapshot", "ts_ms": 1_300, "equity": 1508.0, "session_start_equity": 1000.0,
             "mid": 2010.0, "funding_usd": -1.5, "transfer_usd": 500.0},
        )
        self.store.ingest()
        summary = self.store.summary(now_ms=2_000)
        snap = summary["snapshot"]
        assert snap is not None
        self.assertEqual(snap["funding_usd"], -1.5)
        self.assertEqual(snap["transfer_usd"], 500.0)

        attr = summary["session"]["equity_attribution"]
        self.assertEqual(attr, {
            "equity_change_usd": 508.0,
            "realized_pnl_usd": 10.0,
            "unrealized_pnl_usd": 0.0,
            "fees_usd": -0.5,
            "funding_usd": -1.5,
            "transfers_usd": 500.0,
            "explained_pnl_usd": 9.5,
            "unexplained_drift_usd": 0.0,
            "drift_flag": "ok",
        })

    def test_hedged_inventory_attributes_only_the_account_that_reported_equity(self):
        self.write(
            {"type": "session", "ts_ms": 1_000, "network": "Mainnet", "exchange": "lighter",
             "symbol": "ETH", "market_id": 0, "account": 7, "hedge_account": "0xaa"},
            fill(1_100, "buy", 2000.0, 1.0, 0.2, 1, fee_source="rate_derived"),
            {"type": "hedge_fill", "ts_ms": 1_150, "venue": "hyperliquid", "client_order_id": "h1",
             "side": "sell", "price": 2002.0, "price_source": "fill", "size": 1.0, "fee": 0.3,
             "fee_source": "configured_rate", "position_after": -1.0},
            # Mid=2010: lighter uPnL=+10.0, hedge uPnL=-8.0, total fees=0.5 -> combined=+1.5.
            {"type": "snapshot", "ts_ms": 1_300, "equity": 1009.8, "session_start_equity": 1000.0,
             "mid": 2010.0},
        )
        self.store.ingest()
        session = self.store.summary(now_ms=2_000)["session"]
        self.assertAlmostEqual(session["combined_pnl"], 1.5)
        attr = session["equity_attribution"]
        self.assertAlmostEqual(attr["equity_change_usd"], 9.8)
        self.assertEqual(attr["realized_pnl_usd"], 0.0)
        self.assertAlmostEqual(attr["unrealized_pnl_usd"], 10.0)
        self.assertAlmostEqual(attr["fees_usd"], -0.2)
        self.assertAlmostEqual(attr["explained_pnl_usd"], 9.8)
        self.assertEqual(attr["unexplained_drift_usd"], 0.0)
        self.assertEqual(attr["drift_flag"], "ok")

    def test_incomplete_valuation_marks_incomplete_and_none_drift(self):
        self.write(
            {"type": "session", "ts_ms": 1_000, "network": "Mainnet", "exchange": "lighter",
             "symbol": "ETH", "market_id": 0, "account": 7},
            fill(1_100, "buy", 2000.0, 1.0, 0.25, 1, fee_source="rate_derived"),
            # Open position with missing mid (0.0) leaves unrealized/total PnL as None.
            {"type": "snapshot", "ts_ms": 1_300, "equity": 1020.0, "session_start_equity": 1000.0,
             "mid": 0.0, "funding_usd": 1.0},
        )
        self.store.ingest()
        attr = self.store.summary(now_ms=2_000)["session"]["equity_attribution"]
        self.assertEqual(attr["equity_change_usd"], 20.0)
        self.assertIsNone(attr["unrealized_pnl_usd"])
        self.assertIsNone(attr["explained_pnl_usd"])
        self.assertIsNone(attr["unexplained_drift_usd"])
        self.assertEqual(attr["funding_usd"], 1.0)
        self.assertEqual(attr["drift_flag"], "incomplete")

    def test_missing_or_non_finite_equity_change_returns_none_and_rejects_bad_flows(self):
        self.assertIsNone(telemetry_store.compute_equity_attribution({"equity_change": None}, None))
        self.assertIsNone(telemetry_store.compute_equity_attribution({"equity_change": float("nan")}, None))
        self.assertIsNone(telemetry_store.compute_equity_attribution({"equity_change": float("inf")}, None))
        self.assertIsNone(telemetry_store.compute_equity_attribution({"equity_change": True}, None))

        # Booleans and non-finite strings in snapshot funding/transfer must stay NULL on ingest.
        self.write(
            {"type": "session", "ts_ms": 1_000, "exchange": "lighter", "symbol": "ETH"},
            {"type": "snapshot", "ts_ms": 1_100, "equity": 1000.0, "session_start_equity": 1000.0,
             "funding_usd": True, "transfer_usd": "NaN"},
        )
        self.store.ingest()
        snap = self.store.latest_snapshot("s_attr")
        assert snap is not None
        self.assertIsNone(snap["funding_usd"])
        self.assertIsNone(snap["transfer_usd"])

    def test_expand_only_migration_adds_funding_and_transfer_columns_to_legacy_db(self):
        db_path = self.dir / "legacy_pre_attr.sqlite3"
        raw = sqlite3.connect(db_path)
        raw.executescript(telemetry_store.SCHEMA)
        raw.execute(
            "INSERT INTO sessions (session_id, exchange, symbol, started_ms, last_ms)"
            " VALUES ('old_s', 'lighter', 'ETH', 1000, 1200)"
        )
        raw.execute(
            "INSERT INTO snapshots (session_id, ts_ms, equity, session_start_equity, mid)"
            " VALUES ('old_s', 1200, 1005.0, 1000.0, 2000.0)"
        )
        raw.commit()
        raw.close()

        upgraded = TelemetryStore(str(db_path), self.dir)
        try:
            cols = {r["name"] for r in upgraded.db.execute("PRAGMA table_info(snapshots)")}
            self.assertIn("funding_usd", cols)
            self.assertIn("transfer_usd", cols)
            old_snap = upgraded.latest_snapshot("old_s")
            assert old_snap is not None
            self.assertIsNone(old_snap["funding_usd"])
            self.assertIsNone(old_snap["transfer_usd"])
            summary = upgraded.summary(now_ms=2_000, session_id="old_s")
            attr = summary["session"]["equity_attribution"]
            self.assertEqual(attr["equity_change_usd"], 5.0)
            self.assertEqual(attr["unexplained_drift_usd"], 5.0)
            self.assertEqual(attr["drift_flag"], "transfer_or_funding_drift")
        finally:
            upgraded.db.close()

    def test_unreadable_jsonl_does_not_starve_other_sessions_and_recovers(self):
        bad_path = self.dir / "a_unreadable.jsonl"
        good_path = self.dir / "b_readable.jsonl"
        bad_path.write_text('{"type":"session","ts_ms":1000,"exchange":"pair_basis_portfolio"}\n', encoding="utf-8")
        good_path.write_text(
            '{"type":"session","ts_ms":2000,"exchange":"pair_basis_portfolio","symbol":"MU"}\n',
            encoding="utf-8",
        )
        orig_open = Path.open
        block_bad = [True]

        def guarded_open(path_self, *args, **kwargs):
            if block_bad[0] and path_self.name == bad_path.name:
                raise PermissionError(13, "Permission denied", str(path_self))
            return orig_open(path_self, *args, **kwargs)

        with patch.object(Path, "open", autospec=True, side_effect=guarded_open):
            with self.assertLogs(telemetry_store.__name__):
                ingested = self.store.ingest()
            self.assertEqual(ingested, 1)
            self.assertIsNotNone(self.store.session("b_readable"))
            health = self.store.ingest_health()
            self.assertEqual(health["unreadable_files"], 1)
            self.assertEqual(health["unreadable_errors"], 1)
            # Re-ingesting the same unreadable file does not double-count errors.
            self.assertEqual(self.store.ingest(), 0)
            self.assertEqual(self.store.ingest_health()["unreadable_errors"], 1)

            block_bad[0] = False
            self.assertEqual(self.store.ingest(), 1)
            self.assertIsNotNone(self.store.session("a_unreadable"))
            self.assertEqual(self.store.ingest_health()["unreadable_files"], 0)

        # Post-open read OSError (e.g. EIO) must also deduplicate without spamming unreadable_errors.
        io_bad = self.dir / "c_eio.jsonl"
        io_bad.write_text('{"type":"session","ts_ms":3000}\n', encoding="utf-8")
        with patch.object(telemetry_store, "_read_record_batch", side_effect=OSError(5, "I/O error")):
            with self.assertLogs(telemetry_store.__name__):
                self.assertEqual(self.store.ingest(), 0)
            self.assertEqual(self.store.ingest(), 0)
            self.assertEqual(self.store.ingest_health()["unreadable_files"], 1)
            self.assertEqual(self.store.ingest_health()["unreadable_errors"], 2)

    def test_unit_summaries_marks_pair_basis_awaiting_session_when_empty(self):
        units = self.store.unit_summaries(now_ms=1_005_000)
        self.assertEqual(units["aleph-tx-pair-basis"]["telemetry_status"], "awaiting_session")
        self.assertIsNone(units["aleph-tx-pair-basis"]["session"])

    def test_prune_cli_verify_only_db_unlinks_ingested_jsonl_without_mutating_sqlite(self):
        db_path = self.dir / "verify_only.sqlite3"
        old_file = self.dir / "s_old.jsonl"
        un_file = self.dir / "s_un.jsonl"
        queue_file = self.dir / "s_queue.jsonl"
        partial_file = self.dir / "s_partial.jsonl"
        old_file.write_text('{"type":"session","ts_ms":1000}\n{"type":"stopped","ts_ms":2000}\n', encoding="utf-8")
        queue_file.write_text('{"type":"session","ts_ms":1000}\n{"event":"fill","ts_ms":1500}\n', encoding="utf-8")
        partial_file.write_text('{"type":"session","ts_ms":1000}\n{"type":"stopped","ts_ms":2000}\n', encoding="utf-8")
        store = TelemetryStore(db_path, self.dir)
        try:
            with self.assertLogs(telemetry_store.__name__):
                store.ingest()
            # Force legacy EOF cursor on queue_file to prove --verify-only-db still vetoes Queue events.
            q_stat = queue_file.stat()
            store.db.execute(
                "INSERT OR REPLACE INTO ingest_offsets(file, inode, offset) VALUES (?, ?, ?)",
                (queue_file.name, q_stat.st_ino, q_stat.st_size),
            )
            # Cap basis_fill_history cursor below EOF on partial_file to prove cursor guard is honored.
            store.db.execute(
                "INSERT OR REPLACE INTO basis_fill_history(session_id, cursor) VALUES (?, ?)",
                ("s_partial", 1),
            )
        finally:
            store.db.close()
        # Add an uningested file after DB ingest so --verify-only-db must leave it alone (no store.ingest()).
        un_file.write_text('{"type":"session","ts_ms":1000}\n', encoding="utf-8")
        stale_ts = time.time() - 10 * 86_400
        for path in (old_file, un_file, queue_file, partial_file):
            os.utime(path, (stale_ts, stale_ts))

        proc = subprocess.run(
            [
                sys.executable,
                "-E",
                "-S",
                "-B",
                str(Path(telemetry_store.__file__).resolve()),
                "prune",
                "--dir",
                str(self.dir),
                "--db",
                str(db_path),
                "--verify-only-db",
                "--max-age-days",
                "7",
                "--max-mb",
                "200",
                "--active-grace-secs",
                "0",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        payload = json.loads(proc.stdout)
        self.assertIsNone(payload["db"])
        self.assertEqual(payload["files"]["deleted"], ["s_old.jsonl"])
        self.assertFalse(old_file.exists())
        self.assertTrue(un_file.exists())
        self.assertTrue(queue_file.exists())
        self.assertTrue(partial_file.exists())
        for kept in ("s_un.jsonl", "s_queue.jsonl", "s_partial.jsonl"):
            self.assertIn(kept, payload["files"]["skipped_uningested"])

        # SQLite sessions must remain completely intact (no prune_expired / ingest mutation).
        verify = TelemetryStore(db_path, self.dir)
        try:
            self.assertIsNotNone(verify.session("s_old"))
            self.assertIsNone(verify.session("s_un"))
        finally:
            verify.db.close()

    def test_read_ingested_offsets_readonly_never_checkpoints_wal_and_handles_missing_tables(self):
        # 1. Empty SQLite DB (no tables yet) -> fail-closed empty dict (no OperationalError).
        empty_db = self.dir / "empty.sqlite3"
        c_empty = sqlite3.connect(empty_db)
        c_empty.close()
        self.assertEqual(telemetry_store.read_ingested_offsets_readonly(empty_db), {})

        # 2. Legacy DB with ingest_offsets only (no basis_fill_history) -> succeeds without error.
        legacy_db = self.dir / "legacy.sqlite3"
        c_leg = sqlite3.connect(legacy_db)
        try:
            c_leg.execute("CREATE TABLE ingest_offsets(file TEXT, inode INT, offset INT)")
            c_leg.execute("INSERT INTO ingest_offsets VALUES ('s1.jsonl', 42, 128)")
            c_leg.commit()
        finally:
            c_leg.close()
        self.assertEqual(
            telemetry_store.read_ingested_offsets_readonly(legacy_db),
            {"s1.jsonl": (42, 128)},
        )

        # 3. Active WAL DB: closing a ?mode=ro reader even as the last connection never checkpoints WAL.
        wal_db = self.dir / "wal_active.sqlite3"
        w = sqlite3.connect(wal_db)
        w.execute("PRAGMA journal_mode=WAL")
        w.execute("CREATE TABLE ingest_offsets(file TEXT, inode INT, offset INT)")
        w.execute("INSERT INTO ingest_offsets VALUES ('s2.jsonl', 7, 256)")
        w.commit()
        wal_file = self.dir / "wal_active.sqlite3-wal"
        wal_size_before = wal_file.stat().st_size
        self.assertGreater(wal_size_before, 0)
        try:
            offsets = telemetry_store.read_ingested_offsets_readonly(wal_db)
            self.assertEqual(offsets, {"s2.jsonl": (7, 256)})
            self.assertEqual(wal_file.stat().st_size, wal_size_before)
        finally:
            w.close()

    def test_m51_pair_basis_cycles_and_snapshot_metrics_with_legacy_fallback_and_ro_migration(self):
        # 1. Pre-M51 legacy SQLite database (no M51 snapshot columns, no pair_basis_cycles table)
        # migrates cleanly on open and preserves snapshot-only legacy fallback.
        db_path = self.dir / "m51_upgrade.sqlite3"
        legacy_jsonl = self.dir / "pb_legacy.jsonl"
        legacy_jsonl.write_text(
            "\n".join(json.dumps(r) for r in (
                {"type": "session", "ts_ms": 1_000, "exchange": "pair_basis_portfolio",
                 "symbol": "legacy_port", "network": "mainnet", "hedge_account": "multi_venue"},
                {"type": "snapshot", "ts_ms": 2_000, "equity": 500.0, "session_start_equity": 500.0,
                 "confirmed_position": 0.1, "pending_exposure": 40.0, "active_orders": 1,
                 "orders_placed": 4, "fill_count": 2, "orders_rejected": 0, "total_fees": 0.05,
                 "defense_regime": "normal", "dropped": 0},
            )) + "\n",
            encoding="utf-8",
        )
        raw = sqlite3.connect(db_path)
        try:
            raw.executescript("""
                CREATE TABLE ingest_offsets (file TEXT PRIMARY KEY, inode INTEGER NOT NULL, offset INTEGER NOT NULL);
                CREATE TABLE ingest_records (session_id TEXT NOT NULL, offset INTEGER NOT NULL,
                  PRIMARY KEY (session_id, offset)) WITHOUT ROWID;
                CREATE TABLE sessions (
                  session_id TEXT PRIMARY KEY, network TEXT, exchange TEXT, symbol TEXT,
                  market_id INTEGER, account INTEGER, hedge_account TEXT,
                  started_ms INTEGER, last_ms INTEGER, stopped_ms INTEGER,
                  position REAL NOT NULL DEFAULT 0, avg_cost REAL NOT NULL DEFAULT 0,
                  realized REAL NOT NULL DEFAULT 0, fees REAL NOT NULL DEFAULT 0,
                  volume REAL NOT NULL DEFAULT 0, fills INTEGER NOT NULL DEFAULT 0,
                  buy_volume REAL NOT NULL DEFAULT 0, sell_volume REAL NOT NULL DEFAULT 0,
                  stream_lost INTEGER NOT NULL DEFAULT 0, rejected INTEGER NOT NULL DEFAULT 0);
                CREATE TABLE snapshots (
                  session_id TEXT NOT NULL, ts_ms INTEGER NOT NULL, equity REAL,
                  session_start_equity REAL, available_balance REAL, margin_usage REAL,
                  exchange_position REAL, quote_position REAL, confirmed_position REAL,
                  pending_exposure REAL, worst_case_long REAL, worst_case_short REAL,
                  mid REAL, spread_bps REAL, adverse_selection REAL, trade_cash_flow REAL,
                  total_fees REAL, fill_count INTEGER, orders_placed INTEGER,
                  orders_rejected INTEGER, active_orders INTEGER, dropped INTEGER,
                  PRIMARY KEY (session_id, ts_ms));
            """)
            raw.commit()
        finally:
            raw.close()

        store = TelemetryStore(db_path, self.dir)
        try:
            store.ingest()
            leg_sum = store.summary(now_ms=5_000, session_id="pb_legacy")
            self.assertEqual(leg_sum["session"]["execution_source"], "snapshots")
            self.assertIsNone(leg_sum["session"]["net_pnl"])
            self.assertIsNone(leg_sum["session"]["volume"])
            self.assertNotIn("pair_basis_cycles", leg_sum["session"])
            self.assertIn("pair_basis_fill_ledger", leg_sum["session"]["valuation"]["missing"])
            self.assertIsNone(leg_sum["windows"]["all"]["net_pnl"])
            self.assertNotIn("halt_state", leg_sum["snapshot"])

            # 2. New M51 pair_basis_portfolio session with structured cycles + M51 snapshot fields.
            m51_jsonl = self.dir / "pb_m51.jsonl"
            m51_jsonl.write_text(
                "\n".join(json.dumps(r) for r in (
                    {"type": "session", "ts_ms": 10_000, "exchange": "pair_basis_portfolio",
                     "symbol": "multivenue_34sym", "network": "mainnet", "hedge_account": "multi_venue"},
                    {"type": "pair_basis_cycle", "ts_ms": 11_000, "pair_id": "xyz_io_nvda",
                     "direction": "enter_long_primary", "kind": "enter", "qty": 1.0,
                     "second_filled": 1.0, "orphan_unwound": 0.0, "residual": 0.0,
                     "first_avg_px": 100.0, "second_avg_px": 100.12,
                     "realized_edge_bps": 12.0, "net_edge_bps": 8.4,
                     "est_trade_cash_usd": 0.12, "est_fee_usd": 0.036, "est_net_cash_usd": 0.084,
                     "gross_notional_usd": 200.12, "exec_ms": 38},
                    {"type": "pair_basis_cycle", "ts_ms": 12_000, "pair_id": "xyz_io_nvda",
                     "direction": "exit_long_primary", "kind": "exit", "qty": 1.0,
                     "second_filled": 1.0, "orphan_unwound": 0.0, "residual": 0.0,
                     "first_avg_px": 100.50, "second_avg_px": 100.46,
                     "realized_edge_bps": 4.0, "net_edge_bps": 0.4,
                     "est_trade_cash_usd": 0.04, "est_fee_usd": 0.036, "est_net_cash_usd": 0.004,
                     "gross_notional_usd": 200.96, "exec_ms": 26},
                    {"type": "snapshot", "ts_ms": 13_000, "equity": 500.088, "session_start_equity": 500.0,
                     "available_balance": 500.088, "margin_usage": 0.0,
                     "confirmed_position": 0.0, "pending_exposure": 0.0, "active_orders": 0,
                     "orders_placed": 2, "fill_count": 2, "orders_rejected": 0, "total_fees": 0.072,
                     "defense_regime": "normal", "dropped": 0,
                     "halt_state": "running", "unhedged_residual_usd": 0.0,
                     "residual_progress_resets": 1, "arrival_rtt_ms": 19.5,
                     "step_size_drift_count": 2,
                     "step_size_drift_warning": "2 legs drifted (e.g. arcus_xyz_wdc:primary 0.001->0.0000001)"},
                )) + "\n",
                encoding="utf-8",
            )
            store.ingest()
            # Idempotent re-ingest must not duplicate cycle totals.
            self.assertEqual(store.ingest(), 0)

            s_m51 = store.summary(now_ms=15_000, session_id="pb_m51")
            sess = s_m51["session"]
            snap = s_m51["snapshot"]
            self.assertEqual(sess["execution_source"], "pair_basis_cycles")
            self.assertEqual(sess["fills"], 2)
            self.assertAlmostEqual(sess["volume"], 401.08, places=6)
            self.assertAlmostEqual(sess["net_pnl"], 0.088, places=6)
            self.assertAlmostEqual(sess["total_pnl"], 0.088, places=6)
            self.assertAlmostEqual(sess["combined_pnl"], 0.088, places=6)
            self.assertAlmostEqual(sess["fees"], 0.072, places=6)
            self.assertEqual(sess["valuation"]["combined_quality"], "estimated")
            self.assertNotIn("pair_basis_fill_ledger", sess["valuation"]["missing"])
            self.assertEqual(sess["pair_basis_cycles"]["count"], 2)
            self.assertEqual(sess["pair_basis_cycles"]["closed_round_trips"], 1)
            self.assertEqual(sess["pair_basis_cycles"]["open_pairs"], 0)
            self.assertEqual(sess["pair_basis_cycles"]["winning"], 1)
            self.assertEqual(sess["pair_basis_cycles"]["losing"], 0)
            self.assertAlmostEqual(sess["pair_basis_cycles"]["avg_net_edge_bps"], 4.4, places=6)
            self.assertEqual(snap["halt_state"], "running")
            self.assertEqual(snap["unhedged_residual_usd"], 0.0)
            self.assertEqual(snap["residual_progress_resets"], 1)
            self.assertAlmostEqual(snap["arrival_rtt_ms"], 19.5)
            self.assertEqual(snap["step_size_drift_count"], 2)
            self.assertEqual(sess["basis_activity"]["halt_state"], "running")
            self.assertEqual(sess["basis_activity"]["residual_progress_resets"], 1)

            win_all = s_m51["windows"]["all"]
            self.assertEqual(win_all["fills"], 2)
            self.assertAlmostEqual(win_all["net_pnl"], 0.088, places=6)
            self.assertAlmostEqual(win_all["volume"], 401.08, places=6)
            self.assertEqual(win_all["winning"], 1)
            self.assertEqual(win_all["losing"], 0)
            self.assertAlmostEqual(win_all["win_rate"], 1.0, places=6)

            series = store.pnl_series(bucket="1m", since_ms=0, session_id="pb_m51")
            self.assertFalse(series["window_ledger_missing"])
            self.assertFalse(series["cumulative_ledger_missing"])
            self.assertEqual(len(series["pnl"]), 1)
            self.assertAlmostEqual(series["pnl"][0]["cumulative"], 0.088, places=6)

            cycles = store.pair_basis_cycles(session_id="pb_m51")
            self.assertEqual(len(cycles), 2)
            self.assertEqual(cycles[0]["direction"], "exit_long_primary")

            # 3. Incomplete cash cycle (orphan_unwound > 0 with missing est_net_cash_usd and
            # missing gross_notional_usd) fails closed to None for BOTH net_pnl AND volume.
            inc_jsonl = self.dir / "pb_inc.jsonl"
            inc_jsonl.write_text(
                "\n".join(json.dumps(r) for r in (
                    {"type": "session", "ts_ms": 20_000, "exchange": "pair_basis_portfolio",
                     "symbol": "inc_port", "network": "mainnet"},
                    {"type": "pair_basis_cycle", "ts_ms": 21_000, "pair_id": "arcus_xyz_wdc",
                     "direction": "enter_short_primary", "qty": 1.0, "second_filled": 0.5,
                     "first_avg_px": 50.0, "second_avg_px": 50.05,
                     "exec_ms": 50, "orphan_unwound": 0.5, "est_net_cash_usd": None},
                )) + "\n",
                encoding="utf-8",
            )
            store.ingest()
            s_inc = store.summary(now_ms=25_000, session_id="pb_inc")
            self.assertEqual(s_inc["session"]["execution_source"], "pair_basis_cycles")
            self.assertIsNone(s_inc["session"]["net_pnl"])
            self.assertIsNone(s_inc["session"]["volume"])
            self.assertIsNone(s_inc["session"]["pair_basis_cycles"]["gross_volume_usd"])
            self.assertEqual(s_inc["session"]["pair_basis_cycles"]["incomplete_count"], 1)
            self.assertEqual(s_inc["session"]["pair_basis_cycles"]["orphan_unwind_cycles"], 1)
            self.assertIn("pair_basis_incomplete_cash_cycle", s_inc["session"]["valuation"]["missing"])
            self.assertIsNone(s_inc["windows"]["all"]["net_pnl"])
            self.assertIsNone(s_inc["windows"]["all"]["volume"])
        finally:
            store.db.close()

        # 4. Read-only URI ?mode=ro reader still works cleanly on the upgraded M51 DB.
        offsets = telemetry_store.read_ingested_offsets_readonly(db_path)
        self.assertIn("pb_m51.jsonl", offsets)
        self.assertIn("pb_legacy.jsonl", offsets)

    def test_m51_pair_basis_open_half_cycle_positive_convergence_and_zero_cycle_restart(self):
        """Regression tests for Orbit R3 P1-1, P1-2, and P1-3."""
        db_path = self.dir / "m51_p1.db"
        store = TelemetryStore(db_path, self.dir)
        try:
            # Session 1: Open half-cycle (enter_long_primary +$0.062 cash flow) MUST NOT report
            # fake realized profit while open (`!is_flat_pair`).
            open_jsonl = self.dir / "pb_s1_open.jsonl"
            open_jsonl.write_text(
                "\n".join(json.dumps(r) for r in (
                    {"type": "session", "ts_ms": 100_000, "exchange": "pair_basis_portfolio",
                     "symbol": "multivenue_34sym", "network": "mainnet", "hedge_account": "multi_venue"},
                    {"type": "pair_basis_cycle", "ts_ms": 101_000, "pair_id": "xyz_io_nvda",
                     "direction": "enter_long_primary", "kind": "enter", "qty": 1.0,
                     "second_filled": 1.0, "orphan_unwound": 0.0, "residual": 0.0,
                     "first_avg_px": 100.00, "second_avg_px": 100.08,
                     "realized_edge_bps": 8.0, "net_edge_bps": 6.2,
                     "est_trade_cash_usd": 0.08, "est_fee_usd": 0.018, "est_net_cash_usd": 0.062,
                     "gross_notional_usd": 200.08, "exec_ms": 22},
                    {"type": "snapshot", "ts_ms": 102_000, "equity": 500.0, "session_start_equity": 500.0,
                     "available_balance": 300.0, "margin_usage": 0.2,
                     "confirmed_position": 0.0, "pending_exposure": 200.08, "active_orders": 1,
                     "orders_placed": 1, "fill_count": 1, "orders_rejected": 0, "total_fees": 0.018,
                     "defense_regime": "normal", "dropped": 0,
                     "halt_state": "running", "unhedged_residual_usd": 0.0},
                )) + "\n",
                encoding="utf-8",
            )
            store.ingest()
            s_open = store.summary(now_ms=105_000, session_id="pb_s1_open")
            self.assertEqual(s_open["session"]["execution_source"], "pair_basis_cycles")
            self.assertEqual(s_open["session"]["fills"], 1)
            self.assertAlmostEqual(s_open["session"]["volume"], 200.08, places=6)
            self.assertAlmostEqual(s_open["session"]["fees"], 0.018, places=6)
            # Never fabricate +$0.062 realized PnL while open!
            self.assertIsNone(s_open["session"]["net_pnl"])
            self.assertIsNone(s_open["session"]["realized"])
            self.assertIsNone(s_open["session"]["total_pnl"])
            self.assertIsNone(s_open["session"]["combined_pnl"])
            self.assertIsNone(s_open["session"]["pair_basis_cycles"]["realized_net_cash_usd"])
            self.assertEqual(s_open["session"]["pair_basis_cycles"]["closed_round_trips"], 0)
            self.assertEqual(s_open["session"]["pair_basis_cycles"]["open_pairs"], 1)
            self.assertIsNone(s_open["windows"]["all"]["net_pnl"])
            self.assertIsNone(s_open["windows"]["all"]["win_rate"])
            ser_open = store.pnl_series(bucket="1m", since_ms=0, session_id="pb_s1_open")
            self.assertEqual(len(ser_open["pnl"]), 1)
            self.assertAlmostEqual(ser_open["pnl"][0]["net"], 0.0, places=9)
            self.assertAlmostEqual(ser_open["pnl"][0]["cumulative"], 0.0, places=9)

            # Close profitably as basis converges from +8bp to +2bp (exit cash flow -$0.038 < 0,
            # round-trip realized profit +$0.024 > 0 -> 1 win / 0 losses, 100% win rate!).
            with open_jsonl.open("a", encoding="utf-8") as fh:
                for rec in (
                    {"type": "pair_basis_cycle", "ts_ms": 162_000, "pair_id": "xyz_io_nvda",
                     "direction": "exit_long_primary", "kind": "exit", "qty": 1.0,
                     "second_filled": 1.0, "orphan_unwound": 0.0, "residual": 0.0,
                     "first_avg_px": 100.50, "second_avg_px": 100.52,
                     "realized_edge_bps": -2.0, "net_edge_bps": -3.8,
                     "est_trade_cash_usd": -0.02, "est_fee_usd": 0.018, "est_net_cash_usd": -0.038,
                     "gross_notional_usd": 201.02, "exec_ms": 19},
                    {"type": "snapshot", "ts_ms": 163_000, "equity": 500.024, "session_start_equity": 500.0,
                     "available_balance": 500.024, "margin_usage": 0.0,
                     "confirmed_position": 0.0, "pending_exposure": 0.0, "active_orders": 0,
                     "orders_placed": 2, "fill_count": 2, "orders_rejected": 0, "total_fees": 0.036,
                     "defense_regime": "normal", "dropped": 0,
                     "halt_state": "running", "unhedged_residual_usd": 0.0},
                    {"type": "stopped", "ts_ms": 164_000},
                ):
                    fh.write(json.dumps(rec) + "\n")
            store.ingest()
            s_closed = store.summary(now_ms=170_000, session_id="pb_s1_open")
            self.assertAlmostEqual(s_closed["session"]["net_pnl"], 0.024, places=6)
            self.assertAlmostEqual(s_closed["session"]["total_pnl"], 0.024, places=6)
            self.assertAlmostEqual(s_closed["session"]["combined_pnl"], 0.024, places=6)
            self.assertEqual(s_closed["session"]["pair_basis_cycles"]["closed_round_trips"], 1)
            self.assertEqual(s_closed["session"]["pair_basis_cycles"]["winning"], 1)
            self.assertEqual(s_closed["session"]["pair_basis_cycles"]["losing"], 0)
            self.assertEqual(s_closed["windows"]["all"]["winning"], 1)
            self.assertEqual(s_closed["windows"]["all"]["losing"], 0)
            self.assertAlmostEqual(s_closed["windows"]["all"]["win_rate"], 1.0, places=6)
            ser_closed = store.pnl_series(bucket="1m", since_ms=0, session_id="pb_s1_open")
            self.assertEqual(len(ser_closed["pnl"]), 2)
            self.assertAlmostEqual(ser_closed["pnl"][0]["net"], 0.0, places=9)
            self.assertAlmostEqual(ser_closed["pnl"][1]["net"], 0.024, places=6)
            self.assertAlmostEqual(ser_closed["pnl"][1]["cumulative"], 0.024, places=6)

            # Session 2: Restart into a fresh 0-trade M51 session MUST keep default multi-session
            # windows and pnl_series backed by pair_basis_cycles (preserving Session 1's +$0.024).
            (self.dir / "pb_s2_idle.jsonl").write_text(
                "\n".join(json.dumps(r) for r in (
                    {"type": "session", "ts_ms": 200_000, "exchange": "pair_basis_portfolio",
                     "symbol": "multivenue_34sym", "network": "mainnet", "hedge_account": "multi_venue"},
                    {"type": "snapshot", "ts_ms": 201_000, "equity": 500.024, "session_start_equity": 500.024,
                     "available_balance": 500.024, "margin_usage": 0.0,
                     "confirmed_position": 0.0, "pending_exposure": 0.0, "active_orders": 0,
                     "orders_placed": 0, "fill_count": 0, "orders_rejected": 0, "total_fees": 0.0,
                     "defense_regime": "normal", "dropped": 0,
                     "halt_state": "running", "unhedged_residual_usd": 0.0},
                )) + "\n",
                encoding="utf-8",
            )
            store.ingest()
            s_idle = store.summary(now_ms=205_000, session_id="pb_s2_idle")
            self.assertEqual(s_idle["session"]["execution_source"], "pair_basis_cycles")
            self.assertEqual(s_idle["session"]["fills"], 0)
            self.assertAlmostEqual(s_idle["session"]["net_pnl"], 0.0, places=6)
            self.assertNotIn("pair_basis_fill_ledger", s_idle["session"]["valuation"]["missing"])

            # Default multi-session scope (`session_id=None`) preserves Session 1 PnL & curve!
            s_default = store.summary(now_ms=205_000)
            self.assertAlmostEqual(s_default["windows"]["all"]["net_pnl"], 0.024, places=6)
            self.assertAlmostEqual(s_default["windows"]["all"]["volume"], 401.10, places=6)
            self.assertEqual(s_default["windows"]["all"]["winning"], 1)
            self.assertEqual(s_default["windows"]["all"]["losing"], 0)
            ser_default = store.pnl_series(bucket="1m", since_ms=0)
            self.assertFalse(ser_default["window_ledger_missing"])
            self.assertAlmostEqual(ser_default["pnl"][-1]["cumulative"], 0.024, places=6)

            # Session 3: M51 session with fill_count > 0 (or dropped > 0) and 0 cycle rows MUST still
            # fail closed to execution_source="snapshots".
            (self.dir / "pb_s3_missing.jsonl").write_text(
                "\n".join(json.dumps(r) for r in (
                    {"type": "session", "ts_ms": 210_000, "exchange": "pair_basis_portfolio",
                     "symbol": "multivenue_34sym", "network": "mainnet", "hedge_account": "multi_venue"},
                    {"type": "snapshot", "ts_ms": 211_000, "equity": 500.0, "session_start_equity": 500.0,
                     "confirmed_position": 0.0, "pending_exposure": 0.0, "active_orders": 0,
                     "orders_placed": 1, "fill_count": 1, "orders_rejected": 0, "total_fees": 0.01,
                     "defense_regime": "normal", "dropped": 0,
                     "halt_state": "running", "unhedged_residual_usd": 0.0},
                )) + "\n",
                encoding="utf-8",
            )
            store.ingest()
            s_miss = store.summary(now_ms=215_000, session_id="pb_s3_missing")
            self.assertEqual(s_miss["session"]["execution_source"], "snapshots")
            self.assertIn("pair_basis_fill_ledger", s_miss["session"]["valuation"]["missing"])
        finally:
            store.db.close()


if __name__ == "__main__":
    unittest.main()
