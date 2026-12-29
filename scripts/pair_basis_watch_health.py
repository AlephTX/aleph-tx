"""Local freshness check on the observer's redacted file. Never read the network."""

from __future__ import annotations

import json
import os
import time
from pathlib import Path

if __package__:
    from . import pair_basis_watch_stream as stream
else:
    import pair_basis_watch_stream as stream


MAX_AGE = 55
LOCAL = {"observer_reconnected", "observer_gap", "observer_clock_regression"}


def status(path: Path, now: int) -> dict:
    """An unavailable sample can never resolve a previous alarm or certify flatness."""
    result = dict(checked_at=now, state="unknown", reasons=["observer_unavailable"],
                  live_authorized=False, orders_verified=False)
    try:
        with path.open("rb") as f:
            raw = f.read(stream.MAX_LINE + 1)
        if len(raw) > stream.MAX_LINE:
            return result
        row = json.loads(raw)
        index = row.pop("sample_index")
        if type(index) is not int or index <= 0 or type(row["at"]) is not int:
            return result
        age = now - row["at"]
        if not -1 <= age < MAX_AGE:
            return {**result, "reasons": ["future_sample" if age < -1 else "observer_stale"]}
        if row["state"] == "unknown":
            if row["reasons"] == ["iap_gap"]:
                return {**result, "reasons": ["iap_gap"]}
            return result
        local = set(row["reasons"]) & LOCAL
        if local:
            row["reasons"] = sorted(set(row["reasons"]) - LOCAL)
            if not row["reasons"]:
                row["state"] = "observed"
        sample = stream.decode(json.dumps(row).encode(), row["at"])
        issues = set(sample["reasons"]) | local
        oldest = sample["oldest_s"]
        if oldest is None or oldest + max(0, age) > 60:
            issues.add("cache_age_unverified")
        if not sample["fresh"] == len(stream.VENUES):
            issues.add("incomplete_sources")
        return {**sample, "checked_at": now, "sample_index": index,
                "state": "attention" if issues else "observed", "reasons": sorted(issues)}
    except (TypeError, ValueError, OSError, KeyError, RecursionError, AttributeError, OverflowError):
        return result


def supervise(source: Path, target: Path) -> None:
    os.umask(0o077)
    stop = target.parent / "STOP_HEALTH"
    last = None
    while not stop.exists():
        now = int(time.time())
        row = status(source, now)
        stream._write(target, json.dumps(row, sort_keys=True) + "\n")
        signal = {k: v for k, v in row.items() if k not in {"checked_at", "at", "oldest_s", "sample_index"}}
        if signal != last:
            with (target.parent / "transitions.ndjson").open("a") as f:
                f.write(json.dumps(row, sort_keys=True) + "\n")
            last = signal
        time.sleep(5)
