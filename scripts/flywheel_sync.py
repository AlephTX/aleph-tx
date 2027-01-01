#!/usr/bin/env python3
"""Idle-priority Live-as-Data-Flywheel shipper and private telemetry backup.

Implements two strictly isolated background pipelines for cloud nodes (oasis-tokyo):
  1. Public Bronze Shipper (`ship-public`):
     - Discovers only closed/sealed `.ndjson.gz` / `.ndjson.zst` files (skipping
       `.partial`, `.tmp`, `.next`, symlinks, and private-indicating names).
     - Emits `.bronze_manifest.json` via `quant_lakehouse.seal_bronze_capture`.
     - Uploads under Linux idle scheduling (`chrt -i 0 nice -n 19 ionice -c 3`)
       with `rclone copyto --bwlimit 3M --drive-chunk-size 64M`.
     - Verifies remote byte length and SHA-256 before writing `.upload_receipt.json`
       and optionally evicts local files (`quant_lakehouse.evict_local_capture`).
  2. Private Telemetry Hot-Backup (`backup-private`):
     - Hard-blocks any destination path resembling public Bronze/Silver lakehouse
       trees (`10_bronze_raw`, `20_silver`, `public`, etc.).
     - Uses SQLite's online `Connection.backup()` API (`pages=256, sleep=0.005`)
       so `aleph-tx-monitor` WAL writes are never corrupted or stalled.
     - Compresses only completed `<session_id>.jsonl` files (containing a
       terminal `{"type":"stopped",...}` record) to `0600` `.jsonl.gz` archives.
"""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import gzip
import json
import os
import re
import selectors
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import zlib
from collections import deque
from datetime import datetime, timezone
from hashlib import sha256
from pathlib import Path
from typing import Callable

from quant_lakehouse import (
    PRIVATE_NAME,
    VALID_REGIONS,
    VALID_ROLES,
    digest_unchanged,
    evict_local_capture,
    reject_unsafe_path,
    seal_bronze_capture,
    verified_bronze_receipt_uri,
    write_immutable_json,
)

FORBIDDEN_PRIVATE_DEST_PATTERNS = re.compile(
    r"(?:^|/|:)(?:00_catalog|10_bronze_raw|20_silver_normalized|30_external_evidence|40_gold_experiments|public_bronze|public)(?:/|$)",
    re.IGNORECASE,
)
TOKYO_DRIVE_HANDOFF_CAPTURE = re.compile(
    r"tokyo-(crypto|rwa|bulk)-[0-9]{8}T[0-9]{6}Z-w([0-9]+)\.ndjson\.gz"
)
# Both rclone retry layers can reopen the entire file. The systemd timer owns
# a new attempt after this invocation reports the failure.
DRIVE_HANDOFF_RCLONE_FLAGS = (
    "--retries", "1", "--low-level-retries", "1", "--tpslimit", "2", "--tpslimit-burst", "1",
)
DRIVE_RATE_LIMIT = re.compile(r"\b(?:user[ _-]?)?rate[ _-]?limit[ _-]?exceeded\b|"
                              r"\b(?:HTTP(?: status)?|Error)\s+429\b|\b429 Too Many Requests\b", re.I)
DRIVE_BACKOFF_BASE_SECONDS = 900
DRIVE_BACKOFF_MAX_STEPS = 4
PROGRESS_WRITE_INTERVAL_SECONDS = 5
# A timer retry cannot proceed while the current invocation owns the shipper lock.
# Stop idle Drive transfers before archive_health's 900 s stall alarm. At
# 100 kB/s the absolute budget allows >10x the nominal 1M / 3M transfer time.
RCLONE_STALL_SECONDS = 600
RCLONE_MIN_BYTES_PER_SECOND = 100_000


class _PublicProgress:
    """Persist completed work for the current archive under its shipper lock."""

    def __init__(self, root: Path) -> None:
        self.path = root / ".flywheel_progress.json"
        self.record = {}
        self.last_write = float("-inf")
        self.worked = 0
        self.dirty = False
        self.write_error_logged = False
        try:
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
            with os.fdopen(os.open(self.path, flags), "rb") as stream:
                if stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
                    raw = stream.read(2049)
                    if len(raw) <= 2048:
                        prior = json.loads(raw)
                        if isinstance(prior, dict) and prior.get("schema_version") == 1:
                            self.record = prior
        except (OSError, ValueError):
            pass

    def start(
        self,
        capture: str | None,
        phase: str,
        *,
        artifact: str | None = None,
        bytes_total: int | None = None,
    ) -> None:
        now = int(time.time())
        prior = self.record
        started = prior.get("stage_started_at")
        progressed = prior.get("last_progress_at")
        bytes_done = prior.get("bytes_done")
        if not (
            phase != "idle"
            and (capture, phase, artifact, bytes_total)
            == tuple(prior.get(key) for key in ("capture", "phase", "artifact", "bytes_total"))
            and type(started) is int
            and type(progressed) is int
            and type(bytes_done) is int
            and 0 < started <= progressed <= now
            and bytes_done >= 0
            and (bytes_total is None or bytes_done <= bytes_total)
        ):
            started, progressed, bytes_done = now, now, 0
        self.worked = 0
        self.record = {
            "schema_version": 1,
            "pid": os.getpid(),
            "capture": capture,
            "phase": phase,
            "artifact": artifact,
            "stage_started_at": started,
            "last_progress_at": progressed,
            "bytes_done": bytes_done if phase != "idle" else None,
            "bytes_total": bytes_total,
        }
        self._write()

    def add(self, count: int) -> None:
        self.worked += count
        self.advance(self.worked)

    def advance(self, done: int) -> None:
        total = self.record["bytes_total"]
        done = min(done, total) if total is not None else done
        if done > self.record["bytes_done"]:
            self.record["bytes_done"] = done
            self.record["last_progress_at"] = int(time.time())
            self.dirty = True
        if self.dirty and time.monotonic() - self.last_write >= PROGRESS_WRITE_INTERVAL_SECONDS:
            self._write()

    def _write(self) -> None:
        self.last_write = time.monotonic()
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(
                mode="w", encoding="utf-8", prefix=".flywheel-progress-", dir=self.path.parent, delete=False,
            ) as handle:
                temporary = Path(handle.name)
                json.dump(self.record, handle, separators=(",", ":"))
                handle.write("\n")
            # This receipt contains only the validated public archive name and byte counts.
            temporary.chmod(0o644)
            os.replace(temporary, self.path)
            self.dirty = False
        except OSError as error:
            self.dirty = True
            if not self.write_error_logged:
                print(json.dumps({"event": "bronze_progress_write_failed", "errno": error.errno}),
                      file=sys.stderr, flush=True)
                self.write_error_logged = True
        finally:
            if temporary is not None:
                try:
                    temporary.unlink(missing_ok=True)
                except OSError:
                    pass


def _load_cached_seal_failure(seal_failed_path: Path, cap_path: Path) -> tuple[str, int] | None:
    if not seal_failed_path.exists():
        return None
    try:
        cached = json.loads(reject_unsafe_path(seal_failed_path).read_text(encoding="utf-8"))
        st = reject_unsafe_path(cap_path).stat()
    except (OSError, ValueError):
        return None
    if (
        isinstance(cached, dict)
        and cached.get("capture_bytes") == st.st_size
        and cached.get("capture_mtime_ns") == st.st_mtime_ns
    ):
        return str(cached.get("reason", "unknown")), st.st_size
    return None


def _write_seal_failed_sidecar(seal_failed_path: Path, cap_path: Path, error: BaseException) -> int:
    st = reject_unsafe_path(cap_path).stat()
    payload = {
        "event": "bronze_seal_failed",
        "capture": cap_path.name,
        "capture_bytes": st.st_size,
        "capture_mtime_ns": st.st_mtime_ns,
        "reason": type(error).__name__,
        "failed_at_utc": datetime.now(timezone.utc).isoformat(),
    }
    tmp_path = None
    try:
        fd, tmp_name = tempfile.mkstemp(prefix=f".{seal_failed_path.name}.", dir=cap_path.parent)
        tmp_path = Path(tmp_name)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(payload, handle, sort_keys=True)
            handle.write("\n")
        os.chmod(tmp_path, 0o600)
        os.replace(tmp_path, seal_failed_path)
    except OSError as cache_error:
        # The cache avoids rescans. A write failure must not block other archives.
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass
        print(json.dumps({"event": "bronze_seal_cache_write_failed", "capture": cap_path.name,
                          "errno": cache_error.errno}), file=sys.stderr, flush=True)
    return st.st_size


class DriveHandoffError(RuntimeError):
    """Carry a fixed error category without retaining remote stderr in diagnostics."""

    def __init__(self, operation: str, artifact: str, reason: str) -> None:
        super().__init__(reason)
        self.operation = operation
        self.artifact = artifact
        self.reason = reason


def _drive_artifact(name: str) -> str:
    if name.endswith(".drive-ready.json"):
        return "ready_marker"
    if name.endswith(".bronze_manifest.json"):
        return "manifest"
    return "archive"


def _rclone_timeout(size: int) -> float:
    return max(RCLONE_STALL_SECONDS, size / RCLONE_MIN_BYTES_PER_SECOND)


def _read_rclone_progress(pipe, progress: _PublicProgress, diagnostics: deque[str], deadline: float) -> float:
    """Bound both silence and total time, even when stderr ends without a newline."""
    pending = b""
    highest = 0
    idle = time.monotonic() + RCLONE_STALL_SECONDS
    with selectors.DefaultSelector() as selector:
        selector.register(pipe, selectors.EVENT_READ)
        while True:
            remaining = min(deadline, idle) - time.monotonic()
            if remaining <= 0 or not selector.select(remaining):
                if DRIVE_RATE_LIMIT.search(pending.decode(errors="replace")):
                    diagnostics.append("HTTP 429")
                raise TimeoutError
            # A readable pipe may contain only part of a line. A blocking readline
            # could otherwise prevent the timeout from firing.
            chunk = os.read(pipe.fileno(), 65536)
            lines = (pending + chunk).split(b"\n")
            pending = lines.pop()[-65536:] if chunk else b""
            for raw in lines:
                line = raw.decode(errors="replace")
                try:
                    row = json.loads(line)
                except ValueError:
                    row = None
                stats = row.get("stats") if isinstance(row, dict) else None
                if isinstance(stats, dict) and type(stats.get("bytes")) is int:
                    done = stats["bytes"]
                    if done > highest:
                        highest = done
                        idle = time.monotonic() + RCLONE_STALL_SECONDS
                    progress.advance(done)
                # A later stall or unrelated diagnostics must not erase a 429.
                if DRIVE_RATE_LIMIT.search(line):
                    diagnostics.clear()
                    diagnostics.append("HTTP 429")
                elif line and not isinstance(stats, dict) and (not diagnostics or diagnostics[0] != "HTTP 429"):
                    diagnostics.append(line[-4096:])
            if not chunk:
                return min(deadline, idle)


def _run_rclone_with_progress(
    cmd: list[str],
    progress: _PublicProgress,
    *,
    timeout: float | None = None,
) -> subprocess.CompletedProcess:
    """Consume rclone byte counters without keeping its remote-bearing stats output."""
    timeout = RCLONE_STALL_SECONDS if timeout is None else timeout
    deadline = time.monotonic() + timeout
    diagnostics: deque[str] = deque(maxlen=16)
    with tempfile.TemporaryFile(mode="w+t", encoding="utf-8") as stdout:
        if time.monotonic() >= deadline:
            raise subprocess.TimeoutExpired(cmd, timeout)
        with subprocess.Popen(cmd, stdout=stdout, stderr=subprocess.PIPE) as child:
            assert child.stderr is not None
            try:
                stop = _read_rclone_progress(child.stderr, progress, diagnostics, deadline)
                code = child.wait(timeout=max(0, stop - time.monotonic()))
                if time.monotonic() > stop:
                    raise TimeoutError
            except (TimeoutError, subprocess.TimeoutExpired):
                child.kill()
                # The caller still needs to classify any 429 seen before the stall.
                raise subprocess.TimeoutExpired(cmd, timeout, stderr="\n".join(diagnostics).encode()) from None
            except BaseException:
                child.kill()
                raise
        stdout.seek(0)
        result = subprocess.CompletedProcess(cmd, code, stdout.read(), "\n".join(diagnostics))
    result.check_returncode()
    return result


def _drive_rclone_runner(runner: Callable, progress: _PublicProgress | None = None) -> Callable:
    def run(cmd: list[str], **kwargs) -> subprocess.CompletedProcess:
        index = cmd.index("rclone") + 1
        operation = cmd[index]
        limited = [*cmd[:index + 1], *DRIVE_HANDOFF_RCLONE_FLAGS, *cmd[index + 1:]]
        try:
            if progress is not None and runner is subprocess.run and operation in {"copyto", "hashsum"}:
                stats_flags = ["--use-json-log", "--stats", "5s", "--stats-log-level", "NOTICE"]
                return _run_rclone_with_progress(
                    [*limited[: index + 1], *stats_flags, *limited[index + 1 :]],
                    progress,
                    timeout=kwargs["timeout"],
                )
            return runner(limited, **kwargs)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            artifact = _drive_artifact(cmd[-1])
            diagnostic = error.stderr or ""
            if isinstance(diagnostic, bytes):
                diagnostic = diagnostic.decode(errors="replace")
            if DRIVE_RATE_LIMIT.search(diagnostic):
                reason = "rate_limit"
            elif re.search(r"\b(?:storageQuotaExceeded|dailyLimitExceeded)\b", diagnostic, re.I):
                reason = "quota_exhausted"
            elif re.search(r"\b(?:invalid_grant|unauthorized_client|invalidCredentials)\b", diagnostic, re.I):
                reason = "authorization"
            elif isinstance(error, subprocess.TimeoutExpired):
                reason = "timeout"
            else:
                reason = "command_failed"
            raise DriveHandoffError(operation, artifact, reason) from None

    return run


def _read_drive_backoff(path: Path, destination: str) -> tuple[int, int]:
    try:
        state = json.loads(reject_unsafe_path(path).read_text(encoding="utf-8"))
    except FileNotFoundError:
        return 0, 0
    if (not isinstance(state, dict) or type(state.get("consecutive")) is not int
            or type(state.get("until")) is not int or not 1 <= state["consecutive"] <= DRIVE_BACKOFF_MAX_STEPS
            or state["until"] <= 0):
        raise ValueError("invalid Drive backoff checkpoint")
    return (state["consecutive"], state["until"]) if state.get("destination") == destination else (0, 0)


def _write_drive_backoff(path: Path, destination: str, consecutive: int, until: int) -> None:
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as handle:
        temporary = Path(handle.name)
        try:
            json.dump({"destination": destination, "consecutive": consecutive, "until": until}, handle)
            handle.flush()
            os.fsync(handle.fileno())
            os.replace(temporary, path)
        finally:
            temporary.unlink(missing_ok=True)


def build_idle_command(
    cmd: list[str],
    *,
    which: Callable[[str], str | None] = shutil.which,
) -> list[str]:
    """Prefix subprocess commands with Linux idle CPU & disk I/O schedulers when available."""
    prefix: list[str] = []
    if which("chrt") is not None:
        prefix.extend(["chrt", "-i", "0"])
    if which("nice") is not None:
        prefix.extend(["nice", "-n", "19"])
    if which("ionice") is not None:
        prefix.extend(["ionice", "-c", "3"])
    return [*prefix, *cmd]


def validate_private_destination(target: str) -> str:
    """Reject destinations that could leak private telemetry into public Lakehouse folders."""
    cleaned = target.strip()
    if not cleaned:
        raise ValueError("private destination must not be empty")
    if FORBIDDEN_PRIVATE_DEST_PATTERNS.search(cleaned):
        raise ValueError(
            f"refusing to route private telemetry into public Lakehouse path: {cleaned!r}"
        )
    return cleaned


def _infer_campaign_id(filename: str) -> str:
    stem = filename
    for suffix in (".ndjson.gz", ".ndjson.zst", ".ndjson", ".gz", ".zst"):
        if stem.endswith(suffix):
            stem = stem[: -len(suffix)]
            break
    # Strip `.segNNNN` suffix so all segments of one rolling run share campaign_id.
    stem = re.sub(r"\.seg[0-9]{4,}$", "", stem)
    return stem


def _discover_closed_public_captures(capture_dir: Path) -> list[Path]:
    resolved_dir = reject_unsafe_path(capture_dir, allow_directory=True)
    if not resolved_dir.is_dir():
        raise ValueError(f"capture_dir is not a directory: {capture_dir}")
    candidates: list[Path] = []

    def _scan_one_dir(folder: Path) -> None:
        for entry in sorted(folder.iterdir(), key=lambda p: p.name):
            name = entry.name
            if entry.is_symlink() or not entry.is_file():
                continue
            if (
                ".partial" in name
                or name.endswith((".tmp", ".next", ".json"))
                or PRIVATE_NAME.search(name)
            ):
                continue
            if name.endswith((".ndjson.gz", ".ndjson.zst", ".ndjson")):
                candidates.append(entry)

    _scan_one_dir(resolved_dir)
    for sub in sorted(resolved_dir.iterdir(), key=lambda p: p.name):
        if sub.is_symlink() or not sub.is_dir():
            continue
        if sub.name.lower().startswith("quarantine") or PRIVATE_NAME.search(sub.name):
            continue
        _scan_one_dir(sub)
    return candidates


def _previously_backed_eviction_order(
    captures: list[Path], *, now: float, min_age: float, receipt_for: Callable[[Path], Path]
) -> list[Path]:
    candidates = []
    for capture in captures:
        manifest = capture.with_name(f"{capture.name}.bronze_manifest.json")
        receipt = receipt_for(capture)
        if not manifest.is_file() or not receipt.is_file():
            continue
        try:
            modified = capture.stat().st_mtime
        except FileNotFoundError:
            continue
        if max(0.0, now - modified) >= min_age:
            candidates.append((modified, capture.name, capture))
    return [capture for _, _, capture in sorted(candidates)]


def _verify_remote_rclone_object(
    remote_object: str,
    *,
    expected_sha256: str,
    expected_bytes: int,
    download_bwlimit: str | None = None,
    which: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess] = subprocess.run,
) -> dict:
    stat_flags = ["--stat"] if download_bwlimit is not None else []
    ls_cmd = build_idle_command(["rclone", "lsjson", *stat_flags, "--", remote_object], which=which)
    ls_proc = runner(ls_cmd, capture_output=True, text=True, check=True, timeout=RCLONE_STALL_SECONDS)
    items = json.loads(ls_proc.stdout)
    if isinstance(items, dict):
        items = [items]
    if (
        not isinstance(items, list)
        or len(items) != 1
        or not isinstance(items[0], dict)
        or items[0].get("IsDir") is True
        or type(items[0].get("Size")) is not int
        or items[0]["Size"] != expected_bytes
    ):
        raise ValueError("remote object size or identity mismatch")

    download_flags = ["--download", "--bwlimit", download_bwlimit] if download_bwlimit is not None else []
    hash_cmd = build_idle_command(
        ["rclone", "hashsum", "SHA-256", *download_flags, "--", remote_object],
        which=which,
    )
    hash_proc = runner(hash_cmd, capture_output=True, text=True, check=True, timeout=_rclone_timeout(expected_bytes))
    # A single-object readback must never accept a directory listing or a
    # duplicate object merely because its first digest matches.
    hashes = [line.split()[0].lower() for line in hash_proc.stdout.splitlines() if line.strip()]
    if len(hashes) != 1 or not re.fullmatch(r"[0-9a-f]{64}", hashes[0]) or hashes[0] != expected_sha256.lower():
        raise ValueError("remote SHA-256 mismatch or ambiguous readback")
    remote_sha = hashes[0]
    return {
        "schema_version": 1,
        "remote_uri": f"rclone://{remote_object}",
        "sha256": remote_sha,
        "bytes": expected_bytes,
        "verified_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    }


def _matches_drive_handoff(
    proof: object,
    *,
    capture: Path,
    manifest: dict,
    manifest_digest: str,
    remote_base: str,
) -> bool:
    return (
        isinstance(proof, dict)
        and verified_bronze_receipt_uri(proof, manifest["capture_sha256"], manifest["capture_bytes"])
        == f"rclone://{remote_base}/{capture.name}"
        and proof.get("manifest_sha256") == manifest_digest
        and proof.get("capture") == capture.name
        and proof.get("verification") == "whole_download"
    )


def _adopt_previous_drive_receipt(
    capture: Path, manifest_path: Path, manifest: dict, completion: Path, remote_base: str
) -> None:
    # Older direct uploads recorded this proof after marker readback in the
    # generic receipt. A legacy upload receipt alone provides no marker proof.
    previous = capture.with_name(f"{capture.name}.upload_receipt.json")
    if completion.exists() or not previous.exists():
        return
    try:
        proof = json.loads(reject_unsafe_path(previous).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return
    manifest_digest, _ = digest_unchanged(manifest_path)
    if _matches_drive_handoff(
        proof, capture=capture, manifest=manifest, manifest_digest=manifest_digest, remote_base=remote_base
    ):
        write_immutable_json(completion, proof)


def _ship_drive_handoff(
    capture: Path,
    manifest_path: Path,
    manifest: dict,
    receipt_path: Path,
    remote_base: str,
    *,
    bwlimit: str,
    drive_chunk_size: str,
    which: Callable[[str], str | None],
    runner: Callable[..., subprocess.CompletedProcess],
    progress: _PublicProgress | None = None,
) -> None:
    """Publish a consumer-visible receipt before making the local file evictable."""
    runner = _drive_rclone_runner(runner, progress)

    def copy(local: Path, remote_name: str) -> None:
        size = local.stat().st_size
        if progress is not None:
            progress.start(capture.name, "upload", artifact=_drive_artifact(local.name), bytes_total=size)
        cmd = build_idle_command(
            ["rclone", "copyto", "--immutable", "--checksum", "--bwlimit", bwlimit,
             "--drive-chunk-size", drive_chunk_size, "--", str(local), remote_name],
            which=which,
        )
        runner(cmd, capture_output=True, text=True, check=True, timeout=_rclone_timeout(size))

    def readback(remote_name: str, digest: str, size: int) -> dict:
        if progress is not None:
            progress.start(capture.name, "readback", artifact=_drive_artifact(remote_name), bytes_total=size)
        return _verify_remote_rclone_object(
            remote_name, expected_sha256=digest, expected_bytes=size, download_bwlimit=bwlimit,
            which=which, runner=runner,
        )

    cap_target = f"{remote_base}/{capture.name}"
    manifest_target = f"{remote_base}/{manifest_path.name}"
    ready_name = f"{capture.name}.drive-ready.json"
    ready = capture.with_name(ready_name)
    manifest_digest, manifest_size = digest_unchanged(manifest_path)
    if not ready.exists():
        copy(capture, cap_target)
        copy(manifest_path, manifest_target)
        proof = readback(cap_target, manifest["capture_sha256"], manifest["capture_bytes"])
        readback(manifest_target, manifest_digest, manifest_size)
        write_immutable_json(ready, {
            **proof, "capture": capture.name, "manifest_sha256": manifest_digest, "verification": "whole_download",
        })
    else:
        # The previous pass could have stopped between verification and publication.
        readback(cap_target, manifest["capture_sha256"], manifest["capture_bytes"])
        readback(manifest_target, manifest_digest, manifest_size)
    proof = json.loads(reject_unsafe_path(ready).read_text(encoding="utf-8"))
    if not _matches_drive_handoff(
        proof, capture=capture, manifest=manifest, manifest_digest=manifest_digest, remote_base=remote_base
    ):
        raise ValueError("Drive handoff proof does not match the archive")
    ready_target = f"{remote_base}/{ready_name}"
    copy(ready, ready_target)
    ready_digest, ready_size = digest_unchanged(ready)
    readback(ready_target, ready_digest, ready_size)
    write_immutable_json(receipt_path, proof)


def _tokyo_drive_candidate(path: Path, root: Path) -> bool:
    match = TOKYO_DRIVE_HANDOFF_CAPTURE.fullmatch(path.name)
    return bool(match and int(match[2]) >= 44 and path.parent == root / match[1])


def _tracked_public_capture(path: Path, root: Path) -> bool:
    # The timer processes the whole public tree. A rolling lane can also seal under its own lock.
    return _tokyo_drive_candidate(path, root) or (
        path.parent == root and _tokyo_drive_candidate(path, root.parent)
    )


def ship_public_bronze(
    capture_dir: Path,
    *,
    remote_dir: str | None = None,
    collector_region: str,
    split_role: str,
    campaign_id: str | None = None,
    bwlimit: str = "3M",
    drive_chunk_size: str = "64M",
    drive_handoff: bool = False,
    evict_after_verify: bool = False,
    evict_below_free_gib: float | None = None,
    min_evict_age_secs: float = 0.0,
    now_epoch: float | None = None,
    disk_free_bytes_fn: Callable[[Path], int] = lambda p: shutil.disk_usage(p).free,
    which: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess] = subprocess.run,
) -> dict:
    """Seal, idle-upload, hash-verify, and optionally evict closed Bronze segments."""
    if collector_region not in VALID_REGIONS:
        raise ValueError(f"invalid collector_region: {collector_region!r}")
    if split_role not in VALID_ROLES:
        raise ValueError(f"invalid split_role: {split_role!r}")
    remote_base = (remote_dir or "").strip().rstrip("/")
    if remote_base and ":" not in remote_base:
        raise ValueError(f"remote_dir must be empty or an rclone remote path (e.g. gdrive:...), got {remote_dir!r}")
    if drive_handoff and (not remote_base or collector_region != "tokyo" or split_role != "selection_dev"):
        raise ValueError("Drive handoff requires a remote destination and the Tokyo development capture scope")

    resolved_root = reject_unsafe_path(capture_dir, allow_directory=True)
    sealed = []
    shipped = []
    evicted = []
    pending_backups: dict[Path, int] = {}
    upload_failures: set[Path] = set()
    seal_failures = 0
    eviction_failures: set[Path] = set()
    eviction_candidates: set[Path] = set()
    drive_deferred = 0
    drive_rate_limits = 0

    min_free_bytes = (
        int(evict_below_free_gib * (1 << 30))
        if (not evict_after_verify and evict_below_free_gib is not None and evict_below_free_gib > 0)
        else None
    )
    eager_evict = bool(remote_base) and evict_after_verify

    def eviction_time() -> float:
        return time.time() if now_epoch is None else now_epoch

    def under_pressure() -> bool:
        return min_free_bytes is not None and disk_free_bytes_fn(resolved_root) < min_free_bytes

    def receipt_for(cap_path: Path) -> Path:
        suffix = "drive-complete.json" if drive_handoff else "upload_receipt.json"
        return cap_path.with_name(f"{cap_path.name}.{suffix}")

    def reclaim(cap_path: Path) -> None:
        try:
            capture_progress = (
                progress if progress is not None and _tracked_public_capture(cap_path, resolved_root) else None
            )
            if capture_progress is not None:
                capture_progress.start(cap_path.name, "seal", artifact="archive", bytes_total=cap_path.stat().st_size)
            tombstone = evict_local_capture(
                cap_path,
                manifest_path=cap_path.with_name(f"{cap_path.name}.bronze_manifest.json"),
                remote_receipt_path=receipt_for(cap_path),
                progress=capture_progress.add if capture_progress is not None else None,
            )
        except FileNotFoundError:
            if cap_path.exists():
                eviction_failures.add(cap_path)
        except (OSError, ValueError, KeyError):
            # A conflicting receipt or tombstone belongs to this archive.
            # Other verified archives can still be reclaimed in this pass.
            eviction_failures.add(cap_path)
        else:
            evicted.append(tombstone["evicted_filename"])

    pending_bytes: list[int] = []
    available_bytes = 0
    retry_until = 0
    lock_root = (
        resolved_root.parent
        if resolved_root.name in ("bulk", "crypto", "rwa")
        and resolved_root.parent != resolved_root
        and not resolved_root.parent.is_symlink()
        else resolved_root
    )
    with contextlib.ExitStack() as stack:
        lock_fh = stack.enter_context((lock_root / ".flywheel_public.lock").open("a+", encoding="utf-8"))
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        progress = (
            _PublicProgress(resolved_root) if collector_region == "tokyo" and split_role == "selection_dev" else None
        )
        if progress is not None:
            stack.callback(progress.start, None, "idle")
        backoff_path = resolved_root / ".flywheel_drive_backoff.json"
        destination = sha256(remote_base.encode()).hexdigest()
        consecutive, retry_until = _read_drive_backoff(backoff_path, destination) if drive_handoff else (0, 0)
        captures = deque(
            path for path in _discover_closed_public_captures(resolved_root)
            if not drive_handoff or _tokyo_drive_candidate(path, resolved_root)
        )
        while captures:
            priority_capture = None
            if under_pressure():
                # A long scan can cross the disk threshold during this pass.
                # Recheck before starting another scan and release the oldest
                # verified archives first, including those already processed.
                priority = _previously_backed_eviction_order(
                    [path for path in (*captures, *eviction_candidates) if path not in eviction_failures],
                    now=eviction_time(),
                    min_age=min_evict_age_secs,
                    receipt_for=receipt_for,
                )
                for backed in priority:
                    if not under_pressure():
                        break
                    if backed not in eviction_candidates:
                        priority_capture = backed
                        break
                    eviction_candidates.remove(backed)
                    reclaim(backed)

            if priority_capture is None:
                cap_path = captures.popleft()
            else:
                cap_path = priority_capture
                captures.remove(cap_path)
            capture_progress = (
                progress if progress is not None and _tracked_public_capture(cap_path, resolved_root) else None
            )
            cid = campaign_id or _infer_campaign_id(cap_path.name)
            manifest_path = cap_path.with_name(f"{cap_path.name}.bronze_manifest.json")
            receipt_path = receipt_for(cap_path)
            seal_failed_path = cap_path.with_name(f"{cap_path.name}.seal_failed.json")

            try:
                already_sealed = manifest_path.exists()
                if already_sealed:
                    manifest = json.loads(reject_unsafe_path(manifest_path).read_text(encoding="utf-8"))
                else:
                    if drive_handoff:
                        cached = _load_cached_seal_failure(seal_failed_path, cap_path)
                        if cached is not None:
                            cached_reason, cached_bytes = cached
                            pending_backups[cap_path] = cached_bytes
                            seal_failures += 1
                            print(json.dumps({"event": "bronze_seal_failed_cached", "capture": cap_path.name,
                                              "reason": cached_reason}), file=sys.stderr, flush=True)
                            continue
                    try:
                        if capture_progress is not None:
                            capture_progress.start(cap_path.name, "seal")
                        manifest = seal_bronze_capture(
                            cap_path,
                            campaign_id=cid,
                            collector_region=collector_region,
                            split_role=split_role,
                            manifest_out=manifest_path,
                            progress=capture_progress.add if capture_progress is not None else None,
                        )
                    except FileExistsError:
                        already_sealed = True
                        manifest = json.loads(reject_unsafe_path(manifest_path).read_text(encoding="utf-8"))
                    except (ValueError, EOFError, gzip.BadGzipFile, zlib.error) as error:
                        if not drive_handoff:
                            raise
                        # A failed seal has no authority to publish or evict this archive.
                        # Keep it available for diagnosis and allow the next archive to ship.
                        pending_backups[cap_path] = _write_seal_failed_sidecar(seal_failed_path, cap_path, error)
                        seal_failures += 1
                        print(json.dumps({"event": "bronze_seal_failed", "capture": cap_path.name,
                                          "reason": type(error).__name__}), file=sys.stderr, flush=True)
                        continue
                if drive_handoff and (
                    not isinstance(manifest, dict)
                    or manifest.get("artifact_kind") != "bronze_public_capture"
                    or manifest.get("collector_region") != "tokyo"
                    or manifest.get("split_role") != "selection_dev"
                    or manifest.get("campaign_id") != cid
                ):
                    continue
                if drive_handoff:
                    _adopt_previous_drive_receipt(cap_path, manifest_path, manifest, receipt_path, remote_base)
                will_upload = bool(remote_base) and not receipt_path.exists()
                defer_this_upload = drive_handoff and will_upload and eviction_time() < retry_until
                if already_sealed:
                    if cap_path.stat().st_size != manifest.get("capture_bytes"):
                        raise ValueError(f"sealed capture mutated on disk: {cap_path}")
                    if will_upload and not defer_this_upload:
                        if capture_progress is not None:
                            capture_progress.start(cap_path.name, "seal", bytes_total=manifest["capture_bytes"])
                        cur_sha, cur_bytes = digest_unchanged(
                            cap_path, progress=capture_progress.add if capture_progress is not None else None,
                        )
                        if cur_sha != manifest.get("capture_sha256") or cur_bytes != manifest.get("capture_bytes"):
                            raise ValueError(f"sealed capture mutated on disk: {cap_path}")
            except FileNotFoundError:
                if not cap_path.exists():
                    continue
                raise
            except (OSError, ValueError, KeyError, TypeError) as error:
                if not drive_handoff:
                    raise
                upload_failures.add(cap_path)
                try:
                    pending_backups[cap_path] = cap_path.stat().st_size
                except OSError:
                    pass
                print(json.dumps({"event": "drive_handoff_failed", "capture": cap_path.name,
                                  "reason": type(error).__name__}), file=sys.stderr, flush=True)
                continue

            sealed.append(cap_path.name)
            if remote_base:
                rel_subdir = (
                    cap_path.parent.relative_to(resolved_root).as_posix()
                    if cap_path.parent != resolved_root
                    else ""
                )
                remote_folder = f"{remote_base}/{rel_subdir}" if rel_subdir and not drive_handoff else remote_base
                remote_cap = f"{remote_folder}/{cap_path.name}"
                remote_manifest = f"{remote_folder}/{manifest_path.name}"

                if will_upload and not receipt_path.exists() and drive_handoff:
                    if defer_this_upload:
                        drive_deferred += 1
                        pending_backups[cap_path] = manifest["capture_bytes"]
                        continue
                    try:
                        _ship_drive_handoff(
                            cap_path, manifest_path, manifest, receipt_path, remote_base,
                            bwlimit=bwlimit, drive_chunk_size=drive_chunk_size, which=which, runner=runner,
                            progress=capture_progress,
                        )
                    except DriveHandoffError as error:
                        if error.reason == "rate_limit":
                            drive_rate_limits += 1
                            consecutive = min(consecutive + 1, DRIVE_BACKOFF_MAX_STEPS)
                            retry_until = int(eviction_time()) + DRIVE_BACKOFF_BASE_SECONDS * 2 ** (consecutive - 1)
                            _write_drive_backoff(backoff_path, destination, consecutive, retry_until)
                        print(json.dumps({"event": "drive_handoff_failed", "capture": cap_path.name,
                                          "operation": error.operation, "artifact": error.artifact,
                                          "reason": error.reason,
                                          "retry_not_before": retry_until or None}), file=sys.stderr, flush=True)
                        upload_failures.add(cap_path)
                        pending_backups[cap_path] = manifest["capture_bytes"]
                        continue
                    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
                        print(json.dumps({"event": "drive_handoff_failed", "capture": cap_path.name,
                                          "reason": type(error).__name__}), file=sys.stderr, flush=True)
                        upload_failures.add(cap_path)
                        pending_backups[cap_path] = int(manifest.get("capture_bytes") or 0)
                        continue
                    if consecutive:
                        backoff_path.unlink(missing_ok=True)
                        consecutive, retry_until = 0, 0
                elif will_upload and not receipt_path.exists():
                    # Do not swallow uploader binary FileNotFoundError (e.g. missing rclone).
                    for local_src, remote_dst in ((cap_path, remote_cap), (manifest_path, remote_manifest)):
                        copy_cmd = build_idle_command(
                            [
                                "rclone",
                                "copyto",
                                "--bwlimit",
                                bwlimit,
                                "--drive-chunk-size",
                                drive_chunk_size,
                                "--",
                                str(local_src),
                                remote_dst,
                            ],
                            which=which,
                        )
                        runner(
                            copy_cmd,
                            capture_output=True,
                            text=True,
                            check=True,
                            timeout=_rclone_timeout(local_src.stat().st_size),
                        )

                    receipt = _verify_remote_rclone_object(
                        remote_cap,
                        expected_sha256=manifest["capture_sha256"],
                        expected_bytes=manifest["capture_bytes"],
                        which=which,
                        runner=runner,
                    )
                    try:
                        write_immutable_json(receipt_path, receipt)
                    except FileExistsError:
                        pass

                # A Mac Drive receipt or an earlier rclone directory can attest to
                # the archived bytes without identifying today's configured path.
                try:
                    stored = json.loads(reject_unsafe_path(receipt_path).read_text(encoding="utf-8"))
                    uri = verified_bronze_receipt_uri(stored, manifest["capture_sha256"], manifest["capture_bytes"])
                    if uri is None:
                        raise ValueError(f"upload receipt does not verify the sealed capture: {cap_path.name}")
                    if drive_handoff:
                        manifest_digest, _ = digest_unchanged(manifest_path)
                        if not _matches_drive_handoff(
                            stored, capture=cap_path, manifest=manifest, manifest_digest=manifest_digest,
                            remote_base=remote_base,
                        ):
                            raise ValueError(f"Drive completion does not verify the sealed capture: {cap_path.name}")
                        legacy = cap_path.with_name(f"{cap_path.name}.upload_receipt.json")
                        try:
                            write_immutable_json(legacy, stored)
                        except FileExistsError:
                            pass
                except (OSError, ValueError, KeyError, TypeError) as error:
                    if not drive_handoff:
                        raise
                    upload_failures.add(cap_path)
                    pending_backups[cap_path] = int(manifest.get("capture_bytes") or 0)
                    print(json.dumps({"event": "drive_handoff_failed", "capture": cap_path.name,
                                      "reason": type(error).__name__}), file=sys.stderr, flush=True)
                    continue
                matches_destination = uri == f"rclone://{remote_cap}"
                shipped.append(
                    {
                        "capture": cap_path.name,
                        "campaign_id": manifest["campaign_id"],
                        "sha256": manifest["capture_sha256"],
                        "bytes": manifest["capture_bytes"],
                        "remote_uri": uri if matches_destination else None,
                        "configured_uri_matches_receipt": matches_destination,
                    }
                )

            if not receipt_path.exists():
                pending_backups[cap_path] = manifest["capture_bytes"]
                continue
            if not (eager_evict or min_free_bytes is not None):
                continue
            # A verified capture can reach its minimum age while a later
            # archive is being scanned under the same lock.
            eviction_candidates.add(cap_path)
            if not eager_evict and (priority_capture is None or not under_pressure()):
                continue
            try:
                age_secs = max(0.0, eviction_time() - cap_path.stat().st_mtime)
                if age_secs >= min_evict_age_secs:
                    reclaim(cap_path)
                    eviction_candidates.remove(cap_path)
            except FileNotFoundError:
                if not cap_path.exists():
                    continue
                raise
            except (OSError, ValueError, KeyError, TypeError) as error:
                if not drive_handoff:
                    raise
                upload_failures.add(cap_path)
                try:
                    pending_backups[cap_path] = cap_path.stat().st_size
                except OSError:
                    pass
                print(json.dumps({"event": "drive_handoff_failed", "capture": cap_path.name,
                                  "reason": type(error).__name__}), file=sys.stderr, flush=True)
                continue

        if eviction_candidates and under_pressure():
            for cap_path in _previously_backed_eviction_order(
                [path for path in eviction_candidates if path not in eviction_failures],
                now=eviction_time(),
                min_age=min_evict_age_secs,
                receipt_for=receipt_for,
            ):
                if not under_pressure():
                    break
                reclaim(cap_path)

        # Receipts can arrive from the independent archive job while this pass runs.
        pending_bytes = [
            size for path, size in pending_backups.items()
            if path.exists() and not receipt_for(path).exists()
        ]
        available_bytes = disk_free_bytes_fn(resolved_root)

    result = {
        "schema_version": 1,
        "sealed_count": len(sealed),
        "shipped_count": len(shipped),
        "evicted_count": len(evicted),
        "pending_backup_count": len(pending_bytes),
        "pending_backup_bytes": sum(pending_bytes),
        "eviction_failure_count": len(eviction_failures),
        "upload_failure_count": len(upload_failures) + seal_failures,
        "available_bytes": available_bytes,
        "disk_below_eviction_threshold": min_free_bytes is not None and available_bytes < min_free_bytes,
        "shipped": shipped,
        "evicted": evicted,
    }
    if drive_handoff:
        result.update(seal_failure_count=seal_failures,
                      drive_rate_limit_count=drive_rate_limits, drive_deferred_count=drive_deferred,
                      drive_retry_not_before=retry_until or None)
    return result


def _session_jsonl_is_completed(jsonl_path: Path) -> bool:
    """Only completed sessions with a terminal `stopped` record are archived."""
    if jsonl_path.is_symlink() or not jsonl_path.is_file():
        return False
    try:
        with jsonl_path.open("rb") as handle:
            handle.seek(0, os.SEEK_END)
            size = handle.tell()
            if size == 0:
                return False
            read_from = max(0, size - 65_536)
            handle.seek(read_from)
            tail = handle.read()
    except OSError:
        return False
    if not tail.endswith(b"\n"):
        return False
    lines = [ln for ln in tail.splitlines() if ln.strip()]
    if not lines:
        return False
    try:
        last_obj = json.loads(lines[-1].decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return False
    return isinstance(last_obj, dict) and last_obj.get("type") == "stopped"


def _write_gzip_0600(src_path: Path, dst_gz: Path) -> tuple[str, int]:
    old_umask = os.umask(0o077)
    tmp_path = dst_gz.with_name(f".{dst_gz.name}.tmp.{os.getpid()}")
    try:
        with src_path.open("rb") as reader, tmp_path.open("xb") as raw_out:
            with gzip.GzipFile(filename="", fileobj=raw_out, mode="wb", mtime=0, compresslevel=6) as gz:
                while chunk := reader.read(256 * 1024):
                    gz.write(chunk)
            raw_out.flush()
            os.fsync(raw_out.fileno())
        os.replace(tmp_path, dst_gz)
    finally:
        if tmp_path.exists():
            tmp_path.unlink()
        os.umask(old_umask)
    hasher = sha256()
    with dst_gz.open("rb") as check_in:
        while chunk := check_in.read(256 * 1024):
            hasher.update(chunk)
    return hasher.hexdigest(), dst_gz.stat().st_size


def atomic_sqlite_backup(db_path: Path, staging_dir: Path, *, snapshot_tag: str) -> dict:
    """Create a WAL-consistent online SQLite backup compressed with 0600 permissions."""
    if db_path.is_symlink() or not db_path.is_file():
        raise ValueError(f"SQLite telemetry DB not found or symlink: {db_path}")
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,80}", snapshot_tag):
        raise ValueError(f"invalid snapshot_tag: {snapshot_tag!r}")

    old_umask = os.umask(0o077)
    staging_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    raw_backup = staging_dir / f".telemetry-{snapshot_tag}.sqlite3.tmp.{os.getpid()}"
    final_gz = staging_dir / f"telemetry-{snapshot_tag}.sqlite3.gz"
    try:
        if raw_backup.exists():
            raw_backup.unlink()
        src_uri = f"file:{db_path.resolve()}?mode=ro"
        with sqlite3.connect(src_uri, uri=True, timeout=10.0) as src_conn:
            src_conn.execute("VACUUM INTO ?", (str(raw_backup),))
        with sqlite3.connect(f"file:{raw_backup}?mode=ro", uri=True, timeout=10.0) as check_conn:
            integrity = check_conn.execute("PRAGMA integrity_check").fetchone()
            if not integrity or integrity[0] != "ok":
                raise ValueError(f"SQLite backup integrity_check failed: {integrity}")
        gz_sha, gz_bytes = _write_gzip_0600(raw_backup, final_gz)
    finally:
        if raw_backup.exists():
            raw_backup.unlink()
        os.umask(old_umask)

    return {
        "filename": final_gz.name,
        "path": str(final_gz),
        "sha256": gz_sha,
        "bytes": gz_bytes,
    }


def backup_private_telemetry(
    *,
    db_path: Path,
    telemetry_dir: Path,
    staging_dir: Path,
    private_remote: str | None = None,
    snapshot_tag: str | None = None,
    bwlimit: str = "1M",
    which: Callable[[str], str | None] = shutil.which,
    runner: Callable[..., subprocess.CompletedProcess] = subprocess.run,
) -> dict:
    """Snapshot SQLite + completed session JSONLs into an isolated private store."""
    validate_private_destination(str(staging_dir))
    if private_remote is not None:
        validate_private_destination(private_remote)
        if ":" not in private_remote:
            raise ValueError("private_remote must be an rclone remote (preferably rclone crypt:)")

    tag = snapshot_tag or datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    old_umask = os.umask(0o077)
    try:
        staging_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        os.chmod(staging_dir, 0o700)
    finally:
        os.umask(old_umask)

    db_meta = atomic_sqlite_backup(db_path, staging_dir, snapshot_tag=tag)
    sessions_stage = staging_dir / "sessions"
    old_umask = os.umask(0o077)
    try:
        sessions_stage.mkdir(parents=True, exist_ok=True, mode=0o700)
    finally:
        os.umask(old_umask)

    archived_sessions = []
    if telemetry_dir.is_dir() and not telemetry_dir.is_symlink():
        for entry in sorted(telemetry_dir.glob("*.jsonl")):
            if not _session_jsonl_is_completed(entry):
                continue
            out_gz = sessions_stage / f"{entry.name}.gz"
            if not out_gz.exists():
                gz_sha, gz_bytes = _write_gzip_0600(entry, out_gz)
            else:
                gz_sha, gz_bytes = digest_unchanged(out_gz)
            archived_sessions.append(
                {"filename": out_gz.name, "sha256": gz_sha, "bytes": gz_bytes}
            )

    uploaded = []
    if private_remote is not None:
        remote_base = private_remote.rstrip("/")
        targets = [(Path(db_meta["path"]), f"{remote_base}/sqlite/{db_meta['filename']}")]
        for sess in archived_sessions:
            targets.append(
                (sessions_stage / sess["filename"], f"{remote_base}/sessions/{sess['filename']}")
            )
        for local_file, remote_dst in targets:
            cmd = build_idle_command(
                ["rclone", "copyto", "--bwlimit", bwlimit, "--", str(local_file), remote_dst],
                which=which,
            )
            runner(cmd, capture_output=True, text=True, check=True, timeout=_rclone_timeout(local_file.stat().st_size))
            uploaded.append(remote_dst)

    return {
        "schema_version": 1,
        "snapshot_tag": tag,
        "sqlite_backup": {
            "filename": db_meta["filename"],
            "sha256": db_meta["sha256"],
            "bytes": db_meta["bytes"],
        },
        "completed_sessions": archived_sessions,
        "uploaded_targets": uploaded,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_pub = sub.add_parser("ship-public", help="Seal, idle-upload, verify, and optionally evict Bronze captures")
    p_pub.add_argument("--capture-dir", type=Path, required=True)
    p_pub.add_argument(
        "--remote-dir",
        default="",
        help="Optional rclone remote dir, e.g. gdrive:AlephTX-Quant-Lakehouse/10_bronze_raw/tokyo_selection_dev",
    )
    p_pub.add_argument("--collector-region", choices=VALID_REGIONS, default="tokyo")
    p_pub.add_argument("--split-role", choices=VALID_ROLES, default="selection_dev")
    p_pub.add_argument("--campaign-id", default=None)
    p_pub.add_argument("--bwlimit", default="3M")
    p_pub.add_argument("--drive-chunk-size", default="64M")
    p_pub.add_argument("--drive-handoff", action="store_true",
                       help="Upload sealed Tokyo development windows from W44 and publish a Drive readiness marker")
    p_pub.add_argument("--evict-after-verify", action="store_true")
    p_pub.add_argument(
        "--evict-below-free-gib",
        type=float,
        default=None,
        help="Evict oldest Drive-verified slices only when free disk drops below N GiB",
    )
    p_pub.add_argument("--min-evict-age-secs", type=float, default=300.0)

    p_priv = sub.add_parser("backup-private", help="Hot-backup SQLite telemetry and completed session JSONLs")
    p_priv.add_argument("--db-path", type=Path, default=Path("/var/lib/aleph-tx-monitor/telemetry.sqlite3"))
    p_priv.add_argument("--telemetry-dir", type=Path, default=Path("/var/lib/aleph-tx-telemetry"))
    p_priv.add_argument("--staging-dir", type=Path, required=True)
    p_priv.add_argument(
        "--private-remote",
        default=None,
        help="Optional encrypted rclone remote, e.g. gdrive-crypt:private_telemetry/tokyo",
    )
    p_priv.add_argument("--snapshot-tag", default=None)
    p_priv.add_argument("--bwlimit", default="1M")

    args = parser.parse_args()
    if args.command == "ship-public":
        res = ship_public_bronze(
            args.capture_dir,
            remote_dir=args.remote_dir,
            collector_region=args.collector_region,
            split_role=args.split_role,
            campaign_id=args.campaign_id,
            bwlimit=args.bwlimit,
            drive_chunk_size=args.drive_chunk_size,
            drive_handoff=args.drive_handoff,
            evict_after_verify=args.evict_after_verify,
            evict_below_free_gib=args.evict_below_free_gib,
            min_evict_age_secs=args.min_evict_age_secs,
        )
    else:
        res = backup_private_telemetry(
            db_path=args.db_path,
            telemetry_dir=args.telemetry_dir,
            staging_dir=args.staging_dir,
            private_remote=args.private_remote,
            snapshot_tag=args.snapshot_tag,
            bwlimit=args.bwlimit,
        )
    print(json.dumps(res, sort_keys=True, separators=(",", ":")))


if __name__ == "__main__":
    main()
