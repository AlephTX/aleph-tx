"""Local receiver for an existing read-only IAP observer. No service or trading control."""

from __future__ import annotations

import fcntl
import hashlib
import json
import os
import re
import select
import subprocess
import time
from pathlib import Path
from typing import Any, Iterator

VENUES = {"Hyperliquid", "TradeXYZ", "Entropy", "Arcus", "Lighter", "LighterRH", "BULK"}
REASONS = set("""
account_clock_regression account_snapshot_conflict account_stale account_unknown
alert_transition alerts_unavailable baseline_pending coverage_change critical
exposure_alert heartbeat_fault http_429 incomplete_alert monitor_stale monitor_unavailable
other_alert outside_pair_positions pair_positions position_change release_change
service_change service_coverage_change support_unit_fault telemetry_corrupt telemetry_reset
telemetry_truncated telemetry_unreadable trading_not_stopped trading_unit_fault
""".split())
BASE = {"at", "state", "reasons", "orders_verified", "live_authorized"}
COUNTS = {"fresh", "critical", "alert_count"}
SOURCES = {"exposed", "throttled", "position_changes"}
FLAGS = {"webhook_configured", "heartbeat_enabled"}
NORMAL = BASE | COUNTS | SOURCES | FLAGS | {"oldest_s"}
MAX_LINE = 4096
READ_TIMEOUT = 45
GAP = 38


def _require(ok: bool) -> None:
    if not ok:
        raise ValueError("invalid observer sample")


def decode(data: bytes, now: float) -> dict:
    """Only export fixed reason codes, venue labels, bounded counts and coarse times."""
    _require(0 < len(data) <= MAX_LINE)
    raw = json.loads(data)
    _require(type(raw) is dict and set(raw) in (BASE, NORMAL))
    row: dict[str, Any] = raw
    _require(row["orders_verified"] is False and row["live_authorized"] is False)
    _require(type(row["at"]) is int and abs(row["at"] - now) <= GAP)
    _require(type(row["reasons"]) is list and set(row["reasons"]) <= REASONS)
    if row["state"] == "unknown":
        _require(set(row) == BASE and row["reasons"] == ["monitor_unavailable"])
        return row
    _require(set(row) == NORMAL and row["state"] == ("attention" if row["reasons"] else "observed"))
    _require(all(type(row[k]) is int and 0 <= row[k] <= 10000 for k in COUNTS))
    _require(row["fresh"] <= len(VENUES) and row["critical"] <= row["alert_count"])
    _require(all(type(row[k]) is bool for k in FLAGS))
    _require(all(type(row[k]) is list and set(row[k]) <= VENUES for k in SOURCES))
    age = row["oldest_s"]
    _require((age is None and row["fresh"] == 0) or (type(age) is int and 0 <= age <= 60))
    if row["state"] == "observed":
        _require(row["fresh"] == len(VENUES) and not row["alert_count"] and not any(row[k] for k in SOURCES))
    return row


def send_script(fd: int, data: bytes, stop: Path, timeout: float = READ_TIMEOUT) -> None:
    """A stalled SSH handshake must not hold the receiver open indefinitely."""
    os.set_blocking(fd, False)
    deadline = time.monotonic() + timeout
    while data:
        if stop.exists():
            raise InterruptedError
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError
        if not select.select([], [fd], [], min(remaining, 1.0))[1]:
            continue
        try:
            n = os.write(fd, data[:4096])
        except BlockingIOError:
            continue
        if n == 0:
            raise BrokenPipeError
        data = data[n:]


def receive(fd: int, stop: Path, timeout: float = READ_TIMEOUT) -> Iterator[dict]:
    """Bound the time to a complete sample, including a stalled partial line."""
    pending = bytearray()
    deadline = time.monotonic() + timeout
    while not stop.exists():
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError
        if not select.select([fd], [], [], min(remaining, 1.0))[0]:
            continue
        part = os.read(fd, MAX_LINE + 1)
        if not part:
            raise EOFError
        pending.extend(part)
        while b"\n" in pending:
            i = pending.index(10)
            record = decode(bytes(pending[:i]), time.time())
            del pending[:i + 1]
            deadline = time.monotonic() + timeout
            yield record
        _require(len(pending) <= MAX_LINE)


def _write(path: Path, data: str) -> None:
    tmp = path.with_suffix(".new")
    with tmp.open("w") as f:
        f.write(data)
    os.replace(tmp, path)


class Recorder:
    """Persist only redacted rows. Preserve gaps across receiver process restarts."""

    def __init__(self, folder: Path, mirror: Path | None = None):
        self.folder = folder
        self.mirror = mirror
        self.latest = folder / "stream-now.json"
        self.at, self.index = 0, 0
        self.restarted = self.latest.exists()
        if self.restarted:
            try:
                last = json.loads(self.latest.read_bytes())
                self.at, self.index = int(last["at"]), int(last["sample_index"])
            except (KeyError, ValueError, TypeError, OSError):
                self.at, self.index = 0, 0
        self.connected = False
        self.mono = time.monotonic()

    def record(self, sample: dict, *, disconnected: bool = False) -> None:
        stamp = time.monotonic()
        reasons = set(sample["reasons"])
        if self.restarted or (not self.connected and self.index and not disconnected):
            reasons.add("observer_reconnected")
        if self.at and (sample["at"] - self.at > GAP or stamp - self.mono > GAP):
            reasons.add("observer_gap")
        if self.at > sample["at"]:
            reasons.add("observer_clock_regression")
        self.index += 1
        row = sample.copy()
        row.update(sample_index=self.index, reasons=sorted(reasons))
        if reasons and row["state"] == "observed":
            row["state"] = "attention"
        data = json.dumps(row, sort_keys=True, allow_nan=False) + "\n"
        day = time.strftime("%Y%m%d")
        with (self.folder / f"stream-{day}.ndjson").open("a") as f:
            f.write(data)
        _write(self.latest, data)
        if self.mirror is not None and (self.folder / "PUBLISH").is_file():
            _write(self.mirror, data)
        self.at, self.mono = sample["at"], stamp
        self.restarted = False
        self.connected = not disconnected

    def unavailable(self) -> None:
        self.record(dict(state="unknown", at=int(time.time()), reasons=["iap_gap"],
                         live_authorized=False, orders_verified=False), disconnected=True)


def observe(folder: Path, mirror: Path | None, transport: list[str], release: str, digest: str) -> None:
    """Use an existing approved, nonprivileged SSH destination. Never open an exchange connection."""
    os.umask(0o077)
    _require(bool(re.fullmatch(r"[A-Za-z0-9._-]{1,100}", release)))
    _require("--tunnel-through-iap" in transport and not any(x.startswith("--command") for x in transport))
    script = (folder / "stream-frozen.py").read_bytes()
    _require(hashlib.sha256(script).hexdigest() == digest)
    cmd = [*transport, f"--command=python3 -I -B -S - --release {release} --seconds 86400"]
    stop = folder / "STOP_STREAM"
    with (folder / "stream.lock").open("a+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        sink = Recorder(folder, mirror)
        delay = 1
        while not stop.exists():
            try:
                with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL, bufsize=0) as process:
                    try:
                        assert process.stdin and process.stdout
                        with process.stdin:
                            send_script(process.stdin.fileno(), script, stop)
                        for sample in receive(process.stdout.fileno(), stop):
                            sink.record(sample)
                            delay = 1
                    finally:
                        if process.poll() is None:
                            process.terminate()
                            try:
                                process.wait(timeout=5)
                            except subprocess.TimeoutExpired:
                                process.kill()
            except (OSError, TypeError, KeyError, ValueError, EOFError, RecursionError):
                if stop.exists():
                    break
                sink.unavailable()
                delay = min(delay * 2, 30)
                for _ in range(delay):
                    if stop.exists():
                        return
                    time.sleep(1)
