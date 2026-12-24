"""Linux local REST diagnostics. No account, destination, PID or per-attempt export.

Start with stable, opt-in producers, in a private, pre-created socket
directory. Only a supervisor-verified stream can establish source coverage.
Read-only diagnostics cannot attest the final attempt of a stopped producer.
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import stat
import struct
import time
from collections import Counter, deque
from pathlib import Path

if __package__:
    from .pair_basis_egress_history import charge, summarize
    from .pair_basis_egress_sample import (
        capture_spread_funding_status,
        check_runner_stopped,
        inventory,
        members,
    )
    from .pair_basis_stop_capacity import LIMIT, RESERVE, validate_arcus_pool_proof
    from .pair_basis_stop_capture import audit_capture
else:
    from pair_basis_egress_history import charge, summarize
    from pair_basis_egress_sample import (
        capture_spread_funding_status,
        check_runner_stopped,
        inventory,
        members,
    )
    from pair_basis_stop_capacity import LIMIT, RESERVE, validate_arcus_pool_proof
    from pair_basis_stop_capture import audit_capture

FRAME = struct.Struct("!4sQQBI")
CRED = struct.Struct("3i")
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
ARCUS_POOLS = {12: ("order", 1), 13: ("cancel", 1), 14: ("cancel", 1000), 15: ("schedule_calls", 1)}
ORDER_CODES = {"hl": {2}, "arcus": {6, 12}}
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
        current = Counter()
        peak = Counter()
        pre_final_peak = Counter()
        unresolved = Counter()
        unresolved_peak = Counter()
        pool_attempts = Counter()
        pool_events: dict[str, list[tuple[int, int]]] = {"order": [], "cancel": [], "schedule_calls": []}
        histories: dict[str, Counter[int]] = {}
        in_window_histories = 0
        final_start_ms = None if final_start_ns is None else final_start_ns // 1_000_000
        list_bound_ok = (
            isinstance(list_bound_proof, dict)
            and list_bound_proof.get("verified") is True
            and isinstance(list_bound_proof.get("verification_source"), str)
            and bool(list_bound_proof["verification_source"].strip())
            and list_bound_proof.get("worst_case_weight_included") is True
        )
        history_evidence_ok = (
            isinstance(history_evidence, dict)
            and history_evidence.get("verified") is True
            and isinstance(history_evidence.get("verification_source"), str)
            and bool(history_evidence["verification_source"].strip())
            and history_evidence.get("debit_timing_bound") == "conservative_attempt_and_receipt"
        )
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
        active = deque()
        receipt_timed_charges: list[tuple[int, str, int]] = []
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
            # Same inclusive millisecond as the stop-capacity replay.
            while active and active[0][0] < ms - 60_000:
                _, v, w = active.popleft()
                if w is None:
                    unresolved[v] -= 1
                else:
                    current[v] -= w
            effective_weight: int | None = None
            if code == 5:
                if list_bound_ok and weight > 0:
                    effective_weight = weight
            elif code in (8, 10):
                receipt = self.receipts.get((name, seq))
                if history_evidence_ok and receipt is not None and receipt[0] <= end:
                    upper = charge(venue, receipt[1])[1]
                    effective_weight = upper
                    receipt_timed_charges.append((receipt[0] // 1_000_000, venue, upper))
            elif weight:
                effective_weight = weight
            if effective_weight is None:
                errors["unpriced_or_bounded"] += 1
                active.append((ms, venue, None))
                unresolved[venue] += 1
                unresolved_peak[venue] = max(unresolved_peak[venue], unresolved[venue])
            else:
                active.append((ms, venue, effective_weight))
                current[venue] += effective_weight
                peak[venue] = max(peak[venue], current[venue])
                if final_start_ms is None or ms < final_start_ms:
                    pre_final_peak[venue] = max(pre_final_peak[venue], current[venue])
                if code not in (8, 10):
                    receipt_timed_charges.append((ms, venue, effective_weight))
        if pool_evidence is not None:
            for pool_gap in validate_arcus_pool_proof(pool_evidence, pool_events):
                errors[pool_gap] += 1
        if history_evidence_ok and receipt_timed_charges:
            r_active = deque()
            r_cur = Counter()
            for r_ms, r_venue, r_w in sorted(receipt_timed_charges):
                while r_active and r_active[0][0] < r_ms - 60_000:
                    _, rv, rw = r_active.popleft()
                    r_cur[rv] -= rw
                r_active.append((r_ms, r_venue, r_w))
                r_cur[r_venue] += r_w
                peak[r_venue] = max(peak[r_venue], r_cur[r_venue])
                if final_start_ms is None or r_ms < final_start_ms:
                    pre_final_peak[r_venue] = max(pre_final_peak[r_venue], r_cur[r_venue])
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


def audit_observations(capture: dict, sources: dict[str, int],
                       windows: dict[str, tuple[Observation, int]]) -> dict:
    """Cross-check independent stop streams against the observed physical attempts.

    A missing tail produces no subsequent sequence gap. Match the full multiset,
    including identical retries at the same timestamp. The stop recorder must
    use the producer's original timestamp, never datagram arrival time. The
    source map is independent of receipt order. Silence alone proves nothing.
    """
    result = audit_capture(capture)
    if (len(sources) != len(capture["sources"]) or set(sources.values()) != set(capture["sources"])
            or any(type(src) is not int for src in sources.values()) or set(windows) - set(capture["trials"])):
        raise ValueError("invalid independent roster or case set")
    for case, trial in capture["trials"].items():
        gaps = set(result["coverage_gaps"][case])
        if case not in windows:
            gaps.add("missing_observation")
        else:
            obs, finish = windows[case]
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
            expected = Counter((s["source"], row["ns"], row["venue"], row["weight"])
                               for s in trial["streams"] for row in s["events"] if start <= row["ns"] <= end)
            received = Counter((sources.get(name), ns, KINDS[code][0], weight)
                               for ns, name, code, weight in obs.rows if start <= ns <= end)
            if expected != received:
                gaps.add("attempt_mismatch")
            # Cross-check history row counts in trial streams against wire AE42 receipts
            # whenever history_billing, history_rows, or AE42 receipts are present.
            expected_history = Counter(
                (s["source"], row["ns"], row["venue"], row["history_rows"])
                for s in trial["streams"]
                for row in s["events"]
                if start <= row["ns"] <= end and "history_rows" in row
            )
            seq_rows = obs.row_seqs if len(obs.row_seqs) == len(obs.rows) else []
            wire_history_attempts = [
                (ns, name, seq, code)
                for ns, name, seq, code, _ in seq_rows
                if start <= ns <= end and code in (8, 10)
            ]
            received_history = Counter(
                (sources.get(name), ns, KINDS[code][0], obs.receipts[(name, seq)][1])
                for ns, name, seq, code in wire_history_attempts
                if (name, seq) in obs.receipts and obs.receipts[(name, seq)][0] <= finish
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
            # Cross-check explicit Arcus subaccount pool units against wire pool codes (1 vs 1000).
            expected_pool_units = Counter(
                (s["source"], row["ns"], row.get("pool_units", 1))
                for s in trial["streams"]
                for row in s["events"]
                if start <= row["ns"] <= end and row["venue"] == "arcus" and row["weight"] == 0
                and row["kind"] in ("order", "final_cancel")
            )
            received_pool_units = Counter(
                (sources.get(name), ns, ARCUS_POOLS[code][1])
                for ns, name, _seq, code, _w in seq_rows
                if start <= ns <= end and code in ARCUS_POOLS
            )
            if (expected_pool_units or received_pool_units) and expected_pool_units != received_pool_units:
                gaps.add("attempt_mismatch")
            order_frames = Counter(
                (ns, KINDS[code][0], weight)
                for ns, name, code, weight in obs.rows
                if sources.get(name) == 0 and code in ORDER_CODES.get(KINDS[code][0], ()) and start <= ns <= end
            )
            cancel_frames = Counter(
                (ns, KINDS[code][0], weight)
                for ns, name, code, weight in obs.rows
                if sources.get(name) == 0 and _is_final_cancel_frame(code, weight) and start <= ns <= end
            )
            combined_frames = Counter(
                (ns, KINDS[code][0], weight)
                for ns, name, code, weight in obs.rows
                if sources.get(name) == 0
                and (code in ORDER_CODES.get(KINDS[code][0], ()) or _is_final_cancel_frame(code, weight))
                and start <= ns <= end
            )
            required_orders = Counter(
                (r["ns"], r["venue"], r["weight"])
                for s in trial["streams"] if s["source"] == 0
                for r in s["events"] if r["kind"] == "order" and start <= r["ns"] <= end
            )
            required_cancels = Counter(
                (r["ns"], r["venue"], r["weight"])
                for s in trial["streams"] if s["source"] == 0
                for r in s["events"] if r["kind"] == "final_cancel" and start <= r["ns"] <= end
            )
            if (
                (required_orders - order_frames)
                or (required_cancels - cancel_frames)
                or ((required_orders + required_cancels) - combined_frames)
            ):
                gaps.add("missing_action")
        if gaps:
            result["status"] = "INCOMPLETE_EVIDENCE"
            result["coverage_gaps"][case] = sorted(gaps)
    return result


def receive(listener: socket.socket, obs: Observation) -> None:
    frame, control, flags, _ = listener.recvmsg(FRAME.size, socket.CMSG_SPACE(CRED.size))
    pids = [CRED.unpack(data)[0] for level, kind, data in control
            if level == socket.SOL_SOCKET and kind == vars(socket)["SCM_CREDENTIALS"] and len(data) == CRED.size]
    if flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) or len(pids) != 1:
        obs.errors["missing_credentials_or_truncated"] += 1
        return
    obs.accept(pids[0], frame, time.monotonic_ns())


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


def collect(path: Path, seconds: int, *, maintenance: bool = False) -> tuple[Observation, int]:
    if not path.is_absolute() or not 1 <= seconds <= 3600 or path.parent.resolve() != path.parent:
        raise ValueError("invalid parameters")
    directory = path.parent.stat()
    if directory.st_uid != os.geteuid() or directory.st_mode & 0o027:
        raise ValueError("need private socket directory")
    roster = inventory(maintenance=maintenance)
    names = members(roster)
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as listener:
        listener.setsockopt(socket.SOL_SOCKET, vars(socket)["SO_PASSCRED"], 1)
        start_ns = time.monotonic_ns()
        listener.bind(str(path))  # Never replace an existing file.
        identity = path.lstat()
        try:
            path.chmod(0o600)
            identity = _align_socket_group(path, identity, directory.st_gid)
            path.chmod(0o620)
            obs = Observation(names, start_ns)
            _record_spread_funding_errors(obs, roster, names)
            if maintenance:
                # External-only measures cannot prove runner load, even with perfect delivery.
                obs.errors["runner_not_observed"] += 1
            end = obs.start + seconds * 1_000_000_000
            next_check = obs.start
            while (now := time.monotonic_ns()) < end:
                if now >= next_check:
                    if maintenance:
                        check_runner_stopped()
                    if members(roster) != names:
                        obs.errors["roster_change"] += 1
                        break
                    next_check = now + 2_000_000_000
                listener.settimeout(min(1.0, (end - now) / 1_000_000_000))
                try:
                    receive(listener, obs)
                except TimeoutError:
                    continue
            finished = time.monotonic_ns()
            if inventory(maintenance=maintenance) != roster or members(roster) != names:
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
