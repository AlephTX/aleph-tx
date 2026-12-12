import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts import local_strategy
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

    def test_unsupported_lighter_launcher_refuses_before_starting_a_feeder(self):
        makefile = Path(__file__).resolve().parents[1] / "Makefile"
        # An empty directory has no profiles, feeder, binaries or shared state.
        result = subprocess.run(
            ["make", "-f", str(makefile), "lighter-up", "STRATEGY=arcus_lighter_basis"],
            cwd=self.pid_dir, capture_output=True, text=True, check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("supports lighter_inventory_mm only", result.stderr)
        self.assertEqual(list(self.pid_dir.iterdir()), [])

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
        started = time.asctime(time.gmtime(time.time() - 5))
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
        started = time.asctime(time.gmtime(self.strategy.stat().st_mtime + 5))
        with (
            patch.object(stop, "process_identity", return_value=("sleep", started)),
            patch.object(stop.os, "kill") as send,
            self.assertRaisesRegex(ValueError, "reused"),
        ):
            self.stop()
        send.assert_not_called()

    def test_cleanup_reclaims_only_a_provably_superseded_pid(self):
        self.strategy.write_text("2345")
        written = self.strategy.stat().st_mtime
        with patch.object(stop.os, "kill") as send:
            for offset, should_exist in [(-5, True), (5, False)]:
                started = time.asctime(time.gmtime(written + offset))
                with patch.object(local_strategy, "process_identity", return_value=("sleep", started)):
                    local_strategy.manage_record(self.strategy, [])
                self.assertEqual(self.strategy.exists(), should_exist)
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

    def test_duplicate_foreground_launch_and_cleanup_preserve_the_original_pid(self):
        args = [sys.executable, "-m", "scripts.local_strategy", str(self.strategy), "/bin/sleep", "20"]
        with subprocess.Popen(args) as first:
            try:
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    identity = stop.process_identity(first.pid)
                    if self.strategy.exists() and identity and identity[0] == "sleep":
                        break
                    time.sleep(0.02)
                self.assertEqual(self.strategy.read_text().strip(), str(first.pid))
                second = subprocess.run(args, capture_output=True, text=True, timeout=3)
                self.assertNotEqual(second.returncode, 0)
                self.assertIn("already owns", second.stderr)
                local_strategy.manage_record(self.strategy, [])
                self.assertEqual(self.strategy.read_text().strip(), str(first.pid))
                self.stop()
                self.assertEqual(first.wait(timeout=2), -signal.SIGINT)
                local_strategy.manage_record(self.strategy, [])
                self.assertFalse(self.strategy.exists())
            finally:
                if first.poll() is None:
                    first.kill()

    def test_wrong_launch_stamp_rejects_even_a_matching_executable(self):
        self.strategy.write_text("2345")
        self.strategy.with_suffix(".owner").write_text("2345\nprevious start\n")
        with patch.object(stop, "process_identity", return_value=("sleep", "new start")):
            with self.assertRaisesRegex(ValueError, "no longer matches"):
                stop.LocalProcess.from_record(self.strategy, "sleep")

    def test_failed_exec_releases_registration_and_allows_retry(self):
        for _ in range(2):
            with self.assertRaises(FileNotFoundError):
                local_strategy.manage_record(self.strategy, [str(self.pid_dir / "missing-executable")])
            self.assertFalse(self.strategy.exists())
            self.assertEqual(self.strategy.with_suffix(".owner").read_text(), "")

    def test_owner_stamp_is_cleared_when_stopped_process_record_is_removed(self):
        with subprocess.Popen(["/bin/sleep", "15"]) as child:
            try:
                identity = stop.process_identity(child.pid)
                if identity is None:
                    self.fail("expected a running synthetic child")
                self.strategy.write_text(str(child.pid))
                self.strategy.with_suffix(".owner").write_text(f"{child.pid}\n{identity[1]}\n")
                self.stop()
                self.assertEqual(child.wait(timeout=2), -signal.SIGINT)
                self.assertFalse(self.strategy.exists())
                self.assertEqual(self.strategy.with_suffix(".owner").read_text(), "")
            finally:
                if child.poll() is None:
                    child.kill()

    def test_signal_targets_pinned_process_descriptor_when_supported(self):
        proc = stop.LocalProcess(self.strategy, 2345, ("sleep", "start"))
        with (
            patch.object(stop.os, "pidfd_open", create=True, return_value=77) as pin,
            patch.object(stop.signal, "pidfd_send_signal", create=True) as send,
            patch.object(stop.os, "close") as close,
            patch.object(stop.os, "kill") as numeric,
            patch.object(stop, "process_identity", side_effect=[("sleep", "start"), None]),
        ):
            self.assertTrue(proc.signal_and_wait(signal.SIGINT, 1))
        pin.assert_called_once_with(2345)
        send.assert_called_once_with(77, signal.SIGINT)
        close.assert_called_once_with(77)
        numeric.assert_not_called()

    def test_exit_wait_tolerates_command_changes_and_leaves_a_reused_pid_alone(self):
        proc = stop.LocalProcess(self.strategy, 2345, ("sleep", "start"))
        observations = [proc.identity, ("(sleep)", "start"), ("sleep", "later")]
        with (
            patch.object(stop.os, "pidfd_open", None, create=True),
            patch.object(stop.os, "kill") as send,
            patch.object(stop, "process_identity", side_effect=observations),
            patch.object(stop.time, "sleep") as wait,
        ):
            self.assertTrue(proc.signal_and_wait(signal.SIGINT, 3))
        send.assert_called_once_with(proc.pid, signal.SIGINT)
        wait.assert_called_once()
