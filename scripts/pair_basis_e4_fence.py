"""Explain a failed Arcus stop from the retained local receiver files alone.

The bound assumes the E4 workload, without assuming a particular slot ordering.
It is conditional on the observed prefix. No terminal, account, supervisor,
capacity, provenance or trading approval can be established by this tool.
"""

from __future__ import annotations

import argparse
from pathlib import Path

if __package__:
    from . import pair_basis_e4_archive as archive
    from . import pair_basis_e4_boundaries as boundaries
    from . import pair_basis_e4_collector as meter
    from . import pair_basis_e4_orders as orders
    from . import pair_basis_e4_reaudit as replay
    from . import pair_basis_e4_witness as witness
    from .pair_basis_evidence import canonical, natural, require
    from .pair_basis_stop_capacity import PRIMARY_BUCKETS, SLOTS
else:
    import pair_basis_e4_archive as archive
    import pair_basis_e4_boundaries as boundaries
    import pair_basis_e4_collector as meter
    import pair_basis_e4_orders as orders
    import pair_basis_e4_reaudit as replay
    import pair_basis_e4_witness as witness
    from pair_basis_evidence import canonical, natural, require
    from pair_basis_stop_capacity import PRIMARY_BUCKETS, SLOTS

PARTS = ("meter", "orders", "http", "witness")


def _runner_prefix(record: dict, begin: int, end: int) -> dict:
    """Cover every runner attempt from the last quiet pre-handler pulse.

    A failed exit may leave no final AE45 or successful systemd status. Never
    manufacture either one. The chain verifier still requires both.
    """
    raw, diag = record["window"], record["diagnostics"]
    require(record["schema"] == meter.SCHEMA_V2 and record["live_authorized"] is False)
    require(record["status"] == "INCOMPLETE_EVIDENCE" and diag["clock"] == "CLOCK_MONOTONIC")
    require(raw["sources"] == list(range(len(record["source_map"]))) and len(diag["sources"]) == len(raw["sources"]))
    require(diag["unverified_tails"] == len(raw["sources"]))
    require(raw["start_ns"] < begin < end <= raw["end_ns"])
    require(len(raw["frames"]) <= 2 * meter.MAX_ATTEMPTS)
    require(natural(diag["identity_checks"]) >= 2 and diag["kernel_drops"] in (None, 0))
    runner = diag["sources"][0]
    require(natural(runner["source"], zero=True) == 0 and runner["config_unverified"] is False)
    require(boundaries.HEX64.fullmatch(runner["epoch_digest"]))
    require(runner["epoch_digest"] == diag["runner_epoch_digest"])
    require(boundaries.HEX64.fullmatch(diag["boot_domain"]))
    pulses = boundaries._pulses(record)
    boundaries.check_observed_sources(record, pulses)
    before = [p for p in pulses[0] if p.phase == 1 and p.ns < begin and not p.pending]
    require(before, "no_runner_anchor")
    anchor = before[-1]
    observed, _ = replay._window(dict(raw, faults=[], errors=0))
    require(set(observed.errors) <= {"missing_prefix"})
    # A failed runner can leave an unverified exit or an identity warning.
    # Account for these explicitly. Never discard other collector faults.
    expected_errors = dict(observed.errors)
    if runner["process_unstable"] is True:
        expected_errors["producer_changed_or_exited"] = 1
        # collect() checks on the main loop and once more at close, or
        # only at close if the process failed at the end of the window.
        checkpoints = natural(diag["errors"]["checkpoint_failed"])
        require(checkpoints <= 2 and diag["runner_exit_ns"] is None)
        expected_errors["checkpoint_failed"] = checkpoints
    if diag["runner_exit_ns"] is None:
        expected_errors["runner_exit_unverified"] = 1
    require(diag["errors"] == expected_errors)
    require(natural(raw["errors"]) == len(raw["sources"]) + sum(expected_errors.values()))
    require(len(observed.rows) + len(observed.receipts) == len(raw["frames"]))
    require(observed.last["0"] == (runner["last_seq"], runner["last_attempt_ns"]))
    # Reuse the same counter, clock and pending-history checks as the full
    # reader. The upper bound is the last received attempt only. It is not
    # a producer-sealed end and cannot demonstrate the absence of a tail.
    require(runner["last_attempt_ns"] <= end and runner["last_seq"] > anchor.seq)
    require(all(p.failures == anchor.failures for p in pulses[0] if anchor.ns < p.ns <= end))
    runner_only = dict(raw, sources=[0], frames=[f for f in raw["frames"] if f["source"] == 0])
    bounds = {0: dict(start_ns=anchor.ns, end_ns=end, lo_seq=anchor.seq, hi_seq=runner["last_seq"])}
    prefix = boundaries._counter_interval(runner_only, {0: pulses[0]}, bounds)
    return {seq: (ns, code) for ns, _, seq, code, _ in prefix.row_seqs if ns >= begin}


def _bound(groups: dict, attempts: dict, headers: dict, cut: witness.Witness) -> dict:
    """Count distinct Arcus primaries up to and including the fenced one."""
    parent = cut.parent_seq
    require(cut.leg == 0 and groups[parent][0][4] == 12)
    require({seq for seq, (_, kind) in attempts.items() if kind == 12}
            == {seq for seq, group in groups.items() if group[0][4] == 12})
    # Every earlier Arcus order must be a scoped placement. An unbound
    # action could otherwise change the numerator, even on a failed stop.
    for seq, group in groups.items():
        if group[0][4] == 12:
            require(headers[seq].scope == witness.PLACEMENT and headers[seq].leg == 0)
    arcus: set[int] = set()
    hl: set[int] = set()
    for seq in sorted(groups):
        if seq > parent:
            break
        _, _, _, _, code, slot, leg, _, _ = groups[seq][0]
        if leg == 0:
            (arcus if code == 12 else hl).add(slot)
    require(not arcus.intersection(hl))
    remaining = PRIMARY_BUCKETS["arcus"] - len(arcus)
    require(remaining >= 0 and len(hl) <= PRIMARY_BUCKETS["hl"])
    # Count the disputed primary only once, including a second reduction
    # of an intact partial pair. Assume *all* other domains can succeed.
    ceiling = len(SLOTS) - remaining - 1
    return dict(
        trigger=("placement" if cut.scope == witness.PLACEMENT else
                 "recovery_receipt" if groups[parent][1][1] == 2 else "direct_receipt"),
        arcus_primary_slots_through_trigger=len(arcus),
        other_arcus_slots_blocked=remaining,
        slot_ceiling_with_open_intent=ceiling,
        slot_ceiling_if_current_pair_independently_closed=ceiling + 1,
        claimed_terminal_after_fence=groups[parent][-1][1] in (5, 6),
        subsequent_arcus_submissions=sum(seq > parent and group[0][4] == 12 for seq, group in groups.items()),
        dependent_hedges_after_trigger=sum(
            seq > parent and group[0][5:7] == (cut.slot, 1) for seq, group in groups.items()
        ),
    )


def diagnose(record: dict) -> dict:
    """Join the failed window, with no dependency on a successful exit file."""
    require(set(record) == set(PARTS))
    marks, groups = orders._events(record["orders"])
    # The AE44 callback is only a local anchor for this diagnostic. It is
    # never used as the independent signal or as an end-of-stop timestamp.
    begin = marks[0][0]
    end = min(natural(side["end_ns"]) for side in (
        record["meter"]["window"], record["orders"], record["http"], record["witness"],
    ))
    frames = _runner_prefix(record["meter"], begin, end)
    counts = witness.compare(record, begin, end, frames)
    require(not counts["pending_at_stop"] and not counts["late_429"] and not counts["deadline_recovery_reads"])
    headers = witness.replay(record["witness"])
    limited = [r for r in headers.values() if r.status == 429 and begin <= r.attempt_ns <= end]
    # No attribution by timestamp proximity. More than one 429 could
    # include an earlier or racing fence affecting the supposed first cut.
    require(len(limited) == 1 and limited[0].scope in (witness.PLACEMENT, witness.RECEIPT))
    evidence = _bound(groups, frames, headers, limited[0])
    diag = record["meter"]["diagnostics"]
    return dict(
        schema="pair_basis_e4_fence_diagnostic_v1",
        status="INCOMPLETE_EVIDENCE",
        conditional_on_initial_paired_slots=len(SLOTS),
        conditional_on_arcus_primary_slots=PRIMARY_BUCKETS["arcus"],
        collector_reported_errors=bool(diag["errors"]),
        runner_unstable=diag["sources"][0]["process_unstable"] is not False,
        flat_verified=False,
        provenance_verified=False,
        live_authorized=False,
        **evidence,
    )


def review(path: Path) -> dict:
    with archive._snapshot(path) as read:
        return diagnose({part: read(f"rate_limit.{part}.json") for part in PARTS})


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", required=True, type=Path)
    args = parser.parse_args()
    try:
        print(canonical(review(args.archive)))
    except (ValueError, LookupError, ArithmeticError, TypeError, AttributeError, RecursionError, OSError):
        print('{"status":"unavailable","live_authorized":false}')
        return 2
    # Even an internally coherent diagnosis can only describe a blocked stop.
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
