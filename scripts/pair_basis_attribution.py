"""Read one offline portfolio bundle from stdin and emit only aggregate attribution.

Use a single isolated capture, never a running journal. No directory, DB, venue or
secret access. See test_pair_basis_attribution.py for an executable input example.
Decimal fields are strings. Missing valuations remain unknown. The optional ledger
is an independently matched export in the reporting currency, not inferred from
the resulting equity difference. Reconciliation is only as good as that export.
"""

from __future__ import annotations

import re
from collections import Counter
from dataclasses import dataclass, field
from datetime import datetime, timezone
from decimal import Decimal, localcontext

if __package__:
    from .pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin
    from .pair_basis_journal import LEGS, ZERO, Intent, associate, read_journal, verify_routes
else:
    from pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin
    from pair_basis_journal import LEGS, ZERO, Intent, associate, read_journal, verify_routes

BPS = Decimal(10_000)


def _index(rows: list[dict], key: str) -> dict[str, dict]:
    out = {}
    for row in rows:
        k = label(row[key])
        require(k not in out or out[k] == row, "conflicting_statement")
        out[k] = row
    return out


def _count_intent(o: Intent, counts: Counter) -> None:
    counts["intents"] += 1
    if o.terminal is not None:
        counts["terminal" if o.terminal["event"] == "intent_terminal" else "local_cancel"] += 1
    else:
        counts["unresolved"] += 1
    if o.purpose == "p" and not (o.terminal and o.terminal["event"] == "intent_cancelled_locally"):
        counts["passive_attempts"] += 1
        if o.terminal:
            counts["passive_fills" if o.filled else "passive_zero_fills"] += 1


def _inventory(
    slot: dict,
    orders: list[Intent],
    gaps: set[str],
    *,
    primary_count: int | None = None,
) -> dict[str, Decimal]:
    inv = {leg: amount(slot[leg]["opening_qty"]) for leg in LEGS}
    split = len(orders) if primary_count is None else primary_count
    primary_end: dict[str, Decimal] | None = None
    for idx, order in enumerate(orders):
        if idx == split:
            primary_end = dict(inv)
        leg, change = order.leg, order.side * order.filled
        if order.terminal is None:
            gaps.add("unresolved_intent")
        if order.reduce_only and change and (inv[leg] * change >= 0 or abs(change) > abs(inv[leg])):
            gaps.add("external_position_change")
        inv[leg] += change
        order.inventory = (inv["primary"], inv["hedge"])
    if primary_end is None:
        primary_end = dict(inv)
    for leg in LEGS:
        if slot[leg].get("ending_qty") is None:
            gaps.add("unverified_inventory")
        elif inv[leg] != amount(slot[leg]["ending_qty"]):
            gaps.add("inventory_mismatch")
    if any(primary_end.values()) and any(r["event"] == "clean_shutdown" for r in slot["journal"]):
        gaps.add("inventory_mismatch")
    if "flatten_journal" in slot and any(inv.values()) and any(
        r["event"] == "clean_shutdown" for r in slot["flatten_journal"]
    ):
        gaps.add("inventory_mismatch")
    return inv


def _valuation(leg: dict, prefix: str, qty: Decimal, timestamp: int, gaps: set[str]) -> Decimal | None:
    if not qty:
        return ZERO
    value = leg.get(prefix + "_mark_usd")
    if value is None or leg.get(prefix + "_mark_ms") != timestamp:
        gaps.add("missing_synchronous_mark")
        return None
    return qty * amount(value, positive=True) * amount(leg["multiplier"], positive=True)


@dataclass
class Totals:
    counts: Counter = field(default_factory=Counter)
    gaps: set[str] = field(default_factory=set)
    cash: Decimal = ZERO
    fees: Decimal = ZERO
    funding: Decimal = ZERO
    opening: Decimal = ZERO
    ending: Decimal = ZERO
    open_notional: Decimal = ZERO
    closed_fee: Decimal = ZERO
    closed_cash: Decimal = ZERO
    closed_basis: Decimal = ZERO
    closed_ok: bool = True
    cash_ok: bool = True
    fee_ok: bool = True
    mark_ok: bool = True
    funding_ok: bool = True
    priced_notional: Decimal = ZERO
    verified_notional: Decimal = ZERO
    covered_ms: int = 0
    exposure_ms: int = 0


def _order_value(
    order: Intent,
    leg: dict,
    statement: dict | None,
    total: Totals,
    cutoff: int,
) -> tuple[Decimal, Decimal, bool]:
    """Return signed dollars, fee expense and whether both amounts are computable."""
    if statement is not None:
        require(order.terminal is not None and amount(statement["filled_qty"]) == order.filled, "statement_quantity")
        require(statement["side"] == order.pending["side"], "statement_side")
        if statement.get("avg_price") is not None:
            px = amount(statement["avg_price"], positive=True)
            require(order.price in (None, px), "statement_price")
            if order.price is None:
                order.price, order.source = px, "statement"
    fee = amount(statement["fee_usd"]) if statement is not None and statement.get("fee_usd") is not None else None
    if not order.filled:
        return ZERO, fee if fee is not None else ZERO, order.terminal is not None
    total.counts["filled_legs"] += 1
    total.counts[order.source + "_prices"] += 1
    if order.price is None:
        total.gaps.add("missing_price")
    else:
        limit = amount(order.pending["price"], positive=True)
        require((order.price - limit) * order.side <= ZERO, "fill_outside_limit")
    fx = None
    if leg["quote"] == "USD":
        fx = Decimal(1)
    elif statement is not None and statement.get("fx") is not None:
        execution = natural(statement["fill_ms"])
        observed = natural(statement["fx_observed_ms"])
        if order.pending["journal_ns"] // 1_000_000 <= execution <= cutoff and observed <= execution <= natural(
            statement["fx_valid_until_ms"]
        ):
            fx = amount(statement["fx"], positive=True)
    if fx is None:
        total.gaps.add("missing_fx")
    notional = None
    if order.price is not None and fx is not None:
        notional = order.filled * order.price * amount(leg["multiplier"], positive=True) * fx
        total.priced_notional += notional
    else:
        total.cash_ok = False
    if fee is None:
        rate = leg.get("maker_fee_bp" if order.purpose == "p" else "taker_fee_bp")
        if rate is not None and notional is not None:
            fee = notional * amount(rate) / BPS
            total.counts["estimated_fees"] += 1
            total.gaps.add("estimated_fee")
        else:
            total.gaps.add("missing_fee")
            total.fee_ok = False
    else:
        total.counts["statement_fees"] += 1
        if statement is not None and statement.get("avg_price") is not None and notional is not None:
            total.verified_notional += notional
            total.counts["statement_fills"] += 1
    cash = -order.side * notional if notional is not None else ZERO
    return cash, fee if fee is not None else ZERO, notional is not None and fee is not None


def _account_slot(slot: dict, bundle: dict, total: Totals) -> None:
    start, end = bundle["start_ms"], bundle["cutoff_ms"]
    counts, gaps = total.counts, total.gaps
    for leg in LEGS:
        spec = slot[leg]
        require(spec["contract"] == "linear", "unsupported_contract")
        label(spec["quote"])
        amount(spec["multiplier"], positive=True)
    args = (slot, bundle["portfolio_id"], start, end, counts, gaps)
    orders = read_journal(*args)
    primary_count = len(orders)
    if "flatten_journal" in slot:
        emergency = read_journal(*args, emergency=True)
        last_primary_ns = max(
            natural(r["journal_ns"]) for r in slot["journal"] if r["event"] != "recovery_reconciled"
        )
        first_flatten_ns = min(natural(r["journal_ns"]) for r in slot["flatten_journal"])
        require(first_flatten_ns >= last_primary_ns)
        orders.extend(emergency)
    inv = _inventory(slot, orders, gaps, primary_count=primary_count)
    associate(orders, slot, counts, gaps)
    verify_routes(orders, slot, counts, gaps, start, end)
    statements = _index(slot.get("settlements", []), "client_id")
    for leg in LEGS:
        spec = slot[leg]
        opening = _valuation(spec, "opening", amount(spec["opening_qty"]), start, gaps)
        ending = _valuation(spec, "ending", inv[leg], end, gaps)
        if opening is None or ending is None:
            total.mark_ok = False
        else:
            total.opening += opening
            total.ending += ending
            total.open_notional += abs(ending)
    if any(inv.values()):
        counts["open_slots"] += 1

    carried = any(amount(slot[leg]["opening_qty"]) for leg in LEGS)
    began = start if carried else None
    episode_cash = episode_fees = basis = ZERO
    known, verified = True, True
    last_ms = start
    for o in orders:
        _count_intent(o, counts)
        if o.purpose in "sfu":
            counts[{"s": "shutdown", "f": "manual", "u": "unwind"}[o.purpose] + "_orders"] += 1
        statement = statements.pop(o.pending["client_id"], None)
        cash, fees, ok = _order_value(o, slot[o.leg], statement, total, end)
        total.cash += cash
        total.fees += fees
        if not o.filled:
            continue
        # The ordered journal clock measures capture intervals, not matching-engine latency.
        ts = o.pending["journal_ns"] // 1_000_000
        require(ts >= last_ms, "nonmonotone_capture")
        last_ms = ts
        if began is None:
            began = ts
        episode_cash += cash
        episode_fees += fees
        known &= ok
        verified &= bool(statement and statement.get("avg_price") and statement.get("fee_usd") is not None and ok)
        if o.leg == "hedge" and not o.reduce_only:
            basis += abs(cash)
        if o.inventory == (ZERO, ZERO):
            total.exposure_ms += ts - began
            total.covered_ms += (ts - began) if verified else 0
            if carried:
                counts["carried_closed"] += 1
            elif basis and known:
                counts["closed_segments"] += 1
                total.closed_cash += episode_cash
                total.closed_fee += episode_fees
                total.closed_basis += basis
            else:
                counts["closed_without_basis_or_cost"] += 1
                total.closed_ok = False
            began, carried = None, False
            episode_cash = episode_fees = basis = ZERO
            known, verified = True, True
    require(not statements, "foreign_statement")
    if began is not None:
        total.exposure_ms += end - began
        total.covered_ms += (end - began) if verified else 0
    if slot.get("funding_usd") is None or slot.get("funding_covered_through_ms") != end:
        total.gaps.add("missing_funding_coverage")
        total.funding_ok = False
    else:
        total.funding += amount(slot["funding_usd"])


def _equity(bundle: dict, total: Totals) -> tuple[Decimal | None, Decimal | None, Decimal | None]:
    account = bundle.get("account")
    if not account or account.get("start_ms") != bundle["start_ms"] or account.get("cutoff_ms") != bundle["cutoff_ms"]:
        total.gaps.add("missing_equity_window")
        return None, None, None
    initial = amount(account["opening_equity_usd"], positive=True)
    if account.get("external_flow_usd") is None or account.get("other_adjustment_usd") is None:
        total.gaps.add("missing_external_flows")
        return initial, None, None
    change = amount(account["ending_equity_usd"]) - initial - amount(account["external_flow_usd"])
    return initial, change, amount(account["other_adjustment_usd"])


def _bp(numerator: Decimal, denominator: Decimal | None) -> Decimal | None:
    return numerator * BPS / denominator if denominator else None


def _report(bundle: dict, total: Totals) -> dict:
    gaps, counts = total.gaps, total.counts
    if not counts["intents"]:
        gaps.add("empty_orders")
    if counts["statement_fills"] != counts["filled_legs"]:
        gaps.add("incomplete_statement_fills")
    holes = counts["unused_sequence_numbers"] or counts["unlogged_reductions"]
    if holes and bundle.get("sequence_gaps_verified") is not True:
        gaps.add("unverified_sequence_gap")
    initial, change, adjustment = _equity(bundle, total)
    if not bundle.get("account") or bundle["account"].get("native_ledger_verified") is not True:
        gaps.add("native_ledger_unverified")
    # Never ascribe an apparently flat inventory to an incomplete order stream.
    unresolved = bool(
        gaps
        & {
            "unresolved_intent",
            "inventory_mismatch",
            "external_position_change",
            "recovery_requires_separate_evidence",
            "unverified_sequence_gap",
            "empty_orders",
        }
    )
    if unresolved:
        total.cash_ok = total.fee_ok = total.mark_ok = total.closed_ok = False
    if gaps & {"inconsistent_cycle", "ambiguous_cycle", "missing_cycle"}:
        total.closed_ok = False
    cash = total.cash if total.cash_ok else None
    fees = total.fees if total.fee_ok else None
    marks = total.ending - total.opening if total.mark_ok else None
    funding = total.funding if total.funding_ok else None
    pnl = residual = None
    if cash is not None and fees is not None and marks is not None and funding is not None:
        pnl = cash + marks - fees + funding
        if change is not None and adjustment is not None:
            residual = change - pnl - adjustment
            if residual != 0:
                gaps.add("unexplained_difference")
    if not gaps and residual == ZERO:
        status = "reconciled"
    elif (total.closed_ok and total.closed_basis) or pnl is not None:
        status = "estimated"
    else:
        status = "counts_only"
    return {
        "schema": "pair_basis_attribution_v1",
        "status": status,
        "input_digest": digest(bundle),
        "cutoff_utc": datetime.fromtimestamp(bundle["cutoff_ms"] / 1000, timezone.utc).isoformat(),
        "counts": {
            key: counts[key]
            for key in sorted(
                counts.keys()
                | {
                    "intents",
                    "terminal",
                    "unresolved",
                    "filled_legs",
                    "entry_steps",
                    "exit_steps",
                    "paired_steps",
                    "closed_segments",
                    "open_slots",
                    "passive_attempts",
                    "passive_fills",
                    "direct_prices",
                    "cycle_prices",
                    "statement_prices",
                    "unknown_prices",
                }
            )
            if not unresolved or key not in ("closed_segments", "open_slots", "carried_closed")
        },
        "coverage": {
            "known_order_count": counts["terminal"] + counts["local_cancel"],
            "statement_fills": counts["statement_fills"],
            "priced_notional_usd": total.priced_notional,
            "statement_notional_usd": total.verified_notional,
            "capture_exposure_ms": total.exposure_ms if not unresolved else None,
            "statement_covered_ms": total.covered_ms if not unresolved else None,
        },
        "cash_bridge": {
            "trade_cash_usd": cash,
            "inventory_change_usd": marks,
            "net_fee_expense_usd": fees,
            "funding_usd": funding,
            "model_net_usd": pnl,
            "account_net_usd": change,
            "other_adjustment_usd": adjustment,
            "unexplained_usd": residual,
            "contribution_bp": _bp(pnl, initial) if pnl is not None else None,
            "closed_prefunding_bp": _bp(total.closed_cash - total.closed_fee, total.closed_basis)
            if total.closed_ok
            else None,
        },
        "open_risk": {"gross_marked_notional_usd": total.open_notional if total.mark_ok else None},
        "unknown_reasons": sorted(gaps),
    }


def attribute_portfolio(bundle: dict) -> dict:
    """One complete epoch per registered slot, with optional emergency epoch after the primary."""
    require(bundle["schema"] == "pair_basis_capture_v1")
    portfolio = label(bundle["portfolio_id"])
    start = natural(bundle["start_ms"])
    require(natural(bundle["cutoff_ms"]) >= start)
    require(bundle["session_id"] == f"pair-basis-{portfolio}-{start}")
    require(HEX64.fullmatch(bundle["config_digest"]) and re.fullmatch(r"[0-9a-f]{40}", bundle["code_sha"]))
    require(natural(bundle["slot_count"]) == len(bundle["slots"]))
    slots = _index(bundle["slots"], "pair_id")
    require(len(slots) == len(bundle["slots"]), "duplicate_slot")
    with localcontext() as ctx:
        ctx.prec = 160
        total = Totals()
        for slot in slots.values():
            _account_slot(slot, bundle, total)
        return _report(bundle, total)


if __name__ == "__main__":
    raise SystemExit(run_stdin(attribute_portfolio))
