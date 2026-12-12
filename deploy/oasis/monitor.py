#!/usr/bin/env python3
"""Loopback dashboard API: feeder quotes, services, accounts, strategy telemetry, and stop control."""

import hmac
import json
import math
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from decimal import Decimal
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, cast
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import Request, urlopen

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover
    tomllib = None

from alerts import Alerter, DeadManHeartbeat, evaluate, parse_heartbeat_interval
from archive_health import archive_progress
from telemetry_store import TelemetryStore

ROOT = Path(__file__).resolve().parent
MATRIX = "/run/aleph-tx-market/aleph-matrix"
DEPTH = "/run/aleph-tx-market/aleph-depth"
SERVICES = (
    "aleph-tx-feeder",
    "aleph-tx-monitor",
    "aleph-tx-live",
    "aleph-tx-arcus-xyz",
    "aleph-tx-arcus-core-mu",
    "aleph-tx-xyz-lighter",
)
# Layout in feeder/shm/matrix.go and feeder/shm/depth.go; IDs in feeder/exchanges/common.go.
NUM_SYMBOLS = 2048
NUM_EXCHANGES = 12
BBO = struct.Struct("<IBBHQdddd16x")
DEPTH_LEVELS = 5
DEPTH_HEADER_SIZE = NUM_SYMBOLS * 8
DEPTH_SLOT = struct.Struct("<IBxHB7xQ20d72x")
DEPTH_MAGIC_V12 = b"ALEPHTX_DEP_V12\x00"
DEPTH_MAGIC_OFFSET = DEPTH_HEADER_SIZE + 184
BBO_ONLY_DEPTH_VENUES = frozenset({"Binance"})
SEQUENCE = struct.Struct("<I")
MARKETS = (("Lighter", "ETH", 2, 1002), ("Lighter", "BTC", 2, 1001),
           ("Hyperliquid", "ETH", 1, 1002), ("Hyperliquid", "BTC", 1, 1001),
           ("Binance", "ETH", 6, 1002), ("Binance", "BTC", 6, 1001))
VENUE_SECTIONS = (("lighter", "Lighter", 2), ("lighter_robinhood", "LighterRH", 8),
                  ("hyperliquid", "Hyperliquid", 1), ("binance", "Binance", 6),
                  ("arcus", "Arcus", 7), ("entropy", "Entropy", 9), ("tradexyz", "TradeXYZ", 10))
FEEDER_CONFIG = os.environ.get("ALEPH_FEEDER_CONFIG", "/etc/aleph-tx/feeder.toml")
ACCOUNT_REFRESH = 20
DEFAULT_STATIC = ROOT / "dashboard" if (ROOT / "dashboard").is_dir() else ROOT.parents[1] / "dashboard" / "dist"
STATIC = Path(os.environ.get("ALEPH_DASHBOARD_DIR", DEFAULT_STATIC)).resolve()
TELEMETRY_DIR = os.environ.get("ALEPH_TELEMETRY_DIR", "/var/lib/aleph-tx-telemetry")
CAPTURE_DIR = os.environ.get("ALEPH_CAPTURE_DIR", "/var/lib/aleph-tx-captures")
DB_PATH = os.environ.get("ALEPH_MONITOR_DB", "/var/lib/aleph-tx-monitor/telemetry.sqlite3")
CONTROL_TOKEN = os.environ.get("ALEPH_MONITOR_CONTROL_TOKEN", "")
ALERT_WEBHOOK = os.environ.get("ALEPH_MONITOR_ALERT_WEBHOOK", "").strip()
HEARTBEAT_URL = os.environ.get("ALEPH_MONITOR_HEARTBEAT_URL", "").strip()
HEARTBEAT_INTERVAL = parse_heartbeat_interval(os.environ.get("ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC"))
ALERT_INTERVAL = 15
_FLYWHEEL_STATE_LOCK = threading.Lock()
_FLYWHEEL_STATE_CACHE: dict[str, dict[str, Any]] = {}


def _reset_flywheel_state_cache() -> None:
    """Clear cached flywheel probe observations (intended for unit tests)."""
    with _FLYWHEEL_STATE_LOCK:
        _FLYWHEEL_STATE_CACHE.clear()


def _flywheel_cache_key(target_dir: Path) -> str:
    try:
        return str(target_dir.resolve())
    except OSError:
        return os.path.abspath(str(target_dir))


def parse_retention_days(raw, default=14.0):
    """Parse ALEPH_MONITOR_RETENTION_DAYS safely without crashing dashboard startup."""
    if raw is None or (isinstance(raw, str) and not raw.strip()):
        return default
    try:
        value = float(raw)
    except (TypeError, ValueError):
        print(f"invalid ALEPH_MONITOR_RETENTION_DAYS={raw!r}; defaulting to {default}", file=sys.stderr, flush=True)
        return default
    if not math.isfinite(value) or value < 0:
        print(
            f"out-of-range ALEPH_MONITOR_RETENTION_DAYS={raw!r}; defaulting to {default}",
            file=sys.stderr,
            flush=True,
        )
        return default
    return value


RETENTION_DAYS = parse_retention_days(os.environ.get("ALEPH_MONITOR_RETENTION_DAYS", "14"))
PRUNE_INTERVAL = 3600
LIVE_UNITS = (
    "aleph-tx-live.service",
    "aleph-tx-arcus-xyz.service",
    "aleph-tx-arcus-core-mu.service",
    "aleph-tx-xyz-lighter.service",
)
# Display names only; which units the emergency stop covers stays defined by LIVE_UNITS alone.
LIVE_LABELS = {
    "aleph-tx-live": "实盘策略",
    "aleph-tx-arcus-xyz": "Arcus-XYZ 套利",
    "aleph-tx-arcus-core-mu": "Arcus-Core MU 策略",
    "aleph-tx-xyz-lighter": "XYZ-Lighter 套利策略",
}
MIME = {".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8",
        ".css": "text/css; charset=utf-8", ".svg": "image/svg+xml", ".png": "image/png",
        ".ico": "image/x-icon", ".json": "application/json", ".woff2": "font/woff2",
        ".map": "application/json"}
LOG_PRIORITY = {"0": "emerg", "1": "alert", "2": "crit", "3": "error", "4": "warn",
                "5": "notice", "6": "info", "7": "debug"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def now_iso():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def read_quote(fd, exchange, symbol, now_ns):
    if not (0 <= symbol < NUM_SYMBOLS and 0 <= exchange < NUM_EXCHANGES):
        return None
    offset = NUM_SYMBOLS * 8 + (symbol * NUM_EXCHANGES + exchange) * BBO.size
    for _ in range(4):
        before = os.pread(fd, SEQUENCE.size, offset)
        raw = os.pread(fd, BBO.size, offset)
        after = os.pread(fd, SEQUENCE.size, offset)
        if len(raw) != BBO.size or len(before) != SEQUENCE.size or len(after) != SEQUENCE.size:
            return None
        seq, msg_type, venue, asset, timestamp, bid, bid_size, ask, ask_size = BBO.unpack(raw)
        if seq & 1 or before != after or raw[:4] != before:
            continue
        if (msg_type != 1 or venue != exchange or asset != symbol or timestamp == 0
                or timestamp > now_ns + 10**9 or bid >= ask
                or not all(math.isfinite(x) and x > 0 for x in (bid, bid_size, ask, ask_size))):
            return None
        age_ms = max(0, (now_ns - timestamp) // 10**6)
        return {"state": "live" if age_ms <= 15000 else "stale", "bid": bid, "ask": ask,
                "mid": bid + (ask - bid) / 2, "spread_bps": (ask - bid) / (bid / 2 + ask / 2) * 10000,
                "age_ms": age_ms}
    return None


def verify_depth_magic(fd: int) -> bool:
    """Verify the 16-byte `ALEPHTX_DEP_V12\\0` ABI magic at `16384 + 184`."""
    try:
        return os.pread(fd, len(DEPTH_MAGIC_V12), DEPTH_MAGIC_OFFSET) == DEPTH_MAGIC_V12
    except OSError:
        return False


def read_depth(
    fd: int,
    exchange: int,
    symbol: int,
    now_ns: int,
    *,
    verify_magic: bool = True,
) -> dict[str, Any] | None:
    """Read a consistent top-5 depth snapshot from `aleph-depth` SHM via seqlock."""
    if not (0 <= symbol < NUM_SYMBOLS and 0 <= exchange < NUM_EXCHANGES):
        return None
    if verify_magic and not verify_depth_magic(fd):
        return None
    offset = DEPTH_HEADER_SIZE + (symbol * NUM_EXCHANGES + exchange) * DEPTH_SLOT.size
    for _ in range(4):
        before = os.pread(fd, SEQUENCE.size, offset)
        raw = os.pread(fd, DEPTH_SLOT.size, offset)
        after = os.pread(fd, SEQUENCE.size, offset)
        if len(raw) != DEPTH_SLOT.size or len(before) != SEQUENCE.size or len(after) != SEQUENCE.size:
            return None
        unpacked = DEPTH_SLOT.unpack(raw)
        seq, venue, asset, _pad1, timestamp = unpacked[:5]
        if seq & 1 or before != after or raw[:4] != before:
            continue
        if venue != exchange or asset != symbol or timestamp == 0 or timestamp > now_ns + 10**9:
            return None
        values = unpacked[5:]
        bids: list[dict[str, float]] = []
        asks: list[dict[str, float]] = []
        for side_offset, target in ((0, bids), (DEPTH_LEVELS * 2, asks)):
            for lvl in range(DEPTH_LEVELS):
                px = values[side_offset + lvl * 2]
                sz = values[side_offset + lvl * 2 + 1]
                if not (math.isfinite(px) and math.isfinite(sz)) or px < 0 or sz < 0:
                    return None
                if px == 0.0 or sz == 0.0:
                    continue
                target.append({"price": px, "size": sz})
        if not bids or not asks or bids[0]["price"] >= asks[0]["price"]:
            return None
        age_ms = max(0, (now_ns - timestamp) // 10**6)
        best_bid = bids[0]["price"]
        best_ask = asks[0]["price"]
        return {
            "state": "live" if age_ms <= 15000 else "stale",
            "age_ms": age_ms,
            "mid": best_bid + (best_ask - best_bid) / 2,
            "spread_bps": (best_ask - best_bid) / (best_bid / 2 + best_ask / 2) * 10000,
            "bids": bids,
            "asks": asks,
        }
    return None


def depth_books(config_path: str | Path | None = None) -> list[dict[str, Any]]:
    """Read-only top-5 depth snapshots for configured markets; degrades gracefully if SHM absent."""
    fd = None
    valid_magic = False
    try:
        fd = os.open(DEPTH, os.O_RDONLY)
        valid_magic = verify_depth_magic(fd)
    except OSError:
        fd = None
    try:
        clock = time.time_ns()
        out: list[dict[str, Any]] = []
        fallback_state = "waiting" if (fd is not None and valid_magic) else "unavailable"
        for venue, symbol, exchange_id, symbol_id, is_optional in configured_markets(config_path):
            if venue in BBO_ONLY_DEPTH_VENUES:
                entry: dict[str, Any] = {
                    "venue": venue,
                    "symbol": symbol,
                    "state": "bbo_only",
                    "bids": [],
                    "asks": [],
                }
            else:
                snap = (
                    read_depth(fd, exchange_id, symbol_id, clock, verify_magic=False)
                    if (fd is not None and valid_magic)
                    else None
                )
                entry = {
                    "venue": venue,
                    "symbol": symbol,
                    **(snap or {"state": fallback_state, "bids": [], "asks": []}),
                }
            if is_optional:
                entry["optional"] = True
            out.append(entry)
        return out
    finally:
        if fd is not None:
            os.close(fd)


def configured_markets(config_path=None):
    target = Path(FEEDER_CONFIG if config_path is None else config_path)
    if tomllib is None or not target.is_file():
        return [(venue, sym, exch, sym_id, False) for venue, sym, exch, sym_id in MARKETS]
    try:
        cfg = tomllib.loads(target.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return [(venue, sym, exch, sym_id, False) for venue, sym, exch, sym_id in MARKETS]
    symbols = cfg.get("symbols") or {"BTC": 1001, "ETH": 1002}
    rows = []
    seen = set()
    for section, label, exch_id in VENUE_SECTIONS:
        sec = cfg.get(section) or {}
        if not sec.get("feeder_enabled"):
            continue
        primary_syms = sec.get("feeder_symbols") or {}
        merged = dict(sec.get("feeder_public_symbols") or {})
        merged.update(primary_syms)
        for ticker in sorted(merged):
            sym_id = symbols.get(ticker)
            if isinstance(sym_id, int) and 0 < sym_id < NUM_SYMBOLS and (exch_id, sym_id) not in seen:
                seen.add((exch_id, sym_id))
                is_optional = section not in ("lighter", "hyperliquid", "binance") or ticker not in primary_syms
                rows.append((label, ticker, exch_id, sym_id, is_optional))
    return rows or [(venue, sym, exch, sym_id, False) for venue, sym, exch, sym_id in MARKETS]


def markets(config_path: str | Path | None = None) -> list[dict[str, Any]]:
    fd = None
    try:
        fd = os.open(MATRIX, os.O_RDONLY)
    except FileNotFoundError:
        pass
    try:
        clock = time.time_ns()
        out: list[dict[str, Any]] = []
        for venue, symbol, exchange_id, symbol_id, is_optional in configured_markets(config_path):
            entry: dict[str, Any] = {
                "venue": venue,
                "symbol": symbol,
                **(
                    (read_quote(fd, exchange_id, symbol_id, clock) if fd is not None else None)
                    or {"state": "waiting"}
                ),
            }
            if is_optional:
                entry["optional"] = True
            out.append(entry)
        return out
    finally:
        if fd is not None:
            os.close(fd)


def services():
    keys = ("Id", "LoadState", "ActiveState", "SubState", "NRestarts", "MainPID", "Result")
    try:
        proc = subprocess.run(["systemctl", "show", "--no-pager", "--property=" + ",".join(keys),
                               *(name + ".service" for name in SERVICES)], capture_output=True,
                              text=True, timeout=2, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return {name: {"ActiveState": "unknown"} for name in SERVICES}
    entries = (dict(line.split("=", 1) for line in block.splitlines() if "=" in line)
               for block in proc.stdout.strip().split("\n\n"))
    by_id = {entry.get("Id", "").removesuffix(".service"): entry for entry in entries}
    return {name: by_id.get(name, {"ActiveState": "unknown"}) for name in SERVICES}


def live_units():
    """Dashboard view of LIVE_UNITS: bare unit names plus display labels, so the UI cannot
    understate what the emergency stop covers."""
    names = [unit.removesuffix(".service") for unit in LIVE_UNITS]
    return [{"unit": name, "label": LIVE_LABELS.get(name, name)} for name in names]


def request_json(url, body=None):
    payload = None if body is None else json.dumps(body).encode()
    request = Request(url, data=payload, headers={"Content-Type": "application/json",
                                                  "User-Agent": "AlephTX-monitor/1.0"})
    with urlopen(request, timeout=5) as response:
        return json.loads(response.read(2_000_000))


def decimal_string(value):
    value = Decimal(value)
    if not value.is_finite():
        raise ValueError("invalid number")
    return str(value)


def position(symbol, size, entry, pnl, liquidation):
    size = decimal_string(size)
    return {"symbol": symbol, "size": size, "entry": None if entry is None else decimal_string(entry),
            "unrealized_pnl": decimal_string(pnl),
            "liquidation": None if liquidation is None else decimal_string(liquidation)}


def lighter_positions(index, base_url="https://mainnet.zklighter.elliot.ai"):
    if not re.fullmatch(r"[0-9]{1,19}", index) or int(index) > 2**63 - 1:
        raise ValueError("invalid account index")
    data = request_json(f"{base_url.rstrip('/')}/api/v1/account?by=index&value={index}")
    if data["code"] != 200:
        raise ValueError("account query failed")
    account = next(a for a in data["accounts"] if a["index"] == int(index))
    rows = []
    for p in account["positions"]:
        size = Decimal(p["position"])
        if size == 0:
            continue
        if not size.is_finite() or size < 0 or p["sign"] not in (-1, 1):
            raise ValueError("invalid Lighter position")
        rows.append(position(p["symbol"], size if p["sign"] == 1 else size.copy_negate(),
                             p["avg_entry_price"], p["unrealized_pnl"], p.get("liquidation_price")))
    return rows


def hyperliquid_positions(address, dex=""):
    if not re.fullmatch(r"0x[0-9a-fA-F]{40}", address):
        raise ValueError("invalid wallet address")
    data = request_json("https://api.hyperliquid.xyz/info",
                        {"type": "clearinghouseState", "user": address, "dex": dex})
    return [position(p["coin"], p["szi"], p.get("entryPx"), p["unrealizedPnl"], p.get("liquidationPx"))
            for item in data["assetPositions"] if Decimal((p := item["position"])["szi"]) != 0]


def arcus_positions(spec):
    if ":" in spec:
        address, idx_str = spec.split(":", 1)
    else:
        address, idx_str = spec, "0"
    if not re.fullmatch(r"0x[0-9a-fA-F]{40}", address):
        raise ValueError("invalid Arcus wallet address")
    if not re.fullmatch(r"[0-9]", idx_str):
        raise ValueError("invalid Arcus account index")
    query = urlencode({"address": address.lower(), "accountIndex": idx_str})
    data = request_json(f"https://api.arcus.xyz/v1/positions?{query}")
    if not isinstance(data, dict) or "positions" not in data:
        msg = data.get("error", "missing Arcus positions") if isinstance(data, dict) else "invalid Arcus response"
        raise ValueError(msg)
    raw_positions = data["positions"]
    items = raw_positions.values() if isinstance(raw_positions, dict) else raw_positions
    rows = []
    for item in items:
        size = Decimal(str(item["size"]))
        if size == 0:
            continue
        if not size.is_finite():
            raise ValueError("invalid Arcus size")
        symbol = item.get("marketDisplayName") or str(item.get("marketId", ""))
        pnl = item.get("unrealizedPnl")
        rows.append(position(symbol, size, item.get("entryPrice"),
                             "0" if pnl is None else pnl, item.get("liquidationPrice")))
    return rows


def bulk_positions(pubkey):
    if not re.fullmatch(r"[1-9A-HJ-NP-Za-km-z]{32,44}", pubkey):
        raise ValueError("invalid BULK pubkey")
    data = request_json("https://mainnet-api1.bulk.trade/api/v1/account",
                        {"type": "fullAccount", "user": pubkey})
    entries = data if isinstance(data, list) else [data]
    rows = []
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        raw_acc = entry.get("fullAccount")
        account = raw_acc if isinstance(raw_acc, dict) else entry
        for item in account.get("positions") or []:
            size = Decimal(str(item["size"]))
            if size == 0:
                continue
            if not size.is_finite():
                raise ValueError("invalid BULK size")
            pnl = item.get("unrealizedPnl")
            rows.append(position(item["symbol"], size, item.get("entryPrice"),
                                 "0" if pnl is None else pnl, item.get("liquidationPrice")))
    return rows


class Accounts:
    def __init__(self, env=None):
        cfg = os.environ if env is None else env
        hl_addr = cfg.get("ALEPH_MONITOR_HL_ADDRESS", "").strip()
        hl_xyz = cfg.get("ALEPH_MONITOR_HL_XYZ_ADDRESS", "").strip() or hl_addr
        hl_io = cfg.get("ALEPH_MONITOR_HL_IO_ADDRESS", "").strip() or hl_addr
        arc_addr = cfg.get("ALEPH_MONITOR_ARCUS_ADDRESS", "").strip()
        arc_idx = cfg.get("ALEPH_MONITOR_ARCUS_INDEX", "").strip() or "0"
        self.sources = (
            ("Lighter", cfg.get("ALEPH_MONITOR_LIGHTER_INDEX", "").strip(), lighter_positions),
            ("LighterRH", cfg.get("ALEPH_MONITOR_LIGHTER_RH_INDEX", "").strip(),
             lambda idx: lighter_positions(idx, "https://api.rh.lighter.xyz")),
            ("Hyperliquid", hl_addr, hyperliquid_positions),
            ("TradeXYZ", hl_xyz, lambda addr: hyperliquid_positions(addr, "xyz")),
            ("Entropy", hl_io, lambda addr: hyperliquid_positions(addr, "io")),
            ("Arcus", f"{arc_addr}:{arc_idx}" if arc_addr else "", arcus_positions),
            ("BULK", cfg.get("ALEPH_MONITOR_BULK_PUBKEY", "").strip(), bulk_positions),
        )
        self.snapshots = {venue: {"state": "waiting" if account else "unconfigured"}
                          for venue, account, _ in self.sources}
        self._consecutive_errors = {venue: 0 for venue, _, _ in self.sources}

    def start(self):
        for venue, account, fetch in self.sources:
            if account:
                threading.Thread(target=self.poll, args=(venue, account, fetch), daemon=True).start()

    def poll_once(self, venue, account, fetch):
        try:
            rows = fetch(account)
            self._consecutive_errors[venue] = 0
            snapshot = {"state": "ready", "positions": rows, "as_of": now_iso()}
        except Exception as exc:
            err_count = self._consecutive_errors.get(venue, 0) + 1
            self._consecutive_errors[venue] = err_count
            error = f"HTTP {exc.code}" if isinstance(exc, HTTPError) else type(exc).__name__
            snapshot = {
                "state": "error",
                "error": error,
                "consecutive_errors": err_count,
                "as_of": now_iso(),
            }
        self.snapshots[venue] = snapshot
        return snapshot

    def poll(self, venue, account, fetch):
        while True:
            self.poll_once(venue, account, fetch)
            time.sleep(ACCOUNT_REFRESH)


def journal_tail(unit, lines):
    """Recent journal lines for one AlephTX unit (requires systemd-journal group)."""
    if unit not in SERVICES:
        raise ValueError("unknown unit")
    proc = subprocess.run(["journalctl", "-u", unit + ".service", "-n", str(lines), "-o", "json",
                           "--no-pager"], capture_output=True, text=True, timeout=4, check=False)
    rows = []
    for line in proc.stdout.splitlines():
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        message = entry.get("MESSAGE")
        if isinstance(message, list):  # journald encodes non-UTF-8 payloads as byte arrays
            message = bytes(message).decode("utf-8", "replace")
        rows.append({"ts_us": int(entry.get("__REALTIME_TIMESTAMP", 0)),
                     "level": LOG_PRIORITY.get(entry.get("PRIORITY", "6"), "info"),
                     "message": ANSI.sub("", str(message or ""))[:2000]})
    return rows


def stop_live():
    """Stop all live strategy units. Each cancels orders and verifies flat on SIGTERM."""
    proc = subprocess.run(["systemctl", "stop", "--no-block", *LIVE_UNITS], capture_output=True,
                          text=True, timeout=10, check=False)
    if proc.returncode != 0:
        raise PermissionError(proc.stderr.strip()[:300] or "systemctl stop failed")
    return live_units()


_CHRONY_SECONDS_RE = re.compile(r"([+-]?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)\s+seconds?\b", re.IGNORECASE)


def _parse_chrony_seconds(raw):
    match = _CHRONY_SECONDS_RE.search(raw)
    if not match:
        raise ValueError(f"invalid chrony seconds field: {raw!r}")
    value = float(match.group(1))
    if not math.isfinite(value):
        raise ValueError(f"non-finite chrony seconds field: {raw!r}")
    return value


def parse_chronyc_tracking(text: str) -> dict[str, Any]:
    """Parse read-only `chronyc tracking` output into offset, delay, dispersion, leap, and UTC bound."""
    fields = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, val = line.split(":", 1)
        fields[key.strip().lower()] = val.strip()

    for required in ("system time", "root delay", "root dispersion", "leap status"):
        if required not in fields:
            raise ValueError(f"missing chronyc tracking field: {required}")

    sys_raw = fields["system time"]
    sys_mag = _parse_chrony_seconds(sys_raw)
    sys_lower = sys_raw.lower()
    if "slow" in sys_lower:
        offset_s = -abs(sys_mag)
    elif "fast" in sys_lower:
        offset_s = abs(sys_mag)
    else:
        offset_s = sys_mag

    last_offset_s = _parse_chrony_seconds(fields["last offset"]) if "last offset" in fields else None
    root_delay_s = _parse_chrony_seconds(fields["root delay"])
    root_dispersion_s = _parse_chrony_seconds(fields["root dispersion"])
    leap_status = fields["leap status"]
    synchronized = leap_status.lower() not in ("not synchronised", "not synchronized", "")
    worst_case_utc_bound_s = abs(offset_s) + abs(root_delay_s) / 2.0 + abs(root_dispersion_s)
    return {
        "offset_s": offset_s,
        "last_offset_s": last_offset_s,
        "root_delay_s": root_delay_s,
        "root_dispersion_s": root_dispersion_s,
        "leap_status": leap_status,
        "synchronized": synchronized,
        "worst_case_utc_bound_s": worst_case_utc_bound_s,
        "worst_case_utc_bound_ms": worst_case_utc_bound_s * 1000.0,
    }


def chrony_status(timeout: float = 2) -> dict[str, Any]:
    """Read-only `chronyc tracking` probe; returns unavailable on missing/error without raising."""
    try:
        proc = subprocess.run(["chronyc", "tracking"], capture_output=True, text=True,
                              timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return {"state": "unavailable", "error": type(exc).__name__}
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()[:200] or f"exit {proc.returncode}"
        return {"state": "unavailable", "error": detail}
    try:
        parsed = parse_chronyc_tracking(proc.stdout)
    except ValueError as exc:
        return {"state": "unavailable", "error": str(exc)}
    return {"state": "ok", **parsed}


def parse_cgroup_cpu_stat(text: str) -> dict[str, Any]:
    """Parse Linux cgroup v2 `cpu.stat` text into throttling and usage counters."""
    raw = {}
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        parts = stripped.split()
        if len(parts) != 2:
            raise ValueError(f"invalid cpu.stat line: {line!r}")
        key, val_str = parts
        try:
            val = int(val_str)
        except ValueError as exc:
            raise ValueError(f"non-integer cpu.stat value for {key}: {val_str!r}") from exc
        if val < 0:
            raise ValueError(f"negative cpu.stat value for {key}: {val}")
        raw[key] = val
    if not raw:
        raise ValueError("empty cpu.stat payload")
    nr_throttled = raw.get("nr_throttled", 0)
    throttled_usec = raw.get("throttled_usec", 0)
    return {
        "nr_throttled": nr_throttled,
        "throttled_usec": throttled_usec,
        "throttled_ms": throttled_usec / 1000.0,
        "nr_periods": raw.get("nr_periods"),
        "usage_usec": raw.get("usage_usec"),
    }


def cgroup_v2_stat_path(
    cgroup_root: str | Path = "/sys/fs/cgroup",
    proc_cgroup_path: str | Path = "/proc/self/cgroup",
) -> Path:
    """Resolve the cgroup v2 `cpu.stat` path from `/proc/self/cgroup`, falling back to root."""
    root = Path(cgroup_root)
    try:
        proc_text = Path(proc_cgroup_path).read_text(encoding="utf-8")
    except OSError:
        return root / "cpu.stat"
    for line in proc_text.splitlines():
        parts = line.strip().split(":", 2)
        if len(parts) == 3 and parts[0] == "0":
            rel = parts[2].lstrip("/")
            return (root / rel / "cpu.stat") if rel else (root / "cpu.stat")
    return root / "cpu.stat"


def cgroup_cpu_status(path: str | Path | None = None) -> dict[str, Any]:
    """Read-only cgroup v2 `cpu.stat` probe; returns unavailable on missing/error without raising."""
    target = Path(path) if path is not None else cgroup_v2_stat_path()
    try:
        text = target.read_text(encoding="utf-8")
        parsed = parse_cgroup_cpu_stat(text)
    except (OSError, ValueError) as exc:
        return {"state": "unavailable", "path": str(target), "error": str(exc)}
    return {"state": "ok", "path": str(target), **parsed}


def disk_status(paths=(CAPTURE_DIR, TELEMETRY_DIR, DB_PATH, "/")):
    candidates = [Path(candidate) for candidate in paths]
    if not candidates:
        return None
    target: Path | None = None
    for candidate in candidates:
        try:
            exists = candidate.exists()
        except OSError as exc:
            return {"state": "unavailable", "path": str(candidate), "error": type(exc).__name__}
        if exists:
            target = candidate
            break
    if target is None:
        target = candidates[0]
        while target != target.parent:
            try:
                if target.exists():
                    break
            except OSError as exc:
                return {"state": "unavailable", "path": str(target), "error": type(exc).__name__}
            target = target.parent
    try:
        usage = shutil.disk_usage(target)
    except OSError as exc:
        return {"state": "unavailable", "path": str(target), "error": type(exc).__name__}
    if usage.total <= 0:
        return {"state": "unavailable", "path": str(target), "error": "non_positive_total"}
    return {
        "state": "ok",
        "path": str(target),
        "free_gib": round(usage.free / (1 << 30), 2),
        "free_bytes": usage.free,
        "total_gib": round(usage.total / (1 << 30), 2),
        "used_pct": round((usage.total - usage.free) / usage.total * 100.0, 1),
    }


def parse_flywheel_journal(text: str) -> dict[str, Any]:
    """Extract the latest flywheel summary and trailing handoff errors from journal lines."""
    summary: dict[str, Any] = {}
    summary_end_idx = -1
    lines = text.splitlines()
    if lines:
        decoder = json.JSONDecoder()
        offsets: list[int] = []
        pos = 0
        for line in lines:
            offsets.append(pos)
            pos += len(line) + 1
        full_text = "\n".join(lines)
        idx = 0
        while idx < len(lines):
            stripped = lines[idx].strip()
            if stripped.startswith("{"):
                start = offsets[idx] + lines[idx].find("{")
                try:
                    parsed, end_pos = decoder.raw_decode(full_text, start)
                except ValueError:
                    parsed = None
                    end_pos = -1
                if isinstance(parsed, dict) and "upload_failure_count" in parsed:
                    end_line = full_text.count("\n", 0, max(end_pos - 1, start))
                    summary = parsed
                    summary_end_idx = end_line
                    idx = end_line + 1
                    continue
            idx += 1

    trailing_failures: list[dict[str, Any]] = []
    for line in lines[summary_end_idx + 1:]:
        stripped = line.strip()
        if not (stripped.startswith("{") and stripped.endswith("}")):
            continue
        try:
            event = json.loads(stripped)
        except ValueError:
            continue
        if isinstance(event, dict) and event.get("event") == "drive_handoff_failed":
            trailing_failures.append(event)

    out: dict[str, Any] = {}
    if summary:
        out["upload_failure_count"] = summary.get("upload_failure_count", 0)
        for key in ("seal_failure_count", "drive_rate_limit_count", "drive_deferred_count", "available_bytes"):
            if key in summary:
                out[key] = summary[key]
    if trailing_failures:
        prev_failures = out.get("upload_failure_count")
        base_failures = prev_failures if isinstance(prev_failures, int) and not isinstance(prev_failures, bool) else 0
        out["upload_failure_count"] = max(base_failures, len(trailing_failures))
        last_err = trailing_failures[-1]
        out["last_error"] = {
            k: last_err.get(k) for k in ("capture", "operation", "artifact", "reason")
            if last_err.get(k) is not None
        }
        rate_hits = sum(1 for item in trailing_failures if item.get("reason") == "rate_limit")
        if rate_hits:
            prev_rl = out.get("drive_rate_limit_count")
            base_rl = prev_rl if isinstance(prev_rl, int) and not isinstance(prev_rl, bool) else 0
            out["drive_rate_limit_count"] = max(base_rl, rate_hits)
    return out


def flywheel_status(capture_dir: str | Path | None = None, *, now: float | None = None) -> dict[str, Any]:
    """Read-only probe of flywheel upload failures and Drive backoff checkpoint."""
    now_ts = time.time() if now is None else now
    target_dir = Path(CAPTURE_DIR if capture_dir is None else capture_dir)
    cache_key = _flywheel_cache_key(target_dir)
    out: dict[str, Any] = {
        "capture_dir": str(target_dir),
        "backoff_active": None,
        "progress": archive_progress(target_dir, now_ts),
    }
    backoff_path = target_dir / ".flywheel_drive_backoff.json"

    try:
        backoff = json.loads(backoff_path.read_text(encoding="utf-8"))
        if not isinstance(backoff, dict):
            raise ValueError("invalid backoff checkpoint type")
    except FileNotFoundError:
        with _FLYWHEEL_STATE_LOCK:
            entry = _FLYWHEEL_STATE_CACHE.get(cache_key)
            if entry is not None:
                entry.pop("backoff", None)
        out["backoff_active"] = False
        out["backoff_state"] = "ok"
    except (OSError, ValueError) as exc:
        out["backoff_state"] = "unavailable"
        out["backoff_error"] = type(exc).__name__
        with _FLYWHEEL_STATE_LOCK:
            cached_backoff = dict((_FLYWHEEL_STATE_CACHE.get(cache_key) or {}).get("backoff") or {})
        until = cached_backoff.get("until")
        if isinstance(until, float) and math.isfinite(until) and until > 0:
            active = now_ts < until
            out["backoff_active"] = active
            out["retry_not_before_utc"] = datetime.fromtimestamp(until, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
            if cached_backoff.get("consecutive") is not None:
                out["backoff_consecutive"] = cached_backoff["consecutive"]
            if not active:
                out["backoff_expired_by_deadline"] = True
    else:
        until = backoff.get("until")
        consecutive = backoff.get("consecutive")
        valid_consec = consecutive if isinstance(consecutive, int) and not isinstance(consecutive, bool) else None
        if isinstance(until, (int, float)) and not isinstance(until, bool) and math.isfinite(until) and until > 0:
            until_f = float(until)
            with _FLYWHEEL_STATE_LOCK:
                entry = _FLYWHEEL_STATE_CACHE.setdefault(cache_key, {})
                entry["backoff"] = {"until": until_f, "consecutive": valid_consec}
            out["backoff_active"] = now_ts < until_f
            out["backoff_state"] = "ok"
            out["retry_not_before_utc"] = datetime.fromtimestamp(until_f, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
            if valid_consec is not None:
                out["backoff_consecutive"] = valid_consec
        else:
            with _FLYWHEEL_STATE_LOCK:
                entry = _FLYWHEEL_STATE_CACHE.get(cache_key)
                if entry is not None:
                    entry.pop("backoff", None)
            out["backoff_active"] = False
            out["backoff_state"] = "ok"

    journal_err: str | None = None
    parsed: dict[str, Any] | None = None
    try:
        proc = subprocess.run(
            ["journalctl", "-u", "aleph-tx-flywheel.service", "-n", "60", "--no-pager", "-o", "cat"],
            capture_output=True, text=True, timeout=2, check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        journal_err = type(exc).__name__
    else:
        if proc.returncode == 0:
            parsed = parse_flywheel_journal(proc.stdout or "")
        else:
            journal_err = f"returncode:{proc.returncode}"

    if parsed is not None and "upload_failure_count" in parsed:
        with _FLYWHEEL_STATE_LOCK:
            entry = _FLYWHEEL_STATE_CACHE.setdefault(cache_key, {})
            entry["journal"] = dict(parsed)
        out["journal_state"] = "ok"
        out.update(parsed)
    elif parsed is not None:
        with _FLYWHEEL_STATE_LOCK:
            cached_journal = dict((_FLYWHEEL_STATE_CACHE.get(cache_key) or {}).get("journal") or {})
        if cached_journal:
            out["journal_state"] = "no_summary"
            out.update(cached_journal)
        else:
            out["journal_state"] = "ok"
    else:
        out["journal_state"] = "unavailable"
        out["journal_error"] = journal_err or "unavailable"
        with _FLYWHEEL_STATE_LOCK:
            cached_journal = dict((_FLYWHEEL_STATE_CACHE.get(cache_key) or {}).get("journal") or {})
        if cached_journal:
            out.update(cached_journal)

    return out


def ingest_loop(store, on_beat=None):
    last_prune = 0.0
    while True:
        try:
            store.ingest()
            now_mono = time.monotonic()
            if on_beat is not None:
                on_beat(now_mono)
            if RETENTION_DAYS > 0 and (last_prune == 0.0 or now_mono - last_prune >= PRUNE_INTERVAL):
                store.prune_expired(RETENTION_DAYS)
                last_prune = now_mono
        except Exception as exc:  # keep serving; the next pass retries
            print(f"telemetry ingest failed: {type(exc).__name__}: {exc}", flush=True)
        time.sleep(2)


def run_alert_pass(store, alerter, accounts=None, *, now_ms=None):
    status = {
        "services": services(),
        "markets": markets(),
        "accounts": accounts.snapshots.copy() if accounts is not None else {},
        "disk": disk_status(),
        "flywheel": flywheel_status(),
    }
    ts_ms = int(time.time() * 1000) if now_ms is None else now_ms
    return alerter.update(evaluate(status, store.alert_summary(now_ms=ts_ms), ts_ms))


def alert_loop(store, alerter, accounts=None, heartbeat=None):
    while True:
        try:
            run_alert_pass(store, alerter, accounts)
            if heartbeat is not None:
                heartbeat.maybe_ping()
        except Exception as exc:  # keep serving; the next pass retries
            print(f"alert evaluation failed: {type(exc).__name__}: {exc}", flush=True)
        time.sleep(ALERT_INTERVAL)


class MonitorHTTPServer(ThreadingHTTPServer):
    release: Any
    accounts: Accounts
    store: TelemetryStore
    alerter: Alerter
    heartbeat: DeadManHeartbeat | None = None


class Handler(BaseHTTPRequestHandler):
    server_version = "AlephTX"
    sys_version = ""

    @property
    def _monitor_server(self) -> MonitorHTTPServer:
        return cast(MonitorHTTPServer, self.server)

    def allowed_host(self):
        # Prevent a third-party website from reading the loopback API via DNS rebinding.
        return re.fullmatch(r"(?:localhost|127\.0\.0\.1)(?::[0-9]{1,5})?", self.headers.get("Host", ""))

    def do_GET(self):
        if not self.allowed_host():
            return self.send_error(403)
        url = urlsplit(self.path)
        if url.path == "/metrics":
            srv = self._monitor_server
            text = format_prometheus_metrics(
                service_map=services(),
                market_rows=markets(),
                disk=disk_status(),
                clock=chrony_status(),
                cpu_stat=cgroup_cpu_status(),
                alerts=srv.alerter.snapshot(),
                summary=srv.store.summary(),
                flywheel=flywheel_status(),
            )
            return self.respond(text.encode("utf-8"), "text/plain; version=0.0.4; charset=utf-8")
        query = {key: values[-1] for key, values in parse_qs(url.query).items()}
        try:
            payload = self.api(url.path, query)
        except (ValueError, KeyError) as exc:
            return self.json({"error": str(exc) or "bad request"}, 400)
        if isinstance(payload, tuple):
            body, status_code = payload
            return self.json(body, status_code)
        if payload is not None:
            return self.json(payload)
        return self.static(url.path)

    def api(self, route: str, q: dict[str, str]) -> dict[str, Any] | tuple[dict[str, Any], int] | None:
        srv = self._monitor_server
        store = srv.store
        if route == "/api/status":
            return {"host": socket.gethostname(), "checked_at": now_iso(),
                    "release": srv.release, "services": services(),
                    "live_units": live_units(),
                    "markets": markets(), "depth": depth_books(),
                    "accounts": srv.accounts.snapshots.copy(),
                    "disk": disk_status(),
                    "flywheel": flywheel_status(),
                    "clock": chrony_status(),
                    "cpu_stat": cgroup_cpu_status(),
                    "ingest_health": store.ingest_health(),
                    "control_enabled": bool(CONTROL_TOKEN),
                    "alerts": srv.alerter.snapshot()}
        if route == "/api/alerts":
            hb = srv.heartbeat.status() if srv.heartbeat is not None else DeadManHeartbeat("").status()
            return {"alerts": srv.alerter.snapshot(), "webhook": bool(ALERT_WEBHOOK), "heartbeat": hb}
        if route == "/api/summary":
            return store.summary(session_id=q.get("session"))
        if route == "/api/fills":
            return {"fills": store.fills(limit=bounded(q.get("limit"), 200, 1000),
                                         before_ms=int(q["before"]) if "before" in q else None,
                                         session_id=q.get("session"))}
        if route == "/api/hedge_fills":
            return {"fills": store.hedge_fills(limit=bounded(q.get("limit"), 200, 1000),
                                               before_ms=int(q["before"]) if "before" in q else None,
                                               session_id=q.get("session"))}
        if route == "/api/basis_fills":
            return store.basis_fills(q.get("session"), limit=bounded(q.get("limit"), 200, 1000),
                                     before_offset=int(q["before_offset"]) if "before_offset" in q else None)
        if route == "/api/orders":
            status = q.get("status", "open")
            if status not in ("open", "all"):
                raise ValueError("status must be open or all")
            return {"orders": store.orders(status=status, limit=bounded(q.get("limit"), 200, 1000),
                                           session_id=q.get("session"))}
        if route == "/api/pnl":
            bucket = q.get("bucket", "5m")
            if bucket not in store.BUCKETS:
                raise ValueError("unsupported bucket")
            since = int(q.get("since", 0))
            return store.pnl_series(bucket, since, session_id=q.get("session"))
        if route == "/api/sessions":
            return {"sessions": store.sessions(limit=bounded(q.get("limit"), 50, 500))}
        if route == "/api/logs":
            try:
                rows = journal_tail(q.get("unit", "aleph-tx-live"), bounded(q.get("lines"), 200, 1000))
            except (OSError, subprocess.TimeoutExpired) as exc:
                return {"error": f"journal unavailable: {exc}"}, 503
            return {"logs": rows}
        if route.startswith("/api/"):
            return {"error": "unknown endpoint"}, 404
        return None

    def do_POST(self):
        if not self.allowed_host():
            return self.send_error(403)
        if urlsplit(self.path).path != "/api/live/stop":
            return self.send_error(404)
        if not CONTROL_TOKEN:
            return self.json({"error": "control disabled"}, 403)
        # A custom header forces a CORS preflight, which this server never approves.
        supplied = self.headers.get("X-Aleph-Control", "")
        if not hmac.compare_digest(supplied.encode(), CONTROL_TOKEN.encode()):
            return self.json({"error": "invalid control token"}, 403)
        expected = self.headers.get("X-Aleph-Expected-Units")
        if expected is not None and set(expected.split(",")) != {item["unit"] for item in live_units()}:
            return self.json({"error": "策略单元已变更，请重新打开停止确认框"}, 409)
        try:
            units = stop_live()
        except (OSError, subprocess.TimeoutExpired, PermissionError) as exc:
            return self.json({"error": str(exc)}, 500)
        print("live strategy stop requested from dashboard", flush=True)
        return self.json({"ok": True, "requested_at": now_iso(), "units": units}, 202)

    def static(self, route):
        target = (STATIC / route.lstrip("/")).resolve()
        if not target.is_relative_to(STATIC) or not target.is_file():
            target = STATIC / "index.html"  # SPA fallback for client-side routes
            if not target.is_file():
                return self.send_error(404)
        immutable = "/assets/" in route
        return self.respond(target.read_bytes(), MIME.get(target.suffix, "application/octet-stream"),
                            cache="public, max-age=31536000, immutable" if immutable else "no-store")

    def json(self, payload, status=200):
        return self.respond(json.dumps(payload, allow_nan=False, default=str).encode(),
                            "application/json", status=status)

    def respond(self, payload, kind, status=200, cache="no-store"):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Cache-Control", cache)
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Content-Security-Policy", "default-src 'self'; style-src 'self' 'unsafe-inline';"
                         " img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_request(self, code="-", size="-"):
        if str(code) not in ("200", "202"):
            super().log_request(code, size)


def bounded(value, default, maximum):
    return max(1, min(int(value), maximum)) if value is not None else default


def _prom_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def _finite_number(value: Any) -> float | None:
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        f = float(value)
        if math.isfinite(f):
            return f
    return None


def format_prometheus_metrics(
    *,
    service_map: dict[str, dict[str, Any]],
    market_rows: list[dict[str, Any]],
    disk: dict[str, Any] | None,
    clock: dict[str, Any],
    cpu_stat: dict[str, Any],
    alerts: list[dict[str, Any]],
    summary: dict[str, Any] | None,
    flywheel: dict[str, Any] | None = None,
) -> str:
    """Format monitor health, market, clock, cgroup, and session telemetry in Prometheus text format."""
    lines = [
        "# HELP alephtx_monitor_up Whether the AlephTX monitor HTTP endpoint is up.",
        "# TYPE alephtx_monitor_up gauge",
        "alephtx_monitor_up 1",
        "# HELP alephtx_monitor_service_active Systemd unit active state (1=active, 0=inactive/unknown).",
        "# TYPE alephtx_monitor_service_active gauge",
    ]
    for unit, info in service_map.items():
        active = 1 if info.get("ActiveState") == "active" else 0
        lines.append(f'alephtx_monitor_service_active{{unit="{_prom_escape(unit)}"}} {active}')

    state_counts: dict[str, int] = {"live": 0, "stale": 0, "waiting": 0}
    for row in market_rows:
        state = str(row.get("state") or "unknown")
        state_counts[state] = state_counts.get(state, 0) + 1
    lines.extend([
        "# HELP alephtx_monitor_markets_total Configured feeder markets grouped by quote state.",
        "# TYPE alephtx_monitor_markets_total gauge",
    ])
    for state, count in state_counts.items():
        lines.append(f'alephtx_monitor_markets_total{{state="{_prom_escape(state)}"}} {count}')

    lines.extend([
        "# HELP alephtx_monitor_disk_free_gib Free disk space in GiB on the telemetry volume.",
        "# TYPE alephtx_monitor_disk_free_gib gauge",
    ])
    if isinstance(disk, dict) and disk.get("state") != "unavailable":
        free_gib = _finite_number(disk.get("free_gib"))
        if free_gib is not None:
            lines.append(f"alephtx_monitor_disk_free_gib {free_gib}")

    lines.extend([
        "# HELP alephtx_monitor_clock_worst_bound_ms Chrony worst-case UTC error bound in milliseconds.",
        "# TYPE alephtx_monitor_clock_worst_bound_ms gauge",
    ])
    if clock.get("state") == "ok":
        bound_ms = _finite_number(clock.get("worst_case_utc_bound_ms"))
        if bound_ms is not None:
            lines.append(f"alephtx_monitor_clock_worst_bound_ms {bound_ms}")

    lines.extend([
        "# HELP alephtx_monitor_cgroup_throttled_ms Cumulative Linux cgroup CPU throttled time in milliseconds.",
        "# TYPE alephtx_monitor_cgroup_throttled_ms gauge",
    ])
    if cpu_stat.get("state") == "ok":
        throttled_ms = _finite_number(cpu_stat.get("throttled_ms"))
        if throttled_ms is not None:
            lines.append(f"alephtx_monitor_cgroup_throttled_ms {throttled_ms}")

    lines.extend([
        "# HELP alephtx_monitor_alerts_active Number of currently active monitor alerts.",
        "# TYPE alephtx_monitor_alerts_active gauge",
        f"alephtx_monitor_alerts_active {len(alerts)}",
    ])

    session = summary.get("session") if isinstance(summary, dict) else None
    lines.extend([
        "# HELP alephtx_monitor_session_fills Fill count for the latest strategy telemetry session.",
        "# TYPE alephtx_monitor_session_fills gauge",
    ])
    if isinstance(session, dict):
        fills = _finite_number(session.get("fills"))
        if fills is not None:
            lines.append(f"alephtx_monitor_session_fills {int(fills)}")

    lines.extend([
        "# HELP alephtx_monitor_session_net_pnl Realized net PnL for the latest strategy telemetry session.",
        "# TYPE alephtx_monitor_session_net_pnl gauge",
    ])
    if isinstance(session, dict):
        net_pnl = _finite_number(session.get("net_pnl"))
        if net_pnl is not None:
            lines.append(f"alephtx_monitor_session_net_pnl {net_pnl}")

    lines.extend([
        "# HELP alephtx_flywheel_upload_failures Latest reported flywheel upload failure count.",
        "# TYPE alephtx_flywheel_upload_failures gauge",
    ])
    if isinstance(flywheel, dict):
        upload_failures = _finite_number(flywheel.get("upload_failure_count"))
        if upload_failures is not None:
            lines.append(f"alephtx_flywheel_upload_failures {int(upload_failures)}")

    lines.extend([
        "# HELP alephtx_flywheel_backoff_active Whether flywheel Drive rate-limit backoff is active (1=yes, 0=no).",
        "# TYPE alephtx_flywheel_backoff_active gauge",
    ])
    if isinstance(flywheel, dict) and isinstance(flywheel.get("backoff_active"), bool):
        backoff_flag = 1 if flywheel.get("backoff_active") else 0
        lines.append(f"alephtx_flywheel_backoff_active {backoff_flag}")

    fw_progress = flywheel.get("progress") if isinstance(flywheel, dict) else None
    fw_queue = fw_progress.get("queue") if isinstance(fw_progress, dict) else None
    fw_quarantine = fw_progress.get("quarantine") if isinstance(fw_progress, dict) else None

    seal_failures = None
    if isinstance(fw_queue, dict) and not fw_queue.get("unavailable"):
        seal_failures = _finite_number(fw_queue.get("rejected_count"))
    if seal_failures is None and isinstance(flywheel, dict):
        seal_failures = _finite_number(flywheel.get("seal_failure_count"))
    lines.extend([
        "# HELP alephtx_flywheel_seal_failures Latest flywheel bronze seal failure / rejected archive count.",
        "# TYPE alephtx_flywheel_seal_failures gauge",
    ])
    if seal_failures is not None:
        lines.append(f"alephtx_flywheel_seal_failures {int(seal_failures)}")

    lines.extend([
        "# HELP alephtx_flywheel_rejected_bytes Total bytes of public captures with unchanged .seal_failed.json.",
        "# TYPE alephtx_flywheel_rejected_bytes gauge",
    ])
    if isinstance(fw_queue, dict) and not fw_queue.get("unavailable"):
        rejected_bytes = _finite_number(fw_queue.get("rejected_bytes"))
        if rejected_bytes is not None:
            lines.append(f"alephtx_flywheel_rejected_bytes {int(rejected_bytes)}")

    lines.extend([
        "# HELP alephtx_capture_quarantine_bytes Total bytes of interrupted capture files stored under quarantine/.",
        "# TYPE alephtx_capture_quarantine_bytes gauge",
    ])
    if isinstance(fw_quarantine, dict) and fw_quarantine.get("unavailable") is False:
        quarantine_bytes = _finite_number(fw_quarantine.get("total_bytes"))
        if quarantine_bytes is not None:
            lines.append(f"alephtx_capture_quarantine_bytes {int(quarantine_bytes)}")

    return "\n".join(lines) + "\n"


def sd_notify_address(socket_path: str | None = None) -> str | bytes | None:
    """Resolve NOTIFY_SOCKET to a Unix datagram address (supporting `@` abstract sockets)."""
    raw = os.environ.get("NOTIFY_SOCKET", "") if socket_path is None else socket_path
    if not raw:
        return None
    if raw.startswith("@"):
        return b"\x00" + raw[1:].encode("utf-8")
    return raw


def sd_notify(msg: bytes, socket_path: str | None = None) -> bool:
    """Send a systemd sd_notify datagram over NOTIFY_SOCKET; no-op returning False when unset."""
    addr = sd_notify_address(socket_path)
    if addr is None:
        return False
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sock:
            sock.sendto(msg, addr)
        return True
    except OSError:
        return False


def watchdog_interval_seconds(default: float = 15.0) -> float:
    """Compute watchdog heartbeat interval from WATCHDOG_USEC/2, capped at `default`."""
    raw = os.environ.get("WATCHDOG_USEC", "").strip()
    if raw:
        try:
            usec = int(raw)
        except ValueError:
            usec = 0
        if usec > 0:
            return min(default, max(0.5, (usec / 1_000_000.0) / 2.0))
    return default


def start_watchdog_thread(
    *,
    stop_event: threading.Event | None = None,
    interval: float | None = None,
    notify_fn: Any = sd_notify,
    liveness_fn: Any = None,
) -> tuple[threading.Event, threading.Thread]:
    """Start a daemon thread emitting `WATCHDOG=1` until `stop_event` is set."""
    event = stop_event if stop_event is not None else threading.Event()
    period = watchdog_interval_seconds() if interval is None else max(0.01, interval)

    def _run() -> None:
        while not event.wait(period):
            if liveness_fn is None or liveness_fn():
                notify_fn(b"WATCHDOG=1")

    thread = threading.Thread(target=_run, name="alephtx-sd-watchdog", daemon=True)
    thread.start()
    return event, thread


if __name__ == "__main__":
    port = int(os.environ.get("ALEPH_MONITOR_PORT", "8765"))
    server = MonitorHTTPServer(("127.0.0.1", port), Handler)
    metadata = ROOT / "release.json"
    server.release = json.loads(metadata.read_text()) if metadata.exists() else None
    server.accounts = Accounts()
    server.accounts.start()
    Path(DB_PATH).parent.mkdir(parents=True, exist_ok=True)
    server.store = TelemetryStore(DB_PATH, TELEMETRY_DIR)
    last_ingest_mono = [time.monotonic()]
    ingest_max_stall = max(30.0, watchdog_interval_seconds() * 3.0)
    threading.Thread(
        target=ingest_loop,
        args=(server.store,),
        kwargs={"on_beat": lambda ts: last_ingest_mono.__setitem__(0, ts)},
        daemon=True,
    ).start()
    server.alerter = Alerter(ALERT_WEBHOOK)
    server.heartbeat = DeadManHeartbeat(HEARTBEAT_URL, HEARTBEAT_INTERVAL)
    threading.Thread(
        target=alert_loop,
        args=(server.store, server.alerter, server.accounts, server.heartbeat),
        daemon=True,
    ).start()
    print(f"AlephTX dashboard listening on http://127.0.0.1:{port}", flush=True)
    sd_notify(b"READY=1")
    stop_watchdog, _ = start_watchdog_thread(
        liveness_fn=lambda: (time.monotonic() - last_ingest_mono[0]) <= ingest_max_stall
    )
    try:
        server.serve_forever()
    finally:
        sd_notify(b"STOPPING=1")
        stop_watchdog.set()
