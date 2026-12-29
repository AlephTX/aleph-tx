"""Offline cost reconciliation for simulated Arcus / TradeXYZ Rust paths.

No authorization, trading or independent verification is inferred from arithmetic.
Only aggregate diagnostics leave the process. Public rates never stand in for payments.
"""

from __future__ import annotations

import argparse
import sys
from bisect import bisect_left, bisect_right
from collections import Counter, defaultdict
from collections.abc import Iterable
from decimal import Decimal, localcontext
from itertools import chain
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_cost_ledger_projection as projection
    from . import pair_basis_public_fees as rules
    from . import pair_basis_public_fx as fx
    from .pair_basis_cost_ledger_trace import DAY, HOUR, LEGS, SLOTS, ZERO, Fill, Market, boundaries, parse_arm
    from .pair_basis_evidence import HEX64, amount, canonical, digest, natural, require
else:
    import pair_basis_cost_ledger_projection as projection
    import pair_basis_public_fees as rules
    import pair_basis_public_fx as fx
    from pair_basis_cost_ledger_trace import DAY, HOUR, LEGS, SLOTS, ZERO, Fill, Market, boundaries, parse_arm
    from pair_basis_evidence import HEX64, amount, canonical, digest, natural, require

SCHEMA = "pair_basis_cost_ledger_v1"
MARKETS = tuple((slot, leg) for slot in SLOTS for leg in LEGS)


def _quotes(rows: Iterable[dict], needed: set[int]) -> dict[int, dict]:
    """Consume the entire validated stream, retaining only queried as-of rows."""
    times = iter(sorted(needed))
    at, prior = next(times, None), None
    result = {}

    def drain(until: int | None) -> None:
        nonlocal at
        while at is not None and (until is None or at < until):
            if prior is not None and prior["status"] == "ok":
                oldest = natural(prior["observed_ms"])
                require(oldest <= prior["available_ms"] and prior["valid_until_ms"] == oldest + fx.MAX_AGE_MS)
                if at <= prior["valid_until_ms"]:
                    require(0 <= amount(prior["worst_depeg_bps"]) <= fx.MAX_DEPEG_BP)
                    for leg in LEGS:
                        bid, ask, mid = (amount(prior[leg + x], positive=True) for x in ("_bid", "_ask", "_usd"))
                        require(bid <= ask and bid + ask == 2 * mid and (ask - bid) * 10000 <= mid * fx.MAX_SPREAD_BP)
                        require(max(abs(bid - 1), abs(ask - 1)) * 10000 <= fx.MAX_DEPEG_BP)
                    result[at] = prior
            at = next(times, None)

    for row in rows:
        now = natural(row["available_ms"])
        require(prior is None or now > prior["available_ms"], "overlap_fx")
        drain(now)
        prior = row
    drain(None)
    return result


class PublicTerms:
    """Last observed conditions for estimates. Settlement confirmation is separate."""

    def __init__(self, snapshots: Iterable[dict], asof: int) -> None:
        self.observed: list[int] = []
        self.estimates: list[dict] = []
        self.rates: dict[tuple[Market, int], tuple[int, Decimal]] = {}
        self.conflicts: set[tuple[Market, int]] = set()
        through = 0
        for snap in snapshots:
            view = rules.evaluate(snap)
            require(through * rules.NS <= snap["started_ns"], "overlap_rules")
            through = view["observations_through_ms"]
            est = view["public_estimates"]
            for sym in SLOTS.values():
                if f"arcus_status_{sym}" in view["issues"]:
                    est[sym]["arcus_tier0_bp"] = None
            self.observed.append(view["rule_inputs_available_ms"])
            # Long captures may repeat the same rule table thousands of times.
            self.estimates.append(self.estimates[-1] if self.estimates and self.estimates[-1] == est else est)
            for market in MARKETS:
                slot, leg = market
                arc = leg == "primary"
                label = ("arcus_" if arc else "xyz_") + SLOTS[slot]
                row = view["funding"][label]
                # Late publications may verify historical statements only as of the audit.
                if row is None or snap["sources"][label]["available_ms"] > asof:
                    continue
                point = (market, snap["slot_ms"])
                fact = (row["time"] // 1000 if arc else row["time"], amount(row["fundingRate"]))
                if point in self.rates and self.rates[point] != fact:
                    self.conflicts.add(point)
                self.rates[point] = fact
        for point in self.conflicts:
            self.rates.pop(point)

    def estimate(self, fill: Fill) -> Decimal | None:
        i = bisect_right(self.observed, fill.at) - 1
        # Local diagnostic freshness convention. No assertion of effective account tier.
        if i < 0 or fill.at - self.observed[i] > 300_000:
            return None
        key = "arcus_tier0_bp" if fill.leg == "primary" else "xyz_conditional_tier0_bp"
        fees = self.estimates[i][SLOTS[fill.slot]][key]
        if fees is None:
            return None
        return abs(fill.cash) * amount(fees["maker" if fill.maker else "taker"]) / 10000


class Statements:
    """Bind supplementary rows to one trace, arm, instrument and occurrence."""

    def __init__(self, data: dict, arm: str, asof: int, seen: set[str]) -> None:
        self.fees: dict[int, dict] = {}
        self.funding: dict[tuple[Market, int], dict] = {}
        self.marks: dict[tuple[Market, int], dict] = {}
        self.projection: dict[tuple[Market, int], dict] = {}
        require(set(data) == {"fees", "funding", "marks"})
        for kind, entries in data.items():
            require(isinstance(entries, list))
            for row in entries:
                require(row["arm"] == arm)
                market = row["slot"], row["leg"]
                require(market in MARKETS)
                if kind == "marks":
                    key = market, natural(row["close_ms"])
                    require(key not in self.marks, "duplicate_mark")
                    self.marks[key] = row
                    continue
                proof = row["receipt_sha256"]
                require(HEX64.fullmatch(proof) and proof not in seen, "duplicate_receipt")
                seen.add(proof)
                require(natural(row["posted_ms"]) <= natural(row["available_ms"]) <= asof, "statement_clock")
                require(row["currency"] == ("USDG" if market[1] == "primary" else "USDC"))
                if kind == "fees":
                    seq = natural(row["fill_index"], zero=True)
                    require(seq not in self.fees, "duplicate_fee")
                    self.fees[seq] = row
                else:
                    key = market, natural(row["slot_ms"])
                    require(key not in self.funding, "duplicate_settlement")
                    self.funding[key] = row

    def fee(self, seq: int, fill: Fill) -> Decimal | None:
        row = self.fees.pop(seq, None)
        if row is None:
            return None
        require(
            fill.market == (row["slot"], row["leg"])
            and fill.at == natural(row["execution_ms"]) <= row["posted_ms"]
            and row["maker"] is fill.maker
            and fill.qty == amount(row["signed_qty"])
            and fill.price == amount(row["price"]),
            "wrong_fill_binding",
        )
        return amount(row["fee_native"])  # positive charge or negative rebate

    def mark(self, market: Market, close: int) -> Decimal | None:
        row = self.marks.pop((market, close), self.projection.get((market, close)))
        if row is None:
            return None
        src, rx, available = (natural(row[x]) for x in ("source_ms", "receipt_ms", "available_ms"))
        bid, ask = (amount(row[x], positive=True) for x in ("bid", "ask"))
        require(src <= rx <= available and bid <= ask)
        rx_age, src_age = (250, 1250) if market[1] == "primary" else (500, 1500)
        at = close - 1
        if available > at or at - rx > rx_age or at - src > src_age:
            return None
        return (bid + ask) / 2


def _funding(
    start: int,
    cutoff: int,
    fills: list[Fill],
    terms: PublicTerms,
    stmt: Statements,
    gaps: Counter,
    counts: Counter,
) -> list[tuple[int, Market, Decimal | None]]:
    payments = []
    by_market: dict[Market, list[Fill]] = defaultdict(list)
    for fill in fills:
        by_market[fill.market].append(fill)
    for market in MARKETS:
        times, held = [], [ZERO]
        for f in by_market[market]:
            times.append(f.at)
            held.append(held[-1] + f.qty)
        for hour in range((start // HOUR) * HOUR, cutoff, HOUR):
            key = market, hour
            fact = terms.rates.get(key)
            if fact is None:
                # An unknown venue timestamp can change exposure in the first minute.
                limit = hour + (1 if market[1] == "primary" else 60_000)
                if limit <= start:
                    continue
                counts["missing_public_leg_hours"] += 1
                left = bisect_left(times, hour)
                if held[left] or left != bisect_left(times, limit):
                    gaps["missing_exposed_rate"] += 1
                    payments.append((max(start, hour), market, None))
                continue
            at, rate = fact
            if not start <= at < cutoff:
                continue
            i = bisect_left(times, at)
            if i < len(times) and times[i] == at:
                gaps["ambiguous_funding_time"] += 1
                payments.append((at, market, None))
                continue
            size = held[i]
            if not size:
                continue
            counts["exposed_leg_hours"] += 1
            row = stmt.funding.pop(key, None)
            if row is None:
                gaps["missing_settlement_posting"] += 1
                payments.append((at, market, None))
                continue
            price = amount(row["settlement_price"], positive=True)
            payment = amount(row["payment_native"])
            require(
                natural(row["settlement_ms"]) == at <= row["posted_ms"]
                and amount(row["rate"]) == rate
                and amount(row["signed_qty"]) == size
                and payment == -size * price * rate,
                "funding_mismatch",
            )
            if market[1] == "primary":
                # Arcus posts a market's pending accrual on the next size change.
                require(i < len(times) and row["posted_ms"] == times[i], "unbound_arcus_posting")
            payments.append((at, market, payment))
    return payments


class Totals:
    """Gross cash, signed fees, funding and inventory changes by UTC day and slot."""

    def __init__(self, start: int, closes: list[int], rates: dict[int, dict]) -> None:
        self.start = start
        self.closes = closes
        self.rates = rates
        self.components: dict[str, Decimal] = defaultdict(Decimal)
        self.stress: dict[str, Decimal] = defaultdict(Decimal)
        self.missing: set[str] = set()
        self.days = [{s: ZERO for s in SLOTS} for _ in closes]

    def add(self, what: str, market: Market, at: int, value: Decimal | None, day: int | None = None) -> None:
        if value is None or at not in self.rates:
            self.missing.add(what)
            return
        slot, leg = market
        signed = -value if what in ("fees", "estimate") else value
        r = self.rates[at]
        mid = value * amount(r[leg + "_usd"])
        if what == "inventory_change" and day is not None and day + 1 < len(self.days):
            # Mark today's position once, then subtract exactly the same USD
            # value from tomorrow. The FX stress uses only the terminal mark.
            self.days[day][slot] += mid
            self.days[day + 1][slot] -= mid
            return
        self.components[what] += mid
        self.stress[what] += value * amount(r[leg + ("_bid" if signed >= 0 else "_ask")])
        if what != "estimate":
            idx = bisect_right(self.closes, at) if day is None else day
            self.days[idx][slot] += -mid if what == "fees" else mid

    def results(self, trusted_path: bool) -> dict:
        names = ("gross_cash", "fees", "funding", "inventory_change")
        valid = trusted_path and not self.missing.intersection(names)
        days = []
        if valid:
            for start, by_slot in zip([self.start, *self.closes[:-1]], self.days, strict=True):
                days.append(dict(day_ms=start, net_usd=sum(by_slot.values()), by_slot=by_slot))
        out = {}
        for key, sums in (("mid", self.components), ("fx_stress", self.stress)):
            values = {n + "_usd": sums[n] if n not in self.missing and trusted_path else None for n in names}
            net = sums["gross_cash"] - sums["fees"] + sums["funding"] + sums["inventory_change"] if valid else None
            if valid and key == "mid":
                require(sum(d["net_usd"] for d in days) == net, "slot_conservation")
            out[key] = dict(
                **values,
                conditional_tier0_fee_usd=sums["estimate"] if "estimate" not in self.missing and trusted_path else None,
                net_usd=net,
            )
        out["daily_digest"] = digest({"days": days}) if valid else None
        return out


def _arm(
    info: tuple[list[Fill], Counter],
    start: int,
    cutoff: int,
    terms: PublicTerms,
    stmt: Statements,
    rates: dict[int, dict],
) -> dict:
    fills, counts = info
    gaps: Counter = Counter()
    for field in (
        "truncated_trace",
        "risk_stop",
        "unknown_orders",
        "ambiguous_order_boundary",
        "stopped",
        "after_cutoff",
    ):
        if counts[field]:
            gaps[field] += counts[field]
    if not fills:
        gaps["no_executions"] += 1
    usable = not gaps
    closes = boundaries(start, cutoff)
    totals = Totals(start, closes, rates)
    native: dict[str, Decimal] = defaultdict(Decimal)
    for seq, fill in enumerate(fills):
        native[fill.leg] += fill.cash
        if fill.unwind:
            native[fill.leg + "_unwind"] += fill.cash
        if fill.at not in rates:
            gaps["missing_fill_fx"] += 1
        fee = stmt.fee(seq, fill)
        if fee is None:
            gaps["missing_fee_statement"] += 1
        estimate = terms.estimate(fill)
        if estimate is None:
            counts["missing_public_fee_estimate"] += 1
        totals.add("gross_cash", fill.market, fill.at, fill.cash)
        totals.add("fees", fill.market, fill.at, fee)
        totals.add("estimate", fill.market, fill.at, estimate)
    payments = _funding(start, cutoff, fills, terms, stmt, gaps, counts)
    for at, market, payment in payments:
        if at not in rates:
            gaps["missing_settlement_fx"] += 1
        totals.add("funding", market, at, payment)
    held: dict[Market, Decimal] = defaultdict(Decimal)
    cursor = 0
    for day, close in enumerate(closes):
        while cursor < len(fills) and fills[cursor].at < close:
            fill = fills[cursor]
            held[fill.market] += fill.qty
            cursor += 1
        for market, size in held.items():
            if not size:
                continue
            counts["carried_leg_closes"] += int(close != cutoff)
            counts["terminal_open_legs"] += int(close == cutoff)
            mark = stmt.mark(market, close)
            if mark is None:
                gaps["missing_inventory_mark"] += 1
            if close - 1 not in rates:
                gaps["missing_mark_fx"] += 1
            totals.add("inventory_change", market, close - 1, mark * size if mark is not None else None, day)
    require(not (stmt.fees or stmt.funding or stmt.marks), "orphan_evidence")
    return {
        "counts": dict(counts),
        "gaps": dict(gaps),
        "observed_native_cash": {k: native[k] for leg in LEGS for k in (leg, leg + "_unwind")},
        "modeled_statements": totals.results(usable),
        "verified_net_usd": None,
        "paid_fees_usd": None,
        "posted_funding_usd": None,
    }


def _empty(fingerprint: str, cutoff: int) -> dict:
    return dict(
        schema="pair_basis_cost_supplement_v1",
        trace_digest=fingerprint,
        asof_ms=cutoff - 1,
        arms={name: dict(fees=[], funding=[], marks=[]) for name in "AB"},
    )


def _reconcile(
    trace: dict,
    fx_rows: Iterable[dict] = (),
    snapshots: Iterable[dict] = (),
    supplement: dict | None = None,
    *,
    projected: dict | None = None,
) -> dict:
    """Consume verified iter_fx output and snapshots from pair_basis_public_fees.read.

    Supplementary receipts are arithmetic checks only. Even complete synthetic
    statements cannot authorize an order or establish independently verified PnL.
    """
    start, cutoff = natural(trace["start_ms"]), natural(trace["cutoff_ms"])
    require(start < cutoff and cutoff - start <= 280 * DAY)
    require(trace["scorable"] is False and trace["live_authorized"] is False)
    require(trace["queue"] in ("visible", "zero", "visible_ahead", "zero_ahead"))
    fingerprint = digest(trace)
    if supplement is None:
        supplement = _empty(fingerprint, cutoff)
    require(supplement["schema"] == "pair_basis_cost_supplement_v1" and supplement["trace_digest"] == fingerprint)
    require(set(supplement["arms"]) == {"A", "B"})
    asof = natural(supplement["asof_ms"])
    require(asof >= cutoff - 1)
    with localcontext() as ctx:
        ctx.prec = 500
        terms = PublicTerms(snapshots, asof)
        paths = {name: parse_arm(trace[name], name, start, cutoff) for name in "AB"}
        needed = {f.at for fills, _ in paths.values() for f in fills}
        needed.update(at for at, _ in terms.rates.values() if start <= at < cutoff)
        needed.update(t - 1 for t in boundaries(start, cutoff))
        needed.update(min(cutoff - 1, trace[name]["end_ms"]) for name in "AB" if trace[name]["stop"] is not None)
        quotes = _quotes(fx_rows, needed)
        seen: set[str] = set()
        arms = {}
        for name in "AB":
            stmt = Statements(supplement["arms"][name], name, asof, seen)
            if projected is not None:
                require(not stmt.marks, "ambiguous_mark_source")
                stmt.projection = projected
            observed_end = min(cutoff, trace[name]["end_ms"] + 1) if trace[name]["stop"] is not None else cutoff
            arms[name] = _arm(paths[name], start, observed_end, terms, stmt, quotes)
        return dict(
            schema=SCHEMA,
            status="STOP_RISK" if any(arm["counts"]["risk_stop"] for arm in arms.values()) else "INCOMPLETE_EVIDENCE",
            trace_digest=fingerprint,
            supplement_digest=digest(supplement),
            queue=trace["queue"],
            segments=len(boundaries(start, cutoff)),
            published_rates=len(terms.rates),
            conflicting_rates=len(terms.conflicts),
            arms=arms,
            verified_net_delta_usd=None,
            independently_verified=False,
            scorable=False,
            live_authorized=False,
        )


def _read(path: Path) -> dict:
    require(path.is_file() and not path.is_symlink())
    raw = path.read_bytes()
    obj = rules.parse(raw)
    require(isinstance(obj, dict))
    return obj


def reconcile(
    trace: dict, fx_rows: Iterable[dict] = (), snapshots: Iterable[dict] = (), supplement: dict | None = None
) -> dict:
    """In-memory input for offline non-probe paths. Probes must provide the complete projection."""
    require(trace.get("source") != "probe" and trace.get("projection_sha256") is None, "projection_required")
    return _reconcile(trace, fx_rows, snapshots, supplement)


def projected_reconciliation(trace: dict, directory: Path, supplement: dict | None = None) -> dict:
    doc, fees = projection.verify_files(directory, trace["projection_sha256"])
    require(0 < natural(trace["cutoff_ms"]) - natural(trace["start_ms"]) <= DAY)
    marks = projection.marks(directory, doc, trace)
    report = _reconcile(
        trace, projection.checked_fx(directory, doc), (rules.read(path) for path in fees), supplement, projected=marks
    )
    require(doc == projection.verify_files(directory, trace["projection_sha256"])[0], "changed_projection")
    report.update(projection_sha256=trace["projection_sha256"], projected_mark_rows=len(marks))
    return report


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trace", type=Path, required=True)
    parser.add_argument("--fx", type=Path, action="append", default=[])
    parser.add_argument("--fees", type=Path, action="append", default=[])
    parser.add_argument("--supplement", type=Path)
    parser.add_argument("--projection", type=Path)
    args = parser.parse_args()
    try:
        trace = _read(args.trace)
        fx_rows = chain.from_iterable(fx.iter_fx(directory) for directory in args.fx)
        snapshots = (rules.read(p) for p in args.fees)
        supplement = _read(args.supplement) if args.supplement else None
        if args.projection:
            require(not args.fx and not args.fees, "ambiguous_inputs")
            report = projected_reconciliation(trace, args.projection, supplement)
        else:
            report = reconcile(trace, fx_rows, snapshots, supplement)
        print(canonical(report))
        return 0
    except (*rules.BAD, OSError):
        print('{"status":"invalid_evidence","scorable":false,"live_authorized":false}')
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
