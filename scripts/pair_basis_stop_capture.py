"""Capture redacted attempts in a controlled same-host exercise and audit coverage.

Call record at the transport boundary for *every* physical attempt, including
retries. Use one recorder per process. This module neither connects to venues
nor discovers other processes. The independently checked source roster,
stop signal and final verification must use the same monotonic clock domain.
"""

from __future__ import annotations

import threading
import time
from collections.abc import Callable

if __package__:
    from .pair_basis_evidence import natural, require, run_stdin
    from .pair_basis_stop_capacity import CASES, LIMIT, SLOTS, check_capacity
else:
    from pair_basis_evidence import natural, require, run_stdin
    from pair_basis_stop_capacity import CASES, LIMIT, SLOTS, check_capacity


NS_PER_MS = 1_000_000
WINDOW_NS = 60_000 * NS_PER_MS
SUMMARY = {
    "initial_paired_slots", "dependent_writes_without_proof", "flat_verified_slots",
    "remaining_positions", "open_orders", "unresolved_intents",
}


def _validate_weight(venue: str, kind: str, raw_weight: object) -> int:
    weight = natural(raw_weight, zero=True)
    if weight == 0:
        # Zero IP weight is valid only for Arcus subaccount-pool actions
        # (codes 12..15) or unpriced external/runner frames (e.g. history).
        require(
            (venue == "arcus" and kind in ("order", "final_cancel"))
            or kind in ("external", "runner"),
            "non_positive_ip_weight",
        )
    return weight


def _validate(row: dict, source: int) -> None:
    kind = row["kind"]
    require(row["venue"] in LIMIT)
    _validate_weight(row["venue"], kind, row["weight"])
    if source == 0:
        require(kind in ("runner", "order", "final_cancel", "final_verify"))
    else:
        require(kind == "external")
    allowed = {"ns", "seq", "kind", "venue", "weight"}
    if kind == "order":
        require(natural(row["slot"], zero=True) in SLOTS and row["leg"] in ("primary", "hedge"))
        allowed.update(("slot", "leg"))
    if "fault" in row:
        require(kind in ("order", "runner") and row["fault"] in CASES[1:])
        allowed.add("fault")
    require(set(row) == allowed, "unexpected_attempt_fields")


class AttemptRecorder:
    """Bounded, memory-only. No endpoints, account names, payloads or order IDs."""

    def __init__(self, source: int, *, clock: Callable[[], int] = time.monotonic_ns, capacity: int = 100_000):
        self._source = natural(source, zero=True)
        self._capacity = natural(capacity)
        self._clock = clock
        self._lock = threading.Lock()
        self._start = clock()
        self._rows: list[dict] = []
        self._count = 0
        self._closed = False

    def record(self, venue: str, weight: int, kind: str, *, slot: int | None = None,
               leg: str | None = None, fault: str | None = None) -> None:
        with self._lock:
            require(not self._closed, "closed_capture")
            self._count += 1
            row = dict(ns=self._clock(), seq=self._count, venue=venue, weight=weight, kind=kind)
            if slot is not None and leg is not None:
                row.update(slot=slot, leg=leg)
            else:
                require(slot is None and leg is None, "incomplete_order_identity")
            if fault is not None:
                row["fault"] = fault
            _validate(row, self._source)
            if len(self._rows) < self._capacity:
                self._rows.append(row)

    def finish(self) -> dict:
        with self._lock:
            require(not self._closed, "closed_capture")
            self._closed = True
            return dict(source=self._source, start_ns=self._start, end_ns=self._clock(),
                        count=self._count, events=self._rows)


def _merge(trial: dict, sources: set[int]) -> tuple[dict, list[str]]:
    stop = natural(trial["stop_ns"])
    end = natural(trial["verified_ns"])
    require(WINDOW_NS <= stop < end and set(trial["summary"]) == SUMMARY)
    gaps: set[str] = set()
    if trial.get("same_clock_verified") is not True:
        gaps.add("clock_unverified")
    if trial.get("roster_verified") is not True:
        gaps.add("roster_unverified")
    seen: set[int] = set()
    ordered: list[tuple[int, int, int, dict]] = []
    for stream in trial["streams"]:
        source = natural(stream["source"], zero=True)
        require(source not in seen, "duplicate_stream")
        seen.add(source)
        previous = natural(stream["start_ns"], zero=True)
        finish = natural(stream["end_ns"])
        require(previous <= finish)
        if previous > stop - WINDOW_NS or finish < end:
            gaps.add("short_window")
        events = stream["events"]
        require(isinstance(events, list))
        if natural(stream["count"], zero=True) != len(events):
            gaps.add("count_mismatch")
        for i, row in enumerate(events, 1):
            _validate(row, source)
            ns = natural(row["ns"], zero=True)
            require(previous <= ns <= finish, "clock_discontinuity")
            previous = ns
            if natural(row["seq"]) != i:
                gaps.add("sequence_gap")
            if stop - WINDOW_NS <= ns <= end:
                # Round only after ordering. Millisecond truncation must not
                # move a pre-stop attempt to the write side of the boundary.
                event = {k: v for k, v in row.items() if k not in ("seq", "ns")}
                event["offset_ms"] = (ns - stop) // NS_PER_MS
                ordered.append((ns, source, i, event))
            elif source == 0 and ns > end and row["kind"] in ("order", "final_cancel", "final_verify"):
                gaps.add("late_runner_attempt")
    if seen != sources:
        gaps.add("source_mismatch")
    done_ms = (end - stop) // NS_PER_MS
    require(done_ms > 0, "verification_below_trace_resolution")
    merged = dict(trial["summary"], shared_ip_complete=not gaps, attempts_complete=not gaps,
                  verification_finished_ms=done_ms, attempts=[row for _, _, _, row in sorted(ordered)])
    return merged, sorted(gaps)


def audit_capture(data: dict) -> dict:
    require(data["schema"] == "pair_basis_stop_capture_v1")
    require(data["origin"] in ("exercise", "observed"))
    roster = data["sources"]
    require(isinstance(roster, list))
    sources = {natural(v, zero=True) for v in roster}
    require(0 in sources and len(sources) == len(roster))
    require(isinstance(data["trials"], dict) and set(data["trials"]) <= set(CASES))
    trials, coverage = {}, {}
    for name, trial in data["trials"].items():
        trials[name], coverage[name] = _merge(trial, sources)
    result = check_capacity({"schema": "pair_basis_stop_capacity_v1", "trials": trials})
    if data["origin"] == "exercise" and result["status"] == "TRACES_CONSISTENT":
        result["status"] = "EXERCISE_ONLY"
    return dict(result, coverage_gaps=coverage, origin=data["origin"], source_count=len(sources))


if __name__ == "__main__":
    raise SystemExit(run_stdin(audit_capture))
