"""Offline audit of the eight Tokyo external producers during a stopped-runner window.

Only an overlapping, independently bounded interval is reported. No attempt is
made to turn a maintenance capture into a portfolio stop or a capacity proof.
"""

from __future__ import annotations

from collections import Counter

if __package__:
    from . import pair_basis_e4_collector as collector
    from . import pair_basis_egress as wire
    from .pair_basis_e4_boundaries import _counter_interval, _pulses
    from .pair_basis_e4_reaudit import _window
    from .pair_basis_egress_history import charge, summarize
    from .pair_basis_evidence import HEX64, natural, require, run_stdin
    from .pair_basis_stop_capacity import RollingCharges
else:
    import pair_basis_e4_collector as collector
    import pair_basis_egress as wire
    from pair_basis_e4_boundaries import _counter_interval, _pulses
    from pair_basis_e4_reaudit import _window
    from pair_basis_egress_history import charge, summarize
    from pair_basis_evidence import HEX64, natural, require, run_stdin
    from pair_basis_stop_capacity import RollingCharges


SCHEMA = "pair_basis_maintenance_external_v1"
EXTERNAL = tuple(sorted([*collector.UNITS[1:], *(
    u + "/child-1" for u in collector.UNITS if u.startswith("aleph-perp-capture-")
)]))
MIN_OVERLAP = 300_000_000_000
MS = 1_000_000
ROLLING_MS = 60_000


def _schedule_gaps(seen: dict[str, set[tuple[int, int]]]) -> list[str]:
    """Distinguish proven quiet counters from missing expected background activity."""
    gaps = []
    for i, label in enumerate(EXTERNAL, 1):
        expected = set()
        if label == "aleph-tx-monitor":
            expected = {(1, 2), (4, 2)}
        elif label in ("aleph-perp-capture-crypto/child-1", "aleph-perp-capture-rwa/child-1"):
            expected = {(8, 0), (10, 0), (4, 20)}
        if not expected.issubset(seen[str(i)]):
            gaps.append(str(i))
    return gaps


def _check_input(record: dict) -> dict:
    require(set(record) == {
        "schema", "status", "runner_observed", "live_authorized", "boot_domain", "source_map", "sockets",
        "identity_stable", "errors", "invalid_boundaries", "boundaries", "window",
    })
    require(record["schema"] == SCHEMA and record["status"] == "INCOMPLETE_EVIDENCE")
    require(record["identity_stable"] is True and record["runner_observed"] is False)
    require(record["live_authorized"] is False and HEX64.fullmatch(record["boot_domain"]))
    require(natural(record["invalid_boundaries"], zero=True) == 0)
    raw = record["window"]
    require(set(raw) == {"sources", "start_ns", "end_ns", "frames"})
    mapping = {name: i for i, name in enumerate(EXTERNAL, 1)}
    require(record["source_map"] == mapping and all(type(i) is int for i in record["source_map"].values()))
    require(raw["sources"] == list(mapping.values()))
    require(record["sockets"] == {str(i): [True, True] for i in raw["sources"]}, "missing_hook")
    require(all(a is True and b is True for a, b in record["sockets"].values()))
    require(len(raw["frames"]) <= 2 * collector.MAX_ATTEMPTS)
    observed, _ = _window(dict(raw, faults=[], errors=0))
    require(not set(observed.errors) - {"missing_prefix"}, "frame_loss")
    require(record["errors"] == dict(observed.errors, runner_not_observed=1))
    require(all(natural(n) > 0 for n in record["errors"].values()))
    require(len(observed.rows) + len(observed.receipts) == len(raw["frames"]))
    require(len(observed.histories) == len(observed.receipts), "history_unresolved")
    return raw


def _check_fringes(raw: dict, pulses: dict, cuts: dict) -> None:
    """Validate pending declarations beyond the idle cuts without expanding those cuts."""
    leading: dict[int, list] = {src: [] for src in cuts}
    trailing: dict[int, list] = {src: [] for src in cuts}
    for frame in raw["frames"]:
        src = frame["source"]
        packet = wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))
        if packet[1] <= cuts[src]["lo_seq"]:
            leading[src].append(packet)
        elif packet[1] > cuts[src]["hi_seq"]:
            trailing[src].append(packet)

    # Start at each real idle AE45. Undo earlier frames in reverse wire order
    # and apply later frames in forward order. Signed time increases both ways.
    for src, cut in cuts.items():
        for step, frames, seq, anchor, limit in (
            (-1, reversed(leading[src]), cut["lo_seq"], cut["start_ns"], raw["start_ns"]),
            (1, iter(trailing[src]), cut["hi_seq"], cut["end_ns"], raw["end_ns"]),
        ):
            previous, pending = step * anchor, 0
            spans = {}
            for magic, number, ns, code, _ in frames:
                tick = step * ns
                require(previous <= tick, "fringe_clock")
                # At fixed sequence only receipts can change pending, each
                # by one. Each state therefore has one inclusive time span.
                spans[seq, pending] = previous, tick
                if magic == b"AE41":
                    require(number == seq + int(step > 0), "fringe_sequence")
                    seq += step
                    if code in (8, 10):
                        pending += step
                else:
                    pending -= step
                require(pending >= 0, "fringe_pending")
                previous = tick
            require(pending == 0, "fringe_pending")
            spans[seq, pending] = previous, step * limit
            for pulse in pulses[src]:
                if step * (pulse.ns - anchor) > 0:
                    span = spans.get((pulse.seq, pulse.pending))
                    require(span is not None and span[0] <= step * pulse.ns <= span[1], "fringe_pending")


def audit(record: dict) -> dict:
    raw = _check_input(record)
    pulses = _pulses(record)
    # Rolling supervisors only manage local files and child processes.
    # Their zero declarations cannot independently prove network attribution.
    supervisors = {i for i, name in enumerate(EXTERNAL, 1)
                   if name.startswith("aleph-perp-capture-") and "/" not in name}
    require(not any(f["source"] in supervisors for f in raw["frames"]), "supervisor_request")
    cuts = {}
    for src, rows in pulses.items():
        if src in supervisors:
            require(all(p.seq == p.pending == p.failures == 0 for p in rows), "supervisor_counter")
        idle = [p for p in rows if p.pending == 0]
        require(len(idle) >= 2, "missing_idle_boundaries")
        lo, hi = idle[0], idle[-1]
        require(rows[0].failures == rows[-1].failures, "producer_loss")
        require(hi.seq - lo.seq <= collector.MAX_ATTEMPTS)
        cuts[src] = dict(lo_seq=lo.seq, hi_seq=hi.seq, start_ns=lo.ns, end_ns=hi.ns)
    start = max(v["start_ns"] for v in cuts.values())
    end = min(v["end_ns"] for v in cuts.values())
    require(end - start >= MIN_OVERLAP, "insufficient_common_interval")
    obs = _counter_interval(raw, pulses, cuts)
    _check_fringes(raw, pulses, cuts)

    # Include only attempts strictly within the common clock interval. A
    # millisecond tie at a rolling boundary is charged conservatively. An
    # exchange debit may be later than the attempt. The caller still needs
    # independent billing evidence and coverage outside these services.
    attempts: dict[str, Counter[int]] = {str(i): Counter() for i in raw["sources"]}
    seen: dict[str, set[tuple[int, int]]] = {name: set() for name in attempts}
    charges, loaded = RollingCharges(), RollingCharges()
    peak: Counter[str] = Counter()
    loaded_peak: Counter[str] = Counter()
    covered_peak: Counter[str] = Counter()
    histories: dict[str, Counter[int]] = {"hl": Counter(), "arcus": Counter()}
    # The slowest producer's first idle counter cannot price earlier load.
    # The first fully covered inclusive window begins only after that entire
    # millisecond has expired. Exclude the final partial millisecond too.
    first_ms = start // MS
    covered_from = first_ms + ROLLING_MS + 1
    covered_until = end // MS
    unpriced = preload_requests = preload_unpriced = covered_unpriced = 0
    pending_at_start = pending_at_end = 0
    for ns, name, seq, code, nominal in sorted(obs.row_seqs):
        if ns >= end:
            continue
        in_common = ns > start
        if in_common:
            attempts[name][code] += 1
            seen[name].add((code, nominal))
        ms = ns // MS
        venue = wire.KINDS[code][0]
        receipt_ms = None
        if code in (8, 10):
            received, rows = obs.receipts[name, seq]
            pending_at_start += int(ns <= start < received)
            pending_at_end += int(received >= end)
            if in_common:
                histories[venue][rows] += 1
            receipt_ms = received // MS
            weight = charge(venue, rows)[1]
        elif code in (1, 4, 5):
            weight = nominal
        else:
            weight = None
        latest = receipt_ms if receipt_ms is not None else ms
        if not in_common:
            # Only known requests still capable of contributing to the
            # first window can be preloaded. Never report a pre-window peak.
            if latest < first_ms - ROLLING_MS:
                continue
            preload_requests += 1
        if weight is None:
            unpriced += int(in_common)
            preload_unpriced += int(not in_common)
            covered_unpriced += int(covered_from - ROLLING_MS <= ms < covered_until)
            continue
        if in_common:
            peak[venue] = max(peak[venue], charges.add(ms, venue, weight, receipt_ms))
        used = loaded.add(ms, venue, weight, receipt_ms)
        loaded_peak[venue] = max(loaded_peak[venue], used)
        if ms < covered_from:
            # Charge the first covered window even when no new calls arrive.
            if latest >= covered_from - ROLLING_MS:
                covered_peak[venue] += weight
        elif ms < covered_until:
            covered_peak[venue] = max(covered_peak[venue], used)
    # Keep activity in the common interval separate from absolute counter
    # equality on a producer's own, possibly wider interval.
    silent = sum(not counts for counts in attempts.values())
    return dict(
        status="INCOMPLETE_EVIDENCE", live_authorized=False, shared_ip_complete=False,
        runner_observed=False, billing_verified=False, external_intervals=len(cuts),
        overlap_ms=(end - start) // 1_000_000, active=len(cuts) - silent, silent=silent,
        unchanged_sources=sum(cut["lo_seq"] == cut["hi_seq"] for cut in cuts.values()),
        supervisor_zero_declarations=len(supervisors), egress_attribution_verified=False,
        missing_schedules=_schedule_gaps(seen),
        requests=sum(sum(counts.values()) for counts in attempts.values()),
        history=summarize(histories), classes={k: dict(v) for k, v in attempts.items()},
        unpriced=unpriced, modeled_peak_60s=dict(peak), prefix_sources=record["errors"].get("missing_prefix", 0),
        preload_requests=preload_requests, preload_unpriced=preload_unpriced,
        history_pending_at_start=pending_at_start, history_pending_at_end=pending_at_end,
        modeled_peak_60s_with_preload=dict(loaded_peak), modeled_peak_60s_covered=dict(covered_peak),
        peak_coverage=dict(from_offset_ns=covered_from * MS - start, until_offset_ns=covered_until * MS - start,
                           duration_ms=covered_until - covered_from, unpriced=covered_unpriced,
                           full_overlap_verified=False, priced_calls_only=True),
    )


if __name__ == "__main__":
    # Successful parsing still cannot qualify as E4. Follow archive exit codes.
    raise SystemExit(run_stdin(audit) or 1)

