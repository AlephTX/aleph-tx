"""Bounded anonymous market observation, with an offline-only verification path.

The clock and coverage checks are diagnostics. No order or account clients.
Each capture creates a new private directory. Failed or partial input stays there.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
from collections import Counter
from collections.abc import Iterable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from . import pair_basis_public_fees as fees
    from . import pair_basis_public_fx as fx
    from . import pair_basis_public_queue as depth
    from .pair_basis_evidence import canonical, natural, require
else:
    import pair_basis_public_fees as fees
    import pair_basis_public_fx as fx
    import pair_basis_public_queue as depth
    from pair_basis_evidence import canonical, natural, require

ROOT = Path(__file__).resolve().parent
POLL_MS = 100
SCHEMA = "pair_basis_public_observation_v1"


def sample_grid(fx_rows: Iterable[dict], queue_rows: Iterable[dict], start: int, end: int) -> dict:
    """Merge on availability at a fixed grid. Do not interpolate or use newer rows."""
    require(natural(start) < natural(end) and end - start <= 2 * 86_400_000, "invalid_span")
    rates, books = iter(fx_rows), iter(queue_rows)
    quote, rate, book = None, next(rates, None), next(books, None)
    state = depth.QueueState()
    counts: Counter = Counter()
    per_coin = {symbol: Counter() for symbol in depth.COINS}
    for now in range(start, end, POLL_MS):
        while rate is not None and rate["available_ms"] <= now:
            require(quote is None or quote["available_ms"] < rate["available_ms"])
            quote = rate
            rate = next(rates, None)
        while book is not None and book["available_ms"] <= now:
            state.push(book)
            book = next(books, None)
        good = quote is not None and quote["status"] == "ok" and now <= quote["valid_until_ms"]
        if good:
            require(quote is not None and quote["observed_ms"] <= quote["available_ms"])
        counts["polls"] += 1
        counts["valid_fx"] += int(good)
        usable = 0
        for symbol, group in per_coin.items():
            seen, reason = state.book_at(symbol, now)
            if seen is None:
                require(isinstance(reason, str))
                group[reason] += 1
                continue
            group["fresh"] += 1
            group["joint"] += int(good)
            group["joint_at_least_five_each_side"] += int(good and min(len(seen["bids"]), len(seen["asks"])) >= 5)
            usable += 1
        counts["all_books"] += int(usable == len(per_coin))
        counts["all_books_and_fx"] += int(usable == len(per_coin) and good)
    # Exhaust the verification iterators even when the overlapping interval ends early.
    for _ in rates:
        pass
    for _ in books:
        pass
    return dict(start_ms=start, end_ms=end, poll_ms=POLL_MS, counts=dict(counts), by_coin=per_coin)


def clock_range(path: Path, wall: str, mono: str) -> tuple[int, int]:
    lo, hi = None, None
    with path.open("rb") as stream:
        for raw in stream:
            row = json.loads(raw)
            epoch = natural(row[wall]) - natural(row[mono])
            lo = epoch if lo is None else min(lo, epoch)
            hi = epoch if hi is None else max(hi, epoch)
    if lo is None or hi is None:
        raise ValueError("empty_clock")
    return lo, hi


def envelope(before: dict, after_started: int, fx_proof: dict, queue_proof: dict) -> tuple[int, int]:
    starts = [natural(p["start_ms"]) for p in (fx_proof, queue_proof)]
    ends = [natural(p["end_ms"]) for p in (fx_proof, queue_proof)]
    require(natural(before["observations_through_ms"]) < min(starts), "late_fee_baseline")
    require(max(ends) * 1_000_000 < natural(after_started), "overlapping_recheck")
    require(max(starts) < min(ends), "no_overlap")
    return max(starts), min(ends)


def analyze(path: Path) -> dict:
    q, f = path / "queue", path / "fx"
    for p in (path, q, f):
        require(p.is_dir() and not p.is_symlink())
    for p in (q / "public.ndjson", q / "summary.json", f / "manifest.json", f / "events.ndjson"):
        require(p.is_file() and not p.is_symlink())
    require(tuple("xyz:" + sym for sym in fees.SYMS) == depth.COINS)
    initial = fees.read(path / "before.json")
    final = fees.read(path / "after.json")
    before = fees.summary(initial)
    after = fees.summary(final, initial)
    fx_proof = fx.verify(f)
    queue_proof = depth.summary(q)
    require((q / "summary.json").read_bytes() == depth.packed(queue_proof), "queue_summary_mismatch")
    start, end = envelope(before, final["started_ns"], fx_proof, queue_proof)
    ranges = [
        clock_range(f / "events.ndjson", "received_ns", "received_mono_ns"),
        clock_range(q / "public.ndjson", "receipt_ns", "monotonic_ns"),
    ]
    spread = max(r[1] for r in ranges) - min(r[0] for r in ranges)
    require(spread <= fx.MAX_WALL_SLIP_NS, "incompatible_receiver_clocks")
    extra = {}
    require(not queue_proof.get("fast"), "unexpected_queue_mode")
    short = path / "fast"
    require(not short.is_symlink())
    if short.exists():
        for p in (short / "public.ndjson", short / "summary.json"):
            require(p.is_file() and not p.is_symlink())
        fast_proof = depth.summary(short)
        require(fast_proof.get("fast") is True and (short / "summary.json").read_bytes() == depth.packed(fast_proof))
        lo, hi = envelope(before, final["started_ns"], fx_proof, fast_proof)
        start, end = max(start, lo), min(end, hi)
        ranges.append(clock_range(short / "public.ndjson", "receipt_ns", "monotonic_ns"))
        spread = max(r[1] for r in ranges) - min(r[0] for r in ranges)
        require(spread <= fx.MAX_WALL_SLIP_NS, "incompatible_receiver_clocks")
        # Never combine levels from different snapshot streams.
        extra["fast_queue"] = fast_proof
        extra["fast_overlap"] = sample_grid(fx.iter_fx(f), depth.read_events(short), start, end)
        verify_hash(short / "public.ndjson", fast_proof["sha256"])
    grid = sample_grid(fx.iter_fx(f), depth.read_events(q), start, end)
    # A late recheck can report change, never supply an earlier decision's missing terms.
    verify_hash(q / "public.ndjson", queue_proof["sha256"])
    verify_hash(f / "events.ndjson", fx_proof["events_sha256"])
    return {
        **extra,
        "schema": SCHEMA,
        "status": "INCOMPLETE_EVIDENCE",
        "live_authorized": False,
        "scorable": False,
        "clock_offset_range_ns": spread,
        "clock_sync_error_ns": None,
        "overlap": grid,
        "before": before,
        "after": after,
        "fx": fx_proof,
        "queue": queue_proof,
        "actual_priority": None,
        "complete_prints": None,
        "private_fills": None,
        "verified_net_usd": None,
    }


def verify_hash(path: Path, expected: str) -> None:
    with path.open("rb") as fh:
        require(hashlib.file_digest(fh, "sha256").hexdigest() == expected, "changed_capture")


def capture(path: Path, seconds: int, with_fast: bool = False) -> dict:
    require(natural(seconds) <= 86400)
    path.mkdir(mode=0o700)
    fees.save(path / "before.json", fees.capture())

    def record(name: str, script: str) -> None:
        cmd = [sys.executable, "-IB", str(ROOT / script), "--seconds", str(seconds), "--output", str(path / name)]
        if name == "fast":
            cmd.append("--fast")
        result = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=seconds + 600)
        require(result.returncode in (0, 1), "recording_failed")

    with ThreadPoolExecutor(max_workers=3) as pool:
        tasks = [
            pool.submit(record, "fx", "pair_basis_public_fx_capture.py"),
            pool.submit(record, "queue", "pair_basis_public_queue.py"),
        ]
        if with_fast:
            tasks.append(pool.submit(record, "fast", "pair_basis_public_queue.py"))
        for task in tasks:
            task.result()
    fees.save(path / "after.json", fees.capture())
    result = analyze(path)
    with (path / "joint.json").open("x") as out:
        out.write(canonical(result) + "\n")
        out.flush()
        os.fsync(out.fileno())
    return result


def verify(path: Path) -> dict:
    result = analyze(path)
    summary = path / "joint.json"
    require(not summary.is_symlink() and summary.read_text() == canonical(result) + "\n", "joint_summary_mismatch")
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group(required=True)
    modes.add_argument("--output", type=Path)
    modes.add_argument("--verify", type=Path)
    parser.add_argument("--with-fast", action="store_true", help="also require a separate fast book stream")
    parser.add_argument("--seconds", type=int, default=90)
    args = parser.parse_args()
    try:
        os.umask(0o077)
        report = verify(args.verify) if args.verify else capture(args.output, args.seconds, args.with_fast)
        require(not args.with_fast or "fast_queue" in report)
        print(
            canonical(
                dict(
                    schema=SCHEMA,
                    status=report["status"],
                    live_authorized=False,
                    grid=report["overlap"]["counts"],
                    changes=len(report["after"]["changes"]),
                )
            )
        )
        return 0
    except (ArithmeticError, AttributeError, LookupError, OSError, TypeError, ValueError, subprocess.SubprocessError):
        print(canonical(dict(status="invalid_or_incomplete_capture", live_authorized=False)))
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
