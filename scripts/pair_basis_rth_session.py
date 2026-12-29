"""One pre-window RTH diagnostic with a fixed NYSE denominator. No account client."""

from __future__ import annotations

import argparse
import os
import shutil
import sys
import time
from collections import Counter
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_capture_chain as chain
    from . import pair_basis_continuous as receiver
    from .pair_basis_continuous_check import Markets, ceil_ms
    from .pair_basis_evidence import canonical, require
else:
    import pair_basis_capture_chain as chain
    import pair_basis_continuous as receiver
    from pair_basis_continuous_check import Markets, ceil_ms
    from pair_basis_evidence import canonical, require

TOOLING = "cdebdcae52e54afcf92657329d73ce7eef587c6402fe1924b1076450d8e095f3"
START, STOP = 1798468200000, 1798491600000
STEP = 100
BLOCK = 1800000
MS = 1000000
N = (STOP - START) // STEP
OUTPUT = Path(__file__).resolve().parents[1] / ".agent-state" / "ryven_rth_20261228"
NO_SCORE = dict(
    scorable=False,
    live_authorized=False,
    independent_observations=0,
    verified_net_usd=None,
    complete_prints=None,
    actual_priority=None,
    actual_fees=None,
    posted_funding=None,
)


def time_check(now):
    ny = ZoneInfo("America/New_York")
    require(datetime.fromtimestamp(START / 1000, ny).isoformat() == "2026-12-28T09:30:00-05:00")
    require(datetime.fromtimestamp(STOP / 1000, ny).isoformat() == "2026-12-28T16:00:00-05:00")
    require(STOP < receiver.OPEN and N == 234000)
    if now < START - 20 * 60000:
        return "NOT_DUE"
    if now >= STOP - 60000:
        return "CLOSED"
    return "WARMUP" if now < START else "IN_SESSION"


def five(book):
    return book is not None and min(len(book["bids"]), len(book["asks"])) >= 5


class SessionMarkets(Markets):
    """Count simultaneous fresh books separately from FX and depth availability."""

    def tick(self, at):
        before = self.grid["fx_ok"]
        super().tick(at)
        fx_ok = self.grid["fx_ok"] > before
        # A valid fallback route is sufficient for the existing price metric.
        # Track both routes' subscriptions separately from any claim of lossless prints.
        subscriptions = all(
            s.online and len(s.acks) == 2 * len(self.per_symbol) for s in (self.primary, *self.hedge.values())
        )
        self.grid["all_subscriptions"] += int(subscriptions)
        pairs = levels = 0
        for symbol, stats in self.per_symbol.items():
            a, _ = self.primary.book_at(symbol, at)
            b, _ = self.book(symbol, at)
            pair = a is not None and b is not None
            depth = five(a) and five(b)
            stats["both_books"] += int(pair)
            stats["both_five"] += int(depth)
            stats["both_five_with_fx"] += int(depth and fx_ok)
            pairs += int(pair)
            levels += int(depth)
        self.grid["all_pairs"] += int(pairs == 10)
        self.grid["all_five"] += int(levels == 10)
        self.grid["all_five_with_fx"] += int(levels == 10 and fx_ok)
        self.grid["all_five_with_fx_and_acks"] += int(levels == 10 and fx_ok and subscriptions)


def volume_sizes(tape, parts):
    sizes = []
    for i in range(1, parts + 1):
        meta = chain.load(tape / f"{i:08d}.json")
        if START * MS <= meta["utc_bucket_ns"] < STOP * MS:
            sizes.append((tape / f"{i:08d}.gz").stat().st_size)
    return dict(
        rth_volumes=len(sizes),
        expected_volumes=26,
        rth_compressed_bytes=sum(sizes),
        largest_volume_bytes=max(sizes, default=None),
        peak_regime_verified=None,
        full_period_bytes=None,
    )


class Coverage:
    """Advance the book only after sampling all earlier 100 ms cuts. No interpolation."""

    def __init__(self, start=START, stop=STOP):
        require(start < stop and (stop - start) % STEP == 0)
        self.now = self.start = start
        self.stop = stop
        self.blocks: list[Counter] = []
        self.joint_run = self.joint_gap = 0
        self.longest_ok = self.longest_gap = 0
        self.left_missing = self.right_missing = 0
        self.measured = 0
        self.overall: Counter = Counter()

    def before(self, through, state, started, ended):
        while self.now < min(through, self.stop):
            idx = (self.now - self.start) // BLOCK
            if idx == len(self.blocks):
                self.blocks.append(Counter())
            bucket = self.blocks[idx]
            bucket["polls"] += 1
            ok = False
            if not started or ended:
                self.left_missing += int(not started)
                self.right_missing += int(bool(ended))
                bucket["outside_recording"] += 1
            else:
                self.measured += 1
                cols = (
                    "all_arcus",
                    "all_trade_xyz",
                    "all_joint",
                    "fx_ok",
                    "any_joint",
                    "symbol_joint",
                    "all_pairs",
                    "all_five",
                    "all_five_with_fx",
                    "all_subscriptions",
                    "all_five_with_fx_and_acks",
                )
                prior = [state.grid[col] for col in cols]
                state.tick(self.now)
                for k, v in zip(cols, prior, strict=True):
                    gain = state.grid[k] - v
                    bucket[k] += gain
                    self.overall[k] += gain
                    if k == "all_joint":
                        ok = bool(gain)
            self.joint_run = self.joint_run + 1 if ok else 0
            self.joint_gap = 0 if ok else self.joint_gap + 1
            self.longest_gap = max(self.longest_gap, self.joint_gap)
            self.longest_ok = max(self.longest_ok, self.joint_run)
            self.now += STEP

    def seal(self, state) -> dict:
        self.before(self.stop, state, True, True)
        n = (self.stop - self.start) // STEP
        require(sum(b["polls"] for b in self.blocks) == n == self.measured + self.left_missing + self.right_missing)
        require(self.measured == state.grid["polls"] and self.measured > 0)
        return dict(
            polls=n,
            measured=self.measured,
            before_start=self.left_missing,
            after_stop=self.right_missing,
            joint_ok=self.overall["all_joint"],
            joint_percent_of_session=round(self.overall["all_joint"] * 100 / n, 6),
            longest_uncovered_ms=self.longest_gap * STEP,
            longest_covered_ms=self.longest_ok * STEP,
            by_half_hour=[dict(start_ms=self.start + i * BLOCK, **b) for i, b in enumerate(self.blocks)],
        )


def verify(path: Path):
    require(path.is_dir() and not path.is_symlink())
    tape = path / "tape"
    header = chain.load(tape / "header.json")
    require(header["registration"] == receiver.REGISTRATION and header["scope"] == "diagnostic")
    require(header["tooling"] == TOOLING and header["rotate_seconds"] == 900)
    receipt = chain.load(path / "capture.json")
    require(receipt["scorable"] is False and receipt["live_authorized"] is False)
    footer = chain.load(tape / "complete.json")
    require(all(receipt[k] == v for k, v in footer.items()))
    state = SessionMarkets()
    coverage = Coverage()
    start = end = last = silence = 0
    name = ""
    for row in chain.rows(tape, receipt["root"]):
        now = ceil_ms(row["ns"])
        require(START - 20 * 60000 <= now < STOP + 30 * 60000 and now < receiver.OPEN, "outside_rehearsal")
        name, event = row["stream"], row["event"]
        coverage.before(now, state, start, end)
        if name == "clock":
            kind = event["kind"]
            if kind == "begin":
                require(not start and state.terms and now < STOP)
                start = last = now
            require(start and not end)
            silence = max(silence, now - last)
            last = now
            if kind == "end":
                end = now
        within = bool(start and not end and START <= now < STOP)
        if name == "fees" and end:
            require(event["snapshot"]["started_ns"] >= (end - 1) * MS)
        # For print comparisons, require BOTH execution and availability inside RTH.
        if event["kind"] == "trade" and name in state.hedge:
            within = within and START <= event["source_ms"] < STOP
        state.step(name, event, now, within)
    require(start and end > start and name == "fees")
    require(header == chain.load(tape / "header.json") and receipt == chain.load(path / "capture.json"))
    require(footer == chain.load(tape / "complete.json"))
    stats = coverage.seal(state)
    data: dict = state.summary()
    require(stats["polls"] == N and stats["joint_ok"] == state.grid["all_joint"])
    require(state.grid["all_five_with_fx_and_acks"] <= state.grid["all_five_with_fx"] <= stats["joint_ok"])
    require(stats["joint_ok"] <= state.grid["all_pairs"] <= stats["measured"])
    return dict(
        schema="pair_basis_rth_20261228_v1",
        scope="diagnostic",
        status="INCOMPLETE_EVIDENCE",
        start_ms=START,
        end_ms=STOP,
        receive_start_ms=start,
        receive_end_ms=end,
        clock_gap_ms=silence,
        receiver_spanned_session=start <= START and end >= STOP,
        coverage=stats,
        recorded_grid=data["grid"],
        per_symbol=data["per_symbol"],
        in_session_disconnects=data["disconnects"],
        prints=data["print_comparison"],
        funding_slots_seen=data["distinct_funding_hours"],
        snapshot_issues=data["bad_rules"],
        clock_accuracy=None,
        root=footer["root"],
        parts=footer["parts"],
        size_evidence=volume_sizes(tape, footer["parts"]),
        fx_conflicts=state.fx.counts["source_conflict"],
        fx_sequence_regressions=state.fx.counts["sequence_regression"],
        **NO_SCORE,
    )


def capture():
    now = time.time_ns() // MS
    require(time_check(now) in ("WARMUP", "IN_SESSION"), "not_due_or_closed")
    require(receiver.tooling() == TOOLING and not OUTPUT.parent.is_symlink())
    require(shutil.disk_usage(OUTPUT.parent).free >= 4 * 2**30, "low_space")
    OUTPUT.mkdir(mode=0o700)
    # Reserve 60 s after the close. No order or account calls are available.
    seconds = (STOP - now + 999) // 1000 + 60
    receipt = receiver.capture(OUTPUT / "tape", seconds, 900)
    chain.store(OUTPUT / "capture.json", receipt)
    report = verify(OUTPUT)
    chain.store(OUTPUT / "report.json", report)
    return report


def inspect():
    s = time_check(time.time_ns() // MS)
    return dict(
        timing=s,
        tool_match=receiver.tooling() == TOOLING,
        start_ms=START,
        stop_ms=STOP,
        denominator=N,
        exists=OUTPUT.exists(),
        verified_measurement=None,
        **NO_SCORE,
    )


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group(required=True)
    for flag in ("--check", "--capture", "--verify"):
        modes.add_argument(flag, action="store_true")
    args = parser.parse_args()
    try:
        if args.check:
            result = inspect()
        elif args.capture:
            result = capture()
        else:
            result = verify(OUTPUT)
            if (OUTPUT / "report.json").exists():
                require(result == chain.load(OUTPUT / "report.json"))
        print(canonical(result))
    except Exception:
        raise SystemExit("invalid_or_incomplete_session") from None
