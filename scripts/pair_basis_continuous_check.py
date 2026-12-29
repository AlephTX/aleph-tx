"""Stream-verify anonymous rehearsal volumes, including stale periods, without scoring."""

from __future__ import annotations

import argparse
import sys
from collections import Counter
from decimal import Decimal
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_arcus_stream as arcus
    from . import pair_basis_capture_chain as chain
    from . import pair_basis_public_fees as fees
    from . import pair_basis_public_fx as fx
    from . import pair_basis_public_queue as xyz
    from .pair_basis_continuous import MS, OPEN, REGISTRATION
    from .pair_basis_evidence import canonical, natural, require
    from .pair_basis_public_alignment import levels_match
else:
    import pair_basis_arcus_stream as arcus
    import pair_basis_capture_chain as chain
    import pair_basis_public_fees as fees
    import pair_basis_public_fx as fx
    import pair_basis_public_queue as xyz
    from pair_basis_continuous import MS, OPEN, REGISTRATION
    from pair_basis_evidence import canonical, natural, require
    from pair_basis_public_alignment import levels_match


def choose(a, b):
    if a and b and a["source_ms"] == b["source_ms"] and not levels_match(a, b):
        return None, "conflict"
    if a and (not b or a["source_ms"] >= b["source_ms"]):
        return a, "regular"
    if b:
        return b, "fast"
    return None, "missing"


def ceil_ms(ns):
    return (ns + MS - 1) // MS


class Markets:
    def __init__(self):
        self.primary = arcus.ArcusState()
        self.hedge = {"fast": xyz.QueueState(), "regular": xyz.QueueState()}
        self.fx = fx.Stream()
        self.probe = fx.Stream()
        self.latest = None
        self.first_ack = 0
        self.prints: Counter = Counter()
        self.matched = 0
        self.ping = None
        self.gaps: Counter = Counter()
        self.counts: Counter = Counter()
        self.per_symbol = {symbol: Counter() for symbol in arcus.SYMBOLS}
        self.grid: Counter = Counter()
        self.terms = []
        self.previous = None
        self.longest = self.run = 0

    def book(self, symbol, now):
        coin = f"xyz:{symbol}"
        return choose(*(self.hedge[k].book_at(coin, now)[0] for k in ("regular", "fast")))

    def tick(self, at):
        self.grid["polls"] += 1
        fresh = fx._calculate(self.fx.book, at)
        valid = fresh["status"] == "ok"
        self.grid["fx_" + fresh["status"]] += 1
        for pair, quote in self.fx.book.items():
            if at > quote["source_ns"] // MS + fx.MAX_AGE_MS:
                self.grid["expired_" + pair] += 1
        alt = {**self.probe.book, **{s: q for s, q in self.fx.book.items() if s in fx.MARKETS["kraken"]}}
        self.grid["probe_only_fx_valid"] += int(fx._calculate(alt, at)["status"] == "ok")
        arc = hedges = both = 0
        for symbol, stats in self.per_symbol.items():
            a, reason = self.primary.book_at(symbol, at)
            b, selected = self.book(symbol, at)
            stats["primary_" + (reason or "fresh")] += 1
            stats["hedge_" + selected] += 1
            arc += int(a is not None)
            hedges += int(b is not None)
            joint = bool(a and b and valid)
            stats["joint"] += int(joint)
            both += int(joint)
        self.grid.update(
            all_arcus=int(arc == 10),
            all_trade_xyz=int(hedges == 10),
            all_joint=int(both == 10),
            symbol_joint=both,
            symbol_checks=10,
            any_joint=int(both > 0),
        )
        self.run = 0 if both == 10 else self.run + 1
        self.longest = max(self.longest, self.run)

    def step(self, stream, e, at, in_window):
        kind = e["kind"]
        self.counts[stream + "_" + kind] += 1
        if stream == "fx":
            self.latest = self.fx.step(e)
            if kind == "disconnect" and in_window:
                self.gaps[e["venue"]] += 1
        elif stream == "probe":
            if kind == "gap":
                self.probe.book.clear()
            else:
                require(kind == "quote" and natural(e["received_ns"]) <= e["available_ns"])
                fx._validate("okx", e["quote"])
                self.probe._quote(e["quote"], e["received_ns"])
        elif stream == "arcus":
            self.primary.push(e)
            if kind == "disconnect" and in_window:
                self.gaps[stream] += 1
        elif stream in self.hedge:
            self.hedge[stream].push(e)
            if stream == "regular" and kind in ("gap", "end"):
                self.ping = None
            if kind == "gap" and in_window:
                self.gaps[stream] += 1
            if kind == "trade" and in_window and (not self.first_ack or e["source_ms"] < self.first_ack):
                self.counts[stream + "_trade_before_alignment"] += 1
            if not self.first_ack and all(len(s.acks) == 20 for s in self.hedge.values()):
                self.first_ack = at + 1
            if kind == "trade" and in_window and self.first_ack and e["source_ms"] >= self.first_ack:
                key = e["coin"], e["source_ms"], e["aggressor"], Decimal(e["px"]), Decimal(e["qty"])
                delta = 1 if stream == "regular" else -1
                if delta * self.prints[key] < 0:
                    self.matched += 1
                self.prints[key] += delta
                if not self.prints[key]:
                    del self.prints[key]
        elif stream == "fees":
            require(kind == "snapshot")
            s = fees.summary(e["snapshot"], self.previous)
            require(s["observations_through_ms"] <= at)
            self.terms.append(s)
            self.previous = e["snapshot"]
        elif stream == "health":
            require(set(e) == {"kind", "available_ns"} and kind in ("ping", "pong"))
            require(self.hedge["regular"].online and (kind == "ping") == (self.ping is None))
            self.ping = at if kind == "ping" else None
        elif stream == "clock":
            require(set(e) == {"kind", "available_ns"} and kind in ("begin", "tick", "end"))
        else:
            raise ValueError("unknown_stream")

    def summary(self):
        counts = self.counts
        require(self.fx.ended and all(x.ended for x in self.hedge.values()))
        require(len(self.terms) >= 2 and counts["clock_begin"] == counts["clock_end"] == 1)
        require(self.grid["polls"] and counts["clock_tick"])
        disagreement = dict(
            matched=self.matched,
            regular_only=sum((+self.prints).values()),
            fast_only=sum((-self.prints).values()),
            comparable=bool(
                self.first_ack
                and not self.gaps["regular"]
                and not self.gaps["fast"]
                and self.matched
                and not self.counts["fast_trade_before_alignment"]
                and not self.counts["regular_trade_before_alignment"]
            ),
        )
        return dict(
            grid=dict(self.grid),
            per_symbol=self.per_symbol,
            event_counts=counts,
            max_consecutive_incomplete_polls=self.longest,
            disconnects=self.gaps,
            print_comparison=disagreement,
            fee_snapshots=len(self.terms),
            rule_hashes=len({t["rules_sha256"] for t in self.terms}),
            bad_rules=sorted({k for t in self.terms for k in t["issues"]}),
            distinct_funding_hours=len({t["slot_ms"] for t in self.terms if t["published_funding_legs"] == 20}),
            min_published_legs=min(t["published_funding_legs"] for t in self.terms),
            actual_fee=None,
            paid_funding=None,
            actual_priority=None,
            complete_prints=None,
            clock_accuracy=None,
            independent_receipt=None,
            verified_pnl=None,
            scorable=False,
            live_authorized=False,
            status="INCOMPLETE_EVIDENCE",
        )


def verify(path: Path, root=None, export=None):
    header = chain.load(path / "header.json")
    require(header["registration"] == REGISTRATION and header["scope"] == "diagnostic")
    state = Markets()
    start = end = grid = heartbeat = silence = 0
    stream = ""
    footer = chain.load(path / "complete.json")
    for row in chain.rows(path, footer["root"] if root is None else root):
        stream, event = row["stream"], row["event"]
        now = ceil_ms(row["ns"])
        require(now < OPEN, "rehearsal_only")
        if stream == "clock" and event["kind"] == "begin":
            require(not start and state.terms and state.terms[-1]["observations_through_ms"] <= now)
            start = grid = heartbeat = now
        if start and not end:
            require(now - start <= 86_500_000)
            while grid < now:
                state.tick(grid)
                grid += 100
            if stream == "clock":
                silence = max(silence, now - heartbeat)
                heartbeat = now
                if event["kind"] == "end":
                    end = now
        if stream == "clock" and event["kind"] == "tick":
            require(start and not end)
        if stream == "fees" and end:
            require(event["snapshot"]["started_ns"] >= (end - 1) * MS)
        if export is not None:
            export.before(now, state)
        state.step(stream, event, now, bool(start and not end))
        if export is not None:
            # Both the Rust feed and the cost stream use the later fan-in time.
            projected = dict(event, available_ns=row["ns"]) if stream == "fx" else event
            export.push(now, stream, projected, state)
    require(0 < start < end and stream == "fees" and footer == chain.load(path / "complete.json"))
    require(header == chain.load(path / "header.json"))
    summary = dict(
        start_ms=start,
        end_ms=end,
        max_heartbeat_gap_ms=silence,
        receiver_tooling=header["tooling"],
        bytes_compressed=sum(f.stat().st_size for f in path.glob("*.gz")),
        **footer,
        **state.summary(),
    )
    if export is not None:
        export.finish(summary)
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--verify", type=Path, required=True)
    parser.add_argument("--root")
    args = parser.parse_args()
    try:
        print(canonical(verify(args.verify, args.root)))
    except Exception:
        raise SystemExit("invalid_continuous_evidence") from None
