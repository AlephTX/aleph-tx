import json
import os
import tempfile
import unittest
from pathlib import Path

if __package__:
    from .alerts import Alerter, evaluate
    from .archive_health import archive_progress
else:
    from alerts import Alerter, evaluate
    from archive_health import archive_progress

NOW = 1_797_000_000
CAPTURE = "tokyo-crypto-20000101T010203Z-w58.ndjson.gz"
GIB = 1 << 30


class ArchiveHealthTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.lane = self.root / "crypto"
        for lane in ("bulk", "crypto", "rwa"):
            (self.root / lane).mkdir()
        self.raw = self.lane / CAPTURE
        self.raw.write_bytes(b"synthetic")

    def receipt(self, scope, *, phase, last, started=None, artifact=None):
        path = self.root if scope == "root" else self.lane
        value = {
            "schema_version": 1,
            "phase": phase,
            "capture": None if phase == "idle" else CAPTURE,
            "artifact": artifact or (None if phase in ("seal", "idle") else "archive"),
            "stage_started_at": last - 60 if started is None else started,
            "last_progress_at": last,
            "bytes_done": 1 << 20,
            "bytes_total": None,
            "pid": 123,
        }
        (path / ".flywheel_progress.json").write_text(json.dumps(value))

    def drive_complete(self):
        remote = self.raw.with_name(CAPTURE + ".drive-complete.json")
        remote.write_text(json.dumps({"schema_version": 1, "capture": CAPTURE, "bytes": self.raw.stat().st_size,
                                      "verification": "whole_download", "sha256": "a" * 64,
                                      "manifest_sha256": "b" * 64}))

    def evaluate(self, *, free=50 * GIB, backoff=False):
        status = {
            "disk": {"path": str(self.root), "free_gib": round(free / GIB, 2), "free_bytes": free},
            "flywheel": {
                "capture_dir": str(self.root),
                "upload_failure_count": 0,
                "backoff_active": backoff,
                "progress": archive_progress(self.root, NOW),
            },
        }
        return evaluate(status, {}, NOW * 1000)

    def test_capture_volume_warns_at_41_gib_and_retains_critical_threshold(self):
        at_threshold = self.evaluate(free=41 * GIB)
        self.assertFalse(any(a["key"] == "disk_space_low" for a in at_threshold))
        below = self.evaluate(free=41 * GIB - 1)
        warning = next(a for a in below if a["key"] == "disk_space_low")
        self.assertEqual(warning["severity"], "warning")
        critical = self.evaluate(free=2 * GIB)
        self.assertEqual(next(a for a in critical if a["key"] == "disk_space_low")["severity"], "critical")

    def test_stage_alert_only_after_15_minutes_without_progress(self):
        for phase in ("seal", "upload", "readback"):
            with self.subTest(phase=phase):
                self.receipt("crypto", phase=phase, started=NOW - 3_600, last=NOW - 899)
                self.assertFalse(any(a["key"].startswith("flywheel_stalled_") for a in self.evaluate()))
                self.receipt("crypto", phase=phase, started=NOW - 3_600, last=NOW - 900)
                active = [a["key"] for a in self.evaluate() if a["key"].startswith("flywheel_stalled_")]
                self.assertEqual(active, [f"flywheel_stalled_crypto_{phase}_{CAPTURE}"])

    def test_newer_lane_observation_supersedes_older_root_record(self):
        self.receipt("root", phase="seal", last=NOW - 1_000)
        self.receipt("crypto", phase="upload", last=NOW - 10)
        data = archive_progress(self.root, NOW)
        self.assertEqual([row["phase"] for row in data["active"]], ["upload"])
        self.assertFalse(any(a["key"].startswith("flywheel_stalled_") for a in self.evaluate()))

    def test_bytes_advancing_in_old_root_worker_take_priority_over_stale_lane(self):
        self.receipt("root", phase="upload", started=NOW - 2_000, last=NOW - 5)
        self.receipt("crypto", phase="seal", started=NOW - 1_000, last=NOW - 999)
        progress = archive_progress(self.root, NOW)
        self.assertEqual([(row["scope"], row["phase"]) for row in progress["active"]], [("root", "upload")])
        self.assertFalse(any(a["key"].startswith("flywheel_stalled_") for a in self.evaluate()))

    def test_unassigned_capture_warns_after_twenty_minutes_without_a_worker(self):
        key = "flywheel_queue_unassigned"
        for age in (18 * 60, 1_199):
            os.utime(self.raw, (NOW - age, NOW - age))
            self.assertNotIn(key, [a["key"] for a in self.evaluate()])
        os.utime(self.raw, (NOW - 1_200, NOW - 1_200))
        self.assertIn(key, [a["key"] for a in self.evaluate()])
        self.assertNotIn(key, [a["key"] for a in self.evaluate(backoff=True)])
        self.receipt("root", phase="seal", last=NOW - 5)
        self.assertNotIn(key, [a["key"] for a in self.evaluate()])

    def test_pending_queue_skips_whole_readback_and_unchanged_rejected_archives(self):
        os.utime(self.raw, (NOW - 1_500, NOW - 1_500))
        raw_stat = self.raw.stat()
        rejected = self.raw.with_name(CAPTURE + ".seal_failed.json")
        rejected.write_text(json.dumps({"capture": CAPTURE, "capture_bytes": raw_stat.st_size,
                                        "capture_mtime_ns": raw_stat.st_mtime_ns + 1}))
        queue_stale = archive_progress(self.root, NOW)["queue"]
        self.assertEqual(queue_stale["pending_count"], 1)
        self.assertEqual(queue_stale["rejected_count"], 0)
        rejected.write_text(json.dumps({"capture": CAPTURE, "capture_bytes": raw_stat.st_size,
                                        "capture_mtime_ns": raw_stat.st_mtime_ns, "reason": "ValueError"}))
        queue_rejected = archive_progress(self.root, NOW)["queue"]
        self.assertEqual(queue_rejected["pending_count"], 0)
        self.assertEqual(queue_rejected["rejected_count"], 1)
        self.assertEqual(queue_rejected["rejected_bytes"], raw_stat.st_size)
        self.assertEqual(queue_rejected["rejected"][0]["reason"], "ValueError")
        rejected.unlink()
        self.drive_complete()
        queue_done = archive_progress(self.root, NOW)["queue"]
        self.assertEqual(queue_done["pending_count"], 0)
        self.assertEqual(queue_done["rejected_count"], 0)

    def test_queue_ignores_holdout_partial_and_nonlane_files(self):
        self.raw.unlink()
        (self.root / "private").mkdir()
        (self.root / "quarantine").mkdir()
        for directory, name in (("crypto", CAPTURE + ".partial"), ("crypto", CAPTURE.replace("w58", "w43")),
                                ("rwa", CAPTURE), ("private", CAPTURE), ("quarantine", CAPTURE), ("", CAPTURE)):
            path = self.root / directory / name
            path.write_bytes(b"synthetic")
            os.utime(path, (NOW - 5_000, NOW - 5_000))
        self.assertEqual(archive_progress(self.root, NOW)["queue"]["pending_count"], 0)

    def test_completed_backup_clears_stale_shipping_but_keeps_reclaim_progress(self):
        self.drive_complete()
        for phase in ("seal", "upload", "readback"):
            with self.subTest(phase=phase):
                self.receipt("root", phase=phase, last=NOW - 1_000)
                self.assertEqual(archive_progress(self.root, NOW)["active"], [])
        self.receipt("root", phase="seal", artifact="archive", last=NOW - 1_000)
        alert_keys = [a["key"] for a in self.evaluate()]
        self.assertIn(f"flywheel_stalled_root_seal_{CAPTURE}", alert_keys)

    def test_incomplete_queue_observation_holds_a_previously_raised_warning(self):
        key = "flywheel_queue_unassigned"
        os.utime(self.raw, (NOW - 1_200, NOW - 1_200))
        notifier = Alerter(clock=lambda: NOW)
        self.assertIn(key, [a["key"] for a in notifier.update(self.evaluate())])
        self.assertIn(key, [a["key"] for a in notifier.update(evaluate({}, {}, NOW * 1000))])
        self.raw.unlink()
        self.lane.rmdir()
        self.assertIn(key, [a["key"] for a in notifier.update(self.evaluate())])
        self.lane.mkdir()
        self.assertNotIn(key, [a["key"] for a in notifier.update(self.evaluate())])

    def test_invalid_observation_does_not_clear_alert_but_idle_does(self):
        self.receipt("crypto", phase="upload", last=NOW - 901)
        notifier = Alerter(clock=lambda: NOW)
        key = f"flywheel_stalled_crypto_upload_{CAPTURE}"
        self.assertIn(key, [a["key"] for a in notifier.update(self.evaluate())])
        for missing in ({}, {"flywheel": {}}, {"flywheel": {"progress": None}}, {"flywheel": {"progress": {}}}):
            self.assertIn(key, [a["key"] for a in notifier.update(evaluate(missing, {}, NOW * 1000))])
        (self.lane / ".flywheel_progress.json").write_text("{")
        self.assertIn(key, [a["key"] for a in notifier.update(self.evaluate())])
        self.receipt("crypto", phase="idle", last=NOW - 1)
        self.assertNotIn(key, [a["key"] for a in notifier.update(self.evaluate())])

    def test_retired_capture_clears_stale_progress(self):
        self.receipt("crypto", phase="readback", last=NOW - 950)
        (self.lane / CAPTURE).unlink()
        self.assertEqual(archive_progress(self.root, NOW)["active"], [])

    def test_symlinked_lane_is_unavailable(self):
        self.receipt("crypto", phase="seal", last=NOW - 1_000)
        moved = self.root / "moved"
        self.lane.rename(moved)
        self.lane.symlink_to(moved, target_is_directory=True)
        progress = archive_progress(self.root, NOW)
        self.assertIn("crypto", progress["unavailable"])
        self.assertEqual(progress["active"], [])

    def test_seal_failed_and_quarantine_alerts_and_hold_semantics(self):
        raw_stat = self.raw.stat()
        rejected = self.raw.with_name(CAPTURE + ".seal_failed.json")
        rejected.write_text(json.dumps({
            "capture": CAPTURE,
            "capture_bytes": raw_stat.st_size,
            "capture_mtime_ns": raw_stat.st_mtime_ns,
            "reason": "ValueError",
        }))
        notifier = Alerter(clock=lambda: NOW)
        alerts_raised = notifier.update(self.evaluate())
        self.assertIn("flywheel_seal_failed", [a["key"] for a in alerts_raised])
        seal_alert = next(a for a in alerts_raised if a["key"] == "flywheel_seal_failed")
        self.assertIn("ValueError", seal_alert["message"])

        # Missing/unavailable progress keeps the alert held instead of flapping.
        held = notifier.update(evaluate({}, {}, NOW * 1000))
        self.assertIn("flywheel_seal_failed", [a["key"] for a in held])

        rejected.unlink()
        self.assertNotIn("flywheel_seal_failed", [a["key"] for a in notifier.update(self.evaluate())])

        qdir = self.root / "quarantine"
        qdir.mkdir()
        qfile = qdir / (CAPTURE + ".partial")
        qfile.write_bytes(b"q" * 16)
        small_progress = archive_progress(self.root, NOW)
        self.assertEqual(small_progress["quarantine"], {"file_count": 1, "total_bytes": 16, "unavailable": False})
        self.assertNotIn("capture_quarantine_large", [a["key"] for a in self.evaluate()])

        fake_large = {
            **small_progress,
            "quarantine": {"file_count": 2, "total_bytes": 16 * GIB, "unavailable": False},
        }
        status_large = {
            "disk": {"path": str(self.root), "free_gib": 50.0, "free_bytes": 50 * GIB},
            "flywheel": {"capture_dir": str(self.root), "upload_failure_count": 0, "backoff_active": False,
                         "progress": fake_large},
        }
        large_alerts = evaluate(status_large, {}, NOW * 1000)
        self.assertIn("capture_quarantine_large", [a["key"] for a in large_alerts])

        target_q = self.root / "quarantine_real"
        target_q.mkdir()
        qfile.unlink()
        qdir.rmdir()
        qdir.symlink_to(target_q, target_is_directory=True)
        sym_progress = archive_progress(self.root, NOW)
        self.assertTrue(sym_progress["quarantine"]["unavailable"])

        # Missing root (e.g. unmounted CAPTURE_DIR) marks quarantine unavailable and holds large-quarantine alert.
        missing_root = self.root / "unmounted"
        q_alerter = Alerter(clock=lambda: NOW)
        self.assertIn("capture_quarantine_large", [a["key"] for a in q_alerter.update(large_alerts)])
        missing_progress = archive_progress(missing_root, NOW)
        self.assertTrue(missing_progress["quarantine"]["unavailable"])
        held_missing = q_alerter.update(evaluate(
            {"flywheel": {"capture_dir": str(self.root), "progress": missing_progress}},
            {},
            NOW * 1000,
        ))
        self.assertIn("capture_quarantine_large", [a["key"] for a in held_missing])

    def test_missing_progress_file_in_valid_lane_dir_is_idle_not_unavailable(self):
        # Valid non-symlink root and lane dirs with no `.flywheel_progress.json` yet are idle.
        progress = archive_progress(self.root, NOW)
        self.assertEqual(progress["unavailable"], [])
        self.assertEqual(progress["active"], [])

        # Missing lane directory still reports unavailable.
        (self.root / "bulk").rmdir()
        missing_lane = archive_progress(self.root, NOW)
        self.assertEqual(missing_lane["unavailable"], ["bulk"])
