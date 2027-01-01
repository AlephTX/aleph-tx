"""Capture redacted attempts in a controlled same-host exercise and audit coverage.

Call record at the transport boundary for *every* physical attempt, including
retries. Use one recorder per process. This module neither connects to venues
nor discovers other processes. The independently checked source roster,
stop signal and final verification must use the same monotonic clock domain.
"""

from __future__ import annotations

import struct
import threading
import time
from collections.abc import Callable
from itertools import combinations

if __package__:
    from .pair_basis_evidence import natural, require, run_stdin
    from .pair_basis_stop_capacity import (
        ARCUS_POOLS,
        CASES,
        LIMIT,
        SLOTS,
        UNVERIFIED_ARCUS_CHARGES,
        _check_capacity,
        arcus_pool_action,
    )
else:
    from pair_basis_evidence import natural, require, run_stdin
    from pair_basis_stop_capacity import (
        ARCUS_POOLS,
        CASES,
        LIMIT,
        SLOTS,
        UNVERIFIED_ARCUS_CHARGES,
        _check_capacity,
        arcus_pool_action,
    )


NS_PER_MS = 1_000_000
WINDOW_NS = 60_000 * NS_PER_MS
_WIRE_FRAME = struct.Struct("!4sQQBI")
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
            (venue == "arcus" and kind in ("order", "final_cancel", "arcus_pool"))
            or kind in ("external", "runner"),
            "non_positive_ip_weight",
        )
    return weight


def _validate(row: dict, source: int) -> None:
    kind = row["kind"]
    require(row["venue"] in LIMIT)
    weight = _validate_weight(row["venue"], kind, row["weight"])
    if source == 0:
        require(kind in ("runner", "order", "arcus_pool", "final_cancel", "final_verify"))
    else:
        require(kind == "external")
    allowed = {"ns", "seq", "kind", "venue", "weight"}
    if kind == "arcus_pool":
        arcus_pool_action(row)
        require(set(row) == allowed | {"pool_code", "pool_units"}, "unexpected_pool_fields")
        return
    if kind == "order":
        require(natural(row["slot"], zero=True) in SLOTS and row["leg"] in ("primary", "hedge"))
        allowed.update(("slot", "leg"))
        if "terminal_proof_ms" in row:
            require(row["leg"] == "primary", "terminal_proof_only_on_primary")
            natural(row["terminal_proof_ms"], zero=True)
            allowed.add("terminal_proof_ms")
    if "history_rows" in row:
        require(kind in ("external", "runner") and weight == 0, "history_rows_requires_zero_weight_history")
        rows_count = natural(row["history_rows"], zero=True)
        require(rows_count <= 1000, "history_rows_out_of_range")
        allowed.add("history_rows")
    if "receipt_ns" in row:
        require("history_rows" in row, "receipt_ns_requires_history_rows")
        natural(row["receipt_ns"], zero=True)
        allowed.add("receipt_ns")
    if "pool_units" in row:
        require(
            row["venue"] == "arcus" and weight == 0 and kind in ("order", "final_cancel"),
            "pool_units_only_on_arcus_pool_action",
        )
        natural(row["pool_units"])
        allowed.add("pool_units")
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
               leg: str | None = None, fault: str | None = None,
               history_rows: int | None = None, receipt_ns: int | None = None,
               terminal_proof_ms: int | None = None, pool_units: int | None = None, pool_code: int | None = None,
               ns: int | None = None) -> tuple[int, int]:
        with self._lock:
            require(not self._closed, "closed_capture")
            self._count += 1
            stamp = self._clock() if ns is None else natural(ns, zero=True)
            row = dict(ns=stamp, seq=self._count, venue=venue, weight=weight, kind=kind)
            if slot is not None and leg is not None:
                row.update(slot=slot, leg=leg)
            else:
                require(slot is None and leg is None, "incomplete_order_identity")
            if fault is not None:
                row["fault"] = fault
            if history_rows is not None:
                row["history_rows"] = history_rows
            if receipt_ns is not None:
                row["receipt_ns"] = receipt_ns
            if terminal_proof_ms is not None:
                row["terminal_proof_ms"] = terminal_proof_ms
            if pool_units is not None:
                row["pool_units"] = pool_units
            if pool_code is not None:
                row["pool_code"] = pool_code
            _validate(row, self._source)
            if len(self._rows) < self._capacity:
                self._rows.append(row)
            return self._count, stamp

    def finish(self) -> dict:
        with self._lock:
            require(not self._closed, "closed_capture")
            self._closed = True
            return dict(source=self._source, start_ns=self._start, end_ns=self._clock(),
                        count=self._count, events=self._rows)


class PairedAttemptEmitter:
    """Single-origin attempt emitter fanning one monotonic timestamp + sequence
    simultaneously to both the transport wire meter (`AE41`/`AE42`) and `AttemptRecorder`."""

    def __init__(
        self,
        source: int,
        *,
        epoch: int = 1,
        clock: Callable[[], int] = time.monotonic_ns,
        wire_sink: Callable[[bytes, int], None],
        capacity: int = 100_000,
    ):
        self._source = natural(source, zero=True)
        self._epoch = natural(epoch)
        self._clock = clock
        self._wire_sink = wire_sink
        self._lock = threading.Lock()
        self._recorder = AttemptRecorder(source, clock=clock, capacity=capacity)
        self._first_seq: int | None = None
        self._last_seq = 0

    def emit(
        self,
        venue: str,
        code: int,
        weight: int,
        kind: str,
        *,
        slot: int | None = None,
        leg: str | None = None,
        fault: str | None = None,
        history_rows: int | None = None,
        terminal_proof_ms: int | None = None,
    ) -> tuple[int, int]:
        with self._lock:
            ns = self._clock()
            receipt_ns = ns if (history_rows is not None and code in (8, 10)) else None
            pool_units = 1000 if (code == 14 and venue == "arcus" and weight == 0) else None
            if kind == "arcus_pool":
                require(natural(code) in ARCUS_POOLS)
                pool_units = ARCUS_POOLS[code][1]
            seq, stamp = self._recorder.record(
                venue,
                weight,
                kind,
                slot=slot,
                leg=leg,
                fault=fault,
                history_rows=history_rows,
                receipt_ns=receipt_ns,
                terminal_proof_ms=terminal_proof_ms,
                pool_units=pool_units,
                pool_code=code if kind == "arcus_pool" else None,
                ns=ns,
            )
            if self._first_seq is None:
                self._first_seq = seq
            self._last_seq = seq
            self._wire_sink(_WIRE_FRAME.pack(b"AE41", seq, stamp, code, weight), stamp)
            if receipt_ns is not None and history_rows is not None:
                self._wire_sink(_WIRE_FRAME.pack(b"AE42", seq, receipt_ns, code, history_rows), receipt_ns)
            return seq, stamp

    def finish(self) -> tuple[dict, dict]:
        with self._lock:
            stream = self._recorder.finish()
            lifecycle = dict(
                producer_epoch=self._epoch,
                start_seq=self._first_seq or 1,
                end_seq=self._last_seq,
                idle_confirmed=(self._last_seq == 0),
                clean_exit_verified=True,
            )
            return stream, lifecycle


def _validate_lifecycle_proofs(trial: dict, sources: set[int], stream_by_source: dict[int, dict]) -> bool:
    proofs = trial.get("lifecycle_proofs")
    if not isinstance(proofs, dict):
        return False
    # JSON stringifies integer keys. Allow both representations without
    # accepting aliases (0 and "0"), foreign sources, or bool/float keys.
    by_source = {str(key): proof for key, proof in proofs.items() if type(key) in (str, int)}
    if len(by_source) != len(proofs) or set(by_source) != {str(src) for src in sources}:
        return False
    for src in sources:
        proof = by_source[str(src)]
        if not isinstance(proof, dict):
            return False
        if proof.get("clean_exit_verified") is not True:
            return False
        try:
            natural(proof.get("producer_epoch"))
            start_seq = natural(proof.get("start_seq"))
            end_seq = natural(proof.get("end_seq"), zero=True)
        except ValueError:
            return False
        stream = stream_by_source.get(src)
        if stream is None:
            return False
        count = natural(stream["count"], zero=True)
        events = stream["events"]
        if start_seq != 1 or end_seq != count or len(events) != count:
            return False
        if proof.get("idle_confirmed", False) is not (count == 0):
            return False
        if events and natural(events[0]["seq"]) != start_seq:
            return False
    return True


def _merge(trial: dict, sources: set[int], *, observed: bool,
           sequence_bounds: dict[int, tuple[int, int]] | None = None,
           pool_acks: dict[tuple[int, int, int], int] | None = None) -> tuple[dict, list[str]]:
    stop = natural(trial["stop_ns"])
    end = natural(trial["verified_ns"])
    require(WINDOW_NS <= stop < end and set(trial["summary"]) == SUMMARY)
    gaps: set[str] = set()
    if trial.get("same_clock_verified") is not True:
        gaps.add("clock_unverified")
    if trial.get("roster_verified") is not True:
        gaps.add("roster_unverified")
    seen: set[int] = set()
    stream_by_source: dict[int, dict] = {}
    ordered: list[tuple[int, int, int, dict]] = []
    for stream in trial["streams"]:
        source = natural(stream["source"], zero=True)
        require(source not in seen, "duplicate_stream")
        seen.add(source)
        stream_by_source[source] = stream
        previous = natural(stream["start_ns"], zero=True)
        finish = natural(stream["end_ns"])
        require(previous <= finish)
        if previous > stop - WINDOW_NS or finish < end:
            gaps.add("short_window")
        events = stream["events"]
        require(isinstance(events, list))
        first_order = min((r["ns"] for r in events if r["kind"] == "order"), default=end)
        if natural(stream["count"], zero=True) != len(events):
            gaps.add("count_mismatch")
        # v1 always begins at one. Only the v2 verifier can supply independently
        # witnessed, absolute lower / upper counters for a continuing producer.
        first = 1
        if sequence_bounds is not None:
            low, high = sequence_bounds.get(source, (0, -1))
            first = low + 1
            if high - low != len(events):
                gaps.add("lifecycle_unverified")
        for i, row in enumerate(events, first):
            _validate(row, source)
            ns = natural(row["ns"], zero=True)
            require(previous <= ns <= finish, "clock_discontinuity")
            previous = ns
            if natural(row["seq"]) != i:
                gaps.add("sequence_gap")
            if row["kind"] == "arcus_pool":
                require(ns < stop or (row["pool_code"] in (13, 14) and ns < first_order and ns <= end),
                        "unexpected_stop_pool_action")
                if pool_acks is None or pool_acks.get((source, row["seq"], ns)) != row["pool_code"]:
                    gaps.add("unverified_pool_action")
            if stop - WINDOW_NS <= ns <= end:
                if observed and source == 0:
                    # AE41 identifies the action, not its effective debit.
                    # Cancel-all pricing conflicts across published specs.
                    # schedule_calls omits the additional cancel-pool debit.
                    # Keep legacy exercise units for replay, never certify
                    # these two actions from a generic headroom assertion.
                    wire_code = (pool_acks or {}).get((source, row["seq"], ns))
                    codes = (row.get("pool_code"), wire_code)
                    if 14 in codes or (row["kind"] == "final_cancel" and row["venue"] == "arcus"
                                       and row.get("pool_units") == ARCUS_POOLS[14][1]):
                        gaps.add(UNVERIFIED_ARCUS_CHARGES[14])
                    if 15 in codes:
                        gaps.add(UNVERIFIED_ARCUS_CHARGES[15])
                # The aggregate "no unproven writes" counter cannot establish
                # the dependency for an individual observed slice or retry.
                if observed and row.get("leg") == "primary" and "terminal_proof_ms" not in row:
                    gaps.add("missing_primary_proof")
                # Round only after ordering. Millisecond truncation must not
                # move a pre-stop attempt to the write side of the boundary.
                event = {k: v for k, v in row.items() if k not in ("seq", "ns", "receipt_ns")}
                event["offset_ms"] = (ns - stop) // NS_PER_MS
                if "receipt_ns" in row:
                    r_ns = natural(row["receipt_ns"], zero=True)
                    require(ns <= r_ns <= end, "clock_discontinuity")
                    event["receipt_offset_ms"] = (r_ns - stop) // NS_PER_MS
                ordered.append((ns, source, i, event))
            elif source == 0 and ns > end and row["kind"] in ("order", "final_cancel", "final_verify"):
                gaps.add("late_runner_attempt")
    if seen != sources:
        gaps.add("source_mismatch")
    if sequence_bounds is not None:
        if set(sequence_bounds) != sources or "lifecycle_proofs" in trial:
            gaps.add("lifecycle_unverified")
    elif (observed or trial.get("lifecycle_proofs") is not None) and not _validate_lifecycle_proofs(
        trial, sources, stream_by_source
    ):
        gaps.add("lifecycle_unverified")
    done_ms = (end - stop) // NS_PER_MS
    require(done_ms > 0, "verification_below_trace_resolution")
    merged = dict(trial["summary"], shared_ip_complete=not gaps, attempts_complete=not gaps,
                  verification_finished_ms=done_ms, attempts=[row for _, _, _, row in sorted(ordered)])
    for opt_key in ("arcus_subaccount_pools", "history_billing", "list_bound_proof"):
        if opt_key in trial:
            merged[opt_key] = trial[opt_key]
    return merged, sorted(gaps)


def _overlap(windows: dict[str, tuple[int, int]]) -> set[str]:
    """Closed intervals for the one portfolio service on one host boot."""
    invalid = set()
    for left, right in combinations(windows, 2):
        lo, hi = windows[left]
        start, end = windows[right]
        if lo <= end and start <= hi:
            invalid.update((left, right))
    return invalid


def _reused_stops(trials: dict) -> set[str]:
    """Reject reuse within one independently verified host monotonic clock domain.

    Sequence numbers restart with a producer. Keep the original nanoseconds,
    never relative offsets, fault labels or the self-reported producer epoch.
    A shared pre-stop history or an external request is not a second stop.
    """
    # A shared in-stop request necessarily lies in the intersection.
    # Distinct request stamps cannot make overlapping stops independent.
    return _overlap({case: (t["stop_ns"], t["verified_ns"]) for case, t in trials.items()})


def audit_capture(data: dict) -> dict:
    require(data["schema"] == "pair_basis_stop_capture_v1")
    return _audit_trials(data)


def _audit_trials(data: dict, sequence_bounds: dict[str, dict[int, tuple[int, int]]] | None = None, *,
                  pool_acks: dict[str, dict[tuple[int, int, int], int]] | None = None) -> dict:
    require(data["origin"] in ("exercise", "observed"))
    roster = data["sources"]
    require(isinstance(roster, list))
    sources = {natural(v, zero=True) for v in roster}
    require(0 in sources and len(sources) == len(roster))
    require(isinstance(data["trials"], dict) and set(data["trials"]) <= set(CASES))
    trials, coverage = {}, {}
    for name, trial in data["trials"].items():
        bounds = None if sequence_bounds is None else sequence_bounds.get(name, {})
        trials[name], coverage[name] = _merge(trial, sources, observed=data["origin"] == "observed",
                                              sequence_bounds=bounds, pool_acks=(pool_acks or {}).get(name))
    if data["origin"] == "observed":
        for name in _reused_stops(data["trials"]):
            coverage[name] = sorted([*coverage[name], "reused_observation"])
            trials[name].update(shared_ip_complete=False, attempts_complete=False)
    matched = frozenset(name for name in pool_acks or {} if name in coverage
                        and "unverified_pool_action" not in coverage[name])
    result = _check_capacity({"schema": "pair_basis_stop_capacity_v1", "trials": trials}, matched)
    if data["origin"] == "exercise" and result["status"] == "TRACES_CONSISTENT":
        result["status"] = "EXERCISE_ONLY"
    return dict(result, coverage_gaps=coverage, origin=data["origin"], source_count=len(sources))


if __name__ == "__main__":
    raise SystemExit(run_stdin(audit_capture))
