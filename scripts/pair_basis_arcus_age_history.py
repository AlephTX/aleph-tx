"""Offline Arcus update and age diagnostics on the pinned seven development days.

Use the next retained update only *after* classifying a missed cut in event time.
No look-ahead is allowed for eligibility, and no alternate acceptance rule is tested.
"""

from __future__ import annotations

import json
import sys
from collections import Counter, defaultdict
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_rth_history as old
else:
    import pair_basis_rth_history as old

np = old.np
check = old.check
STEP, AGE = old.POLL, old.LIMIT[0]
MAX_SOURCE = AGE + 1000
SOURCE = Path(__file__).resolve().parents[1] / ".agent-state/ryven_acceptance_20261227/history/report.json"
REPORT_PIN = "5244ff132ae3fc9d9f7e1b29dba212de05a4fd7c1a491bee5e7a3ce1697ea42e"
MODULE_PIN = "72b9a2dff1f4e6fde2d2890fc683b444a216451c3e053092de081384dba47110"
SPACING, GROWTH, HIDDEN, UNRESOLVED, SOURCE_STALE, INVALID, CLOCK = 1, 2, 4, 8, 16, 32, 64
CODES = {
    SPACING: "spacing",
    GROWTH: "offset_growth",
    HIDDEN: "received_before_visible",
    UNRESOLVED: "rx_unresolved",
    SOURCE_STALE: "source_only",
    INVALID: "invalid_or_absent",
    CLOCK: "bad_clock",
}


def count(mask):
    return int(np.count_nonzero(mask))


def distinct_states(raw):
    """Remove L2-only repeats of the same last BBO, retaining resets and original ordering."""
    check(len(raw) % 224 == 0)
    x = np.frombuffer(raw, dtype="<f8").reshape(-1, 28)
    check(old.integral(x[:, 25]))
    valid = x[:, 26] >= 0
    same = valid[1:] & valid[:-1]
    for k in (25, 1, 24):
        same &= x[1:, k] == x[:-1, k]
    for k in range(2, 6):
        check(np.all(~same | (x[1:, k] == x[:-1, k])))
    # Cols: first retained availability, source, receipt, global sequence, validity marker.
    return x[np.flatnonzero(~np.r_[False, same]) if len(x) else [], :][:, [0, 1, 24, 25, 26]].astype(np.int64)


def states_at(events, grid, stop):
    """Return an ex-post label per poll. Adjacent noncausal or invalid states are barriers."""
    cause = np.full(len(grid), INVALID, dtype=np.uint8)
    if not len(events):
        return cause, np.zeros(len(grid), dtype=bool), np.zeros(len(grid), dtype=np.int64)
    avail, src, rx, _, marker = events.T
    idx = np.searchsorted(avail, grid, side="right") - 1
    usable = (idx >= 0) & (marker[idx] >= 0)
    causal = usable & (src[idx] <= rx[idx])
    cause[usable & ~causal] = CLOCK
    rx_age = grid - rx[idx]
    current = causal & (rx_age <= AGE)
    cause[current] = 0
    cause[current & (grid - src[idx] > MAX_SOURCE)] = SOURCE_STALE
    stale = causal & ~current
    cause[stale] = UNRESOLVED
    misses = np.flatnonzero(stale & (idx + 1 < len(events)))
    i = idx[misses]
    j = i + 1
    # No cross-session gap interpolation. Do not reach past an invalidating record.
    good = (avail[j] < stop) & (marker[j] >= 0) & (src[j] <= rx[j]) & (src[j] >= src[i]) & (rx[j] >= rx[i])
    pos = misses[good]
    i, j = i[good], j[good]
    cut = grid[pos]
    check(np.all(avail[j] > cut))
    hidden = rx[j] <= cut
    spacing = ~hidden & (rx[i] + (src[j] - src[i]) > cut)
    # If source spacing alone does not explain the cut, the measured
    # receive-minus-source offset must have increased between retained updates.
    growth = ~(hidden | spacing)
    check(np.all((rx[j] - src[j])[growth] > (rx[i] - src[i])[growth]))
    cause[pos[spacing]] = SPACING
    cause[pos[growth]] = GROWTH
    cause[pos[hidden]] = HIDDEN
    after = np.zeros(len(grid), dtype=bool)
    after[pos] = src[j] > cut
    check(not np.any(after & (cause != SPACING)))
    return cause, after, np.where(causal, rx_age, -1)


def histogram(data):
    """Exact counts on integer milliseconds, independent of each day's number of events."""
    values, counts = np.unique(data, return_counts=True)
    return Counter(dict(zip(values.tolist(), counts.tolist(), strict=True)))


def stats(h):
    n = sum(h.values())
    if not n:
        return {"n": 0}
    result = dict(n=n, min=min(h), max=max(h), gt250=sum(c for v, c in h.items() if v > 250))
    targets = [(n * p + 999) // 1000 for p in (500, 950, 990, 999)]
    keys = ("p50", "p95", "p99", "p999")
    rank = i = 0
    for v in sorted(h):
        rank += h[v]
        while i < len(keys) and rank >= targets[i]:
            result[keys[i]] = v
            i += 1
    return result


def event_metrics(events, start, stop):
    """Count updates by first retained availability and intervals by their right endpoint."""
    av, src, rx, _, code = events.T
    inside = (av >= start) & (av < stop)
    usable = (code >= 0) & (src <= rx)
    both = usable[1:] & usable[:-1] & inside[1:] & inside[:-1]
    ds, dr = np.diff(src), np.diff(rx)
    good = both & (ds >= 0) & (dr >= 0)
    eligible = inside & usable
    return (
        Counter(
            retained_states=count(inside),
            invalid_states=count(inside & (code < 0)),
            bad_source_clock=count(inside & (code >= 0) & ~usable),
            adjacent_regressions=count(both & ~good),
        ),
        {
            "receipt_minus_source": histogram((rx - src)[eligible]),
            "visible_minus_receipt": histogram((av - rx)[eligible]),
            "source_interval": histogram(ds[good]),
            "receipt_interval": histogram(dr[good]),
            "visible_interval": histogram(np.diff(av)[good]),
        },
    )


def reasons(x):
    c = {label: count(x == k) for k, label in CODES.items()}
    c["mixed"] = count(x) - sum(c.values())
    check(c["mixed"] >= 0)
    return Counter(c)


class Group:
    def __init__(self):
        self.rows: Counter = Counter()
        self.hist: dict[str, Counter] = defaultdict(Counter)
        self.miss: Counter = Counter()
        self.only: Counter = Counter()

    def add(self, events, low, high, cause, after, age, xyz_ok):
        rows, hist = event_metrics(events, low, high)
        rows.update(
            polls=len(cause),
            missed=count(cause),
            missed_while_all_xyz_fresh=count(cause[xyz_ok]),
            next_source_after_cut=count(after),
            next_source_after_cut_while_all_xyz_fresh=count(after & xyz_ok),
        )
        hist["rx_age_when_stale"] = histogram(age[age > AGE])
        hist["rx_age_when_causal"] = histogram(age[age >= 0])
        self.rows.update(rows)
        for key, h in hist.items():
            self.hist[key].update(h)
        self.miss.update(reasons(cause))
        self.only.update(reasons(cause[xyz_ok]))

    def result(self):
        c = self.rows
        check(c["missed"] == sum(self.miss.values()) and c["missed_while_all_xyz_fresh"] == sum(self.only.values()))
        return dict(
            **c,
            measurements_ms={k: stats(v) for k, v in self.hist.items()},
            missed_reasons=self.miss,
            missed_reasons_while_all_xyz_fresh=self.only,
        )


def span_counts(mask):
    """Tag a run by its full length within this date, including the final run."""
    edges = np.flatnonzero(np.diff(np.r_[False, mask, False]))
    starts, ends = edges[::2], edges[1::2]
    lengths = ends - starts
    result = {}
    for low, high, key in [(1, 3, "100_200ms"), (3, 10, "300_900ms"), (10, 100, "1s_to_lt10s"), (100, None, "ge10s")]:
        keep = lengths >= low
        if high:
            keep &= lengths < high
        result[key] = dict(runs=count(keep), polls=int(lengths[keep].sum()))
    check(count(mask) == sum(x["polls"] for x in result.values()))
    return result


def cadence(causes, late_source, xyz, grid, invalid_times) -> tuple[dict, Counter]:
    """Exploratory repetition among >=1 s Arcus misses, regardless of the other venue."""
    failures = np.count_nonzero(causes, axis=0)
    edges = np.flatnonzero(np.diff(np.r_[False, failures > 0, False]))
    starts, ends = edges[::2], edges[1::2]
    keep = ends - starts >= 10
    starts, ends = starts[keep], ends[keep]
    sizes = ends - starts
    # Each day's first qualifying interval has no predecessor. Compare starts, not recoveries.
    spacing = np.diff(grid[starts])
    # Exclude any shorter intervening episodes from each maximum.
    simultaneous = np.asarray([failures[i:j].max() for i, j in zip(starts, ends, strict=True)])
    within = np.zeros(len(grid) + 1, dtype=np.int64)
    within[starts] += 1
    within[ends] -= 1
    during = np.cumsum(within[:-1]) == 1
    check(count(during) == int(sizes.sum()))
    details = []
    for i, j in zip(starts, ends, strict=True):
        if j - i < 30:
            continue
        start_ms, stop_ms = int(grid[i]), int(grid[j - 1]) + STEP
        details.append(
            dict(
                start_ms=start_ms,
                stop_ms=stop_ms,
                max_failed=int(failures[i:j].max()),
                invalidation_ms=[t for t in invalid_times if start_ms <= t < stop_ms],
                symbol_misses=reasons(causes[:, i:j]),
            )
        )
    counts = dict(
        runs=len(starts),
        duration_1000_to_1300=count(sizes <= 13),
        polls=count(during),
        at_least_five_at_once=count(simultaneous >= 5),
        all_ten_at_once=count(simultaneous == 10),
        at_least_one_next_source_after_cut=count(during & late_source.any(axis=0)),
        xyz_still_fresh=count(during & xyz),
        adjacent_pairs=len(spacing),
        near_4s=count(abs(spacing - 4000) <= 300),
        near_5s=count(abs(spacing - 5000) <= 300),
        near_6s=count(abs(spacing - 6000) <= 300),
        near_10s=count(abs(spacing - 10000) <= 300),
    )
    return dict(counts=counts, longest_episodes_ge3s=details), histogram(spacing)


def ten(causes, late_source, xyz) -> dict:
    """Mutually exclusive counts by ten-symbol cut. Multi-cause cuts stay mixed."""
    union = np.bitwise_or.reduce(causes, axis=0)
    only = (union != 0) & xyz
    active = union[only]
    bad = (causes != 0).sum(axis=0)
    check(np.all(bad[only] > 0))
    return dict(
        polls=len(union),
        both_fresh=count((union == 0) & xyz),
        arcus_only=count(only),
        both_miss=count((union != 0) & ~xyz),
        trade_xyz_only=count((union == 0) & ~xyz),
        arcus_only_reasons=reasons(active),
        arcus_only_any_growth=count(active & GROWTH),
        arcus_only_any_received_not_visible=count(active & HIDDEN),
        arcus_only_any_next_source_after_cut=count(only & late_source.any(axis=0)),
        arcus_only_all_next_source_after_cut=count(only & (bad == late_source.sum(axis=0))),
        arcus_only_by_failed_symbols={str(i): count(only & (bad == i)) for i in range(1, 11)},
        arcus_only_runs=span_counts(only),
        arcus_missing_runs=span_counts(union != 0),
    )


def phase_ranges(start, stop):
    return (
        ("first_hour", start, start + 3600000),
        ("middle", start + 3600000, stop - 3600000),
        ("last_hour", stop - 3600000, stop),
    )


def day_stats(read, day, baseline, pooled, syms, phases, cadence_hist):
    start, stop = old.session(day)
    grid = np.arange(start, stop, STEP, dtype=np.int64)
    rows = {}
    hedge = np.ones(len(grid), dtype=bool)
    for index, symbol in enumerate(old.SYMS, 6):
        prefix = f"inputs/{day}/{index}."
        raw = read(prefix + "0.bin")
        arc, _, _, sa = old.book(raw, grid, 0)
        xyz, _, _, sx = old.book(read(prefix + "1.bin"), grid, 1)
        prev = baseline["by_symbol"][symbol]
        for stats_now, prior in ((sa, prev["arcus"]), (sx, prev["trade_xyz"])):
            check(all(prior[key] == value for key, value in stats_now.items()))
        hedge &= xyz
        events = distinct_states(raw)
        cause, after, age = states_at(events, grid, stop)
        check(np.array_equal(arc, cause == 0))
        check(count(age > AGE) == sa["rx_stale"])
        check(count(cause == SOURCE_STALE) == sa["source_stale"])
        rows[symbol] = events, cause, after, age
    daily = Group()
    for sym, (events, cause, after, age) in rows.items():
        for group in (daily, pooled, syms[sym]):
            group.add(events, start, stop, cause, after, age, hedge)
        for name, low, high in phase_ranges(start, stop):
            sl = slice((low - start) // STEP, (high - start) // STEP)
            # Each segment's event-interval distribution excludes its entering edge.
            phases[name].add(events, low, high, cause[sl], after[sl], age[sl], hedge[sl])
    causes = np.stack([v[1] for v in rows.values()])
    late = np.stack([v[2] for v in rows.values()])
    all_ten = ten(causes, late, hedge)
    check(all_ten["both_fresh"] == baseline["all_ten"]["touch"]["ok"])
    check(all_ten["arcus_only"] == baseline["all_ten"]["trade_xyz"]["ok"] - all_ten["both_fresh"])
    phase10 = {}
    for name, low, high in phase_ranges(start, stop):
        sl = slice((low - start) // STEP, (high - start) // STEP)
        phase10[name] = ten(causes[:, sl], late[:, sl], hedge[sl])
    invalid_times = sorted({int(t) for ev, *_ in rows.values() for t in ev[ev[:, 4] < 0, 0]})
    repeated, h = cadence(causes, late, hedge, grid, invalid_times)
    repeated["adjacent_starts_ms"] = stats(h)
    cadence_hist.update(h)
    return dict(per_symbol_polls=daily.result(), all_ten=all_ten, segments=phase10, cadence=repeated)


def audit():
    check(SOURCE.resolve() == SOURCE and old.sha(Path(old.__file__).read_bytes()) == MODULE_PIN)
    raw = SOURCE.read_bytes()
    check(old.sha(raw) == REPORT_PIN)
    baseline = json.loads(raw)
    check(tuple(sorted(baseline["days"])) == old.DAYS and baseline["archive_index_sha256"] == old.PIN)
    check(STEP == 100 and AGE == 250 and not baseline["scorable"])
    src = old.Input()
    src.read("scan/market.go")
    pooled = Group()
    syms, phases = defaultdict(Group), defaultdict(Group)
    cadence_hist: Counter = Counter()
    days = {
        day: day_stats(src.read, day, baseline["days"][day], pooled, syms, phases, cadence_hist) for day in old.DAYS
    }
    joint = old.fold([d["all_ten"] for d in days.values()])
    repeated = old.fold([d["cadence"]["counts"] for d in days.values()])
    check(repeated["runs"] == baseline["total"]["all_ten"]["arcus"]["gap_ge_1s"])
    periods = {
        k: dict(per_symbol_polls=p.result(), all_ten=old.fold([d["segments"][k] for d in days.values()]))
        for k, p in phases.items()
    }
    check(src.files == 141 and joint["arcus_only"] == 307420 and joint["polls"] == 1530000)
    check(joint["arcus_only"] == sum(joint["arcus_only_reasons"].values()))
    check(sum(s.rows["polls"] for s in phases.values()) == pooled.rows["polls"] == 15300000)
    return dict(
        schema="arcus_age_history_v1",
        scope="consumed_public_projections_only",
        source_manifest_sha256=old.PIN,
        prior_report_sha256=REPORT_PIN,
        verified_files=src.files,
        verified_bytes=src.size,
        poll_ms=STEP,
        receiver_age_limit_ms=AGE,
        source_age_limit_ms=MAX_SOURCE,
        days=days,
        by_symbol={s: g.result() for s, g in syms.items()},
        by_segment=periods,
        all_ten=joint,
        cadence=dict(counts=repeated, adjacent_starts_ms=stats(cadence_hist)),
        per_symbol_polls=pooled.result(),
        live_authorized=False,
        scorable=False,
        independent_observations=0,
        original_frame_spacing=None,
        true_network_latency=None,
        contemporaneous_fx=None,
    )


if __name__ == "__main__":
    try:
        print(json.dumps(audit(), sort_keys=True, separators=(",", ":"), allow_nan=False))
    except Exception:
        raise SystemExit("arcus_historical_evidence_unresolved") from None
