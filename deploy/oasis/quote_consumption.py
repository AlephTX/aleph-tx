"""Join the current Pair Basis invocation's effective SHM subscriptions to local quotes."""

import hashlib
import json
import re

PAIR_UNIT = "aleph-tx-pair-basis"
PAIR_ROUTE = "pair_basis_portfolio"
SCOPE_KEY = "pair_basis_quote_scope"
_DIGEST = re.compile("[a-f0-9]{64}")
_COUNTS = ("legs", "rest_legs", "invalid_legs")
_MARKET_COUNTS = ("exchange_id", "symbol_id", "connected", "unavailable")


def source_digest(matrix, depth):
    """The Rust writer hashes the same two configured paths, without resolving or opening them."""
    return hashlib.sha256(f"{matrix}\0{depth}".encode()).hexdigest()


def invocation_digest(value):
    if isinstance(value, str) and re.fullmatch("[a-fA-F0-9]{32}", value) and int(value, 16):
        return hashlib.sha256(value.lower().encode()).hexdigest()
    return None


def _counts_valid(row, names):
    return all(type(row.get(k)) is int and row[k] >= 0 for k in names)


def _digest_valid(value):
    return isinstance(value, str) and _DIGEST.fullmatch(value) is not None


def valid_manifest(data):
    # Never accept a subset of a malformed manifest, or store unknown fields.
    if not isinstance(data, dict) or set(data) != {"version", "invocation", "markets", *_COUNTS}:
        return False
    if type(data["version"]) is not int or data["version"] != 1 or not _digest_valid(data["invocation"]):
        return False
    if not _counts_valid(data, _COUNTS) or not data["legs"] or data["legs"] % 2:
        return False
    if not isinstance(data["markets"], list):
        return False
    legs = data["rest_legs"] + data["invalid_legs"]
    seen = set()
    for row in data["markets"]:
        if not isinstance(row, dict) or set(row) != {"source", *_MARKET_COUNTS}:
            return False
        if not _counts_valid(row, _MARKET_COUNTS) or not _digest_valid(row["source"]):
            return False
        key = row["source"], row["exchange_id"], row["symbol_id"]
        count = row["connected"] + row["unavailable"]
        if key in seen or not count:
            return False
        seen.add(key)
        legs += count
    return legs == data["legs"]


def record_consumption(db, sid, record):
    """Immutable session metadata. Conflicts invalidate the mapping until a new session."""
    data = record.get("quote_consumption")
    encoded = None
    if record.get("session_id") == sid and valid_manifest(data):
        encoded = json.dumps(data, sort_keys=True, separators=(",", ":"))
    db.execute(
        "INSERT INTO quote_consumption(session_id, manifest) VALUES(?, ?) "
        "ON CONFLICT(session_id) DO UPDATE SET manifest=NULL "
        "WHERE quote_consumption.manifest IS NOT excluded.manifest",
        (sid, encoded),
    )


def _active_manifest(services, summary):
    unit_sessions = summary.get("unit_sessions")
    entry = unit_sessions.get(PAIR_UNIT) if isinstance(unit_sessions, dict) else None
    if not isinstance(entry, dict) or entry.get("telemetry_status") != "ok":
        return None
    session = entry.get("session")
    if not isinstance(session, dict) or session.get("stopped_ms") is not None or session.get("exchange") != PAIR_ROUTE:
        return None
    data = entry.get("quote_consumption")
    if not isinstance(data, dict) or not valid_manifest(data):
        return None
    if data["invocation"] != services[PAIR_UNIT].get("invocation"):
        return None
    return data


def quote_alerts(status, summary):
    """Return active warnings, unknown scopes to hold, and the keys that still have consumers."""
    services = status.get("services", {})
    pair_state = services.get(PAIR_UNIT, {}).get("ActiveState")
    live_state = services.get("aleph-tx-live", {}).get("ActiveState")
    live_active = live_state == "active"
    warnings = {}
    holds = set()
    consumers = set()
    expected = {}
    degraded = set()
    if pair_state == "active":
        manifest = _active_manifest(services, summary)
        if manifest is None:
            degraded.add("缺少本次启动的完整组合行情清单")
        else:
            if manifest["invalid_legs"]:
                degraded.add(f'{manifest["invalid_legs"]} 腿行情配置不完整')
            for row in manifest["markets"]:
                if row["source"] != status.get("quote_source"):
                    degraded.add("组合与监控的 SHM 来源不匹配")
                    continue
                expected[row["exchange_id"], row["symbol_id"]] = row
    if any(state not in (None, "active", "inactive", "failed") for state in (pair_state, live_state)):
        holds.update(("quote_", SCOPE_KEY))

    markets = status.get("markets") or []
    if (expected or live_active) and not markets:
        degraded.add("无法读取行情源或订阅配置")
    elif expected or live_active:
        for market in markets:
            venue, symbol = market.get("venue"), market.get("symbol")
            exchange_id, symbol_id = market.get("exchange_id"), market.get("symbol_id")
            row = expected.pop((exchange_id, symbol_id), None)
            if row is None and (not live_active or market.get("optional")):
                continue
            # A shared numeric key survives ticker changes and handover between consumers.
            if exchange_id is not None and symbol_id is not None:
                key = f"quote_shm_{exchange_id}_{symbol_id}"
            else:
                key = f"quote_{venue}_{symbol}"
            consumers.add(key)
            state = market.get("state")
            issues = []
            if row and row["unavailable"]:
                issues.append(f'{row["unavailable"]} 腿未接入 SHM')
            if state != "live":
                issues.append("行情过期" if state == "stale" else "行情缺失")
            if issues:
                affected = f'，组合涉及 {row["unavailable"] + row["connected"]} 腿' if row else ""
                warnings[key] = f"{venue} {symbol} {'，'.join(issues)}{affected}"
        for (exchange_id, symbol_id), row in expected.items():
            key = f"quote_shm_{exchange_id}_{symbol_id}"
            consumers.add(key)
            warnings[key] = (f"SHM 场所 {exchange_id} 标的 {symbol_id} 未配置订阅，"
                             f'组合涉及 {row["connected"] + row["unavailable"]} 腿')
    if degraded:
        warnings[SCOPE_KEY] = "，".join(sorted(degraded))
        holds.add("quote_")
    return warnings, holds, consumers
