"""Offline unit tests for deploy/oasis/monitor.py read-only probes."""

import http.client
import json
import os
import socket
import struct
import subprocess
import tempfile
import threading
import time
import unittest
import zlib
from pathlib import Path
from unittest import mock

if __package__:
    from . import monitor
    from .alerts import QUOTE_STALE_MS, Alerter, evaluate
    from .telemetry_store import TelemetryStore
else:
    import monitor
    from alerts import QUOTE_STALE_MS, Alerter, evaluate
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
    def test_session_gauges_never_export_shadow_or_testnet_values(self) -> None:
        for exchange, network in (("lighter", "Testnet"), ("lighter_shadow", "Mainnet"),
                                  ("lighter_robinhood_shadow", None)):
            text = monitor.format_prometheus_metrics(
                service_map={}, market_rows=[], disk=None, clock={}, cpu_stat={}, alerts=[],
                summary={"session": {"fills": 11, "net_pnl": 1.5, "network": network, "exchange": exchange}},
            )
            self.assertFalse(any(line.startswith("alephtx_monitor_session_") for line in text.splitlines()))
            self.assertIn("alephtx_monitor_up 1", text)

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
        stamp = "2026-12-06T02:43:20+00:00"
        fake_accounts.snapshots = {
            "Arcus": {"state": "ready", "as_of": stamp, "positions": [{"symbol": "MU-USD", "size": "0.02"}]},
            "Lighter": {"state": "ready", "as_of": stamp, "positions": []},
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
                self.assertEqual(len(live_units), 8)
                self.assertEqual(
                    [entry["unit"] for entry in live_units],
                    [unit.removesuffix(".service") for unit in monitor.LIVE_UNITS],
                )
                self.assertTrue(all(entry["label"] for entry in live_units))
                self.assertIn("depth", payload)
                self.assertIsInstance(payload["depth"], list)
                self.assertEqual(payload["ingest_health"], {"corrupt_lines": 0, "truncated_files": 0})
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
        self.assertEqual(len(argv[3:]), 8)

        denied = subprocess.CompletedProcess(["systemctl"], 1, stdout="", stderr="Access denied")
        with mock.patch.object(monitor.subprocess, "run", return_value=denied):
            with self.assertRaises(PermissionError):
                monitor.stop_live()


def _write_depth_shm_file(
    path: Path,
    *,
    magic: bytes = monitor.DEPTH_MAGIC_V12,
    slots: list[tuple[int, int, int, int, int, int, list[tuple[float, float]], list[tuple[float, float]]]]
    | None = None,
) -> None:
    """Create a synthetic binary depth SHM file matching `crates/aleph-abi/src/depth.rs`."""
    total_size = monitor.DEPTH_HEADER_SIZE + monitor.NUM_SYMBOLS * monitor.NUM_EXCHANGES * monitor.DEPTH_SLOT.size
    with path.open("wb") as fh:
        fh.truncate(total_size)
        fh.seek(monitor.DEPTH_MAGIC_OFFSET)
        fh.write(magic)
        for slot_sym, slot_ex, seq, hdr_ex, hdr_sym, ts_ns, bids, asks in slots or []:
            padded_bids = list(bids[:5]) + [(0.0, 0.0)] * (5 - len(bids[:5]))
            padded_asks = list(asks[:5]) + [(0.0, 0.0)] * (5 - len(asks[:5]))
            flat = [v for pair in (*padded_bids, *padded_asks) for v in pair]
            raw = monitor.DEPTH_SLOT.pack(seq, hdr_ex, hdr_sym, 0, ts_ns, *flat)
            offset = monitor.DEPTH_HEADER_SIZE + (slot_sym * monitor.NUM_EXCHANGES + slot_ex) * monitor.DEPTH_SLOT.size
            fh.seek(offset)
            fh.write(raw)


class ShmDepthReaderTest(unittest.TestCase):
    def test_depth_abi_constants_match_rust_and_go_layout(self) -> None:
        self.assertEqual(monitor.DEPTH_HEADER_SIZE, 16384)
        self.assertEqual(monitor.DEPTH_SLOT.size, 256)
        self.assertEqual(monitor.DEPTH_MAGIC_OFFSET, 16384 + 184)
        self.assertEqual(monitor.DEPTH_MAGIC_V12, b"ALEPHTX_DEP_V12\x00")

    def test_reads_valid_top5_and_ignores_zero_price_levels(self) -> None:
        now_ns = 1_796_525_000_000_000_000
        live_ts = now_ns - 250_000_000  # 250ms old
        stale_ts = now_ns - 20_000_000_000  # 20s old
        bids = [(3000.0, 1.5), (2999.5, 2.0), (2999.0, 3.0), (2998.5, 4.0), (2998.0, 5.0)]
        asks = [(3000.5, 1.2), (3001.0, 2.5), (3001.5, 3.5)]  # 2 empty trailing levels
        with tempfile.TemporaryDirectory() as td:
            shm_path = Path(td) / "aleph-depth"
            _write_depth_shm_file(
                shm_path,
                slots=[
                    (1002, 2, 4, 2, 1002, live_ts, bids, asks),
                    (1001, 1, 2, 1, 1001, stale_ts, [(90000.0, 0.5)], [(90010.0, 0.4)]),
                ],
            )
            fd = os.open(shm_path, os.O_RDONLY)
            try:
                live = monitor.read_depth(fd, 2, 1002, now_ns)
                self.assertIsNotNone(live)
                assert live is not None
                self.assertEqual(live["state"], "live")
                self.assertEqual(live["age_ms"], 250)
                self.assertAlmostEqual(live["mid"], 3000.25)
                self.assertEqual(len(live["bids"]), 5)
                self.assertEqual(len(live["asks"]), 3)
                self.assertEqual(live["bids"][0], {"price": 3000.0, "size": 1.5})
                self.assertEqual(live["asks"][-1], {"price": 3001.5, "size": 3.5})

                stale = monitor.read_depth(fd, 1, 1001, now_ns)
                self.assertIsNotNone(stale)
                assert stale is not None
                self.assertEqual(stale["state"], "stale")
                self.assertEqual(stale["age_ms"], 20000)
            finally:
                os.close(fd)

    def test_rejects_unordered_duplicates_and_partially_empty_depth_levels(self) -> None:
        now_ns = 20_000_000_000
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "depth"
            cases: list[tuple[list[tuple[float, float]], list[tuple[float, float]]]] = [
                ([(98, 1), (99, 1)], [(101, 1)]),
                ([(99, 1)], [(101, 1), (101, 2)]),
                ([(99, 1), (0, 0), (98, 1)], [(101, 1)]),
                ([(99, 1)], [(101, 1), (102, 0)]),
            ]
            for bids, asks in cases:
                with self.subTest(bids=bids, asks=asks):
                    _write_depth_shm_file(path, slots=[(1002, 2, 2, 2, 1002, now_ns, bids, asks)])
                    with path.open("rb") as stream:
                        self.assertIsNone(monitor.read_depth(stream.fileno(), 2, 1002, now_ns))

    def test_rejects_odd_seqlock_torn_read_identity_mismatch_and_bad_magic(self) -> None:
        now_ns = 1_796_525_000_000_000_000
        ts = now_ns - 100_000_000
        with tempfile.TemporaryDirectory() as td:
            shm_path = Path(td) / "aleph-depth"
            _write_depth_shm_file(
                shm_path,
                slots=[
                    (1002, 2, 5, 2, 1002, ts, [(3000.0, 1.0)], [(3001.0, 1.0)]),  # odd seqlock
                    (1002, 1, 4, 2, 1002, ts, [(3000.0, 1.0)], [(3001.0, 1.0)]),  # wrong exchange_id in header
                    (1001, 2, 4, 2, 1001, 0, [(90000.0, 1.0)], [(90001.0, 1.0)]),  # timestamp_ns == 0
                    (1001, 1, 4, 1, 1001, ts, [(90000.0, 1.0)], [(90001.0, 1.0)]),  # valid for torn-read mock
                ],
            )
            fd = os.open(shm_path, os.O_RDONLY)
            try:
                self.assertIsNone(monitor.read_depth(fd, 2, 1002, now_ns))
                self.assertIsNone(monitor.read_depth(fd, 1, 1002, now_ns))
                self.assertIsNone(monitor.read_depth(fd, 2, 1001, now_ns))

                # Simulate a torn seqlock where after != before on every retry.
                real_pread = os.pread
                call_idx = [0]

                def torn_pread(target_fd: int, size: int, offset: int) -> bytes:
                    data = real_pread(target_fd, size, offset)
                    if size == monitor.SEQUENCE.size:
                        call_idx[0] += 1
                        if call_idx[0] % 2 == 0:
                            return struct.pack("<I", 6)
                    return data

                with mock.patch.object(monitor.os, "pread", side_effect=torn_pread):
                    self.assertIsNone(monitor.read_depth(fd, 1, 1001, now_ns, verify_magic=False))
            finally:
                os.close(fd)

            bad_magic_path = Path(td) / "aleph-depth-bad-magic"
            _write_depth_shm_file(
                bad_magic_path,
                magic=b"ALEPHTX_DEP_V11\x00",
                slots=[(1002, 2, 4, 2, 1002, ts, [(3000.0, 1.0)], [(3001.0, 1.0)])],
            )
            fd_bad = os.open(bad_magic_path, os.O_RDONLY)
            try:
                self.assertFalse(monitor.verify_depth_magic(fd_bad))
                self.assertIsNone(monitor.read_depth(fd_bad, 2, 1002, now_ns))
            finally:
                os.close(fd_bad)

    def test_depth_books_handles_missing_file_and_bbo_only_binance(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            missing = Path(td) / "does-not-exist"
            with mock.patch.object(monitor, "DEPTH", str(missing)):
                rows = monitor.depth_books(config_path=Path(td) / "no-feeder.toml")
            by_key = {(r["venue"], r["symbol"]): r for r in rows}
            self.assertEqual(by_key[("Binance", "ETH")]["state"], "bbo_only")
            self.assertEqual(by_key[("Lighter", "ETH")]["state"], "unavailable")

            shm_path = Path(td) / "aleph-depth"
            now_ns = time.time_ns()
            _write_depth_shm_file(
                shm_path,
                slots=[
                    (1002, 2, 2, 2, 1002, now_ns - 50_000_000, [(3000.0, 2.0)], [(3000.5, 1.5)]),
                ],
            )
            with mock.patch.object(monitor, "DEPTH", str(shm_path)):
                rows_live = monitor.depth_books(config_path=Path(td) / "no-feeder.toml")
            by_key_live = {(r["venue"], r["symbol"]): r for r in rows_live}
            self.assertEqual(by_key_live[("Lighter", "ETH")]["state"], "live")
            self.assertEqual(len(by_key_live[("Lighter", "ETH")]["bids"]), 1)
            self.assertEqual(by_key_live[("Hyperliquid", "ETH")]["state"], "waiting")
            self.assertEqual(by_key_live[("Binance", "ETH")]["state"], "bbo_only")


def _write_matrix_shm_file(
    path: Path,
    slots: list[tuple[int, int, int, int, float, float, float, float]],
) -> None:
    """Create a synthetic binary BBO matrix SHM file matching `feeder/shm/matrix.go`."""
    total_size = monitor.NUM_SYMBOLS * 8 + monitor.NUM_SYMBOLS * monitor.NUM_EXCHANGES * monitor.BBO.size
    with path.open("wb") as fh:
        fh.truncate(total_size)
        for symbol_id, exchange_id, seq, ts_ns, bid, bid_sz, ask, ask_sz in slots:
            raw = monitor.BBO.pack(seq, 1, exchange_id, symbol_id, ts_ns, bid, bid_sz, ask, ask_sz)
            offset = monitor.NUM_SYMBOLS * 8 + (symbol_id * monitor.NUM_EXCHANGES + exchange_id) * monitor.BBO.size
            fh.seek(offset)
            fh.write(raw)


def _start_test_server(
    root: Path,
    **server_kwargs: object,
) -> tuple[monitor.MonitorHTTPServer, int, threading.Thread]:
    srv = monitor.MonitorHTTPServer(("127.0.0.1", 0), monitor.Handler, **server_kwargs)  # type: ignore[arg-type]
    srv.release = {"id": "test"}
    srv.accounts = monitor.Accounts({})
    srv.store = TelemetryStore(str(root / "db.sqlite3"), str(root / "telemetry"))
    srv.alerter = Alerter("")
    port = srv.server_address[1]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, port, thread


def _read_sse_frame(resp: http.client.HTTPResponse) -> str:
    lines: list[str] = []
    while True:
        raw = resp.readline()
        if not raw:
            raise EOFError(f"SSE stream closed before frame boundary; partial={lines!r}")
        line = raw.decode("utf-8").rstrip("\r\n")
        if line == "":
            if lines:
                return "\n".join(lines)
            continue
        lines.append(line)


class DashboardApiTest(unittest.TestCase):
    def test_invalid_ranges_are_client_errors_not_server_disconnects(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            server, port, thread = _start_test_server(Path(tmp))
            try:
                for query in ("pnl?since=-1", "fills?before=9223372036854775808",
                              "hedge_fills?before=bad", "basis_fills?before_offset=1.5"):
                    with self.subTest(query=query):
                        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
                        try:
                            conn.request("GET", "/api/" + query)
                            response = conn.getresponse()
                            self.assertEqual(response.status, 400)
                            self.assertIn("invalid", json.loads(response.read())["error"])
                        finally:
                            conn.close()
            finally:
                server.shutdown()
                server.server_close()
                server.store.db.close()
                thread.join(timeout=2)

    def test_disk_severity_uses_exact_bytes_and_the_capture_threshold(self) -> None:
        gib = 1 << 30
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(monitor, "CAPTURE_DIR", tmp):
            for free, severity in ((41 * gib, "ok"), (41 * gib - 1, "warning"),
                                   (3 * gib, "warning"), (3 * gib - 1, "critical")):
                usage = mock.Mock(free=free, total=100 * gib)
                with mock.patch.object(monitor.shutil, "disk_usage", return_value=usage):
                    disk = monitor.disk_status((tmp,))
                    assert disk is not None
                    self.assertEqual(disk["severity"], severity)
                    self.assertEqual(disk["free_gib"], round(free / gib, 2))
                    self.assertEqual(monitor.disk_severity(30, None, capture=False)[0], "ok")

    def test_journal_failure_is_not_an_empty_success(self) -> None:
        result = subprocess.CompletedProcess([], 1, stdout="", stderr="synthetic failure")
        with mock.patch.object(monitor.subprocess, "run", return_value=result):
            with self.assertRaisesRegex(OSError, "status 1"):
                monitor.journal_tail("aleph-tx-monitor", 10)


class SecurityHardeningAndControlTest(unittest.TestCase):
    EXPECTED_CSP = (
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; "
        "img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; "
        "object-src 'none'; base-uri 'self'; form-action 'none'"
    )

    def _assert_security_headers(self, resp: http.client.HTTPResponse) -> None:
        self.assertEqual(resp.getheader("X-Frame-Options"), "DENY")
        self.assertEqual(resp.getheader("X-Content-Type-Options"), "nosniff")
        self.assertEqual(resp.getheader("Referrer-Policy"), "no-referrer")
        self.assertEqual(resp.getheader("Content-Security-Policy"), self.EXPECTED_CSP)

    def test_security_headers_on_status_html_and_error_responses(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            static_dir = root / "dist"
            static_dir.mkdir()
            (static_dir / "index.html").write_text("<!doctype html><html><body>ok</body></html>", encoding="utf-8")
            srv, port, thread = _start_test_server(root)
            try:
                with (
                    mock.patch.object(monitor, "STATIC", static_dir.resolve()),
                    mock.patch.object(monitor, "services", return_value={}),
                    mock.patch.object(monitor, "markets", return_value=[]),
                    mock.patch.object(monitor, "depth_books", return_value=[]),
                    mock.patch.object(monitor, "disk_status", return_value={"state": "ok"}),
                    mock.patch.object(monitor, "chrony_status", return_value={"state": "ok"}),
                    mock.patch.object(monitor, "cgroup_cpu_status", return_value={"state": "ok"}),
                    mock.patch.object(monitor, "flywheel_status", return_value={}),
                ):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("GET", "/api/status", headers={"Host": f"127.0.0.1:{port}"})
                    resp = conn.getresponse()
                    resp.read()
                    conn.close()
                    self.assertEqual(resp.status, 200)
                    self._assert_security_headers(resp)

                    html_conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    html_conn.request("GET", "/", headers={"Host": f"127.0.0.1:{port}"})
                    html_resp = html_conn.getresponse()
                    html_body = html_resp.read().decode("utf-8")
                    html_conn.close()
                    self.assertEqual(html_resp.status, 200)
                    self.assertIn("<body>ok</body>", html_body)
                    self._assert_security_headers(html_resp)

                    err_conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    err_conn.request("GET", "/api/status", headers={"Host": "evil.example:8765"})
                    err_resp = err_conn.getresponse()
                    err_resp.read()
                    err_conn.close()
                    self.assertEqual(err_resp.status, 403)
                    self._assert_security_headers(err_resp)
            finally:
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)

    def test_stop_post_requires_non_empty_expected_units_header(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv, port, thread = _start_test_server(root)
            try:
                with (
                    mock.patch.object(monitor, "CONTROL_TOKEN", "secret-token"),
                    mock.patch.object(monitor, "stop_live") as stop,
                ):
                    for headers in (
                        {"Host": f"127.0.0.1:{port}", "X-Aleph-Control": "secret-token"},
                        {
                            "Host": f"127.0.0.1:{port}",
                            "X-Aleph-Control": "secret-token",
                            "X-Aleph-Expected-Units": "   ",
                        },
                    ):
                        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                        conn.request("POST", "/api/live/stop", headers=headers)
                        resp = conn.getresponse()
                        body = json.loads(resp.read().decode("utf-8"))
                        conn.close()
                        self.assertEqual(resp.status, 400)
                        self.assertIn("X-Aleph-Expected-Units", body["error"])
                        self._assert_security_headers(resp)
                    stop.assert_not_called()
            finally:
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)

    def test_connection_semaphore_saturation_returns_503_and_timeout_reaps_stalled_client(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv, port, thread = _start_test_server(
                root,
                max_connections=1,
                request_timeout_s=0.35,
            )
            stalled: socket.socket | None = None
            try:
                # Hold the single allowed connection slot with a slowloris/stalled socket.
                stalled = socket.create_connection(("127.0.0.1", port), timeout=2.0)
                stalled.sendall(b"GET /api/status ")
                # Wait briefly until the server thread has acquired the semaphore.
                deadline = time.monotonic() + 1.0
                while time.monotonic() < deadline:
                    if not srv._conn_sem.acquire(blocking=False):
                        break
                    srv._conn_sem.release()
                    time.sleep(0.01)

                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
                conn.request("GET", "/api/research/coverage", headers={"Host": f"127.0.0.1:{port}"})
                resp = conn.getresponse()
                body = json.loads(resp.read().decode("utf-8"))
                conn.close()
                self.assertEqual(resp.status, 503)
                self.assertEqual(resp.getheader("Retry-After"), "1")
                self.assertIn("error", body)
                self._assert_security_headers(resp)

                # Even while _conn_sem is saturated by a stalled client, emergency POST /api/live/stop succeeds.
                with (
                    mock.patch.object(monitor, "CONTROL_TOKEN", "secret-token"),
                    mock.patch.object(
                        monitor,
                        "live_units",
                        return_value=[{"unit": "aleph-tx-live", "active": True}],
                    ),
                    mock.patch.object(monitor, "stop_live", return_value=["aleph-tx-live"]) as stop_fn,
                ):
                    stop_conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
                    stop_conn.request(
                        "POST",
                        "/api/live/stop",
                        headers={
                            "Host": f"127.0.0.1:{port}",
                            "X-Aleph-Control": "secret-token",
                            "X-Aleph-Expected-Units": "aleph-tx-live",
                        },
                    )
                    stop_resp = stop_conn.getresponse()
                    stop_body = json.loads(stop_resp.read().decode("utf-8"))
                    stop_conn.close()
                    self.assertEqual(stop_resp.status, 202)
                    self.assertTrue(stop_body["ok"])
                    stop_fn.assert_called_once()

                # After request_timeout_s elapses, the stalled socket is closed and the slot recovers.
                stalled.settimeout(1.5)
                self.assertEqual(stalled.recv(1024), b"")

                ok_conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
                ok_conn.request("GET", "/api/research/coverage", headers={"Host": f"127.0.0.1:{port}"})
                ok_resp = ok_conn.getresponse()
                ok_resp.read()
                ok_conn.close()
                self.assertEqual(ok_resp.status, 200)
            finally:
                if stalled is not None:
                    stalled.close()
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)


class BookStreamSseTest(unittest.TestCase):
    def test_late_subscriber_gets_current_age_without_replaying_old_frame(self) -> None:
        age = 10
        hub = monitor.BookStreamHub(interval_s=0.02, markets_fn=lambda: [{"age_ms": age}], depth_fn=list)
        self.addCleanup(hub.close)
        first = hub.subscribe()
        assert first is not None
        frame = first.get(timeout=2)
        assert frame is not None
        self.assertIn(b'"age_ms":10', frame)
        age = 900
        second = hub.subscribe()
        assert second is not None
        fresh = second.get(timeout=2)
        assert fresh is not None
        self.assertIn(b'"age_ms":900', fresh)
        self.assertTrue(first.empty())


    def test_sse_streams_initial_and_updated_shm_frames_with_zero_subprocesses(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            matrix_path = root / "aleph-matrix"
            depth_path = root / "aleph-depth"
            no_cfg = root / "no-feeder.toml"
            now_ns = time.time_ns()
            _write_matrix_shm_file(
                matrix_path,
                [(1002, 2, 2, now_ns - 50_000_000, 3000.0, 2.0, 3000.5, 1.5)],
            )
            _write_depth_shm_file(
                depth_path,
                slots=[(1002, 2, 2, 2, 1002, now_ns - 50_000_000, [(3000.0, 2.0)], [(3000.5, 1.5)])],
            )
            srv, port, thread = _start_test_server(
                root,
                book_stream_interval_s=0.05,
                book_stream_keepalive_s=10.0,
                max_sse_clients=2,
            )
            try:
                with (
                    mock.patch.object(monitor, "MATRIX", str(matrix_path)),
                    mock.patch.object(monitor, "DEPTH", str(depth_path)),
                    mock.patch.object(monitor, "FEEDER_CONFIG", str(no_cfg)),
                    mock.patch.object(
                        monitor.subprocess,
                        "run",
                        side_effect=AssertionError("subprocess.run forbidden in /api/stream/book"),
                    ) as sub_run,
                    mock.patch.object(
                        monitor.subprocess,
                        "Popen",
                        side_effect=AssertionError("subprocess.Popen forbidden in /api/stream/book"),
                    ) as sub_popen,
                ):
                    self.assertFalse(srv.book_hub.is_running())
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("GET", "/api/stream/book", headers={"Host": f"127.0.0.1:{port}"})
                    resp = conn.getresponse()
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.getheader("Content-Type"), "text/event-stream; charset=utf-8")
                    self.assertEqual(resp.getheader("X-Frame-Options"), "DENY")
                    self.assertIsNone(resp.getheader("Content-Encoding"))

                    first_raw = _read_sse_frame(resp)
                    first_lines = first_raw.splitlines()
                    self.assertEqual(first_lines[0], "event: book")
                    self.assertTrue(first_lines[1].startswith("data: "))
                    frame1 = json.loads(first_lines[1].removeprefix("data: "))
                    self.assertEqual(frame1["seq"], 1)
                    self.assertIsInstance(frame1["ts_ms"], int)
                    eth1 = next(m for m in frame1["markets"] if m["venue"] == "Lighter" and m["symbol"] == "ETH")
                    self.assertEqual(eth1["bid"], 3000.0)
                    depth1 = next(d for d in frame1["depth"] if d["venue"] == "Lighter" and d["symbol"] == "ETH")
                    self.assertEqual(depth1["bids"][0]["price"], 3000.0)

                    # Publish complete files. Opening the active file with "wb"
                    # briefly removes its header while the poller is reading it.
                    now_ns2 = time.time_ns()
                    next_matrix = matrix_path.with_suffix(".next")
                    next_depth = depth_path.with_suffix(".next")
                    _write_matrix_shm_file(
                        next_matrix,
                        [(1002, 2, 4, now_ns2 - 20_000_000, 3001.0, 2.5, 3001.5, 1.8)],
                    )
                    _write_depth_shm_file(
                        next_depth,
                        slots=[(1002, 2, 4, 2, 1002, now_ns2 - 20_000_000, [(3001.0, 2.5)], [(3001.5, 1.8)])],
                    )
                    next_matrix.replace(matrix_path)
                    next_depth.replace(depth_path)
                    frame2: dict[str, object] | None = None
                    for _ in range(3):
                        nxt_raw = _read_sse_frame(resp)
                        if nxt_raw == ": keepalive" or nxt_raw.startswith("event: heartbeat\n"):
                            continue
                        nxt_lines = nxt_raw.splitlines()
                        self.assertEqual(nxt_lines[0], "event: book")
                        candidate = json.loads(nxt_lines[1].removeprefix("data: "))
                        eth_c = next(
                            m for m in candidate["markets"]
                            if m["venue"] == "Lighter" and m["symbol"] == "ETH"
                        )
                        depth_c = next(
                            d for d in candidate["depth"]
                            if d["venue"] == "Lighter" and d["symbol"] == "ETH"
                        )
                        # BBO and depth are independent publications. Either can advance first.
                        if eth_c.get("bid") == 3001.0 and depth_c["bids"] and depth_c["bids"][0]["price"] == 3001.0:
                            frame2 = candidate
                            break
                    self.assertIsNotNone(frame2)
                    assert frame2 is not None
                    self.assertGreater(int(frame2["seq"]), frame1["seq"])  # type: ignore[arg-type]

                    # Wall-clock age_ms drift alone must not change the book fingerprint.
                    fp_a = monitor._book_fingerprint(
                        [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bid": 3001.0, "age_ms": 10}],
                        [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bids": [], "asks": [], "age_ms": 10}],
                    )
                    fp_b = monitor._book_fingerprint(
                        [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bid": 3001.0, "age_ms": 250}],
                        [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bids": [], "asks": [], "age_ms": 250}],
                    )
                    fp_c = monitor._book_fingerprint(
                        [{"venue": "Lighter", "symbol": "ETH", "state": "stale", "bid": 3001.0, "age_ms": 20000}],
                        [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bids": [], "asks": [], "age_ms": 250}],
                    )
                    self.assertEqual(fp_a, fp_b)
                    self.assertNotEqual(fp_a, fp_c)

                    resp.close()
                    conn.close()
                    # Wait for disconnect cleanup so hub stops its daemon thread cleanly.
                    stop_deadline = time.monotonic() + 2.0
                    while time.monotonic() < stop_deadline and srv.book_hub.client_count() > 0:
                        time.sleep(0.02)
                    self.assertEqual(srv.book_hub.client_count(), 0)
                    self.assertFalse(srv.book_hub.is_running())
                    sub_run.assert_not_called()
                    sub_popen.assert_not_called()
            finally:
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)

    def test_sse_enforces_max_clients_and_supports_deflate_compression_and_keepalive(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv, port, thread = _start_test_server(
                root,
                book_stream_interval_s=0.04,
                book_stream_keepalive_s=0.12,
                max_sse_clients=2,
            )
            c1: http.client.HTTPConnection | None = None
            c2: http.client.HTTPConnection | None = None
            try:
                sample_m = [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bid": 2500.0, "ask": 2500.5}]
                sample_d = [
                    {
                        "venue": "Lighter",
                        "symbol": "ETH",
                        "state": "live",
                        "bids": [{"price": 2500.0, "size": 3.0}],
                        "asks": [{"price": 2500.5, "size": 2.0}],
                    }
                ]
                with (
                    mock.patch.object(monitor, "read_markets_shm", return_value=sample_m),
                    mock.patch.object(monitor, "read_depth_shm", return_value=sample_d),
                ):
                    # Client 1: plain SSE; also verify keepalive arrives when idle.
                    c1 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c1.request("GET", "/api/stream/book", headers={"Host": f"127.0.0.1:{port}"})
                    r1 = c1.getresponse()
                    self.assertEqual(r1.status, 200)
                    initial_text = _read_sse_frame(r1)
                    self.assertIn("event: book", initial_text)

                    # Client 2: zlib streaming deflate compression (?compress=deflate).
                    c2 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c2.request("GET", "/api/stream/book?compress=deflate", headers={"Host": f"127.0.0.1:{port}"})
                    r2 = c2.getresponse()
                    self.assertEqual(r2.status, 200)
                    self.assertEqual(r2.getheader("Content-Encoding"), "deflate")
                    decompressor = zlib.decompressobj()
                    decoded = b""
                    deadline = time.monotonic() + 2.0
                    while b"\n\n" not in decoded:
                        self.assertLess(time.monotonic(), deadline, f"timed out reading deflated frame: {decoded!r}")
                        raw_chunk = r2.read1(4096)
                        self.assertTrue(raw_chunk)
                        decoded += decompressor.decompress(raw_chunk)
                    frame_text = decoded.split(b"\n\n", 1)[0].decode("utf-8")
                    lines = frame_text.splitlines()
                    self.assertEqual(lines[0], "event: book")
                    parsed = json.loads(lines[1].removeprefix("data: "))
                    self.assertEqual(parsed["markets"][0]["bid"], 2500.0)
                    self.assertEqual(parsed["depth"][0]["bids"][0]["size"], 3.0)

                    # Client 3 exceeds max_sse_clients=2 -> 503 Service Unavailable.
                    c3 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c3.request("GET", "/api/stream/book", headers={"Host": f"127.0.0.1:{port}"})
                    r3 = c3.getresponse()
                    r3_body = json.loads(r3.read().decode("utf-8"))
                    c3.close()
                    self.assertEqual(r3.status, 503)
                    self.assertEqual(r3.getheader("Retry-After"), "1")
                    self.assertIn("error", r3_body)

                    # Unsupported compress parameter -> 400.
                    c_bad = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c_bad.request("GET", "/api/stream/book?compress=gzip", headers={"Host": f"127.0.0.1:{port}"})
                    r_bad = c_bad.getresponse()
                    r_bad.read()
                    c_bad.close()
                    self.assertEqual(r_bad.status, 400)

                    # Named heartbeat arrives on idle plain stream without duplicating book frames.
                    keepalive = _read_sse_frame(r1)
                    hb_lines = keepalive.splitlines()
                    self.assertEqual(hb_lines[0], "event: heartbeat")
                    hb_body = json.loads(hb_lines[1].removeprefix("data: "))
                    self.assertIsInstance(hb_body["ts_ms"], int)
                    self.assertGreaterEqual(hb_body["seq"], 1)
                    r1.close()
                    r2.close()
            finally:
                if c1 is not None:
                    c1.close()
                if c2 is not None:
                    c2.close()
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)

    def test_active_sse_streams_release_general_conn_semaphore_slots(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # max_connections=1 while max_sse_clients=2 proves SSE does not hold _conn_sem.
            srv, port, thread = _start_test_server(
                root,
                max_connections=1,
                max_sse_clients=2,
                book_stream_interval_s=0.05,
                book_stream_keepalive_s=10.0,
            )
            c1: http.client.HTTPConnection | None = None
            c2: http.client.HTTPConnection | None = None
            try:
                sample_m = [{"venue": "Lighter", "symbol": "ETH", "state": "live", "bid": 2500.0, "ask": 2500.5}]
                sample_d = [
                    {
                        "venue": "Lighter",
                        "symbol": "ETH",
                        "state": "live",
                        "bids": [{"price": 2500.0, "size": 1.0}],
                        "asks": [{"price": 2500.5, "size": 1.0}],
                    }
                ]
                with (
                    mock.patch.object(monitor, "read_markets_shm", return_value=sample_m),
                    mock.patch.object(monitor, "read_depth_shm", return_value=sample_d),
                ):
                    c1 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c1.request("GET", "/api/stream/book", headers={"Host": f"127.0.0.1:{port}"})
                    r1 = c1.getresponse()
                    self.assertEqual(r1.status, 200)
                    self.assertIn("event: book", _read_sse_frame(r1))

                    c2 = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c2.request("GET", "/api/stream/book", headers={"Host": f"127.0.0.1:{port}"})
                    r2 = c2.getresponse()
                    self.assertEqual(r2.status, 200)
                    self.assertIn("event: book", _read_sse_frame(r2))

                    # Regular HTTP request succeeds while 2 SSE clients are active and max_connections=1.
                    c_http = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    c_http.request("GET", "/api/research/coverage", headers={"Host": f"127.0.0.1:{port}"})
                    r_http = c_http.getresponse()
                    r_http.read()
                    c_http.close()
                    self.assertEqual(r_http.status, 200)

                    r1.close()
                    r2.close()
            finally:
                if c1 is not None:
                    c1.close()
                if c2 is not None:
                    c2.close()
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)


class ResearchCoverageEndpointTest(unittest.TestCase):
    def _sample_row(self, window: str = "w35") -> dict[str, object]:
        return {
            "window": window,
            "venue": "lighter",
            "stream": "bbo_quotes",
            "coverage_pct": 99.4,
            "gap_count": 1,
            "max_gap_ms": 1200,
            "row_count": 123456,
            "status": "healthy",
        }

    def test_coverage_endpoint_serves_valid_dev_rows_and_rejects_holdout_or_w41(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            srv, port, thread = _start_test_server(root)
            try:
                # 1. Unconfigured env -> unavailable default.
                with mock.patch.dict(os.environ, {}, clear=False):
                    os.environ.pop("ALEPH_DEV_COVERAGE_PATH", None)
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("GET", "/api/research/coverage", headers={"Host": f"127.0.0.1:{port}"})
                    resp = conn.getresponse()
                    body = json.loads(resp.read().decode("utf-8"))
                    conn.close()
                self.assertEqual(resp.status, 200)
                self.assertEqual(
                    body,
                    {
                        "scope": "selection_dev_only",
                        "sealed_holdout_excluded": True,
                        "available": False,
                        "rows": [],
                    },
                )

                # 2. Valid selection_dev_only coverage JSON.
                valid_path = root / "dev_coverage.json"
                valid_path.write_text(
                    json.dumps(
                        {
                            "scope": "selection_dev_only",
                            "sealed_holdout_excluded": True,
                            "generated_at": "2026-12-12T00:00:00Z",
                            "rows": [self._sample_row("w35"), self._sample_row("w40")],
                        }
                    ),
                    encoding="utf-8",
                )
                with mock.patch.dict(os.environ, {"ALEPH_DEV_COVERAGE_PATH": str(valid_path)}):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                    conn.request("GET", "/api/research/coverage", headers={"Host": f"127.0.0.1:{port}"})
                    resp = conn.getresponse()
                    body = json.loads(resp.read().decode("utf-8"))
                    conn.close()
                self.assertEqual(resp.status, 200)
                self.assertTrue(body["available"])
                self.assertEqual(body["scope"], "selection_dev_only")
                self.assertIs(body["sealed_holdout_excluded"], True)
                self.assertEqual(body["generated_at"], "2026-12-12T00:00:00Z")
                self.assertEqual([r["window"] for r in body["rows"]], ["w35", "w40"])

                # 3. Any w41..w46 or holdout_vault payload fails closed to available=False.
                for bad_name, bad_payload in (
                    (
                        "contains_w41.json",
                        {
                            "scope": "selection_dev_only",
                            "sealed_holdout_excluded": True,
                            "rows": [self._sample_row("w35"), self._sample_row("w41")],
                        },
                    ),
                    (
                        "contains_holdout_vault.json",
                        {
                            "scope": "selection_dev_only",
                            "sealed_holdout_excluded": True,
                            "rows": [self._sample_row("holdout_vault")],
                        },
                    ),
                    (
                        "wrong_scope.json",
                        {
                            "scope": "all_windows",
                            "sealed_holdout_excluded": True,
                            "rows": [self._sample_row("w35")],
                        },
                    ),
                    (
                        "holdout_not_excluded.json",
                        {
                            "scope": "selection_dev_only",
                            "sealed_holdout_excluded": False,
                            "rows": [self._sample_row("w35")],
                        },
                    ),
                ):
                    bad_path = root / bad_name
                    bad_path.write_text(json.dumps(bad_payload), encoding="utf-8")
                    with self.subTest(bad_name):
                        res = monitor.research_coverage(bad_path)
                        self.assertFalse(res["available"])
                        self.assertEqual(res["rows"], [])
                        self.assertIs(res["sealed_holdout_excluded"], True)

                # 4. Forbidden filename (holdout_vault / w42 / separator variants) and symlinks fail closed.
                vault_file = root / "holdout_vault_summary.json"
                vault_file.write_text(valid_path.read_text(encoding="utf-8"), encoding="utf-8")
                self.assertFalse(monitor.research_coverage(vault_file)["available"])

                for idx, sep_token in enumerate(("w_41", "w-43", "window-43", "hold_out", "hold-out")):
                    # Clean filename verifies JSON payload inspection rejects separator-delimited holdout tokens.
                    sep_row_path = root / f"clean_dev_row_{idx}.json"
                    sep_row_path.write_text(
                        json.dumps(
                            {
                                "scope": "selection_dev_only",
                                "sealed_holdout_excluded": True,
                                "rows": [self._sample_row(sep_token)],
                            }
                        ),
                        encoding="utf-8",
                    )
                    # Forbidden filename verifies pre-open path filter rejects separator-delimited holdout tokens.
                    sep_name_path = root / f"cov_{sep_token}.json"
                    sep_name_path.write_text(valid_path.read_text(encoding="utf-8"), encoding="utf-8")
                    with self.subTest(sep_token=sep_token):
                        self.assertFalse(monitor.research_coverage(sep_row_path)["available"])
                        self.assertFalse(monitor.research_coverage(sep_name_path)["available"])

                link_path = root / "symlink_cov.json"
                link_path.symlink_to(valid_path)
                self.assertFalse(monitor.research_coverage(link_path)["available"])

                # Parent-directory symlink traversal must also fail closed.
                real_sub = root / "real_dev_dir"
                real_sub.mkdir()
                real_cov = real_sub / "dev_coverage.json"
                real_cov.write_text(valid_path.read_text(encoding="utf-8"), encoding="utf-8")
                self.assertTrue(monitor.research_coverage(real_cov)["available"])
                link_dir = root / "linked_dev_dir"
                link_dir.symlink_to(real_sub, target_is_directory=True)
                self.assertFalse(monitor.research_coverage(link_dir / "dev_coverage.json")["available"])
            finally:
                srv.shutdown()
                srv.server_close()
                srv.store.db.close()
                thread.join(timeout=2)


class QuoteAndDepthStaleBoundaryTest(unittest.TestCase):
    def test_package_and_script_import_modes_both_work(self) -> None:
        import sys

        oasis_dir = Path(__file__).resolve().parent
        repo_root = oasis_dir.parents[1]
        pkg_proc = subprocess.run(
            [
                sys.executable,
                "-B",
                "-c",
                "import deploy.oasis.monitor as m, deploy.oasis.alerts as a; "
                "assert m.QUOTE_STALE_MS == a.QUOTE_STALE_MS == 15_000",
            ],
            cwd=str(repo_root),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(pkg_proc.returncode, 0, pkg_proc.stderr)
        script_proc = subprocess.run(
            [
                sys.executable,
                "-B",
                "-c",
                "import monitor as m, alerts as a; assert m.QUOTE_STALE_MS == a.QUOTE_STALE_MS == 15_000",
            ],
            cwd=str(oasis_dir),
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(script_proc.returncode, 0, script_proc.stderr)

    def test_read_quote_and_read_depth_reuse_quote_stale_ms_boundaries(self) -> None:
        self.assertEqual(monitor.QUOTE_STALE_MS, QUOTE_STALE_MS)
        self.assertEqual(QUOTE_STALE_MS, 15_000)
        now_ns = 1_700_000_000_000 * 1_000_000
        exchange, symbol = 7, 0
        bbo_hdr = monitor.NUM_SYMBOLS * 8
        bbo_off = bbo_hdr + (symbol * monitor.NUM_EXCHANGES + exchange) * monitor.BBO.size
        depth_off = monitor.DEPTH_HEADER_SIZE + (symbol * monitor.NUM_EXCHANGES + exchange) * monitor.DEPTH_SLOT.size

        with tempfile.TemporaryDirectory() as td:
            bbo_path = Path(td) / "bbo.shm"
            depth_path = Path(td) / "depth.shm"
            for age_ms, expected in ((14_999, "live"), (15_000, "live"), (15_001, "stale")):
                ts_ns = now_ns - age_ms * 1_000_000

                bbo_buf = bytearray(bbo_off + monitor.BBO.size)
                monitor.BBO.pack_into(bbo_buf, bbo_off, 2, 1, exchange, symbol, ts_ns, 100.0, 5.0, 100.2, 4.0)
                bbo_path.write_bytes(bbo_buf)

                depth_buf = bytearray(max(depth_off + monitor.DEPTH_SLOT.size, monitor.DEPTH_MAGIC_OFFSET + 16))
                depth_buf[monitor.DEPTH_MAGIC_OFFSET : monitor.DEPTH_MAGIC_OFFSET + 16] = monitor.DEPTH_MAGIC_V12
                levels = [100.0, 5.0] + [0.0] * 8 + [100.2, 4.0] + [0.0] * 8
                monitor.DEPTH_SLOT.pack_into(depth_buf, depth_off, 2, exchange, symbol, 0, ts_ns, *levels)
                depth_path.write_bytes(depth_buf)

                bbo_fd = os.open(bbo_path, os.O_RDONLY)
                depth_fd = os.open(depth_path, os.O_RDONLY)
                try:
                    with self.subTest(kind="read_quote", age_ms=age_ms):
                        q = monitor.read_quote(bbo_fd, exchange, symbol, now_ns)
                        self.assertIsNotNone(q)
                        assert q is not None
                        self.assertEqual(q["state"], expected)
                        self.assertEqual(q["age_ms"], age_ms)
                    with self.subTest(kind="read_depth", age_ms=age_ms):
                        d = monitor.read_depth(depth_fd, exchange, symbol, now_ns)
                        self.assertIsNotNone(d)
                        assert d is not None
                        self.assertEqual(d["state"], expected)
                        self.assertEqual(d["age_ms"], age_ms)
                finally:
                    os.close(bbo_fd)
                    os.close(depth_fd)

    def test_stop_live_skips_not_found_inactive_optional_units(self) -> None:
        show_stdout = "\n\n".join([
            "Id=aleph-tx-live.service\nLoadState=loaded\nActiveState=inactive",
            "Id=aleph-tx-arcus-xyz.service\nLoadState=loaded\nActiveState=inactive",
            "Id=aleph-tx-pair-basis.service\nLoadState=loaded\nActiveState=active",
            "Id=aleph-tx-entropy-lighter.service\nLoadState=not-found\nActiveState=inactive",
            "Id=aleph-tx-arcus-rh.service\nLoadState=not-found\nActiveState=inactive",
            "Id=aleph-tx-arcus-core-mu.service\nLoadState=not-found\nActiveState=inactive",
            "Id=aleph-tx-xyz-lighter.service\nLoadState=not-found\nActiveState=active",
            "Id=aleph-tx-lighter-queue-mm.service\nLoadState=not-found\nActiveState=inactive",
        ])
        calls: list[list[str]] = []

        def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            calls.append(cmd)
            if cmd[:2] == ["systemctl", "show"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=show_stdout, stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with mock.patch.object(monitor.subprocess, "run", side_effect=fake_run):
            receipt = monitor.stop_live()
        self.assertEqual(len(receipt), 8)
        self.assertEqual(len(calls), 2)
        self.assertEqual(
            calls[1],
            [
                "systemctl",
                "stop",
                "--no-block",
                "aleph-tx-live.service",
                "aleph-tx-arcus-xyz.service",
                "aleph-tx-pair-basis.service",
                "aleph-tx-xyz-lighter.service",
            ],
        )

    def test_flywheel_status_non_empty_journal_without_summary_reports_no_summary(self) -> None:
        monitor._reset_flywheel_state_cache()
        try:
            with tempfile.TemporaryDirectory() as td:
                cap_dir = Path(td)
                truncated = subprocess.CompletedProcess(
                    ["journalctl"], 0, stdout='  "shipped_count": 12,\n}\n', stderr=""
                )
                with mock.patch.object(monitor.subprocess, "run", return_value=truncated):
                    res = monitor.flywheel_status(cap_dir, now=1796525000.0)
                self.assertEqual(res["journal_state"], "no_summary")

                empty = subprocess.CompletedProcess(["journalctl"], 0, stdout="", stderr="")
                with mock.patch.object(monitor.subprocess, "run", return_value=empty):
                    cold = monitor.flywheel_status(cap_dir, now=1796525000.0)
                self.assertEqual(cold["journal_state"], "ok")
        finally:
            monitor._reset_flywheel_state_cache()

    def test_subprocess_calls_strip_notify_socket_and_watchdog_env(self) -> None:
        captured: list[dict[str, str] | None] = []

        def fake_run(cmd: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
            env = kwargs.get("env")
            captured.append(env if isinstance(env, dict) else None)
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with (
            mock.patch.dict(
                os.environ,
                {"NOTIFY_SOCKET": "/run/systemd/notify", "WATCHDOG_PID": "123", "WATCHDOG_USEC": "60000000"},
            ),
            mock.patch.object(monitor.subprocess, "run", side_effect=fake_run),
        ):
            monitor.services()
            monitor.chrony_status()
            monitor.flywheel_status(Path(tempfile.gettempdir()))
            monitor.journal_tail("aleph-tx-monitor", 5)
            monitor.stop_live()
        self.assertGreaterEqual(len(captured), 5)
        for env in captured:
            assert env is not None
            self.assertNotIn("NOTIFY_SOCKET", env)
            self.assertNotIn("WATCHDOG_PID", env)
            self.assertNotIn("WATCHDOG_USEC", env)

    def test_account_positions_keep_optional_pnl_unknown_and_explicit_zero_distinct(self) -> None:
        for fetch, account, key in (
            (monitor.arcus_positions, "0x" + "1" * 40, "marketDisplayName"),
            (monitor.bulk_positions, "1" * 32, "symbol"),
        ):
            row = {key: "SYNTH", "size": "0.1"}
            payload = {"positions": [row, {**row, "unrealizedPnl": None}, {**row, "unrealizedPnl": 0}]}
            with self.subTest(venue=key), mock.patch.object(monitor, "request_json", return_value=payload):
                self.assertEqual([p["unrealized_pnl"] for p in fetch(account)], [None, None, "0"])
            for invalid in ({"unrealizedPnl": False}, {"unrealizedPnl": "NaN"}, {"size": False}):
                with (
                    self.subTest(venue=key, invalid=invalid),
                    mock.patch.object(monitor, "request_json", return_value={"positions": [{**row, **invalid}]}),
                    self.assertRaises(ValueError),
                ):
                    fetch(account)

    def test_malformed_or_missing_account_evidence_cannot_look_flat(self) -> None:
        with mock.patch.object(monitor, "request_json", return_value={"positions": ""}), self.assertRaises(ValueError):
            monitor.arcus_positions("0x" + "1" * 40)
        for value in ("", [{"position": {"coin": "SYNTH", "szi": "1", "unrealizedPnl": None}}]):
            with (
                mock.patch.object(monitor, "request_json", return_value={"assetPositions": value}),
                self.assertRaises(ValueError),
            ):
                monitor.hyperliquid_positions("0x" + "1" * 40)
        row = {"symbol": "SYNTH", "position": "1", "sign": 1, "avg_entry_price": "1", "unrealized_pnl": None}
        for positions in ("", [row], [{**row, "position": False}], [{**row, "sign": True, "unrealized_pnl": 0}]):
            payload = {"code": 200, "accounts": [{"index": 1, "positions": positions}]}
            with mock.patch.object(monitor, "request_json", return_value=payload), self.assertRaises(ValueError):
                monitor.lighter_positions("1")

    def test_bulk_positions_fails_closed_and_decimal_string_handles_floats_bools_and_empty(self) -> None:
        pubkey = "11111111111111111111111111111111"
        for bad_payload in ([], {"error": "rate_limited"}, [{"fullAccount": "bad"}], [{"fullAccount": {}}]):
            with mock.patch.object(monitor, "request_json", return_value=bad_payload):
                with self.assertRaises(ValueError):
                    monitor.bulk_positions(pubkey)
        good_payload = [{
            "fullAccount": {
                "positions": [
                    {
                        "symbol": "BTC-USD",
                        "size": 0.25,
                        "entryPrice": 2450.1,
                        "unrealizedPnl": 1.25,
                        "liquidationPrice": "",
                    }
                ]
            }
        }]
        with mock.patch.object(monitor, "request_json", return_value=good_payload):
            rows = monitor.bulk_positions(pubkey)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["entry"], "2450.1")
        self.assertIsNone(rows[0]["liquidation"])
        with self.assertRaises(ValueError):
            monitor.decimal_string(True)
        for bad_non_scalar in ([0, [0], 0], (0, (0,), 0), {"v": 0}, None):
            with self.assertRaises(ValueError):
                monitor.decimal_string(bad_non_scalar)
        # Non-scalar DecimalTuple-like list in BULK payload must raise, never silently look flat.
        bad_tuple_payload = [{"fullAccount": {"positions": [{"symbol": "BTC-USD", "size": [0, [0], 0]}]}}]
        with mock.patch.object(monitor, "request_json", return_value=bad_tuple_payload):
            with self.assertRaises(ValueError):
                monitor.bulk_positions(pubkey)
        bad_sym_payload = [{"fullAccount": {"positions": [{"symbol": ["BTC-USD"], "size": "0"}]}}]
        with mock.patch.object(monitor, "request_json", return_value=bad_sym_payload):
            with self.assertRaises(ValueError):
                monitor.bulk_positions(pubkey)
        pos_empty = monitor.position("MU", "0.1", "", "0", "  ")
        self.assertIsNone(pos_empty["entry"])
        self.assertIsNone(pos_empty["liquidation"])

    def test_markets_degrades_gracefully_on_shm_permission_error_and_accounts_backoff(self) -> None:
        with mock.patch.object(monitor.os, "open", side_effect=PermissionError(13, "denied")):
            rows = monitor.markets()
            self.assertTrue(rows)
            self.assertTrue(all(r["state"] == "unavailable" for r in rows))
            with self.assertRaises(PermissionError):
                monitor.markets(for_alerts=True)

        from datetime import datetime, timedelta, timezone
        from email.message import Message
        from email.utils import format_datetime

        clock = [1000.0]
        base_utc = datetime(2026, 12, 25, 0, 0, 0, tzinfo=timezone.utc)
        poller = monitor.Accounts(
            {"ALEPH_MONITOR_HL_ADDRESS": "0x" + "1" * 40},
            monotonic_fn=lambda: clock[0],
            now_utc_fn=lambda: base_utc,
        )
        self.assertEqual(poller.next_sleep_seconds("Hyperliquid"), float(monitor.ACCOUNT_REFRESH))

        # 300s numeric Retry-After must NOT be truncated down to 120s and must propagate across
        # the shared HL egress scope (Hyperliquid, TradeXYZ, Entropy) without affecting Arcus.
        hdrs_300 = Message()
        hdrs_300["Retry-After"] = "300"
        err_300 = monitor.HTTPError("https://example", 429, "Too Many Requests", hdrs_300, None)
        poller.poll_once("Hyperliquid", "0x" + "1" * 40, mock.Mock(side_effect=err_300))
        self.assertEqual(poller.next_sleep_seconds("Hyperliquid"), 300.0)
        self.assertEqual(poller.next_sleep_seconds("TradeXYZ"), 300.0)
        self.assertEqual(poller.next_sleep_seconds("Entropy"), 300.0)
        self.assertEqual(poller.next_sleep_seconds("Arcus"), float(monitor.ACCOUNT_REFRESH))

        # Advance virtual clock past 300s; normal cadence resumes on success.
        clock[0] += 301.0
        poller.poll_once("Hyperliquid", "0x" + "1" * 40, mock.Mock(return_value=[]))
        self.assertEqual(poller.next_sleep_seconds("Hyperliquid"), float(monitor.ACCOUNT_REFRESH))
        self.assertEqual(poller.next_sleep_seconds("TradeXYZ"), float(monitor.ACCOUNT_REFRESH))

        # RFC 7231 HTTP-date Retry-After (~300s ahead) is parsed accurately and shared across HL family.
        hdrs_date = Message()
        hdrs_date["Retry-After"] = format_datetime(base_utc + timedelta(seconds=300), usegmt=True)
        err_date = monitor.HTTPError("https://example", 429, "Too Many Requests", hdrs_date, None)
        poller.poll_once("TradeXYZ", "0x" + "1" * 40, mock.Mock(side_effect=err_date))
        self.assertEqual(poller.next_sleep_seconds("TradeXYZ"), 300.0)
        self.assertEqual(poller.next_sleep_seconds("Hyperliquid"), 300.0)
        self.assertEqual(poller.next_sleep_seconds("Entropy"), 300.0)

    def test_static_missing_asset_returns_404_instead_of_immutable_spa_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            static_dir = Path(td)
            (static_dir / "index.html").write_text("<html>spa</html>", encoding="utf-8")
            (static_dir / "assets").mkdir()
            (static_dir / "assets" / "app.js").write_text("console.log(1)", encoding="utf-8")
            store = TelemetryStore(":memory:", Path(td))
            self.addCleanup(store.db.close)
            srv = monitor.MonitorHTTPServer(("127.0.0.1", 0), monitor.Handler)
            srv.release = None
            srv.accounts = monitor.Accounts({})
            srv.store = store
            srv.alerter = monitor.Alerter("")
            thread = threading.Thread(target=srv.serve_forever, daemon=True)
            thread.start()
            port = srv.server_address[1]
            try:
                with mock.patch.object(monitor, "STATIC", static_dir.resolve()):
                    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
                    conn.request("GET", "/assets/stale-missing.js", headers={"Host": f"127.0.0.1:{port}"})
                    resp_missing = conn.getresponse()
                    resp_missing.read()
                    self.assertEqual(resp_missing.status, 404)

                    conn.request("GET", "/assets/app.js", headers={"Host": f"127.0.0.1:{port}"})
                    resp_ok = conn.getresponse()
                    resp_ok.read()
                    self.assertEqual(resp_ok.status, 200)
                    self.assertIn("immutable", resp_ok.getheader("Cache-Control", ""))

                    conn.request("GET", "/execution", headers={"Host": f"127.0.0.1:{port}"})
                    resp_spa = conn.getresponse()
                    body_spa = resp_spa.read().decode("utf-8")
                    self.assertEqual(resp_spa.status, 200)
                    self.assertIn("spa", body_spa)
                    self.assertEqual(resp_spa.getheader("Cache-Control"), "no-store")

                    conn.request("GET", "/assets/../index.html", headers={"Host": f"127.0.0.1:{port}"})
                    resp_trav = conn.getresponse()
                    resp_trav.read()
                    self.assertEqual(resp_trav.status, 200)
                    self.assertEqual(resp_trav.getheader("Cache-Control"), "no-store")

                    conn.request("GET", "/orders/assets/view", headers={"Host": f"127.0.0.1:{port}"})
                    resp_mid = conn.getresponse()
                    body_mid = resp_mid.read().decode("utf-8")
                    self.assertEqual(resp_mid.status, 200)
                    self.assertIn("spa", body_mid)
                    self.assertEqual(resp_mid.getheader("Cache-Control"), "no-store")
                    conn.close()
            finally:
                srv.shutdown()
                srv.server_close()
                thread.join(timeout=2)


class Wave3MonitorUpgradeTest(unittest.TestCase):
    def test_read_quote_uses_abi_v2_feeder_receipt_ns_for_quiet_markets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "matrix"
            buf = bytearray(monitor.NUM_SYMBOLS * 8 + monitor.NUM_SYMBOLS * monitor.NUM_EXCHANGES * monitor.BBO.size)
            exchange, symbol = 7, 1003
            now_ns = 1_800_000_000_000_000_000
            source_ns = now_ns - 30_000_000_000  # 30s old source timestamp
            receipt_ns = now_ns - 100_000_000  # 100ms fresh feeder receipt
            off = monitor.NUM_SYMBOLS * 8 + (symbol * monitor.NUM_EXCHANGES + exchange) * monitor.BBO.size
            monitor.BBO_V2.pack_into(buf, off, 4, 1, exchange, symbol, source_ns, 100.0, 2.0, 100.2, 3.0, receipt_ns, 0)
            path.write_bytes(buf)
            fd = os.open(path, os.O_RDONLY)
            try:
                q = monitor.read_quote(fd, exchange, symbol, now_ns)
            finally:
                os.close(fd)
            assert q is not None
            self.assertEqual(q["state"], "live")
            self.assertEqual(q["age_ms"], 100)
            self.assertEqual(q["source_age_ms"], 30_000)
            self.assertEqual(q["receipt_age_ms"], 100)

    def test_health_cache_coalesces_concurrent_probes_and_invalidates_on_demand(self) -> None:
        cache = monitor.HealthCache(ttls={"services": 10.0})
        calls = 0
        lock = threading.Lock()

        def loader() -> dict[str, str]:
            nonlocal calls
            time.sleep(0.03)
            with lock:
                calls += 1
                return {"n": str(calls)}

        results: list[dict[str, str]] = []
        threads = [threading.Thread(target=lambda: results.append(cache.get("services", loader))) for _ in range(16)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=2)
        self.assertEqual(len(results), 16)
        self.assertEqual(calls, 1)
        cache.invalidate("services")
        after = cache.get("services", loader)
        self.assertEqual(after, {"n": "2"})

    def test_read_feeder_metrics_rejects_non_loopback_and_parses_venue_series(self) -> None:
        bad = monitor.read_feeder_metrics("http://example.com:9102/metrics")
        self.assertFalse(bad["available"])

        sample = (
            b'# HELP alephtx_feeder_up Feeder up\n'
            b'alephtx_feeder_up 1\n'
            b'alephtx_feeder_venue_bbo_writes_total{venue="arcus"} 42\n'
            b'alephtx_feeder_arcus_delta_seq_gaps_total{venue="arcus"} 0\n'
        )

        class _FakeResp:
            def __enter__(self) -> "_FakeResp":
                return self

            def __exit__(self, *_args: object) -> None:
                return None

            def read(self, _n: int = -1) -> bytes:
                return sample

        with mock.patch.object(monitor, "urlopen", return_value=_FakeResp()):
            parsed = monitor.read_feeder_metrics("http://127.0.0.1:9102/metrics")
        self.assertTrue(parsed["available"])
        self.assertEqual(parsed["metrics"]["alephtx_feeder_up"], 1.0)
        self.assertEqual(parsed["venues"]["arcus"]["alephtx_feeder_venue_bbo_writes_total"], 42.0)

    def test_lean_trading_only_capture_disabled_skips_capture_dir_and_flywheel_subprocess(self) -> None:
        import sync_monitor_env

        gib = 1 << 30
        with tempfile.TemporaryDirectory() as td:
            cap_dir = Path(td) / "captures"
            tel_dir = Path(td) / "telemetry"
            cap_dir.mkdir()
            tel_dir.mkdir()
            usage_19g = mock.Mock(free=19 * gib, total=30 * gib)
            with (
                mock.patch.object(monitor, "CAPTURE_DIR", str(cap_dir)),
                mock.patch.object(monitor, "TELEMETRY_DIR", str(tel_dir)),
                mock.patch.object(monitor, "CAPTURE_ENABLED", False),
                mock.patch.object(monitor, "DISK_WARN_FREE_GIB", 8.0),
                mock.patch.object(monitor.shutil, "disk_usage", return_value=usage_19g),
                mock.patch.object(monitor.subprocess, "run", side_effect=AssertionError("must not shell out")),
            ):
                disk = monitor.disk_status()
                assert disk is not None
                self.assertEqual(disk["path"], str(tel_dir))
                self.assertEqual(disk["severity"], "ok")
                self.assertEqual(disk["warn_free_gib"], 8.0)

                fw = monitor.flywheel_status()
                self.assertEqual(fw, {"enabled": False, "state": "disabled"})

                prom = monitor.format_prometheus_metrics(
                    service_map={},
                    market_rows=[],
                    disk=disk,
                    clock={},
                    cpu_stat={},
                    alerts=[],
                    summary={},
                    flywheel=fw,
                )
                self.assertFalse(
                    any(line.startswith("alephtx_flywheel_") for line in prom.splitlines())
                )

        # sync_monitor_env preserves both lean-node monitor knobs across re-syncs.
        pairs = sync_monitor_env.build_monitor_env(
            {"HYPERLIQUID_ACCOUNT_ADDRESS": "0x" + "11" * 20, "ARCUS_PRIVATE_KEY": "secret"},
            {
                "ALEPH_MONITOR_CAPTURE_ENABLED": "0",
                "ALEPH_MONITOR_DISK_WARN_FREE_GIB": "8",
                "ALEPH_MONITOR_CONTROL_TOKEN": "tok",
            },
        )
        as_dict = dict(pairs)
        self.assertEqual(as_dict["ALEPH_MONITOR_CAPTURE_ENABLED"], "0")
        self.assertEqual(as_dict["ALEPH_MONITOR_DISK_WARN_FREE_GIB"], "8")
        self.assertNotIn("ARCUS_PRIVATE_KEY", as_dict)

    def test_alerts_api_exposes_webhook_health_and_pair_basis_cycles_endpoint(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tel_dir = Path(td)
            (tel_dir / "pb1.jsonl").write_text(
                "\n".join(json.dumps(r) for r in (
                    {"type": "session", "ts_ms": 1_000, "exchange": "pair_basis_portfolio",
                     "symbol": "m51", "network": "mainnet"},
                    {"type": "pair_basis_cycle", "ts_ms": 2_000, "pair_id": "xyz_io_mu",
                     "direction": "enter_long_primary", "qty": 1.0,
                     "first_avg_px": 100.0, "second_avg_px": 100.1,
                     "realized_edge_bps": 10.0, "net_edge_bps": 6.4,
                     "est_net_cash_usd": 0.064, "exec_ms": 20, "orphan_unwound": 0.0},
                )) + "\n",
                encoding="utf-8",
            )
            store = TelemetryStore(":memory:", tel_dir)
            store.ingest()
            try:
                alerter = Alerter(
                    "https://hooks.example.invalid/secret/TOKEN_ABC",
                    post=lambda _u, _b: (_ for _ in ()).throw(TimeoutError("timed out")),
                    clock=lambda: 500.0,
                )
                alerter.update([{"key": "pair_basis_halt_uncertain", "severity": "critical", "message": "halt"}])
                fake_srv = mock.Mock()
                fake_srv.store = store
                fake_srv.alerter = alerter
                fake_srv.heartbeat = None
                handler = object.__new__(monitor.Handler)
                handler.server = fake_srv

                with mock.patch.object(monitor, "ALERT_WEBHOOK", "https://hooks.example.invalid/secret/TOKEN_ABC"):
                    alerts_payload = handler.api("/api/alerts", {})
                assert isinstance(alerts_payload, dict)
                self.assertTrue(alerts_payload["webhook"])
                wh = alerts_payload["webhook_health"]
                self.assertEqual(wh["state"], "error")
                self.assertEqual(wh["consecutive_failures"], 1)
                self.assertEqual(wh["last_error"], "TimeoutError")
                self.assertEqual(wh["target"], "https://hooks.example.invalid")
                self.assertNotIn("TOKEN_ABC", json.dumps(alerts_payload))

                cycles_payload = handler.api("/api/pair_basis_cycles", {"session": "pb1"})
                assert isinstance(cycles_payload, dict)
                self.assertEqual(len(cycles_payload["cycles"]), 1)
                self.assertEqual(cycles_payload["cycles"][0]["pair_id"], "xyz_io_mu")
            finally:
                store.db.close()


if __name__ == "__main__":
    unittest.main()
