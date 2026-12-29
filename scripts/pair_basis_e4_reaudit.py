"""Offline cross-check of separately retained, redacted stop and meter records.

No sockets, discovery, accounts or new captures. This reader cannot attest
source provenance, reconstruct an absent frame or authorize an operation.
"""

from __future__ import annotations

from collections import Counter

if __package__:
    from .pair_basis_egress import FRAME, Observation, audit_observations
    from .pair_basis_evidence import natural, require, run_stdin
    from .pair_basis_stop_capacity import CASES
else:
    from pair_basis_egress import FRAME, Observation, audit_observations
    from pair_basis_evidence import natural, require, run_stdin
    from pair_basis_stop_capacity import CASES

SCHEMA = "pair_basis_e4_reaudit_v1"


def _window(raw: dict) -> tuple[Observation, int]:
    require(set(raw) == {"sources", "start_ns", "end_ns", "errors", "frames", "faults"})
    start = natural(raw["start_ns"], zero=True)
    end = natural(raw["end_ns"])
    require(start < end and isinstance(raw["sources"], list))
    # Synthetic keys route already-attributed source numbers back through
    # exactly the same frame, sequence and receipt validation as collect().
    roster = {("", natural(src, zero=True)): str(src) for src in raw["sources"]}
    require(len(roster) == len(raw["sources"]))
    obs = Observation(roster, start)
    if natural(raw["errors"], zero=True):
        obs.errors["collector_error"] += 1
    require(isinstance(raw["frames"], list))
    previous = start
    for frame in raw["frames"]:
        require(set(frame) == {"source", "received_ns", "frame_hex"})
        source = natural(frame["source"], zero=True)
        received = natural(frame["received_ns"])
        require(previous <= received <= end, "collector_clock")
        previous = received
        token = frame["frame_hex"]
        require(isinstance(token, str) and len(token) == 2 * FRAME.size)
        obs.accept(source, bytes.fromhex(token), received)
    return obs, end


def _closed_order(trial: dict, rows: dict, order: dict, event: dict) -> bool:
    """Reconcile the disputed quantity using only observed, terminal fills.

    Counts are normalized integer parts on one common scale per chain.
    A later account snapshot cannot close a missing order terminal.
    """
    proofs = event.get("terminals")
    if not isinstance(proofs, list) or not proofs:
        return False
    verify_start = min(
        (r["ns"] for r in rows.values() if r["kind"] == "final_verify"),
        default=trial["verified_ns"],
    )
    later = iter(
        row
        for row in rows.values()
        if row["kind"] == "order" and row["seq"] > order["seq"] and row["slot"] == order["slot"]
    )
    current = order
    remaining = 0
    for i, proof in enumerate(proofs):
        require(set(proof) == {"seq", "terminal_ns", "requested_parts", "filled_parts"})
        if not current or natural(proof["seq"]) != current["seq"]:
            return False
        at = natural(proof["terminal_ns"])
        if not current["ns"] <= at < verify_start:
            return False
        if current["leg"] == "primary" and current.get("terminal_proof_ms") != (at - trial["stop_ns"]) // 1_000_000:
            return False
        qty = natural(proof["requested_parts"])
        filled = natural(proof["filled_parts"], zero=True)
        if i == 0:
            remaining = qty
            if event["observed_ns"] > at:
                return False
            if event["outcome"] == "partial_fill" and not 0 < filled < qty:
                return False
        if filled > qty or qty > remaining:
            return False
        remaining -= filled
        following = next(later, None)
        if following and following["ns"] <= at:
            return False
        # Never infer rejection from a 429 or count a same-domain resubmit
        # as a recovery. A terminal full fill can close the original order.
        if event["outcome"] == "http_429" and remaining:
            return False
        while following and following["leg"] != order["leg"]:
            following = next(later, None)
        current = following
    return remaining == 0


def _witnessed(trial: dict, faults: list) -> bool:
    """Match the supervisor's outcomes to source-zero requests and terminals."""
    rows = {
        row["seq"]: row
        for stream in trial["streams"]
        if stream["source"] == 0
        for row in stream["events"]
        if trial["stop_ns"] <= row["ns"] <= trial["verified_ns"]
    }
    expected = Counter((seq, row["ns"], row["fault"]) for seq, row in rows.items() if "fault" in row)
    require(isinstance(faults, list))
    seen: Counter[tuple[int, int, str]] = Counter()
    for event in faults:
        seq = natural(event["seq"])
        ns = natural(event["attempt_ns"])
        at = natural(event["observed_ns"])
        outcome = event["outcome"]
        if outcome not in ("lost_receipt", "http_429", "timeout", "partial_fill"):
            return False
        row = rows.get(seq)
        if not row or row["ns"] != ns or not ns <= at <= trial["verified_ns"]:
            return False
        keys = {"seq", "attempt_ns", "observed_ns", "outcome"}
        if row["kind"] == "order":
            if not _closed_order(trial, rows, row, event):
                return False
            keys.add("terminals")
        elif row["kind"] != "runner" or outcome not in ("http_429", "timeout"):
            return False
        if outcome == "http_429" and any(
            r["kind"] == "order" and r["venue"] == row["venue"] and r["seq"] > seq and r["ns"] >= at
            for r in rows.values()
        ):
            return False
        require(set(event) == keys)
        seen[seq, ns, "rate_limit" if outcome == "http_429" else outcome] += 1
    return seen == expected


def reaudit(data: dict) -> dict:
    require(set(data) == {"schema", "capture", "windows"} and data["schema"] == SCHEMA)
    capture = data["capture"]
    raw = data["windows"]
    require(isinstance(raw, dict) and set(raw) <= set(CASES))
    sources = {str(src): natural(src, zero=True) for src in capture["sources"]}
    windows = {case: _window(window) for case, window in raw.items()}
    report = audit_observations(capture, sources, windows)
    for case, window in raw.items():
        if not _witnessed(capture["trials"][case], window["faults"]):
            report["coverage_gaps"][case].append("fault_witness_mismatch")
            report["status"] = "INCOMPLETE_EVIDENCE"
    consistent = [
        name
        for name in CASES
        if name in report["results"] and not report["results"][name]["gaps"] and not report["coverage_gaps"][name]
    ]
    return dict(report, consistent_cases=consistent, provenance_verified=False)


if __name__ == "__main__":
    raise SystemExit(run_stdin(reaudit))
