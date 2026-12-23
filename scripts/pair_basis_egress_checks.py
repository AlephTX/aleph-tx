"""Shared-host safeguards for supervised, read-only portfolio diagnostics."""

from __future__ import annotations

import fcntl
import os
import stat
import time
from collections import Counter
from contextlib import contextmanager
from pathlib import Path

if __package__:
    from .pair_basis_egress_sample import check_runner_stopped
    from .pair_basis_evidence import natural, require
    from .pair_basis_stop_capacity import LIMIT, RESERVE
else:
    from pair_basis_egress_sample import check_runner_stopped
    from pair_basis_evidence import natural, require
    from pair_basis_stop_capacity import LIMIT, RESERVE

FEED = Path("/run/aleph-tx-market")
LOCKS = Path("/var/lib/aleph-tx/locks")
BOOT_ID_PATH = Path("/proc/sys/kernel/random/boot_id")


def _boot_id() -> str:
    try:
        raw = BOOT_ID_PATH.read_text(encoding="ascii").strip()
    except OSError:
        return ""
    return raw if len(raw) == 36 and all(c in "0123456789abcdefABCDEF-" for c in raw) else ""


def _parse_window_stamp(raw: bytes) -> tuple[str, int]:
    # Support legacy 20-digit stamps and boot-scoped "<boot_id>:<20-digit>" stamps.
    if raw.isdigit() and len(raw) == 20:
        return "", int(raw)
    parts = raw.split(b":", 1)
    if len(parts) == 2 and parts[1].isdigit() and len(parts[1]) == 20:
        boot = parts[0].decode("ascii", errors="strict")
        if len(boot) == 36 and all(c in "0123456789abcdefABCDEF-" for c in boot):
            return boot, int(parts[1])
    raise ValueError("interrupted_check")


@contextmanager
def maintenance_window(phase: str):
    """Hold across one synchronous child and its exit. No automatic retry."""
    require(phase in ("shadow", "preflight"), "read_only_phase_required")
    check_runner_stopped()
    # Test access in the invoking service identity before a silent REST fallback.
    for name in ("aleph-matrix", "aleph-depth"):
        fd = os.open(FEED / name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            require(stat.S_ISREG(os.fstat(fd).st_mode) and os.read(fd, 1), "feed_unreadable")
        finally:
            os.close(fd)
    directory = LOCKS.stat()
    require(LOCKS.resolve() == LOCKS and directory.st_uid == os.geteuid()
            and stat.S_IMODE(directory.st_mode) == 0o700, "unsafe_lock_directory")
    path = LOCKS / "pair-basis-read-check.window"
    flags = os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK
    try:
        fd = os.open(path, flags | os.O_CREAT | os.O_EXCL, 0o600)
        new_file = True
    except FileExistsError:
        fd = os.open(path, flags)
        new_file = False
    boot = _boot_id()
    with os.fdopen(fd, "r+b", buffering=0) as handle:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and info.st_nlink == 1
                and stat.S_IMODE(info.st_mode) == 0o600, "unsafe_window_file")
        if not new_file:
            previous_boot, previous_ms = _parse_window_stamp(handle.read(64))
            # A verified host reboot resets the monotonic clock domain; require 60s
            # cooldown only within the same boot (or when boot_id is unavailable).
            if not (boot and previous_boot and previous_boot != boot):
                require(time.monotonic_ns() // 1_000_000 - previous_ms > 60_000, "shared_window_busy")
        handle.truncate(0)
        os.fsync(fd)
        yield
        check_runner_stopped()
        now_ms = time.monotonic_ns() // 1_000_000
        stamp = f"{boot}:{now_ms:020d}".encode("ascii") if boot else f"{now_ms:020d}".encode("ascii")
        handle.seek(0)
        require(handle.write(stamp) == len(stamp), "incomplete_timestamp")
        os.fsync(fd)


def audit_serial_checks(shadow: dict, preflight: dict, *, elapsed_upper_ms: int) -> dict:
    """Add short, disjoint phase totals only inside one measured outer window.

    The supervisor must bound the complete interval, including the gap. Independent
    peaks from longer runs cannot be added. Never infer idle time or billing.
    """
    require(natural(elapsed_upper_ms) <= 60_000, "outside_shared_window")
    total: Counter[str] = Counter()
    elapsed = unresolved = 0
    for role, report in (("shadow", shadow), ("preflight", preflight)):
        require(report["schema"] == "pair_basis_egress_v1" and set(report["processes"]) == {role})
        phase_ms = natural(report["duration_ms"], zero=True)
        # Keep each individual phase strictly below the 60s eviction window so
        # fixed_weight_peak_60s cannot lose sub-millisecond boundary attempts.
        require(phase_ms < 60_000, "phase_exceeds_window")
        elapsed += phase_ms
        errors = report["errors"]
        require(set(errors) <= {"short_window", "unpriced_or_bounded"}, "loss_or_clock_error")
        unresolved += natural(errors.get("unpriced_or_bounded", 0), zero=True)
        counts = report["processes"][role]
        require(set(counts) <= {"hl_read", "arcus_read", "arcus_list_bound"}, "unexpected_attempt")
        require(sum(natural(n) for n in counts.values()) == natural(report["received"], zero=True))
        require(counts.get("arcus_list_bound", 0) == errors.get("unpriced_or_bounded", 0))
        peaks = report["fixed_weight_peak_60s"]
        require(set(peaks) == {v for v in LIMIT if v + "_read" in counts})
        for venue, weight in peaks.items():
            count = counts[venue + "_read"]
            require(count * 2 <= natural(weight) <= count * (60 if venue == "hl" else 20))
            total[venue] += weight
    require(elapsed <= elapsed_upper_ms, "inconsistent_duration")
    return dict(fixed_weight_observed=dict(total), unresolved_attempts=unresolved,
                limit_exceeded_by_fixed_only=[v for v in LIMIT if total[v] > LIMIT[v]],
                reserve_exceeded_by_fixed_only=[v for v in LIMIT if total[v] > LIMIT[v] - RESERVE[v]],
                status="INCOMPLETE_EVIDENCE", shared_ip_complete=False, live_authorized=False)
