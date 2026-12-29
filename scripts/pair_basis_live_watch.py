"""Read the Tokyo loopback monitor during a trading hold. Never call an exchange.

Emit fixed, redacted fields only. This is a separate observer of the existing
cache. A clean sample cannot certify orders, pending intents or a restart.
"""

from __future__ import annotations

import argparse
import datetime
import json
import math
import time
from decimal import Decimal
from http.client import HTTPConnection

PAIR = ("Hyperliquid", "TradeXYZ", "Entropy", "Arcus")
SOURCES = (*PAIR, "Lighter", "LighterRH", "BULK")
TRADING = (
    "aleph-tx-pair-basis",
    "aleph-tx-live",
    "aleph-tx-arcus-xyz",
    "aleph-tx-entropy-lighter",
    "aleph-tx-arcus-rh",
    "aleph-tx-arcus-core-mu",
    "aleph-tx-xyz-lighter",
    "aleph-tx-lighter-queue-mm",
)
SUPPORT = ("aleph-tx-feeder", "aleph-tx-monitor")
OPTIONAL = (
    "aleph-tx-entropy-lighter",
    "aleph-tx-arcus-rh",
    "aleph-tx-arcus-core-mu",
    "aleph-tx-xyz-lighter",
    "aleph-tx-lighter-queue-mm",
)
INTERVAL = 15
FRESH_SECONDS = 60
MAX_BYTES = 8 * 1024 * 1024
INCOMPLETE = {"monitor_unavailable", "monitor_stale", "release_change", "coverage_change",
              "alerts_unavailable", "service_coverage_change"}


def _get(endpoint: str) -> dict:
    if endpoint not in ("/api/status", "/api/alerts"):
        raise ValueError
    client = HTTPConnection("127.0.0.1", 8765, timeout=5)
    try:
        client.request("GET", endpoint)
        response = client.getresponse()
        raw = response.read(MAX_BYTES + 1)
        if response.status != 200 or len(raw) > MAX_BYTES:
            raise ValueError
        return json.loads(raw)
    finally:
        client.close()


def _timestamp(stamp: str) -> float:
    parsed = datetime.datetime.fromisoformat(stamp.replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        raise ValueError
    return parsed.timestamp()


def _alert_set(rows: object, reasons: set[str]) -> frozenset:
    """The alert key can contain an instrument. Keep identities in memory only."""
    if not isinstance(rows, list):
        reasons.add("alerts_unavailable")
        return frozenset()
    result = set()
    for row in rows:
        if not isinstance(row, dict):
            reasons.add("alerts_unavailable")
            continue
        key, severity = row.get("key"), row.get("severity")
        if not isinstance(key, str) or not key or severity not in ("warning", "critical"):
            reasons.add("alerts_unavailable")
            continue
        coverage, since = row.get("coverage"), row.get("since_ms")
        if coverage not in (None, "partial", "held") or (since is not None and type(since) is not int):
            reasons.add("alerts_unavailable")
            coverage, since = None, None
        result.add((key, severity, coverage, since))
    return frozenset(result)


def _alert_state(status: dict, alerts: dict, previous: dict, reasons: set[str], now: float) -> dict:
    # The two GETs are independent. Retain every observed risk, including one
    # that appeared or cleared while the requests were in flight.
    first = _alert_set(status.get("alerts"), reasons)
    second = _alert_set(alerts.get("alerts"), reasons)
    if "alerts_unavailable" not in reasons and (first != second or first != previous.get("alerts", first)):
        reasons.add("alert_transition")
    previous["alerts"] = second
    all_seen = first | second
    keys = {row[0] for row in all_seen}
    critical = {row[0] for row in all_seen if row[1] == "critical"}
    if critical:
        reasons.add("critical")
    if keys - critical:
        reasons.add("other_alert")
    if any(key.startswith("naked_exposure_") for key in keys):
        reasons.add("exposure_alert")
    if any(row[2] in ("held", "partial") for row in all_seen):
        reasons.add("incomplete_alert")
    enabled = False
    try:
        heartbeat = alerts["heartbeat"]
        if type(heartbeat["enabled"]) is not bool or type(alerts["webhook"]) is not bool:
            raise ValueError
        enabled = heartbeat["enabled"]
        if enabled:
            stamp = heartbeat.get("last_ok_ms")
            interval = heartbeat.get("interval_sec")
            if (heartbeat.get("state") != "ok" or type(stamp) is not int
                    or type(interval) not in (int, float) or not math.isfinite(interval) or interval <= 0
                    or not -1 <= now - stamp / 1000 <= 2 * interval + INTERVAL):
                reasons.add("heartbeat_fault")
    except (TypeError, KeyError, ValueError, OverflowError):
        reasons.add("alerts_unavailable")
    return dict(alert_count=len(keys), critical=len(critical), webhook_configured=alerts.get("webhook") is True,
                heartbeat_enabled=enabled)


def _service_state(status: dict, previous: dict, reasons: set[str]) -> None:
    services = status.get("services")
    if not isinstance(services, dict):
        reasons.add("monitor_unavailable")
        return
    roster = status.get("live_units")
    if not isinstance(roster, list):
        roster = []
    advertised = {r["unit"] for r in roster if isinstance(r, dict) and isinstance(r.get("unit"), str)}
    if (advertised != set(TRADING) or len(roster) != len(advertised)
            or set(services) != set((*TRADING, *SUPPORT))):
        reasons.add("service_coverage_change")
    for unit in advertised.difference(TRADING):
        record = services.get(unit)
        if isinstance(record, dict) and not _stopped(record):
            reasons.add("trading_not_stopped")
    for unit in (*TRADING, *SUPPORT):
        svc = services.get(unit)
        if not isinstance(svc, dict):
            reasons.add("service_coverage_change")
            continue
        load = svc.get("LoadState")
        absent = unit in OPTIONAL and load == "not-found" and _stopped(svc)
        if svc.get("Id") != unit + ".service" or (load != "loaded" and not absent):
            reasons.add("service_coverage_change")
        identity = (svc.get("MainPID"), svc.get("NRestarts"), load)
        if not all(isinstance(value, str) and value.isascii() and value.isdigit() for value in identity[:2]):
            reasons.add("service_change")
        elif identity != previous.get(unit, identity):
            reasons.add("service_change")
        previous[unit] = identity
        if unit in TRADING:
            if not _stopped(svc):
                reasons.add("trading_not_stopped")
            if svc.get("Result") != "success":
                reasons.add("trading_unit_fault")
        elif (svc.get("ActiveState"), svc.get("SubState")) != ("active", "running") or svc.get("MainPID") == "0":
            reasons.add("support_unit_fault")
    health = status.get("ingest_health")
    if not isinstance(health, dict):
        reasons.add("telemetry_unreadable")
        return
    if health.get("unreadable_files", 0):
        reasons.add("telemetry_unreadable")
    for key, reason in (("corrupt_lines", "telemetry_corrupt"), ("truncated_files", "telemetry_truncated"),
                        ("unreadable_errors", "telemetry_unreadable")):
        # The store omits unreadable_errors until the first failed ingest.
        count = health.get(key, 0 if key == "unreadable_errors" else None)
        if type(count) is not int or count < 0:
            reasons.add("telemetry_unreadable")
            continue
        before = previous.get(key, 0)
        if count != before:
            reasons.add(reason if count > before else "telemetry_reset")
        previous[key] = count


def _stopped(svc: dict) -> bool:
    return (svc.get("ActiveState"), svc.get("SubState"), svc.get("MainPID")) == ("inactive", "dead", "0")


def _positions(rows: list) -> tuple:
    current = []
    for position in rows:
        symbol = position["symbol"]
        qty = Decimal(str(position["size"]))
        if not isinstance(symbol, str) or not symbol.strip() or not qty.is_finite() or not qty:
            raise ValueError
        current.append((symbol, qty))
    return tuple(sorted(current))


def assess(status: dict, alerts: dict, now: float, release: str, previous: dict | None = None) -> dict:
    reasons: set[str] = set()
    try:
        if status["release"]["id"] != release:
            reasons.add("release_change")
        if not -1 <= now - _timestamp(status["checked_at"]) <= INTERVAL:
            reasons.add("monitor_stale")
    except (KeyError, TypeError, ValueError, AttributeError, OSError, OverflowError):
        reasons.add("monitor_unavailable")
    # Validate the full sample before changing any prior baseline.
    next_state = dict(previous or {})
    _service_state(status, next_state, reasons)
    alert_state = _alert_state(status, alerts, next_state, reasons, now)
    accounts = status.get("accounts")
    if not isinstance(accounts, dict):
        reasons.add("monitor_unavailable")
        accounts = {}
    elif set(accounts) != set(SOURCES):
        reasons.add("coverage_change")
    fresh, exposed, throttled, changed = [], [], [], []
    # A replay of an earlier successful read cannot clear a later poll error
    # or a conflicting timestamp. Wait for a genuinely newer cache entry.
    blocked = dict(next_state.get("blocked", {}))
    for venue in SOURCES:
        snapshot = accounts.get(venue, {})
        if not isinstance(snapshot, dict):
            reasons.add("monitor_unavailable")
            continue
        if snapshot.get("error") == "HTTP 429":
            throttled.append(venue)
        if snapshot.get("state") != "ready" or not isinstance(snapshot.get("positions"), list):
            reasons.add("account_unknown")
            if snapshot.get("state") == "error" and snapshot.get("as_of"):
                try:
                    failed = _timestamp(snapshot["as_of"])
                except (TypeError, ValueError, AttributeError, OSError, OverflowError):
                    reasons.add("monitor_unavailable")
                    continue
                if failed <= now + 1:
                    floor = max(failed, next_state.get(venue, (0,))[0], blocked.get(venue, (0,))[0])
                    blocked[venue] = (floor, "account_clock_regression")
            continue
        try:
            stamp = _timestamp(snapshot["as_of"])
            positions = _positions(snapshot["positions"])
        except (ArithmeticError, AttributeError, KeyError, OSError, TypeError, ValueError):
            reasons.add("monitor_unavailable")
            continue
        age = now - stamp
        if not -1 <= age <= FRESH_SECONDS:
            reasons.add("account_stale")
            continue
        if venue in blocked:
            floor, failure = blocked[venue]
            if stamp <= floor:
                reasons.add(failure)
                continue
            del blocked[venue]
        if venue in next_state:
            baseline, old_positions = next_state[venue]
            if stamp < baseline:
                reasons.add("account_clock_regression")
                blocked[venue] = (baseline, "account_clock_regression")
                continue
            if old_positions != positions:
                if stamp == baseline:
                    reasons.add("account_snapshot_conflict")
                    blocked[venue] = (baseline, "account_snapshot_conflict")
                    continue
                changed.append(venue)
        next_state[venue] = stamp, positions
        fresh.append(max(0, math.ceil(age)))
        if snapshot["positions"]:
            exposed.append(venue)
            reasons.add("pair_positions" if venue in PAIR else "outside_pair_positions")
    if throttled:
        reasons.add("http_429")
    if changed:
        reasons.add("position_change")
    if "monitor_unavailable" in reasons:
        # Do not report coverage or advance baselines after a damaged sample.
        # Retain independent evidence of a risk even on a failed status GET.
        if not reasons.difference({"monitor_unavailable", "alerts_unavailable", "account_unknown"}):
            return _unknown()
        fresh.clear()
    if previous is not None and not reasons.intersection(INCOMPLETE):
        next_state["blocked"] = blocked
        previous.update(next_state)
    elif previous is not None and reasons.intersection(INCOMPLETE) == {"service_coverage_change"}:
        # A service mask or roster discrepancy keeps the full connection
        # baseline pending. Preserve comparisons on independently timestamped
        # account caches; never clear a service warning or advance its baseline.
        for venue in SOURCES:
            if venue in next_state:
                previous[venue] = next_state[venue]
        previous["blocked"] = blocked
    return dict(
        state="attention" if reasons else "observed", reasons=sorted(reasons), **alert_state,
        fresh=len(fresh), oldest_s=max(fresh, default=None), exposed=exposed, throttled=throttled,
        position_changes=changed, orders_verified=False, live_authorized=False,
    )


def _unknown() -> dict:
    return dict(state="unknown", reasons=["monitor_unavailable"], orders_verified=False, live_authorized=False)


def _read(endpoint: str) -> dict:
    try:
        value = _get(endpoint)
        return value if isinstance(value, dict) else {}
    except Exception:
        return {}


def snapshot(release: str, previous: dict) -> dict:
    status = _read("/api/status")
    alerts = _read("/api/alerts")
    try:
        return assess(status, alerts, time.time(), release, previous)
    except Exception:
        # Never print upstream diagnostics, URLs, account or order data.
        return _unknown()


def observe(release: str, seconds: int) -> None:
    if not 1 <= seconds <= 86400:
        raise ValueError
    end = time.monotonic() + seconds
    connected = time.time()
    baseline: dict[str, float] = {}
    pending = True
    previous: dict = {}
    while time.monotonic() < end:
        start = time.monotonic()
        row = snapshot(release, previous)
        if pending and row["state"] != "unknown":
            if row["fresh"] == len(SOURCES) and not INCOMPLETE.intersection(row["reasons"]):
                if not baseline:
                    baseline = {v: max(connected, previous[v][0]) for v in SOURCES}
                pending = any(previous[v][0] <= baseline[v] for v in SOURCES)
            if pending:
                row["state"] = "attention"
                row["reasons"] = sorted([*row["reasons"], "baseline_pending"])
        print(json.dumps(dict(row, at=int(time.time())), allow_nan=False), flush=True)
        time.sleep(max(0, min(end, start + INTERVAL) - time.monotonic()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", required=True)
    parser.add_argument("--seconds", type=int, default=1)
    options = parser.parse_args()
    observe(options.release, options.seconds)

