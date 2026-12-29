#!/usr/bin/env python3
"""24x7 Perpetual 10h15m Rolling Capture Supervisor (`w01 -> w02 -> w03 -> ...`).

Runs an isolated `perp-capture` stream in an unbroken 24/7 loop of fixed
`10h15m` (`36900s`) validation windows:
  1. Writes each active window to `<campaign_id>.ndjson.gz.partial`.
  2. When a full `10h15m` window finishes naturally (`returncode == 0`),
     atomically renames `.partial` -> `.ndjson.gz` (`< 1 ms`), launches an
     asynchronous `SCHED_IDLE` + `ionice -c 3` `flywheel_sync.py ship-public`
     job (`seal-bronze` + optional `rclone` upload + `< 16 GiB` free-space
     eviction guard), and immediately starts `w{N+1}` (`< 50 ms` gap).
  3. On `SIGTERM`/`SIGINT` or unexpected non-zero exit, moves any incomplete or
     short-duration `.partial` file into `quarantine/` with an immutable
     `.quarantine_manifest.json` so `selection_dev` only ever contains genuine
     completed `10h15m` windows.

The runner waits for free space before processing orphans or starting a window.
"""

from __future__ import annotations

import argparse
import math
import os
import re
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from hashlib import sha256
from pathlib import Path
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))

from flywheel_sync import build_idle_command  # noqa: E402
from quant_lakehouse import VALID_REGIONS, VALID_ROLES, write_immutable_json  # noqa: E402

WINDOW_RE = re.compile(
    r"-w([0-9]{2,})(?:\.\d+)?(?:\.ndjson\.gz|\.ndjson|\.jsonl\.zst)(?:\.\d+)?"
)
DEFAULT_MIN_START_FREE_GIB = 4.0


_SYSTEMD_NOTIFY_ENV_KEYS = ("NOTIFY_SOCKET", "WATCHDOG_PID", "WATCHDOG_USEC")


def _subprocess_env_kwargs() -> dict[str, Any]:
    if not any(k in os.environ for k in _SYSTEMD_NOTIFY_ENV_KEYS):
        return {}
    return {"env": {k: v for k, v in os.environ.items() if k not in _SYSTEMD_NOTIFY_ENV_KEYS}}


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


def _parse_duration_seconds(raw: str, default: float = 36900.0) -> float:
    text = raw.strip().lower()
    if not text:
        return default
    mult = 1.0
    if text.endswith("ms"):
        mult = 0.001
        text = text[:-2]
    elif text.endswith("s"):
        text = text[:-1]
    elif text.endswith("m"):
        mult = 60.0
        text = text[:-1]
    elif text.endswith("h"):
        mult = 3600.0
        text = text[:-1]
    try:
        val = float(text) * mult
    except ValueError:
        return default
    return val if val > 0.0 else default


def start_sd_watchdog(
    *,
    stop_event: threading.Event | None = None,
    interval_secs: float | None = None,
    notify_fn: Callable[[bytes], bool] = sd_notify,
    liveness_fn: Callable[[], bool] | None = None,
) -> tuple[threading.Event, threading.Thread]:
    """Run a daemon heartbeat thread emitting `WATCHDOG=1` while the runner is alive."""
    event = stop_event if stop_event is not None else threading.Event()
    period = watchdog_interval_seconds() if interval_secs is None else max(0.01, interval_secs)

    def _run() -> None:
        while not event.wait(period):
            if liveness_fn is None or liveness_fn():
                notify_fn(b"WATCHDOG=1")

    thread = threading.Thread(target=_run, name="alephtx-rolling-watchdog", daemon=True)
    thread.start()
    return event, thread


def collect_chronyc_tracking(
    *,
    runner: Callable[..., subprocess.CompletedProcess[str]] = subprocess.run,
    timeout_secs: float = 3.0,
) -> dict[str, Any]:
    """Capture a best-effort `chronyc tracking` snapshot for per-window clock audit."""
    captured_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    try:
        proc = runner(
            ["chronyc", "tracking"],
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            check=False,
            **_subprocess_env_kwargs(),
        )
    except (FileNotFoundError, subprocess.SubprocessError, OSError) as exc:
        return {"status": "unavailable", "captured_at_utc": captured_at, "error": type(exc).__name__}
    if proc.returncode != 0:
        return {
            "status": "error",
            "captured_at_utc": captured_at,
            "returncode": proc.returncode,
        }
    parsed: dict[str, object] = {"status": "ok", "captured_at_utc": captured_at}
    for line in proc.stdout.splitlines():
        if ":" not in line:
            continue
        raw_key, raw_val = line.split(":", 1)
        key = re.sub(r"[^a-z0-9]+", "_", raw_key.strip().lower()).strip("_")
        val = raw_val.strip()
        if key:
            parsed[key] = val
    return parsed


def resolve_cgroup_cpu_stat_path(
    *,
    proc_cgroup_path: Path = Path("/proc/self/cgroup"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
) -> Path | None:
    """Locate the cgroup v2 `cpu.stat` file for the current capture supervisor."""
    if proc_cgroup_path.is_file():
        try:
            for line in proc_cgroup_path.read_text(encoding="utf-8").splitlines():
                parts = line.split(":", 2)
                if len(parts) == 3 and parts[0] == "0":
                    rel = parts[2].strip().lstrip("/")
                    candidate = cgroup_root / rel / "cpu.stat" if rel else cgroup_root / "cpu.stat"
                    if candidate.is_file():
                        return candidate
        except OSError:
            pass
    fallback = cgroup_root / "cpu.stat"
    return fallback if fallback.is_file() else None


def collect_cgroup_cpu_stat(
    cpu_stat_path: Path | None = None,
    *,
    proc_cgroup_path: Path = Path("/proc/self/cgroup"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
) -> dict:
    """Read cgroup `cpu.stat` counters (`nr_throttled`, `throttled_usec`, etc.)."""
    captured_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    target = cpu_stat_path or resolve_cgroup_cpu_stat_path(
        proc_cgroup_path=proc_cgroup_path,
        cgroup_root=cgroup_root,
    )
    if target is None or not target.is_file():
        return {"status": "unavailable", "captured_at_utc": captured_at}
    counters: dict[str, int] = {}
    try:
        for line in target.read_text(encoding="utf-8").splitlines():
            parts = line.split()
            if len(parts) == 2:
                try:
                    counters[parts[0]] = int(parts[1])
                except ValueError:
                    continue
    except OSError as exc:
        return {"status": "error", "captured_at_utc": captured_at, "error": type(exc).__name__}
    return {
        "status": "ok",
        "captured_at_utc": captured_at,
        "path": str(target),
        "nr_throttled": counters.get("nr_throttled", 0),
        "throttled_usec": counters.get("throttled_usec", 0),
        "counters": counters,
    }


def compute_cpu_stat_delta(pre_stat: dict, post_stat: dict) -> dict | None:
    """Compute per-window cgroup throttling deltas when both snapshots succeeded."""
    if pre_stat.get("status") != "ok" or post_stat.get("status") != "ok":
        return None
    pre_c = pre_stat.get("counters") or {}
    post_c = post_stat.get("counters") or {}
    return {
        "nr_throttled": max(0, int(post_c.get("nr_throttled", 0)) - int(pre_c.get("nr_throttled", 0))),
        "throttled_usec": max(0, int(post_c.get("throttled_usec", 0)) - int(pre_c.get("throttled_usec", 0))),
        "usage_usec": max(0, int(post_c.get("usage_usec", 0)) - int(pre_c.get("usage_usec", 0))),
    }


def _sha256_and_size(path: Path) -> tuple[str, int]:
    h = sha256()
    total = 0
    with path.open("rb") as fh:
        while chunk := fh.read(4 * 1024 * 1024):
            h.update(chunk)
            total += len(chunk)
    return h.hexdigest(), total


def backfill_missing_quarantine_manifests(
    quarantine_dir: Path,
    *,
    collector_region: str,
    stream_name: str | None = None,
) -> list[str]:
    """Backfill `.quarantine_manifest.json` for any `.partial` in `quarantine_dir` interrupted by SIGKILL."""
    backfilled: list[str] = []
    if not quarantine_dir.is_dir():
        return backfilled
    stream_marker = f"-{stream_name}-" if stream_name else None
    for entry in sorted(quarantine_dir.iterdir(), key=lambda p: p.name):
        if not (entry.is_file() and ".partial" in entry.name and not entry.name.endswith(".json")):
            continue
        if stream_marker is not None and stream_marker not in entry.name:
            continue
        stem = entry.name
        for suf in (".ndjson.gz.partial", ".ndjson.partial", ".jsonl.zst.partial", ".partial"):
            idx = stem.find(suf)
            if idx != -1:
                stem = stem[:idx]
                break
        manifest_path = quarantine_dir / f"{stem}.quarantine_manifest.json"
        orphan_manifest = quarantine_dir / f"{stem}-orphan.quarantine_manifest.json"
        if manifest_path.exists() or orphan_manifest.exists():
            continue
        digest, size_bytes = _sha256_and_size(entry)
        mtime = entry.stat().st_mtime
        manifest = {
            "schema_version": 1,
            "manifest_kind": "quarantine_partial",
            "campaign_id": stem,
            "created_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "collector_region": collector_region,
            "split_role": "quarantine_diagnostic",
            "observed_window_utc": {
                "start": datetime.fromtimestamp(mtime, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                "end": datetime.fromtimestamp(mtime, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                "duration_seconds": 0,
            },
            "raw_file": {
                "name": entry.name,
                "size_bytes": size_bytes,
                "sha256": digest,
            },
            "sealed_cleanly": False,
            "abort_reason": "backfilled_after_stop_timeout_sigkill",
            "notes": "Manifest backfilled on runner startup after prior stop timeout interrupted hashing.",
        }
        try:
            write_immutable_json(manifest_path, manifest)
        except FileExistsError:
            continue
        backfilled.append(manifest_path.name)
    return backfilled


def next_window_index(output_dir: Path, quarantine_dir: Path, stream_name: str) -> int:
    """Return strictly monotonic next `wNN` index across active, evicted, and quarantined files."""
    max_idx = 0
    prefix = f"-{stream_name}-"
    for folder in (output_dir, quarantine_dir):
        if not folder.is_dir():
            continue
        for entry in folder.iterdir():
            if prefix not in entry.name:
                continue
            m = WINDOW_RE.search(entry.name)
            if m:
                max_idx = max(max_idx, int(m.group(1)))
    return max_idx + 1


def quarantine_partial_file(
    partial_path: Path,
    quarantine_dir: Path,
    *,
    campaign_id: str,
    collector_region: str,
    abort_reason: str,
    started_epoch: float,
    ended_epoch: float,
) -> Path | None:
    """Move an interrupted or crashed `.partial` file into `quarantine_dir` with SHA-256 metadata."""
    if not partial_path.exists():
        return None
    quarantine_dir.mkdir(parents=True, exist_ok=True, mode=0o755)
    dest_raw = quarantine_dir / partial_path.name
    suffix = 1
    while dest_raw.exists():
        dest_raw = quarantine_dir / f"{partial_path.name}.{suffix}"
        suffix += 1
    os.replace(partial_path, dest_raw)
    digest, size_bytes = _sha256_and_size(dest_raw)
    manifest_path = quarantine_dir / f"{campaign_id}.quarantine_manifest.json"
    if not manifest_path.exists():
        manifest = {
            "schema_version": 1,
            "manifest_kind": "quarantine_partial",
            "campaign_id": campaign_id,
            "created_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "collector_region": collector_region,
            "split_role": "quarantine_diagnostic",
            "observed_window_utc": {
                "start": datetime.fromtimestamp(started_epoch, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                "end": datetime.fromtimestamp(ended_epoch, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                "duration_seconds": max(0, int(round(ended_epoch - started_epoch))),
            },
            "raw_file": {
                "name": dest_raw.name,
                "size_bytes": size_bytes,
                "sha256": digest,
            },
            "sealed_cleanly": False,
            "abort_reason": abort_reason,
            "notes": "Short or interrupted capture isolated from 10h validation per AGENTS.md.",
        }
        write_immutable_json(manifest_path, manifest)
    return dest_raw


def sweep_orphaned_partials(
    output_dir: Path, quarantine_dir: Path, *, collector_region: str
) -> list[str]:
    """Quarantine any leftover `.partial` files found on supervisor startup."""
    moved: list[str] = []
    if not output_dir.is_dir():
        return moved
    now = time.time()
    for entry in sorted(output_dir.iterdir(), key=lambda p: p.name):
        if entry.is_file() and entry.name.endswith(".partial"):
            stem = entry.name
            for suf in (".ndjson.gz.partial", ".ndjson.partial", ".partial"):
                if stem.endswith(suf):
                    stem = stem[: -len(suf)]
                    break
            mtime = entry.stat().st_mtime
            dest = quarantine_partial_file(
                entry,
                quarantine_dir,
                campaign_id=f"{stem}-orphan",
                collector_region=collector_region,
                abort_reason="orphaned_partial_on_runner_startup",
                started_epoch=mtime,
                ended_epoch=now,
            )
            if dest is not None:
                moved.append(dest.name)
    return moved


def _available_bytes(directory: Path) -> int:
    """Read the capture user's available blocks, using an ancestor for a new directory."""
    while True:
        try:
            stat = os.statvfs(directory)
            return stat.f_bavail * stat.f_frsize
        except FileNotFoundError:
            parent = directory.parent
            if parent == directory:
                raise
            directory = parent


CURRENT_FLYWHEEL_SCRIPT = Path("/opt/aleph-tx/current/scripts/flywheel_sync.py")


def resolve_live_flywheel_script(flywheel_script: Path, fallback: Path | None = None) -> Path | None:
    """Resolve shipper path preferring the pinned release script; only fall back to
    `current` if the pinned release was pruned AND the fallback target is verified."""
    resolved_fallback = CURRENT_FLYWHEEL_SCRIPT if fallback is None else fallback
    if flywheel_script.is_file():
        return flywheel_script
    try:
        fb_real = resolved_fallback.resolve(strict=True)
    except OSError:
        return None
    if fb_real.is_file() and _release_target_ready(fb_real):
        return fb_real
    return None


def _release_target_ready(target: Path) -> bool:
    """When `target` is inside `releases/<id>/{scripts,bin}/`, wait until `install.sh` or
    `rollback.sh` completes `systemctl daemon-reload`, health checks, and marker cleanup."""
    parent = target.parent
    rel_dir = parent.parent
    if parent.name in ("scripts", "bin") and rel_dir.parent.name == "releases":
        root_dir = rel_dir.parent.parent
        return (
            (rel_dir / ".verified").is_file()
            and not (rel_dir / ".staging").exists()
            and not (root_dir / ".pending_rollback").exists()
            and not (root_dir / ".pending_install").exists()
        )
    return True


def _pid_catches_sighup(pid: int, *, proc_root: Path = Path("/proc")) -> bool:
    """Return True iff `/proc/<pid>/status` shows SIGHUP (bit 0) in `SigCgt`."""
    if isinstance(pid, bool) or not isinstance(pid, int) or pid <= 0:
        return False
    try:
        status_text = (proc_root / str(pid) / "status").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return False
    for line in status_text.splitlines():
        if line.startswith("SigCgt:"):
            raw = line.split(":", 1)[1].strip()
            try:
                mask = int(raw, 16)
            except ValueError:
                return False
            return bool(mask & 1)
    return False


def request_boundary_reload(
    pid: int,
    *,
    proc_root: Path = Path("/proc"),
    kill_fn: Callable[[int, int], None] = os.kill,
) -> int:
    """Safely send SIGHUP only if the target supervisor catches SIGHUP (post-patch).

    Refuses to signal pre-patch supervisors whose SIGHUP disposition is SIG_DFL so
    `systemctl reload` can never truncate an active 10h15m capture window mid-rollout.
    """
    if not hasattr(signal, "SIGHUP"):
        print("SIGHUP is not supported on this platform", file=sys.stderr)
        return 1
    if not _pid_catches_sighup(pid, proc_root=proc_root):
        print(
            f"refusing SIGHUP reload for pid {pid}: process does not catch SIGHUP "
            "(pre-patch supervisor); restart cleanly after the active window seals",
            file=sys.stderr,
        )
        return 1
    try:
        kill_fn(pid, signal.SIGHUP)
    except OSError as exc:
        print(f"failed to send SIGHUP to pid {pid}: {exc}", file=sys.stderr)
        return 1
    return 0


def run_rolling_loop(
    *,
    stream_name: str,
    output_dir: Path,
    quarantine_dir: Path,
    perp_capture_bin: Path,
    flywheel_script: Path,
    capture_args: list[str],
    window_duration: str = "36900s",
    collector_region: str = "tokyo",
    split_role: str = "selection_dev",
    remote_dir: str = "",
    evict_below_free_gib: float = 16.0,
    min_start_free_gib: float = DEFAULT_MIN_START_FREE_GIB,
    max_windows: int = 0,
    failure_backoff_secs: float = 3.0,
    chronyc_fn: Callable[[], dict[str, Any]] = collect_chronyc_tracking,
    cpu_stat_fn: Callable[[], dict[str, Any]] = collect_cgroup_cpu_stat,
    watchdog_interval_secs: float | None = None,
    notify_fn: Callable[[bytes], bool] = sd_notify,
    stall_warn_secs: float | None = None,
    max_intra_window_stall_secs: float | None = None,
    script_path: Path | None = None,
    reap_interval_secs: float = 15.0,
) -> dict:
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,31}", stream_name):
        raise ValueError(f"invalid stream_name: {stream_name!r}")
    if collector_region not in VALID_REGIONS:
        raise ValueError(f"invalid collector_region: {collector_region!r}")
    if split_role not in VALID_ROLES:
        raise ValueError(f"invalid split_role: {split_role!r}")
    min_start_free_bytes = min_start_free_gib * (1 << 30)
    if not math.isfinite(min_start_free_bytes) or min_start_free_bytes < 0:
        raise ValueError("min_start_free_gib must be finite and nonnegative")
    if not math.isfinite(reap_interval_secs) or reap_interval_secs <= 0:
        raise ValueError("reap_interval_secs must be finite and positive")

    stop_requested = False
    reload_requested = False
    reloaded_at_boundary = False
    try:
        startup_script_real = script_path.resolve(strict=True) if script_path is not None else None
    except OSError:
        startup_script_real = None
    # Pin child binary and shipper paths to the verified release active at startup so a
    # mid-install `current` symlink flip into a `.staging` release cannot mix V1/V2 children.
    try:
        pinned_capture_bin = perp_capture_bin.resolve(strict=True)
    except OSError:
        pinned_capture_bin = perp_capture_bin
    try:
        pinned_flywheel_script = flywheel_script.resolve(strict=True)
    except OSError:
        pinned_flywheel_script = flywheel_script
    active_proc: subprocess.Popen | None = None
    bg_shippers: list[subprocess.Popen] = []

    def _handle_stop(signum, _frame) -> None:
        nonlocal stop_requested
        stop_requested = True
        if active_proc is not None and active_proc.poll() is None:
            try:
                active_proc.send_signal(signum)
            except ProcessLookupError:
                pass

    def _handle_reload(_signum, _frame) -> None:
        # Defer reload until the current window seals cleanly so registered
        # capture windows are never truncated mid-stream.
        nonlocal reload_requested
        reload_requested = True

    def _needs_boundary_reload() -> bool:
        if reload_requested:
            return True
        if script_path is not None and startup_script_real is not None:
            try:
                current_real = script_path.resolve(strict=True)
            except OSError:
                return False
            if current_real != startup_script_real and current_real.is_file():
                return _release_target_ready(current_real)
        return False

    prev_sigterm = signal.signal(signal.SIGTERM, _handle_stop)
    prev_sigint = signal.signal(signal.SIGINT, _handle_stop)
    prev_sighup = (
        signal.signal(signal.SIGHUP, _handle_reload) if hasattr(signal, "SIGHUP") else None
    )

    orphaned: list[str] = []
    backfilled: list[str] = []
    completed_windows: list[str] = []
    quarantined_windows: list[str] = []
    health_snapshots: list[str] = []

    duration_secs = _parse_duration_seconds(window_duration)
    wd_period = watchdog_interval_seconds() if watchdog_interval_secs is None else max(0.01, watchdog_interval_secs)
    grace_secs = max(60.0, wd_period * 2.0)
    liveness_lock = threading.Lock()
    active_state: dict[str, Any] = {
        "started_mono": None,
        "partial_path": None,
        "last_size": -1,
        "last_progress_mono": time.monotonic(),
        "max_observed_stall_secs": 0.0,
        "stall_warned": False,
        "intra_window_stall_warnings": 0,
    }

    def _capture_liveness() -> bool:
        with liveness_lock:
            started_mono = active_state["started_mono"]
            p_path = active_state["partial_path"]
            if started_mono is None or p_path is None:
                return True
            now_mono = time.monotonic()
            try:
                cur_size = p_path.stat().st_size if p_path.exists() else -1
            except OSError:
                cur_size = -1
            if cur_size > active_state["last_size"]:
                active_state["last_size"] = cur_size
                active_state["last_progress_mono"] = now_mono
                active_state["stall_warned"] = False
                return True
            stalled_secs = max(0.0, now_mono - active_state["last_progress_mono"])
            if stalled_secs > active_state["max_observed_stall_secs"]:
                active_state["max_observed_stall_secs"] = stalled_secs
            if (
                stall_warn_secs is not None
                and stall_warn_secs > 0
                and stalled_secs >= stall_warn_secs
                and not active_state["stall_warned"]
            ):
                active_state["stall_warned"] = True
                active_state["intra_window_stall_warnings"] += 1
                print(
                    f"[rolling:{stream_name}] WARNING: intra-window capture stall {stalled_secs:.1f}s "
                    f"(warn_threshold={stall_warn_secs:.1f}s)",
                    flush=True,
                )
            elapsed_secs = now_mono - started_mono
            if elapsed_secs > (duration_secs + grace_secs) and stalled_secs >= grace_secs:
                return False
            if (
                max_intra_window_stall_secs is not None
                and max_intra_window_stall_secs > 0
                and stalled_secs >= max_intra_window_stall_secs
            ):
                return False
            return True

    def _wait_before_retry(delay_secs: float) -> None:
        deadline = time.monotonic() + delay_secs
        while (
            not stop_requested
            and not _needs_boundary_reload()
            and (remaining := deadline - time.monotonic()) > 0
        ):
            time.sleep(min(0.1, remaining))

    def _wait_for_capture_space() -> bool:
        nonlocal reloaded_at_boundary
        reported_block = False
        while not stop_requested:
            bg_shippers[:] = [p for p in bg_shippers if p.poll() is None]
            if _needs_boundary_reload():
                reloaded_at_boundary = True
                print(
                    f"[rolling:{stream_name}] reload pending while idle; "
                    "exiting cleanly for systemd unit/release refresh",
                    flush=True,
                )
                return False
            free_bytes = min(_available_bytes(output_dir), _available_bytes(quarantine_dir))
            if free_bytes >= min_start_free_bytes:
                if reported_block:
                    notify_fn(b"STATUS=Capture disk space restored")
                return not stop_requested
            if not reported_block:
                message = f"Waiting for capture disk space ({free_bytes} B free, {min_start_free_gib:g} GiB required)"
                print(f"[rolling:{stream_name}] {message}", flush=True)
                notify_fn(f"STATUS={message}".encode())
                reported_block = True
            _wait_before_retry(max(0.1, failure_backoff_secs))
        return False

    notify_fn(b"READY=1")
    stop_watchdog, watchdog_thread = start_sd_watchdog(
        interval_secs=watchdog_interval_secs,
        notify_fn=notify_fn,
        liveness_fn=_capture_liveness,
    )

    try:
        needs_orphan_processing = True
        while _wait_for_capture_space():
            if needs_orphan_processing:
                output_dir.mkdir(parents=True, exist_ok=True, mode=0o755)
                quarantine_dir.mkdir(parents=True, exist_ok=True, mode=0o755)
                orphaned = sweep_orphaned_partials(
                    output_dir, quarantine_dir, collector_region=collector_region
                )
                backfilled = backfill_missing_quarantine_manifests(
                    quarantine_dir, collector_region=collector_region, stream_name=stream_name
                )
                needs_orphan_processing = False
                continue

            win_idx = next_window_index(output_dir, quarantine_dir, stream_name)
            started_epoch = time.time()
            utc_stamp = datetime.fromtimestamp(started_epoch, tz=timezone.utc).strftime(
                "%Y%m%dT%H%M%SZ"
            )
            campaign_id = f"{collector_region}-{stream_name}-{utc_stamp}-w{win_idx:02d}"
            partial_path = output_dir / f"{campaign_id}.ndjson.gz.partial"
            final_path = output_dir / f"{campaign_id}.ndjson.gz"
            pre_chronyc = chronyc_fn()
            pre_cpu = cpu_stat_fn()

            effective_capture_bin = pinned_capture_bin
            if not effective_capture_bin.is_file():
                try:
                    cand = perp_capture_bin.resolve(strict=True)
                    if cand.is_file() and _release_target_ready(cand):
                        effective_capture_bin = cand
                except OSError:
                    pass
            cmd = [
                str(effective_capture_bin),
                *capture_args,
                "-precise-times",
                "-gzip",
                "-duration",
                window_duration,
                "-output",
                str(partial_path),
            ]
            if stop_requested:
                break
            if _needs_boundary_reload():
                reloaded_at_boundary = True
                print(
                    f"[rolling:{stream_name}] reload pending before window w{win_idx:02d}; "
                    "exiting cleanly for systemd unit/release refresh",
                    flush=True,
                )
                break
            print(
                f"[rolling:{stream_name}] starting window w{win_idx:02d}: {campaign_id} ({window_duration})",
                flush=True,
            )
            active_proc = subprocess.Popen(cmd, **_subprocess_env_kwargs())
            if stop_requested and active_proc.poll() is None:
                try:
                    active_proc.terminate()
                except ProcessLookupError:
                    pass
            with liveness_lock:
                active_state["started_mono"] = time.monotonic()
                active_state["partial_path"] = partial_path
                active_state["last_size"] = -1
                active_state["last_progress_mono"] = active_state["started_mono"]
                active_state["max_observed_stall_secs"] = 0.0
                active_state["stall_warned"] = False
                active_state["intra_window_stall_warnings"] = 0
            poll_step = max(0.02, min(float(reap_interval_secs), duration_secs))
            reload_status_notified = False
            while True:
                if stop_requested and active_proc.poll() is None:
                    try:
                        active_proc.terminate()
                    except ProcessLookupError:
                        pass
                if not reload_status_notified and _needs_boundary_reload():
                    notify_fn(b"STATUS=Reload pending at window boundary")
                    reload_status_notified = True
                # Reap completed async shippers promptly so <defunct> zombies do not
                # linger in cgroup.procs across an entire 10h15m capture window.
                bg_shippers[:] = [p for p in bg_shippers if p.poll() is None]
                # Once all prior shippers are reaped, pass timeout=None so waitpid()
                # blocks with zero busy-polling until active_proc exits.
                wait_timeout = poll_step if (bg_shippers or stop_requested) else None
                try:
                    rc = active_proc.wait(timeout=wait_timeout)
                    break
                except subprocess.TimeoutExpired:
                    continue
            with liveness_lock:
                active_state["started_mono"] = None
                active_state["partial_path"] = None
                max_stall_secs = float(active_state["max_observed_stall_secs"])
                stall_warnings = int(active_state["intra_window_stall_warnings"])
            active_proc = None
            ended_epoch = time.time()
            post_chronyc = chronyc_fn()
            post_cpu = cpu_stat_fn()
            health_payload = {
                "schema_version": 1,
                "campaign_id": campaign_id,
                "stream_name": stream_name,
                "collector_region": collector_region,
                "started_epoch": started_epoch,
                "ended_epoch": ended_epoch,
                "pre_chronyc_tracking": pre_chronyc,
                "post_chronyc_tracking": post_chronyc,
                "pre_cpu_stat": pre_cpu,
                "post_cpu_stat": post_cpu,
                "cpu_stat_delta": compute_cpu_stat_delta(pre_cpu, post_cpu),
                "max_intra_window_stall_secs": round(max_stall_secs, 3),
                "intra_window_stall_warnings": stall_warnings,
            }

            if rc == 0 and not stop_requested and partial_path.exists():
                os.replace(partial_path, final_path)
                completed_windows.append(final_path.name)
                health_path = output_dir / f"{campaign_id}.window_health.json"
                if not health_path.exists():
                    write_immutable_json(health_path, health_payload)
                    health_snapshots.append(health_path.name)
                bg_shippers[:] = [p for p in bg_shippers if p.poll() is None]
                if _needs_boundary_reload():
                    # Exit cleanly before spawning a new cgroup shipper that systemd's
                    # KillMode=control-group would terminate; aleph-tx-flywheel.timer
                    # seals/ships the closed segment while Restart=always loads new env.
                    reloaded_at_boundary = True
                    notify_fn(b"STATUS=Reloading at window boundary")
                    print(
                        f"[rolling:{stream_name}] sealed window w{win_idx:02d}"
                        f" -> {final_path.name}; reloading cleanly at window boundary",
                        flush=True,
                    )
                    break
                live_shipper = resolve_live_flywheel_script(pinned_flywheel_script)
                if live_shipper is not None:
                    print(
                        f"[rolling:{stream_name}] sealed window w{win_idx:02d}"
                        f" -> {final_path.name}; spawning async Bronze shipper",
                        flush=True,
                    )
                    ship_cmd = build_idle_command(
                        [
                            sys.executable,
                            str(live_shipper),
                            "ship-public",
                            "--capture-dir",
                            str(output_dir),
                            "--remote-dir",
                            remote_dir,
                            "--collector-region",
                            collector_region,
                            "--split-role",
                            split_role,
                            "--evict-below-free-gib",
                            str(evict_below_free_gib),
                            "--min-evict-age-secs",
                            "0",
                        ]
                    )
                    bg_shippers.append(subprocess.Popen(ship_cmd, **_subprocess_env_kwargs()))
                else:
                    print(
                        f"[rolling:{stream_name}] sealed window w{win_idx:02d}"
                        f" -> {final_path.name}; skipping async shipper (missing {flywheel_script})",
                        flush=True,
                    )

                if max_windows > 0 and (len(completed_windows) + len(quarantined_windows)) >= max_windows:
                    break
                continue

            reason = (
                "operator_signal_stop"
                if stop_requested
                else f"perp_capture_exit_{rc}"
            )
            q_dest = quarantine_partial_file(
                partial_path,
                quarantine_dir,
                campaign_id=campaign_id,
                collector_region=collector_region,
                abort_reason=reason,
                started_epoch=started_epoch,
                ended_epoch=ended_epoch,
            )
            if q_dest is not None:
                quarantined_windows.append(q_dest.name)
                health_path = quarantine_dir / f"{campaign_id}.window_health.json"
                if not health_path.exists():
                    write_immutable_json(health_path, health_payload)
                    health_snapshots.append(health_path.name)
                print(
                    f"[rolling:{stream_name}] quarantined {q_dest.name} (reason={reason})",
                    flush=True,
                )

            if stop_requested:
                break
            if _needs_boundary_reload():
                reloaded_at_boundary = True
                print(
                    f"[rolling:{stream_name}] reload pending after quarantined window; "
                    "exiting cleanly for systemd unit/release refresh",
                    flush=True,
                )
                break
            if max_windows > 0 and (len(completed_windows) + len(quarantined_windows)) >= max_windows:
                break

            _wait_before_retry(failure_backoff_secs)
    finally:
        stop_watchdog.set()
        watchdog_thread.join(timeout=2.0)
        notify_fn(b"STOPPING=1")
        for p in bg_shippers:
            try:
                p.wait(timeout=30)
            except subprocess.TimeoutExpired:
                pass
        signal.signal(signal.SIGTERM, prev_sigterm)
        signal.signal(signal.SIGINT, prev_sigint)
        if prev_sighup is not None and hasattr(signal, "SIGHUP"):
            signal.signal(signal.SIGHUP, prev_sighup)

    return {
        "stream_name": stream_name,
        "orphaned_swept": orphaned,
        "quarantine_manifests_backfilled": backfilled,
        "completed_windows": completed_windows,
        "quarantined_windows": quarantined_windows,
        "window_health_snapshots": health_snapshots,
        "reloaded_at_boundary": reloaded_at_boundary,
    }


def _supervisor_boundary(sender: socket.socket, path: str) -> None:
    # This parent only manages processes and local files. The child owns
    # all exchange requests and must supply its own independently attributed frames.
    sender.sendto(struct.pack("!4sBQQQQ", b"AE45", 1, time.monotonic_ns(), 0, 0, 0), path)


def _start_boundary_clock() -> None:
    path = os.environ.get("ALEPH_E4_BOUNDARY_SOCKET", "")
    rest = os.environ.get("ALEPH_E4_SOCKET", "")
    if not (os.path.isabs(path) and os.path.isabs(rest) and os.path.normpath(path) != os.path.normpath(rest)):
        return

    def emit() -> None:
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sender:
                sender.setblocking(False)
                while True:
                    try:
                        _supervisor_boundary(sender, path)
                    except (OSError, ValueError):
                        pass
                    time.sleep(1)
        except OSError:
            pass

    try:
        threading.Thread(target=emit, daemon=True, name="e4-supervisor").start()
    except (OSError, RuntimeError):
        pass


def main() -> None:
    argv = sys.argv[1:]
    if "--" in argv:
        sep = argv.index("--")
        own_argv, capture_args = argv[:sep], argv[sep + 1 :]
    else:
        own_argv, capture_args = argv, []

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--request-reload",
        type=int,
        default=None,
        metavar="PID",
        help="Verify target PID catches SIGHUP before sending SIGHUP (systemd ExecReload guard)",
    )
    parser.add_argument("--stream-name", help="Short stream slug: crypto, rwa, or bulk")
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--quarantine-dir", type=Path)
    parser.add_argument(
        "--perp-capture-bin",
        type=Path,
        default=Path("/opt/aleph-tx/current/bin/perp-capture"),
    )
    parser.add_argument(
        "--flywheel-script",
        type=Path,
        default=Path(os.path.abspath(__file__)).parent / "flywheel_sync.py",
    )
    parser.add_argument("--window-duration", default="36900s")
    parser.add_argument("--collector-region", choices=VALID_REGIONS, default="tokyo")
    parser.add_argument("--split-role", choices=VALID_ROLES, default="selection_dev")
    parser.add_argument("--remote-dir", default=os.environ.get("ALEPH_PUBLIC_BRONZE_REMOTE", ""))
    parser.add_argument("--evict-below-free-gib", type=float, default=16.0)
    parser.add_argument(
        "--min-start-free-gib",
        type=float,
        default=DEFAULT_MIN_START_FREE_GIB,
        help="Wait below this capture-user free-space floor before processing orphans or starting a window",
    )
    parser.add_argument("--max-windows", type=int, default=0)
    parser.add_argument("--stall-warn-secs", type=float, default=None)
    parser.add_argument("--max-intra-window-stall-secs", type=float, default=None)
    args = parser.parse_args(own_argv)

    if args.request_reload is not None:
        raise SystemExit(request_boundary_reload(args.request_reload))

    if not args.stream_name or args.output_dir is None or args.quarantine_dir is None:
        parser.error("--stream-name, --output-dir, and --quarantine-dir are required")
    if not capture_args:
        raise SystemExit("pass perp-capture arguments after `--`")

    notify_socket = os.environ.pop("NOTIFY_SOCKET", None)
    _start_boundary_clock()
    wd_period = watchdog_interval_seconds()
    os.environ.pop("WATCHDOG_PID", None)
    os.environ.pop("WATCHDOG_USEC", None)

    run_rolling_loop(
        stream_name=args.stream_name,
        output_dir=args.output_dir,
        quarantine_dir=args.quarantine_dir,
        perp_capture_bin=args.perp_capture_bin,
        flywheel_script=args.flywheel_script,
        capture_args=capture_args,
        window_duration=args.window_duration,
        collector_region=args.collector_region,
        split_role=args.split_role,
        remote_dir=args.remote_dir,
        evict_below_free_gib=args.evict_below_free_gib,
        min_start_free_gib=args.min_start_free_gib,
        max_windows=args.max_windows,
        stall_warn_secs=args.stall_warn_secs,
        max_intra_window_stall_secs=args.max_intra_window_stall_secs,
        watchdog_interval_secs=wd_period,
        notify_fn=lambda msg: sd_notify(msg, socket_path=notify_socket),
        script_path=Path(os.path.abspath(sys.argv[0])) if sys.argv else Path(os.path.abspath(__file__)),
    )


if __name__ == "__main__":
    main()
