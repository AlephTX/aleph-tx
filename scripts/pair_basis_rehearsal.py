"""Produce a single diagnostic V3 adapter input from verified public volumes.

The adapter supports at most five levels. This projection is never a signed
forward receipt. The full chain retains every original public observation.
"""

from __future__ import annotations

import argparse
import os
import struct
import sys
from contextlib import ExitStack
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_continuous_check as audit
    from .pair_basis_continuous_check import MS, arcus, chain, fees, fx, xyz
    from .pair_basis_evidence import canonical, require
else:
    import pair_basis_continuous_check as audit
    from pair_basis_continuous_check import MS, arcus, chain, fees, fx, xyz
    from pair_basis_evidence import canonical, require

SYMBOLS = {s: str(i) for i, s in enumerate(fees.SYMS, 6)}


def row(at, book):
    values = [0.0] * 28
    values[0] = at
    if book is None:
        values[26] = -1.0
    else:
        wall = book["wall_ns"] if "wall_ns" in book else book["receipt_ns"]
        rx = wall // MS
        require(book["source_ms"] <= rx <= at and audit.ceil_ms(book["available_ns"]) <= at)
        values[1] = values[6] = book["source_ms"]
        values[7] = values[24] = rx
        values[26] = 1.0
        for side, offset in (("bids", 0), ("asks", 2)):
            for i, level in enumerate(book[side][:5]):
                j = (2 if not i else 4 + i * 4) + offset
                values[j], values[j + 1] = float(level[0]), float(level[1])
    return struct.pack("<28d", *values)


class Projection:
    def __init__(self, path, stack, stop):
        self.stop = stop
        require(tuple(SYMBOLS) == arcus.SYMBOLS and tuple("xyz:" + s for s in SYMBOLS) == xyz.COINS)
        path.mkdir(mode=0o700)
        self.path = path
        self.fxdir = path / "fx"
        self.fxdir.mkdir(mode=0o700)
        self.spot = stack.enter_context((self.fxdir / "events.ndjson").open("xb"))
        self.dual = stack.enter_context((path / "dual.ndjson").open("xb"))
        self.books, self.prints = {}, {}
        for s, slot in SYMBOLS.items():
            for leg in (0, 1):
                self.books[s, leg] = stack.enter_context((path / f"{slot}.{leg}.bin").open("xb"))
            self.prints[s] = stack.enter_context((path / f"{slot}.tr").open("w"))
        self.on = False
        self.last: dict = {}
        self.expiry: dict = {}
        self.snapshots = 0

    def refresh(self, symbol, leg, now, state):
        book, _ = state.primary.book_at(symbol, now) if leg == 0 else state.book(symbol, now)
        key = symbol, leg
        if book is not self.last.get(key):
            self.books[key].write(row(now, book))
            self.last[key] = book
        if book is not None:
            delay = 250 if leg == 0 else 500
            rx = book["wall_ns" if leg == 0 else "receipt_ns"] // MS
            self.expiry[key] = min(rx + delay, book["source_ms"] + delay + 1000) + 1
        else:
            self.expiry.pop(key, None)

    def before(self, now, state):
        # An expiry can reveal another still-fresh whole snapshot. Handle this
        # at the actual expiry instant, even if the next input is much later.
        while self.on and self.expiry and min(self.expiry.values()) <= min(now, self.stop - 1):
            key = min(self.expiry, key=self.expiry.__getitem__)
            self.refresh(key[0], key[1], self.expiry[key], state)

    def push(self, now, stream, event, state):
        kind = event["kind"]
        if stream == "clock":
            if kind in ("begin", "end"):
                self.on = kind == "begin"
            return
        if stream == "fees":
            self.snapshots += 1
            fees.save(self.path / f"fee_{self.snapshots}.json", event["snapshot"])
            return
        if stream == "fx":
            self.spot.write(chain.encode(event))
            if self.on and now < self.stop:
                q = fx._calculate(state.fx.book, now)
                ok = q["status"] == "ok"
                self.dual.write(
                    chain.encode(
                        dict(
                            available_ms=now,
                            observed_ms=q["observed_ms"] or now,
                            primary_usd=float(q["primary_usd"]) if ok else 0,
                            hedge_usd=float(q["hedge_usd"]) if ok else 0,
                            worst_depeg_bps=float(q["worst_depeg_bps"]) if ok else None,
                        )
                    )
                )
            return
        if not self.on or now >= self.stop or stream in ("probe", "health"):
            return
        primary = stream == "arcus"
        if kind in ("gap", "disconnect", "end"):
            for symbol in SYMBOLS:
                self.refresh(symbol, int(not primary), now, state)
                if stream == "fast":
                    self.prints[symbol].write(f"{now} 0 0 0 0\n")
        if kind not in ("book", "ack", "trade"):
            return
        symbol = event["symbol"] if primary else event["coin"][4:]
        if kind != "trade":
            self.refresh(symbol, int(not primary), now, state)
        if stream == "fast":
            if kind == "ack" and event["channel"] == "trades":
                self.prints[symbol].write(f"{now} 0 0 1 0\n")
            elif kind == "trade":
                side = 1 if event["aggressor"] == "buy" else -1
                self.prints[symbol].write(f"{now} {event['source_ms']} {side} {event['px']} {event['qty']}\n")

    def finish(self, summary):
        self.spot.flush()
        p = fx._summarize(self.fxdir)
        chain.store(self.fxdir / "manifest.json", p)
        fx.verify(self.fxdir)


def convert(path, output, root):
    os.umask(0o077)
    checked = audit.verify(path, root)
    summary = {}
    with ExitStack() as stack:
        projection = Projection(output, stack, checked["end_ms"])
        summary = audit.verify(path, root, projection)
    require(summary == checked and summary["root"] == root)
    fingerprint = {str(f.relative_to(output)): chain.sha(f) for f in output.rglob("*") if f.is_file()}
    meta = dict(
        scope="diagnostic",
        scorable=False,
        live_authorized=False,
        root=root,
        files=fingerprint,
        coverage=summary["grid"],
        unresolved_prints=summary["print_comparison"],
        start_ms=summary["start_ms"],
        end_ms=summary["end_ms"],
    )
    chain.store(output / "projection.json", meta)
    # Publish input window last. A partial projection is ineligible even for a rehearsal.
    chain.store(output / "window.json", {k: summary[k] for k in ("start_ms", "end_ms")})
    return dict(root=root, files=len(fingerprint), scorable=False, live_authorized=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--root", required=True)
    args = parser.parse_args()
    try:
        print(canonical(convert(args.input, args.output, args.root)))
    except Exception:
        raise SystemExit("projection_incomplete") from None
