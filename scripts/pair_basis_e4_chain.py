"""Offline comparison of a supervisor capture, kernel-attributed meters and local journals.

No case can be generated from a scenario name, a heartbeat or the absence of a
response. A consistent result still requires independent provenance review.
"""

from __future__ import annotations

from collections import Counter, defaultdict
from fractions import Fraction
from math import gcd

if __package__:
    from . import pair_basis_e4_boundaries as boundaries
    from . import pair_basis_e4_collector as meter
    from . import pair_basis_e4_http as headers
    from . import pair_basis_e4_orders as orders
    from . import pair_basis_e4_reaudit as review
    from . import pair_basis_e4_timing as timing
    from . import pair_basis_e4_witness as witness
    from .pair_basis_evidence import HEX64, natural, require, run_stdin
    from .pair_basis_stop_capacity import CASES
else:
    import pair_basis_e4_boundaries as boundaries
    import pair_basis_e4_collector as meter
    import pair_basis_e4_http as headers
    import pair_basis_e4_orders as orders
    import pair_basis_e4_reaudit as review
    import pair_basis_e4_timing as timing
    import pair_basis_e4_witness as witness
    from pair_basis_evidence import HEX64, natural, require, run_stdin
    from pair_basis_stop_capacity import CASES

SCHEMA = "pair_basis_e4_chain_v1"
SCHEMA_V2 = "pair_basis_e4_chain_v2"
SCHEMA_V3 = "pair_basis_e4_chain_v3"


def _match_journal(journal: dict, rows: dict, groups: dict) -> dict:
    require(
        set(journal)
        == {
            "schema",
            "config_verified",
            "clean_slots",
            "orders",
            "runner_epoch_digest",
            "boot_domain",
            "anchor_ns",
            "exit_ns",
            "sessions_digest",
            "venue_buckets",
        }
    )
    require(HEX64.fullmatch(journal["sessions_digest"]))
    require(len(journal["venue_buckets"]) == 38)
    require(journal["schema"] == "pair_basis_e4_journal_v1" and journal["config_verified"] is True)
    require(natural(journal["clean_slots"]) == 38 and isinstance(journal["orders"], list))
    by_slot = defaultdict(list)
    for item in journal["orders"]:
        require(set(item) == {"slot", "leg", "requested_parts", "filled_parts"})
        idx = natural(item["slot"], zero=True)
        require(idx < 38 and item["leg"] in ("primary", "hedge"))
        by_slot[idx].append(item)
    require(set(by_slot) == set(range(38)))
    quantities = {}
    for idx, items in by_slot.items():
        slot_orders = [r for r in rows.values() if r["kind"] == "order" and r["slot"] == idx]
        require({r["leg"] for r in slot_orders} == {"primary", "hedge"})
        units = {"primary": 0, "hedge": 0}
        for item, row in zip(items, slot_orders, strict=True):
            seq = row["seq"]
            require(row["leg"] == item["leg"])
            qty = natural(item["requested_parts"])
            filled = natural(item["filled_parts"], zero=True)
            require(journal["venue_buckets"][idx][row["leg"]] == row["venue"])
            units[row["leg"]] = gcd(units[row["leg"]], qty, filled)
            terminal = groups[seq][-1]
            require(qty * terminal[8] == filled * terminal[7])
            quantities[seq] = qty
        require(set(units.values()) == {1})
    return quantities


def _inventory_between(reads: list, primary: str, lower: int, upper: int) -> bool:
    # HL legs may share a snapshot. A matching request class alone does not
    # prove the response contents, account or market.
    counts = Counter((venue, key) for at, until, venue, key in reads if lower < at and until < upper)
    return all(
        counts[venue, meter.wire.ACCOUNT_READ[venue]] >= (2 if venue == "arcus" else 1)
        and counts[venue, meter.wire.OPEN_ORDERS_READ[venue]] >= 1
        for venue in {"hl", primary}
    )


def _read_gap(rows: dict, groups: dict, record: dict, frames: dict, begin: int, cancel: int) -> str | None:
    """Enforce minimum physical reads, never infer account identity or headroom.

    Rust emits phase 6 before fresh_stop_positions. Recovery must then
    recheck both legs, even after the last hedge. A residual pair needs its
    own inventory check after the new Arcus pool read. Never borrow the
    final sweep, an earlier slot's reads or the original receipt lookup.
    """
    responses = headers.replay(record["http"])
    previous = begin
    completed = None
    reads = []
    prior_slot = None
    recovery_primary = None
    for seq, row in rows.items():
        if row["kind"] == "order":
            if recovery_primary and not _inventory_between(reads, recovery_primary, previous, row["ns"]):
                return "missing_recovery_inventory"
            if row["venue"] == "arcus" and (completed is None or completed >= row["ns"]):
                return "missing_arcus_pool_read"
            if row["leg"] == "primary" and prior_slot == row["slot"]:
                lower = completed if row["venue"] == "arcus" else previous
                if lower is None or not _inventory_between(reads, row["venue"], lower, row["ns"]):
                    return "missing_residual_inventory"
            previous, completed, prior_slot = groups[seq][-1][0], None, row["slot"]
            recovery_primary = (
                record["journal"]["venue_buckets"][prior_slot]["primary"] if groups[seq][-1][1] == 6 else None
            )
            reads.clear()
        elif row["kind"] == "runner" and previous < row["ns"] < cancel:
            until = row["ns"]
            if row["venue"] == "arcus":
                response = responses[seq]
                if response.endpoint == 5 and recovery_primary:
                    if not _inventory_between(reads, recovery_primary, previous, row["ns"]):
                        return "missing_recovery_inventory"
                    recovery_primary = None
                # HTTP 200 only covers the headers. A timed-out body
                # cannot establish pool capacity or inventory.
                if response.status != 200 or row.get("fault"):
                    continue
                until = response.observed_ns
                if response.endpoint == 5 and (completed is None or until < completed):
                    completed = until
                if response.endpoint != 3:
                    continue
            elif row.get("fault"):
                continue
            reads.append((row["ns"], until, row["venue"], (frames[seq][1], row["weight"])))
    if recovery_primary and not _inventory_between(reads, recovery_primary, previous, cancel):
        return "missing_recovery_inventory"
    return None


def _execution_gap(groups: dict, quantities: dict) -> str | None:
    """Match the serial live portfolio pass, including one possible residual pair.

    AE43 normalizes each order separately. The already matched journal gives
    the common quantity scale within a leg, but not across different legs.
    Its slot is the original portfolio index. The runner sorts by risk before
    dispatch, so only contiguity is observable here. Ranking would also need
    independently bound pre-dispatch positions and notionals.
    """
    slots = defaultdict(list)
    previous_slot, previous_terminal = -1, -1
    for seq, group in sorted(groups.items()):
        terminal_ns, phase, _, attempt_ns, _, slot, leg, qty, fill = group[-1]
        if not fill:
            return "zero_fill_stop_order"
        if previous_terminal >= attempt_ns:
            return "overlapping_stop_orders"
        if slot != previous_slot and slot in slots:
            return "unreachable_stop_order_sequence"
        previous_slot, previous_terminal = slot, terminal_ns
        requested = quantities[seq]
        # _match_journal already verified this exact fraction against the fill.
        slots[slot].append((leg, phase, requested, requested * fill // qty))

    for steps in slots.values():
        legs = [step[0] for step in steps]
        if legs == [0, 1] and all(q == f for _, _, q, f in steps):
            continue
        # Only a synchronous partial primary followed by a synchronous full
        # hedge can trigger a second pair. No standalone hedge retry exists.
        if legs != [0, 1, 0, 1] or any(step[1] != 5 for step in steps[:2]):
            return "unreachable_stop_order_sequence"
        _, _, requested, filled = steps[0]
        if filled >= requested or any(q != f for _, _, q, f in steps[1:]):
            return "unreachable_stop_order_sequence"
        first_hedge, residual, final_hedge = (step[2] for step in steps[1:])
        if requested - filled != residual or first_hedge * residual != final_hedge * filled:
            return "residual_quantity_mismatch"
    return None


def _compare_outcomes(faults: list, rows: dict, groups: dict, quantities: dict) -> None:
    for seq, group in groups.items():
        fault = rows[seq].get("fault")
        _, phase, *_, qty, fill = group[-1]
        if fault == "partial_fill":
            require(0 < fill < qty)
        else:
            require(not 0 < fill < qty, "unreported_partial")
        if phase == 6:
            require({2: "lost_receipt", 3: "timeout", 4: "rate_limit"}[group[1][1]] == fault)
        else:
            require(fault in (None, "partial_fill"))
    for event in faults:
        seq = natural(event["seq"])
        if rows[seq]["kind"] != "order":
            continue
        group = groups[seq]
        require(natural(event["observed_ns"]) <= group[1][0])
        scale = None
        for proof in event["terminals"]:
            k = natural(proof["seq"])
            terminal = groups[k][-1]
            require(natural(proof["terminal_ns"]) == terminal[0])
            qty = natural(proof["requested_parts"])
            filled = natural(proof["filled_parts"], zero=True)
            require(qty * terminal[8] == filled * terminal[7])
            # Matching each reduced fraction cannot prove that retries covered
            # the residual. Require the journal's common scale across retries.
            ratio = Fraction(qty, quantities[k])
            require(scale in (None, ratio))
            scale = ratio


def _runner_frames(window: dict, start: int, end: int) -> dict:
    frames = {}
    for f in window["frames"]:
        if natural(f["source"], zero=True) != 0:
            continue
        raw_hex = f["frame_hex"]
        require(len(raw_hex) == 2 * meter.wire.FRAME.size)
        blob = bytes.fromhex(raw_hex)
        require(len(blob) == meter.wire.FRAME.size)
        magic, seq, ns, code, _ = meter.wire.FRAME.unpack(blob)
        if magic == b"AE41" and start <= ns <= end:
            require(seq not in frames and ns <= natural(f["received_ns"]) <= window["end_ns"])
            frames[seq] = ns, code
    return frames


def _has_arcus_final_reads(trial: dict, frames: dict) -> bool:
    """Check the minimum physical reads after matching attempts and headers.

    One account and fence can serve all slots. The cancel sweep's listing
    cannot serve the next fence. These classes still cannot identify which
    account was read or distinguish positions from a second summary.
    """
    runner, = [stream for stream in trial["streams"] if stream["source"] == 0]
    counts = Counter(
        (row["kind"], (frames[row["seq"]][1], row["weight"]))
        for row in runner["events"]
        if row["venue"] == "arcus" and trial["stop_ns"] <= row["ns"] <= trial["verified_ns"]
    )
    listing = meter.wire.OPEN_ORDERS_READ["arcus"]
    return (counts["final_cancel", listing] >= 1
            and counts["final_verify", meter.wire.ACCOUNT_READ["arcus"]] >= 2
            and counts["final_verify", listing] >= 1)


def _join(trial: dict, record: dict, frames: dict, *, live_execution: bool) -> tuple[dict, str | None, bool]:
    require(set(record) - {"http", "witness", "timing"} == {"meter", "orders", "journal", "faults"})
    raw, side, journal = record["meter"], record["orders"], record["journal"]
    diag, window = raw["diagnostics"], raw["window"]
    marks, groups = orders.replay(side)
    begin, cancel, verify, clean = marks
    start, end = trial["stop_ns"], trial["verified_ns"]
    require(side["boot_domain"] == diag["boot_domain"] and side["runner_epoch_digest"] == diag["runner_epoch_digest"])
    require(all(journal[k] == diag[k] for k in ("boot_domain", "runner_epoch_digest")))
    require(natural(journal["exit_ns"]) == diag["runner_exit_ns"] and natural(journal["anchor_ns"]) < start)
    require(side["start_ns"] <= start <= begin < clean <= end <= side["end_ns"])
    require(clean // 1000 <= natural(diag["runner_exit_ns"]) // 1000 <= window["end_ns"] // 1000)
    (runner,) = [s for s in trial["streams"] if s["source"] == 0]
    rows = {r["seq"]: r for r in runner["events"] if start <= r["ns"] <= end}
    require(set(groups) == {seq for seq, r in rows.items() if r["kind"] == "order"})
    require(set(rows) == set(frames))
    last = {}
    for seq, row in rows.items():
        ns, code = frames[seq]
        require(row["ns"] == ns)
        if row["kind"] == "final_cancel":
            require(cancel <= ns < verify)
        elif row["kind"] == "final_verify":
            require(verify <= ns <= clean)
        elif row["kind"] == "order":
            key = row["slot"]
            group = groups[seq]
            require(group[0][3:7] == (ns, code, key, int(row["leg"] == "hedge")))
            require(code == (2 if row["venue"] == "hl" else 12))
            require(last.get(key, 0) < ns, "dependent_write_before_terminal")
            last[key] = group[-1][0]
            if row["leg"] == "primary":
                require(row["terminal_proof_ms"] == (last[key] - start) // 1_000_000)
        else:
            # No unaccounted Arcus order may hide among ordinary reads.
            require(code != 12 and ns <= clean)
    quantities = _match_journal(record["journal"], rows, groups)
    _compare_outcomes(record["faults"], rows, groups, quantities)
    methods = headers.cross_check(record, start, end, marks, rows, frames, groups) if "http" in record else {}
    gap = _execution_gap(groups, quantities) if live_execution else None
    if live_execution and not gap and "http" in record:
        gap = _read_gap(rows, groups, record, frames, begin, cancel)
    # AE43 phase 3 is expiration of timeout_at(send_deadline), not a
    # venue transport error (phase 2). For the 38-slot runner even the
    # first primary reserves only 750 ms for proof and 2 x 750 ms for
    # the hedge from the 65 s write budget. See pair_basis_shutdown_proof.
    earliest_deadline = start + 62_750_000_000
    premature = live_execution and any(
        len(group) >= 2 and group[1][1] == 3 and group[1][0] < earliest_deadline for group in groups.values()
    )
    return methods, gap, premature


def _reused_identities(records: dict) -> dict[str, list[str]]:
    """Count claims before rejecting any missing peer or failed join.

    One lifetime can legitimately appear on all receiver channels of a
    single trial. It cannot appear in another trial, even if only one of
    that trial's receivers survived. A claim may block, never prove.
    """
    owners: dict[tuple[str, str], set[str]] = defaultdict(set)

    def claim(item, field: str, gap: str, case: str) -> None:
        value = item.get(field) if isinstance(item, dict) else None
        if isinstance(value, str) and HEX64.fullmatch(value):
            owners[gap, value].add(case)

    for case, record in records.items():
        if not isinstance(record, dict):
            continue
        claim(record.get("journal"), "sessions_digest", "reused_journal_session", case)
        claim(record.get("timing"), "invocation_digest", "reused_supervisor_invocation", case)
        for part in ("orders", "journal", "http", "witness", "timing"):
            claim(record.get(part), "runner_epoch_digest", "reused_runner_epoch", case)
        raw = record.get("meter")
        diag = raw.get("diagnostics") if isinstance(raw, dict) else None
        if isinstance(diag, dict):
            claim(diag, "runner_epoch_digest", "reused_runner_epoch", case)
            sources = diag.get("sources")
            if isinstance(sources, list):
                for state in sources:
                    if isinstance(state, dict) and type(state.get("source")) is int and state["source"] == 0:
                        claim(state, "epoch_digest", "reused_runner_epoch", case)
    problems: dict[str, set[str]] = defaultdict(set)
    for (gap, _), cases in owners.items():
        if len(cases) > 1:
            for case in cases:
                problems[case].add(gap)
    return {case: sorted(gaps) for case, gaps in problems.items()}


def audit(data: dict) -> dict:
    require(set(data) == {"schema", "capture", "records"} and data["schema"] in (SCHEMA, SCHEMA_V2, SCHEMA_V3))
    strict = data["schema"] in (SCHEMA_V2, SCHEMA_V3)
    timed = data["schema"] == SCHEMA_V3
    capture, records = data["capture"], data["records"]
    trials = capture["trials"]
    require(isinstance(records, dict) and set(records) <= set(trials) <= set(CASES))
    v2 = capture["schema"] == "pair_basis_stop_capture_v2"
    require(not strict or v2)
    windows, methods = {}, {}
    reuse = _reused_identities(records)
    rate = records.get("rate_limit")
    missing_http = capture["origin"] == "observed" and (not isinstance(rate, dict) or "http" not in rate)
    http_counts, stage_gaps = {}, []
    final_read_gaps = set()
    premature_deadlines = set()
    execution_gaps = {}
    witness_counts, witness_gaps = {}, {}
    times, timing_gaps = {}, {}
    errors = (ValueError, LookupError, ArithmeticError, TypeError, AttributeError, RecursionError)
    for name, record in records.items():
        try:
            trial = trials[name]
            if name == "rate_limit" and missing_http:
                continue
            start, end = natural(trial["stop_ns"]), natural(trial["verified_ns"])
            frames = _runner_frames(record["meter"]["window"], start, end)
            if name == "rate_limit" and "http" in record:
                http_counts = headers.count_429(record, start, end, frames)
            if "witness" in record:
                witness_gaps[name] = "inconsistent_http_witness"
                witness_counts[name] = witness.compare(record, start, end, frames)
                evidence = witness_counts[name]
                if evidence["pending_at_stop"]:
                    witness_gaps[name] = "pending_http_at_stop"
                elif evidence["late_429"] or (
                    name != "rate_limit" and any(evidence[k] for k in ("placement_429", "receipt_429", "unbound_429"))
                ):
                    witness_gaps[name] = "unexpected_http_429"
                elif evidence["direct_fills_without_receipt"]:
                    witness_gaps[name] = "unverified_direct_arcus_terminal"
                elif timed and capture["origin"] == "observed" and evidence["deadline_recovery_reads"]:
                    witness_gaps[name] = "unreachable_arcus_timeout_binding"
                elif timed and capture["origin"] == "observed" and evidence["recoveries_without_receipt"]:
                    witness_gaps[name] = "unverified_arcus_recovery_terminal"
                else:
                    del witness_gaps[name]
            elif strict:
                witness_gaps[name] = "missing_http_witness"
            if strict or "witness" in record:
                require(set(trial).isdisjoint(trial["summary"]), "ambiguous_stop_summary")
            live_execution = timed and capture["origin"] == "observed"
            methods[name], gap, premature = _join(trial, record, frames, live_execution=live_execution)
            if premature:
                premature_deadlines.add(name)
            if gap:
                execution_gaps[name] = gap
            if live_execution and not _has_arcus_final_reads(trial, frames):
                final_read_gaps.add(name)
            if strict or "timing" in record:
                if timing.completion_upper(record) >= start + timing.VERIFY_NS:
                    timing_gaps[name] = "late_independent_completion"
                elif "timing" in record:
                    timing_gaps[name] = "inconsistent_supervisor_timing"
                    times[name] = timing.compare(trial, record)
                    del timing_gaps[name]
                elif timed:
                    timing_gaps[name] = "missing_supervisor_timing"
            if v2:
                # The v2 boundary reader checks the roster and every AE45
                # declaration together, after validating the original frames.
                windows[name] = dict(record=record["meter"], faults=record["faults"])
            else:
                if capture["origin"] == "observed":
                    boundaries.check_observed_sources(record["meter"])
                windows[name] = meter.reaudit_window(
                    record["meter"], faults=record["faults"], lifecycle_proofs=trial["lifecycle_proofs"]
                )
        except errors:
            continue
    if v2:
        result = boundaries.audit_boundaries(dict(schema=boundaries.SCHEMA, capture=capture, windows=windows))
    else:
        result = review.reaudit(dict(schema=review.SCHEMA, capture=capture, windows=windows))
    if capture["origin"] == "observed" and http_counts:
        stage_gaps = headers.observed_stage_gaps(
            records["rate_limit"]["http"]["schema"], http_counts, witness_counts.get("rate_limit")
        )
    for name in trials:
        gap = None
        if name == "rate_limit" and missing_http:
            gap = "missing_http_evidence"
        elif name not in windows:
            gap = "missing_or_inconsistent_chain"
        gaps = [gap] if gap else []
        gaps.extend(reuse.get(name, []))
        if name in execution_gaps:
            gaps.append(execution_gaps[name])
        if name in final_read_gaps:
            gaps.append("missing_arcus_final_reads")
        if name in premature_deadlines:
            gaps.append("unreachable_portfolio_deadline")
        if name in witness_gaps:
            gaps.append(witness_gaps[name])
        elif strict and name not in witness_counts:
            gaps.append("missing_http_witness")
        if name in timing_gaps:
            gaps.append(timing_gaps[name])
        elif timed and name not in times:
            gaps.append("missing_supervisor_timing")
        if name == "rate_limit":
            gaps.extend(stage_gaps)
        if gaps:
            result["status"] = "INCOMPLETE_EVIDENCE"
            result["coverage_gaps"][name].extend(gaps)
            if name in result["consistent_cases"]:
                result["consistent_cases"].remove(name)
    counts = methods["rate_limit"] if "rate_limit" in result["consistent_cases"] else {}
    for method, stats in http_counts.items():
        stats["stage_bound"] = counts.get(method, 0)
        stats["stage_unbound"] = stats["headers"] - stats["stage_bound"]
    return dict(result, http_429_consistent=any(counts.values()), http_429_by_method=counts,
                http_429_diagnostics=http_counts, witness_diagnostics=witness_counts,
                timing_diagnostics=times, dispatch_priority_verified=False,
                provenance_verified=False, live_authorized=False)


if __name__ == "__main__":
    raise SystemExit(run_stdin(audit))
