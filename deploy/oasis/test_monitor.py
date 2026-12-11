"""Offline unit tests for deploy/oasis/monitor.py read-only probes."""

import http.client
import json
import os
import socket
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

import monitor
from alerts import Alerter, evaluate
from telemetry_store import TelemetryStore

SAMPLE_CHRONYC_FAST = """\
Reference ID    : A9FEA97B (169.254.169.123)
Stratum         : 3
Ref time (UTC)  : Tue Dec 01 09:00:00 2026
System time     : 0.000100000 seconds fast of NTP time
Last offset     : +0.000012345 seconds
RMS offset      : 0.000045678 seconds
Frequency       : 12.345 ppm fast
Residual freq   : +0.001 ppm
Skew            : 0.045 ppm
Root delay      : 0.002000000 seconds
Root dispersion : 0.000500000 seconds
Update interval : 64.2 seconds
Leap status     : Normal
"""

SAMPLE_CHRONYC_SLOW_UNSYNC = """\
Reference ID    : 00000000 ()
Stratum         : 0
Ref time (UTC)  : Thu Jan 01 00:00:00 1970
System time     : 0.000250000 seconds slow of NTP time
Last offset     : -0.000010000 seconds
Root delay      : 0.001000000 seconds
Root dispersion : 0.000300000 seconds
Leap status     : Not synchronised
"""


class ChronyTrackingTest(unittest.TestCase):
    def test_parses_fast_tracking_and_worst_case_utc_bound(self) -> None:
        parsed = monitor.parse_chronyc_tracking(SAMPLE_CHRONYC_FAST)
        self.assertAlmostEqual(parsed["offset_s"], 0.0001, places=12)
        self.assertAlmostEqual(parsed["last_offset_s"], 0.000012345, places=12)
        self.assertAlmostEqual(parsed["root_delay_s"], 0.002, places=12)
        self.assertAlmostEqual(parsed["root_dispersion_s"], 0.0005, places=12)
        self.assertEqual(parsed["leap_status"], "Normal")
        self.assertIs(parsed["synchronized"], True)
        # |0.0001| + 0.002 / 2 + 0.0005 = 0.0016s = 1.6ms
        self.assertAlmostEqual(parsed["worst_case_utc_bound_s"], 0.0016, places=12)
        self.assertAlmostEqual(parsed["worst_case_utc_bound_ms"], 1.6, places=9)

    def test_parses_slow_offset_and_unsynchronized_leap_status(self) -> None:
        parsed = monitor.parse_chronyc_tracking(SAMPLE_CHRONYC_SLOW_UNSYNC)
        self.assertAlmostEqual(parsed["offset_s"], -0.00025, places=12)
        self.assertAlmostEqual(parsed["last_offset_s"], -0.00001, places=12)
        self.assertEqual(parsed["leap_status"], "Not synchronised")
        self.assertIs(parsed["synchronized"], False)
        # |-0.00025| + 0.001 / 2 + 0.0003 = 0.00105s = 1.05ms
        self.assertAlmostEqual(parsed["worst_case_utc_bound_s"], 0.00105, places=12)
        self.assertAlmostEqual(parsed["worst_case_utc_bound_ms"], 1.05, places=9)

    def test_rejects_missing_required_fields(self) -> None:
        with self.assertRaises(ValueError):
            monitor.parse_chronyc_tracking("System time : 0.001 seconds fast of NTP time\n")

    def test_chrony_status_handles_success_and_failures(self) -> None:
        ok_proc = subprocess.CompletedProcess(
            ["chronyc", "tracking"], 0, stdout=SAMPLE_CHRONYC_FAST, stderr=""
        )
        with mock.patch.object(monitor.subprocess, "run", return_value=ok_proc):
            res = monitor.chrony_status()
        self.assertEqual(res["state"], "ok")
        self.assertAlmostEqual(res["worst_case_utc_bound_ms"], 1.6, places=9)

        with mock.patch.object(monitor.subprocess, "run", side_effect=FileNotFoundError("chronyc")):
            missing = monitor.chrony_status()
        self.assertEqual(missing["state"], "unavailable")
        self.assertEqual(missing["error"], "FileNotFoundError")

        err_proc = subprocess.CompletedProcess(
            ["chronyc", "tracking"], 1, stdout="", stderr="506 Cannot talk to daemon"
        )
        with mock.patch.object(monitor.subprocess, "run", return_value=err_proc):
            down = monitor.chrony_status()
        self.assertEqual(down["state"], "unavailable")
        self.assertIn("506 Cannot talk to daemon", down["error"])


class CgroupCpuStatTest(unittest.TestCase):
    def test_parses_throttling_and_usage_counters(self) -> None:
        text = (
            "usage_usec 9876543\n"
            "user_usec 8000000\n"
            "system_usec 1876543\n"
            "nr_periods 1200\n"
            "nr_throttled 4\n"
            "throttled_usec 25000\n"
        )
        parsed = monitor.parse_cgroup_cpu_stat(text)
        self.assertEqual(parsed["nr_throttled"], 4)
        self.assertEqual(parsed["throttled_usec"], 25000)
        self.assertAlmostEqual(parsed["throttled_ms"], 25.0, places=9)
        self.assertEqual(parsed["nr_periods"], 1200)
        self.assertEqual(parsed["usage_usec"], 9876543)

    def test_parses_unthrottled_root_cpu_stat_without_throttle_keys(self) -> None:
        parsed = monitor.parse_cgroup_cpu_stat("usage_usec 5000\n")
        self.assertEqual(parsed["nr_throttled"], 0)
        self.assertEqual(parsed["throttled_usec"], 0)
        self.assertEqual(parsed["throttled_ms"], 0.0)
        self.assertIsNone(parsed["nr_periods"])

    def test_rejects_empty_or_negative_cpu_stat(self) -> None:
        with self.assertRaises(ValueError):
            monitor.parse_cgroup_cpu_stat("")
        with self.assertRaises(ValueError):
            monitor.parse_cgroup_cpu_stat("nr_throttled -1\n")
        with self.assertRaises(ValueError):
            monitor.parse_cgroup_cpu_stat("bad line format here\n")

    def test_resolves_cgroup_v2_path_and_reads_synthetic_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cg_root = root / "sys_fs_cgroup"
            unit_dir = cg_root / "system.slice" / "aleph-tx-live.service"
            unit_dir.mkdir(parents=True)
            stat_file = unit_dir / "cpu.stat"
            stat_file.write_text("usage_usec 1000\nnr_throttled 2\nthrottled_usec 1500\n", encoding="utf-8")
            proc_cg = root / "self_cgroup"
            proc_cg.write_text("0::/system.slice/aleph-tx-live.service\n", encoding="utf-8")

            resolved = monitor.cgroup_v2_stat_path(cg_root, proc_cg)
            self.assertEqual(resolved, stat_file)
            ok = monitor.cgroup_cpu_status(resolved)
            self.assertEqual(ok["state"], "ok")
            self.assertEqual(ok["nr_throttled"], 2)
            self.assertEqual(ok["throttled_usec"], 1500)

            missing = monitor.cgroup_cpu_status(cg_root / "missing" / "cpu.stat")
            self.assertEqual(missing["state"], "unavailable")


class PrometheusMetricsAndWatchdogTest(unittest.TestCase):
    def test_format_prometheus_metrics_emits_expected_series_and_omits_unknowns(self) -> None:
        text = monitor.format_prometheus_metrics(
            service_map={
                "aleph-tx-feeder": {"ActiveState": "active"},
                "aleph-tx-live": {"ActiveState": "inactive"},
            },
            market_rows=[
                {"venue": "Lighter", "symbol": "BTC", "state": "live"},
                {"venue": "Binance", "symbol": "ETH", "state": "stale"},
            ],
            disk={"free_gib": 42.5},
            clock={"state": "ok", "worst_case_utc_bound_ms": 1.25},
            cpu_stat={"state": "ok", "throttled_ms": 7.5},
            alerts=[{"key": "quote_stale", "severity": "warning", "message": "stale"}],
            summary={"session": {"fills": 11, "net_pnl": -3.75}},
            flywheel={
                "upload_failure_count": 2,
                "seal_failure_count": 1,
                "backoff_active": True,
                "progress": {
                    "queue": {"rejected_count": 1, "rejected_bytes": 12_345, "unavailable": []},
                    "quarantine": {"file_count": 1, "total_bytes": 67_890, "unavailable": False},
                },
            },
        )
        self.assertIn("alephtx_monitor_up 1\n", text)
        self.assertIn('alephtx_monitor_service_active{unit="aleph-tx-feeder"} 1\n', text)
        self.assertIn('alephtx_monitor_service_active{unit="aleph-tx-live"} 0\n', text)
        self.assertIn('alephtx_monitor_markets_total{state="live"} 1\n', text)
        self.assertIn('alephtx_monitor_markets_total{state="stale"} 1\n', text)
        self.assertIn('alephtx_monitor_markets_total{state="waiting"} 0\n', text)
        self.assertIn("alephtx_monitor_disk_free_gib 42.5\n", text)
        self.assertIn("alephtx_monitor_clock_worst_bound_ms 1.25\n", text)
        self.assertIn("alephtx_monitor_cgroup_throttled_ms 7.5\n", text)
        self.assertIn("alephtx_monitor_alerts_active 1\n", text)
        self.assertIn("alephtx_monitor_session_fills 11\n", text)
        self.assertIn("alephtx_monitor_session_net_pnl -3.75\n", text)
        self.assertIn("alephtx_flywheel_upload_failures 2\n", text)
        self.assertIn("alephtx_flywheel_backoff_active 1\n", text)
        self.assertIn("alephtx_flywheel_seal_failures 1\n", text)
        self.assertIn("alephtx_flywheel_rejected_bytes 12345\n", text)
        self.assertIn("alephtx_capture_quarantine_bytes 67890\n", text)

        # Live on-disk progress queue takes precedence over stale journal seal_failure_count.
        live_cleared = monitor.format_prometheus_metrics(
            service_map={},
            market_rows=[],
            disk=None,
            clock={},
            cpu_stat={},
            alerts=[],
            summary=None,
            flywheel={
                "seal_failure_count": 3,
                "progress": {"queue": {"rejected_count": 0, "rejected_bytes": 0, "unavailable": []}},
            },
        )
        self.assertIn("alephtx_flywheel_seal_failures 0\n", live_cleared)
        self.assertIn("alephtx_flywheel_rejected_bytes 0\n", live_cleared)

        # Unavailable probes / unknown PnL stay omitted rather than emitting fake zeroes.
        unknown_text = monitor.format_prometheus_metrics(
            service_map={},
            market_rows=[],
            disk=None,
            clock={"state": "unavailable"},
            cpu_stat={"state": "unavailable"},
            alerts=[],
            summary={"session": {"fills": 0, "net_pnl": None}},
        )
        self.assertIn("alephtx_monitor_up 1\n", unknown_text)
        sample_lines = [line for line in unknown_text.splitlines() if line and not line.startswith("#")]
        self.assertFalse(any(line.startswith("alephtx_monitor_disk_free_gib ") for line in sample_lines))
        self.assertFalse(any(line.startswith("alephtx_monitor_clock_worst_bound_ms ") for line in sample_lines))
        self.assertFalse(any(line.startswith("alephtx_monitor_cgroup_throttled_ms ") for line in sample_lines))
        self.assertFalse(any(line.startswith("alephtx_monitor_session_net_pnl ") for line in sample_lines))

    def test_http_metrics_route_enforces_allowed_host_and_returns_prometheus(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv = monitor.MonitorHTTPServer(("127.0.0.1", 0), monitor.Handler)
            srv.release = {"id": "test"}
            srv.accounts = monitor.Accounts({})
            srv.store = TelemetryStore(str(root / "db.sqlite3"), str(root / "telemetry"))
            srv.alerter = Alerter("")
            port = srv.server_address[1]
            thread = threading.Thread(target=srv.serve_forever, daemon=True)
            thread.start()
            try:
                with (
                    mock.patch.object(
                        monitor,
                        "services",
                        return_value={"aleph-tx-feeder": {"ActiveState": "active"}},
                    ),
                    mock.patch.object(
                        monitor,
                        "markets",
                        return_value=[{"venue": "Lighter", "symbol": "ETH", "state": "live"}],
                    ),
                    mock.patch.object(monitor, "disk_status", return_value={"free_gib": 25.0}),
                    mock.patch.object(
                        monitor,
                        "chrony_status",
                        return_value={"state": "ok", "worst_case_utc_bound_ms": 2.0},
                    ),
                    mock.patch.object(
                        monitor,
                        "cgroup_cpu_status",
                        return_value={"state": "ok", "throttled_ms": 0.5},
                    ),
                    mock.patch.object(
                        monitor,
                        "flywheel_status",
                        return_value={"upload_failure_count": 0, "backoff_active": False},
                    ),
                ):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("GET", "/metrics", headers={"Host": f"127.0.0.1:{port}"})
                    resp = conn.getresponse()
                    body = resp.read().decode("utf-8")
                    ctype = resp.getheader("Content-Type")
                    conn.close()

                    self.assertEqual(resp.status, 200)
                    self.assertEqual(ctype, "text/plain; version=0.0.4; charset=utf-8")
                    self.assertIn("alephtx_monitor_up 1\n", body)
                    self.assertIn('alephtx_monitor_service_active{unit="aleph-tx-feeder"} 1\n', body)
                    self.assertIn("alephtx_monitor_disk_free_gib 25.0\n", body)

                    # DNS-rebinding guard rejects non-loopback Host headers.
                    evil_conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    evil_conn.request("GET", "/metrics", headers={"Host": "evil.example:8765"})
                    evil_resp = evil_conn.getresponse()
                    evil_resp.read()
                    evil_conn.close()
                    self.assertEqual(evil_resp.status, 403)
            finally:
                srv.shutdown()
                srv.server_close()
                thread.join(timeout=2)

    def test_sd_notify_over_mock_unix_dgram_socket(self) -> None:
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NOTIFY_SOCKET", None)
            self.assertFalse(monitor.sd_notify(b"READY=1"))

        self.assertEqual(monitor.sd_notify_address("@aleph-notify"), b"\x00aleph-notify")

        with tempfile.TemporaryDirectory(dir="/tmp") as td:
            sock_path = os.path.join(td, "notify.sock")
            rx = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            rx.bind(sock_path)
            rx.settimeout(2.0)
            try:
                with mock.patch.dict(os.environ, {"NOTIFY_SOCKET": sock_path, "WATCHDOG_USEC": "4000000"}):
                    self.assertAlmostEqual(monitor.watchdog_interval_seconds(), 2.0, places=6)
                    self.assertTrue(monitor.sd_notify(b"READY=1"))
                    self.assertEqual(rx.recv(128), b"READY=1")

                    stop_ev, wd_thread = monitor.start_watchdog_thread(interval=0.02)
                    try:
                        msg = rx.recv(128)
                    finally:
                        stop_ev.set()
                        wd_thread.join(timeout=2)
                    self.assertEqual(msg, b"WATCHDOG=1")

                    # Gated watchdog stays silent when liveness_fn returns False.
                    stalled_ev, stalled_th = monitor.start_watchdog_thread(
                        interval=0.01, liveness_fn=lambda: False
                    )
                    try:
                        rx.settimeout(0.06)
                        with self.assertRaises(socket.timeout):
                            rx.recv(128)
                    finally:
                        stalled_ev.set()
                        stalled_th.join(timeout=2)
            finally:
                rx.close()


class FlywheelMonitorTest(unittest.TestCase):
    def test_parse_flywheel_journal_prefers_latest_summary_and_trailing_errors(self) -> None:
        err_line = json.dumps({
            "event": "drive_handoff_failed",
            "capture": "bulk.ndjson.gz",
            "operation": "copyto",
            "artifact": "archive",
            "reason": "rate_limit",
            "retry_not_before": 1796525238,
        })
        log = (
            '{\n'
            '  "available_bytes": 44000000000,\n'
            '  "drive_deferred_count": 0,\n'
            '  "drive_rate_limit_count": 0,\n'
            '  "upload_failure_count": 0\n'
            '}\n'
            f'{err_line}\n'
        )
        parsed = monitor.parse_flywheel_journal(log)
        self.assertEqual(parsed["upload_failure_count"], 1)
        self.assertEqual(parsed["drive_rate_limit_count"], 1)
        self.assertEqual(parsed["last_error"]["reason"], "rate_limit")

        recovered_log = log + """\
{
  "available_bytes": 48000000000,
  "drive_deferred_count": 0,
  "drive_rate_limit_count": 0,
  "upload_failure_count": 0
}
"""
        recovered = monitor.parse_flywheel_journal(recovered_log)
        self.assertEqual(recovered["upload_failure_count"], 0)
        self.assertEqual(recovered["drive_rate_limit_count"], 0)
        self.assertNotIn("last_error", recovered)

    def setUp(self) -> None:
        monitor._reset_flywheel_state_cache()

    def tearDown(self) -> None:
        monitor._reset_flywheel_state_cache()

    def test_flywheel_status_reads_backoff_checkpoint(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cap_dir = Path(td)
            (cap_dir / ".flywheel_drive_backoff.json").write_text(
                '{"destination":"abc","consecutive":1,"until":1796525238}',
                encoding="utf-8",
            )
            ok_proc = subprocess.CompletedProcess(["journalctl"], 0, stdout='{"upload_failure_count": 1}\n', stderr="")
            with mock.patch.object(monitor.subprocess, "run", return_value=ok_proc):
                active = monitor.flywheel_status(cap_dir, now=1796525000.0)
                expired = monitor.flywheel_status(cap_dir, now=1796525300.0)
            self.assertTrue(active["backoff_active"])
            self.assertEqual(active["backoff_consecutive"], 1)
            self.assertEqual(active["upload_failure_count"], 1)
            self.assertEqual(active["retry_not_before_utc"], "2026-12-06T02:47:18Z")
            self.assertFalse(expired["backoff_active"])

    def test_transient_journal_and_backoff_errors_preserve_state_and_omit_unknown_prom(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cap_dir = Path(td)
            checkpoint = '{"until": 1796525200, "consecutive": 2}'
            failed_proc = subprocess.CompletedProcess(
                ["journalctl"], 0, stdout='{"upload_failure_count": 1, "drive_deferred_count": 2}\n', stderr=""
            )
            clean_proc = subprocess.CompletedProcess(
                ["journalctl"], 0, stdout='{"upload_failure_count": 0, "drive_deferred_count": 0}\n', stderr=""
            )

            # Cold-start unreadable checkpoint -> backoff_active is None and omitted from Prometheus.
            with (
                mock.patch.object(Path, "read_text", side_effect=PermissionError("denied")),
                mock.patch.object(monitor.subprocess, "run", return_value=clean_proc),
            ):
                cold_unknown = monitor.flywheel_status(cap_dir, now=1796525000.0)
            self.assertIsNone(cold_unknown["backoff_active"])
            self.assertEqual(cold_unknown["backoff_state"], "unavailable")
            prom_cold = monitor.format_prometheus_metrics(
                service_map={},
                market_rows=[],
                disk={"state": "unavailable", "free_gib": 10.0},
                clock={"state": "unavailable"},
                cpu_stat={"state": "unavailable"},
                alerts=[],
                summary=None,
                flywheel=cold_unknown,
            )
            prom_samples = [
                line for line in prom_cold.splitlines() if line and not line.startswith("#")
            ]
            self.assertFalse(any(line.startswith("alephtx_flywheel_backoff_active ") for line in prom_samples))
            self.assertFalse(any(line.startswith("alephtx_monitor_disk_free_gib ") for line in prom_samples))

            # Confirmed failure + active backoff preserved across transient TimeoutExpired & PermissionError.
            with (
                mock.patch.object(Path, "read_text", side_effect=[checkpoint, PermissionError("denied")]),
                mock.patch.object(
                    monitor.subprocess,
                    "run",
                    side_effect=[failed_proc, subprocess.TimeoutExpired(["journalctl"], 2)],
                ),
            ):
                confirmed = monitor.flywheel_status(cap_dir, now=1796525000.0)
                during_fault = monitor.flywheel_status(cap_dir, now=1796525100.0)
            self.assertEqual(confirmed["upload_failure_count"], 1)
            self.assertTrue(confirmed["backoff_active"])
            self.assertEqual(during_fault["upload_failure_count"], 1)
            self.assertTrue(during_fault["backoff_active"])
            self.assertEqual(during_fault["journal_state"], "unavailable")
            self.assertEqual(during_fault["backoff_state"], "unavailable")

            # Past confirmed deadline, unreadable backoff file expires cleanly while still reporting state.
            with (
                mock.patch.object(Path, "read_text", side_effect=PermissionError("denied")),
                mock.patch.object(monitor.subprocess, "run", return_value=clean_proc),
            ):
                past_deadline = monitor.flywheel_status(cap_dir, now=1796525300.0)
            self.assertFalse(past_deadline["backoff_active"])
            self.assertTrue(past_deadline["backoff_expired_by_deadline"])
            self.assertEqual(past_deadline["upload_failure_count"], 0)

    def test_disk_status_returns_unavailable_without_fallback_mount(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            capture = Path(td) / "capture"
            fallback = Path(td) / "fallback"
            capture.mkdir()
            fallback.mkdir()
            with mock.patch.object(monitor.shutil, "disk_usage", side_effect=OSError("io error")) as mock_du:
                status = monitor.disk_status((capture, fallback))
            self.assertEqual(mock_du.call_count, 1)
            assert status is not None
            self.assertEqual(status["state"], "unavailable")
            self.assertEqual(status["path"], str(capture))
            self.assertNotIn("free_gib", status)

    def test_parse_flywheel_journal_handles_nested_shipped_objects_and_alert(self) -> None:
        journal = json.dumps(
            {
                "shipped": [{"capture": "tokyo-rwa-w47.ndjson.gz", "bytes": 12345}],
                "upload_failure_count": 2,
                "seal_failure_count": 3,
                "drive_rate_limit_count": 0,
                "drive_deferred_count": 1,
                "available_bytes": 50_000_000_000,
            },
            indent=2,
        )
        parsed = monitor.parse_flywheel_journal(journal)
        self.assertEqual(parsed.get("upload_failure_count"), 2)
        self.assertEqual(parsed.get("seal_failure_count"), 3)
        self.assertEqual(parsed.get("drive_deferred_count"), 1)
        self.assertEqual(parsed.get("available_bytes"), 50_000_000_000)

        active_alerts = evaluate(
            {
                "services": {"aleph-tx-flywheel": {"active": True}},
                "disk": {"state": "ok", "free_gib": 50.0, "used_pct": 50.0},
                "clock": {"synchronized": True, "offset_ms": 0.1},
                "flywheel": {
                    **parsed,
                    "journal_state": "ok",
                    "backoff_active": False,
                },
            },
            {},
            1_796_525_000_000,
        )
        self.assertIn("flywheel_upload_failed", {a["key"] for a in active_alerts})

    def test_alert_pass_forwards_account_snapshots_for_naked_exposure(self):
        fake_store = mock.MagicMock()
        fake_store.alert_summary.return_value = {}
        fake_accounts = mock.MagicMock()
        fake_accounts.snapshots = {
            "Arcus": {"state": "ready", "positions": [{"symbol": "MU-USD", "size": "0.02"}]},
            "Lighter": {"state": "ready", "positions": []},
        }
        alerter = Alerter("")
        with (
            mock.patch.object(monitor, "services", return_value={"aleph-tx-feeder": {"ActiveState": "active"}}),
            mock.patch.object(monitor, "markets", return_value=[]),
            mock.patch.object(monitor, "disk_status", return_value={"state": "ok", "path": "/", "free_gib": 50.0}),
            mock.patch.object(
                monitor,
                "flywheel_status",
                return_value={"backoff_active": False, "upload_failure_count": 0},
            ),
        ):
            active = monitor.run_alert_pass(
                fake_store,
                alerter,
                fake_accounts,
                now_ms=1_796_525_000_000,
            )
        self.assertEqual([(a["key"], a["severity"]) for a in active], [("naked_exposure_MU", "critical")])

    def test_account_poller_tracks_and_resets_consecutive_errors(self) -> None:
        with mock.patch.dict("os.environ", {"ALEPH_MONITOR_LIGHTER_INDEX": "101"}, clear=False):
            poller = monitor.Accounts()

        def failing_fetch(_acct: str):
            raise RuntimeError("boom")

        snap1 = poller.poll_once("Lighter", "101", failing_fetch)
        self.assertEqual(snap1["state"], "error")
        self.assertEqual(snap1["consecutive_errors"], 1)
        snap2 = poller.poll_once("Lighter", "101", failing_fetch)
        self.assertEqual(snap2["consecutive_errors"], 2)

        snap_ok = poller.poll_once("Lighter", "101", lambda _acct: [])
        self.assertEqual(snap_ok["state"], "ready")
        self.assertNotIn("consecutive_errors", snap_ok)

        snap3 = poller.poll_once("Lighter", "101", failing_fetch)
        self.assertEqual(snap3["consecutive_errors"], 1)


class LiveStopScopeTest(unittest.TestCase):
    def test_changed_confirmation_scope_is_rejected_before_systemctl(self) -> None:
        handler = mock.Mock(path="/api/live/stop", headers={
            "X-Aleph-Control": "test", "X-Aleph-Expected-Units": "previous-test-unit",
        })
        with mock.patch.object(monitor, "CONTROL_TOKEN", "test"), mock.patch.object(monitor, "stop_live") as stop:
            monitor.Handler.do_POST(handler)
            stop.assert_not_called()
            self.assertEqual(handler.json.call_args.args[1], 409)
            handler.headers["X-Aleph-Expected-Units"] = ",".join(u["unit"] for u in monitor.live_units())
            monitor.Handler.do_POST(handler)
            stop.assert_called_once_with()
            self.assertEqual(handler.json.call_args.args[1], 202)

    def test_status_route_reports_every_live_unit(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv = monitor.MonitorHTTPServer(("127.0.0.1", 0), monitor.Handler)
            srv.release = {"id": "test"}
            srv.accounts = monitor.Accounts({})
            srv.store = TelemetryStore(str(root / "db.sqlite3"), str(root / "telemetry"))
            srv.alerter = Alerter("")
            port = srv.server_address[1]
            thread = threading.Thread(target=srv.serve_forever, daemon=True)
            thread.start()
            try:
                with (
                    mock.patch.object(
                        monitor,
                        "services",
                        return_value={"aleph-tx-live": {"ActiveState": "active"}},
                    ),
                    mock.patch.object(monitor, "markets", return_value=[]),
                    mock.patch.object(monitor, "disk_status", return_value={"free_gib": 25.0}),
                    mock.patch.object(monitor, "chrony_status", return_value={"state": "ok"}),
                    mock.patch.object(monitor, "cgroup_cpu_status", return_value={"state": "ok"}),
                    mock.patch.object(monitor, "flywheel_status", return_value={}),
                ):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("GET", "/api/status", headers={"Host": f"127.0.0.1:{port}"})
                    resp = conn.getresponse()
                    body = resp.read().decode("utf-8")
                    conn.close()

                self.assertEqual(resp.status, 200)
                payload = json.loads(body)
                live_units = payload["live_units"]
                self.assertEqual(len(live_units), 4)
                self.assertEqual(
                    [entry["unit"] for entry in live_units],
                    [unit.removesuffix(".service") for unit in monitor.LIVE_UNITS],
                )
                self.assertTrue(all(entry["label"] for entry in live_units))
            finally:
                srv.shutdown()
                srv.server_close()
                thread.join(timeout=2)

    def test_stop_live_stops_every_live_unit(self) -> None:
        ok_proc = subprocess.CompletedProcess(["systemctl"], 0, stdout="", stderr="")
        with mock.patch.object(monitor.subprocess, "run", return_value=ok_proc) as run:
            receipt_units = monitor.stop_live()
        argv = run.call_args.args[0]
        self.assertEqual(argv[:3], ["systemctl", "stop", "--no-block"])
        self.assertEqual(argv[3:], list(monitor.LIVE_UNITS))
        self.assertEqual([u["unit"] for u in receipt_units], [u.removesuffix(".service") for u in argv[3:]])
        self.assertEqual(len(argv[3:]), 4)

        denied = subprocess.CompletedProcess(["systemctl"], 1, stdout="", stderr="Access denied")
        with mock.patch.object(monitor.subprocess, "run", return_value=denied):
            with self.assertRaises(PermissionError):
                monitor.stop_live()


if __name__ == "__main__":
    unittest.main()
