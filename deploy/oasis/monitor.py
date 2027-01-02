#!/usr/bin/env python3
"""Loopback dashboard API: feeder quotes, services, accounts, strategy telemetry, and stop control."""

import hmac
import json
import math
import os
import queue
import re
import select
import shutil
import socket
import stat
import struct
import subprocess
import sys
import threading
import time
import zlib
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
from email.utils import parsedate_to_datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, cast
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import BaseHandler, Request, build_opener, urlopen

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover
    tomllib = None

if __package__:
    from .alerts import (
        QUOTE_STALE_MS,
        Alerter,
        DeadManHeartbeat,
        FeederDeltaTracker,
        disk_severity,
        evaluate,
        parse_critical_realert_sec,
        parse_disk_warn_free_gib,
        parse_heartbeat_interval,
    )
    from .archive_health import archive_progress
    from .quote_consumption import invocation_digest, source_digest
    from .telemetry_store import TelemetryStore, is_mainnet_session
else:
    from alerts import (
        QUOTE_STALE_MS,
        Alerter,
        DeadManHeartbeat,
        FeederDeltaTracker,
        disk_severity,
        evaluate,
        parse_critical_realert_sec,
        parse_disk_warn_free_gib,
        parse_heartbeat_interval,
    )
    from archive_health import archive_progress
    from quote_consumption import invocation_digest, source_digest
    from telemetry_store import TelemetryStore, is_mainnet_session

ROOT = Path(__file__).resolve().parent
MATRIX = "/run/aleph-tx-market/aleph-matrix"
DEPTH = "/run/aleph-tx-market/aleph-depth"
SERVICES = (
    "aleph-tx-feeder",
    "aleph-tx-monitor",
    "aleph-tx-live",
    "aleph-tx-arcus-xyz",
    "aleph-tx-pair-basis",
    "aleph-tx-entropy-lighter",
    "aleph-tx-arcus-rh",
    "aleph-tx-arcus-core-mu",
    "aleph-tx-xyz-lighter",
    "aleph-tx-lighter-queue-mm",
)
# Layout in feeder/shm/matrix.go and feeder/shm/depth.go; IDs in feeder/exchanges/common.go.
NUM_SYMBOLS = 2048
NUM_EXCHANGES = 12
BBO = struct.Struct("<IBBHQdddd16x")
BBO_V2 = struct.Struct("<IBBHQddddQQ")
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
def _parse_bool_env(raw: str | None, *, default: bool) -> bool:
    if raw is None:
        return default
    norm = raw.strip().lower()
    if norm in ("0", "false", "no", "off"):
        return False
    if norm in ("1", "true", "yes", "on"):
        return True
    return default


TELEMETRY_DIR = os.environ.get("ALEPH_TELEMETRY_DIR", "/var/lib/aleph-tx-telemetry")
CAPTURE_DIR = os.environ.get("ALEPH_CAPTURE_DIR", "/var/lib/aleph-tx-captures")
CAPTURE_ENABLED = _parse_bool_env(os.environ.get("ALEPH_MONITOR_CAPTURE_ENABLED"), default=True)
DISK_WARN_FREE_GIB = parse_disk_warn_free_gib(os.environ.get("ALEPH_MONITOR_DISK_WARN_FREE_GIB"))
DB_PATH = os.environ.get("ALEPH_MONITOR_DB", "/var/lib/aleph-tx-monitor/telemetry.sqlite3")
CONTROL_TOKEN = os.environ.get("ALEPH_MONITOR_CONTROL_TOKEN", "")
ALERT_WEBHOOK = os.environ.get("ALEPH_MONITOR_ALERT_WEBHOOK", "").strip()
CRITICAL_REALERT_SEC = parse_critical_realert_sec(os.environ.get("ALEPH_MONITOR_CRITICAL_REALERT_SEC"))
HEARTBEAT_URL = os.environ.get("ALEPH_MONITOR_HEARTBEAT_URL", "").strip()
HEARTBEAT_INTERVAL = parse_heartbeat_interval(os.environ.get("ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC"))
ALERT_INTERVAL = 15
DEFAULT_REQUEST_TIMEOUT_S = 10.0
DEFAULT_SSE_WRITE_TIMEOUT_S = 5.0
DEFAULT_MAX_CONNECTIONS = 32
DEFAULT_MAX_SSE_CLIENTS = 8
DEFAULT_BOOK_STREAM_INTERVAL_S = 0.2
DEFAULT_BOOK_STREAM_KEEPALIVE_S = 5.0
FEEDER_METRICS_URL = os.environ.get("ALEPH_FEEDER_METRICS_URL", "http://127.0.0.1:9102/metrics").strip()
HEALTH_CACHE_TTLS: dict[str, float] = {
    "services": 2.0,
    "disk": 5.0,
    "cpu_stat": 5.0,
    "feeder_metrics": 5.0,
    "clock": 10.0,
    "flywheel": 15.0,
}
MAX_COVERAGE_FILE_BYTES = 2_000_000
SECURITY_HEADERS: tuple[tuple[str, str], ...] = (
    ("X-Frame-Options", "DENY"),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
    (
        "Content-Security-Policy",
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; "
        "img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; "
        "object-src 'none'; base-uri 'self'; form-action 'none'",
    ),
)
_FORBIDDEN_COVERAGE_RE = re.compile(r"(?i)(w(?:indow)?[-_]?4[1-6]|hold[-_]?out|sealed|vault)")
_DARWIN_OS_ROOT_SYMLINKS = frozenset({"/var", "/tmp", "/etc"})
_VALID_COVERAGE_STATUSES = frozenset({"healthy", "degraded", "missing"})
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
    "aleph-tx-pair-basis.service",
    "aleph-tx-entropy-lighter.service",
    "aleph-tx-arcus-rh.service",
    "aleph-tx-arcus-core-mu.service",
    "aleph-tx-xyz-lighter.service",
    "aleph-tx-lighter-queue-mm.service",
)
# Display names only; which units the emergency stop covers stays defined by LIVE_UNITS alone.
LIVE_LABELS = {
    "aleph-tx-live": "实盘策略",
    "aleph-tx-arcus-xyz": "Arcus-XYZ 套利",
    "aleph-tx-pair-basis": "多所对冲组合",
    "aleph-tx-entropy-lighter": "Entropy-Lighter 套利策略",
    "aleph-tx-arcus-rh": "Arcus-RH 激励做市",
    "aleph-tx-arcus-core-mu": "Arcus-Core MU 策略",
    "aleph-tx-xyz-lighter": "XYZ-Lighter 套利策略",
    "aleph-tx-lighter-queue-mm": "Lighter 队列做市",
}
MIME = {".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8",
        ".css": "text/css; charset=utf-8", ".svg": "image/svg+xml", ".png": "image/png",
        ".ico": "image/x-icon", ".json": "application/json", ".woff2": "font/woff2",
        ".map": "application/json"}
LOG_PRIORITY = {"0": "emerg", "1": "alert", "2": "crit", "3": "error", "4": "warn",
                "5": "notice", "6": "info", "7": "debug"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")


_SYSTEMD_NOTIFY_ENV_KEYS = ("NOTIFY_SOCKET", "WATCHDOG_PID", "WATCHDOG_USEC")


def _subprocess_env() -> dict[str, str] | None:
    """Strip systemd notify/watchdog vars so child tools never emit spurious sd_notify datagrams."""
    if not any(k in os.environ for k in _SYSTEMD_NOTIFY_ENV_KEYS):
        return None
    return {k: v for k, v in os.environ.items() if k not in _SYSTEMD_NOTIFY_ENV_KEYS}


def _subprocess_env_kwargs() -> dict[str, Any]:
    env = _subprocess_env()
    return {"env": env} if env is not None else {}


def now_iso():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def read_quote(fd, exchange, symbol, now_ns):
    if not (0 <= symbol < NUM_SYMBOLS and 0 <= exchange < NUM_EXCHANGES):
        return None
    offset = NUM_SYMBOLS * 8 + (symbol * NUM_EXCHANGES + exchange) * BBO.size
    for _ in range(4):
        try:
            before = os.pread(fd, SEQUENCE.size, offset)
            raw = os.pread(fd, BBO.size, offset)
            after = os.pread(fd, SEQUENCE.size, offset)
        except OSError:
            return None
        if len(raw) != BBO.size or len(before) != SEQUENCE.size or len(after) != SEQUENCE.size:
            return None
        seq, msg_type, venue, asset, timestamp, bid, bid_size, ask, ask_size, feeder_receipt_ns, _pad = (
            BBO_V2.unpack(raw)
        )
        if seq & 1 or before != after or raw[:4] != before:
            continue
        if (msg_type != 1 or venue != exchange or asset != symbol or timestamp == 0
                or timestamp > now_ns + 10**9 or bid >= ask
                or not all(math.isfinite(x) and x > 0 for x in (bid, bid_size, ask, ask_size))):
            return None
        source_age_ms = max(0, (now_ns - timestamp) // 10**6)
        has_receipt = (
            feeder_receipt_ns > 0
            and feeder_receipt_ns <= now_ns + 10**9
            and feeder_receipt_ns >= timestamp - 60 * 10**9
        )
        receipt_age_ms = max(0, (now_ns - feeder_receipt_ns) // 10**6) if has_receipt else None
        age_ms = receipt_age_ms if receipt_age_ms is not None else source_age_ms
        return {
            "state": "live" if age_ms <= QUOTE_STALE_MS else "stale",
            "bid": bid,
            "ask": ask,
            "mid": bid + (ask - bid) / 2,
            "spread_bps": (ask - bid) / (bid / 2 + ask / 2) * 10000,
            "age_ms": age_ms,
            "source_age_ms": source_age_ms,
            "receipt_age_ms": receipt_age_ms,
        }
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
        try:
            before = os.pread(fd, SEQUENCE.size, offset)
            raw = os.pread(fd, DEPTH_SLOT.size, offset)
            after = os.pread(fd, SEQUENCE.size, offset)
        except OSError:
            return None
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
                if px == 0.0 and sz == 0.0:
                    continue
                if px == 0.0 or sz == 0.0 or len(target) != lvl:
                    return None
                if target and (px >= target[-1]["price"] if target is bids else px <= target[-1]["price"]):
                    return None
                target.append({"price": px, "size": sz})
        if not bids or not asks or bids[0]["price"] >= asks[0]["price"]:
            return None
        age_ms = max(0, (now_ns - timestamp) // 10**6)
        best_bid = bids[0]["price"]
        best_ask = asks[0]["price"]
        return {
            "state": "live" if age_ms <= QUOTE_STALE_MS else "stale",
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



def configured_markets(config_path=None, *, strict=False):
    target = Path(FEEDER_CONFIG if config_path is None else config_path)
    if tomllib is None or not target.is_file():
        if strict:
            raise ValueError("no feeder config")
        return [(venue, sym, exch, sym_id, False) for venue, sym, exch, sym_id in MARKETS]
    try:
        cfg = tomllib.loads(target.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        if strict:
            raise
        return [(venue, sym, exch, sym_id, False) for venue, sym, exch, sym_id in MARKETS]
    if strict and not isinstance(cfg.get("symbols"), dict):
        raise ValueError("no feeder symbols")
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
            if type(sym_id) is int and 0 < sym_id < NUM_SYMBOLS and (exch_id, sym_id) not in seen:
                seen.add((exch_id, sym_id))
                is_optional = section not in ("lighter", "hyperliquid", "binance") or ticker not in primary_syms
                rows.append((label, ticker, exch_id, sym_id, is_optional))
    if strict and not rows:
        raise ValueError("no configured markets")
    return rows or [(venue, sym, exch, sym_id, False) for venue, sym, exch, sym_id in MARKETS]


def markets(config_path: str | Path | None = None, *, for_alerts: bool = False) -> list[dict[str, Any]]:
    fd = None
    open_failed_perm = False
    try:
        fd = os.open(MATRIX, os.O_RDONLY)
    except FileNotFoundError:
        if for_alerts:
            raise
    except OSError:
        if for_alerts:
            raise
        open_failed_perm = True
    try:
        if for_alerts and fd is not None and os.fstat(fd).st_size < NUM_SYMBOLS * (8 + NUM_EXCHANGES * BBO.size):
            raise ValueError("truncated quote matrix")
        clock = time.time_ns()
        fallback_state = "unavailable" if open_failed_perm else "waiting"
        out: list[dict[str, Any]] = []
        for venue, symbol, exchange_id, symbol_id, is_optional in configured_markets(config_path, strict=for_alerts):
            entry: dict[str, Any] = {
                "venue": venue,
                "symbol": symbol,
                **(
                    (read_quote(fd, exchange_id, symbol_id, clock) if fd is not None else None)
                    or {"state": fallback_state}
                ),
            }
            if is_optional:
                entry["optional"] = True
            if for_alerts:
                entry.update(exchange_id=exchange_id, symbol_id=symbol_id)
            out.append(entry)
        return out
    finally:
        if fd is not None:
            os.close(fd)


def read_markets_shm(config_path: str | Path | None = None) -> list[dict[str, Any]]:
    """Read BBO quotes strictly from POSIX SHM (`aleph-matrix`); zero subprocesses."""
    return markets(config_path)


def read_depth_shm(config_path: str | Path | None = None) -> list[dict[str, Any]]:
    """Read top-5 depth books strictly from POSIX SHM (`aleph-depth`); zero subprocesses."""
    return depth_books(config_path)


def _book_fingerprint(
    markets_rows: list[dict[str, Any]],
    depth_rows: list[dict[str, Any]],
) -> str:
    """Canonical payload fingerprint ignoring wall-clock `age_ms` ticks."""
    def _strip_age(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
        return [{k: v for k, v in row.items() if k != "age_ms"} for row in rows]

    return json.dumps(
        {"markets": _strip_age(markets_rows), "depth": _strip_age(depth_rows)},
        sort_keys=True,
        separators=(",", ":"),
        allow_nan=False,
    )


class BookStreamHub:
    """Lazy single-thread SHM-only SSE broadcaster for `/api/stream/book`.

    Starts a single daemon thread when the first subscriber connects and stops it
    when subscriber count drops to 0 or `close()` is called. Polls ONLY POSIX SHM
    (`read_markets_shm` + `read_depth_shm`) with strictly zero subprocess calls.
    """

    def __init__(
        self,
        *,
        interval_s: float = DEFAULT_BOOK_STREAM_INTERVAL_S,
        keepalive_s: float = DEFAULT_BOOK_STREAM_KEEPALIVE_S,
        max_clients: int = DEFAULT_MAX_SSE_CLIENTS,
        markets_fn: Any = None,
        depth_fn: Any = None,
    ) -> None:
        self._interval_s = max(0.01, float(interval_s))
        self._keepalive_s = max(0.05, float(keepalive_s))
        self._max_clients = max(1, int(max_clients))
        self._markets_fn = markets_fn
        self._depth_fn = depth_fn
        self._lock = threading.Lock()
        self._clients: set[queue.Queue[bytes | None]] = set()
        self._seq = 0
        self._last_fp: str | None = None
        self._awaiting_sample: set[queue.Queue[bytes | None]] = set()
        self._thread: threading.Thread | None = None
        self._stop_event: threading.Event | None = None
        self._closed = False

    def client_count(self) -> int:
        with self._lock:
            return len(self._clients)

    def is_running(self) -> bool:
        with self._lock:
            return self._thread is not None and self._thread.is_alive()

    def subscribe(self) -> queue.Queue[bytes | None] | None:
        with self._lock:
            if self._closed or len(self._clients) >= self._max_clients:
                return None
            q: queue.Queue[bytes | None] = queue.Queue(maxsize=4)
            self._clients.add(q)
            # An idle market can have an old fingerprint. New subscribers
            # need the next sample with a fresh timestamp and current ages.
            self._awaiting_sample.add(q)
            if self._thread is None or not self._thread.is_alive():
                stop_ev = threading.Event()
                self._stop_event = stop_ev
                thread = threading.Thread(
                    target=self._run,
                    args=(stop_ev,),
                    name="alephtx-book-sse",
                    daemon=True,
                )
                self._thread = thread
                thread.start()
            return q

    def unsubscribe(self, q: queue.Queue[bytes | None]) -> None:
        old_thread: threading.Thread | None = None
        with self._lock:
            self._clients.discard(q)
            self._awaiting_sample.discard(q)
            if not self._clients:
                if self._stop_event is not None:
                    self._stop_event.set()
                old_thread = self._thread
                self._thread = None
                self._stop_event = None
                self._last_fp = None
        if old_thread is not None and old_thread.is_alive() and old_thread is not threading.current_thread():
            old_thread.join(timeout=1.0)

    def close(self) -> None:
        old_thread: threading.Thread | None = None
        with self._lock:
            self._closed = True
            if self._stop_event is not None:
                self._stop_event.set()
            old_thread = self._thread
            self._thread = None
            self._stop_event = None
            for q in list(self._clients):
                self._enqueue_drop_oldest(q, None)
            self._clients.clear()
            self._last_fp = None
            self._awaiting_sample.clear()
        if old_thread is not None and old_thread.is_alive() and old_thread is not threading.current_thread():
            old_thread.join(timeout=2.0)

    @staticmethod
    def _enqueue_drop_oldest(q: queue.Queue[bytes | None], item: bytes | None) -> None:
        try:
            q.put_nowait(item)
            return
        except queue.Full:
            pass
        try:
            q.get_nowait()
        except queue.Empty:
            pass
        try:
            q.put_nowait(item)
        except queue.Full:
            pass

    def _broadcast_locked(self, chunk: bytes) -> None:
        for q in self._clients:
            self._enqueue_drop_oldest(q, chunk)

    def _run(self, stop_ev: threading.Event) -> None:
        last_emit = time.monotonic()
        while not stop_ev.is_set():
            try:
                m_rows = self._markets_fn() if self._markets_fn is not None else read_markets_shm()
                d_rows = self._depth_fn() if self._depth_fn is not None else read_depth_shm()
                fp = _book_fingerprint(m_rows, d_rows)
                now_mono = time.monotonic()
                with self._lock:
                    if stop_ev.is_set() or self._closed or not self._clients:
                        break
                    changed = fp != self._last_fp
                    if changed or self._awaiting_sample:
                        self._seq += 1
                        body = json.dumps(
                            {
                                "ts_ms": int(time.time() * 1000),
                                "seq": self._seq,
                                "markets": m_rows,
                                "depth": d_rows,
                            },
                            allow_nan=False,
                            separators=(",", ":"),
                        )
                        frame = f"event: book\ndata: {body}\n\n".encode("utf-8")
                        self._last_fp = fp
                        if changed:
                            self._broadcast_locked(frame)
                            last_emit = now_mono
                        else:
                            for client in self._awaiting_sample:
                                self._enqueue_drop_oldest(client, frame)
                        self._awaiting_sample.clear()
                    if now_mono - last_emit >= self._keepalive_s:
                        last_emit = now_mono
                        hb = json.dumps(
                            {"ts_ms": int(time.time() * 1000), "seq": self._seq},
                            allow_nan=False,
                            separators=(",", ":"),
                        )
                        self._broadcast_locked(f"event: heartbeat\ndata: {hb}\n\n".encode("utf-8"))
            except Exception:
                # Never crash the background SHM broadcaster on a transient read error.
                pass
            stop_ev.wait(self._interval_s)


def _unavailable_coverage() -> dict[str, Any]:
    return {
        "scope": "selection_dev_only",
        "sealed_holdout_excluded": True,
        "available": False,
        "rows": [],
    }


def _has_forbidden_coverage_token(value: Any) -> bool:
    if isinstance(value, str):
        return _FORBIDDEN_COVERAGE_RE.search(value) is not None
    if isinstance(value, dict):
        return any(
            _has_forbidden_coverage_token(k) or _has_forbidden_coverage_token(v)
            for k, v in value.items()
        )
    if isinstance(value, list):
        return any(_has_forbidden_coverage_token(item) for item in value)
    return False


def _has_unsafe_symlink_component(target: Path) -> bool:
    """Return True if `target` or any ancestor directory is a symlink (rejecting traversal)."""
    if ".." in target.parts:
        return True
    full = target if target.is_absolute() else (Path.cwd() / target)
    for component in (full, *full.parents):
        try:
            if not component.is_symlink():
                continue
        except OSError:
            return True
        if sys.platform == "darwin" and str(component) in _DARWIN_OS_ROOT_SYMLINKS:
            try:
                if component.resolve() == Path(f"/private{component}"):
                    continue
            except OSError:
                return True
        return True
    return False


def research_coverage(path_override: str | Path | None = None) -> dict[str, Any]:
    """Read-only `selection_dev`-only coverage loader; fails closed on any holdout/sealed token."""
    raw_path = (
        os.environ.get("ALEPH_DEV_COVERAGE_PATH", "").strip()
        if path_override is None
        else str(path_override).strip()
    )
    if not raw_path:
        return _unavailable_coverage()
    target = Path(raw_path)
    if _FORBIDDEN_COVERAGE_RE.search(str(target)):
        return _unavailable_coverage()
    if _has_unsafe_symlink_component(target):
        return _unavailable_coverage()
    try:
        resolved = target.resolve(strict=True)
        lstat_expected = os.lstat(resolved)
    except OSError:
        return _unavailable_coverage()
    if _FORBIDDEN_COVERAGE_RE.search(str(resolved)):
        return _unavailable_coverage()
    if not stat.S_ISREG(lstat_expected.st_mode):
        return _unavailable_coverage()

    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd: int | None = None
    try:
        fd = os.open(str(resolved), flags)
        st = os.fstat(fd)
        if not os.path.samestat(st, lstat_expected):
            return _unavailable_coverage()
        if not stat.S_ISREG(st.st_mode) or st.st_size < 0 or st.st_size > MAX_COVERAGE_FILE_BYTES:
            return _unavailable_coverage()
        chunks: list[bytes] = []
        remaining = MAX_COVERAGE_FILE_BYTES + 1
        while remaining > 0:
            chunk = os.read(fd, min(65536, remaining))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        raw_bytes = b"".join(chunks)
        if len(raw_bytes) > MAX_COVERAGE_FILE_BYTES:
            return _unavailable_coverage()
    except OSError:
        return _unavailable_coverage()
    finally:
        if fd is not None:
            os.close(fd)

    try:
        data = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return _unavailable_coverage()

    if not isinstance(data, dict):
        return _unavailable_coverage()
    if data.get("scope") != "selection_dev_only" or data.get("sealed_holdout_excluded") is not True:
        return _unavailable_coverage()
    for key, val in data.items():
        if key in ("sealed_holdout_excluded", "rows"):
            continue
        if _has_forbidden_coverage_token(key) or _has_forbidden_coverage_token(val):
            return _unavailable_coverage()

    raw_rows = data.get("rows")
    if not isinstance(raw_rows, list):
        return _unavailable_coverage()

    validated_rows: list[dict[str, Any]] = []
    for row in raw_rows:
        if not isinstance(row, dict) or _has_forbidden_coverage_token(row):
            return _unavailable_coverage()
        window = row.get("window")
        venue = row.get("venue")
        stream = row.get("stream")
        coverage_pct = row.get("coverage_pct")
        gap_count = row.get("gap_count")
        max_gap_ms = row.get("max_gap_ms")
        row_count = row.get("row_count")
        status = row.get("status")
        if not all(isinstance(s, str) and s.strip() for s in (window, venue, stream)):
            return _unavailable_coverage()
        if (
            isinstance(coverage_pct, bool)
            or not isinstance(coverage_pct, (int, float))
            or not math.isfinite(float(coverage_pct))
            or not (0.0 <= float(coverage_pct) <= 100.0)
        ):
            return _unavailable_coverage()
        if any(isinstance(v, bool) or not isinstance(v, int) or v < 0 for v in (gap_count, max_gap_ms, row_count)):
            return _unavailable_coverage()
        if not isinstance(status, str) or status not in _VALID_COVERAGE_STATUSES:
            return _unavailable_coverage()
        validated_rows.append(
            {
                "window": window,
                "venue": venue,
                "stream": stream,
                "coverage_pct": float(coverage_pct),
                "gap_count": gap_count,
                "max_gap_ms": max_gap_ms,
                "row_count": row_count,
                "status": status,
            }
        )

    out: dict[str, Any] = {
        "scope": "selection_dev_only",
        "sealed_holdout_excluded": True,
        "available": True,
        "rows": validated_rows,
    }
    generated_at = data.get("generated_at")
    if isinstance(generated_at, str) and generated_at.strip():
        out["generated_at"] = generated_at
    return out


def services(*, for_alerts=False):
    keys = ("Id", "LoadState", "ActiveState", "SubState", "NRestarts", "MainPID", "Result")
    if for_alerts:
        keys += ("InvocationID",)
    try:
        proc = subprocess.run(["systemctl", "show", "--no-pager", "--property=" + ",".join(keys),
                               *(name + ".service" for name in SERVICES)], capture_output=True,
                              text=True, timeout=2, check=False, **_subprocess_env_kwargs())
    except (OSError, subprocess.TimeoutExpired):
        return {name: {"ActiveState": "unknown"} for name in SERVICES}
    entries = (dict(line.split("=", 1) for line in block.splitlines() if "=" in line)
               for block in proc.stdout.strip().split("\n\n"))
    by_id = {entry.get("Id", "").removesuffix(".service"): entry for entry in entries}
    if for_alerts:
        for entry in by_id.values():
            if invocation := invocation_digest(entry.pop("InvocationID", None)):
                entry["invocation"] = invocation
    return {name: by_id.get(name, {"ActiveState": "unknown"}) for name in SERVICES}


def live_units():
    """Dashboard view of LIVE_UNITS: bare unit names plus display labels, so the UI cannot
    understate what the emergency stop covers."""
    names = [unit.removesuffix(".service") for unit in LIVE_UNITS]
    return [{"unit": name, "label": LIVE_LABELS.get(name, name)} for name in names]


class EgressHandler(BaseHandler):
    """Opt-in diagnostic for account reads including redirects. No request data in frames."""

    def __init__(self, path):
        self.path = path
        self.last_seq = self.failures = 0
        self._lock = threading.Lock()
        self.sender = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        self.sender.setblocking(False)

    def publish_boundary(self, target):
        # No history calls in the account poller. Serialize the snapshot with
        # AE41 but send on the separate destination outside the request lock.
        with self._lock:
            frame = struct.pack("!4sBQQQQ", b"AE45", 1, time.monotonic_ns(), self.last_seq, self.failures, 0)
        try:
            self.sender.sendto(frame, target)
        except (OSError, ValueError):
            pass

    def start_boundaries(self, target):
        if not (os.path.isabs(target) and os.path.normpath(target) != os.path.normpath(self.path)):
            return

        def broadcast():
            while True:
                self.publish_boundary(target)
                time.sleep(1)

        try:
            threading.Thread(target=broadcast, name="e4-monitor", daemon=True).start()
        except (OSError, RuntimeError):
            pass

    def https_request(self, request):
        parsed = urlsplit(request.full_url)
        if parsed.hostname == "api.hyperliquid.xyz":
            try:
                state = (parsed.path == "/info" and request.get_method() == "POST"
                         and json.loads(request.data or b"{}").get("type") == "clearinghouseState")
            except (TypeError, ValueError, AttributeError):
                state = False
            kind, weight = (1, 2) if state else (3, 0)
        elif parsed.hostname == "api.arcus.xyz":
            kind, weight = (4, 2) if parsed.path == "/v1/positions" and request.get_method() == "GET" else (7, 0)
        else:
            return request
        with self._lock:
            self.last_seq += 1
            try:
                frame = struct.pack("!4sQQBI", b"AE41", self.last_seq, time.monotonic_ns(), kind, weight)
                if self.sender.sendto(frame, self.path) != len(frame):
                    self.failures += 1
            except (OSError, ValueError, OverflowError, struct.error):
                self.failures += 1
        return request


def egress_opener(path):
    if os.path.isabs(path):
        try:
            handler = EgressHandler(path)
            handler.start_boundaries(os.environ.get("ALEPH_E4_BOUNDARY_SOCKET", ""))
            return build_opener(handler).open
        except OSError:
            pass
    return None


_egress_open = egress_opener(os.environ.get("ALEPH_E4_SOCKET", ""))


def request_json(url, body=None):
    payload = None if body is None else json.dumps(body).encode()
    request = Request(url, data=payload, headers={"Content-Type": "application/json",
                                                  "User-Agent": "AlephTX-monitor/1.0"})
    with (_egress_open or urlopen)(request, timeout=5) as response:
        return json.loads(response.read(2_000_000))


def decimal_string(value):
    if isinstance(value, bool) or not isinstance(value, (str, int, float, Decimal)):
        raise ValueError("invalid number")
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError("invalid number")
        value = str(value)
    try:
        dec = Decimal(value)
    except InvalidOperation as exc:
        raise ValueError("invalid number") from exc
    if not dec.is_finite():
        raise ValueError("invalid number")
    return str(dec)


def _optional_decimal_string(value):
    if value is None:
        return None
    if isinstance(value, str) and not value.strip():
        return None
    return decimal_string(value)


def position(symbol, size, entry, pnl, liquidation, *, optional_pnl=False, mark=None):
    if not isinstance(symbol, str) or not symbol.strip():
        raise ValueError("missing position symbol")
    row = {"symbol": symbol.strip(), "size": decimal_string(size), "entry": _optional_decimal_string(entry),
           "unrealized_pnl": _optional_decimal_string(pnl) if optional_pnl else decimal_string(pnl),
           "liquidation": _optional_decimal_string(liquidation)}
    mark_str = _optional_decimal_string(mark)
    if mark_str is not None:
        row["mark"] = mark_str
    return row


def lighter_positions(index, base_url="https://mainnet.zklighter.elliot.ai"):
    if not re.fullmatch(r"[0-9]{1,19}", index) or int(index) > 2**63 - 1:
        raise ValueError("invalid account index")
    data = request_json(f"{base_url.rstrip('/')}/api/v1/account?by=index&value={index}")
    if data["code"] != 200:
        raise ValueError("account query failed")
    account = next(a for a in data["accounts"] if a["index"] == int(index))
    if not isinstance(account.get("positions"), list):
        raise ValueError("missing Lighter positions")
    rows = []
    for p in account["positions"]:
        size = Decimal(decimal_string(p["position"]))
        if size == 0:
            continue
        if size < 0 or isinstance(p["sign"], bool) or p["sign"] not in (-1, 1):
            raise ValueError("invalid Lighter position")
        rows.append(position(p["symbol"], size if p["sign"] == 1 else size.copy_negate(),
                             p["avg_entry_price"], p["unrealized_pnl"], p.get("liquidation_price")))
    return rows


def hyperliquid_positions(address, dex=""):
    if not re.fullmatch(r"0x[0-9a-fA-F]{40}", address):
        raise ValueError("invalid wallet address")
    data = request_json("https://api.hyperliquid.xyz/info",
                        {"type": "clearinghouseState", "user": address, "dex": dex})
    if not isinstance(data.get("assetPositions"), list):
        raise ValueError("missing Hyperliquid positions")
    rows = []
    for item in data["assetPositions"]:
        p = item["position"]
        size = Decimal(decimal_string(p["szi"]))
        if size != 0:
            mark_val = None
            raw_pv = _optional_decimal_string(p.get("positionValue"))
            if raw_pv is not None:
                pv = abs(Decimal(raw_pv))
                if pv > 0:
                    mark_val = pv / abs(size)
            rows.append(position(p["coin"], size, p.get("entryPx"), p["unrealizedPnl"],
                                 p.get("liquidationPx"), mark=mark_val))
    return rows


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
    if not isinstance(raw_positions, (list, dict)):
        raise ValueError("invalid Arcus positions")
    items = raw_positions.values() if isinstance(raw_positions, dict) else raw_positions
    rows = []
    for item in items:
        size = Decimal(decimal_string(item["size"]))
        if size == 0:
            continue
        symbol = item.get("marketDisplayName") or item.get("marketId")
        if isinstance(symbol, int) and not isinstance(symbol, bool):
            symbol = str(symbol)
        rows.append(position(symbol, size, item.get("entryPrice"), item.get("unrealizedPnl"),
                             item.get("liquidationPrice"), optional_pnl=True,
                             mark=item.get("markPrice")))
    return rows


def bulk_positions(pubkey):
    if not re.fullmatch(r"[1-9A-HJ-NP-Za-km-z]{32,44}", pubkey):
        raise ValueError("invalid BULK pubkey")
    data = request_json("https://mainnet-api1.bulk.trade/api/v1/account",
                        {"type": "fullAccount", "user": pubkey})
    if isinstance(data, list):
        entries = data
    elif isinstance(data, dict):
        entries = [data]
    else:
        raise ValueError("invalid BULK account response")
    if not entries:
        raise ValueError("empty BULK account response")
    rows = []
    for entry in entries:
        if not isinstance(entry, dict):
            raise ValueError("invalid BULK account entry")
        if "fullAccount" in entry:
            account = entry["fullAccount"]
            if not isinstance(account, dict):
                raise ValueError("invalid BULK fullAccount payload")
        else:
            account = entry
        raw_positions = account.get("positions")
        if not isinstance(raw_positions, list):
            raise ValueError("missing BULK positions")
        for item in raw_positions:
            if not isinstance(item, dict) or "symbol" not in item or "size" not in item:
                raise ValueError("invalid BULK position row")
            size = Decimal(decimal_string(item["size"]))
            raw_symbol = item["symbol"]
            if not isinstance(raw_symbol, str) or not raw_symbol.strip():
                raise ValueError("missing BULK position symbol")
            if size == 0:
                continue
            rows.append(position(raw_symbol, size, item.get("entryPrice"), item.get("unrealizedPnl"),
                                 item.get("liquidationPrice"), optional_pnl=True))
    return rows


ACCOUNT_MAX_ERROR_BACKOFF = 120.0
ACCOUNT_MAX_RETRY_AFTER = 3600.0
ACCOUNT_STAGGER_SECS = 2.0

_ACCOUNT_RATE_LIMIT_SCOPE = {
    "Hyperliquid": "hyperliquid",
    "TradeXYZ": "hyperliquid",
    "Entropy": "hyperliquid",
}


def _account_rate_limit_scope(venue: str) -> str:
    return _ACCOUNT_RATE_LIMIT_SCOPE.get(venue, venue)


def _parse_retry_after_seconds(exc: HTTPError, *, now_utc: datetime | None = None) -> float | None:
    headers = getattr(exc, "headers", None)
    raw = headers.get("Retry-After") if headers is not None else None
    if not raw:
        return None
    text = str(raw).strip()
    if not text:
        return None
    try:
        secs = float(text)
    except ValueError:
        try:
            dt = parsedate_to_datetime(text)
        except (TypeError, ValueError, IndexError, OverflowError):
            return None
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        ref = datetime.now(timezone.utc) if now_utc is None else now_utc
        secs = (dt - ref).total_seconds()
    if not math.isfinite(secs) or secs <= 0:
        return None
    return min(ACCOUNT_MAX_RETRY_AFTER, secs)


class Accounts:
    def __init__(self, env=None, *, monotonic_fn=time.monotonic, now_utc_fn=None):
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
        self._retry_after: dict[str, float | None] = {venue: None for venue, _, _ in self.sources}
        self._scope_cooldown_until: dict[str, float] = {}
        self._lock = threading.Lock()
        self._monotonic = monotonic_fn
        self._now_utc = (lambda: datetime.now(timezone.utc)) if now_utc_fn is None else now_utc_fn

    def start(self):
        active_idx = 0
        for venue, account, fetch in self.sources:
            if account:
                delay = active_idx * ACCOUNT_STAGGER_SECS
                active_idx += 1
                threading.Thread(target=self.poll, args=(venue, account, fetch, delay), daemon=True).start()

    def next_sleep_seconds(self, venue: str) -> float:
        scope = _account_rate_limit_scope(venue)
        now = float(self._monotonic())
        with self._lock:
            err_count = self._consecutive_errors.get(venue, 0)
            retry_after = self._retry_after.get(venue)
            scope_until = self._scope_cooldown_until.get(scope, 0.0)
        scope_remaining = max(0.0, scope_until - now)
        if err_count <= 0:
            return max(float(ACCOUNT_REFRESH), scope_remaining)
        backoff = min(ACCOUNT_MAX_ERROR_BACKOFF, float(ACCOUNT_REFRESH) * (2 ** min(err_count - 1, 3)))
        local_wait = max(backoff, retry_after) if retry_after is not None else backoff
        return max(local_wait, scope_remaining)

    def poll_once(self, venue, account, fetch):
        scope = _account_rate_limit_scope(venue)
        try:
            rows = fetch(account)
            with self._lock:
                self._consecutive_errors[venue] = 0
                self._retry_after[venue] = None
            snapshot = {"state": "ready", "positions": rows, "as_of": now_iso()}
        except Exception as exc:
            if isinstance(exc, HTTPError) and exc.code == 429:
                is_429 = True
                retry_after = _parse_retry_after_seconds(exc, now_utc=self._now_utc())
            else:
                is_429 = False
                retry_after = None
            now = float(self._monotonic())
            with self._lock:
                err_count = self._consecutive_errors.get(venue, 0) + 1
                self._consecutive_errors[venue] = err_count
                self._retry_after[venue] = retry_after
                if is_429:
                    backoff = min(
                        ACCOUNT_MAX_ERROR_BACKOFF,
                        float(ACCOUNT_REFRESH) * (2 ** min(err_count - 1, 3)),
                    )
                    wait_secs = max(backoff, retry_after) if retry_after is not None else backoff
                    prev_until = self._scope_cooldown_until.get(scope, 0.0)
                    self._scope_cooldown_until[scope] = max(prev_until, now + wait_secs)
            error = f"HTTP {exc.code}" if isinstance(exc, HTTPError) else type(exc).__name__
            snapshot = {
                "state": "error",
                "error": error,
                "consecutive_errors": err_count,
                "as_of": now_iso(),
            }
        self.snapshots[venue] = snapshot
        return snapshot

    def poll(self, venue, account, fetch, initial_delay: float = 0.0):
        if initial_delay > 0:
            time.sleep(initial_delay)
        while True:
            scope = _account_rate_limit_scope(venue)
            with self._lock:
                remaining = self._scope_cooldown_until.get(scope, 0.0) - float(self._monotonic())
            if remaining > 0:
                time.sleep(remaining)
                continue
            self.poll_once(venue, account, fetch)
            time.sleep(self.next_sleep_seconds(venue))


def journal_tail(unit, lines):
    """Recent journal lines for one AlephTX unit (requires systemd-journal group)."""
    if unit not in SERVICES:
        raise ValueError("unknown unit")
    proc = subprocess.run(["journalctl", "-u", unit + ".service", "-n", str(lines), "-o", "json",
                           "--no-pager"], capture_output=True, text=True, timeout=4, check=False,
                          **_subprocess_env_kwargs())
    if proc.returncode:
        raise OSError(f"journalctl exited with status {proc.returncode}")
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


def _parse_unit_load_states(stdout: str) -> dict[str, dict[str, str]]:
    """Parse `systemctl show --property=Id,LoadState,ActiveState` blocks keyed by unit name."""
    states: dict[str, dict[str, str]] = {}
    for block in stdout.strip().split("\n\n"):
        row: dict[str, str] = {}
        for line in block.splitlines():
            if "=" in line:
                key, val = line.split("=", 1)
                row[key.strip()] = val.strip()
        unit_id = row.get("Id")
        if unit_id:
            states[unit_id] = row
    return states


def stop_live():
    """Stop all installed or active live strategy units. Each cancels orders and verifies flat on SIGTERM."""
    targets = list(LIVE_UNITS)
    try:
        show_proc = subprocess.run(
            ["systemctl", "show", "--no-pager", "--property=Id,LoadState,ActiveState", *LIVE_UNITS],
            capture_output=True, text=True, timeout=5, check=False, **_subprocess_env_kwargs(),
        )
    except (OSError, subprocess.TimeoutExpired):
        show_proc = None
    if show_proc is not None and show_proc.returncode == 0 and (show_proc.stdout or "").strip():
        states = _parse_unit_load_states(show_proc.stdout)
        if states:
            targets = [
                unit for unit in LIVE_UNITS
                if not (
                    states.get(unit, {}).get("LoadState") == "not-found"
                    and states.get(unit, {}).get("ActiveState", "") in ("", "inactive", "dead")
                )
            ]
            if not targets:
                return live_units()
    proc = subprocess.run(["systemctl", "stop", "--no-block", *targets], capture_output=True,
                          text=True, timeout=10, check=False, **_subprocess_env_kwargs())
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
                              timeout=timeout, check=False, **_subprocess_env_kwargs())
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


def disk_status(paths=None):
    if paths is None:
        paths = (
            (CAPTURE_DIR, TELEMETRY_DIR, DB_PATH, "/")
            if CAPTURE_ENABLED and CAPTURE_DIR
            else (TELEMETRY_DIR, DB_PATH, "/")
        )
    candidates = [Path(candidate) for candidate in paths if str(candidate)]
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
    free_gib = round(usage.free / (1 << 30), 2)
    is_capture = CAPTURE_ENABLED and bool(CAPTURE_DIR) and target == Path(CAPTURE_DIR)
    severity, warn_threshold = disk_severity(
        free_gib,
        usage.free,
        capture=is_capture,
        warn_free_gib=DISK_WARN_FREE_GIB,
    )
    out = {
        "state": "ok",
        "severity": severity,
        "path": str(target),
        "free_gib": free_gib,
        "free_bytes": usage.free,
        "total_gib": round(usage.total / (1 << 30), 2),
        "used_pct": round((usage.total - usage.free) / usage.total * 100.0, 1),
    }
    if DISK_WARN_FREE_GIB is not None:
        out["warn_free_gib"] = warn_threshold
    return out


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
    if capture_dir is None and not CAPTURE_ENABLED:
        return {"enabled": False, "state": "disabled"}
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
    journal_text = ""
    parsed: dict[str, Any] | None = None
    try:
        proc = subprocess.run(
            ["journalctl", "-u", "aleph-tx-flywheel.service", "-n", "60", "--no-pager", "-o", "cat"],
            capture_output=True, text=True, timeout=2, check=False, **_subprocess_env_kwargs(),
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        journal_err = type(exc).__name__
    else:
        if proc.returncode == 0:
            journal_text = proc.stdout or ""
            parsed = parse_flywheel_journal(journal_text)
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
        elif journal_text.strip():
            out["journal_state"] = "no_summary"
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


def run_alert_pass(store, alerter, accounts=None, *, now_ms=None, feeder_tracker=None):
    try:
        rows = markets(for_alerts=True)
    except (OSError, ValueError, TypeError, AttributeError):
        rows = []  # Hold prior market warnings; keep independent risk and service checks running.
    if now_ms is None:
        summary = store.alert_summary()
        ts_ms = int(time.time() * 1000)
    else:
        ts_ms = now_ms
        summary = store.alert_summary(now_ms=ts_ms)
    status = {
        "services": services(for_alerts=True),
        "markets": rows,
        "quote_source": source_digest(MATRIX, DEPTH),
        "accounts": accounts.snapshots.copy() if accounts is not None else {},
        "disk": disk_status(),
        "flywheel": flywheel_status(),
        "ingest_health": store.ingest_health(),
    }
    if feeder_tracker is not None:
        status["feeder_health"] = feeder_tracker.observe(read_feeder_metrics(), ts_ms)
    return alerter.update(evaluate(status, summary, ts_ms))


def alert_loop(store, alerter, accounts=None, heartbeat=None):
    feeder_tracker = FeederDeltaTracker()
    while True:
        try:
            run_alert_pass(store, alerter, accounts, feeder_tracker=feeder_tracker)
            if heartbeat is not None:
                heartbeat.maybe_ping()
        except Exception as exc:  # keep serving; the next pass retries
            print(f"alert evaluation failed: {type(exc).__name__}: {exc}", flush=True)
        time.sleep(ALERT_INTERVAL)


_PROM_SAMPLE_RE = re.compile(
    r'^([a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{([^}]*)\})?\s+([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?)$'
)
_PROM_LABEL_RE = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"')


def _is_loopback_http_url(url: str) -> bool:
    parts = urlsplit(url)
    return parts.scheme == "http" and parts.hostname in ("127.0.0.1", "localhost")


def read_feeder_metrics(
    url: str | None = None,
    *,
    timeout_s: float = 1.0,
    max_bytes: int = 65_536,
) -> dict[str, Any]:
    """Read bounded loopback Prometheus metrics from the local Go feeder (`:9102/metrics`)."""
    target = FEEDER_METRICS_URL if url is None else url.strip()
    if not target or not _is_loopback_http_url(target):
        return {"available": False, "error": "disabled_or_non_loopback"}
    try:
        req = Request(target, headers={"User-Agent": "AlephTX-Monitor"})
        with urlopen(req, timeout=timeout_s) as resp:
            raw = resp.read(max_bytes + 1)
    except (OSError, ValueError, HTTPError) as exc:
        return {"available": False, "error": type(exc).__name__}
    if len(raw) > max_bytes:
        return {"available": False, "error": "response_too_large"}
    gauges: dict[str, float] = {}
    venues: dict[str, dict[str, float]] = {}
    for line in raw.decode("utf-8", errors="replace").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        m = _PROM_SAMPLE_RE.match(line)
        if not m:
            continue
        name, label_str, val_s = m.group(1), m.group(2), m.group(3)
        try:
            val = float(val_s)
        except ValueError:
            continue
        if not math.isfinite(val):
            continue
        if label_str:
            labels = dict(_PROM_LABEL_RE.findall(label_str))
            venue = labels.get("venue")
            if venue:
                venues.setdefault(venue, {})[name] = val
                continue
        gauges[name] = val
    return {"available": True, "metrics": gauges, "venues": venues}


class HealthCache:
    """Thread-safe per-probe TTL cache avoiding synchronous subprocess forks on `/api/status` & `/metrics`."""

    def __init__(self, ttls: dict[str, float] | None = None) -> None:
        self._ttls = dict(HEALTH_CACHE_TTLS if ttls is None else ttls)
        self._lock = threading.Lock()
        self._entries: dict[str, tuple[float, Any]] = {}
        self._inflight: dict[str, threading.Event] = {}

    def get(self, key: str, loader: Any) -> Any:
        ttl = self._ttls.get(key, 5.0)
        while True:
            now = time.monotonic()
            with self._lock:
                cached = self._entries.get(key)
                if cached is not None and (now - cached[0]) < ttl:
                    return cached[1]
                wait_ev = self._inflight.get(key)
                if wait_ev is None:
                    ev = threading.Event()
                    self._inflight[key] = ev
                    break
            wait_ev.wait(timeout=5.0)
        loaded = False
        val: Any = None
        try:
            val = loader()
            loaded = True
        finally:
            with self._lock:
                if loaded:
                    self._entries[key] = (time.monotonic(), val)
                done = self._inflight.pop(key, None)
                if done is not None:
                    done.set()
        return val

    def invalidate(self, key: str | None = None) -> None:
        with self._lock:
            if key is None:
                self._entries.clear()
            else:
                self._entries.pop(key, None)


class MonitorHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    release: Any
    accounts: Accounts
    store: TelemetryStore
    alerter: Alerter
    heartbeat: DeadManHeartbeat | None = None
    health_cache: HealthCache | None = None
    request_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S
    sse_write_timeout_s: float = DEFAULT_SSE_WRITE_TIMEOUT_S
    max_connections: int = DEFAULT_MAX_CONNECTIONS
    max_sse_clients: int = DEFAULT_MAX_SSE_CLIENTS
    book_stream_interval_s: float = DEFAULT_BOOK_STREAM_INTERVAL_S
    book_stream_keepalive_s: float = DEFAULT_BOOK_STREAM_KEEPALIVE_S
    _conn_sem: threading.BoundedSemaphore
    book_hub: BookStreamHub

    def __init__(
        self,
        server_address: tuple[str, int],
        RequestHandlerClass: type[BaseHTTPRequestHandler],
        bind_and_activate: bool = True,
        *,
        request_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S,
        sse_write_timeout_s: float = DEFAULT_SSE_WRITE_TIMEOUT_S,
        max_connections: int = DEFAULT_MAX_CONNECTIONS,
        max_sse_clients: int = DEFAULT_MAX_SSE_CLIENTS,
        book_stream_interval_s: float = DEFAULT_BOOK_STREAM_INTERVAL_S,
        book_stream_keepalive_s: float = DEFAULT_BOOK_STREAM_KEEPALIVE_S,
        enable_health_cache: bool = False,
    ) -> None:
        self.request_timeout_s = float(request_timeout_s)
        self.sse_write_timeout_s = float(sse_write_timeout_s)
        self.max_connections = max(1, int(max_connections))
        self.max_sse_clients = max(1, int(max_sse_clients))
        self.book_stream_interval_s = float(book_stream_interval_s)
        self.book_stream_keepalive_s = float(book_stream_keepalive_s)
        self._conn_sem = threading.BoundedSemaphore(self.max_connections)
        self._control_sem = threading.BoundedSemaphore(4)
        self.health_cache = HealthCache() if enable_health_cache else None
        self.book_hub = BookStreamHub(
            interval_s=self.book_stream_interval_s,
            keepalive_s=self.book_stream_keepalive_s,
            max_clients=self.max_sse_clients,
        )
        super().__init__(server_address, RequestHandlerClass, bind_and_activate=bind_and_activate)

    def shutdown(self) -> None:
        hub = getattr(self, "book_hub", None)
        if hub is not None:
            hub.close()
        super().shutdown()

    def server_close(self) -> None:
        hub = getattr(self, "book_hub", None)
        if hub is not None:
            hub.close()
        super().server_close()


class Handler(BaseHTTPRequestHandler):
    server_version = "AlephTX"
    sys_version = ""
    timeout = DEFAULT_REQUEST_TIMEOUT_S
    request_timeout_s: float = DEFAULT_REQUEST_TIMEOUT_S

    @property
    def _monitor_server(self) -> MonitorHTTPServer:
        return cast(MonitorHTTPServer, self.server)

    def setup(self) -> None:
        super().setup()
        timeout = getattr(self.server, "request_timeout_s", self.request_timeout_s)
        if isinstance(timeout, (int, float)) and not isinstance(timeout, bool) and timeout > 0:
            self.connection.settimeout(float(timeout))

    def _release_conn_slot(self) -> None:
        sem = getattr(self, "_active_sem", None)
        if sem is not None:
            self._active_sem = None
            sem.release()

    def _is_emergency_stop_request(self) -> bool:
        """Peek the request prefix without consuming bytes so stop bypasses read saturation."""
        conn = self.connection
        if not hasattr(conn, "recv"):
            return False
        peek_flags = int(socket.MSG_PEEK) | (int(socket.MSG_DONTWAIT) if hasattr(socket, "MSG_DONTWAIT") else 0)
        try:
            prefix = conn.recv(32, peek_flags)
        except BlockingIOError:
            try:
                fd = conn.fileno()
                if fd < 0:
                    return False
                if hasattr(select, "poll"):
                    poller = select.poll()
                    poller.register(fd, select.POLLIN)
                    if not poller.poll(50):
                        return False
                else:
                    readable, _, _ = select.select([conn], [], [], 0.05)
                    if not readable:
                        return False
                prefix = conn.recv(32, peek_flags)
            except (BlockingIOError, OSError, ValueError):
                return False
        except OSError:
            return False
        return prefix.startswith((b"POST /api/live/stop ", b"POST /api/live/stop?"))

    def handle(self) -> None:
        self._active_sem: threading.BoundedSemaphore | None = None
        sem = getattr(self.server, "_conn_sem", None)
        if sem is None:
            super().handle()
            return
        if sem.acquire(blocking=False):
            self._active_sem = sem
        else:
            control_sem = getattr(self.server, "_control_sem", None)
            if (
                control_sem is not None
                and self._is_emergency_stop_request()
                and control_sem.acquire(blocking=False)
            ):
                self._active_sem = control_sem
                self.close_connection = True
            else:
                self._send_service_unavailable("server busy")
                return
        try:
            super().handle()
        finally:
            self._release_conn_slot()

    def _send_security_headers(self) -> None:
        existing: set[str] = set()
        for raw in getattr(self, "_headers_buffer", ()):
            if b":" in raw:
                existing.add(raw.split(b":", 1)[0].decode("latin-1").strip().lower())
        for name, value in SECURITY_HEADERS:
            if name.lower() not in existing:
                self.send_header(name, value)

    def end_headers(self) -> None:
        self._send_security_headers()
        super().end_headers()

    def _send_service_unavailable(self, message: str = "service unavailable") -> None:
        self.close_connection = True
        payload = json.dumps({"error": message}).encode("utf-8")
        try:
            if hasattr(self.connection, "recv") and hasattr(socket, "MSG_DONTWAIT"):
                self.connection.recv(4096, socket.MSG_DONTWAIT)
        except OSError:
            pass
        if not hasattr(self, "request_version"):
            self.request_version = self.protocol_version
        try:
            self.send_response_only(503, "Service Unavailable")
            self.send_header("Server", self.version_string())
            self.send_header("Date", self.date_time_string())
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Retry-After", "1")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            self.wfile.flush()
            try:
                self.connection.shutdown(socket.SHUT_WR)
            except OSError:
                pass
        except (BrokenPipeError, ConnectionResetError, TimeoutError, OSError):
            pass

    def _client_disconnected(self) -> bool:
        try:
            fd = self.connection.fileno()
            if fd < 0:
                return True
            ready = False
            if hasattr(select, "poll"):
                poller = select.poll()
                poller.register(fd, select.POLLIN | select.POLLHUP | select.POLLERR)
                events = poller.poll(0)
                if events:
                    _, mask = events[0]
                    if mask & (select.POLLHUP | select.POLLERR | getattr(select, "POLLNVAL", 0)):
                        return True
                    ready = bool(mask & select.POLLIN)
            else:
                readable, _, _ = select.select([self.connection], [], [], 0.0)
                ready = bool(readable)
            if ready:
                flags = int(socket.MSG_PEEK) | (int(socket.MSG_DONTWAIT) if hasattr(socket, "MSG_DONTWAIT") else 0)
                try:
                    peek = self.connection.recv(1, flags)
                except BlockingIOError:
                    return False
                if peek == b"":
                    return True
        except (OSError, ValueError):
            return True
        return False

    def _serve_book_sse(self, query: dict[str, str]) -> None:
        compress_mode = query.get("compress", "").strip().lower()
        if compress_mode not in ("", "deflate"):
            self.json({"error": "unsupported compress parameter"}, 400)
            return
        srv = self._monitor_server
        hub = srv.book_hub
        q = hub.subscribe()
        if q is None:
            self.respond(
                json.dumps({"error": "too many stream clients"}).encode("utf-8"),
                "application/json",
                status=503,
                extra_headers={"Retry-After": "1"},
            )
            return

        # Release the general HTTP slot immediately; active SSE clients are bounded by max_sse_clients.
        self._release_conn_slot()
        compressor = zlib.compressobj() if compress_mode == "deflate" else None
        self.close_connection = True
        try:
            write_timeout = getattr(srv, "sse_write_timeout_s", DEFAULT_SSE_WRITE_TIMEOUT_S)
            if isinstance(write_timeout, (int, float)) and not isinstance(write_timeout, bool) and write_timeout > 0:
                self.connection.settimeout(float(write_timeout))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-cache, no-store")
            self.send_header("Connection", "close")
            self.send_header("X-Accel-Buffering", "no")
            if compressor is not None:
                self.send_header("Content-Encoding", "deflate")
            self.end_headers()
            self.wfile.flush()

            while True:
                try:
                    chunk = q.get(timeout=0.25)
                except queue.Empty:
                    if self._client_disconnected():
                        break
                    continue
                if chunk is None:
                    break
                out_bytes = (
                    compressor.compress(chunk) + compressor.flush(zlib.Z_SYNC_FLUSH)
                    if compressor is not None
                    else chunk
                )
                self.wfile.write(out_bytes)
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, TimeoutError, OSError):
            pass
        finally:
            hub.unsubscribe(q)
            self.close_connection = True

    def allowed_host(self):
        # Prevent a third-party website from reading the loopback API via DNS rebinding.
        return re.fullmatch(r"(?:localhost|127\.0\.0\.1)(?::[0-9]{1,5})?", self.headers.get("Host", ""))

    def do_GET(self):
        if not self.allowed_host():
            return self.send_error(403)
        url = urlsplit(self.path)
        if url.path == "/api/stream/book":
            query = {key: values[-1] for key, values in parse_qs(url.query).items()}
            return self._serve_book_sse(query)
        if url.path == "/metrics":
            srv = self._monitor_server
            hc = srv.health_cache
            probe = (lambda k, fn: hc.get(k, fn)) if hc is not None else (lambda _k, fn: fn())
            text = format_prometheus_metrics(
                service_map=probe("services", services),
                market_rows=markets(),
                disk=probe("disk", disk_status),
                clock=probe("clock", chrony_status),
                cpu_stat=probe("cpu_stat", cgroup_cpu_status),
                alerts=srv.alerter.snapshot(),
                summary=srv.store.summary(),
                flywheel=probe("flywheel", flywheel_status),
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
            hc = srv.health_cache
            probe = (lambda k, fn: hc.get(k, fn)) if hc is not None else (lambda _k, fn: fn())
            return {"host": socket.gethostname(), "checked_at": now_iso(),
                    "release": srv.release, "services": probe("services", services),
                    "live_units": live_units(),
                    "markets": markets(), "depth": depth_books(),
                    "accounts": srv.accounts.snapshots.copy(),
                    "disk": probe("disk", disk_status),
                    "flywheel": probe("flywheel", flywheel_status),
                    "clock": probe("clock", chrony_status),
                    "cpu_stat": probe("cpu_stat", cgroup_cpu_status),
                    "ingest_health": store.ingest_health(),
                    "control_enabled": bool(CONTROL_TOKEN),
                    "alerts": srv.alerter.snapshot()}
        if route == "/api/alerts":
            hb = srv.heartbeat.status() if srv.heartbeat is not None else DeadManHeartbeat("").status()
            return {
                "alerts": srv.alerter.snapshot(),
                "webhook": bool(ALERT_WEBHOOK),
                "webhook_health": srv.alerter.webhook_health(),
                "heartbeat": hb,
            }
        if route == "/api/summary":
            payload = store.summary(session_id=q.get("session"))
            payload["checked_ms"] = int(time.time() * 1000)
            return payload
        if route == "/api/fills":
            return {"fills": store.fills(limit=bounded(q.get("limit"), 200, 1000),
                                         before_ms=query_integer(q, "before"),
                                         session_id=q.get("session"))}
        if route == "/api/hedge_fills":
            return {"fills": store.hedge_fills(limit=bounded(q.get("limit"), 200, 1000),
                                               before_ms=query_integer(q, "before"),
                                               session_id=q.get("session"))}
        if route == "/api/basis_fills":
            return store.basis_fills(q.get("session"), limit=bounded(q.get("limit"), 200, 1000),
                                     before_offset=query_integer(q, "before_offset"))
        if route == "/api/pair_basis_cycles":
            return {
                "cycles": store.pair_basis_cycles(
                    limit=bounded(q.get("limit"), 200, 1000),
                    before_ms=query_integer(q, "before"),
                    session_id=q.get("session"),
                )
            }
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
            since = query_integer(q, "since") or 0
            return store.pnl_series(bucket, since, session_id=q.get("session"))
        if route == "/api/sessions":
            return {
                "sessions": store.sessions(limit=bounded(q.get("limit"), 50, 500)),
                "checked_ms": int(time.time() * 1000),
            }
        if route == "/api/logs":
            try:
                rows = journal_tail(q.get("unit", "aleph-tx-live"), bounded(q.get("lines"), 200, 1000))
            except (OSError, subprocess.TimeoutExpired) as exc:
                return {"error": f"journal unavailable: {exc}"}, 503
            return {"logs": rows}
        if route == "/api/research/coverage":
            return research_coverage()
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
        expected_raw = (self.headers.get("X-Aleph-Expected-Units") or "").strip()
        expected_units = {u.strip() for u in expected_raw.split(",") if u.strip()}
        if not expected_units:
            return self.json({"error": "missing required X-Aleph-Expected-Units header"}, 400)
        if expected_units != {item["unit"] for item in live_units()}:
            return self.json({"error": "策略单元已变更，请重新打开停止确认框"}, 409)
        try:
            units = stop_live()
            if self._monitor_server.health_cache is not None:
                self._monitor_server.health_cache.invalidate("services")
        except (OSError, subprocess.TimeoutExpired, PermissionError) as exc:
            return self.json({"error": str(exc)}, 500)
        print("live strategy stop requested from dashboard", flush=True)
        return self.json({"ok": True, "requested_at": now_iso(), "units": units}, 202)

    def static(self, route):
        assets_root = (STATIC / "assets").resolve()
        target = (STATIC / route.lstrip("/")).resolve()
        raw_is_asset = route == "/assets" or route.startswith("/assets/")
        if not target.is_relative_to(STATIC) or not target.is_file():
            if raw_is_asset:
                return self.send_error(404)
            target = STATIC / "index.html"  # SPA fallback for client-side routes
            if not target.is_file():
                return self.send_error(404)
        is_immutable_asset = target.is_relative_to(assets_root)
        return self.respond(target.read_bytes(), MIME.get(target.suffix, "application/octet-stream"),
                            cache="public, max-age=31536000, immutable" if is_immutable_asset else "no-store")

    def json(self, payload, status=200):
        return self.respond(json.dumps(payload, allow_nan=False, default=str).encode(),
                            "application/json", status=status)

    def respond(self, payload, kind, status=200, cache="no-store", extra_headers=None):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Cache-Control", cache)
        if extra_headers:
            for name, value in extra_headers.items():
                self.send_header(name, value)
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError, TimeoutError, OSError):
            pass

    def log_request(self, code="-", size="-"):
        if str(code) not in ("200", "202"):
            super().log_request(code, size)


def query_integer(query: dict[str, str], name: str) -> int | None:
    """Non-negative timestamps and cursors must fit a SQLite INTEGER."""
    if name not in query:
        return None
    raw = query[name]
    if not re.fullmatch(r"[0-9]{1,19}", raw) or int(raw) > 2**63 - 1:
        raise ValueError(f"invalid {name}")
    return int(raw)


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
    # Unlabelled production gauges must not switch networks in a Testnet-only store.
    if isinstance(session, dict) and not is_mainnet_session(session):
        session = None
    lines.extend([
        "# HELP alephtx_monitor_session_fills Recorded primary fills in the latest Mainnet session.",
        "# TYPE alephtx_monitor_session_fills gauge",
    ])
    if isinstance(session, dict):
        fills = _finite_number(session.get("fills"))
        if fills is not None:
            lines.append(f"alephtx_monitor_session_fills {int(fills)}")

    lines.extend([
        "# HELP alephtx_monitor_session_net_pnl Realized primary net PnL in the latest Mainnet session.",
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
    notify_socket = os.environ.pop("NOTIFY_SOCKET", None)
    wd_period = watchdog_interval_seconds()
    os.environ.pop("WATCHDOG_PID", None)
    os.environ.pop("WATCHDOG_USEC", None)
    port = int(os.environ.get("ALEPH_MONITOR_PORT", "8765"))
    enable_cache = os.environ.get("ALEPH_MONITOR_HEALTH_CACHE", "1").strip().lower() not in ("0", "false", "off")
    server = MonitorHTTPServer(("127.0.0.1", port), Handler, enable_health_cache=enable_cache)
    metadata = ROOT / "release.json"
    server.release = json.loads(metadata.read_text()) if metadata.exists() else None
    server.accounts = Accounts()
    server.accounts.start()
    Path(DB_PATH).parent.mkdir(parents=True, exist_ok=True)
    server.store = TelemetryStore(DB_PATH, TELEMETRY_DIR)
    last_ingest_mono = [time.monotonic()]
    ingest_max_stall = max(30.0, wd_period * 3.0)
    threading.Thread(
        target=ingest_loop,
        args=(server.store,),
        kwargs={"on_beat": lambda ts: last_ingest_mono.__setitem__(0, ts)},
        daemon=True,
    ).start()
    server.alerter = Alerter(ALERT_WEBHOOK, critical_realert_sec=CRITICAL_REALERT_SEC)
    server.heartbeat = DeadManHeartbeat(HEARTBEAT_URL, HEARTBEAT_INTERVAL)
    threading.Thread(
        target=alert_loop,
        args=(server.store, server.alerter, server.accounts, server.heartbeat),
        daemon=True,
    ).start()
    print(f"AlephTX dashboard listening on http://127.0.0.1:{port}", flush=True)
    sd_notify(b"READY=1", socket_path=notify_socket)
    stop_watchdog, _ = start_watchdog_thread(
        interval=wd_period,
        notify_fn=lambda msg: sd_notify(msg, socket_path=notify_socket),
        liveness_fn=lambda: (time.monotonic() - last_ingest_mono[0]) <= ingest_max_stall,
    )
    try:
        server.serve_forever()
    finally:
        sd_notify(b"STOPPING=1", socket_path=notify_socket)
        stop_watchdog.set()
        server.server_close()
