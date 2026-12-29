"""Offline pipe and restart controls. No SSH, account or service access."""

import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
import pair_basis_watch_stream as stream


def row(**changes):
    record = dict(at=int(time.time()), state="observed", reasons=[], orders_verified=False,
                  live_authorized=False, fresh=7, oldest_s=15, exposed=[], throttled=[],
                  position_changes=[], alert_count=0, critical=0, webhook_configured=False,
                  heartbeat_enabled=False)
    return {**record, **changes}


def decode(**changes):
    return stream.decode(json.dumps(row(**changes)).encode(), time.time())


class StreamTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        self.stop = self.folder / "STOP_STREAM"

    def test_sensitive_extra_fields_and_unknown_labels_never_leave_the_decoder(self):
        for change in (dict(description="do not export"), dict(exposed=["unlisted"]),
                       dict(reasons=["unexpected"]), dict(live_authorized=True),
                       dict(orders_verified=True), dict(critical=True), dict(at=1),
                       dict(alert_count=1), dict(fresh=6)):
            with self.assertRaises(ValueError):
                decode(**change)

    def test_critical_seen_during_partial_observation(self):
        x = decode(fresh=0, oldest_s=None, critical=1, alert_count=1, state="attention",
                   reasons=["monitor_unavailable", "critical", "service_coverage_change"])
        self.assertEqual(x["critical"], 1)

    def test_partial_line_has_finite_deadline(self):
        read, write = os.pipe()
        try:
            os.write(write, b'{"at":')
            with self.assertRaises(TimeoutError):
                next(stream.receive(read, self.stop, timeout=0.02))
        finally:
            os.close(read)
            os.close(write)

    def test_backpressure_on_upload_is_bounded(self):
        read, write = os.pipe()
        try:
            with self.assertRaises(TimeoutError):
                stream.send_script(write, b'x' * 1_000_000, self.stop, timeout=0.03)
        finally:
            os.close(read)
            os.close(write)

    def test_buffered_lines_then_eof(self):
        read, write = os.pipe()
        try:
            stream.send_script(write, (json.dumps(row()).encode() + b'\n') * 2, self.stop)
            os.close(write)
            lines = stream.receive(read, self.stop)
            self.assertEqual([next(lines)["fresh"] for _ in range(2)], [7, 7])
            with self.assertRaises(EOFError):
                next(lines)
        finally:
            os.close(read)

    def test_mirror_takeover_restart_sequence_and_gap(self):
        mirror = self.folder / "mirror"
        first = stream.Recorder(self.folder, mirror)
        first.record(row(at=100))
        self.assertFalse(mirror.exists())
        (self.folder / "PUBLISH").touch()
        new = stream.Recorder(self.folder, mirror)
        new.record(row(at=300))
        second = json.loads(mirror.read_bytes())
        self.assertEqual(second["sample_index"], 2)
        self.assertEqual(second["reasons"], ["observer_gap", "observer_reconnected"])
        self.assertEqual(second["state"], "attention")
        new.record(row(at=299))
        self.assertIn("observer_clock_regression", json.loads(mirror.read_bytes())["reasons"])

    def test_failed_transport_never_republishes_a_clean_snapshot(self):
        sink = stream.Recorder(self.folder)
        sink.record(row())
        sink.unavailable()
        bad = json.loads(sink.latest.read_bytes())
        self.assertEqual((bad["state"], bad["reasons"]), ("unknown", ["iap_gap"]))
        sink.record(row())
        self.assertEqual(json.loads(sink.latest.read_bytes())["reasons"], ["observer_reconnected"])

    def test_hash_mismatch_does_not_launch(self):
        (self.folder / "stream-frozen.py").write_bytes(b"unverified")
        with patch.object(stream.subprocess, "Popen") as popen:
            with self.assertRaises(ValueError):
                stream.observe(self.folder, None, ["--tunnel-through-iap"], "test", "0" * 64)
            popen.assert_not_called()


if __name__ == "__main__":
    unittest.main()
