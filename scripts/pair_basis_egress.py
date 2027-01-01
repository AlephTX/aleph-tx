"""Linux local REST diagnostics. No account, destination, PID or per-attempt export.

Start with stable, opt-in producers, in a private, pre-created socket
directory. Only a supervisor-verified stream can establish source coverage.
Read-only diagnostics cannot attest the final attempt of a stopped producer.
"""

from __future__ import annotations

import argparse
import json
import os
import select
import socket
import stat
import struct
import time
from collections import Counter, deque
from collections.abc import Callable
from pathlib import Path

if __package__:
    from .pair_basis_egress_history import charge, summarize
    from .pair_basis_egress_sample import (
        UNITS,
        capture_spread_funding_status,
        check_runner_stopped,
        inventory,
        members,
    )
    from .pair_basis_stop_capacity import (
        ARCUS_POOLS,
        LIMIT,
        RESERVE,
        UNVERIFIED_ARCUS_CHARGES,
        RollingCharges,
        validate_arcus_pool_proof,
        verified_history_billing,
    )
    from .pair_basis_stop_capture import _audit_trials
else:
    from pair_basis_egress_history import charge, summarize
    from pair_basis_egress_sample import (
        UNITS,
        capture_spread_funding_status,
        check_runner_stopped,
        inventory,
        members,
    )
    from pair_basis_stop_capacity import (
        ARCUS_POOLS,
        LIMIT,
        RESERVE,
        UNVERIFIED_ARCUS_CHARGES,
        RollingCharges,
        validate_arcus_pool_proof,
        verified_history_billing,
    )
    from pair_basis_stop_capture import _audit_trials

FRAME = struct.Struct("!4sQQBI")
CRED = struct.Struct("3i")
RXQ = struct.Struct("=I")
# Codes used by rest_load/egress.rs, perp-capture/egress.go and monitor.py.
# Zero is unresolved unless an explicitly classified subaccount action.
KINDS = {
    1: ("hl", "read", (2, 20, 60)),
    2: ("hl", "action", (1, 2, 3)),
    3: ("hl", "unknown", (0,)),
    4: ("arcus", "read", (2, 3, 20)),
    5: ("arcus", "list_bound", (40, 70)),
    6: ("arcus", "action_unknown", (0,)),
    7: ("arcus", "unknown", (0,)),
    8: ("hl", "history", (0,)),
    9: ("arcus", "book", (0,)),
    10: ("arcus", "history", (0,)),
    12: ("arcus", "single_order", (0,)),
    13: ("arcus", "single_cancel", (0,)),
    14: ("arcus", "cancel_all", (0,)),
    15: ("arcus", "schedule_cancel", (0,)),
}
ORDER_CODES = {"hl": {2}, "arcus": {6, 12}}
# AE41 can establish a compatible read class, not the exact endpoint or
# response. The independent account proof is still required.
ACCOUNT_READ = {"hl": (1, 2), "arcus": (4, 2)}
OPEN_ORDERS_READ = {"hl": (1, 20), "arcus": (5, 40)}
COMPLETENESS_ERRORS = {"unverified_subaccount_pool", "subaccount_pool_limit", "unpriced_or_bounded"}
WINDOW = 60_000_000_000


def _is_final_cancel_frame(code: int, weight: int) -> bool:
    # A clean flat final_cancel sweep emits only the venue's open-orders list
    # (HL openOrders weight=20; Arcus /v1/openOrders list_bound weight=40) when
    # no resting orders exist, or an explicit cancel action when orders exist.
    return (
        code in (2, 6, 13, 14, 15)
        or (code == 1 and weight == 20)
        or (code == 5 and weight == 40)
    )


class Observation:
    """Keep events in bounded memory only. Anchor the times to host CLOCK_MONOTONIC."""

    def __init__(self, roster: dict, start: int, capacity: int = 100_000):
        self.labels = {pid: name for (_, pid), name in roster.items()}
        if len(self.labels) != len(roster) or len(set(self.labels.values())) != len(roster):
            raise ValueError("ambiguous attribution")
        self.start = start
        self.capacity = capacity
        self.rows: list[tuple[int, str, int, int]] = []
        self.row_seqs: list[tuple[int, str, int, int, int]] = []
        self.last: dict[str, tuple[int, int]] = {}
        self.errors: Counter[str] = Counter()
        self.overflow_requested = False
        self.kernel_drops: int | None = None
        self.histories: dict[tuple[str, int], tuple[int, int]] = {}
        self.receipts: dict[tuple[str, int], tuple[int, int]] = {}

    def accept(self, pid: int, frame: bytes, now: int) -> None:
        if pid not in self.labels or len(frame) != FRAME.size:
            self.errors["unattributed_or_truncated"] += 1
            return
        name = self.labels[pid]
        magic, seq, ns, code, weight = FRAME.unpack(frame)
        key = (name, seq)
        if magic == b"AE42":
            # A response references an already accepted write. It is never a
            # new attempt and must not advance the producer sequence.
            pending = self.histories.get(key)
            if (pending is None or key in self.receipts or code != pending[0]
                    or weight > 1000 or not pending[1] <= ns <= now):
                self.errors["invalid_history_receipt"] += 1
                return
            self.receipts[key] = ns, weight
            return
        if magic != b"AE41" or not seq or code not in KINDS or weight not in KINDS[code][2]:
            self.errors["invalid_frame"] += 1
            return
        if len(self.rows) >= self.capacity:
            self.errors["overflow"] += 1
            return
        last_seq, last_ns = self.last.get(name, (0, self.start))
        if last_seq and seq <= last_seq:
            self.errors["sequence_gap_or_reordering"] += 1
            return
        if not last_ns <= ns <= now:
            self.errors["clock_or_order"] += 1
            return
        if seq != last_seq + 1:
            self.errors["sequence_gap_or_reordering" if last_seq else "missing_prefix"] += 1
        self.last[name] = seq, ns
        if code in (8, 10) and key not in self.histories:
            self.histories[key] = code, ns
        self.rows.append((ns, name, code, weight))
        self.row_seqs.append((ns, name, seq, code, weight))

    def summary(
        self,
        end: int,
        *,
        pool_evidence: dict | None = None,
        list_bound_proof: dict | None = None,
        history_evidence: dict | None = None,
        final_start_ns: int | None = None,
    ) -> dict:
        sources = {label: Counter() for label in self.labels.values()}
        errors = self.errors.copy()
        charges = RollingCharges()
        peak = Counter()
        pre_final_peak = Counter()
        unresolved = Counter()
        unresolved_peak = Counter()
        pool_attempts = Counter()
        pool_events: dict[str, list[tuple[int, int]]] = {"order": [], "cancel": [], "schedule_calls": []}
        histories: dict[str, Counter[int]] = {}
        in_window_histories = 0
        list_bound_ok = (
            isinstance(list_bound_proof, dict)
            and list_bound_proof.get("verified") is True
            and isinstance(list_bound_proof.get("verification_source"), str)
            and bool(list_bound_proof["verification_source"].strip())
            and list_bound_proof.get("worst_case_weight_included") is True
        )
        history_evidence_ok = verified_history_billing(history_evidence)
        for key, (code, attempt_ns) in self.histories.items():
            if attempt_ns > end:
                continue
            in_window_histories += 1
            if key not in self.receipts:
                continue
            when, rows = self.receipts[key]
            if when > end:
                errors["receipt_after_window"] += 1
                continue
            histories.setdefault(KINDS[code][0], Counter())[rows] += 1
        unpriced = deque()
        seq_rows = self.row_seqs if len(self.row_seqs) == len(self.rows) else [
            (ns, name, 0, code, weight) for ns, name, code, weight in self.rows
        ]
        for ns, name, seq, code, weight in sorted(seq_rows):
            if ns > end:
                errors["after_window"] += 1
                continue
            venue, kind, _ = KINDS[code]
            sources[name][f"{venue}_{kind}"] += 1
            ms = ns // 1_000_000
            if code in ARCUS_POOLS:
                pool, units = ARCUS_POOLS[code]
                pool_attempts[pool] += units
                pool_events[pool].append((ms, units))
                if pool_evidence is None:
                    # No IP charge, but neither pool headroom nor the extra
                    # scheduled-cancel quotas are established by an attempt.
                    errors["unverified_subaccount_pool"] += 1
                continue
            effective_weight: int | None = None
            receipt_ms = None
            if code == 5:
                if list_bound_ok and weight > 0:
                    effective_weight = weight
            elif code in (8, 10):
                receipt = self.receipts.get((name, seq))
                if history_evidence_ok and receipt is not None and receipt[0] <= end:
                    effective_weight = charge(venue, receipt[1])[1]
                    receipt_ms = receipt[0] // 1_000_000
            elif weight:
                effective_weight = weight
            if effective_weight is None:
                errors["unpriced_or_bounded"] += 1
                while unpriced and unpriced[0][0] < ms - 60_000:
                    _, v = unpriced.popleft()
                    unresolved[v] -= 1
                unpriced.append((ms, venue))
                unresolved[venue] += 1
                unresolved_peak[venue] = max(unresolved_peak[venue], unresolved[venue])
            else:
                used = charges.add(ms, venue, effective_weight, receipt_ms)
                peak[venue] = max(peak[venue], used)
                if final_start_ns is None or ns < final_start_ns:
                    pre_final_peak[venue] = max(pre_final_peak[venue], used)
        if pool_evidence is not None:
            for pool_gap in validate_arcus_pool_proof(pool_evidence, pool_events):
                errors[pool_gap] += 1
        if end - self.start < WINDOW:
            errors["short_window"] += 1
        return dict(schema="pair_basis_egress_v1", duration_ms=(end - self.start) // 1_000_000,
                    received=len(self.rows), processes=sources, errors=errors,
                    fixed_weight_peak_60s=dict(peak),
                    history_totals=summarize(histories),
                    arcus_pool_attempts=dict(pool_attempts),
                    history_missing_receipts=in_window_histories - sum(sum(c.values()) for c in histories.values()),
                    unresolved_attempts_peak_60s=dict(unresolved_peak),
                    limit_exceeded_by_fixed_only=[v for v in LIMIT if peak[v] > LIMIT[v]],
                    reserve_exceeded_by_fixed_only=[v for v in LIMIT if peak[v] > LIMIT[v] - RESERVE[v]],
                    reserve_exceeded_pre_final=[v for v in LIMIT if pre_final_peak[v] > LIMIT[v] - RESERVE[v]],
                    no_frames=sorted(name for name, counts in sources.items() if not counts),
                    shared_ip_complete=False, attempts_complete=False,
                    status="INCOMPLETE_EVIDENCE", live_authorized=False)


def replay_history_burst(rows: list[tuple[int, str, int, int]]) -> dict:
    """Sensitivity at original attempt times, using a three-row and a 24-row response assumption.

    The wire timestamp is an attempt, never a debit timestamp. Other variable
    charges make the estimate invalid. No peak from an unrelated run is added.
    """
    scenarios = {}
    for name, estimate in (("lower", 0), ("upper", 1)):
        active = deque()
        total: Counter[str] = Counter()
        peak: Counter[str] = Counter()
        for ns, _, code, weight in sorted(rows):
            venue, _, valid = KINDS[code]
            if weight not in valid:
                raise ValueError("invalid input weight")
            if code in (8, 10):
                weight = charge(venue, 3 if code == 8 else 24)[estimate]
            elif not weight or code == 5:
                raise ValueError("unmodeled request")
            ms = ns // 1_000_000
            while active and active[0][0] < ms - 60_000:
                _, key, amount = active.popleft()
                total[key] -= amount
            active.append((ms, venue, weight))
            total[venue] += weight
            peak[venue] = max(peak[venue], total[venue])
        scenarios[name] = dict(peak)
    return dict(mode="ASSUMED_ROW_COUNTS", modeled_peak=scenarios, live_authorized=False)


def _pool_acks(sources: dict[str, int], windows: dict[str, tuple[Observation, int]]) -> dict:
    """The runner must have a separately received, exact AE41 action for every pool debit."""
    return {
        case: {(0, seq, ns): code for ns, name, seq, code, weight in obs.row_seqs
               if sources.get(name) == 0 and code in ARCUS_POOLS and weight == 0}
        for case, (obs, _) in windows.items()
    }


def audit_observations(capture: dict, sources: dict[str, int],
                       windows: dict[str, tuple[Observation, int]]) -> dict:
    """Cross-check independent stop streams against the observed physical attempts.

    A missing tail produces no subsequent sequence gap. Match the full multiset,
    including identical retries at the same timestamp. The stop recorder must
    use the producer's original timestamp, never datagram arrival time. The
    source map is independent of receipt order. Silence alone proves nothing.
    AE41 identifies an attempt, not its response or the claimed fault. The
    supervisor must verify outcomes and a common host clock domain separately.
    """
    if capture["schema"] != "pair_basis_stop_capture_v1":
        raise ValueError("invalid capture schema")
    result = _audit_trials(capture, pool_acks=_pool_acks(sources, windows))
    return _compare_observations(capture, sources, windows, result)


def _compare_observations(capture: dict, sources: dict[str, int],
                          windows: dict[str, tuple[Observation, int]], result: dict) -> dict:
    if (len(sources) != len(capture["sources"]) or set(sources.values()) != set(capture["sources"])
            or any(type(src) is not int for src in sources.values()) or set(windows) - set(capture["trials"])):
        raise ValueError("invalid independent roster or case set")
    bounds = Counter((obs.start, finish) for obs, finish in windows.values())
    for case, trial in capture["trials"].items():
        gaps = set(result["coverage_gaps"][case])
        if case not in windows:
            gaps.add("missing_observation")
        else:
            obs, finish = windows[case]
            if capture["origin"] == "observed" and bounds[obs.start, finish] > 1:
                gaps.add("reused_observation")
            start, end = trial["stop_ns"] - WINDOW, trial["verified_ns"]
            if obs.start > start or finish < end:
                gaps.add("short_observation")
            if set(obs.labels.values()) != set(sources):
                gaps.add("observation_roster")
            final_ns_list = [
                row["ns"]
                for s in trial["streams"]
                if s["source"] == 0
                for row in s["events"]
                if row["kind"] in ("final_cancel", "final_verify") and start <= row["ns"] <= end
            ]
            first_final_ns = min(final_ns_list) if final_ns_list else None
            obs_summary = obs.summary(
                finish,
                pool_evidence=trial.get("arcus_subaccount_pools"),
                list_bound_proof=trial.get("list_bound_proof"),
                history_evidence=trial.get("history_billing"),
                final_start_ns=first_final_ns,
            )
            if capture["origin"] == "observed":
                # AE45 can cover a longer span than the rolling IP minute.
                # All producers can consume account quotas, even before it.
                gaps.update(
                    UNVERIFIED_ARCUS_CHARGES[code]
                    for ns, _, code, _ in obs.rows
                    if obs.start <= ns <= finish and code in UNVERIFIED_ARCUS_CHARGES
                )
            for err_key in obs_summary["errors"]:
                if err_key in COMPLETENESS_ERRORS:
                    gaps.add(err_key)
                else:
                    gaps.add("incomplete_meter")
            if obs_summary["limit_exceeded_by_fixed_only"]:
                gaps.add("shared_limit")
            if obs_summary["reserve_exceeded_pre_final"]:
                gaps.add("sweep_reserve")
            if trial.get("lifecycle_proofs") is not None:
                proofs = trial["lifecycle_proofs"]
                for name, src_id in sources.items():
                    proof = proofs.get(src_id, proofs.get(str(src_id))) if isinstance(proofs, dict) else None
                    observed_last = obs.last.get(name, (0, 0))[0]
                    if not isinstance(proof, dict) or proof.get("end_seq") != observed_last:
                        gaps.add("lifecycle_unverified")
            if any(sources.get(name) == 0 and end < ns <= finish for ns, name, _, _ in obs.rows):
                gaps.add("late_runner_attempt")
            seq_rows = obs.row_seqs
            if len(seq_rows) != len(obs.rows) or any(
                (ns, name, code, weight) != raw
                for (ns, name, _, code, weight), raw in zip(seq_rows, obs.rows, strict=True)
            ):
                gaps.add("attempt_mismatch")
            expected = Counter((s["source"], row["seq"], row["ns"], row["venue"], row["weight"])
                               for s in trial["streams"] for row in s["events"] if start <= row["ns"] <= end)
            received = Counter((sources.get(name), seq, ns, KINDS[code][0], weight)
                               for ns, name, seq, code, weight in seq_rows if start <= ns <= end)
            if expected != received:
                gaps.add("attempt_mismatch")
            # Simultaneous retries can have different charges and receipt
            # times. Preserve the original AE41 sequence through the AE42 join.
            expected_history = Counter(
                (s["source"], row["seq"], row["ns"], row["venue"], (row.get("receipt_ns"), row["history_rows"]))
                for s in trial["streams"]
                for row in s["events"]
                if start <= row["ns"] <= end and "history_rows" in row
            )
            wire_history_attempts = [
                (ns, name, seq, code)
                for ns, name, seq, code, _ in seq_rows
                if start <= ns <= end and code in (8, 10)
            ]
            received_history = Counter(
                (sources.get(name), seq, ns, KINDS[code][0], obs.receipts[(name, seq)])
                for ns, name, seq, code in wire_history_attempts
                if (name, seq) in obs.receipts and obs.receipts[(name, seq)][0] <= end
            )
            if (
                expected_history
                or received_history
                or (trial.get("history_billing") is not None and wire_history_attempts)
            ):
                if (
                    sum(received_history.values()) != len(wire_history_attempts)
                    or expected_history != received_history
                ):
                    gaps.add("attempt_mismatch")
            # Equal units are insufficient. A schedule, cancel and single
            # order all charge one unit, but belong to different pools.
            expected_pool_units = Counter(
                (s["source"], row["seq"], row["ns"],
                 row.get("pool_code", 12 if row["kind"] == "order" else 14 if row.get("pool_units") == 1000 else 13),
                 row.get("pool_units", 1))
                for s in trial["streams"]
                for row in s["events"]
                if start <= row["ns"] <= end and row["venue"] == "arcus" and row["weight"] == 0
                and row["kind"] in ("order", "final_cancel", "arcus_pool")
            )
            received_pool_units = Counter(
                (sources.get(name), seq, ns, code, ARCUS_POOLS[code][1])
                for ns, name, seq, code, _w in seq_rows
                if start <= ns <= end and code in ARCUS_POOLS
            )
            if (expected_pool_units or received_pool_units) and expected_pool_units != received_pool_units:
                gaps.add("attempt_mismatch")
            order_frames = Counter(
                (seq, ns, KINDS[code][0], weight)
                for ns, name, seq, code, weight in seq_rows
                if sources.get(name) == 0 and code in ORDER_CODES.get(KINDS[code][0], ()) and start <= ns <= end
            )
            cancel_frames = Counter(
                (seq, ns, KINDS[code][0], weight)
                for ns, name, seq, code, weight in seq_rows
                if sources.get(name) == 0 and _is_final_cancel_frame(code, weight) and start <= ns <= end
            )
            combined_frames = Counter(
                (seq, ns, KINDS[code][0], weight)
                for ns, name, seq, code, weight in seq_rows
                if sources.get(name) == 0
                and (code in ORDER_CODES.get(KINDS[code][0], ()) or _is_final_cancel_frame(code, weight))
                and start <= ns <= end
            )
            required_orders = Counter(
                (r["seq"], r["ns"], r["venue"], r["weight"])
                for s in trial["streams"] if s["source"] == 0
                for r in s["events"] if r["kind"] == "order" and start <= r["ns"] <= end
            )
            required_cancels = Counter(
                (r["seq"], r["ns"], r["venue"], r["weight"])
                for s in trial["streams"] if s["source"] == 0
                for r in s["events"] if r["kind"] == "final_cancel" and start <= r["ns"] <= end
            )
            if (
                (required_orders - order_frames)
                or (required_cancels - cancel_frames)
                or ((required_orders + required_cancels) - combined_frames)
            ):
                gaps.add("missing_action")
            # A verification sweep can read both open orders and positions.
            # Bind every read to its own runner attempt; an equal-weight HL
            # action, unrelated read or history query cannot stand in for it.
            pending_reads = Counter(
                (r["seq"], r["ns"], r["venue"], r["weight"])
                for s in trial["streams"] if s["source"] == 0
                for r in s["events"] if r["kind"] == "final_verify" and start <= r["ns"] <= end
            )
            need_account = {venue for _, _, venue, _ in pending_reads}
            for ns, name, seq, code, weight in seq_rows:
                if sources.get(name) != 0:
                    continue
                venue = KINDS[code][0]
                key = seq, ns, venue, weight
                if not pending_reads[key]:
                    continue
                if (code, weight) == ACCOUNT_READ[venue]:
                    need_account.discard(venue)
                elif (code, weight) != OPEN_ORDERS_READ[venue]:
                    continue
                pending_reads[key] -= 1
            if need_account or any(pending_reads.values()):
                gaps.add("missing_verification_read")
        if gaps:
            result["status"] = "INCOMPLETE_EVIDENCE"
            result["coverage_gaps"][case] = sorted(gaps)
    return result


def receive(listener: socket.socket, obs: Observation) -> None:
    frame, control, flags, _ = listener.recvmsg(FRAME.size, socket.CMSG_SPACE(CRED.size) + socket.CMSG_SPACE(RXQ.size))
    received_ns = time.monotonic_ns()
    for level, kind, data in control:
        if obs.overflow_requested and level == socket.SOL_SOCKET and kind == vars(socket).get("SO_RXQ_OVFL"):
            if len(data) != RXQ.size:
                obs.errors["invalid_drop_counter"] += 1
                continue
            # Cumulative since socket creation. Many UNIX datagram kernels
            # never supply this cmsg; absence cannot prove zero losses.
            drops = RXQ.unpack(data)[0]
            if drops or (obs.kernel_drops is not None and drops < obs.kernel_drops):
                obs.errors["kernel_drop"] = 1
            obs.kernel_drops = drops
    pids = [CRED.unpack(data)[0] for level, kind, data in control
            if level == socket.SOL_SOCKET and kind == vars(socket)["SCM_CREDENTIALS"] and len(data) == CRED.size]
    if flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) or len(pids) != 1:
        obs.errors["missing_credentials_or_truncated"] += 1
        return
    obs.accept(pids[0], frame, received_ns)


def _record_spread_funding_errors(
    obs: Observation,
    roster: dict,
    names: dict,
    *,
    proc_root: Path = Path("/proc"),
) -> dict[str, list[str]]:
    spread = capture_spread_funding_status(roster, names, proc_root=proc_root)
    if spread["inactive"]:
        obs.errors["capture_spread_funding_inactive"] += len(spread["inactive"])
    if spread["unverified"]:
        obs.errors["capture_spread_funding_unverified"] += len(spread["unverified"])
    return spread


def _align_socket_group(path: Path, identity: os.stat_result, target_gid: int) -> os.stat_result:
    """Ensure the bound UNIX datagram socket inherits its private directory's trusted group.

    When root binds inside a non-setgid `0750 root:aleph-tx` directory, the socket defaults
    to `root:root` (`0620`) and silently drops 100% of `aleph-tx` datagrams with EACCES.
    Align group ownership before `chmod(0o620)` and fail closed if the group still differs.
    """
    if not stat.S_ISSOCK(identity.st_mode):
        raise ValueError("socket replaced")
    if identity.st_gid != target_gid and os.geteuid() == 0:
        os.lchown(path, -1, target_gid)
        refreshed = path.lstat()
        if (
            not stat.S_ISSOCK(refreshed.st_mode)
            or refreshed.st_dev != identity.st_dev
            or refreshed.st_ino != identity.st_ino
        ):
            raise ValueError("socket replaced")
        identity = refreshed
    if identity.st_gid != target_gid:
        raise ValueError("socket group mismatch")
    return identity


def _same_external_roster(roster: dict, names: dict) -> bool:
    """Only the supervised runner may disappear, never another producer."""
    expected = {k: v for k, v in roster.items() if k != UNITS[0]}
    external = {k: v for k, v in names.items() if v != UNITS[0]}
    # Includes the independent inactive, successful and Restart=no check.
    return inventory(maintenance=True) == expected and members(expected) == external


def collect(
    path: Path, seconds: int, *, maintenance: bool = False,
    observer: Callable[[dict, int], Observation] = Observation,
    checkpoint: Callable[[int, dict], str] | None = None,
    auxiliary: tuple[socket.socket, Callable[[socket.socket], None]] | None = None,
) -> tuple[Observation, int]:
    if (not path.is_absolute() or not 1 <= seconds <= 3600 or path.parent.resolve() != path.parent
            or (maintenance and checkpoint is not None)):
        raise ValueError("invalid parameters")
    directory = path.parent.stat()
    if directory.st_uid != os.geteuid() or directory.st_mode & 0o027:
        raise ValueError("need private socket directory")
    roster = inventory(maintenance=maintenance)
    names = members(roster)
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as listener:
        listener.setsockopt(socket.SOL_SOCKET, vars(socket)["SO_PASSCRED"], 1)
        overflow_requested = False
        if "SO_RXQ_OVFL" in vars(socket):
            try:
                listener.setsockopt(socket.SOL_SOCKET, vars(socket)["SO_RXQ_OVFL"], 1)
                overflow_requested = True
            except OSError:
                pass  # Optional diagnostic. Sequence and independent tail checks remain mandatory.
        listener.bind(str(path))  # Never replace an existing file.
        identity = path.lstat()
        try:
            path.chmod(0o600)
            identity = _align_socket_group(path, identity, directory.st_gid)
            path.chmod(0o620)
            obs = observer(names, time.monotonic_ns())
            obs.overflow_requested = overflow_requested
            _record_spread_funding_errors(obs, roster, names)
            if maintenance:
                # External-only measures cannot prove runner load, even with perfect delivery.
                obs.errors["runner_not_observed"] += 1
            end = obs.start + seconds * 1_000_000_000
            next_check = obs.start
            exited = False
            while (now := time.monotonic_ns()) < end:
                if now >= next_check:
                    state = checkpoint(now, roster) if checkpoint is not None else "active"
                    if state not in ("active", "exited") or (exited and state != "exited"):
                        obs.errors["checkpoint_failed"] += 1
                        break
                    if maintenance:
                        check_runner_stopped()
                    if state == "exited":
                        # Leave a bounded drain for datagrams queued before exit.
                        # Recheck the exact invocation and all other producers at close.
                        exited = True
                        after_exit = max(now, getattr(obs, "received", now))
                        end = min(end, after_exit + (3 if auxiliary else 1) * 1_000_000_000)
                        if not _same_external_roster(roster, names):
                            obs.errors["roster_change"] += 1
                            break
                    elif members(roster) != names:
                        obs.errors["roster_change"] += 1
                        break
                    next_check = now + 2_000_000_000
                timeout = min(1.0, (end - now) / 1_000_000_000)
                if auxiliary is not None:
                    other, read_other = auxiliary
                    ready, _, _ = select.select((listener, other), (), (), timeout)
                    if other in ready:
                        read_other(other)
                    if listener not in ready:
                        continue
                listener.settimeout(timeout)
                try:
                    receive(listener, obs)
                except TimeoutError:
                    continue
            finished = time.monotonic_ns()
            state = checkpoint(finished, roster) if checkpoint is not None else "active"
            if state not in ("active", "exited") or (exited and state != "exited"):
                obs.errors["checkpoint_failed"] += 1
            elif state == "exited":
                if not _same_external_roster(roster, names):
                    obs.errors["roster_change"] += 1
            elif inventory(maintenance=maintenance) != roster or members(roster) != names:
                obs.errors["roster_change"] += 1
            return obs, finished
        finally:
            try:
                if stat.S_ISSOCK(identity.st_mode) and path.lstat().st_ino == identity.st_ino:
                    path.unlink()
            except FileNotFoundError:
                pass


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--seconds", type=int, default=320)
    parser.add_argument("--maintenance", action="store_true",
                        help="Observe external consumers only. Requires a cleanly stopped Pair Basis service.")
    args = parser.parse_args()
    try:
        observation, finished_ns = collect(args.socket, args.seconds, maintenance=args.maintenance)
        print(json.dumps(observation.summary(finished_ns), sort_keys=True))
    except Exception as exc:
        print(json.dumps(dict(status="INCOMPLETE_EVIDENCE", error=type(exc).__name__, live_authorized=False)))
        raise SystemExit(1) from None
