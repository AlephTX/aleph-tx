"""Validate absolute AE41 sequences between two separately received AE45 producer counters.

One host boot per bundle. A pulse is an atomic producer-side snapshot, not
a response, a fault witness or a release authorization. This module is offline.
"""

from __future__ import annotations

from bisect import bisect_left, bisect_right
from collections import Counter, defaultdict
from typing import NamedTuple

if __package__:
    from . import pair_basis_e4_collector as collector
    from . import pair_basis_egress as wire
    from .pair_basis_e4_reaudit import _window, _witnessed
    from .pair_basis_evidence import HEX64, natural, require, run_stdin
    from .pair_basis_stop_capacity import CASES
    from .pair_basis_stop_capture import _audit_trials, _overlap
else:
    import pair_basis_e4_collector as collector
    import pair_basis_egress as wire
    from pair_basis_e4_reaudit import _window, _witnessed
    from pair_basis_evidence import HEX64, natural, require, run_stdin
    from pair_basis_stop_capacity import CASES
    from pair_basis_stop_capture import _audit_trials, _overlap

SCHEMA = "pair_basis_e4_boundaries_v2"
CAPTURE = "pair_basis_stop_capture_v2"


class _Pulse(NamedTuple):
    phase: int
    ns: int
    seq: int
    failures: int
    pending: int


def _pulses(record: dict) -> dict[int, list[_Pulse]]:
    sources = record["window"]["sources"]
    start, end = record["window"]["start_ns"], record["window"]["end_ns"]
    groups: dict[int, list[_Pulse]] = {src: [] for src in sources}
    frames = record["boundaries"]
    require(isinstance(frames, list) and len(frames) <= collector.MAX_BOUNDARIES)
    previous = start
    for frame in frames:
        require(set(frame) == {"source", "received_ns", "frame_hex"})
        src = natural(frame["source"], zero=True)
        received = natural(frame["received_ns"])
        token = frame["frame_hex"]
        require(isinstance(token, str) and len(token) == 2 * collector.BOUNDARY.size)
        raw = bytes.fromhex(token)
        require(len(raw) == collector.BOUNDARY.size)
        magic, phase, ns, seq, failures, pending = collector.BOUNDARY.unpack(raw)
        require(magic == b"AE45" and (phase == 1 or (phase == 2 and src == 0)))
        require(start <= ns <= received <= end and previous <= received and pending <= seq)
        previous = received
        pulses = groups[src]
        if pulses:
            last = pulses[-1]
            require(last.phase == 1 and last.ns < ns and last.seq <= seq and last.failures <= failures)
        pulses.append(_Pulse(phase, ns, seq, failures, pending))
    return groups


def _metadata(record: dict) -> list[int]:
    require(record["schema"] == collector.SCHEMA_V2)
    require(record["status"] == "INCOMPLETE_EVIDENCE" and record["live_authorized"] is False)
    labels, raw, diag = record["source_map"], record["window"], record["diagnostics"]
    require(isinstance(labels, dict) and labels == collector._sources(list(labels)))
    require(all(type(i) is int for i in labels.values()))
    sources = list(range(len(labels)))
    require(raw["sources"] == sources and diag["unverified_tails"] == len(sources))
    require(len(raw["frames"]) <= 2 * collector.MAX_ATTEMPTS)
    require(diag["clock"] == "CLOCK_MONOTONIC" and HEX64.fullmatch(diag["boot_domain"]))
    require(natural(diag["identity_checks"]) >= 2 and diag["kernel_drops"] in (0, None))
    require(raw["start_ns"] < natural(diag["runner_exit_ns"]) <= raw["end_ns"])
    require(len(diag["sources"]) == len(sources))
    epochs = set()
    for source, state in zip(sources, diag["sources"], strict=True):
        require(natural(state["source"], zero=True) == source and HEX64.fullmatch(state["epoch_digest"]))
        require(state["process_unstable"] is False and state["config_unverified"] is False)
        epochs.add(state["epoch_digest"])
    require(len(epochs) == len(sources) and diag["sources"][0]["epoch_digest"] == diag["runner_epoch_digest"])
    return sources


def check_observed_sources(record: dict, pulses: dict[int, list[_Pulse]] | None = None) -> None:
    """Check the Tokyo roster and the parent's zero-only protocol, including the raw fringes."""
    labels = record["source_map"]
    parents = [unit for unit in collector.UNITS if unit.startswith("aleph-perp-capture-")]
    expected = collector._sources([*collector.UNITS, *(f"{unit}/child-1" for unit in parents)])
    require(labels == expected and all(type(src) is int for src in labels.values()), "unexpected_roster")
    supervisors = {labels[name] for name in parents}
    # Only the child can produce REST attempts or receipts. Inspect the full
    # window, including frames before and after the counters used for billing.
    require(not any(f["source"] in supervisors for f in record["window"]["frames"]), "supervisor_request")
    if pulses is not None:
        for src in supervisors:
            require(all(p.seq == p.failures == p.pending == 0 for p in pulses[src]), "supervisor_counter")


def _verify(record: dict, stop_ns: int, verified_ns: int) -> tuple[dict[int, dict], wire.Observation, dict]:
    sources = _metadata(record)
    raw, diag = record["window"], record["diagnostics"]
    lower = natural(stop_ns) - wire.WINDOW
    require(raw["start_ns"] < lower and stop_ns < natural(verified_ns) <= diag["runner_exit_ns"] + 999)
    require(set(raw) == {"sources", "start_ns", "end_ns", "errors", "frames"})
    replayed, finish = _window(dict(raw, faults=[], errors=0))
    # Only a prefix before the independently established lower counter can
    # be outside this observation. All other collector errors remain fatal.
    require(set(diag["errors"]) <= {"missing_prefix"} and replayed.errors == diag["errors"])
    require(natural(raw["errors"]) == len(sources) + sum(replayed.errors.values()))
    require(len(raw["frames"]) == len(replayed.rows) + len(replayed.receipts))
    require(len(replayed.receipts) == len(replayed.histories))
    first = {}
    for _, name, seq, _, _ in replayed.row_seqs:
        first.setdefault(name, seq)
    for state in diag["sources"]:
        name = str(state["source"])
        head = first.get(name)
        tail, last_ns = replayed.last.get(name, (None, None))
        require(state["first_seq"] == head and state["last_seq"] == tail and state["last_attempt_ns"] == last_ns)
        require(state["silent"] is (head is None) and state["missing_sequences"] == (head - 1 if head else 0))
    pulses = _pulses(record)
    bounds: dict[int, dict] = {}
    for src, rows in pulses.items():
        before = [r for r in rows if r.phase == 1 and r.ns < lower and r.pending == 0]
        after = [r for r in rows if r.ns > verified_ns and r.pending == 0 and r.phase == (2 if src == 0 else 1)]
        require(before and after, "missing_boundary")
        lo, hi = before[-1], after[0]
        require(lo.failures == hi.failures and hi.seq - lo.seq <= collector.MAX_ATTEMPTS, "boundary_loss")
        if src == 0:
            require(hi.ns <= diag["runner_exit_ns"] + 999 and hi.seq > lo.seq, "unsealed_runner")
        bounds[src] = dict(start_ns=lo.ns, end_ns=hi.ns, lo_seq=lo.seq, hi_seq=hi.seq)
    obs = _counter_interval(raw, pulses, bounds)
    require(finish >= verified_ns)
    return bounds, obs, pulses


def _counter_interval(raw: dict, pulses: dict[int, list[_Pulse]], bounds: dict[int, dict]) -> wire.Observation:
    """Replay original datagrams against every intermediate snapshot in each selected interval."""
    sources = raw["sources"]
    obs = wire.Observation({("", s): str(s) for s in sources}, raw["start_ns"])
    for src, cut in bounds.items():
        # Seed only from the producer's independently received AE45 value.
        # Neither frame bytes nor event sequence numbers are rewritten.
        obs.last[str(src)] = cut["lo_seq"], cut["start_ns"]

    # Frame clocks are sampled under the same producer lock as AE45.
    # For each possible split after k original datagrams, retain the exact
    # (sequence, pending) counters. AE42 never advances the sequence.
    times: dict[int, list[int]] = {s: [] for s in sources}
    sequences: dict[int, list[int]] = {s: [bounds[s]["lo_seq"]] for s in sources}
    pending: dict[int, list[int]] = {s: [0] for s in sources}
    for frame in raw["frames"]:
        src = frame["source"]
        b = bounds[src]
        payload = bytes.fromhex(frame["frame_hex"])
        magic, seq, ns, code, _ = wire.FRAME.unpack(payload)
        if seq <= b["lo_seq"]:
            require(ns <= b["start_ns"], "before_counter")
            continue
        if seq > b["hi_seq"]:
            require(src != 0 and ns >= b["end_ns"], "after_counter")
            continue
        require(b["start_ns"] <= ns <= b["end_ns"], "outside_counter")
        require(not times[src] or times[src][-1] <= ns, "producer_clock_regression")
        obs.accept(src, payload, frame["received_ns"])
        times[src].append(ns)
        sequences[src].append(seq if magic == b"AE41" else sequences[src][-1])
        delta = -1 if magic == b"AE42" else int(code in (8, 10))
        pending[src].append(pending[src][-1] + delta)
    require(not obs.errors and len(obs.histories) == len(obs.receipts), "incomplete_meter")
    for src, rows in pulses.items():
        b = bounds[src]
        require(obs.last[str(src)][0] == b["hi_seq"], "missing_tail")
        previous = None
        for r in rows:
            if previous is not None:
                require(r.pending <= previous.pending + r.seq - previous.seq, "pending_without_attempt")
            previous = r
            if b["start_ns"] <= r.ns <= b["end_ns"]:
                first = max(bisect_left(times[src], r.ns), bisect_left(sequences[src], r.seq))
                last = min(bisect_right(times[src], r.ns), bisect_right(sequences[src], r.seq) - 1)
                require(first <= last, "counter_clock_mismatch")
                # Between two possible splits at the same sequence only
                # receipts can occur, each decreasing pending by exactly one.
                require(pending[src][last] <= r.pending <= pending[src][first], "pending_mismatch")
    return obs


def window_bounds(record: dict, stop_ns: int, verified_ns: int) -> dict[int, dict]:
    """Verified per-source start_ns, end_ns, exclusive lo_seq and inclusive hi_seq."""
    return _verify(record, stop_ns, verified_ns)[0]


def _match_streams(trial: dict, bounds: dict[int, dict], obs: wire.Observation) -> None:
    expected = Counter()
    pool_codes = {(name, seq): code for _, name, seq, code, _ in obs.row_seqs if code in wire.ARCUS_POOLS}
    for stream in trial["streams"]:
        src = stream["source"]
        b = bounds[src]
        require(stream["start_ns"] <= b["start_ns"] and stream["end_ns"] >= b["end_ns"], "short_window")
        for row in stream["events"]:
            key = (str(src), row["seq"])
            if row["kind"] == "arcus_pool":
                require(key in pool_codes and pool_codes[key] == row["pool_code"], "pool_mismatch")
            receipt = obs.receipts.get(key)
            require(receipt == ((row.get("receipt_ns"), row["history_rows"]) if "history_rows" in row else None))
            expected[src, row["seq"], row["ns"], row["venue"], row["weight"]] += 1
    actual = Counter((int(name), seq, ns, wire.KINDS[code][0], weight)
                     for ns, name, seq, code, weight in obs.row_seqs)
    require(expected == actual, "attempt_mismatch")


def _inconsistent_epochs(timelines: dict[str, list[tuple[_Pulse, int, str]]]) -> set[str]:
    """A continuing external producer cannot roll back its counters between trials."""
    invalid = set()
    for entries in timelines.values():
        entries.sort(key=lambda item: item[0].ns)
        for (left, src, _), (right, other, _) in zip(entries, entries[1:], strict=False):
            if (src != other or left.seq > right.seq or left.failures > right.failures
                    or (left.ns == right.ns and left != right)):
                invalid.update(case for _, _, case in entries)
                break
    return invalid


def audit_boundaries(data: dict) -> dict:
    """v2 stop audit. The v1 lifecycle and sequence rules remain separate."""
    require(set(data) == {"schema", "capture", "windows"} and data["schema"] == SCHEMA)
    capture, raw = data["capture"], data["windows"]
    require(capture["schema"] == CAPTURE and isinstance(raw, dict) and set(raw) <= set(CASES))
    require(set(raw) <= set(capture["trials"]))
    sources = {str(n): natural(n, zero=True) for n in capture["sources"]}
    windows, sequences, problems = {}, {}, {}
    boots, labels, epochs = set(), set(), Counter()
    timelines: dict[str, list[tuple[_Pulse, int, str]]] = defaultdict(list)
    lifetimes: dict[str, tuple[int, int]] = {}
    for case, entry in raw.items():
        require(set(entry) == {"record", "faults"})
        record, trial = entry["record"], capture["trials"][case]
        try:
            bounds, obs, pulses = _verify(record, trial["stop_ns"], trial["verified_ns"])
            _match_streams(trial, bounds, obs)
        except (LookupError, TypeError, ValueError, AttributeError):
            problems[case] = "boundary_unverified"
            continue
        if capture["origin"] == "observed":
            try:
                check_observed_sources(record, pulses)
            except ValueError:
                problems[case] = "producer_role_mismatch"
                continue
        diag = record["diagnostics"]
        boots.add(diag["boot_domain"])
        labels.add(tuple(sorted(record["source_map"].items())))
        epochs[diag["runner_epoch_digest"]] += 1
        # Source zero is one systemd unit. Its first AE45 was produced
        # while this invocation was alive. systemd truncates its exit to
        # microseconds, so only the next microsecond is certainly disjoint.
        # Receiver tails and background producer windows may overlap.
        lifetimes[case] = pulses[0][0].ns, diag["runner_exit_ns"] // 1000 * 1000 + 999
        for state in diag["sources"]:
            src = state["source"]
            timelines[state["epoch_digest"]].extend((r, src, case) for r in pulses[src])
        sequences[case] = {s: (b["lo_seq"], b["hi_seq"]) for s, b in bounds.items()}
        windows[case] = obs, record["window"]["end_ns"]
        if not _witnessed(trial, entry["faults"]):
            problems[case] = "fault_witness_mismatch"
    result = _audit_trials(capture, sequences, pool_acks=wire._pool_acks(sources, windows))
    result = wire._compare_observations(capture, sources, windows, result)
    for case in _inconsistent_epochs(timelines):
        problems[case] = "producer_counter_regression"
    if capture["origin"] == "observed" and len(boots) == 1:
        for case in _overlap(lifetimes):
            problems.setdefault(case, "overlapping_runner_lifetimes")
    for case in windows:
        if len(boots) != 1 or len(labels) != 1:
            problems[case] = "inconsistent_clock_or_roster"
        elif capture["origin"] == "observed" and epochs[raw[case]["record"]["diagnostics"]["runner_epoch_digest"]] > 1:
            problems[case] = "reused_observation"
    for case, gap in problems.items():
        result["coverage_gaps"][case] = sorted({*result["coverage_gaps"][case], gap})
        result["status"] = "INCOMPLETE_EVIDENCE"
    consistent = [case for case in CASES if case in result["results"] and not result["results"][case]["gaps"]
                  and not result["coverage_gaps"][case]]
    return dict(result, consistent_cases=consistent, provenance_verified=False)


if __name__ == "__main__":
    raise SystemExit(run_stdin(audit_boundaries))
