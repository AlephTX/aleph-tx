"""Offline WP2 cash reconciliation. Consumes pre-audited, hash-pinned evidence only.

No orders, forecast inputs, fill synthesis or writes to the decision ledger. All
cash values are per leg in USDC. No FX assumptions or reuse of booked cash.
"""

import hashlib
import json
import re
from collections import Counter
from decimal import Decimal, DecimalException, Inexact, localcontext
from pathlib import Path
from typing import Any

from evidence_decimal import format_decimal, parse_decimal
from research_windows import TEN_HOURS_MS

HOUR = 3_600_000
DRAIN = 60_000
LAG_LIMIT = 300_000
SHA = re.compile(r"[0-9a-f]{64}")


def require(ok: bool, reason: str) -> None:
    if not ok:
        raise ValueError(reason)


def read_pinned(path: Path, digest: str) -> dict:
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == digest, "projection digest mismatch")
    return json.loads(data)


def ms(value: int) -> int:
    require(type(value) is int and value > 0, "invalid timestamp")
    return value


def amount(raw: str) -> Decimal:
    require(
        isinstance(raw, str)
        and len(raw) <= 64
        and re.fullmatch(r"-?[0-9]+(?:[.][0-9]+)?(?:[eE][+-]?[0-9]{1,2})?", raw) is not None,
        "expected decimal string",
    )
    x = parse_decimal(raw, "cash or base")
    require(x.is_zero() or -30 <= x.adjusted() <= 30, "unsupported decimal range")
    return x


def health(points) -> dict[str, int]:
    """Classify observation points. Silence requires actual heartbeats and valid L2."""
    out: Counter[str] = Counter()
    for p in points:
        out["points"] += 1
        age = p.get("stats_age_ms")
        if p.get("disconnected") is True:
            status = "disconnect"
        elif p.get("clock_refresh") is True:
            status = "planned_reset"
        elif p.get("l2_continuous") is False:
            status = "l2_gap"
        elif (
            p.get("heartbeat_ok") is not True
            or p.get("l2_continuous") is not True
            or p.get("disconnected") is not False
            or p.get("clock_refresh") is not False
            or type(age) is not int
            or age < 0
        ):
            status = "unknown"
        elif age > 7000:
            status = "stats_silent_with_transport"
        else:
            status = "fresh"
        out[status] += 1
        out["clock_or_transport_blocked"] += status != "fresh"
        out["age_over_8s"] += type(age) is int and age > 8000
    return dict(out)


def observations(rows, primary: str, core: str, slots: range, pins: dict) -> dict:
    """The upstream read-only native auditor binds response content and market to each batch."""
    symbol = primary.split(":")[1]
    seen: set[str] = set()
    result = {}
    for w in rows:
        m = w["market"]
        if m not in (primary, core):
            continue
        t = ms(w["at_ms"])
        if t not in slots:
            continue
        require(
            set(w)
            == {
                "venue",
                "market",
                "symbol",
                "at_ms",
                "exchange_time_ms",
                "available_at_ms",
                "long_cash_low_per_base",
                "long_cash_high_per_base",
                "batch_sha256",
                "receipt_sha256",
            },
            "unreviewed evidence fields",
        )
        venue = "lighter" if m == core else "hyperliquid"
        name = venue + "-" + m.replace(":", "-") + ".json"
        digest = w["receipt_sha256"]
        require(w["venue"] == venue and w["symbol"] == symbol, "wrong venue or instrument")
        require(SHA.fullmatch(w["batch_sha256"]) is not None and pins.get(name) == w["batch_sha256"], "wrong batch")
        require(
            SHA.fullmatch(digest) is not None and digest not in seen and (m, t) not in result,
            "ambiguous or reused receipt",
        )
        seen.add(digest)
        a = ms(w["available_at_ms"])
        require(t <= ms(w["exchange_time_ms"]) <= a <= t + 600000, "invalid publication time")
        lo, hi = amount(w["long_cash_low_per_base"]), amount(w["long_cash_high_per_base"])
        require(lo <= hi, "inverted cash interval")
        result[m, t] = (a, lo, hi, digest)
    return result


def reconcile(replay: dict, audited: list, pins: dict, *, as_of_ms: int, lag_ms: int) -> dict:
    """Reprice all obligations once from signed pre-action base. Never add this to a funded PnL."""
    start, end = ms(replay["eval_start_ms"]), ms(replay["eval_end_ms"])
    drain = ms(replay["drain_end_ms"])
    require(
        end - start == TEN_HOURS_MS
        and drain - end == DRAIN
        and ms(as_of_ms) >= drain
        and type(lag_ms) is int
        and 0 < lag_ms <= LAG_LIMIT,
        "wrong window or reconciliation horizon",
    )
    r = replay["report"]
    attr = r.get("funding_attribution")
    require(
        attr is None or (isinstance(attr, dict) and attr.get("cash_includes_realized_funding") is False),
        "replay cash must exclude funding",
    )
    require(
        r["terminal_drain_verified"] is True
        and r["eval_ticks"] == 144001
        and r["max_eval_gap_ms"] == 250
        and all(type(r[k]) in (float, int) and r[k] == 0 for k in ("terminal_inv_primary", "terminal_inv_hedge")),
        "unverified terminal state",
    )
    require(type(replay["held_without_funding_clock"]) is bool, "unknown clock state")
    primary, core = replay["markets"]
    require(
        re.fullmatch(r"(xyz|io):[A-Z0-9]+", primary) is not None and re.fullmatch(r"[1-9][0-9]*", core) is not None,
        "invalid market key",
    )
    require(replay["settlement"] == ["USDC", "USDC"], "unsupported currencies")
    slots = range(start - start % HOUR + HOUR, drain + 1, HOUR)
    require([primary, int(core), primary.split(":")[1]] in pins["roster"], "unregistered pair")
    book = observations(audited, primary, core, slots, pins["pins"])
    positions = replay["slots"]
    require(all(set(row) == {"at_ms", "signed_base"} for row in positions), "unrecognized inventory schema")
    require([ms(p["at_ms"]) for p in positions] == list(slots), "missing, reordered or repeated inventory")
    categories = {
        k: [] for k in ("flat_slots", "in_window_witnessed_slots", "post_drain_reconciled_slots", "unverified_slots")
    }
    legs = []
    total = [Decimal(0), Decimal(0)]
    with localcontext() as context:
        context.prec = 160
        context.traps[Inexact] = True
        for p in positions:
            t = p["at_ms"]
            require(type(p["signed_base"]) is list and len(p["signed_base"]) == 2, "invalid inventory")
            missing = held = late = False
            for market, raw in zip((primary, core), p["signed_base"], strict=True):
                q = amount(raw)
                if not q:
                    continue
                held = True
                proof = book.get((market, t))
                row: dict[str, str | int | None] = dict(
                    market=market,
                    at_ms=t,
                    signed_base=raw,
                    cash_low=None,
                    cash_high=None,
                    available_at_ms=None,
                    receipt_sha256=None,
                )
                if proof is None or proof[0] > as_of_ms or proof[0] > t + lag_ms:
                    missing = True
                else:
                    a, low, high, ident = proof
                    late |= a > drain
                    lower, upper = sorted([q * low, q * high])
                    total[0] += lower
                    total[1] += upper
                    row.update(
                        cash_low=format_decimal(lower),
                        cash_high=format_decimal(upper),
                        available_at_ms=a,
                        receipt_sha256=ident,
                    )
                legs.append(row)
            key = (
                "unverified_slots"
                if missing
                else "flat_slots"
                if not held
                else "post_drain_reconciled_slots"
                if late
                else "in_window_witnessed_slots"
            )
            categories[key].append(t)
    clock_ok = replay["held_without_funding_clock"] is False
    cash_ok = not categories["unverified_slots"]
    out: dict[str, Any] = dict(
        **categories,
        obligations=legs,
        cash_complete=cash_ok,
        clock_complete=clock_ok,
        evidence_complete=cash_ok and clock_ok,
        funding_usdc_bounds=list(map(format_decimal, total)) if cash_ok else None,
    )
    if "cycle_ledger" in r and r["cycle_ledger"] is not None:
        cycle = _reconcile_cycles(r["cycle_ledger"], legs, cash_ok)
        cycle_complete = cycle["status"] == "reconciled"
        out["cycle_reconciliation"] = cycle
        out["cycle_evidence_complete"] = cycle_complete
        out["evidence_complete"] = cash_ok and clock_ok and cycle_complete
    return out


def _reconcile_cycles(cycle_ledger: dict[str, Any], obligations: list[dict[str, Any]], cash_ok: bool) -> dict[str, Any]:
    status = cycle_ledger.get("status")
    cycles = cycle_ledger.get("cycles")
    if not isinstance(cycles, list):
        raise ValueError("invalid cycle_ledger.cycles")
    unreconciled = dict(status="unreconciled", cycles=[], max_cycle_drawdown_usdc_bounds=None)
    if not cash_ok or status not in ("reconciled", "reconciled_ex_funding"):
        return unreconciled
    per_cycle: list[dict[str, Any]] = []
    previous_close_ms = 0
    with localcontext() as context:
        context.prec = 160
        context.traps[Inexact] = True
        for index, row in enumerate(cycles):
            if not isinstance(row, dict):
                return unreconciled
            open_ms = row.get("open_ms")
            close_ms = row.get("close_ms")
            cycle_index = row.get("cycle_index")
            first_fill = row.get("first_fill_venue_ms")
            opening_count = row.get("opening_count")
            entries_filled = row.get("entries_filled")
            raw_pnl = row.get("realized_pnl_usd")
            raw_fee = row.get("fees_usd")
            if (
                type(cycle_index) is not int
                or cycle_index != index
                or type(open_ms) is not int
                or type(close_ms) is not int
                or not 0 < open_ms <= close_ms
                or previous_close_ms > open_ms
                or type(first_fill) is not int
                or not 0 < first_fill <= close_ms
                or type(opening_count) is not int
                or opening_count < 0
                or type(entries_filled) is not int
                or entries_filled < 0
                or not isinstance(raw_pnl, (int, float, str))
                or isinstance(raw_pnl, bool)
                or not isinstance(raw_fee, (int, float, str))
                or isinstance(raw_fee, bool)
            ):
                return unreconciled
            previous_close_ms = close_ms
            try:
                pnl = parse_decimal(str(raw_pnl), "cycle realized_pnl_usd")
                fee = parse_decimal(str(raw_fee), "cycle fees_usd")
                trade_net = pnl - fee
            except (ValueError, DecimalException):
                return unreconciled
            per_cycle.append(
                dict(
                    cycle_index=cycle_index,
                    open_ms=open_ms,
                    first_fill_venue_ms=first_fill,
                    close_ms=close_ms,
                    opening_count=opening_count,
                    entries_filled=entries_filled,
                    trade_net=trade_net,
                    funding_low=Decimal(0),
                    funding_high=Decimal(0),
                )
            )
        for ob in obligations:
            t = ms(ob["at_ms"])
            lo = amount(ob["cash_low"])
            hi = amount(ob["cash_high"])
            matches = [c for c in per_cycle if c["first_fill_venue_ms"] < t <= c["close_ms"]]
            require(len(matches) == 1, f"funding obligation at {t} did not map to a unique flat-to-flat cycle")
            try:
                matches[0]["funding_low"] += lo
                matches[0]["funding_high"] += hi
            except DecimalException:
                return unreconciled
        cum_low = peak_low = dd_low = Decimal(0)
        cum_high = peak_high = dd_high = Decimal(0)
        out_rows = []
        try:
            for c in per_cycle:
                net_lo = c["trade_net"] + c["funding_low"]
                net_hi = c["trade_net"] + c["funding_high"]
                cum_low += net_lo
                peak_low = max(peak_low, cum_low)
                dd_low = max(dd_low, peak_low - cum_low)
                cum_high += net_hi
                peak_high = max(peak_high, cum_high)
                dd_high = max(dd_high, peak_high - cum_high)
                out_rows.append(
                    dict(
                        cycle_index=c["cycle_index"],
                        open_ms=c["open_ms"],
                        first_fill_venue_ms=c["first_fill_venue_ms"],
                        close_ms=c["close_ms"],
                        opening_count=c["opening_count"],
                        entries_filled=c["entries_filled"],
                        trade_net_usdc=format_decimal(c["trade_net"]),
                        funding_usdc_bounds=[format_decimal(c["funding_low"]), format_decimal(c["funding_high"])],
                        net_usdc_bounds=[format_decimal(net_lo), format_decimal(net_hi)],
                    )
                )
            dd_bounds = [format_decimal(min(dd_low, dd_high)), format_decimal(max(dd_low, dd_high))]
        except DecimalException:
            return unreconciled
    return dict(
        status="reconciled",
        cycles=out_rows,
        max_cycle_drawdown_usdc_bounds=dd_bounds,
    )


def main() -> None:
    import argparse

    p = argparse.ArgumentParser(description=__doc__)
    for key in ("replay", "audit", "pins"):
        p.add_argument("--" + key, required=True, type=Path)
        p.add_argument("--" + key + "-sha256", required=True)
    p.add_argument("--as-of-ms", type=int, required=True)
    p.add_argument("--lag-ms", type=int, required=True)
    a = p.parse_args()
    result = reconcile(
        read_pinned(a.replay, a.replay_sha256),
        read_pinned(a.audit, a.audit_sha256)["observations"],
        read_pinned(a.pins, a.pins_sha256),
        as_of_ms=a.as_of_ms,
        lag_ms=a.lag_ms,
    )
    print(json.dumps(result, sort_keys=True, allow_nan=False))
    if not result["evidence_complete"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
