import errno
import gzip
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import zlib
from collections import deque
from hashlib import sha256
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "deploy" / "oasis"))

import flywheel_sync
import quant_lakehouse
from flywheel_sync import (
    backup_private_telemetry,
    build_idle_command,
    ship_public_bronze,
    validate_private_destination,
)
from telemetry_store import TelemetryStore


class FlywheelSyncTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.t0 = 1_800_000_000_000

    def _write_closed_segment(self, directory: Path, name: str) -> Path:
        out = directory / name
        run_id = "f1e2d3c4b5a697887766554433221100"
        origin_ns = self.t0 * 1_000_000 - 10_000_000

        def row(seq: int, source: str, event: str, off_ms: int, payload=None, market=None) -> dict:
            recv = self.t0 + off_ms
            avail = recv + 1
            rw = recv * 1_000_000 + 100_000
            aw = avail * 1_000_000 + 200_000
            rec = {
                "source": source,
                "event": event,
                "received_at_ms": recv,
                "available_at_ms": avail,
                "capture_timing": {
                    "run_id": run_id,
                    "sequence": seq,
                    "connection_epoch": 0 if source == "collector" else 1,
                    "receipt_wall_ns": rw,
                    "receipt_monotonic_ns": rw - origin_ns,
                    "available_wall_ns": aw,
                    "available_monotonic_ns": aw - origin_ns,
                },
            }
            if market is not None:
                rec["market"] = market
            if payload is not None:
                rec["payload"] = payload
            return rec

        rows = [
            row(1, "collector", "segment_start", 0, payload={"segment_index": 0}),
            row(
                2,
                "binance",
                "message",
                10,
                market="ETHUSDT",
                payload={"e": "bookTicker", "s": "ETHUSDT", "b": "2500.0", "B": "5", "a": "2500.1", "A": "6"},
            ),
            row(3, "collector", "segment_end", 50, payload={"segment_index": 0, "continued": True}),
        ]
        with gzip.open(out, "wt", encoding="utf-8", compresslevel=3) as fh:
            for item in rows:
                fh.write(json.dumps(item, separators=(",", ":")) + "\n")
        return out

    def _write_complete_tokyo_capture(self, lane: Path, name: str) -> Path:
        capture = lane / name
        with gzip.open(capture, "wt", encoding="utf-8") as target:
            for offset, source, event in ((0, "binance", "message"), (36_900_000, "collector", "end")):
                at = self.t0 + offset
                target.write(json.dumps({
                    "source": source, "event": event, "received_at_ms": at, "available_at_ms": at,
                }) + "\n")
        return capture

    def test_build_idle_command_prefixes_linux_idle_schedulers(self) -> None:
        def all_present(tool: str) -> str:
            return f"/usr/bin/{tool}"

        cmd = build_idle_command(["rclone", "copyto", "a", "b"], which=all_present)
        self.assertEqual(
            cmd,
            ["chrt", "-i", "0", "nice", "-n", "19", "ionice", "-c", "3", "rclone", "copyto", "a", "b"],
        )

        def only_nice(tool: str) -> str | None:
            return "/usr/bin/nice" if tool == "nice" else None

        self.assertEqual(
            build_idle_command(["rclone", "version"], which=only_nice),
            ["nice", "-n", "19", "rclone", "version"],
        )

    def test_ship_public_bronze_skips_partial_and_private_verifies_sha256_and_evicts(self) -> None:
        cap_dir = self.root / "captures"
        cap_dir.mkdir()
        seg0 = self._write_closed_segment(cap_dir, "tokyo-flywheel-20261116.seg0000.ndjson.gz")
        active_partial = cap_dir / "tokyo-flywheel-20261116.seg0001.ndjson.gz.partial"
        active_partial.write_bytes(b"active-unsealed-slice")
        private_leak = cap_dir / "private-account-fills.ndjson.gz"
        private_leak.write_bytes(b"never-touch")

        remote_store: dict[str, bytes] = {}
        seen_cmds: list[list[str]] = []

        def fake_runner(cmd: list[str], **_kwargs) -> subprocess.CompletedProcess:
            self.assertGreater(_kwargs.get("timeout", 0), 0)
            seen_cmds.append(cmd)
            rclone_idx = cmd.index("rclone")
            sub = cmd[rclone_idx + 1]
            if sub == "copyto":
                sep = cmd.index("--")
                src = Path(cmd[sep + 1])
                dst = cmd[sep + 2]
                remote_store[dst] = src.read_bytes()
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            if sub == "lsjson":
                target = cmd[-1]
                blob = remote_store[target]
                out = json.dumps([{"Name": Path(target).name, "Size": len(blob)}])
                return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")
            if sub == "hashsum":
                target = cmd[-1]
                digest = sha256(remote_store[target]).hexdigest()
                out = f"{digest}  {Path(target).name}\n"
                return subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")
            raise AssertionError(f"unexpected command: {cmd}")

        def all_idle(tool: str) -> str:
            return f"/usr/bin/{tool}"

        mtime = seg0.stat().st_mtime

        # First pass: age < min_evict_age_secs -> seals, uploads, verifies, but retains local file.
        res1 = ship_public_bronze(
            cap_dir,
            remote_dir="gdrive:AlephTX-Quant-Lakehouse/10_bronze_raw/tokyo_selection_dev",
            collector_region="tokyo",
            split_role="selection_dev",
            bwlimit="3M",
            drive_chunk_size="64M",
            evict_after_verify=True,
            min_evict_age_secs=300.0,
            now_epoch=mtime + 60.0,
            which=all_idle,
            runner=fake_runner,
        )
        self.assertEqual(res1["shipped_count"], 1)
        self.assertEqual(res1["evicted_count"], 0)
        self.assertEqual(res1["shipped"][0]["campaign_id"], "tokyo-flywheel-20261116")
        self.assertTrue(seg0.exists())
        self.assertTrue(active_partial.exists())
        self.assertTrue(private_leak.exists())
        self.assertEqual(len(remote_store), 2)  # segment + .bronze_manifest.json only
        for cmd in seen_cmds:
            self.assertEqual(cmd[:9], ["chrt", "-i", "0", "nice", "-n", "19", "ionice", "-c", "3"])

        # Second pass after min_evict_age_secs -> reuses receipt without re-uploading and evicts cleanly.
        cmds_before = len(seen_cmds)
        res2 = ship_public_bronze(
            cap_dir,
            remote_dir="gdrive:AlephTX-Quant-Lakehouse/10_bronze_raw/tokyo_selection_dev",
            collector_region="tokyo",
            split_role="selection_dev",
            evict_after_verify=True,
            min_evict_age_secs=300.0,
            now_epoch=mtime + 600.0,
            which=all_idle,
            runner=fake_runner,
        )
        self.assertEqual(len(seen_cmds), cmds_before)
        self.assertEqual(res2["evicted_count"], 1)
        self.assertFalse(seg0.exists())
        self.assertTrue((cap_dir / f"{seg0.name}.evicted.json").exists())

        # Corrupted remote SHA-256 on a new segment must fail closed without evicting.
        seg2 = self._write_closed_segment(cap_dir, "tokyo-flywheel-bad.seg0000.ndjson.gz")

        def corrupt_hash_runner(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
            rclone_idx = cmd.index("rclone")
            if cmd[rclone_idx + 1] == "hashsum":
                return subprocess.CompletedProcess(cmd, 0, stdout=f"{'0' * 64}  bad\n", stderr="")
            return fake_runner(cmd, **kwargs)

        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            ship_public_bronze(
                cap_dir,
                remote_dir="gdrive:AlephTX-Quant-Lakehouse/10_bronze_raw/tokyo_selection_dev",
                collector_region="tokyo",
                split_role="selection_dev",
                evict_after_verify=True,
                min_evict_age_secs=0.0,
                which=all_idle,
                runner=corrupt_hash_runner,
            )
        self.assertTrue(seg2.exists())
        self.assertFalse((cap_dir / f"{seg2.name}.upload_receipt.json").exists())

    def test_reused_receipt_must_support_the_reported_destination(self) -> None:
        root = self.root / "public_captures"
        root.mkdir()
        cap = self._write_closed_segment(root, "tokyo-bulk-w09.ndjson.gz")
        ship_public_bronze(root, collector_region="tokyo", split_role="selection_dev")
        receipt_path = root / (cap.name + ".upload_receipt.json")
        digest = sha256(cap.read_bytes()).hexdigest()
        expected = "rclone://fixture:current/" + cap.name
        receipt: dict[str, object] = {}
        for uri in ("rclone://fixture:previous/" + cap.name, "gdrive://fixture-object", expected):
            receipt = {"sha256": digest, "bytes": cap.stat().st_size, "remote_uri": uri}
            receipt_path.write_text(json.dumps(receipt))
            runner = mock.Mock(side_effect=AssertionError("valid receipt already exists"))
            result = ship_public_bronze(
                root,
                remote_dir="fixture:current",
                runner=runner,
                collector_region="tokyo",
                split_role="selection_dev",
            )
            runner.assert_not_called()
            self.assertEqual(result["shipped_count"], 1)
            item, = result["shipped"]
            matched = uri == expected
            self.assertEqual(item["remote_uri"], expected if matched else None)
            self.assertIs(item["configured_uri_matches_receipt"], matched)
            if not matched:
                self.assertNotIn(uri, json.dumps(result))

        for change in ({"sha256": "0" * 64}, {"bytes": cap.stat().st_size + 1},
                       {"remote_uri": "unknown://fixture"}, {"remote_uri": "gdrive://"}):
            with self.subTest(change=change):
                receipt_path.write_text(json.dumps({**receipt, **change}))
                with self.assertRaisesRegex(ValueError, "receipt"):
                    ship_public_bronze(
                        root,
                        remote_dir="fixture:current",
                        collector_region="tokyo",
                        split_role="selection_dev",
                    )
                self.assertTrue(cap.exists())

    def test_backup_private_telemetry_isolates_paths_online_wal_and_completed_sessions(self) -> None:
        for forbidden in (
            "gdrive:AlephTX-Quant-Lakehouse/10_bronze_raw/tokyo",
            "/mnt/e/AlephTX-Lakehouse/20_silver_normalized",
            "crypt:public/telemetry",
            "/var/lib/public_bronze/out",
        ):
            with self.assertRaisesRegex(ValueError, "public Lakehouse"):
                validate_private_destination(forbidden)

        telem_dir = self.root / "telemetry_raw"
        telem_dir.mkdir()
        db_path = self.root / "telemetry.sqlite3"

        # Session 1 is completed (`stopped`); Session 2 is still live (`snapshot`).
        s1 = telem_dir / "sess-done.jsonl"
        s1.write_text(
            "\n".join(
                [
                    json.dumps({"type": "session", "ts_ms": 1000, "exchange": "lighter", "symbol": "ETH"}),
                    json.dumps({"type": "stopped", "ts_ms": 2000}),
                ]
            )
            + "\n",
            encoding="utf-8",
        )
        s2 = telem_dir / "sess-active.jsonl"
        s2.write_text(
            "\n".join(
                [
                    json.dumps({"type": "session", "ts_ms": 3000, "exchange": "lighter", "symbol": "BTC"}),
                    json.dumps({"type": "snapshot", "ts_ms": 3500, "equity": 500.0, "dropped": 0}),
                ]
            )
            + "\n",
            encoding="utf-8",
        )

        store = TelemetryStore(db_path, telem_dir)
        self.addCleanup(store.db.close)
        self.assertEqual(store.ingest(), 4)

        uploaded: list[tuple[str, str]] = []

        def fake_runner(cmd: list[str], **_kwargs) -> subprocess.CompletedProcess:
            sep = cmd.index("--")
            self.assertGreater(_kwargs.get("timeout", 0), 0)
            uploaded.append((cmd[sep + 1], cmd[sep + 2]))
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        staging = self.root / "private_telemetry"
        summary = backup_private_telemetry(
            db_path=db_path,
            telemetry_dir=telem_dir,
            staging_dir=staging,
            private_remote="gdrive-crypt:aleph-private-vault",
            snapshot_tag="20261116T010000Z",
            which=lambda tool: f"/usr/bin/{tool}",
            runner=fake_runner,
        )
        self.assertEqual([c["filename"] for c in summary["completed_sessions"]], ["sess-done.jsonl.gz"])
        self.assertEqual(len(uploaded), 2)  # sqlite3.gz + sess-done.jsonl.gz only
        self.assertEqual(os.stat(staging).st_mode & 0o777, 0o700)

        gz_db = staging / summary["sqlite_backup"]["filename"]
        self.assertEqual(os.stat(gz_db).st_mode & 0o777, 0o600)
        restored = self.root / "restored.sqlite3"
        with gzip.open(gz_db, "rb") as src, restored.open("wb") as dst:
            raw_db = src.read()
            assert isinstance(raw_db, bytes)
            dst.write(raw_db)
        with sqlite3.connect(restored) as check_conn:
            self.assertEqual(check_conn.execute("PRAGMA integrity_check").fetchone()[0], "ok")
            count = check_conn.execute("SELECT COUNT(*) FROM sessions").fetchone()[0]
            self.assertEqual(count, 2)

    def test_evict_below_free_gib_evicts_oldest_verified_until_above_threshold(self) -> None:
        cap_dir = self.root / "rolling_guard"
        crypto_sub = cap_dir / "crypto"
        crypto_sub.mkdir(parents=True)
        w1 = self._write_closed_segment(crypto_sub, "tokyo-crypto-20261116T000000Z-w01.ndjson.gz")
        w2 = self._write_closed_segment(crypto_sub, "tokyo-crypto-20261116T101500Z-w02.ndjson.gz")
        os.utime(w1, (1_700_000_100, 1_700_000_100))
        os.utime(w2, (1_700_037_000, 1_700_037_000))

        remote_store: dict[str, bytes] = {}

        def fake_runner(cmd: list[str], **_kwargs) -> subprocess.CompletedProcess:
            rclone_idx = cmd.index("rclone")
            sub = cmd[rclone_idx + 1]
            if sub == "copyto":
                sep = cmd.index("--")
                remote_store[cmd[sep + 2]] = Path(cmd[sep + 1]).read_bytes()
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            if sub == "lsjson":
                target = cmd[-1]
                blob = remote_store[target]
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps([{"Name": Path(target).name, "Size": len(blob)}]), stderr=""
                )
            if sub == "hashsum":
                target = cmd[-1]
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=f"{sha256(remote_store[target]).hexdigest()}  f\n", stderr=""
                )
            raise AssertionError(cmd)

        # Simulate 14 GiB free initially; once w01 is evicted, free space rises to 17 GiB (>= 16 GiB) so w02 stays!
        def fake_free(_p: Path) -> int:
            return (14 << 30) if w1.exists() else (17 << 30)

        res = ship_public_bronze(
            cap_dir,
            remote_dir="gdrive:AlephTX-Quant-Lakehouse/10_bronze_raw/tokyo_selection_dev",
            collector_region="tokyo",
            split_role="selection_dev",
            evict_below_free_gib=16.0,
            min_evict_age_secs=0.0,
            now_epoch=1_700_100_000.0,
            disk_free_bytes_fn=fake_free,
            which=lambda tool: f"/usr/bin/{tool}",
            runner=fake_runner,
        )
        self.assertEqual(res["shipped_count"], 2)
        self.assertEqual(res["evicted"], ["tokyo-crypto-20261116T000000Z-w01.ndjson.gz"])
        self.assertFalse(w1.exists())
        self.assertTrue(w2.exists())

    def test_evict_below_free_gib_honors_gdrive_receipt_when_remote_dir_empty(self) -> None:
        cap_dir = self.root / "gdrive_receipt_guard"
        rwa_sub = cap_dir / "rwa"
        rwa_sub.mkdir(parents=True)
        w1 = self._write_closed_segment(rwa_sub, "tokyo-rwa-20261115T134910Z-w01.ndjson.gz")
        w2 = self._write_closed_segment(rwa_sub, "tokyo-rwa-20261116T000410Z-w02.ndjson.gz")
        os.utime(w1, (1_700_000_100, 1_700_000_100))
        os.utime(w2, (1_700_037_000, 1_700_037_000))

        # Initial pass seals both manifests while disk has 19 GiB free (>= 16 GiB).
        res_seal = ship_public_bronze(
            cap_dir,
            remote_dir="",
            collector_region="tokyo",
            split_role="selection_dev",
            evict_below_free_gib=16.0,
            min_evict_age_secs=0.0,
            now_epoch=1_700_100_000.0,
            disk_free_bytes_fn=lambda _p: 19 << 30,
        )
        self.assertEqual(res_seal["sealed_count"], 2)
        self.assertEqual(res_seal["evicted"], [])

        # Write a verified Google Drive upload receipt ONLY for w01 (w02 not backed up yet).
        w1_manifest = json.loads(
            w1.with_name(f"{w1.name}.bronze_manifest.json").read_text(encoding="utf-8")
        )
        w1_receipt = w1.with_name(f"{w1.name}.upload_receipt.json")
        w1_receipt.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "remote_uri": "gdrive://test-fixture",
                    "sha256": w1_manifest["capture_sha256"],
                    "bytes": w1_manifest["capture_bytes"],
                    "verified_at_utc": "2026-11-16T16:30:00Z",
                }
            ),
            encoding="utf-8",
        )

        # Steady-state idle pass (19 GiB >= 16 GiB) must NOT re-hash multi-GB blobs or evict.
        with mock.patch.object(
            flywheel_sync, "digest_unchanged", wraps=flywheel_sync.digest_unchanged
        ) as spy_digest:
            res_idle = ship_public_bronze(
                cap_dir,
                remote_dir="",
                collector_region="tokyo",
                split_role="selection_dev",
                evict_below_free_gib=16.0,
                min_evict_age_secs=0.0,
                now_epoch=1_700_100_000.0,
                disk_free_bytes_fn=lambda _p: 19 << 30,
            )
            self.assertEqual(spy_digest.call_count, 0)
            self.assertEqual(res_idle["evicted"], [])
            self.assertTrue(w1.exists())

        # Size mutation on disk is still caught immediately even on an idle pass.
        orig_w2_bytes = w2.read_bytes()
        w2.write_bytes(orig_w2_bytes + b"x")
        with self.assertRaisesRegex(ValueError, "sealed capture mutated on disk"):
            ship_public_bronze(
                cap_dir,
                remote_dir="",
                collector_region="tokyo",
                split_role="selection_dev",
                evict_below_free_gib=16.0,
                min_evict_age_secs=0.0,
                now_epoch=1_700_100_000.0,
                disk_free_bytes_fn=lambda _p: 19 << 30,
            )
        w2.write_bytes(orig_w2_bytes)
        os.utime(w2, (1_700_037_000, 1_700_037_000))

        # When free disk stays < 16 GiB (e.g. 12 GiB -> 15 GiB), w01 (Drive-verified) is evicted
        # with full SHA-256 verification, while unbacked w02 is strictly preserved!
        with mock.patch.object(
            quant_lakehouse, "digest_unchanged", wraps=quant_lakehouse.digest_unchanged
        ) as spy_evict_digest, mock.patch.object(
            flywheel_sync, "digest_unchanged", wraps=flywheel_sync.digest_unchanged
        ) as spy_preflight_digest:
            res_low_disk = ship_public_bronze(
                cap_dir,
                remote_dir="",
                collector_region="tokyo",
                split_role="selection_dev",
                evict_below_free_gib=16.0,
                min_evict_age_secs=0.0,
                now_epoch=1_700_100_000.0,
                disk_free_bytes_fn=lambda _p: (12 << 30) if w1.exists() else (15 << 30),
            )
            spy_preflight_digest.assert_not_called()
            spy_evict_digest.assert_called_once_with(w1)
        self.assertEqual(res_low_disk["evicted"], [w1.name])
        self.assertFalse(w1.exists())
        self.assertTrue(w1.with_name(f"{w1.name}.evicted.json").exists())
        self.assertTrue(w2.exists())

    def test_ship_public_bronze_creates_lock_and_vacuum_into_backups_live_wal(self) -> None:
        cap_dir = self.root / "cap_lock"
        cap_dir.mkdir()
        self._write_closed_segment(cap_dir, "tokyo-flywheel-20261116.seg0000.ndjson.gz")
        ship_public_bronze(
            cap_dir,
            remote_dir="",
            collector_region="tokyo",
            split_role="selection_dev",
        )
        self.assertTrue((cap_dir / ".flywheel_public.lock").exists())

        db_path = self.root / "wal_live.sqlite3"
        writer = sqlite3.connect(db_path)
        self.addCleanup(writer.close)
        writer.execute("PRAGMA journal_mode=WAL")
        writer.execute("CREATE TABLE events (id INTEGER PRIMARY KEY, note TEXT)")
        writer.execute("INSERT INTO events (note) VALUES ('row1'), ('row2')")
        writer.commit()

        staging = self.root / "private_vacuum"
        meta = flywheel_sync.atomic_sqlite_backup(db_path, staging, snapshot_tag="wal_check")
        gz_path = Path(meta["path"])
        raw_db = self.root / "restored.sqlite3"
        with gzip.open(gz_path, "rb") as src, raw_db.open("wb") as dst:
            dst.write(src.read())
        with sqlite3.connect(raw_db) as restored:
            count = restored.execute("SELECT COUNT(*) FROM events").fetchone()[0]
        self.assertEqual(count, 2)

    def test_ship_public_bronze_propagates_missing_uploader_binary(self) -> None:
        cap_dir = self.root / "missing_rclone"
        cap_dir.mkdir()
        cap = self._write_closed_segment(cap_dir, "tokyo-flywheel-20261118.seg0000.ndjson.gz")

        def missing_rclone_runner(cmd, **_kwargs):
            raise FileNotFoundError(2, "No such file or directory", "rclone")

        with self.assertRaises(FileNotFoundError):
            ship_public_bronze(
                cap_dir,
                remote_dir="gdrive:bronze",
                collector_region="tokyo",
                split_role="selection_dev",
                runner=missing_rclone_runner,
                which=lambda _name: None,
            )
        self.assertTrue(cap.exists())
        self.assertFalse(cap.with_name(f"{cap.name}.upload_receipt.json").exists())

    def test_ship_public_bronze_skips_only_concurrently_vanished_local_capture(self) -> None:
        cap_dir = self.root / "vanished_local"
        cap_dir.mkdir()
        c1 = self._write_closed_segment(cap_dir, "tokyo-vanish-20261118.seg0000.ndjson.gz")
        c2 = self._write_closed_segment(cap_dir, "tokyo-vanish-20261118.seg0001.ndjson.gz")
        orig_seal = flywheel_sync.seal_bronze_capture

        def flaky_seal(cap_path: Path, **kwargs):
            if cap_path == c1:
                c1.unlink()
                raise FileNotFoundError(cap_path)
            return orig_seal(cap_path, **kwargs)

        with mock.patch.object(flywheel_sync, "seal_bronze_capture", side_effect=flaky_seal):
            res = ship_public_bronze(
                cap_dir,
                remote_dir="",
                collector_region="tokyo",
                split_role="selection_dev",
            )
        self.assertEqual(res["sealed_count"], 1)
        self.assertTrue(c2.with_name(f"{c2.name}.bronze_manifest.json").exists())


    def _blocked_scan_fixture(self, *, backed_first: bool = False) -> tuple[Path, Path, Path]:
        cap_dir = self.root / ("blocked_scan_backed_first" if backed_first else "blocked_scan")
        backed_dir = cap_dir / ("a_crypto" if backed_first else "crypto")
        (cap_dir / "bulk").mkdir(parents=True)
        backed_dir.mkdir()
        slow = self._write_closed_segment(cap_dir / "bulk", "tokyo-bulk-20261121T000000Z-w13.ndjson.gz")
        backed = self._write_closed_segment(backed_dir, "tokyo-crypto-20261120T060000Z-w12.ndjson.gz")
        manifest_path = backed.with_name(f"{backed.name}.bronze_manifest.json")
        manifest = quant_lakehouse.seal_bronze_capture(
            backed,
            campaign_id="tokyo-crypto-fixture-w12",
            collector_region="tokyo",
            split_role="selection_dev",
            manifest_out=manifest_path,
        )
        receipt_path = backed.with_name(f"{backed.name}.upload_receipt.json")
        receipt_path.write_text(json.dumps({
            "schema_version": 1, "remote_uri": "gdrive://synthetic-verified-object",
            "sha256": manifest["capture_sha256"], "bytes": manifest["capture_bytes"],
        }))
        os.utime(backed, (1_700_000_100, 1_700_000_100))
        return cap_dir, slow, backed

    def test_low_water_reclaims_verified_old_bytes_before_a_slow_new_scan(self) -> None:
        cap_dir, slow, backed = self._blocked_scan_fixture()
        with mock.patch.object(
            flywheel_sync, "seal_bronze_capture", side_effect=TimeoutError("synthetic scan")
        ) as scan:
            with self.assertRaisesRegex(TimeoutError, "synthetic scan"):
                ship_public_bronze(
                    cap_dir, collector_region="tokyo", split_role="selection_dev",
                    evict_below_free_gib=16, min_evict_age_secs=600, now_epoch=1_700_010_000,
                    disk_free_bytes_fn=lambda _: (14 if backed.exists() else 17) << 30,
                )
        self.assertEqual(scan.call_args.args[0], slow)
        self.assertFalse(backed.exists())
        self.assertTrue(backed.with_name(f"{backed.name}.evicted.json").is_file())
        self.assertTrue(slow.exists())

    def _run_low_water_crossed_case(self, *, backed_first: bool) -> None:
        cap_dir, slow, backed = self._blocked_scan_fixture(backed_first=backed_first)
        first = self._write_closed_segment(
            cap_dir / "bulk", "tokyo-bulk-20261120T000000Z-w11.ndjson.gz"
        )
        under_pressure = False

        def free_bytes(_path: Path) -> int:
            return (14 if under_pressure and backed.exists() else 17) << 30

        def scan(cap: Path, **options):
            nonlocal under_pressure
            if cap == first:
                manifest = quant_lakehouse.seal_bronze_capture(cap, **options)
                under_pressure = True
                return manifest
            self.assertEqual(cap, slow)
            self.assertFalse(backed.exists())
            raise TimeoutError("synthetic scan")

        with mock.patch.object(flywheel_sync, "seal_bronze_capture", side_effect=scan):
            with self.assertRaisesRegex(TimeoutError, "synthetic scan"):
                ship_public_bronze(
                    cap_dir, collector_region="tokyo", split_role="selection_dev",
                    evict_below_free_gib=16, min_evict_age_secs=600,
                    now_epoch=1_700_010_000, disk_free_bytes_fn=free_bytes,
                )
        self.assertTrue(backed.with_name(f"{backed.name}.evicted.json").is_file())
        self.assertTrue(slow.exists())
        self.assertTrue(first.exists())

    def test_low_water_crossed_between_scans_reclaims_verified_old_bytes(self) -> None:
        for backed_first in (False, True):
            with self.subTest(backed_first=backed_first):
                self._run_low_water_crossed_case(backed_first=backed_first)

    def test_low_water_reconsiders_verified_archive_that_ages_during_scan(self) -> None:
        cap_dir, slow, backed = self._blocked_scan_fixture(backed_first=True)
        modified = backed.stat().st_mtime
        wall_time = modified + 39

        def scan(cap: Path, **options):
            nonlocal wall_time
            self.assertEqual(cap, slow)
            self.assertTrue(backed.exists())
            manifest = quant_lakehouse.seal_bronze_capture(cap, **options)
            wall_time = modified + 600
            return manifest

        with (
            mock.patch.object(flywheel_sync.time, "time", side_effect=lambda: wall_time),
            mock.patch.object(flywheel_sync, "seal_bronze_capture", side_effect=scan),
        ):
            result = ship_public_bronze(
                cap_dir, collector_region="tokyo", split_role="selection_dev",
                evict_below_free_gib=16, min_evict_age_secs=600,
                disk_free_bytes_fn=lambda _: (14 if backed.exists() else 17) << 30,
            )

        self.assertEqual(result["evicted"], [backed.name])
        self.assertFalse(backed.exists())
        self.assertTrue(backed.with_name(f"{backed.name}.evicted.json").is_file())
        self.assertTrue(slow.exists())

    def test_low_water_priority_still_rehashes_old_archive_before_unlink(self) -> None:
        cap_dir, slow, backed = self._blocked_scan_fixture()
        other = self._write_closed_segment(cap_dir / "bulk", "tokyo-bulk-20261121T100000Z-w14.ndjson.gz")
        other_manifest = quant_lakehouse.seal_bronze_capture(
            other, campaign_id="w14", collector_region="tokyo", split_role="selection_dev",
            manifest_out=other.with_name(f"{other.name}.bronze_manifest.json"),
        )
        other.with_name(f"{other.name}.upload_receipt.json").write_text(json.dumps({
            "schema_version": 1, "remote_uri": "gdrive://another-verified-object",
            "sha256": other_manifest["capture_sha256"], "bytes": other_manifest["capture_bytes"],
        }))
        os.utime(other, (1_700_000_200, 1_700_000_200))
        original = backed.read_bytes()
        backed.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
        os.utime(backed, (1_700_000_100, 1_700_000_100))
        result = ship_public_bronze(
            cap_dir, collector_region="tokyo", split_role="selection_dev",
            evict_below_free_gib=16, min_evict_age_secs=600, now_epoch=1_700_010_000,
            disk_free_bytes_fn=lambda _: 14 << 30,
        )
        self.assertEqual(result["eviction_failure_count"], 1)
        self.assertEqual(result["evicted"], [other.name])
        self.assertEqual(result["pending_backup_count"], 1)
        self.assertEqual(result["pending_backup_bytes"], slow.stat().st_size)
        self.assertTrue(result["disk_below_eviction_threshold"])
        self.assertTrue(backed.exists())
        self.assertTrue(slow.exists())
        self.assertFalse(backed.with_name(f"{backed.name}.evicted.json").exists())

    def test_drive_handoff_retains_archive_until_ready_marker_readback(self) -> None:
        capture_dir = self.root / "captures"
        lane = capture_dir / "crypto"
        lane.mkdir(parents=True)
        capture = self._write_complete_tokyo_capture(lane, "tokyo-crypto-20261205T111554Z-w45.ndjson.gz")
        # A held-out source may never be opened even if it appears in the cap directory.
        protected = lane / "tokyo-crypto-20261203T020723Z-w43.ndjson.gz"
        protected.write_bytes(b"not a readable archive")
        store: dict[str, bytes] = {}
        ready_key = f"drive:/{capture.name}.drive-ready.json"
        fail_marker = True
        stage_path = capture_dir / ".flywheel_progress.json"
        observed = []

        def runner(cmd: list[str], **_kwargs) -> subprocess.CompletedProcess:
            self.assertGreater(_kwargs.get("timeout", 0), 0)
            action = cmd[1]
            target = cmd[-1]
            stage = json.loads(stage_path.read_bytes())
            artifact = ("ready_marker" if target.endswith(".drive-ready.json") else
                        "manifest" if target.endswith(".bronze_manifest.json") else "archive")
            observed.append((action, stage["phase"], stage["artifact"]))
            self.assertEqual(stage["capture"], capture.name)
            self.assertEqual(stage["artifact"], artifact)
            self.assertEqual(stage["phase"], "upload" if action == "copyto" else "readback")
            self.assertGreater(stage["bytes_total"], 0)
            self.assertNotIn("drive:", stage_path.read_text())
            if action == "copyto":
                assert "--immutable" in cmd
                store[target] = Path(cmd[-2]).read_bytes()
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            if action == "lsjson":
                assert "--stat" in cmd
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps({"Size": len(store[target])}))
            assert action == "hashsum" and "--download" in cmd
            if target == ready_key and fail_marker:
                raise subprocess.CalledProcessError(1, cmd)
            digest = sha256(store[target]).hexdigest()
            return subprocess.CompletedProcess(cmd, 0, stdout=f"{digest}  {Path(target).name}\n")

        def run():
            return ship_public_bronze(
                capture_dir, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
                drive_handoff=True, evict_after_verify=True, min_evict_age_secs=0, which=lambda _: None, runner=runner,
            )

        self.assertEqual(run()["upload_failure_count"], 1)
        self.assertTrue(capture.exists())
        self.assertFalse(capture.with_name(f"{capture.name}.upload_receipt.json").exists())
        fail_marker = False
        result = run()
        self.assertEqual(result["evicted"], [capture.name])
        self.assertFalse(capture.exists())
        self.assertTrue(protected.exists())
        self.assertTrue(capture.with_name(f"{capture.name}.evicted.json").exists())
        self.assertEqual(json.loads(store[ready_key])["verification"], "whole_download")
        self.assertIn(("copyto", "upload", "archive"), observed)
        self.assertIn(("hashsum", "readback", "archive"), observed)
        self.assertEqual(json.loads(stage_path.read_bytes())["phase"], "idle")

    def test_public_progress_retains_real_advance_across_restart(self) -> None:
        capture = "tokyo-bulk-20000101T010203Z-w45.ndjson.gz"
        now = 1000

        def read():
            return json.loads((self.root / ".flywheel_progress.json").read_bytes())

        with (
            mock.patch.object(flywheel_sync.time, "time", side_effect=lambda: now),
            mock.patch.object(flywheel_sync.time, "monotonic", side_effect=lambda: now),
        ):
            writer = flywheel_sync._PublicProgress(self.root)
            writer.start(capture, "seal")
            now += 6
            writer.add(500)
            self.assertEqual((read()["bytes_done"], read()["last_progress_at"]), (500, 1006))

            now += 600
            writer = flywheel_sync._PublicProgress(self.root)
            writer.start(capture, "seal")
            self.assertEqual((read()["stage_started_at"], read()["last_progress_at"]), (1000, 1006))
            now += 10
            writer.add(500)
            self.assertEqual((read()["bytes_done"], read()["last_progress_at"]), (500, 1006))
            writer.add(1)
            self.assertEqual((read()["bytes_done"], read()["last_progress_at"]), (501, now))
            writer.start(capture, "upload", artifact="archive", bytes_total=1000)
            self.assertEqual((read()["bytes_done"], read()["last_progress_at"]), (0, now))

    def test_invalid_progress_fifo_cannot_block_the_shipper(self) -> None:
        path = self.root / ".flywheel_progress.json"
        os.mkfifo(path)
        subprocess.run(
            [sys.executable, "-c",
             "from flywheel_sync import _PublicProgress; from pathlib import Path; from sys import argv; "
             "_PublicProgress(Path(argv[1])).start(None, 'idle')", str(self.root)],
            cwd=Path(__file__).parent, check=True, timeout=5,
        )
        self.assertEqual(json.loads(path.read_text())["phase"], "idle")

    def test_rclone_progress_reads_only_numeric_byte_counts(self) -> None:
        records = [
            {"stats": {"bytes": 6}, "msg": "private example URL"},
            {"stats": {"bytes": False}},
            {"stats": {"bytes": 12}, "msg": "private example URL"},
        ]
        source = (
            "import sys;"
            f"sys.stderr.write({''.join(json.dumps(row) + chr(10) for row in records)!r});"
            "print('sha256 fixture')"
        )
        observer = mock.Mock()
        result = flywheel_sync._run_rclone_with_progress([sys.executable, "-c", source], observer)
        self.assertEqual(observer.advance.call_args_list, [mock.call(6), mock.call(12)])
        self.assertEqual(result.stdout, "sha256 fixture\n")
        self.assertNotIn("private example URL", result.stderr)

    def test_rclone_expired_during_setup_does_not_spawn_a_process(self) -> None:
        with (
            mock.patch("flywheel_sync.subprocess.Popen") as spawn,
            mock.patch("flywheel_sync.time.monotonic", side_effect=[1.0, 3.0]),
            self.assertRaises(subprocess.TimeoutExpired),
        ):
            flywheel_sync._run_rclone_with_progress(["rclone", "copyto"], mock.Mock(), timeout=1)
        spawn.assert_not_called()

    def test_rclone_timeout_handles_a_silent_partial_and_closed_stderr(self) -> None:
        for writer in ("pass", "os.write(2, b'unfinished')", "os.close(2)"):
            with self.subTest(writer=writer):
                cmd = [sys.executable, "-c", f"import os,time; {writer}; time.sleep(2)"]
                with self.assertRaises(subprocess.TimeoutExpired):
                    flywheel_sync._run_rclone_with_progress(cmd, mock.Mock(), timeout=0.15)

    def test_rclone_stall_budget_requires_byte_progress_and_caps_the_entire_command(self) -> None:
        # Each poll consumes 100 seconds on a synthetic monotonic clock.
        # A duplicate counter and a diagnostic cannot reset the stall deadline.
        frames = [
            b'{"stats":{"bytes":1}}\n',
            b'{"stats":{"bytes":1}}\n',
            b"HTTP 429\n" + b"no progress\n" * 20,
            b'{"stats":{"bytes":2}}\n',
            b"partial",
        ]
        for deadline, expected in [(2_000, [600, 600, 500, 400, 600, 500]), (550, [550, 450, 350, 250, 150, 50])]:
            with (
                self.subTest(deadline=deadline),
                mock.patch("flywheel_sync.selectors.DefaultSelector") as selector,
                mock.patch("flywheel_sync.time.monotonic", side_effect=[0, 0, 100, 100, 200, 300, 400, 400, 500]),
                mock.patch("flywheel_sync.os.read", side_effect=frames),
            ):
                poll = selector.return_value.__enter__.return_value.select
                poll.side_effect = [[True]] * len(frames) + [[]]
                errors = deque(maxlen=16)
                with self.assertRaises(TimeoutError):
                    flywheel_sync._read_rclone_progress(mock.Mock(), mock.Mock(), errors, deadline)
                self.assertEqual([call.args[0] for call in poll.call_args_list], expected)
                self.assertEqual(list(errors), ["HTTP 429"])

    def test_rclone_timeout_preserves_rate_limit_and_redacts_the_command(self) -> None:
        def limited(cmd, **kwargs):
            raise subprocess.TimeoutExpired(cmd, 1, stderr=b"HTTP 429 synthetic marker")

        run = flywheel_sync._drive_rclone_runner(limited)
        with self.assertRaises(flywheel_sync.DriveHandoffError) as caught:
            run(["rclone", "copyto", "--", "file", "drive:synthetic"], timeout=1)
        self.assertEqual(str(caught.exception), "rate_limit")

    def test_rclone_stat_and_large_download_get_independent_budgets(self) -> None:
        size, digest = 240_000_000, "d" * 64
        budgets = {}

        def runner(cmd, **kwargs):
            budgets[cmd[1]] = kwargs.get("timeout", 0)
            value = json.dumps({"Size": size}) if cmd[1] == "lsjson" else digest
            return subprocess.CompletedProcess(cmd, 0, stdout=value)

        flywheel_sync._verify_remote_rclone_object(
            "drive:test",
            expected_sha256=digest,
            expected_bytes=size,
            download_bwlimit="3M",
            which=lambda _: None,
            runner=runner,
        )
        self.assertGreater(budgets["lsjson"], 0)
        self.assertGreater(budgets["hashsum"], budgets["lsjson"])
        self.assertEqual(budgets["hashsum"], flywheel_sync._rclone_timeout(size))

    def test_drive_timeout_retains_pending_archive_but_releases_the_lane(self) -> None:
        root = self.root / "captures"
        lane = root / "rwa"
        lane.mkdir(parents=True)
        first, second = [
            self._write_complete_tokyo_capture(lane, f"tokyo-rwa-20261205T120000Z-w{i}.ndjson.gz") for i in (45, 46)
        ]
        store = {}
        failed = set()

        def runner(cmd, **kwargs):
            target = cmd[-1]
            if cmd[1] == "copyto":
                store[target] = Path(cmd[-2]).read_bytes()
                out = ""
            elif cmd[1] == "lsjson":
                out = json.dumps({"Size": len(store[target])})
            else:
                if target.endswith(first.name) and not failed:
                    failed.add(target)
                    raise subprocess.TimeoutExpired(cmd, 1, stderr=b"synthetic marker")
                out = sha256(store[target]).hexdigest()
            return subprocess.CompletedProcess(cmd, 0, stdout=out)

        def ship():
            return ship_public_bronze(
                root,
                collector_region="tokyo",
                split_role="selection_dev",
                remote_dir="drive:",
                drive_handoff=True,
                evict_after_verify=True,
                min_evict_age_secs=0,
                which=lambda _: None,
                runner=runner,
            )

        with mock.patch("sys.stderr") as stderr:
            result = ship()
        self.assertEqual(result["upload_failure_count"], 1)
        self.assertEqual(result["pending_backup_count"], 1)
        self.assertEqual(result["evicted"], [second.name])
        self.assertTrue(first.exists())
        for suffix in (".drive-ready.json", ".drive-complete.json", ".upload_receipt.json", ".evicted.json"):
            self.assertFalse(first.with_name(first.name + suffix).exists())
        errors = "".join(str(call.args[0]) for call in stderr.write.call_args_list)
        self.assertIn('"reason": "timeout"', errors)
        self.assertNotIn("synthetic marker", errors)
        self.assertEqual(json.loads((root / ".flywheel_progress.json").read_bytes())["phase"], "idle")
        self.assertEqual(ship()["evicted"], [first.name])

    def test_remote_verification_rejects_ambiguous_hash_or_malformed_size(self) -> None:
        digest = "a" * 64
        for size, response in (
            (True, digest),
            (1.5, digest),
            ("1", digest),
            (1, f"{digest}  test\n{'b' * 64}  different"),
            (1, f"{digest}  test\n{digest}  test"),
        ):
            with self.subTest(size=size, response=response):
                runner = mock.Mock(
                    side_effect=[
                        subprocess.CompletedProcess([], 0, stdout=json.dumps({"Size": size})),
                        subprocess.CompletedProcess([], 0, stdout=response),
                    ]
                )
                with self.assertRaises(ValueError):
                    flywheel_sync._verify_remote_rclone_object(
                        "drive:test",
                        expected_sha256=digest,
                        expected_bytes=1,
                        which=lambda _: None,
                        runner=runner,
                    )

    def test_rolling_lane_reports_seal_progress_and_clears_active_record(self) -> None:
        lane = self.root / "bulk"
        lane.mkdir()
        capture = self._write_complete_tokyo_capture(lane, "tokyo-bulk-20000101T010203Z-w45.ndjson.gz")
        stage_path = lane / ".flywheel_progress.json"
        seal = flywheel_sync.seal_bronze_capture
        now = 1000
        snapshots = []

        def inspect_seal(path, *, progress, **kwargs):
            def inspect_progress(count):
                nonlocal now
                now += 6
                progress(count)
                snapshots.append(json.loads(stage_path.read_bytes()))

            return seal(path, progress=inspect_progress, **kwargs)

        with (
            mock.patch.object(flywheel_sync.time, "time", side_effect=lambda: now),
            mock.patch.object(flywheel_sync.time, "monotonic", side_effect=lambda: now),
            mock.patch.object(flywheel_sync, "seal_bronze_capture", side_effect=inspect_seal),
        ):
            result = ship_public_bronze(lane, collector_region="tokyo", split_role="selection_dev")
        self.assertEqual(result["sealed_count"], 1)
        self.assertEqual(len(snapshots), 3)
        self.assertEqual({row["phase"] for row in snapshots}, {"seal"})
        self.assertEqual({row["capture"] for row in snapshots}, {capture.name})
        self.assertGreater(snapshots[-1]["bytes_done"], capture.stat().st_size * 2)
        self.assertEqual(json.loads(stage_path.read_bytes())["phase"], "idle")

    def test_invalid_capture_with_unwritable_cache_does_not_block_the_next_archive(self) -> None:
        capture_dir = self.root / "captures"
        crypto, rwa = capture_dir / "crypto", capture_dir / "rwa"
        crypto.mkdir(parents=True)
        rwa.mkdir()
        invalid = self._write_closed_segment(crypto, "tokyo-crypto-20261209T073054Z-w54.ndjson.gz")
        with gzip.open(invalid, "rt") as source:
            rows = [json.loads(line) for line in source]
        rows[-1]["capture_timing"]["sequence"] += 1
        with gzip.open(invalid, "wt") as target:
            for row in rows:
                target.write(json.dumps(row) + "\n")
        invalid_bytes = invalid.read_bytes()
        valid = self._write_complete_tokyo_capture(rwa, "tokyo-rwa-20261209T073049Z-w54.ndjson.gz")
        store: dict[str, bytes] = {}
        real_mkstemp = tempfile.mkstemp

        def mkstemp(*args, **kwargs):
            if ".seal_failed.json." in kwargs.get("prefix", ""):
                raise OSError(errno.ENOSPC, "synthetic seal-failure cache write error")
            return real_mkstemp(*args, **kwargs)

        def runner(cmd, **_kwargs):
            action, destination = cmd[1], cmd[-1]
            self.assertNotIn(invalid.name, destination)
            if action == "copyto":
                store[destination] = Path(cmd[-2]).read_bytes()
                output = ""
            elif action == "lsjson":
                output = json.dumps({"Size": len(store[destination])})
            else:
                self.assertEqual(action, "hashsum")
                self.assertIn("--download", cmd)
                output = sha256(store[destination]).hexdigest()
            return subprocess.CompletedProcess(cmd, 0, stdout=output, stderr="")

        with mock.patch("flywheel_sync.tempfile.mkstemp", side_effect=mkstemp), mock.patch("sys.stderr") as stderr:
            result = ship_public_bronze(
                capture_dir, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
                drive_handoff=True, evict_after_verify=True, which=lambda _: None, runner=runner,
            )
        self.assertEqual(result["seal_failure_count"], 1)
        self.assertEqual(result["upload_failure_count"], 1)
        self.assertEqual(result["pending_backup_bytes"], len(invalid_bytes))
        self.assertEqual(result["evicted"], [valid.name])
        self.assertEqual(invalid.read_bytes(), invalid_bytes)
        for suffix in ("bronze_manifest.json", "drive-complete.json", "evicted.json", "seal_failed.json"):
            self.assertFalse(invalid.with_name(f"{invalid.name}.{suffix}").exists())
        self.assertTrue(valid.with_name(f"{valid.name}.drive-complete.json").is_file())
        diagnostics = [json.loads(call.args[0]) for call in stderr.write.call_args_list
                       if call.args[0].startswith("{")]
        self.assertIn({
            "event": "bronze_seal_failed", "capture": invalid.name, "reason": "ValueError",
        }, diagnostics)
        self.assertIn({
            "event": "bronze_seal_cache_write_failed", "capture": invalid.name, "errno": errno.ENOSPC,
        }, diagnostics)

    def test_failed_seal_sidecar_skips_rescan_and_catches_zlib_error(self) -> None:
        capture_dir = self.root / "captures"
        crypto, rwa = capture_dir / "crypto", capture_dir / "rwa"
        crypto.mkdir(parents=True)
        rwa.mkdir()
        invalid = self._write_closed_segment(crypto, "tokyo-crypto-20261209T073054Z-w54.ndjson.gz")
        with gzip.open(invalid, "rt") as source:
            rows = [json.loads(line) for line in source]
        rows[-1]["capture_timing"]["sequence"] += 1
        with gzip.open(invalid, "wt") as target:
            for row in rows:
                target.write(json.dumps(row) + "\n")
        valid = self._write_complete_tokyo_capture(rwa, "tokyo-rwa-20261209T073049Z-w54.ndjson.gz")
        store: dict[str, bytes] = {}
        orig_seal = flywheel_sync.seal_bronze_capture

        def runner(cmd, **_kwargs):
            action, destination = cmd[1], cmd[-1]
            if action == "copyto":
                store[destination] = Path(cmd[-2]).read_bytes()
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            if action == "lsjson":
                payload = json.dumps({"Size": len(store[destination])})
                return subprocess.CompletedProcess(cmd, 0, stdout=payload, stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout=sha256(store[destination]).hexdigest(), stderr="")

        with mock.patch("sys.stderr"):
            first = ship_public_bronze(
                capture_dir, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
                drive_handoff=True, evict_after_verify=True, which=lambda _: None, runner=runner,
            )
        self.assertEqual(first["seal_failure_count"], 1)
        self.assertEqual(first["evicted"], [valid.name])

        corrupt = self._write_complete_tokyo_capture(crypto, "tokyo-crypto-20261209T174554Z-w55.ndjson.gz")
        corrupt_bytes = corrupt.read_bytes()
        valid2 = self._write_complete_tokyo_capture(rwa, "tokyo-rwa-20261209T174549Z-w55.ndjson.gz")
        seen_paths: list[str] = []

        def guarded_seal(path, **kwargs):
            seen_paths.append(Path(path).name)
            if Path(path).name == corrupt.name:
                raise zlib.error("corrupt deflate")
            return orig_seal(path, **kwargs)

        with (
            mock.patch("flywheel_sync.seal_bronze_capture", side_effect=guarded_seal),
            mock.patch("sys.stderr") as stderr,
        ):
            second = ship_public_bronze(
                capture_dir, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
                drive_handoff=True, evict_after_verify=True, which=lambda _: None, runner=runner,
            )
        self.assertNotIn(invalid.name, seen_paths)
        self.assertEqual(seen_paths, [corrupt.name, valid2.name])
        self.assertEqual(second["seal_failure_count"], 2)
        self.assertEqual(second["upload_failure_count"], 2)
        self.assertEqual(second["evicted"], [valid2.name])
        self.assertEqual(corrupt.read_bytes(), corrupt_bytes)
        corrupt_sidecar = json.loads(corrupt.with_name(f"{corrupt.name}.seal_failed.json").read_text())
        self.assertEqual(corrupt_sidecar["reason"], "error")
        lines = [
            json.loads(call.args[0])
            for call in stderr.write.call_args_list
            if call.args and call.args[0].startswith("{")
        ]
        self.assertIn({"event": "bronze_seal_failed_cached", "capture": invalid.name, "reason": "ValueError"}, lines)
        self.assertIn({"event": "bronze_seal_failed", "capture": corrupt.name, "reason": "error"}, lines)

    def test_drive_rate_limit_persists_across_runs_and_defers_other_archives(self) -> None:
        capture_dir = self.root / "captures"
        captures = []
        for lane, number in (("bulk", 46), ("crypto", 45)):
            directory = capture_dir / lane
            directory.mkdir(parents=True)
            captures.append(self._write_complete_tokyo_capture(
                directory, f"tokyo-{lane}-20261205T111554Z-w{number}.ndjson.gz",
            ))
        storage = {}
        calls = []
        limited = True

        def runner(cmd, **_kwargs):
            operation, target = cmd[1], cmd[-1]
            calls.append((operation, target))
            for flag, value in (("--retries", "1"), ("--low-level-retries", "1"), ("--tpslimit", "2")):
                self.assertEqual(cmd[cmd.index(flag) + 1], value)
            if limited:
                raise subprocess.CalledProcessError(
                    1, cmd, stderr='googleapi: Error 403: quota, userRateLimitExceeded; synthetic secret marker',
                )
            if operation == "copyto":
                storage[target] = Path(cmd[-2]).read_bytes()
                output = ""
            elif operation == "lsjson":
                output = json.dumps({"Size": len(storage[target])})
            else:
                self.assertIn("--download", cmd)
                output = sha256(storage[target]).hexdigest()
            return subprocess.CompletedProcess(cmd, 0, stdout=output, stderr="")

        def run(at):
            return ship_public_bronze(
                capture_dir, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
                drive_handoff=True, evict_after_verify=True, min_evict_age_secs=0,
                which=lambda _: None, runner=runner, now_epoch=at,
            )

        now = 1_900_000_000
        with mock.patch("sys.stderr") as stderr:
            first = run(now)
            second = run(now + 100)
            third = run(now + 900)
        self.assertEqual(calls, [("copyto", f"drive:/{captures[0].name}")] * 2)
        self.assertEqual(first["drive_rate_limit_count"], 1)
        self.assertEqual(first["drive_retry_not_before"], now + 900)
        self.assertEqual(first["drive_deferred_count"], 1)
        self.assertEqual(second["drive_deferred_count"], 2)
        self.assertEqual(second["upload_failure_count"], 0)
        self.assertEqual(third["drive_retry_not_before"], now + 2700)
        self.assertEqual(third["pending_backup_count"], 2)
        diagnostics = " ".join(str(call.args[0]) for call in stderr.write.call_args_list)
        self.assertIn('"reason": "rate_limit"', diagnostics)
        self.assertIn('"artifact": "archive"', diagnostics)
        self.assertNotIn("synthetic secret marker", diagnostics)
        self.assertTrue(all(capture.exists() for capture in captures))
        self.assertTrue(all(not capture.with_name(capture.name + ".drive-complete.json").exists()
                            for capture in captures))
        self.assertTrue(captures[1].with_name(captures[1].name + ".bronze_manifest.json").is_file())

        limited = False
        finished = run(now + 2700)
        self.assertEqual(finished["drive_deferred_count"], 0)
        self.assertIsNone(finished["drive_retry_not_before"])
        self.assertEqual(finished["pending_backup_count"], 0)
        self.assertEqual(finished["shipped_count"], 2)
        self.assertFalse((capture_dir / ".flywheel_drive_backoff.json").exists())
        self.assertEqual(set(finished["evicted"]), {capture.name for capture in captures})

    def test_drive_handoff_excludes_presealed_holdout_even_with_a_receipt(self) -> None:
        capture_dir = self.root / "captures"
        lane = capture_dir / "crypto"
        lane.mkdir(parents=True)
        cid = "tokyo-crypto-20261205T111554Z-w45"
        capture = lane / f"{cid}.ndjson.gz"
        data = gzip.compress(b'{"source":"collector","event":"end"}\n')
        capture.write_bytes(data)
        sealed_bytes = {"capture_sha256": sha256(data).hexdigest(), "capture_bytes": len(data)}
        manifest = capture.with_name(f"{capture.name}.bronze_manifest.json")
        manifest.write_text(json.dumps({
            **sealed_bytes,
            "artifact_kind": "bronze_public_capture",
            "campaign_id": cid,
            "collector_region": "tokyo",
            "split_role": "holdout_vault",
        }))
        receipt = capture.with_name(f"{capture.name}.upload_receipt.json")
        receipt.write_text(json.dumps({
            "remote_uri": "gdrive://synthetic/archive",
            "sha256": sealed_bytes["capture_sha256"],
            "bytes": sealed_bytes["capture_bytes"],
        }))
        result = ship_public_bronze(
            capture_dir, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
            drive_handoff=True, evict_after_verify=True, which=lambda _: None,
        )
        self.assertTrue(capture.exists())
        self.assertEqual(result["evicted_count"], 0)
        self.assertEqual(result["shipped_count"], 0)
        self.assertFalse(capture.with_name(f"{capture.name}.evicted.json").exists())

    def test_drive_handoff_cannot_reclaim_on_a_legacy_receipt(self) -> None:
        root = self.root / "captures"
        lane = root / "crypto"
        lane.mkdir(parents=True)
        capture = self._write_complete_tokyo_capture(lane, "tokyo-crypto-20261205T120000Z-w45.ndjson.gz")
        manifest = quant_lakehouse.seal_bronze_capture(
            capture,
            campaign_id="tokyo-crypto-20261205T120000Z-w45",
            collector_region="tokyo",
            split_role="selection_dev",
            manifest_out=capture.with_name(f"{capture.name}.bronze_manifest.json"),
        )
        old_receipt = capture.with_name(f"{capture.name}.upload_receipt.json")
        legacy = {
            "remote_uri": "gdrive://synthetic/legacy",
            "sha256": manifest["capture_sha256"],
            "bytes": manifest["capture_bytes"],
        }
        old_receipt.write_text(json.dumps(legacy))

        store: dict[str, bytes] = {}
        marker_verified = False

        def runner(cmd, **_kwargs):
            name = cmd[-1]
            if cmd[1] == "copyto":
                store[name] = Path(cmd[-2]).read_bytes()
                output = ""
            elif cmd[1] == "lsjson":
                output = json.dumps({"Size": len(store[name])})
            else:
                if name.endswith(".drive-ready.json") and not marker_verified:
                    raise subprocess.CalledProcessError(1, cmd)
                output = sha256(store[name]).hexdigest()
            return subprocess.CompletedProcess(cmd, 0, stdout=output, stderr="")

        def run():
            return ship_public_bronze(
                root, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
                drive_handoff=True, evict_after_verify=True, which=lambda _: None, runner=runner,
            )

        result = run()
        completion = capture.with_name(f"{capture.name}.drive-complete.json")
        self.assertTrue(capture.exists())
        self.assertFalse(completion.exists())
        self.assertEqual(json.loads(old_receipt.read_text()), legacy)
        self.assertEqual(result["evicted_count"], 0)
        self.assertEqual(result["pending_backup_count"], 1)
        self.assertEqual(result["upload_failure_count"], 1)
        marker_verified = True
        verified = run()
        self.assertEqual(verified["pending_backup_count"], 0)
        self.assertEqual(verified["evicted"], [capture.name])
        self.assertEqual(json.loads(old_receipt.read_text()), legacy)
        self.assertEqual(json.loads(completion.read_text())["verification"], "whole_download")

    def test_drive_handoff_adopts_previous_direct_completion_without_copying_again(self) -> None:
        root = self.root / "captures"
        lane = root / "rwa"
        lane.mkdir(parents=True)
        campaign = "tokyo-rwa-20261205T120000Z-w45"
        capture = self._write_complete_tokyo_capture(lane, f"{campaign}.ndjson.gz")
        manifest_path = capture.with_name(f"{capture.name}.bronze_manifest.json")
        manifest = quant_lakehouse.seal_bronze_capture(
            capture, campaign_id=campaign, collector_region="tokyo", split_role="selection_dev",
            manifest_out=manifest_path,
        )
        completed = {
            "remote_uri": f"rclone://drive:/{capture.name}",
            "sha256": manifest["capture_sha256"],
            "bytes": manifest["capture_bytes"],
            "capture": capture.name,
            "manifest_sha256": sha256(manifest_path.read_bytes()).hexdigest(),
            "verification": "whole_download",
        }
        old_receipt = capture.with_name(f"{capture.name}.upload_receipt.json")
        old_receipt.write_text(json.dumps(completed))

        def unexpected_remote(*_args, **_kwargs):
            self.fail("an existing verified Drive marker should not replay the upload")

        result = ship_public_bronze(
            root, collector_region="tokyo", split_role="selection_dev", remote_dir="drive:",
            drive_handoff=True, evict_after_verify=True, which=lambda _: None, runner=unexpected_remote,
        )
        self.assertEqual(result["evicted"], [capture.name])
        self.assertEqual(json.loads(old_receipt.read_text()), completed)
        completion = capture.with_name(f"{capture.name}.drive-complete.json")
        self.assertEqual(json.loads(completion.read_text()), completed)

    def test_ship_public_bronze_resets_progress_to_idle_on_exception(self) -> None:
        root = self.root / "captures"
        lane = root / "rwa"
        lane.mkdir(parents=True)
        self._write_complete_tokyo_capture(lane, "tokyo-rwa-20261205T120000Z-w45.ndjson.gz")

        def fail_rclone(*_args, **_kwargs):
            raise FileNotFoundError("rclone not installed")

        with self.assertRaises(FileNotFoundError):
            ship_public_bronze(
                root,
                collector_region="tokyo",
                split_role="selection_dev",
                remote_dir="gdrive:bronze",
                which=lambda _: None,
                runner=fail_rclone,
            )
        progress = json.loads((root / ".flywheel_progress.json").read_text(encoding="utf-8"))
        self.assertEqual(progress["phase"], "idle")

    def test_main_emits_single_line_json_summary(self) -> None:
        proc = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).resolve().parent / "flywheel_sync.py"),
                "ship-public",
                "--capture-dir",
                str(self.root),
                "--collector-region",
                "tokyo",
                "--split-role",
                "selection_dev",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        lines = [line for line in proc.stdout.splitlines() if line.strip()]
        self.assertEqual(len(lines), 1)
        parsed = json.loads(lines[0])
        self.assertEqual(parsed["upload_failure_count"], 0)

    def test_lane_lock_uses_parent_capture_root_and_drive_handoff_isolates_corrupt_manifest(self) -> None:
        root = self.root / "captures"
        bulk = root / "bulk"
        rwa = root / "rwa"
        bulk.mkdir(parents=True)
        rwa.mkdir(parents=True)
        self._write_complete_tokyo_capture(bulk, "tokyo-bulk-20261210T010000Z-w56.ndjson.gz")
        ship_public_bronze(
            bulk,
            remote_dir="",
            collector_region="tokyo",
            split_role="selection_dev",
        )
        self.assertTrue((root / ".flywheel_public.lock").exists())
        self.assertFalse((bulk / ".flywheel_public.lock").exists())

        # Corrupt existing manifest AND incomplete manifest missing capture_sha256 must not abort healthy rwa capture.
        bad_cap = self._write_complete_tokyo_capture(bulk, "tokyo-bulk-20261210T020000Z-w57.ndjson.gz")
        bad_cap.with_name(f"{bad_cap.name}.bronze_manifest.json").write_text("{corrupt", encoding="utf-8")
        missing_sha_cap = self._write_complete_tokyo_capture(bulk, "tokyo-bulk-20261210T030000Z-w58.ndjson.gz")
        missing_sha_cap.with_name(f"{missing_sha_cap.name}.bronze_manifest.json").write_text(
            json.dumps({
                "artifact_kind": "bronze_public_capture",
                "collector_region": "tokyo",
                "split_role": "selection_dev",
                "campaign_id": "tokyo-bulk-20261210T030000Z-w58",
                "capture_bytes": missing_sha_cap.stat().st_size,
            }),
            encoding="utf-8",
        )
        missing_sha_cap.with_name(f"{missing_sha_cap.name}.drive-complete.json").write_text("{}", encoding="utf-8")
        good_cap = self._write_complete_tokyo_capture(rwa, "tokyo-rwa-20261210T020000Z-w57.ndjson.gz")
        store: dict[str, bytes] = {}

        def runner(cmd, **_kwargs):
            action, dst = cmd[1], cmd[-1]
            if action == "copyto":
                store[dst] = Path(cmd[-2]).read_bytes()
                return subprocess.CompletedProcess(cmd, 0, "", "")
            if action == "lsjson":
                return subprocess.CompletedProcess(cmd, 0, json.dumps({"Size": len(store[dst])}), "")
            if action == "hashsum":
                return subprocess.CompletedProcess(cmd, 0, sha256(store[dst]).hexdigest(), "")
            raise AssertionError(f"unexpected cmd: {cmd}")

        res = ship_public_bronze(
            root,
            collector_region="tokyo",
            split_role="selection_dev",
            remote_dir="gdrive:bronze",
            drive_handoff=True,
            which=lambda _: None,
            runner=runner,
        )
        self.assertEqual(res["upload_failure_count"], 2)
        shipped_names = [row["capture"] for row in res["shipped"]]
        self.assertIn(good_cap.name, shipped_names)


if __name__ == "__main__":
    unittest.main()
