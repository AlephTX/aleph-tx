"""Read bounded progress receipts for the Tokyo public archive queue."""

import json
import math
import os
import re
import stat
from typing import TypeGuard

PROGRESS_FILE = ".flywheel_progress.json"
LANES = ("bulk", "crypto", "rwa")
PHASES = {"seal": "封存", "upload": "上传", "readback": "整档回读"}
ARTIFACTS = {"archive": "归档", "manifest": "清单", "ready_marker": "就绪标记"}
ARCHIVE = re.compile(r"tokyo-(bulk|crypto|rwa)-[0-9]{8}T[0-9]{6}Z-w([0-9]{2,6})\.ndjson\.gz")
SHA256 = re.compile(r"[0-9a-f]{64}")
STALL_SECONDS = 900
# The 15-minute timer allows two minutes of randomization plus systemd's accuracy window.
QUEUE_STALL_SECONDS = 1_200
QUARANTINE_WARN_GIB = 15.0
MAX_RECEIPT_BYTES = 4096


def _read_receipt(path):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(path, flags), "rb") as source:
        if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
            raise ValueError("progress receipt must be a regular file")
        raw = source.read(MAX_RECEIPT_BYTES + 1)
    if len(raw) > MAX_RECEIPT_BYTES:
        raise ValueError("oversized progress receipt")
    return json.loads(raw)


def _timestamp(value: object) -> TypeGuard[int | float]:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and 0 < value < 1e12 and math.isfinite(value)


def _active_record(row, scope, now):
    if not isinstance(row, dict) or type(row.get("schema_version")) is not int or row["schema_version"] != 1:
        raise ValueError("unknown progress schema")
    started, last = row.get("stage_started_at"), row.get("last_progress_at")
    if not (_timestamp(started) and _timestamp(last) and started <= last <= now + 5):
        raise ValueError("invalid progress clock")
    phase = row.get("phase")
    if phase == "idle" and row.get("capture") is None:
        return None
    capture = row.get("capture")
    match = ARCHIVE.fullmatch(capture) if isinstance(capture, str) else None
    artifact = row.get("artifact")
    size_fields = {key: row.get(key) for key in ("bytes_done", "bytes_total")}
    if (not isinstance(phase, str) or phase not in PHASES or not match or int(match[2]) < 44
        or scope not in ("root", match[1]) or (artifact is not None and artifact not in ARTIFACTS)
        or any(v is not None and (type(v) is not int or v < 0) for v in size_fields.values())):
        raise ValueError("invalid archive progress")
    return {
        "scope": scope,
        "lane": match[1],
        "capture": capture,
        "phase": phase,
        "artifact": artifact,
        "stage_started_at": started,
        "last_progress_at": last,
        **size_fields,
    }


def _drive_complete(path, archive_stat):
    try:
        receipt = _read_receipt(path.with_name(path.name + ".drive-complete.json"))
    except (FileNotFoundError, ValueError):
        return False
    return (
        isinstance(receipt, dict) and receipt.get("schema_version") == 1 and receipt.get("capture") == path.name
        and receipt.get("verification") == "whole_download" and receipt.get("bytes") == archive_stat.st_size
        and all(isinstance(receipt.get(key), str) and SHA256.fullmatch(receipt[key])
                for key in ("sha256", "manifest_sha256"))
    )


def _rejected_seal_reason(path, archive_stat):
    """Return the cached failure reason for an unchanged rejected capture, or None."""
    try:
        rejected = _read_receipt(path.with_name(path.name + ".seal_failed.json"))
    except (FileNotFoundError, ValueError):
        return None
    if (isinstance(rejected, dict) and rejected.get("capture") == path.name
            and rejected.get("capture_bytes") == archive_stat.st_size
            and rejected.get("capture_mtime_ns") == archive_stat.st_mtime_ns):
        return str(rejected.get("reason") or "unknown")
    return None


def _pending_queue(root):
    count = 0
    oldest = None
    rejected = []
    unavailable = []
    for lane in LANES:
        directory = root / lane
        try:
            if root.is_symlink() or directory.is_symlink():
                raise ValueError("public archive directory must not be a symlink")
            with os.scandir(directory) as entries:
                for entry in entries:
                    match = ARCHIVE.fullmatch(entry.name)
                    if not match or match[1] != lane or int(match[2]) < 44:
                        continue
                    try:
                        archive_stat = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:  # Another archive worker reclaimed this file.
                        continue
                    if not stat.S_ISREG(archive_stat.st_mode):
                        continue
                    path = directory / entry.name
                    if _drive_complete(path, archive_stat):
                        continue
                    reason = _rejected_seal_reason(path, archive_stat)
                    if reason is not None:
                        rejected.append({
                            "lane": lane,
                            "capture": entry.name,
                            "bytes": archive_stat.st_size,
                            "reason": reason,
                        })
                        continue
                    count += 1
                    key = archive_stat.st_mtime, entry.name
                    if oldest is None or key < oldest:
                        oldest = key
        except (OSError, ValueError):
            unavailable.append(lane)
    rejected.sort(key=lambda item: (item["lane"], item["capture"]))
    return {
        "pending_count": count,
        "oldest": {"capture": oldest[1], "closed_at": oldest[0]} if oldest is not None else None,
        "rejected_count": len(rejected),
        "rejected_bytes": sum(item["bytes"] for item in rejected),
        "rejected": rejected,
        "unavailable": unavailable,
    }


def _quarantine_summary(root):
    directory = root / "quarantine"
    try:
        root_stat = os.lstat(root)
        if not stat.S_ISDIR(root_stat.st_mode) or directory.is_symlink():
            raise ValueError("quarantine directory must not be a symlink")
        file_count = 0
        total_bytes = 0
        try:
            with os.scandir(directory) as entries:
                for entry in entries:
                    try:
                        entry_stat = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:  # Reclaimed concurrently during inspection.
                        continue
                    if not stat.S_ISREG(entry_stat.st_mode):
                        continue
                    file_count += 1
                    total_bytes += entry_stat.st_size
        except FileNotFoundError:
            return {"file_count": 0, "total_bytes": 0, "unavailable": False}
    except (OSError, ValueError):
        return {"file_count": 0, "total_bytes": 0, "unavailable": True}
    return {"file_count": file_count, "total_bytes": total_bytes, "unavailable": False}


def archive_progress(root, now):
    """Project the latest observable work for each archive across the two entry points."""
    active = {}
    unavailable = []
    for scope in ("root", *LANES):
        directory = root if scope == "root" else root / scope
        try:
            if not stat.S_ISDIR(os.lstat(root).st_mode) or not stat.S_ISDIR(os.lstat(directory).st_mode):
                raise ValueError("public archive directory must be a real directory")
            try:
                raw_receipt = _read_receipt(directory / PROGRESS_FILE)
            except FileNotFoundError:
                continue
            record = _active_record(raw_receipt, scope, now)
            if record is None:
                continue
            name = record["capture"]
            raw = root / record["lane"] / name
            if raw.parent.is_symlink():
                raise ValueError("public archive directory must not be a symlink")
            try:
                archive_stat = raw.lstat()
            except FileNotFoundError:
                continue
            if not stat.S_ISREG(archive_stat.st_mode):
                continue
        except (OSError, ValueError, TypeError):
            unavailable.append(scope)
            continue
        # Verified backup ends normal shipping. Reclaim can still hash the local archive.
        reclaiming = record["phase"] == "seal" and record["artifact"] == "archive"
        if not reclaiming:
            try:
                if _drive_complete(raw, archive_stat):
                    continue
            except OSError:
                pass  # An unreadable completion receipt cannot override active progress.
        prior = active.get(name)
        if prior is None or (record["last_progress_at"], record["stage_started_at"]) > (
            prior["last_progress_at"], prior["stage_started_at"]
        ):
            active[name] = record
    return {
        "active": list(active.values()),
        "unavailable": unavailable,
        "queue": _pending_queue(root),
        "quarantine": _quarantine_summary(root),
    }


def stalled_archive_alerts(progress, now, *, backoff_active=False):
    if not isinstance(progress.get("active"), list) or not isinstance(progress.get("unavailable"), list):
        return [], [
            "flywheel_stalled_",
            "flywheel_queue_unassigned",
            "flywheel_seal_failed",
            "capture_quarantine_large",
        ]
    alerts = []
    active = progress["active"]
    for record in active:
        silent = max(0, int(now - record["last_progress_at"]))
        if silent < STALL_SECONDS:
            continue
        phase, capture, scope = (record[k] for k in ("phase", "capture", "scope"))
        artifact = ARTIFACTS.get(record["artifact"])
        label = PHASES[phase] + (f"（{artifact}）" if artifact else "")
        alerts.append({
            "key": f"flywheel_stalled_{scope}_{phase}_{capture}",
            "severity": "warning",
            "message": f"东京 {capture} 的{label}已 {silent // 60} 分钟无进展",
        })
    held = [f"flywheel_stalled_{scope}_" for scope in progress["unavailable"]]
    queue = progress.get("queue")
    if not active and not backoff_active:
        oldest = queue.get("oldest") if isinstance(queue, dict) else None
        closed_at = oldest.get("closed_at") if isinstance(oldest, dict) else None
        if isinstance(oldest, dict) and _timestamp(closed_at) and now - closed_at >= QUEUE_STALL_SECONDS:
            alerts.append({
                "key": "flywheel_queue_unassigned",
                "severity": "warning",
                "message": f"东京归档队列最老待办 {oldest['capture']} 已等待至少 20 分钟，当前无阶段进度记录",
            })
        elif not isinstance(queue, dict) or queue.get("unavailable"):
            held.append("flywheel_queue_unassigned")
    rejected_count = queue.get("rejected_count") if isinstance(queue, dict) else None
    if isinstance(queue, dict) and type(rejected_count) is int and rejected_count > 0:
        rejected_bytes = queue.get("rejected_bytes")
        total_bytes = rejected_bytes if type(rejected_bytes) is int and rejected_bytes >= 0 else 0
        raw_items = queue.get("rejected")
        items = raw_items if isinstance(raw_items, list) else []
        labels = [
            f"{item['capture']}({item.get('reason') or 'unknown'})"
            for item in items[:3]
            if isinstance(item, dict) and isinstance(item.get("capture"), str)
        ]
        suffix = f"：{', '.join(labels)}{' 等' if len(items) > 3 else ''}" if labels else ""
        alerts.append({
            "key": "flywheel_seal_failed",
            "severity": "warning",
            "message": (
                f"东京归档封存失败 {rejected_count} 份"
                f"（占 {total_bytes / (1 << 30):.2f} GiB{suffix}），已跳过上传等待人工排查"
            ),
        })
    elif not isinstance(queue, dict) or queue.get("unavailable"):
        held.append("flywheel_seal_failed")
    quarantine = progress.get("quarantine")
    if isinstance(quarantine, dict) and quarantine.get("unavailable") is False:
        q_bytes = quarantine.get("total_bytes")
        q_files = quarantine.get("file_count")
        if type(q_bytes) is int and q_bytes >= int(QUARANTINE_WARN_GIB * (1 << 30)):
            file_count = q_files if type(q_files) is int and q_files >= 0 else 0
            alerts.append({
                "key": "capture_quarantine_large",
                "severity": "warning",
                "message": (
                    f"东京采集隔离区占用 {q_bytes / (1 << 30):.2f} GiB"
                    f"（{file_count} 个文件 >= {QUARANTINE_WARN_GIB:g} GiB），请及时排查清理"
                ),
            })
    else:
        held.append("capture_quarantine_large")
    return alerts, held
