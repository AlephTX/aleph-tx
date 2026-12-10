import signal
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts import stop_local_exchange as stop


class LocalStopTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.pid_dir = Path(temp.name)
        self.strategy = self.pid_dir / "lighter-sleep.pid"
        self.feeder = self.pid_dir / "feeder-lighter.pid"

    def stop(self):
        stop.stop_local_exchange(self.pid_dir, "lighter", Path("feeder-app"))

    def test_missing_strategy_leaves_feeder_untouched(self):
        self.feeder.write_text("2345")
        with patch.object(stop.os, "kill") as send, self.assertRaisesRegex(ValueError, "Strategy PID"):
            self.stop()
        send.assert_not_called()
        self.assertTrue(self.feeder.exists())

    def test_invalid_or_foreign_pid_never_receives_a_signal(self):
        for raw in ("0", "-1", "+2", "", "1", "2312"):
            with self.subTest(raw=raw):
                self.strategy.write_text(raw)
                with (
                    patch.object(stop, "process_identity", return_value=("another-app", "start")),
                    patch.object(stop.os, "kill") as send,
                    self.assertRaises(ValueError),
                ):
                    self.stop()
                send.assert_not_called()
                self.assertTrue(self.strategy.exists())

    def test_strategy_timeout_preserves_feeder_and_records(self):
        self.strategy.write_text("2345")
        self.feeder.write_text("2346")
        started = time.ctime(time.time() - 5)
        with (
            patch.object(stop, "process_identity", side_effect=[("sleep", started), ("feeder-app", started)]),
            patch.object(stop.LocalProcess, "signal_and_wait", autospec=True, return_value=False) as send,
            self.assertRaisesRegex(RuntimeError, "Feeder left running"),
        ):
            self.stop()
        self.assertEqual(send.call_args.args[1:], (signal.SIGINT, 30))
        self.assertEqual(send.call_count, 1)
        self.assertTrue(self.strategy.exists())
        self.assertTrue(self.feeder.exists())

    def test_reused_pid_of_the_same_executable_is_rejected(self):
        self.strategy.write_text("2345")
        started = time.ctime(self.strategy.stat().st_mtime + 5)
        with (
            patch.object(stop, "process_identity", return_value=("sleep", started)),
            patch.object(stop.os, "kill") as send,
            self.assertRaisesRegex(ValueError, "reused"),
        ):
            self.stop()
        send.assert_not_called()

    def test_real_local_child_exits_before_record_is_removed(self):
        with subprocess.Popen(["/bin/sleep", "15"]) as child:
            try:
                self.strategy.write_text(str(child.pid))
                self.stop()
                self.assertEqual(child.wait(timeout=2), -signal.SIGINT)
                self.assertFalse(self.strategy.exists())
            finally:
                if child.poll() is None:
                    child.kill()
