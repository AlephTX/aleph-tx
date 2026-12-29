"""Synthetic datagrams only. No process discovery, real sockets or production records."""

import copy
import hashlib
import io
import json
import os
import socket
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_collector as collector
import pair_basis_egress as wire
from pair_basis_e4_reaudit import reaudit
from test_pair_basis_e4_reaudit import bundle

START = 500_000_000_000
END = START + wire.WINDOW
PATH = Path("/synthetic/meter.sock")
NAMES = {("/synthetic", i): name for i, name in enumerate(collector.UNITS, 101)}
INVOCATION = "c" * 32
ROSTER = {label: (cg, pid, INVOCATION) for (cg, pid), label in NAMES.items()}
RUNNING = dict(InvocationID=INVOCATION, ActiveState="active", SubState="running", MainPID="101",
               ExecMainPID="101", ExecMainStartTimestampMonotonic="12345", NRestarts="0", Restart="no")
ATTEMPT = wire.FRAME.pack(b"AE41", 1, START + 3, 2, 1)


class CollectorTests(unittest.TestCase):
    def setUp(self):
        for field, value in (("_boot_domain", "a" * 64), ("_start_ticks", 42), ("_runner_state", RUNNING),
                             ("_proc_env_value", (True, str(PATH)))):
            mock = patch.object(collector, field, return_value=value)
            mock.start()
            self.addCleanup(mock.stop)

    def _finish(self, r, at, **changes):
        def ticks(pid):
            if pid == 101:
                raise FileNotFoundError
            return 42

        state = dict(RUNNING, ActiveState="inactive", SubState="dead", MainPID="0", Result="success",
                     ExecMainCode="1", ExecMainStatus="0", ExecMainExitTimestampMonotonic=str(at // 1000))
        state.update(changes)
        with patch.object(collector, "_start_ticks", side_effect=ticks), patch.object(
            collector, "_runner_state", return_value=state
        ):
            return r.check(at, PATH, INVOCATION)

    def test_all_five_windows_round_trip_with_separately_supplied_proofs(self):
        data = bundle()
        extra = list(range(2, len(NAMES)))
        data["capture"]["sources"].extend(extra)
        for case, trial in data["capture"]["trials"].items():
            initial = data["windows"][case]
            start, finish = initial["start_ns"], initial["end_ns"]
            r = collector.Recorder(NAMES, start)
            self.assertTrue(r.check(start, PATH, INVOCATION))
            pids = {r.source_map[label]: pid for pid, label in r.labels.items()}
            for event in initial["frames"]:
                r.accept(pids[event["source"]], bytes.fromhex(event["frame_hex"]), event["received_ns"])
            self.assertTrue(self._finish(r, finish))
            archive = json.loads(json.dumps(r.archive(finish)))
            self.assertNotIn("faults", archive["window"])
            self.assertNotIn("origin", archive)
            self.assertFalse(archive["live_authorized"])
            self.assertEqual(archive["window"]["errors"], len(NAMES))
            self.assertEqual(archive["window"]["frames"], initial["frames"])
            for src in extra:
                trial["streams"].append(dict(source=src, start_ns=start, end_ns=finish, count=0, events=[]))
                trial["lifecycle_proofs"][str(src)] = dict(
                    producer_epoch=1, start_seq=1, end_seq=0, idle_confirmed=True, clean_exit_verified=True
                )
            audited = collector.reaudit_window(
                archive, faults=initial["faults"], lifecycle_proofs=trial["lifecycle_proofs"]
            )
            self.assertEqual(audited["errors"], 0)
            data["windows"][case] = audited
        result = reaudit(data)
        self.assertEqual(result["status"], "EXERCISE_ONLY")
        self.assertEqual(set(result["consistent_cases"]), set(data["windows"]))
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])

    def test_silence_prefix_and_tail_cannot_be_inferred_from_source_list(self):
        r = collector.Recorder(NAMES, START)
        r.check(START, PATH, INVOCATION)
        r.accept(101, ATTEMPT, START + 9)
        self._finish(r, END)
        archive = r.archive(END)
        self.assertEqual(archive["window"]["frames"][0]["received_ns"], START + 9)
        proofs = {s: dict(producer_epoch=1, start_seq=1, end_seq=int(s == 0), idle_confirmed=s != 0,
                          clean_exit_verified=True) for s in r.source_map.values()}
        for change in (
            lambda a, p: p.clear(),
            lambda a, p: p.update({"0": p[0]}),
            lambda a, p: p[0].update(start_seq=5),
            lambda a, p: p[0].update(end_seq=2),
            lambda a, p: p[0].update(clean_exit_verified=False),
            lambda a, p: p[1].update(idle_confirmed=False),
            lambda a, p: a["window"]["frames"].pop(),
            lambda a, p: a["window"].update(errors=0),
            lambda a, p: a["diagnostics"].update(identity_checks=1),
        ):
            a, p = copy.deepcopy(archive), copy.deepcopy(proofs)
            change(a, p)
            with self.assertRaises(ValueError):
                collector.reaudit_window(a, faults=[], lifecycle_proofs=p)
        r.errors["roster_change"] += 1
        self.assertEqual(collector.reaudit_window(r.archive(END), faults=[], lifecycle_proofs=proofs)["errors"], 1)

    def test_credentials_truncation_kernel_drops_and_original_receive_clock(self):
        r = collector.Recorder(NAMES, START)
        r.overflow_requested = True
        listener = Mock()
        credential = (socket.SOL_SOCKET, 902, wire.CRED.pack(101, 501, 502))
        overflow = (socket.SOL_SOCKET, 903, wire.RXQ.pack(4))
        with (
            patch.object(socket, "SCM_CREDENTIALS", 902, create=True),
            patch.object(socket, "SO_RXQ_OVFL", 903, create=True),
            patch.object(wire.time, "monotonic_ns", return_value=START + 99),
        ):
            for controls, flags in (([], 0), ([credential] * 2, 0), ([credential], socket.MSG_CTRUNC),
                                    ([credential], socket.MSG_TRUNC), ([credential, overflow], 0)):
                listener.recvmsg.return_value = ATTEMPT, controls, flags, None
                wire.receive(listener, r)
        self.assertEqual(r.errors["missing_credentials_or_truncated"], 4)
        self.assertEqual(r.kernel_drops, 4)
        self.assertEqual(r.errors["kernel_drop"], 1)
        self.assertEqual(r.frames, [dict(source=0, frame_hex=ATTEMPT.hex(), received_ns=START + 99)])

    def test_per_source_loss_clock_and_bounded_retention(self):
        r = collector.Recorder(NAMES, START, capacity=2)
        r.check(START, PATH, INVOCATION)
        r.accept(101, b"x" * wire.FRAME.size, START)
        r.accept(999, ATTEMPT, START)
        r.accept(101, wire.FRAME.pack(b"AE41", 4, START, 8, 0), START)
        r.accept(101, wire.FRAME.pack(b"AE41", 6, START, 2, 1), START + 4)
        r.accept(101, ATTEMPT, START + 3)
        r.accept(101, wire.FRAME.pack(b"AE41", 7, START, 2, 1), START + 5)
        self._finish(r, END)
        archive = r.archive(END)
        self.assertEqual(len(r.frames), 2)
        self.assertEqual(archive["diagnostics"]["sources"][0]["missing_sequences"], 4)
        for key in ("invalid_frame", "unattributed_or_truncated", "missing_prefix", "sequence_gap_or_reordering",
                    "collector_clock", "overflow", "missing_history_receipt"):
            self.assertEqual(archive["diagnostics"]["errors"][key], 1)
        self.assertIsNone(archive["diagnostics"]["kernel_drops"])

    def test_restart_clock_domain_and_socket_drift(self):
        r = collector.Recorder(NAMES, START)
        r.check(START, PATH, INVOCATION)
        with patch.object(collector, "_start_ticks", side_effect=lambda pid: 9 if pid == 101 else 42):
            self.assertFalse(r.check(START + 1, PATH, INVOCATION))
        self.assertEqual(r.unstable, {0})
        with patch.object(collector, "_boot_domain", return_value="b" * 64):
            self.assertFalse(r.check(START + 2, PATH, INVOCATION))
        self.assertEqual(r.errors["clock_domain_changed"], 1)
        wrong = collector.Recorder(NAMES, START)
        wrong.check(START, Path("/other"), INVOCATION)
        self.assertEqual(wrong.errors["socket_config_unverified"], len(NAMES))

    def test_only_same_invocation_successful_exit_is_eligible(self):
        r = collector.Recorder(NAMES, START)
        self.assertTrue(r.check(START, PATH, INVOCATION))
        raw = ("a" * 64 + ":101:42").encode("ascii")
        expected = hashlib.sha256(raw).hexdigest()
        self.assertEqual(r.archive(END)["diagnostics"]["runner_epoch_digest"], expected)
        self.assertIn("runner_exit_unverified", r.archive(END)["diagnostics"]["errors"])
        for field, bad in (
            ("InvocationID", "d" * 32), ("ExecMainPID", "102"), ("ExecMainStartTimestampMonotonic", "12346"),
            ("NRestarts", "1"), ("Restart", "always"), ("Result", "signal"), ("MainPID", "112"),
            ("ExecMainCode", "2"), ("ExecMainStatus", "3"), ("ExecMainExitTimestampMonotonic", "0"),
        ):
            with self.subTest(field=field):
                candidate = copy.deepcopy(r)
                self.assertFalse(self._finish(candidate, END, **{field: bad}))
                self.assertIn("runner_exit_unverified", candidate.archive(END)["diagnostics"]["errors"])
        self.assertTrue(self._finish(r, END))
        self.assertEqual(r.archive(END)["diagnostics"]["runner_exit_ns"], END)
        self.assertFalse(r.check(END + 1, PATH, INVOCATION))  # Reappeared under the same PID.
        self.assertIn(0, r.unstable)

    def test_bounded_drain_revalidates_other_members_and_does_not_relax_plain_collect(self):
        external = {label: v for label, v in ROSTER.items() if label != collector.UNITS[0]}
        after = {k: v for k, v in NAMES.items() if v != collector.UNITS[0]}
        path = Mock()
        path.is_absolute.return_value = True
        path.parent.resolve.return_value = path.parent
        path.parent.stat.return_value = Mock(st_uid=os.geteuid(), st_mode=0o750, st_gid=123)
        path.lstat.return_value = Mock(st_mode=stat.S_IFSOCK, st_gid=123, st_ino=42)
        for mode in ("verified_exit", "external_restart", "default", "with_boundary"):
            call = Mock(side_effect=["active", "exited", "exited"])
            final = dict(external)
            if mode == "external_restart":
                final[collector.UNITS[1]] = ("/synthetic", 999, "e" * 32)
            drain = (3 if mode == "with_boundary" else 1) * 10**9
            clocks = [START, START, END, END + drain, END + drain]
            with (
                self.subTest(mode=mode),
                patch.object(wire, "inventory", side_effect=[ROSTER, external, final]),
                patch.object(wire, "members", side_effect=lambda roster: NAMES if roster == ROSTER else after),
                patch.object(wire, "_record_spread_funding_errors"),
                patch.object(wire.time, "monotonic_ns", side_effect=clocks),
                patch.object(socket, "socket"),
                patch.object(socket, "SO_PASSCRED", 900, create=True),
                patch.object(wire, "receive", side_effect=TimeoutError),
                patch.object(wire.select, "select", side_effect=lambda readers, *_: (readers, (), ())),
            ):
                if mode == "default":
                    obs, _ = wire.collect(path, 60)
                elif mode == "with_boundary":
                    side, read = Mock(), Mock()
                    obs, at = wire.collect(path, 320, checkpoint=call, auxiliary=(side, read))
                    self.assertEqual(at, END + drain)
                    self.assertEqual(read.call_count, 2)
                    read.assert_called_with(side)
                else:
                    obs, at = wire.collect(path, 320, checkpoint=call)
                    self.assertEqual(at, END + 10**9)
                self.assertEqual(obs.errors["roster_change"], int(mode in ("external_restart", "default")))

    def test_private_output_interrupt_and_redacted_progress(self):
        with tempfile.TemporaryDirectory() as td:
            parent = Path(td).resolve()
            path, output = parent / "socket", parent / "private.json"

            def interrupted(path, seconds, *, observer, checkpoint):
                r = observer(NAMES, START)
                checkpoint(START, ROSTER)
                r.accept(101, ATTEMPT, START + 9)
                checkpoint(END, ROSTER)
                raise ValueError("sensitive runtime error")

            args = ["collector", "--socket", str(path), "--output", str(output), "--seconds", "60",
                    "--progress-seconds", "5"]
            out, err = io.StringIO(), io.StringIO()
            with (
                patch.object(sys, "argv", args),
                patch.object(wire, "collect", side_effect=interrupted),
                patch.object(collector.time, "monotonic_ns", return_value=END),
                redirect_stdout(out), redirect_stderr(err),
            ):
                collector.main()
            self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
            stored = json.loads(output.read_bytes())
            self.assertEqual(stored["diagnostics"]["errors"]["collection_interrupted"], 1)
            self.assertEqual(stored["window"]["frames"][0]["frame_hex"], ATTEMPT.hex())
            self.assertEqual(len(err.getvalue().splitlines()), 2)
            self.assertEqual(json.loads(out.getvalue())["status"], "INCOMPLETE_EVIDENCE")
            for secret in ("sensitive", str(path), str(output), ATTEMPT.hex(), "frame_hex", "received_ns", "aleph"):
                self.assertNotIn(secret, out.getvalue() + err.getvalue())

    def test_existing_socket_output_symlink_and_permissions_do_not_start_collection(self):
        with tempfile.TemporaryDirectory() as td, patch.object(wire, "collect") as collect:
            parent = Path(td).resolve()
            path, out = parent / "occupied", parent / "new"
            path.write_bytes(b"other owner")
            with self.assertRaises(FileExistsError):
                collector.collect_private(path, 60, out)
            with self.assertRaises(FileExistsError):
                collector.collect_private(parent / "unused", 60, out, boundary_path=path)
            self.assertFalse(out.exists())
            with self.assertRaises(FileExistsError):
                collector.collect_private(out, 60, path)
            link = parent / "link"
            link.symlink_to(path)
            with self.assertRaises(FileExistsError):
                collector.collect_private(out, 60, link)
            other = parent / "other"
            other.mkdir()
            other.chmod(0o750)
            with self.assertRaisesRegex(ValueError, "unsafe_directory"):
                collector.collect_private(out, 60, other / "new")
            self.assertEqual(path.read_bytes(), b"other owner")
            collect.assert_not_called()

    def test_zombie_stat_and_deactivating_reap_transition_finish_cleanly(self):
        self.doCleanups()
        with tempfile.TemporaryDirectory() as td:
            stat_path = Path(td) / "stat"
            stat_path.write_bytes(b"101 (aleph-tx) Z 1 101 101 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 42 0 0\n")
            real_path = Path
            with patch.object(
                collector,
                "Path",
                side_effect=lambda p: stat_path if str(p) == "/proc/101/stat" else real_path(p),
            ):
                with self.assertRaises(collector.ProcessExited) as ctx:
                    collector._start_ticks(101)
                self.assertIsInstance(ctx.exception, FileNotFoundError)
            with patch.object(collector.Path, "read_bytes", side_effect=ProcessLookupError("ESRCH")):
                with self.assertRaises(collector.ProcessExited):
                    collector._start_ticks(101)

        for field, value in (("_boot_domain", "a" * 64), ("_start_ticks", 42), ("_runner_state", RUNNING),
                             ("_proc_env_value", (True, str(PATH)))):
            mock = patch.object(collector, field, return_value=value)
            mock.start()
            self.addCleanup(mock.stop)

        r = collector.Recorder(NAMES, START)
        self.assertTrue(r.check(START, PATH, INVOCATION))
        deactivating = dict(RUNNING, ActiveState="deactivating", SubState="stop-sigterm")
        # Systemd stamps ExecMainExitTimestampMonotonic *after* reaping the zombie during the
        # deactivating sleep, strictly after initial `now = END` by 200ms (within 250ms elapsed).
        reaped_ns = END + 200_000_000
        dead = dict(RUNNING, ActiveState="inactive", SubState="dead", MainPID="0", Result="success",
                    ExecMainCode="1", ExecMainStatus="0", ExecMainExitTimestampMonotonic=str(reaped_ns // 1000))
        states = iter([deactivating, deactivating, dead])
        clocks = iter([END, END + 250_000_000])

        def ticks(pid):
            if pid == 101:
                raise collector.ProcessExited("process_not_running")
            return 42

        with (
            patch.object(collector, "_start_ticks", side_effect=ticks),
            patch.object(collector, "_runner_state", side_effect=lambda: next(states)),
            patch.object(collector.time, "monotonic_ns", side_effect=lambda: next(clocks)),
            patch.object(collector.time, "sleep"),
        ):
            self.assertTrue(r.check(END, PATH, INVOCATION))
        self.assertEqual(r.exit_ns, (reaped_ns // 1000) * 1000)
        self.assertEqual(r.received, END + 250_000_000)
        self.assertEqual(r.errors, {})

        # A future exit timestamp beyond actual elapsed wait time is still rejected.
        r2 = collector.Recorder(NAMES, START)
        self.assertTrue(r2.check(START, PATH, INVOCATION))
        bad_dead = dict(dead, ExecMainExitTimestampMonotonic=str((END + 10_000_000_000) // 1000))
        clocks2 = iter([END, END + 250_000_000])
        with (
            patch.object(collector, "_start_ticks", side_effect=ticks),
            patch.object(collector, "_runner_state", return_value=bad_dead),
            patch.object(collector.time, "monotonic_ns", side_effect=lambda: next(clocks2)),
            patch.object(collector.time, "sleep"),
        ):
            self.assertFalse(r2.check(END, PATH, INVOCATION))
        self.assertEqual(r2.errors["producer_changed_or_exited"], 1)


if __name__ == "__main__":
    unittest.main()
