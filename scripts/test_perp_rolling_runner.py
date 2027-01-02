import json
import os
import shlex
import signal
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

from _test_tmp import exec_safe_tempdir  # noqa: E402
from perp_rolling_runner import run_rolling_loop


class PerpRollingRunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = exec_safe_tempdir()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()

    def _make_fake_perp_capture(self, script_path: Path, *, fail_first: bool = False) -> None:
        marker = self.root / "failed_once.flag"
        code = f"""#!{sys.executable}
import gzip, json, pathlib, sys

args = sys.argv[1:]
out_idx = args.index("-output") + 1
out_path = pathlib.Path(args[out_idx])

fail_first = {fail_first!r}
marker = pathlib.Path({str(marker)!r})
if fail_first and not marker.exists():
    marker.write_text("1")
    out_path.write_bytes(b"corrupt-partial")
    sys.exit(2)

t0 = 1_800_000_000_000
origin = t0 * 1_000_000 - 10_000_000
run_id = "11223344556677889900aabbccddeeff"
rows = [
    {{
        "source": "binance",
        "event": "message",
        "market": "BTCUSDT",
        "received_at_ms": t0 + 10,
        "available_at_ms": t0 + 11,
        "capture_timing": {{
            "run_id": run_id,
            "sequence": 1,
            "connection_epoch": 1,
            "receipt_wall_ns": (t0 + 10) * 1_000_000 + 100,
            "receipt_monotonic_ns": (t0 + 10) * 1_000_000 + 100 - origin,
            "available_wall_ns": (t0 + 11) * 1_000_000 + 200,
            "available_monotonic_ns": (t0 + 11) * 1_000_000 + 200 - origin,
        }},
        "payload": {{"e": "bookTicker", "s": "BTCUSDT", "b": "90000.0", "B": "1", "a": "90000.5", "A": "2"}},
    }},
    {{
        "source": "collector",
        "event": "end",
        "received_at_ms": t0 + 50,
        "available_at_ms": t0 + 51,
        "capture_timing": {{
            "run_id": run_id,
            "sequence": 2,
            "connection_epoch": 0,
            "receipt_wall_ns": (t0 + 50) * 1_000_000 + 100,
            "receipt_monotonic_ns": (t0 + 50) * 1_000_000 + 100 - origin,
            "available_wall_ns": (t0 + 51) * 1_000_000 + 200,
            "available_monotonic_ns": (t0 + 51) * 1_000_000 + 200 - origin,
        }},
    }},
]
with gzip.open(out_path, "wt", encoding="utf-8") as fh:
    for r in rows:
        fh.write(json.dumps(r) + "\\n")
"""
        script_path.write_text(code, encoding="utf-8")
        os.chmod(script_path, stat.S_IRWXU)

    def test_rolling_loop_sweeps_orphans_quarantines_failures_and_seals_monotonic_windows(self) -> None:
        out_dir = self.root / "crypto"
        quar_dir = self.root / "quarantine"
        out_dir.mkdir()
        quar_dir.mkdir()
        # Simulate a prior SIGKILL during quarantine hashing: .partial in quarantine_dir with no manifest yet!
        unmanifested = quar_dir / "tokyo-crypto-20261114T120000Z-w00.ndjson.gz.partial"
        unmanifested.write_bytes(b"sigkill-interrupted-quarantine-bytes")
        # Leftover orphan from prior crash at w01 -> swept to quarantine, next window starts at w02!
        orphan = out_dir / "tokyo-crypto-20261115T000000Z-w01.ndjson.gz.partial"
        orphan.write_bytes(b"leftover-crash-bytes")

        fake_bin = self.root / "fake_perp_capture.py"
        self._make_fake_perp_capture(fake_bin, fail_first=True)
        flywheel_py = Path(__file__).resolve().parent / "flywheel_sync.py"

        summary = run_rolling_loop(
            stream_name="crypto",
            output_dir=out_dir,
            quarantine_dir=quar_dir,
            perp_capture_bin=fake_bin,
            flywheel_script=flywheel_py,
            capture_args=["-binance", "BTCUSDT"],
            window_duration="5s",
            collector_region="tokyo",
            split_role="selection_dev",
            remote_dir="",
            max_windows=2,
            failure_backoff_secs=0.05,
        )
        # 1 unmanifested quarantine backfilled (w00), 1 orphan swept (w01),
        # 1 failed attempt quarantined (w02), then w03 completed cleanly!
        self.assertEqual(
            summary["quarantine_manifests_backfilled"],
            ["tokyo-crypto-20261114T120000Z-w00.quarantine_manifest.json"],
        )
        self.assertTrue(
            (quar_dir / "tokyo-crypto-20261114T120000Z-w00.quarantine_manifest.json").exists()
        )
        self.assertEqual(len(summary["orphaned_swept"]), 1)
        self.assertEqual(len(summary["quarantined_windows"]), 1)
        self.assertTrue(summary["quarantined_windows"][0].endswith("-w02.ndjson.gz.partial"))
        self.assertEqual(len(summary["completed_windows"]), 1)
        w3_name = summary["completed_windows"][0]
        self.assertTrue(w3_name.endswith("-w03.ndjson.gz"))
        self.assertTrue((out_dir / w3_name).exists())
        self.assertTrue((out_dir / f"{w3_name}.bronze_manifest.json").exists())

    def test_low_free_space_leaves_orphans_in_place_and_stops_without_launch(self) -> None:
        out_dir = self.root / "crypto"
        out_dir.mkdir()
        quar_dir = self.root / "quarantine"
        orphan = out_dir / "tokyo-crypto-20261115T000000Z-w01.ndjson.gz.partial"
        orphan.write_bytes(b"leftover-crash-bytes")

        notices = []
        # Root-reserved blocks remain free while the capture user is out of space.
        disk = SimpleNamespace(f_bavail=0, f_bfree=2_000_000, f_frsize=4096)
        with (
            mock.patch("perp_rolling_runner.os.statvfs", return_value=disk),
            mock.patch("perp_rolling_runner.time.sleep", side_effect=lambda _: signal.raise_signal(signal.SIGTERM)),
            mock.patch(
                "perp_rolling_runner.subprocess.Popen",
                side_effect=AssertionError("launched under disk pressure"),
            ),
        ):
            summary = run_rolling_loop(
                stream_name="crypto",
                output_dir=out_dir,
                quarantine_dir=quar_dir,
                perp_capture_bin=self.root / "unused_capture",
                flywheel_script=self.root / "unused_shipper",
                capture_args=["-binance", "BTCUSDT"],
                max_windows=1,
                chronyc_fn=dict,
                cpu_stat_fn=dict,
                notify_fn=lambda message: notices.append(message) or True,
            )

        self.assertTrue(orphan.is_file())
        self.assertFalse(quar_dir.exists())
        self.assertEqual(summary["orphaned_swept"], [])
        self.assertEqual(summary["completed_windows"], [])
        self.assertEqual((notices[0], notices[-1]), (b"READY=1", b"STOPPING=1"))

    def test_rolling_capture_waits_for_space_at_start_and_between_windows(self) -> None:
        gib = 1 << 30
        available_bytes = gib - 1
        waits = []
        health_reads = 0
        out_dir = self.root / "new_crypto"
        fake_bin = self.root / "fake_perp_capture.py"
        fake_shipper = self.root / "noop_flywheel.py"
        self._make_fake_perp_capture(fake_bin)
        fake_shipper.write_text("", encoding="utf-8")

        def free_space(path):
            if not path.exists():
                raise FileNotFoundError(path)
            return SimpleNamespace(f_bavail=available_bytes, f_frsize=1)

        def allow_progress(message):
            nonlocal available_bytes
            if message.startswith(b"STATUS=Waiting"):
                waits.append(len(list(out_dir.glob("*.ndjson.gz"))))
                available_bytes = gib
            return True

        def capture_health():
            nonlocal health_reads, available_bytes
            health_reads += 1
            if health_reads == 2:
                available_bytes = gib - 1
            return {}

        with mock.patch("perp_rolling_runner.os.statvfs", side_effect=free_space):
            summary = run_rolling_loop(
                stream_name="crypto",
                output_dir=out_dir,
                quarantine_dir=self.root / "quarantine",
                perp_capture_bin=fake_bin,
                flywheel_script=fake_shipper,
                capture_args=["-binance", "BTCUSDT"],
                max_windows=2,
                min_start_free_gib=1,
                failure_backoff_secs=0.01,
                chronyc_fn=capture_health,
                cpu_stat_fn=dict,
                notify_fn=allow_progress,
            )
        self.assertEqual(waits, [0, 1])
        self.assertEqual(len(summary["completed_windows"]), 2)

    def test_oasis_installed_script_subset_is_self_contained(self):
        import re
        import shutil
        import subprocess

        repo_root = Path(__file__).resolve().parents[1]
        install_sh = (repo_root / "deploy" / "oasis" / "install.sh").read_text(encoding="utf-8")
        groups = re.findall(r"scripts/\{([^}]+)\}\.py", install_sh)
        self.assertEqual(len(groups), 2)
        lean_installed = [name.strip() for name in groups[0].split(",") if name.strip()]
        full_installed = lean_installed + [name.strip() for name in groups[1].split(",") if name.strip()]
        cases = [
            (
                "lean_pair_basis",
                lean_installed,
                (
                    ("perp_rolling_runner.py", ["--help"]),
                    ("flywheel_sync.py", ["ship-public", "--help"]),
                    ("pair_basis_egress.py", ["--help"]),
                ),
            ),
            (
                "current",
                full_installed,
                (
                    ("perp_rolling_runner.py", ["--help"]),
                    ("flywheel_sync.py", ["ship-public", "--help"]),
                    ("aleph_sealed_eval_gateway.py", ["--help"]),
                    ("dead_hypothesis_gate.py", ["--help"]),
                    ("live_attribution.py", ["--help"]),
                    ("pair_basis_egress.py", ["--help"]),
                ),
            ),
        ]
        oasis_py_match = re.search(r"deploy/oasis/\{([^}]+)\}\.py", install_sh)
        assert oasis_py_match is not None
        oasis_root_py = [name.strip() for name in oasis_py_match.group(1).split(",") if name.strip()]
        for layout, installed, entries in cases:
            with exec_safe_tempdir() as tmpdir:
                release_root = Path(tmpdir)
                for name in oasis_root_py:
                    shutil.copy2(repo_root / "deploy" / "oasis" / f"{name}.py", release_root / f"{name}.py")
                isolated = release_root / "scripts"
                isolated.mkdir()
                for name in installed:
                    shutil.copy2(repo_root / "scripts" / f"{name}.py", isolated / f"{name}.py")
                with self.subTest(layout=layout, check="isolated_imports"):
                    import_proc = subprocess.run(
                        [
                            sys.executable,
                            "-E",
                            "-S",
                            "-B",
                            "-c",
                            "import importlib, sys; sys.path.insert(0, sys.argv[1]); "
                            "[importlib.import_module(m) for m in sys.argv[2:]]",
                            str(isolated),
                            *installed,
                        ],
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(import_proc.returncode, 0, msg=f"{layout}: {import_proc.stderr}")
                for entry, args in entries:
                    with self.subTest(layout=layout, entry=entry):
                        proc = subprocess.run(
                            [sys.executable, "-E", "-S", "-B", str(isolated / entry), *args],
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        self.assertEqual(proc.returncode, 0, msg=proc.stderr)

    def test_oasis_capture_units_guard_against_needrestart_and_short_stop_timeouts(self) -> None:
        repo_root = Path(__file__).resolve().parents[1]
        nr_conf = (repo_root / "deploy" / "oasis" / "50-aleph-tx-needrestart.conf").read_text(encoding="utf-8")
        self.assertIn("perp-capture-", nr_conf)
        self.assertIn("$nrconf{override_rc}", nr_conf)
        for stream in ("bulk", "crypto", "rwa"):
            unit_txt = (
                repo_root / "deploy" / "oasis" / f"aleph-perp-capture-{stream}.service"
            ).read_text(encoding="utf-8")
            self.assertIn("TimeoutStopSec=120", unit_txt)

    def test_tokyo_funding_schedule_matches_shutdown_pressure_model(self) -> None:
        """A larger market set or faster cadence requires a new capacity run."""
        oasis = Path(__file__).resolve().parents[1] / "deploy" / "oasis"
        opt_in = "Environment=ALEPH_SPREAD_FUNDING_HISTORY=1"
        for stream, hl, arcus in (("rwa", 25, 18), ("crypto", 3, 3)):
            text = (oasis / f"aleph-perp-capture-{stream}.service").read_text()
            self.assertIn(opt_in, text.splitlines())
            lines = text.replace("\\\n", " ").splitlines()
            cmd = shlex.split(next(line for line in lines if line.startswith("ExecStart=")))
            args = cmd[cmd.index("--") + 1:]
            for flag, bound in (("-hyperliquid", hl), ("-arcus-ws", arcus)):
                self.assertEqual(args.count(flag), 1)
                self.assertLessEqual(len(args[args.index(flag) + 1].split(",")), bound)
            for flag in ("-hl-funding-interval", "-arcus-funding-interval"):
                self.assertEqual(args.count(flag), 1)
                self.assertEqual(args[args.index(flag) + 1], "5m")
        self.assertNotIn(opt_in, (oasis / "aleph-perp-capture-bulk.service").read_text())

    def test_backfill_quarantine_is_stream_scoped_and_ignores_concurrent_manifest(self) -> None:
        from perp_rolling_runner import WINDOW_RE, backfill_missing_quarantine_manifests

        win_match = WINDOW_RE.search("tokyo-rwa-20261116T000000Z-w07.01.jsonl.zst")
        assert win_match is not None
        self.assertEqual(win_match.group(1), "07")
        quar_dir = self.root / "shared_quarantine"
        quar_dir.mkdir()
        crypto_partial = quar_dir / "tokyo-crypto-20261116T000000Z-w01.ndjson.gz.partial"
        rwa_partial = quar_dir / "tokyo-rwa-20261116T000000Z-w01.ndjson.gz.partial"
        crypto_partial.write_bytes(b"crypto-bytes")
        rwa_partial.write_bytes(b"rwa-bytes")

        created = backfill_missing_quarantine_manifests(
            quar_dir, collector_region="tokyo", stream_name="crypto"
        )
        self.assertEqual(created, ["tokyo-crypto-20261116T000000Z-w01.quarantine_manifest.json"])
        self.assertFalse((quar_dir / "tokyo-rwa-20261116T000000Z-w01.quarantine_manifest.json").exists())

        # Re-running (or racing with another process after exists() check) stays idempotent.
        self.assertEqual(
            backfill_missing_quarantine_manifests(
                quar_dir, collector_region="tokyo", stream_name="crypto"
            ),
            [],
        )

    def test_chronyc_and_cgroup_cpu_stat_window_health_snapshots(self) -> None:
        import subprocess

        from perp_rolling_runner import (
            collect_cgroup_cpu_stat,
            collect_chronyc_tracking,
            compute_cpu_stat_delta,
        )

        sample_chronyc = (
            "Reference ID    : A9FEA97B (metadata.google.internal)\n"
            "Stratum         : 3\n"
            "System time     : 0.000012345 seconds slow of NTP time\n"
            "Last offset     : -0.000004567 seconds\n"
            "RMS offset      : 0.000015000 seconds\n"
            "Leap status     : Normal\n"
        )
        fake_proc = subprocess.CompletedProcess(["chronyc", "tracking"], 0, stdout=sample_chronyc, stderr="")
        parsed_chronyc = collect_chronyc_tracking(runner=lambda *a, **kw: fake_proc)
        self.assertEqual(parsed_chronyc["status"], "ok")
        self.assertEqual(parsed_chronyc["stratum"], "3")
        self.assertEqual(parsed_chronyc["leap_status"], "Normal")

        cg_root = self.root / "cgroup"
        unit_cg = cg_root / "system.slice" / "aleph-perp-capture-rwa.service"
        unit_cg.mkdir(parents=True)
        cpu_stat_file = unit_cg / "cpu.stat"
        cpu_stat_file.write_text(
            "usage_usec 100000\nuser_usec 70000\nsystem_usec 30000\n"
            "nr_periods 50\nnr_throttled 4\nthrottled_usec 25000\n",
            encoding="utf-8",
        )
        proc_cg = self.root / "proc_cgroup"
        proc_cg.write_text("0::/system.slice/aleph-perp-capture-rwa.service\n", encoding="utf-8")

        pre_cpu = collect_cgroup_cpu_stat(proc_cgroup_path=proc_cg, cgroup_root=cg_root)
        self.assertEqual(pre_cpu["status"], "ok")
        self.assertEqual(pre_cpu["nr_throttled"], 4)
        self.assertEqual(pre_cpu["throttled_usec"], 25000)

        cpu_stat_file.write_text(
            "usage_usec 220000\nnr_periods 100\nnr_throttled 7\nthrottled_usec 40000\n",
            encoding="utf-8",
        )
        post_cpu = collect_cgroup_cpu_stat(proc_cgroup_path=proc_cg, cgroup_root=cg_root)
        delta = compute_cpu_stat_delta(pre_cpu, post_cpu)
        self.assertEqual(delta, {"nr_throttled": 3, "throttled_usec": 15000, "usage_usec": 120000})

        out_dir = self.root / "rwa"
        quar_dir = self.root / "quarantine"
        fake_bin = self.root / "fake_capture.py"
        self._make_fake_perp_capture(fake_bin, fail_first=False)
        flywheel_py = Path(__file__).resolve().parent / "flywheel_sync.py"
        cpu_calls = [pre_cpu, post_cpu]
        summary = run_rolling_loop(
            stream_name="rwa",
            output_dir=out_dir,
            quarantine_dir=quar_dir,
            perp_capture_bin=fake_bin,
            flywheel_script=flywheel_py,
            capture_args=["-arcus-ws", "NVDA-USD"],
            window_duration="5s",
            collector_region="tokyo",
            split_role="selection_dev",
            remote_dir="",
            max_windows=1,
            chronyc_fn=lambda: parsed_chronyc,
            cpu_stat_fn=lambda: cpu_calls.pop(0),
        )
        self.assertEqual(len(summary["window_health_snapshots"]), 1)
        health_file = out_dir / summary["window_health_snapshots"][0]
        self.assertTrue(health_file.exists())
        health_doc = json.loads(health_file.read_text(encoding="utf-8"))
        self.assertEqual(
            health_doc["cpu_stat_delta"],
            {"nr_throttled": 3, "throttled_usec": 15000, "usage_usec": 120000},
        )
        self.assertEqual(health_doc["post_chronyc_tracking"]["stratum"], "3")

    def test_systemd_capture_units_preserve_eviction_and_drop_cpu_quota(self) -> None:
        repo_root = Path(__file__).resolve().parents[1]
        for stream in ("rwa", "crypto", "bulk"):
            txt = (repo_root / "deploy" / "oasis" / f"aleph-perp-capture-{stream}.service").read_text(encoding="utf-8")
            self.assertNotIn("CPUQuota=", txt)
            self.assertIn("Nice=10", txt)
            self.assertIn("--evict-below-free-gib 16.0", txt)
            self.assertIn("--quarantine-dir /var/lib/aleph-tx-captures/quarantine", txt)
        rwa_txt = (repo_root / "deploy" / "oasis" / "aleph-perp-capture-rwa.service").read_text(encoding="utf-8")
        self.assertIn("11649", rwa_txt)
        self.assertIn("io:MU", rwa_txt)
        self.assertIn("-arcus-funding-interval 5m", rwa_txt)
        self.assertIn("-premium-log-1m", rwa_txt)
        crypto_txt = (repo_root / "deploy" / "oasis" / "aleph-perp-capture-crypto.service").read_text(encoding="utf-8")
        self.assertIn("-arcus-funding-interval 5m", crypto_txt)
        self.assertIn("-premium-log-1m", crypto_txt)

    def test_sd_notify_and_rolling_loop_watchdog_heartbeat(self) -> None:
        import socket
        import threading
        from unittest import mock

        from perp_rolling_runner import sd_notify, sd_notify_address, watchdog_interval_seconds

        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NOTIFY_SOCKET", None)
            self.assertFalse(sd_notify(b"READY=1"))

        self.assertEqual(sd_notify_address("@aleph-rolling"), b"\x00aleph-rolling")

        with tempfile.TemporaryDirectory(dir="/tmp") as td:
            sock_path = os.path.join(td, "notify.sock")
            rx = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            rx.bind(sock_path)
            rx.settimeout(2.0)

            received: list[bytes] = []
            stop_rx = threading.Event()
            stopping_received = threading.Event()
            capture_started = self.root / "capture-started"
            heartbeat_seen = self.root / "heartbeat-seen"

            def _reader() -> None:
                while not stop_rx.is_set():
                    try:
                        data = rx.recv(128)
                    except TimeoutError:
                        continue
                    except OSError:
                        break
                    received.append(data)
                    if data == b"WATCHDOG=1" and capture_started.exists():
                        heartbeat_seen.touch()
                    if data == b"STOPPING=1":
                        stopping_received.set()
                        return

            reader_thread = threading.Thread(target=_reader, daemon=True)
            reader_thread.start()

            fake_bin = self.root / "slow_capture.py"
            fake_bin.write_text(
                f"""#!{sys.executable}
import pathlib, sys, time
args = sys.argv[1:]
out_path = pathlib.Path(args[args.index("-output") + 1])
out_path.touch()
pathlib.Path({str(capture_started)!r}).touch()
deadline = time.monotonic() + 8
while not pathlib.Path({str(heartbeat_seen)!r}).exists():
    if time.monotonic() >= deadline:
        sys.exit("watchdog did not reach the notification socket during capture")
    time.sleep(0.01)
out_path.write_bytes(b"window-bytes")
""",
                encoding="utf-8",
            )
            os.chmod(fake_bin, stat.S_IRWXU)

            out_dir = self.root / "bulk"
            quar_dir = self.root / "quarantine"
            flywheel_py = self.root / "noop_flywheel.py"
            flywheel_py.write_text("import sys\nsys.exit(0)\n", encoding="utf-8")

            try:
                with mock.patch.dict(os.environ, {"NOTIFY_SOCKET": sock_path, "WATCHDOG_USEC": "4000000"}):
                    self.assertAlmostEqual(watchdog_interval_seconds(), 2.0, places=6)
                    summary = run_rolling_loop(
                        stream_name="bulk",
                        output_dir=out_dir,
                        quarantine_dir=quar_dir,
                        perp_capture_bin=fake_bin,
                        flywheel_script=flywheel_py,
                        capture_args=["-binance", "BTCUSDT"],
                        window_duration="5s",
                        collector_region="tokyo",
                        split_role="selection_dev",
                        remote_dir="",
                        max_windows=1,
                        watchdog_interval_secs=0.02,
                        min_start_free_gib=0,
                        chronyc_fn=lambda: {"status": "unavailable"},
                        cpu_stat_fn=lambda: {"status": "unavailable"},
                    )
                    self.assertEqual(len(summary["completed_windows"]), 1)
                    self.assertTrue(stopping_received.wait(timeout=2.0))
            finally:
                stop_rx.set()
                rx.close()
                reader_thread.join(timeout=2.0)

        self.assertGreaterEqual(len(received), 3, msg=f"received={received!r}")
        self.assertEqual(received[0], b"READY=1")
        self.assertIn(b"WATCHDOG=1", received)
        self.assertEqual(received[-1], b"STOPPING=1")

    def test_systemd_units_notify_watchdog_and_affinity_redlines(self) -> None:
        repo_root = Path(__file__).resolve().parents[1]
        oasis = repo_root / "deploy" / "oasis"
        for unit in (
            "aleph-tx-monitor.service",
            "aleph-perp-capture-crypto.service",
            "aleph-perp-capture-rwa.service",
            "aleph-perp-capture-bulk.service",
        ):
            txt = (oasis / unit).read_text(encoding="utf-8")
            self.assertIn("Type=notify", txt, msg=unit)
            self.assertIn("WatchdogSec=60s", txt, msg=unit)
        for stream in ("crypto", "rwa", "bulk"):
            txt = (oasis / f"aleph-perp-capture-{stream}.service").read_text(encoding="utf-8")
            self.assertIn("Restart=always", txt)

        feeder_txt = (oasis / "aleph-tx-feeder.service").read_text(encoding="utf-8")
        self.assertIn("CPUAffinity=0", feeder_txt)
        self.assertIn("LimitMEMLOCK=infinity", feeder_txt)

        for live_unit in ("aleph-tx-live.service", "aleph-tx-arcus-xyz.service"):
            txt = (oasis / live_unit).read_text(encoding="utf-8")
            self.assertIn("CPUAffinity=1", txt, msg=live_unit)
            self.assertIn("LimitMEMLOCK=infinity", txt, msg=live_unit)
            self.assertNotIn("Restart=", txt, msg=live_unit)

    def test_start_sd_watchdog_skips_notify_when_liveness_false(self) -> None:
        import threading
        import time

        from perp_rolling_runner import start_sd_watchdog

        beats: list[bytes] = []
        got_beat = threading.Event()
        alive = {"ok": False}

        def _record_beat(msg: bytes) -> bool:
            beats.append(msg)
            got_beat.set()
            return True

        stop_ev, th = start_sd_watchdog(
            interval_secs=0.01,
            notify_fn=_record_beat,
            liveness_fn=lambda: alive["ok"],
        )
        time.sleep(0.05)
        self.assertEqual(beats, [])
        alive["ok"] = True
        self.assertTrue(got_beat.wait(timeout=2.0))
        stop_ev.set()
        th.join(timeout=1.0)
        self.assertGreaterEqual(len(beats), 1)

    def test_intra_window_stall_warns_suppresses_watchdog_and_resets_on_growth(self) -> None:
        timing_path = self.root / "timing.json"
        fake_bin = self.root / "fake_stalling_capture.py"
        fake_bin.write_text(
            f"""#!{sys.executable}
import json, pathlib, sys, time
args = sys.argv[1:]
out_path = pathlib.Path(args[args.index("-output") + 1])
out_path.write_bytes(b"init")
time.sleep(0.08)
out_path.write_bytes(b"init-grow")
t_grow = time.monotonic()
time.sleep(0.55)
t_exit = time.monotonic()
pathlib.Path({str(timing_path)!r}).write_text(json.dumps({{"t_grow": t_grow, "t_exit": t_exit}}))
""",
            encoding="utf-8",
        )
        os.chmod(fake_bin, stat.S_IRWXU)
        out_dir = self.root / "rwa_stall"
        quar_dir = self.root / "quar_stall"
        flywheel_py = self.root / "noop_flywheel.py"
        flywheel_py.write_text("import sys\nsys.exit(0)\n", encoding="utf-8")

        import time

        events: list[tuple[float, bytes]] = []

        def _rec_notify(msg: bytes) -> bool:
            events.append((time.monotonic(), msg))
            return True

        summary = run_rolling_loop(
            stream_name="rwa",
            output_dir=out_dir,
            quarantine_dir=quar_dir,
            perp_capture_bin=fake_bin,
            flywheel_script=flywheel_py,
            capture_args=["-arcus", "AMZN-USD"],
            window_duration="3600s",
            collector_region="tokyo",
            split_role="selection_dev",
            remote_dir="",
            max_windows=1,
            watchdog_interval_secs=0.02,
            notify_fn=_rec_notify,
            stall_warn_secs=0.06,
            max_intra_window_stall_secs=0.16,
            chronyc_fn=lambda: {"status": "unavailable"},
            cpu_stat_fn=lambda: {"status": "unavailable"},
        )
        self.assertEqual(len(summary["completed_windows"]), 1)
        health_files = list(out_dir.glob("*.window_health.json"))
        self.assertEqual(len(health_files), 1)
        health = json.loads(health_files[0].read_text(encoding="utf-8"))
        self.assertGreaterEqual(health["intra_window_stall_warnings"], 1)
        self.assertGreaterEqual(health["max_intra_window_stall_secs"], 0.16)
        timing = json.loads(timing_path.read_text(encoding="utf-8"))
        t_grow = float(timing["t_grow"])
        t_exit = float(timing["t_exit"])
        beats_after_grow = [ts for ts, msg in events if msg == b"WATCHDOG=1" and t_grow <= ts < t_exit]
        self.assertGreaterEqual(len(beats_after_grow), 1)
        suppressed_beats = [ts for ts in beats_after_grow if ts >= t_grow + 0.35]
        self.assertEqual(suppressed_beats, [], msg=f"t_grow={t_grow}, beats_after_grow={beats_after_grow}")

    def test_pruned_flywheel_script_falls_back_to_current_symlink_or_skips_cleanly(self) -> None:
        from unittest import mock

        from perp_rolling_runner import resolve_live_flywheel_script

        old_release_flywheel = self.root / "releases" / "old" / "scripts" / "flywheel_sync.py"
        current_flywheel = self.root / "current" / "scripts" / "flywheel_sync.py"
        current_flywheel.parent.mkdir(parents=True)
        marker = self.root / "shipper_ran.txt"
        current_flywheel.write_text(
            f"import pathlib\npathlib.Path({str(marker)!r}).write_text('ok')\n",
            encoding="utf-8",
        )

        # When pruned old release disappears, fallback resolves to current live script; if neither exists, returns None.
        self.assertEqual(resolve_live_flywheel_script(old_release_flywheel, current_flywheel), current_flywheel)
        self.assertIsNone(resolve_live_flywheel_script(old_release_flywheel, self.root / "missing.py"))

        fake_bin = self.root / "fake_capture.py"
        self._make_fake_perp_capture(fake_bin, fail_first=False)
        out_dir = self.root / "bulk"
        quar_dir = self.root / "quarantine"
        with mock.patch("perp_rolling_runner.CURRENT_FLYWHEEL_SCRIPT", current_flywheel):
            summary = run_rolling_loop(
                stream_name="bulk",
                output_dir=out_dir,
                quarantine_dir=quar_dir,
                perp_capture_bin=fake_bin,
                flywheel_script=old_release_flywheel,
                capture_args=["-binance", "BTCUSDT"],
                window_duration="5s",
                max_windows=1,
                chronyc_fn=dict,
                cpu_stat_fn=dict,
            )
        self.assertEqual(len(summary["completed_windows"]), 1)
        self.assertEqual(marker.read_text(encoding="utf-8"), "ok")

    def test_sighup_reloads_cleanly_at_window_boundary_without_truncating_active_capture(self) -> None:
        out_dir = self.root / "rwa_sighup"
        quar_dir = self.root / "quar_sighup"
        shipper_marker = self.root / "doomed_shipper_ran.txt"
        flywheel_py = self.root / "shipper_marker.py"
        flywheel_py.write_text(
            f"import pathlib\npathlib.Path({str(shipper_marker)!r}).write_text('ran')\n",
            encoding="utf-8",
        )
        fake_bin = self.root / "fake_capture_sighup.py"
        fake_bin.write_text(
            f"""#!{sys.executable}
import os, pathlib, signal, sys, time
args = sys.argv[1:]
out_path = pathlib.Path(args[args.index("-output") + 1])
out_path.write_bytes(b"first-half-")
os.kill(os.getppid(), signal.SIGHUP)
time.sleep(0.05)
out_path.write_bytes(b"first-half-second-half")
""",
            encoding="utf-8",
        )
        os.chmod(fake_bin, stat.S_IRWXU)

        summary = run_rolling_loop(
            stream_name="rwa",
            output_dir=out_dir,
            quarantine_dir=quar_dir,
            perp_capture_bin=fake_bin,
            flywheel_script=flywheel_py,
            capture_args=["-arcus-ws", "NVDA-USD"],
            window_duration="5s",
            max_windows=3,
            reap_interval_secs=0.02,
            chronyc_fn=dict,
            cpu_stat_fn=dict,
        )
        self.assertTrue(summary["reloaded_at_boundary"])
        self.assertEqual(len(summary["completed_windows"]), 1)
        self.assertEqual(summary["quarantined_windows"], [])
        sealed = out_dir / summary["completed_windows"][0]
        self.assertEqual(sealed.read_bytes(), b"first-half-second-half")
        self.assertFalse(shipper_marker.exists())

    def test_release_symlink_change_triggers_boundary_reload_and_reaps_shipper_zombies(self) -> None:
        import subprocess

        rel_v1 = self.root / "releases" / "v1" / "scripts"
        rel_v2 = self.root / "releases" / "v2" / "scripts"
        rel_v1.mkdir(parents=True)
        rel_v2.mkdir(parents=True)
        (rel_v1 / "perp_rolling_runner.py").write_text("# v1\n", encoding="utf-8")
        (rel_v2 / "perp_rolling_runner.py").write_text("# v2\n", encoding="utf-8")
        (self.root / "releases" / "v1" / ".verified").write_text("v1\n", encoding="utf-8")
        # Leave v2 in staging initially; install.sh activation window must NOT trigger reload.
        (self.root / "releases" / "v2" / ".staging").write_text("v2\n", encoding="utf-8")
        current_link = self.root / "current"
        current_link.symlink_to(self.root / "releases" / "v1")

        out_dir = self.root / "crypto_rel"
        quar_dir = self.root / "quar_rel"
        win_counter = self.root / "win_count.txt"
        reaped_in_win2 = self.root / "reaped_in_win2.flag"
        win2_started = self.root / "win2_started.flag"
        flywheel_py = self.root / "fast_shipper.py"
        # Wait until Window 2 is actively running before exiting so the shipper
        # transitions to zombie state mid-window and can only be reaped by the
        # active-window poll loop.
        flywheel_py.write_text(
            f"""import pathlib, sys, time
flag = pathlib.Path({str(win2_started)!r})
deadline = time.monotonic() + 5.0
while not flag.exists() and time.monotonic() < deadline:
    time.sleep(0.01)
sys.exit(0)
""",
            encoding="utf-8",
        )

        fake_bin = self.root / "fake_capture_release_flip.py"
        fake_bin.write_text(
            f"""#!{sys.executable}
import os, pathlib, sys, time
args = sys.argv[1:]
out_path = pathlib.Path(args[args.index("-output") + 1])
counter = pathlib.Path({str(win_counter)!r})
n = int(counter.read_text()) + 1 if counter.exists() else 1
counter.write_text(str(n))
if n == 1:
    # Flip current -> v2 while v2 is STILL staging (.staging present, no .verified):
    # runner must NOT reload at boundary of Window 1!
    tmp_link = pathlib.Path({str(self.root / ".current-next")!r})
    os.symlink({str(self.root / "releases" / "v2")!r}, tmp_link)
    os.replace(tmp_link, {str(current_link)!r})
elif n == 2:
    pathlib.Path({str(win2_started)!r}).touch()
    # Complete v2 activation (.verified written, .staging removed) mid-Window 2.
    (pathlib.Path({str(self.root / "releases" / "v2")!r}) / ".verified").write_text("v2\\n")
    (pathlib.Path({str(self.root / "releases" / "v2")!r}) / ".staging").unlink()
    deadline = time.monotonic() + 5.0
    reaped = pathlib.Path({str(reaped_in_win2)!r})
    while not reaped.exists() and time.monotonic() < deadline:
        time.sleep(0.01)
out_path.write_bytes(f"window-{{n}}".encode())
""",
            encoding="utf-8",
        )
        os.chmod(fake_bin, stat.S_IRWXU)

        real_popen = subprocess.Popen
        shipper_procs: list[subprocess.Popen] = []
        wait_timeouts: list[float | None] = []

        def _spy_popen(cmd, *args, **kwargs):
            proc = real_popen(cmd, *args, **kwargs)
            if isinstance(cmd, list) and str(flywheel_py) in cmd:
                shipper_procs.append(proc)
            return proc

        real_wait = real_popen.wait

        def _spy_wait(self_proc, *args, **kwargs):
            wait_timeouts.append(kwargs.get("timeout"))
            if win2_started.exists() and shipper_procs and shipper_procs[0].returncode == 0:
                reaped_in_win2.touch()
            try:
                return real_wait(self_proc, *args, **kwargs)
            finally:
                if win2_started.exists() and shipper_procs and shipper_procs[0].returncode == 0:
                    reaped_in_win2.touch()

        with (
            mock.patch.object(real_popen, "wait", _spy_wait),
            mock.patch("perp_rolling_runner.subprocess.Popen", side_effect=_spy_popen),
        ):
            summary = run_rolling_loop(
                stream_name="crypto",
                output_dir=out_dir,
                quarantine_dir=quar_dir,
                perp_capture_bin=fake_bin,
                flywheel_script=flywheel_py,
                capture_args=["-binance", "BTCUSDT"],
                window_duration="5s",
                max_windows=5,
                script_path=current_link / "scripts" / "perp_rolling_runner.py",
                reap_interval_secs=0.02,
                chronyc_fn=dict,
                cpu_stat_fn=dict,
            )

        self.assertTrue(summary["reloaded_at_boundary"])
        self.assertEqual(len(summary["completed_windows"]), 2)
        self.assertEqual(summary["quarantined_windows"], [])
        self.assertEqual(len(shipper_procs), 1)
        self.assertTrue(reaped_in_win2.exists(), "Window 1 shipper should be reaped during Window 2")
        # Once bg_shippers is empty, waitpid must block with timeout=None (no busy polling).
        self.assertIn(None, wait_timeouts)

    def test_request_boundary_reload_refuses_pre_patch_and_signals_post_patch(self) -> None:
        from perp_rolling_runner import _release_target_ready, request_boundary_reload

        proc_root = self.root / "proc"
        (proc_root / "1001").mkdir(parents=True)
        (proc_root / "1002").mkdir(parents=True)
        # Pre-patch supervisor: bit 0 (SIGHUP) == 0 -> MUST refuse without sending SIGHUP.
        (proc_root / "1001" / "status").write_text("Name:\tpython3\nSigCgt:\t0000000000004002\n", encoding="utf-8")
        # Post-patch supervisor: bit 0 (SIGHUP) == 1 -> sends SIGHUP cleanly.
        (proc_root / "1002" / "status").write_text("Name:\tpython3\nSigCgt:\t0000000000004003\n", encoding="utf-8")

        sent: list[tuple[int, int]] = []
        self.assertEqual(
            request_boundary_reload(1001, proc_root=proc_root, kill_fn=lambda p, s: sent.append((p, s))),
            1,
        )
        self.assertEqual(sent, [])
        self.assertEqual(
            request_boundary_reload(9999, proc_root=proc_root, kill_fn=lambda p, s: sent.append((p, s))),
            1,
        )
        self.assertEqual(sent, [])
        self.assertEqual(
            request_boundary_reload(1002, proc_root=proc_root, kill_fn=lambda p, s: sent.append((p, s))),
            0,
        )
        self.assertEqual(sent, [(1002, signal.SIGHUP)])

        # Pending rollback/install markers must defer automatic release reload.
        rel_dir = self.root / "opt" / "releases" / "r2"
        target = rel_dir / "scripts" / "perp_rolling_runner.py"
        target.parent.mkdir(parents=True)
        target.write_text("# r2\n", encoding="utf-8")
        (rel_dir / ".verified").write_text("r2\n", encoding="utf-8")
        self.assertTrue(_release_target_ready(target))
        pending_rb = self.root / "opt" / ".pending_rollback"
        pending_rb.write_text("r1\nr2\n", encoding="utf-8")
        self.assertFalse(_release_target_ready(target))
        pending_rb.unlink()
        pending_in = self.root / "opt" / ".pending_install"
        pending_in.write_text("r2\n", encoding="utf-8")
        self.assertFalse(_release_target_ready(target))
        pending_in.unlink()
        self.assertTrue(_release_target_ready(target))

    def test_reap_interval_validation_and_exec_reload_units(self) -> None:
        for bad in (0.0, -1.0, float("nan"), float("inf")):
            with self.assertRaisesRegex(ValueError, "reap_interval_secs"):
                run_rolling_loop(
                    stream_name="rwa",
                    output_dir=self.root / "rwa",
                    quarantine_dir=self.root / "quar",
                    perp_capture_bin=self.root / "missing",
                    flywheel_script=self.root / "missing",
                    capture_args=["-arcus-ws", "NVDA-USD"],
                    reap_interval_secs=bad,
                )
        oasis = Path(__file__).resolve().parents[1] / "deploy" / "oasis"
        expected_reload = (
            "ExecReload=/usr/bin/python3 -E -S -B "
            "/opt/aleph-tx/current/scripts/perp_rolling_runner.py --request-reload $MAINPID"
        )
        for stream in ("rwa", "crypto", "bulk"):
            txt = (oasis / f"aleph-perp-capture-{stream}.service").read_text(encoding="utf-8")
            self.assertIn(expected_reload, txt.splitlines())

    def test_subprocess_env_strips_notify_socket_and_sigterm_launch_race_terminates_child(self) -> None:
        import perp_rolling_runner

        with mock.patch.dict(
            os.environ,
            {"NOTIFY_SOCKET": "/run/systemd/notify", "WATCHDOG_PID": "99", "WATCHDOG_USEC": "60000000"},
        ):
            extra = perp_rolling_runner._subprocess_env_kwargs()
            self.assertIn("env", extra)
            self.assertNotIn("NOTIFY_SOCKET", extra["env"])
            self.assertNotIn("WATCHDOG_PID", extra["env"])
            self.assertNotIn("WATCHDOG_USEC", extra["env"])

        out_dir = self.root / "race_out"
        quar_dir = self.root / "race_quar"
        fake_bin = self.root / "fake_cap"
        fake_bin.write_text("#!/bin/sh\nsleep 30\n", encoding="utf-8")
        fake_bin.chmod(0o755)
        terminated: list[bool] = []

        class _RaceProc:
            def poll(self) -> int | None:
                return -15 if terminated else None

            def terminate(self) -> None:
                terminated.append(True)

            def wait(self, timeout: float | None = None) -> int:
                assert terminated, "SIGTERM launch race must terminate spawned child before blocking wait"
                return -15

        def racing_popen(*_args: object, **_kwargs: object) -> _RaceProc:
            os.kill(os.getpid(), signal.SIGTERM)
            return _RaceProc()

        with mock.patch("perp_rolling_runner.subprocess.Popen", side_effect=racing_popen):
            res = run_rolling_loop(
                stream_name="rwa",
                output_dir=out_dir,
                quarantine_dir=quar_dir,
                perp_capture_bin=fake_bin,
                flywheel_script=self.root / "missing_flywheel.py",
                capture_args=["-arcus-ws", "NVDA-USD"],
                window_duration="10s",
                min_start_free_gib=0.0,
                max_windows=1,
                chronyc_fn=lambda: {"status": "ok"},
            )
        self.assertTrue(terminated)
        self.assertEqual(res["completed_windows"], [])

    def test_staging_release_flip_pins_v1_capture_and_shipper_until_verified(self) -> None:
        out_dir = self.root / "pin_out"
        quar_dir = self.root / "pin_quar"
        events_log = self.root / "pin_events.log"
        v1 = self.root / "releases" / "v1"
        v2 = self.root / "releases" / "v2"
        for rel, tag in ((v1, "v1"), (v2, "v2")):
            (rel / "bin").mkdir(parents=True)
            (rel / "scripts").mkdir(parents=True)
            (rel / "scripts" / "perp_rolling_runner.py").write_text(f"# {tag}\n", encoding="utf-8")
            (rel / "scripts" / "flywheel_sync.py").write_text(
                f"import pathlib; open({str(events_log)!r}, 'a').write('ship:{tag}\\n')\n",
                encoding="utf-8",
            )
        (v1 / ".verified").write_text("v1\n", encoding="utf-8")
        (v2 / ".staging").write_text("staging\n", encoding="utf-8")
        current_link = self.root / "current"
        os.symlink(v1, current_link)

        win_counter = self.root / "pin_win_counter.txt"
        for rel, tag in ((v1, "v1"), (v2, "v2")):
            cap = rel / "bin" / "perp-capture"
            cap.write_text(
                f"""#!{sys.executable}
import os, pathlib, sys
args = sys.argv[1:]
out_path = pathlib.Path(args[args.index("-output") + 1])
open({str(events_log)!r}, "a").write("cap:{tag}\\n")
counter = pathlib.Path({str(win_counter)!r})
n = int(counter.read_text()) + 1 if counter.exists() else 1
counter.write_text(str(n))
if n == 1:
    tmp = pathlib.Path({str(self.root / ".pin-current-next")!r})
    os.symlink({str(v2)!r}, tmp)
    os.replace(tmp, {str(current_link)!r})
elif n == 2:
    (pathlib.Path({str(v2)!r}) / ".verified").write_text("v2\\n")
    (pathlib.Path({str(v2)!r}) / ".staging").unlink()
out_path.write_bytes(f"window-{{n}}".encode())
""",
                encoding="utf-8",
            )
            os.chmod(cap, stat.S_IRWXU)

        summary = run_rolling_loop(
            stream_name="crypto",
            output_dir=out_dir,
            quarantine_dir=quar_dir,
            perp_capture_bin=current_link / "bin" / "perp-capture",
            flywheel_script=current_link / "scripts" / "flywheel_sync.py",
            capture_args=["-binance", "BTCUSDT"],
            window_duration="5s",
            max_windows=5,
            script_path=current_link / "scripts" / "perp_rolling_runner.py",
            reap_interval_secs=0.02,
            chronyc_fn=dict,
            cpu_stat_fn=dict,
        )
        self.assertTrue(summary["reloaded_at_boundary"])
        self.assertEqual(len(summary["completed_windows"]), 2)
        import time

        deadline = time.monotonic() + 3.0
        events: list[str] = []
        while time.monotonic() < deadline:
            if events_log.exists():
                events = events_log.read_text(encoding="utf-8").splitlines()
                if len(events) >= 3:
                    break
            time.sleep(0.02)
        # Staging V2 must NEVER be invoked for capture or shipping while V2 is unverified.
        self.assertEqual(sorted(events), ["cap:v1", "cap:v1", "ship:v1"])


if __name__ == "__main__":
    unittest.main()
