"""Alert rules over monitor state, plus an optional webhook notifier.

`evaluate` is a pure function of the status payload, telemetry summary and
clock, so every rule is unit-testable without systemd, SHM or the network.
`Alerter` tracks each evaluation and can notify on new, changed-severity,
or resolved alerts when ALEPH_MONITOR_ALERT_WEBHOOK is set.
"""

import argparse
import json
import math
import os
import sys
import threading
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, Request, build_opener, urlopen

if __package__:
    from .archive_health import stalled_archive_alerts
    from .quote_consumption import quote_alerts
else:
    from archive_health import stalled_archive_alerts
    from quote_consumption import quote_alerts

CRITICAL, WARNING = "critical", "warning"
HEARTBEAT_DEFAULT_INTERVAL_SEC = 60.0
HEARTBEAT_MIN_INTERVAL_SEC = 15.0
HEARTBEAT_TIMEOUT_SEC = 3.0
QUOTE_STALE_MS = 15_000
SNAPSHOT_STALE_MS = 60_000
BASIS_EQUITY_FRESH_MS = 120_000
LOSS_WARN_FRACTION = 0.6  # warn at 60% of the configured daily loss budget
QUOTA_WARN_THRESHOLD = 250
QUOTA_CRIT_THRESHOLD = 50
DISK_WARN_FREE_GIB = 25.0
CAPTURE_DISK_WARN_FREE_GIB = 41.0
DISK_CRIT_FREE_GIB = 3.0
ACCOUNT_DEGRADED_ALERT_THRESHOLD = 3


def _alert(key, severity, message):
    return {"key": key, "severity": severity, "message": message}


class AlertEvaluation(list):
    """Alert list carrying unavailable hold keys/prefixes and observed target identifiers."""

    def __init__(self, alerts=(), *, hold_keys=(), hold_prefixes=(), observed_targets=None, quote_consumers=()):
        super().__init__(alerts)
        self.hold_keys = frozenset(hold_keys)
        self.hold_prefixes = tuple(hold_prefixes)
        self.observed_targets = dict(observed_targets or {})
        self.quote_consumers = frozenset(quote_consumers)


def _normalize_base_symbol(symbol):
    """Map venue symbol (`MU-USD`, `xyz:NVDA`, `io:NVDA`) to a canonical base asset."""
    clean = str(symbol or "").strip()
    if ":" in clean:
        clean = clean.split(":", 1)[1]
    upper = clean.upper()
    for suffix in ("-USD", "-USDC", "-PERP"):
        if upper.endswith(suffix):
            return upper[: -len(suffix)]
    return upper


def _evaluate_cross_venue_exposure(alerts, hold_keys, hold_prefixes, accounts):
    if not isinstance(accounts, dict) or not accounts:
        hold_prefixes.add("naked_exposure_")
        return
    degraded = set()
    observed = False
    persistent_errors = []
    legs_by_base = {}
    for venue, snap in accounts.items():
        if not isinstance(snap, dict):
            degraded.add(venue)
            continue
        state = snap.get("state")
        if state == "unconfigured":
            continue
        if state != "ready":
            degraded.add(venue)
            consec = snap.get("consecutive_errors")
            if (
                state == "error"
                and isinstance(consec, int)
                and not isinstance(consec, bool)
                and consec >= ACCOUNT_DEGRADED_ALERT_THRESHOLD
            ):
                persistent_errors.append((venue, consec, str(snap.get("error") or "unknown")))
            continue
        positions = snap.get("positions")
        if not isinstance(positions, list):
            degraded.add(venue)
            continue
        observed = True
        for pos in positions:
            if not isinstance(pos, dict):
                degraded.add(venue)
                continue
            base = _normalize_base_symbol(pos.get("symbol"))
            if not base:
                degraded.add(venue)
                continue
            raw_size = pos.get("size")
            if not isinstance(raw_size, (str, int, float)) or isinstance(raw_size, bool):
                degraded.add(venue)
                continue
            try:
                size = float(raw_size)
            except (ValueError, OverflowError):
                degraded.add(venue)
                continue
            if not math.isfinite(size):
                degraded.add(venue)
                continue
            legs_by_base.setdefault(base, []).append((venue, size))

    if degraded or not observed:
        hold_prefixes.add("naked_exposure_")
        for base in legs_by_base:
            hold_keys.add(f"naked_exposure_{base}")
        if persistent_errors:
            detail = "，".join(f"{v}({cnt}次:{err})" for v, cnt, err in sorted(persistent_errors))
            alerts.append(_alert(
                "cross_venue_monitor_degraded",
                CRITICAL,
                f"跨所仓位监控持续降级，裸敞口校验受阻（{detail}）",
            ))

    unavailable = "、".join(sorted(degraded))
    for base, legs in sorted(legs_by_base.items()):
        net = sum(sz for _, sz in legs)
        if abs(net) > 1e-6:
            detail = "，".join(f"{v} {sz:+.6g}" for v, sz in legs)
            if degraded:
                alerts.append({
                    **_alert(f"naked_exposure_{base}", WARNING,
                             f"{base} 可见净头寸 {net:+.6g}（{detail}），全账户净额待核实（{unavailable} 数据不全）"),
                    "coverage": "partial",
                })
                continue
            alerts.append(_alert(
                f"naked_exposure_{base}",
                CRITICAL,
                f"跨所裸敞口 {base} 净头寸 {net:+.6g}（{detail}）",
            ))


def _evaluate_session_alerts(
    alerts,
    *,
    unit_active,
    session,
    snapshot,
    now_ms,
    key_prefix="",
    primary_venue="Lighter",
    include_quota=True,
):
    running = bool(unit_active and session and not session.get("stopped_ms"))
    if running:
        last = session.get("last_ms") or 0
        if now_ms - last > SNAPSHOT_STALE_MS:
            alerts.append(_alert(f"{key_prefix}telemetry_stale", WARNING,
                                 f"遥测已 {(now_ms - last) // 1000}s 未更新"))
    if (session.get("stream_lost") or 0) > 0:
        alerts.append(_alert(f"{key_prefix}stream_lost", WARNING,
                             f"私有流中断 {session['stream_lost']} 次"))
    if (snapshot.get("dropped") or 0) > 0:
        alerts.append(_alert(f"{key_prefix}telemetry_dropped", WARNING,
                             f"遥测丢弃 {int(snapshot['dropped'])} 条"))

    raw_equity = snapshot.get("equity")
    utc_day_start = now_ms - now_ms % 86_400_000
    if raw_equity is not None:
        start = snapshot.get("daily_loss_start_equity") or 0
        limit = snapshot.get("daily_loss_limit_pct") or 0
        day_start = snapshot.get("daily_loss_day_start_ms")
    else:
        paired_ts = snapshot.get("paired_equity_ts_ms")
        if (isinstance(paired_ts, (int, float))
                and not isinstance(paired_ts, bool)
                and paired_ts >= utc_day_start
                and 0 <= now_ms - paired_ts <= BASIS_EQUITY_FRESH_MS):
            raw_equity = snapshot.get("paired_equity")
            start = snapshot.get("paired_daily_loss_start_equity") or 0
            limit = snapshot.get("paired_daily_loss_limit_pct") or 0
            day_start = snapshot.get("paired_daily_loss_day_start_ms")
        else:
            start, limit, day_start = 0, 0, None
    equity: float | None = (
        float(raw_equity)
        if isinstance(raw_equity, (int, float))
        and not isinstance(raw_equity, bool)
        and math.isfinite(raw_equity)
        else None
    )
    if (running and day_start == utc_day_start
            and start > 0 and equity is not None and 0 < limit < 1):
        budget = start * limit
        if equity <= start - budget * LOSS_WARN_FRACTION:
            severity = CRITICAL if (equity <= 0 or equity <= start - budget * 0.9) else WARNING
            drawdown = (start - equity) / start
            alerts.append(_alert(f"{key_prefix}drawdown", severity,
                                 f"当日回撤 {drawdown * 100:.2f}%（UTC 日亏熔断 {limit * 100:g}%）"))

    if running and snapshot and session.get("hedge_account"):
        if session.get("exchange") in ("arcus_xyz_portfolio", "pair_basis_portfolio"):
            # Multi-symbol portfolios cannot add heterogeneous share counts across tickers;
            # build_portfolio_snapshot reports exact residual in confirmed_position.
            net = snapshot.get("confirmed_position")
            if (isinstance(net, (int, float))
                    and not isinstance(net, bool)
                    and math.isfinite(net)
                    and abs(net) > 1e-12):
                alerts.append(_alert(f"{key_prefix}hedge_imbalance", WARNING,
                                     f"组合两腿净敞口 {net:+.4f}"))
        else:
            primary = snapshot.get("exchange_position")
            hedge = session.get("hedge_position")
            if (primary is not None and hedge is not None
                    and abs(net := primary + hedge) > max(abs(primary) * 0.5, 1e-12)):
                alerts.append(_alert(f"{key_prefix}hedge_imbalance", WARNING,
                                     f"两腿净敞口 {net:+.4f}（{primary_venue} {primary:+.4f}）"))

    if running and snapshot:
        if include_quota:
            quota = snapshot.get("volume_quota_remaining")
            if isinstance(quota, int) and not isinstance(quota, bool):
                if quota <= QUOTA_CRIT_THRESHOLD:
                    alerts.append(_alert(f"{key_prefix}volume_quota_low", CRITICAL,
                                         f"Lighter 剩余成交额度过低 ({quota})"))
                elif quota <= QUOTA_WARN_THRESHOLD:
                    alerts.append(_alert(f"{key_prefix}volume_quota_low", WARNING,
                                         f"Lighter 剩余成交额度偏低 ({quota})"))
        defense = snapshot.get("defense_regime")
        if defense == "halt":
            alerts.append(_alert(f"{key_prefix}defense_regime", CRITICAL, "防御状态机已进入 Halt 停机保护"))
        elif defense == "reduce_only":
            alerts.append(_alert(f"{key_prefix}defense_regime", WARNING, "防御状态机已进入 ReduceOnly 仅平仓模式"))


def evaluate(status, summary, now_ms):
    """Active alerts, most severe first. Inputs are the /api payload dicts."""
    alerts = []
    services = (status or {}).get("services", {})
    feeder = services.get("aleph-tx-feeder", {})
    if feeder.get("ActiveState") not in ("active", None):
        alerts.append(_alert("feeder_down", CRITICAL,
                             f"Feeder 服务状态 {feeder.get('ActiveState')}"))
    live = services.get("aleph-tx-live", {})
    live_active = live.get("ActiveState") == "active"
    if live.get("ActiveState") == "failed":
        alerts.append(_alert("live_failed", CRITICAL,
                             f"实盘策略异常退出 ({live.get('Result', 'unknown')})"))
    arcus = services.get("aleph-tx-arcus-xyz", {})
    arcus_active = arcus.get("ActiveState") == "active"
    if arcus.get("ActiveState") == "failed":
        alerts.append(_alert("arcus_live_failed", CRITICAL,
                             f"Arcus-XYZ 套利策略异常退出 ({arcus.get('Result', 'unknown')})"))
    for unit_name, key, label in (
        ("aleph-tx-pair-basis", "pair_basis_failed", "PairBasis 多所组合策略"),
        ("aleph-tx-arcus-core-mu", "arcus_core_mu_failed", "Arcus-Core MU 策略"),
        ("aleph-tx-xyz-lighter", "xyz_lighter_failed", "XYZ-Lighter 套利策略"),
    ):
        svc = services.get(unit_name, {})
        if svc.get("ActiveState") == "failed":
            alerts.append(_alert(key, CRITICAL,
                                 f"{label}异常退出 ({svc.get('Result', 'unknown')})"))

    quote_warnings, hold_prefixes, consumers = quote_alerts(status or {}, summary or {})
    alerts.extend(_alert(key, WARNING, message) for key, message in quote_warnings.items())

    unit_sessions = (summary or {}).get("unit_sessions")
    if isinstance(unit_sessions, dict):
        emitted_missing = set()
        for unit, entry in unit_sessions.items():
            if isinstance(entry, dict) and services.get(unit, {}).get("ActiveState") == "active":
                status_name = entry.get("telemetry_status")
                if status_name == "unwired":
                    alerts.append(_alert(f"telemetry_unwired_{unit}", WARNING, f"{unit} 正在运行，缺少策略会话遥测"))
                elif status_name == "awaiting_session" or (entry.get("session") or {}).get("stopped_ms"):
                    emitted_missing.add(unit)
                    alerts.append(_alert(f"telemetry_session_missing_{unit}", WARNING,
                                         f"{unit} 正在运行，尚未收到本次运行的策略会话"))
        unit_specs = (
            ("aleph-tx-live", live_active, "", "Lighter", True),
            ("aleph-tx-arcus-xyz", arcus_active, "arcus_", "Arcus", False),
            ("aleph-tx-pair-basis", services.get("aleph-tx-pair-basis", {}).get("ActiveState") == "active",
             "pair_basis_", "MultiVenue", False),
            ("aleph-tx-arcus-core-mu", services.get("aleph-tx-arcus-core-mu", {}).get("ActiveState") == "active",
             "arcus_lighter_", "Arcus", False),
            ("aleph-tx-xyz-lighter", services.get("aleph-tx-xyz-lighter", {}).get("ActiveState") == "active",
             "xyz_lighter_", "TradeXYZ", False),
        )
        for unit, unit_active, prefix, primary_venue, include_quota in unit_specs:
            entry = unit_sessions.get(unit)
            if not entry:
                if (
                    unit_active
                    and unit not in emitted_missing
                    and unit in (
                        "aleph-tx-arcus-xyz",
                        "aleph-tx-pair-basis",
                        "aleph-tx-arcus-core-mu",
                        "aleph-tx-xyz-lighter",
                    )
                ):
                    alerts.append(_alert(f"telemetry_session_missing_{unit}", WARNING,
                                         f"{unit} 正在运行，尚未收到本次运行的策略会话"))
                continue
            _evaluate_session_alerts(
                alerts,
                unit_active=unit_active,
                session=entry.get("session") or {},
                snapshot=entry.get("snapshot") or {},
                now_ms=now_ms,
                key_prefix=prefix,
                primary_venue=primary_venue,
                include_quota=include_quota,
            )
    else:
        session = (summary or {}).get("session") or {}
        snapshot = (summary or {}).get("snapshot") or {}
        _evaluate_session_alerts(
            alerts,
            unit_active=(live_active or arcus_active),
            session=session,
            snapshot=snapshot,
            now_ms=now_ms,
        )

    hold_keys = set()
    observed_targets = {}
    status_dict = status or {}
    ingest_health = status_dict.get("ingest_health")
    if isinstance(ingest_health, dict):
        unreadable = ingest_health.get("unreadable_files")
        if isinstance(unreadable, int) and not isinstance(unreadable, bool) and unreadable > 0:
            alerts.append(_alert(
                "telemetry_unreadable_files",
                WARNING,
                f"遥测目录存在 {unreadable} 个无法读取的 .jsonl 文件，请检查属主与权限",
            ))
    _evaluate_cross_venue_exposure(alerts, hold_keys, hold_prefixes, status_dict.get("accounts"))

    if "disk" in status_dict:
        disk = status_dict.get("disk")
        if not isinstance(disk, dict) or disk.get("state") == "unavailable":
            hold_keys.add("disk_space_low")
        else:
            disk_target = disk.get("path") if isinstance(disk.get("path"), str) and disk.get("path") else None
            free_gib = disk.get("free_gib")
            if (isinstance(free_gib, (int, float))
                    and not isinstance(free_gib, bool)
                    and math.isfinite(free_gib)):
                observed_targets["disk_space_low"] = disk_target
                flywheel_disk = status_dict.get("flywheel")
                capture_path = flywheel_disk.get("capture_dir") if isinstance(flywheel_disk, dict) else None
                warn_gib = DISK_WARN_FREE_GIB
                if disk_target and disk_target == capture_path:
                    warn_gib = CAPTURE_DISK_WARN_FREE_GIB
                free_bytes = disk.get("free_bytes")
                actual_free = free_bytes / (1 << 30) if type(free_bytes) is int and free_bytes >= 0 else free_gib
                if actual_free < DISK_CRIT_FREE_GIB:
                    alerts.append(_alert("disk_space_low", CRITICAL,
                                         f"宿主机磁盘可用空间不足 ({free_gib:.2f} GiB < {DISK_CRIT_FREE_GIB:g} GiB)"))
                elif actual_free < warn_gib:
                    alerts.append(_alert("disk_space_low", WARNING,
                                         f"宿主机磁盘可用空间偏低 ({free_gib:.2f} GiB < {warn_gib:g} GiB)"))
            else:
                hold_keys.add("disk_space_low")

    flywheel = status_dict.get("flywheel")
    if not isinstance(flywheel, dict) or not isinstance(flywheel.get("progress"), dict):
        hold_prefixes.add("flywheel_stalled_")
        hold_keys.add("flywheel_queue_unassigned")
        hold_keys.add("flywheel_seal_failed")
        hold_keys.add("capture_quarantine_large")
    if "flywheel" in status_dict:
        if not isinstance(flywheel, dict):
            hold_keys.add("flywheel_upload_failed")
        else:
            backoff_active = flywheel.get("backoff_active") is True
            progress = flywheel.get("progress")
            progress_unavailable = ()
            if isinstance(progress, dict):
                stalled, progress_unavailable = stalled_archive_alerts(
                    progress, now_ms / 1000, backoff_active=backoff_active
                )
                alerts.extend(stalled)
                hold_prefixes.update(progress_unavailable)
            fw_target = flywheel.get("capture_dir") or flywheel.get("unit")
            if not isinstance(fw_target, str) or not fw_target:
                fw_target = None
            if isinstance(progress, dict):
                if "flywheel_seal_failed" not in progress_unavailable:
                    observed_targets["flywheel_seal_failed"] = fw_target
                if "capture_quarantine_large" not in progress_unavailable:
                    observed_targets["capture_quarantine_large"] = fw_target
            journal_state = flywheel.get("journal_state")
            seal_failures = flywheel.get("seal_failure_count")
            seal_count_valid = type(seal_failures) is int
            if (not isinstance(progress, dict) or "flywheel_seal_failed" in progress_unavailable) and seal_count_valid:
                if seal_failures > 0:
                    hold_keys.discard("flywheel_seal_failed")
                    observed_targets["flywheel_seal_failed"] = fw_target
                    alerts.append(_alert(
                        "flywheel_seal_failed",
                        WARNING,
                        f"采集归档封存失败 {seal_failures} 份，请检查 .seal_failed.json 并清理",
                    ))
                elif journal_state not in ("unavailable", "no_summary") and not isinstance(progress, dict):
                    hold_keys.discard("flywheel_seal_failed")
                    observed_targets["flywheel_seal_failed"] = fw_target
            upload_failures = flywheel.get("upload_failure_count")
            has_upload_failure = (
                isinstance(upload_failures, int)
                and not isinstance(upload_failures, bool)
                and upload_failures > 0
            )
            if has_upload_failure or backoff_active:
                parts = []
                if has_upload_failure:
                    parts.append(f"上传失败 {upload_failures} 项")
                rate_limits = flywheel.get("drive_rate_limit_count")
                if isinstance(rate_limits, int) and not isinstance(rate_limits, bool) and rate_limits > 0:
                    parts.append(f"Drive 限流 {rate_limits} 次")
                retry_utc = flywheel.get("retry_not_before_utc")
                if backoff_active and isinstance(retry_utc, str) and retry_utc:
                    parts.append(f"退避至 {retry_utc}")
                elif backoff_active:
                    parts.append("Drive 退避中")
                detail = "，".join(parts) or "上传异常"
                observed_targets["flywheel_upload_failed"] = fw_target
                alerts.append(_alert("flywheel_upload_failed", WARNING, f"采集归档飞轮{detail}"))
            else:
                backoff_state = flywheel.get("backoff_state")
                backoff_expired = bool(flywheel.get("backoff_expired_by_deadline"))
                upload_zero = (
                    isinstance(upload_failures, int)
                    and not isinstance(upload_failures, bool)
                    and upload_failures == 0
                )
                journal_healthy = (
                    journal_state not in ("unavailable", "no_summary")
                    and (upload_zero or (journal_state == "ok" and "upload_failure_count" not in flywheel))
                )
                backoff_healthy = (
                    flywheel.get("backoff_active") is False
                    and (backoff_state != "unavailable" or backoff_expired)
                )
                if journal_healthy and backoff_healthy:
                    observed_targets["flywheel_upload_failed"] = fw_target
                else:
                    hold_keys.add("flywheel_upload_failed")

    order = {CRITICAL: 0, WARNING: 1}
    return AlertEvaluation(
        sorted(alerts, key=lambda a: (order[a["severity"]], a["key"])),
        hold_keys=hold_keys,
        hold_prefixes=hold_prefixes,
        observed_targets=observed_targets,
        quote_consumers=consumers,
    )


class Alerter:
    """Tracks raised alerts and notifies a webhook on transitions."""

    def __init__(self, webhook="", post=None, clock=time.time):
        self.webhook = webhook
        self.post = post or self._post
        self.clock = clock
        self.active = {}
        self._targets = {}
        self._quote_consumers = frozenset()
        self._delivered = {}
        self.lock = threading.Lock()
        self._delivery_lock = threading.Lock()

    def update(self, alerts):
        now = int(self.clock() * 1000)
        hold_keys = getattr(alerts, "hold_keys", frozenset())
        hold_prefixes = getattr(alerts, "hold_prefixes", ())
        observed_targets = getattr(alerts, "observed_targets", {})
        with self.lock:
            current = {}
            next_targets = {}
            for alert in alerts:
                key = alert["key"]
                previous = self.active.get(key)
                # Keep an established critical exposure open until all accounts
                # can verify it. The partial observation supplies current context.
                if alert.get("coverage") == "partial" and previous and previous["severity"] == CRITICAL:
                    alert = {**alert, "severity": CRITICAL, "message": f"上次确认的裸敞口待复核。{alert['message']}"}
                since = previous["since_ms"] if previous else now
                current[key] = {**alert, "since_ms": since}
                obs_target = observed_targets.get(key, self._targets.get(key))
                next_targets[key] = obs_target
            for key, previous in self.active.items():
                if key in current:
                    continue
                prev_target = self._targets.get(key)
                obs_target = observed_targets.get(key)
                target_mismatch = (
                    prev_target is not None
                    and obs_target is not None
                    and obs_target != prev_target
                )
                if (
                    key in hold_keys
                    or any(key.startswith(prefix) for prefix in hold_prefixes)
                    or target_mismatch
                ):
                    if key.startswith("naked_exposure_") and previous.get("coverage") != "held":
                        previous = {
                            **previous, "coverage": "held",
                            "message": f"观测不全，保留上次记录。{previous['message']}",
                        }
                    current[key] = previous
                    next_targets[key] = prev_target
            self.active = current
            self._targets = next_targets
            self._quote_consumers = getattr(alerts, "quote_consumers", frozenset())
            snapshot = sorted(self.active.values(),
                              key=lambda a: (a["severity"] != CRITICAL, a["key"]))
        if self.webhook:
            self._deliver()
        return snapshot

    def _deliver(self):
        with self._delivery_lock:
            with self.lock:
                current = self.active.copy()
                consumers = self._quote_consumers
            changed = [alert for key, alert in current.items()
                       if key not in self._delivered or self._delivered[key]["severity"] != alert["severity"]]
            resolved = {key: alert for key, alert in self._delivered.items() if key not in current}
            if not (changed or resolved):
                return
            lines = [f"[{a['severity']}] {a['message']}" for a in changed]
            for key, alert in resolved.items():
                action = "retired" if key.startswith("quote_") and key not in consumers else "resolved"
                lines.append(f"[{action}] {alert['message']}")
            try:
                self.post(self.webhook, {"text": "AlephTX\n" + "\n".join(lines)})
            except Exception as exc:  # notification failure must not stop monitoring
                print(f"alert webhook failed: {type(exc).__name__}", flush=True)
            else:
                self._delivered = current

    def snapshot(self):
        with self.lock:
            return sorted(self.active.values(),
                          key=lambda a: (a["severity"] != CRITICAL, a["key"]))

    @staticmethod
    def _post(url, body):
        request = Request(url, data=json.dumps(body).encode(),
                          headers={"Content-Type": "application/json",
                                   "User-Agent": "AlephTX-monitor/1.0"})
        with urlopen(request, timeout=5) as response:
            response.read(1024)


def parse_heartbeat_interval(raw, default=HEARTBEAT_DEFAULT_INTERVAL_SEC):
    """Parse ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC safely, clamping to >=15s."""
    if raw is None or (isinstance(raw, str) and not raw.strip()):
        return float(default)
    if isinstance(raw, bool):
        return float(default)
    try:
        value = float(raw)
    except (TypeError, ValueError):
        return float(default)
    if not math.isfinite(value):
        return float(default)
    return max(HEARTBEAT_MIN_INTERVAL_SEC, value)


def redact_url_origin(url):
    """Return scheme://host[:port] only for http/https URLs, stripping credentials, path tokens, query and fragment."""
    raw = str(url or "").strip()
    if not raw:
        return None
    try:
        parts = urlsplit(raw)
        scheme = (parts.scheme or "").lower()
        host = parts.hostname
        port = parts.port
    except ValueError:
        return "<redacted>"
    if scheme not in ("http", "https") or not host:
        return "<redacted>"
    host_display = f"[{host}]" if ":" in host else host
    return f"{scheme}://{host_display}:{port}" if port is not None else f"{scheme}://{host_display}"


class DeadManHeartbeat:
    """Optional, fail-safe, non-blocking external dead-man switch heartbeat ping."""

    def __init__(
        self,
        url="",
        interval_sec=HEARTBEAT_DEFAULT_INTERVAL_SEC,
        *,
        timeout_sec=HEARTBEAT_TIMEOUT_SEC,
        sender=None,
        clock=time.monotonic,
        wall_clock=time.time,
    ):
        self.url = str(url or "").strip()
        self.enabled = bool(self.url)
        self.interval_sec = parse_heartbeat_interval(interval_sec)
        self.timeout_sec = min(HEARTBEAT_TIMEOUT_SEC, max(0.1, float(timeout_sec)))
        self.sender = sender or self._send
        self.clock = clock
        self.wall_clock = wall_clock
        self.target = redact_url_origin(self.url) if self.enabled else None
        self._lock = threading.Lock()
        self._inflight = False
        self._last_attempt_mono = None
        self._last_ok_ms = None
        self._last_error = None
        self._last_error_ms = None
        self._consecutive_failures = 0
        self._ok_count = 0

    @staticmethod
    def _send(url, timeout_sec):
        parts = urlsplit(url)
        scheme = (parts.scheme or "").lower()
        if scheme not in ("http", "https"):
            raise ValueError("unsupported heartbeat scheme")
        request = Request(
            url,
            method="GET",
            headers={"User-Agent": "AlephTX-monitor/1.0"},
        )
        host = (parts.hostname or "").lower()
        opener = build_opener(ProxyHandler({})).open if host in ("127.0.0.1", "localhost", "::1") else urlopen
        with opener(request, timeout=timeout_sec) as response:
            response.read(256)

    def _run_ping(self):
        try:
            try:
                self.sender(self.url, self.timeout_sec)
            except Exception as exc:  # dead-man ping failure must never disrupt monitoring
                err_label = f"HTTP {exc.code}" if isinstance(exc, HTTPError) else type(exc).__name__
                now_ms = int(self.wall_clock() * 1000)
                with self._lock:
                    self._consecutive_failures += 1
                    self._last_error = err_label
                    self._last_error_ms = now_ms
                print(f"dead-man heartbeat failed ({self.target}): {err_label}", flush=True)
                return False
            else:
                now_ms = int(self.wall_clock() * 1000)
                with self._lock:
                    self._ok_count += 1
                    self._consecutive_failures = 0
                    self._last_ok_ms = now_ms
                    self._last_error = None
                return True
        finally:
            with self._lock:
                self._inflight = False

    def ping_once(self):
        """Send one heartbeat synchronously; returns False when disabled or on failure."""
        if not self.enabled:
            return False
        with self._lock:
            if self._inflight:
                return False
            self._last_attempt_mono = self.clock()
            self._inflight = True
        return self._run_ping()

    def maybe_ping(self, *, async_send=True):
        """Trigger a heartbeat if enabled and interval elapsed; never blocks when async_send=True."""
        if not self.enabled:
            return False
        with self._lock:
            if self._inflight:
                return False
            now_mono = self.clock()
            if self._last_attempt_mono is not None and (now_mono - self._last_attempt_mono) < self.interval_sec:
                return False
            self._last_attempt_mono = now_mono
            self._inflight = True
        if async_send:
            try:
                threading.Thread(target=self._run_ping, name="alephtx-heartbeat", daemon=True).start()
            except BaseException:
                with self._lock:
                    self._inflight = False
                raise
            return True
        self._run_ping()
        return True

    def status(self):
        with self._lock:
            if not self.enabled:
                state = "disabled"
            elif self._consecutive_failures > 0:
                state = "error"
            elif self._ok_count > 0:
                state = "ok"
            else:
                state = "waiting"
            return {
                "enabled": self.enabled,
                "target": self.target,
                "interval_sec": self.interval_sec,
                "state": state,
                "last_ok_ms": self._last_ok_ms,
                "last_error": self._last_error,
                "last_error_ms": self._last_error_ms,
                "consecutive_failures": self._consecutive_failures,
                "ok_count": self._ok_count,
            }


def notify_unit_failure(unit, webhook="", post=None):
    """Emit a CRITICAL systemd unit-failure notice to stderr and optional webhook."""
    msg = f"[critical] systemd unit failed: {unit}"
    print(f"AlephTX {msg}", file=sys.stderr, flush=True)
    if not webhook:
        return False
    sender = post or Alerter._post
    try:
        sender(webhook, {"text": f"AlephTX\n{msg}"})
        return True
    except Exception as exc:  # notification failure must not crash oneshot handler
        print(f"alert webhook failed: {type(exc).__name__}", file=sys.stderr, flush=True)
        return False


def main(argv=None):
    parser = argparse.ArgumentParser(description="AlephTX alert notification helper")
    parser.add_argument(
        "--notify-unit-failure",
        metavar="UNIT",
        required=True,
        help="Send a critical failure alert for the named systemd unit",
    )
    args = parser.parse_args(argv)
    webhook = os.environ.get("ALEPH_MONITOR_ALERT_WEBHOOK", "").strip()
    notify_unit_failure(args.notify_unit_failure, webhook=webhook)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
