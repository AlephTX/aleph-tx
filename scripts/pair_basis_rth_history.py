"""Measure local RTH book coverage from the exact seven consumed public v3 projections.

Only integer counts and evidence diagnostics are returned. The v3 format loses
the original FX BBO, Arcus trade subscription timeline and part of L2 history.
These totals must never be fed to the forward-evidence gate.
"""

from __future__ import annotations

import hashlib
import importlib
import io
import json
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo

np = importlib.import_module("numpy")

BASE = Path(__file__).resolve().parents[1] / ".agent-state/ryven_replay_20261226"
PIN = "b0b7a589176164404acad80e49e79f2fb632795f6c9078870e4743c551a4b834"
DAYS = tuple("202612" + str(day) for day in (11, 16, 17, 18, 21, 23, 24))
SYMS = tuple("AMZN COIN HOOD MSFT PLTR TSLA AMD GOOGL META MSTR".split())
POLL = 100
LIMIT = (250, 500)


def check(value):
    if not value:
        raise ValueError("rth_evidence_mismatch")


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def get(relative):
    p = BASE / relative
    check(p.is_file() and p.resolve() == p)
    return p.read_bytes()


class Input:
    def __init__(self):
        data = get("SHA256SUMS")
        check(sha(data) == PIN)
        self.index = {file: value for value, file in (x.split(maxsplit=1) for x in data.decode().splitlines())}
        self.files = 0
        self.size = 0

    def read(self, relative):
        data = get(relative)
        check(sha(data) == self.index[relative])
        self.files += 1
        self.size += len(data)
        return data


def session(day):
    check(day in DAYS)
    d = datetime.strptime(day, "%Y%m%d").replace(tzinfo=ZoneInfo("America/New_York"))
    start = int(d.replace(hour=9, minute=30).timestamp()) * 1000
    stop = int(d.replace(hour=13 if day == "20261224" else 16).timestamp()) * 1000
    return start, stop


def integral(v):
    return np.all(np.isfinite(v)) and np.all(v == np.trunc(v)) and np.all(np.abs(v) < 2**53)


def coverage(v):
    """Gap lengths count missed scheduled checks. Never join two trading days."""
    changes = np.flatnonzero(np.diff(np.r_[True, v, True]))
    spans = changes[1::2] - changes[::2]
    active = np.flatnonzero(np.diff(np.r_[False, v, False]))
    return dict(
        polls=len(v),
        ok=int(np.count_nonzero(v)),
        gaps=len(spans),
        gap_ge_1s=int((spans >= 10).sum()),
        gap_ge_10s=int((spans >= 100).sum()),
        max_gap_checks=int(spans.max(initial=0)),
        max_run_checks=int((active[1::2] - active[::2]).max(initial=0)),
    )


def clock_order(t):
    check(integral(t) and np.all(t > 0) and np.all(t[1:] >= t[:-1]))


def trades(raw, grid):
    if not raw:
        return np.zeros(len(grid), dtype=bool), 0
    data = np.loadtxt(io.BytesIO(raw), ndmin=2)
    check(data.shape[1] == 5 and np.isfinite(data).all())
    clock_order(data[:, 0])
    marker = data[:, 2] == 0
    status = data[marker]
    check(np.all(status[:, 1] == 0) and np.all(np.isin(status[:, 3], (0, 1))) and np.all(status[:, 4] == 0))
    prints = data[~marker]
    check(np.all(np.isin(prints[:, 2], (-1, 1))) and np.all(prints[:, [1, 3, 4]] > 0))
    seen = np.searchsorted(status[:, 0], grid, side="right")
    return np.r_[False, status[:, 3] == 1][seen], int(
        ((prints[:, 0] >= grid[0]) & (prints[:, 0] < grid[-1] + POLL)).sum()
    )


def levels(x):
    ok = (x[:, 26] == 1) & (x[:, 6] > 0) & (x[:, 6] <= x[:, 7]) & (x[:, 7] <= x[:, 0])
    # Verify five non-crossed levels in the recorded projection itself.
    for offset, sign in ((0, -1), (2, 1)):
        before = x[:, 2 + offset]
        for i in range(8 + offset, 24, 4):
            ok &= (x[:, i] > 0) & (x[:, i + 1] > 0) & ((x[:, i] - before) * sign > 0)
            before = x[:, i]
    return ok


def book(raw, grid, leg):
    check(len(raw) % 224 == 0 and leg in (0, 1))
    x = np.frombuffer(raw, dtype="<f8").reshape(-1, 28)
    clock_order(x[:, 0])
    check(np.isfinite(x).all() and np.isin(x[:, 26], [-1, 0, 1, 2, 3]).all())
    for n in (1, 6, 7, 24):
        check(integral(x[:, n]))
    valid = x[:, 26] >= 0
    check(
        np.all(
            ~valid
            | (
                (x[:, 1] > 0)
                & (x[:, 24] > 0)
                & (x[:, 24] <= x[:, 0])
                & (x[:, 2] > 0)
                & (x[:, 2] < x[:, 4])
                & (x[:, 3] > 0)
                & (x[:, 5] > 0)
            )
        )
    )
    b = valid & (x[:, 1] <= x[:, 24])
    rx = LIMIT[leg]
    max_age = rx + 1000
    safe_depth = levels(x)
    last = np.searchsorted(x[:, 0], grid, side="right") - 1
    # Last state as of poll, including explicit gaps. Do not search backwards for a better quote.
    if not len(x):
        empty = np.zeros(len(grid), dtype=bool)
        return (
            empty,
            empty,
            empty,
            dict(
                rows=0,
                no_quote=len(grid),
                rx_stale=0,
                source_stale=0,
                bad_clock=0,
                touch=0,
                fresh_depth5=0,
                same_time_depth5=0,
                invalidations=0,
            ),
        )
    exists = (last >= 0) & valid[last]
    causal = exists & b[last]
    timely = causal & (grid - x[last, 24] <= rx)
    touch = timely & (grid - x[last, 1] <= max_age)
    depth = touch & safe_depth[last] & (grid - x[last, 7] <= rx) & (grid - x[last, 6] <= max_age)
    same = depth & (x[last, 1] == x[last, 6]) & (x[last, 24] == x[last, 7])
    stats = dict(
        rows=len(x),
        no_quote=int((~exists).sum()),
        bad_clock=int((exists & ~causal).sum()),
        rx_stale=int((causal & ~timely).sum()),
        source_stale=int((timely & ~touch).sum()),
        touch=int(touch.sum()),
        fresh_depth5=int(depth.sum()),
        same_time_depth5=int(same.sum()),
        invalidations=int((~valid).sum()),
    )
    check(sum(stats[key] for key in ("no_quote", "bad_clock", "rx_stale", "source_stale", "touch")) == len(grid))
    return touch, depth, same, stats


def fold(days):
    check(days and all(set(day) == set(days[0]) for day in days))
    top = {}
    for key in days[0]:
        if isinstance(days[0][key], dict):
            top[key] = fold([d[key] for d in days])
        elif key.startswith("max_"):
            top[key] = max(d[key] for d in days)
        else:
            top[key] = sum(d[key] for d in days)
    return top


def one_day(read, day, spec):
    start, stop = session(day)
    folder = f"inputs/{day}/"
    meta = json.loads(read(folder + "meta.json"))
    proof = json.loads(read(folder + "verified.json"))
    check(proof["day"] == day and proof["rows"] == meta["rows"] == spec["rows_scanned_total"])
    check([v[0] for v in proof["hashes"]] == [v["sha256"] for v in spec["raw_archives"]])
    check(spec["rth_start"] == meta["start_ms"] == start and spec["rth_close"] == stop)
    check(stop + 1800000 == spec["end_ms"] == meta["end_ms"] and meta["non_mono_rows"] == proof["non_mono"] == 0)
    grid = np.arange(start, stop, POLL, dtype=np.int64)
    by_symbol = {}
    series = []
    for index, symbol in enumerate(SYMS, 6):
        entry = meta["pairs"][index]
        pair = entry["pair"]
        check(pair["id"] == "arcus_xyz_" + symbol.lower() and pair["route"] == "arcus_trade_xyz")
        check(pair["primary_mkt"] == symbol + "-USD" and pair["hedge_mkt"] == "xyz:" + symbol)
        active, prints = trades(read(folder + str(index) + ".tr"), grid)
        arc, ad, at, sa = book(read(folder + str(index) + ".0.bin"), grid, 0)
        xyz, xd, xt, sx = book(read(folder + str(index) + ".1.bin"), grid, 1)
        for j, stats in enumerate((sa, sx)):
            stats["pre_compression_updates"] = entry["legs"][j]["updates"]
            check(stats["pre_compression_updates"] >= stats["rows"])
        together = arc & xyz
        strict_depth = ad & xd
        by_symbol[symbol] = dict(
            arcus=sa,
            trade_xyz=sx,
            xyz_prints=prints,
            active_xyz_trade=int(active.sum()),
            touch=coverage(together),
            depth5=coverage(strict_depth),
            depth5_same_time=coverage(at & xt),
            depth5_xyz_trade=coverage(strict_depth & active),
            touch_xyz_trade=coverage(together & active),
        )
        series.append(
            (arc, xyz, together, ad, xd, strict_depth, strict_depth & active, at & xt, active, together & active)
        )
    sets = np.asarray(series)
    names = (
        "arcus",
        "trade_xyz",
        "touch",
        "arcus_depth5",
        "trade_xyz_depth5",
        "depth5",
        "depth5_xyz_trade",
        "depth5_same_time",
        "xyz_trade",
        "touch_xyz_trade",
    )
    all_markets = {k: coverage(v) for k, v in zip(names, sets.all(axis=0), strict=True)}
    count = sets[:, 2, :].sum(axis=0)
    deep = sets[:, 5, :].sum(axis=0)
    dist = {k: {str(i): int((x == i).sum()) for i in range(11)} for k, x in (("touch", count), ("depth5", deep))}
    sessions = {}
    for key, mask in (
        ("first_hour", grid < start + 3600000),
        ("middle", (grid >= start + 3600000) & (grid < stop - 3600000)),
        ("last_hour", grid >= stop - 3600000),
    ):
        sessions[key] = dict(
            polls=int(mask.sum()),
            all_touch=int((count[mask] == 10).sum()),
            all_depth5=int((deep[mask] == 10).sum()),
            symbol_touch=int(count[mask].sum()),
            symbol_depth5=int(deep[mask].sum()),
        )
    check(len(grid) == sum(v["polls"] for v in sessions.values()))
    return dict(
        by_symbol=by_symbol,
        all_ten=all_markets,
        distribution=dist,
        sessions=sessions,
        by_pair=fold(list(by_symbol.values())),
    )


def audit():
    source = Input()
    spec = json.loads(source.read("inputs/dev.json"))
    check(sorted(spec) == list(DAYS))
    for p in ["scan/market.go", "scan/run.py"]:
        source.read(p)
    days = {k: one_day(source.read, k, spec[k]) for k in DAYS}
    total = fold(list(days.values()))
    check(total["all_ten"]["touch"]["polls"] == 1530000 and total["by_pair"]["touch"]["polls"] == 15300000)
    return dict(
        schema="pair_basis_historical_rth_coverage_v1",
        scope="consumed_development_only",
        poll_ms=POLL,
        raw_capture_reverified=False,
        original_available_clock_precision=None,
        contemporaneous_fx=None,
        all_venues_with_fx=None,
        independent_observations=0,
        scorable=False,
        live_authorized=False,
        status="INCOMPLETE_EVIDENCE",
        files=source.files,
        bytes=source.size,
        archive_index_sha256=PIN,
        days=days,
        total=total,
    )


if __name__ == "__main__":
    try:
        print(json.dumps(audit(), sort_keys=True, separators=(",", ":"), allow_nan=False))
    except Exception:
        raise SystemExit("invalid_rth_history") from None
