"""No signals. A pipe, synthetic return markers and an inert child exercise the clock."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import contextmanager
from pathlib import Path
from typing import TypedDict
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_timing as timing


class DispatchArgs(TypedDict):
    output: Path
    pid: int
    invocation: str
    signal_name: str


class SenderTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.dest = Path(work.name).resolve() / "sample.timing.json"
        self.identity = ("a" * 64, "b" * 64, 12, 0)
        self.kw = DispatchArgs(output=self.dest, pid=987654, invocation="c" * 32, signal_name="SIGTERM")

    @contextmanager
    def fake(self, *, changed=False, finished=False):
        r, w = os.pipe()
        try:
            if finished:
                os.write(w, b"1")
            identities = [self.identity, self.identity if not changed else ("d" * 64, "e" * 64, 13, 0)]
            with (
                patch.object(os, "pidfd_open", create=True, side_effect=lambda *_: os.dup(r)),
                patch.object(timing, "_identity", side_effect=identities),
                patch.object(timing.time, "monotonic_ns", side_effect=[1_000, 2_000, 3_000]),
                timing.dispatch_interval(**self.kw) as returned,
            ):
                yield returned
        finally:
            os.close(r)
            os.close(w)

    def test_only_success_is_private_exclusive_and_redacted(self):
        with self.fake() as returned:
            returned()
        data = self.dest.read_text()
        stamp = json.loads(data)
        self.assertEqual((stamp["before_ns"], stamp["after_ns"]), (1000, 2000))
        self.assertTrue(stamp["delivered"])
        self.assertNotIn(self.kw["invocation"], data)
        self.assertNotIn(str(self.kw["pid"]), data)
        self.assertEqual(self.dest.stat().st_mode & 0o777, 0o600)
        with self.assertRaises(FileExistsError), self.fake():
            self.fail("exclusive output required")
        self.assertEqual(self.dest.read_text(), data)

    def test_no_success_record_for_missing_double_failed_or_stale_marker(self):
        for mode in ("missing", "double", "failed", "changed", "finished"):
            with self.subTest(mode=mode):
                with self.assertRaises(ValueError), self.fake(
                    changed=mode == "changed", finished=mode == "finished"
                ) as returned:
                    if mode == "finished":
                        self.fail("already exited")
                    if mode != "missing":
                        returned()
                    if mode == "double":
                        returned()
                    if mode == "failed":
                        raise ValueError("synthetic failure")
                self.assertEqual(self.dest.read_bytes(), b"")
                self.dest.unlink()

    def test_post_signal_deactivating_or_fast_exit_succeeds_while_restart_is_rejected(self):
        base = dict(
            InvocationID=self.kw["invocation"],
            MainPID=str(self.kw["pid"]),
            ExecMainPID=str(self.kw["pid"]),
            ActiveState="active",
            SubState="running",
            Restart="no",
            ExecMainStartTimestampMonotonic="50",
            NRestarts="0",
        )
        # 1) systemctl stop immediately transitions to ActiveState=deactivating, and a fast
        #    stop can exit (pidfd readable + ActiveState=inactive + MainPID=0 + cleared InvocationID).
        for after_state, exited in (
            (dict(base, ActiveState="deactivating", SubState="stop-sigterm"), False),
            (dict(base, InvocationID="", MainPID="0", ActiveState="inactive", SubState="dead"), True),
        ):
            with self.subTest(state=after_state["ActiveState"], exited=exited):
                r, w = os.pipe()
                try:
                    states = iter([base, after_state])
                    ticks = iter([42, timing.meter.ProcessExited("exited") if exited else 42])

                    def fake_ticks(_pid, _ticks=ticks):
                        nxt = next(_ticks)
                        if isinstance(nxt, BaseException):
                            raise nxt
                        return nxt

                    with (
                        patch.object(os, "pidfd_open", create=True, side_effect=lambda *_, _r=r: os.dup(_r)),
                        patch.object(os.path, "samefile", return_value=True),
                        patch.object(timing.meter, "_boot_domain", return_value="a" * 64),
                        patch.object(timing.meter, "_runner_state", side_effect=lambda _s=states: next(_s)),
                        patch.object(timing.meter, "_start_ticks", side_effect=fake_ticks),
                        patch.object(timing.time, "monotonic_ns", side_effect=[1_000, 2_000]),
                        timing.dispatch_interval(**self.kw) as returned,
                    ):
                        if exited:
                            os.write(w, b"1")
                        returned()
                    stamp = json.loads(self.dest.read_text())
                    self.assertEqual((stamp["before_ns"], stamp["after_ns"]), (1_000, 2_000))
                    self.assertTrue(stamp["delivered"])
                finally:
                    os.close(r)
                    os.close(w)
                    if self.dest.exists():
                        self.dest.unlink()

        # 2) Replaced process (ExecMainStartTimestampMonotonic changed) is still rejected!
        r, w = os.pipe()
        try:
            states = iter([base, dict(base, ActiveState="inactive", MainPID="0", ExecMainStartTimestampMonotonic="99")])
            with (
                self.assertRaises(ValueError),
                patch.object(os, "pidfd_open", create=True, side_effect=lambda *_: os.dup(r)),
                patch.object(os.path, "samefile", return_value=True),
                patch.object(timing.meter, "_boot_domain", return_value="a" * 64),
                patch.object(timing.meter, "_runner_state", side_effect=lambda: next(states)),
                patch.object(timing.meter, "_start_ticks", side_effect=[42, timing.meter.ProcessExited("exited")]),
                patch.object(timing.time, "monotonic_ns", side_effect=[1_000, 2_000]),
                timing.dispatch_interval(**self.kw) as returned,
            ):
                os.write(w, b"1")
                returned()
            self.assertEqual(self.dest.read_bytes(), b"")
        finally:
            os.close(r)
            os.close(w)
            if self.dest.exists():
                self.dest.unlink()

    def test_natural_drain_is_never_a_capacity_stop(self):
        self.kw["signal_name"] = "SIGUSR1"
        with self.assertRaises(ValueError), self.fake():
            self.fail("unexpected entry")
        self.assertFalse(self.dest.exists())

    @unittest.skipUnless(sys.platform == "linux", "Linux pidfd and clock namespaces")
    def test_real_pidfd_and_clock_no_signal(self):
        real_samefile = os.path.samefile

        def samefile_for_unprivileged_ci(a, b):
            try:
                return real_samefile(a, b)
            except PermissionError:
                if "/proc/1/ns/time" in (str(a), str(b)):
                    return True
                raise

        command = [sys.executable, "-I", "-B", "-S", "-c", "import sys; sys.stdin.buffer.read()"]
        with subprocess.Popen(command, stdin=subprocess.PIPE) as child:
            try:
                self.kw["pid"] = child.pid
                state = dict(InvocationID=self.kw["invocation"], MainPID=str(child.pid), ExecMainPID=str(child.pid),
                             ActiveState="active", SubState="running", Restart="no",
                             ExecMainStartTimestampMonotonic="50", NRestarts="0")
                with (
                    patch.object(os.path, "samefile", side_effect=samefile_for_unprivileged_ci),
                    patch.object(timing.meter, "_runner_state", return_value=state),
                    timing.dispatch_interval(**self.kw) as returned,
                ):
                    returned()
                sample = json.loads(self.dest.read_bytes())
                self.assertGreaterEqual(sample["after_ns"], sample["before_ns"])
                self.assertIsNone(child.poll())
            finally:
                child.communicate(input=b"done")
