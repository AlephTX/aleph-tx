"""Durable development search accounting. No prices, raw labels or error payloads are journaled."""
from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import math
import os
import stat
import sys
import uuid
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator, TextIO


class TrialLedgerError(RuntimeError):
    """An invalid history must never amount to a free restart."""


def fingerprint(value: Any) -> str:
    canonical = json.dumps(value, sort_keys=True, ensure_ascii=False, allow_nan=False, separators=(",", ":"))
    return hashlib.sha256(canonical.encode()).hexdigest()


def _validate(condition: bool) -> None:
    if not condition:
        raise TrialLedgerError("inconsistent trial history, reconcile inventory and trial journal together")


def _object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result = dict(pairs)
    _validate(len(result) == len(pairs))
    return result


def _rows(file: TextIO) -> Iterator[dict[str, Any]]:
    try:
        file.seek(0)
        for line in file:
            if not line.strip():
                continue
            item = json.loads(line, object_pairs_hook=_object)
            _validate(isinstance(item, dict) and line.endswith("\n"))
            yield item
    except ValueError as exc:
        raise TrialLedgerError("malformed trial history") from exc


@dataclass(frozen=True)
class _History:
    batches: dict[str, int]
    prior: int
    legacy_count: int
    historical_floor: int
    published: dict[str, str]
    unfinished: int


def _history(journal: TextIO, inventory: Path) -> _History:
    batches: dict[str, int] = {}
    attempts: dict[str, dict[str, Any]] = {}
    last_event: dict[str, str] = {}
    disclosed: dict[str, dict[str, Any]] = {}
    total = historical = 0
    for row in _rows(journal):
        _validate({"attempt_id", "event"} <= row.keys())
        key, event = row["attempt_id"], row["event"]
        _validate(isinstance(key, str) and isinstance(event, str))
        if event == "RESERVED":
            _validate(key not in attempts)
            _validate({"batch_sha256", "trial_count", "legacy_rows", "declared_floor"} <= row.keys())
            name = row["batch_sha256"]
            n = row["trial_count"]
            legacy = row["legacy_rows"]
            declared = row.get("declared_floor")
            _validate(isinstance(name, str) and type(n) is int and n > 0)
            _validate(type(legacy) is int and legacy >= historical)
            _validate(declared is None or (type(declared) is int and declared > 0))
            extra = 0 if name in batches else n
            _validate(batches.setdefault(name, n) == n and row.get("new_trials") == extra)
            legacy_floor = row.get("legacy_floor", 0)
            _validate(type(legacy_floor) is int and legacy_floor >= 0)
            total = max(max(total + legacy - historical, legacy_floor) + extra, declared or 0)
            _validate(row.get("cumulative_trials") == total)
            historical = legacy
            attempts[key] = row
        elif event == "DISCLOSURE":
            _validate(last_event.get(key) == "RESERVED")
            _validate(all(isinstance(row.get(k), str) and len(row[k]) == 64
                          for k in ("manifest_sha256", "record_sha256", "evidence_sha256")))
            disclosed[key] = row
        elif event == "PUBLISHED":
            _validate(last_event.get(key) == "DISCLOSURE")
        else:
            _validate(event == "FAILED" and last_event.get(key) in ("RESERVED", "DISCLOSURE"))
        last_event[key] = event

    legacy_count = historical_floor = 0
    recorded: set[str] = set()
    if inventory.exists():
        with inventory.open(encoding="utf-8") as reader:
            fcntl.flock(reader.fileno(), fcntl.LOCK_SH)
            for item in _rows(reader):
                if "trial_accounting" not in item:
                    legacy_count += 1
                    prior_floor = item.get("m_cum_effective")
                    if prior_floor is not None:
                        _validate(type(prior_floor) in (int, float) and math.isfinite(prior_floor) and prior_floor >= 0)
                        historical_floor = max(historical_floor, math.ceil(prior_floor))
                    continue
                receipt = item["trial_accounting"]
                _validate(isinstance(receipt, dict))
                _validate("attempt_id" in receipt)
                key = receipt["attempt_id"]
                _validate(isinstance(key, str) and key in disclosed and key not in recorded)
                _validate(item.get("evidence_sha256") == disclosed[key]["evidence_sha256"])
                _validate(disclosed[key].get("record_sha256") == fingerprint(item))
                _validate(receipt == {k: v for k, v in attempts[key].items() if k not in {"event", "time_utc"}})
                recorded.add(key)
    _validate(all(k in recorded for k, state in last_event.items() if state == "PUBLISHED"))
    _validate(legacy_count >= historical)
    prior = max(total + legacy_count - historical, historical_floor)
    published = {k: disclosed[k]["manifest_sha256"] for k, event in last_event.items() if event == "PUBLISHED"}
    unfinished = sum(e in ("RESERVED", "DISCLOSURE") for e in last_event.values())
    return _History(batches, prior, legacy_count, historical_floor, published, unfinished)


def _reserve(
    journal: TextIO, inventory: Path, batch: str, count: int, floor: int | None, selection: str,
) -> dict[str, Any]:
    history = _history(journal, inventory)
    _validate(history.batches.get(batch, count) == count)
    new = 0 if batch in history.batches else count
    return {
        "attempt_id": uuid.uuid4().hex,
        "batch_sha256": batch,
        "selection_sha256": selection,
        "trial_count": count,
        "new_trials": new,
        "declared_floor": floor,
        "legacy_rows": history.legacy_count,
        "legacy_floor": history.historical_floor,
        "cumulative_trials": max(history.prior + new, floor or 0),
        "source": "recorded_batch",
    }


class TrialAttempt:
    def __init__(self, accounting: dict[str, Any], handle: TextIO | None):
        self.accounting = accounting
        self.handle = handle

    def append(self, event: str, **fields: Any) -> None:
        if self.handle is None:
            return
        row = dict(fields, event=event, attempt_id=self.accounting["attempt_id"],
                   time_utc=datetime.now(timezone.utc).isoformat())
        self.handle.write(json.dumps(row, sort_keys=True, allow_nan=False) + "\n")
        self.handle.flush()
        os.fsync(self.handle.fileno())


@contextmanager
def trial_attempt(
    inventory: Path | None, *, batch: str, count: int, floor: int | None, selection: str,
) -> Iterator[TrialAttempt]:
    """Serialize the score and publication for one inventory, leaving crashes charged."""
    _validate(type(count) is int and count >= 1)
    _validate(floor is None or (type(floor) is int and floor >= 1))
    if inventory is None:
        yield TrialAttempt({
            "source": "unrecorded", "batch_sha256": batch, "selection_sha256": selection,
            "trial_count": count, "declared_floor": floor, "cumulative_trials": max(count, floor or 0),
        }, None)
        return
    inventory.parent.mkdir(parents=True, exist_ok=True)
    path = inventory.with_name(inventory.name + ".trials.ndjson")
    _validate(not inventory.is_symlink())
    fd = os.open(path, os.O_RDWR | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "a+", encoding="utf-8") as journal:
        info = os.fstat(fd)
        _validate(stat.S_ISREG(info.st_mode) and info.st_nlink == 1)
        fcntl.flock(fd, fcntl.LOCK_EX)
        accounting = _reserve(journal, inventory, batch, count, floor, selection)
        attempt = TrialAttempt(accounting, journal)
        attempt.append("RESERVED", **accounting)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
        try:
            yield attempt
        except BaseException:
            attempt.append("FAILED")
            raise
        else:
            attempt.append("PUBLISHED")


def _verify_artifacts(record: dict[str, Any], directory: Path) -> None:
    # Never open input data or follow file paths supplied by a manifest.
    names = {
        "tearsheet_json": "tearsheet.json",
        "tearsheet_html": "tearsheet.html",
        "breaker_report_json": "breaker_report.json",
    }
    if "purged_cv" in record:
        names["purged_cv_json"] = "purged_cv.json"
    artifacts = record.get("artifacts")
    if not isinstance(artifacts, dict):
        raise TrialLedgerError("missing research artifacts")
    for key, name in names.items():
        descriptor = artifacts.get(key)
        if not isinstance(descriptor, dict):
            raise TrialLedgerError("missing research artifact")
        fd = os.open(directory / name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        with os.fdopen(fd, "rb") as stream:
            _validate(stat.S_ISREG(os.fstat(fd).st_mode))
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        _validate(actual == descriptor.get("sha256"))
        if key == "tearsheet_json":
            _validate(actual == record.get("evidence_sha256"))


def audit_budget(inventory: Path, manifest: Path | None = None) -> dict[str, Any]:
    """Return only aggregate counters. An authenticated manifest may still be out of date."""
    if __package__:
        from .lakehouse_grid import assert_no_sealed_reference
    else:
        from lakehouse_grid import assert_no_sealed_reference

    path = inventory.with_name(inventory.name + ".trials.ndjson")
    for p in (inventory, path, manifest):
        if p is not None:
            assert_no_sealed_reference([p, p.resolve()])
            _validate(not p.is_symlink())
    with path.open(encoding="utf-8") as journal:
        fcntl.flock(journal.fileno(), fcntl.LOCK_SH)
        history = _history(journal, inventory)
        _validate(bool(history.batches))
        result = {
            "min_m_cum_trials": history.prior, "distinct_batches": len(history.batches),
            "published": len(history.published), "unfinished": history.unfinished,
            "legacy_rows": history.legacy_count, "live_authorized": False,
        }
        if manifest is not None:
            raw = manifest.read_bytes()
            record = json.loads(raw, object_pairs_hook=_object)
            _validate(isinstance(record, dict) and isinstance(record.get("trial_accounting"), dict))
            receipt = record["trial_accounting"]
            key = receipt.get("attempt_id")
            _validate(isinstance(key, str) and history.published.get(key) == hashlib.sha256(raw).hexdigest())
            _verify_artifacts(record, manifest.parent)
            current = receipt["cumulative_trials"] == history.prior
            result["current_budget"] = current
            result["needs_rescore"] = not current
        return result


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify a local research budget without loading market data.")
    parser.add_argument("--inventory", type=Path, required=True)
    parser.add_argument("--manifest", type=Path)
    args = parser.parse_args()
    try:
        result = audit_budget(args.inventory, args.manifest)
    except (TrialLedgerError, OSError, ValueError, TypeError, OverflowError, RecursionError):
        print('{"status":"INVALID_HISTORY","live_authorized":false}')
        return 2
    print(json.dumps(result, sort_keys=True))
    return int(bool(result.get("needs_rescore") or result["unfinished"]))


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    raise SystemExit(main())
