"""Check one flat-start Pair Basis epoch in the venue's own unit. Pure in-memory audit.

The source produces a quote-currency statement per (effective account, venue).
A balanced statement does not establish USD PnL, flatness, or permission to trade.
"""

from __future__ import annotations

import hashlib
from collections import Counter, defaultdict
from decimal import Decimal, localcontext

if __package__:
    from .pair_basis_attribution import _count_intent, _inventory
    from .pair_basis_evidence import amount, label, natural, require, run_stdin
    from .pair_basis_journal import LEGS, ZERO, Intent, associate, read_journal, verify_routes
else:
    from pair_basis_attribution import _count_intent, _inventory
    from pair_basis_evidence import amount, label, natural, require, run_stdin
    from pair_basis_journal import LEGS, ZERO, Intent, associate, read_journal, verify_routes


def _key(row: dict) -> tuple[str, str]:
    return label(row["scope"]), label(row["venue"])


def _orders(bundle: dict, counts: Counter, gaps: set[str]) -> dict:
    slots = bundle["slots"]
    require(isinstance(slots, list) and natural(bundle["slot_count"]) == len(slots))
    require(len({s["pair_id"] for s in slots}) == len(slots), "duplicate_slot")
    books: dict = defaultdict(dict)
    for slot in slots:
        require("flatten_journal" not in slot, "separate_recovery_epoch")
        orders = read_journal(slot, bundle["portfolio_id"], bundle["start_ms"], bundle["cutoff_ms"], counts, gaps)
        inv = _inventory(slot, orders, gaps)
        associate(orders, slot, counts, gaps)
        verify_routes(orders, slot, counts, gaps, bundle["start_ms"], bundle["cutoff_ms"])
        for leg in LEGS:
            spec = slot[leg]
            require(amount(spec["opening_qty"]) == ZERO and spec["contract"] == "linear")
            require(amount(spec["multiplier"]) == 1, "unsupported_multiplier")
            market = label(spec["market"])
            book = books[_key(spec)]
            require(market not in book, "shared_market")
            book[market] = (spec, inv[leg], [o for o in orders if o.leg == leg and o.filled])
        for order in orders:
            _count_intent(order, counts)
        counts["open_slots"] += any(inv.values())
    holes = counts["unused_sequence_numbers"] or counts["unlogged_reductions"]
    if holes and bundle.get("sequence_gaps_verified") is not True:
        gaps.add("unverified_sequence_gap")
    return books


def _rows(a: dict, name: str) -> list[dict]:
    rows = a[name]
    require(isinstance(rows, list), "missing_ledger_rows")
    return rows


def _difference(counts: Counter, venue: str, field: str, delta: Decimal) -> None:
    """Report only a coarse absolute magnitude. No threshold authorizes reconciliation."""
    if delta:
        band = next((f"le_1e{n}" for n in (-9, -8, -6, -4, -2) if abs(delta) <= Decimal(1).scaleb(n)), "gt_1e-2")
        counts[f"{venue}_{field}_{band}"] += 1


def _integer(x: Decimal) -> int:
    require(x == int(x), "off_quantum")
    return int(x)


def _match_notional(spec: dict, fill: dict, order: Intent, seen: set, counts: Counter) -> Decimal:
    """Arcus public executions have their own IDs. Bind the relevant side, never zip two feeds."""
    t = natural(fill["time_us"])
    require(t // 1000 == fill["time_ms"], "match_fill_time")
    require("step_size" in spec and "tick_size" in spec, "missing_match_units")
    step, tick = amount(spec["step_size"], positive=True), amount(spec["tick_size"], positive=True)
    require(step * tick == Decimal("1e-9"), "wrong_match_units")
    qty = total = ZERO
    rows = _rows(fill, "matches")
    for row in rows:
        mid = natural(row["market_id"], zero=True)
        trade = label(row["trade_id"])
        require((mid, trade) not in seen, "duplicate_match")
        seen.add((mid, trade))
        require(
            mid == order.pending["market_id"]
            and row["scope"] == spec["scope"]
            and row["order_id"] == fill["order_id"]
            and natural(row["time_us"]) == t
            and row["maker"] is fill["maker"]
            and row["side"] == fill["side"],
            "wrong_match_binding",
        )
        px, size = amount(row["price"], positive=True), amount(row["size"], positive=True)
        require(order.side * (px - amount(order.pending["price"])) <= ZERO, "match_outside_limit")
        require(px % tick == ZERO and size % step == ZERO, "off_match_grid")
        qty += size
        total += px * size
    require(qty == amount(fill["size"]), "match_quantity")
    counts["arcus_public_matches"] += len(rows)
    counts["arcus_bound_fills"] += 1
    return total


def _quotient_check(spec: dict, price: Decimal, qty: Decimal, total: Decimal, counts: Counter) -> None:
    """Compare an observed HL receipt to an integer hypothesis. Never substitute this for VWAP."""
    decimals = natural(spec["sz_decimals"], zero=True)
    require(decimals <= 6, "invalid_sz_decimals")
    lots = _integer(qty * 10**decimals)
    tick, remainder = divmod(_integer(total * 10**6), lots)
    if remainder and price * 10 ** (6 - decimals) == tick:
        counts[spec["venue"] + "_receipt_matches_integer_quotient"] += 1


def _display_price_quantum(price: Decimal, spec: dict, arcus: bool) -> Decimal:
    """Tightest display/grid price unit that could explain non-representable VWAP rounding."""
    exp = price.as_tuple().exponent
    q_disp = Decimal(1).scaleb(min(0, exp)) if isinstance(exp, int) else Decimal(1)
    if "tick_size" in spec:
        q_disp = max(q_disp, amount(spec["tick_size"], positive=True))
    if not arcus and "sz_decimals" in spec:
        d = natural(spec["sz_decimals"], zero=True)
        require(d <= 6, "invalid_sz_decimals")
        q_disp = max(q_disp, Decimal(1).scaleb(-(6 - d)))
    return q_disp


def _fills(a: dict, markets: dict, counts: Counter, gaps: set[str]) -> tuple[Decimal, Decimal, dict, dict | None]:
    arcus = a["venue"] == "arcus"
    compare = any("matches" in r for r in _rows(a, "fills"))
    if compare:
        require(arcus and all("matches" in r for r in a["fills"]), "partial_match_evidence")
    match_ids: set[tuple[int, str]] = set()
    corrections: dict[str, Decimal] = defaultdict(Decimal)
    orders: dict[str, tuple[str, Intent]] = {}
    for market, (_, _, batch) in markets.items():
        for order in batch:
            require(order.oid is not None and order.oid not in orders, "missing_or_duplicate_oid")
            orders[label(order.oid)] = (market, order)
    if not arcus and any("sz_decimals" in v[0] for v in markets.values()):
        require(all(v[0].get("sz_decimals") is not None for v in markets.values()), "partial_sz_decimals")
        for v in markets.values():
            require(natural(v[0]["sz_decimals"], zero=True) <= 6, "invalid_sz_decimals")
    sizes: dict[str, Decimal] = defaultdict(Decimal)
    notionals: dict[str, Decimal] = defaultdict(Decimal)
    ranges: dict[str, tuple[Decimal, Decimal]] = {}
    seen: set[tuple[str, str, int]] = set()
    bridge: dict[str, Decimal] = defaultdict(Decimal)
    segment: dict[str, Decimal] = defaultdict(Decimal)
    reported_delta: dict[str, Decimal] = defaultdict(Decimal)
    inventory: dict[str, Decimal] = defaultdict(Decimal)
    previous: dict[str, tuple[int, int]] = {}
    trade_cash = realized = ZERO
    for row in sorted(_rows(a, "fills"), key=lambda r: natural(r["time_ms"])):
        trade = label(row["trade_id"])
        oid = label(row["order_id"])
        require(oid in orders, "unknown_fill")
        market, order = orders[oid]
        # This audit is already scoped to one account and venue. Binding a
        # second order to the same venue print must not create extra cash.
        fill_key = (trade, "", 0) if arcus else (trade, market, natural(row["time_ms"]))
        require(fill_key not in seen, "repeated_fill")
        seen.add(fill_key)
        pending = order.pending
        cid = pending["client_id"]
        expected = cid if arcus else "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32]
        require(row["wire_id"] == expected and row["market"] == market, "wrong_fill_binding")
        require(row["side"] == pending["side"] and row["fee_currency"] == a["quote"], "wrong_fill_unit")
        require(pending["journal_ns"] // 1_000_000 <= natural(row["time_ms"]) <= a["cutoff_ms"], "fill_time")
        require(row["maker"] is (order.purpose == "p"), "unexpected_liquidity")
        size, px = amount(row["size"], positive=True), amount(row["price"], positive=True)
        require(order.side * (px - amount(pending["price"])) <= ZERO, "fill_outside_limit")
        fee = amount(row["fee"])
        spec = markets[market][0]
        if not arcus and "sz_decimals" in spec:
            d = natural(spec["sz_decimals"], zero=True)
            require(d <= 6, "invalid_sz_decimals")
            valid_px = px == px.to_integral_value() or len(px.normalize().as_tuple().digits) <= 5
            require(valid_px, "fill_significant_digits")
            _integer(px * 10 ** (6 - d))
            _integer(size * 10**d)
        if compare:
            notional = _match_notional(spec, row, order, match_ids, counts)
            if notional != size * px:
                gaps.add("arcus_match_notional")
                counts["arcus_match_notional_conflicts"] += 1
                corrections[market] += order.side * (size * px - notional)
        sizes[oid] += size
        notionals[oid] += size * px
        lo, hi = ranges.get(oid, (px, px))
        ranges[oid] = min(lo, px), max(hi, px)
        trade_cash -= order.side * size * px + fee
        # Arcus closedPnl includes fees. HL userFillsByTime closedPnl is the
        # realized price component. The independent cash bridge checks both.
        pnl = amount(row["closed_pnl"]) + (fee if arcus else ZERO)
        if previous.get(market) == (row["time_ms"], -order.side):
            gaps.add("ambiguous_fill_order")
        previous[market] = (row["time_ms"], order.side)
        if inventory[market] * order.side >= ZERO and pnl:
            gaps.add("realized_on_open")
        inventory[market] += order.side * size
        realized += pnl - fee
        change = -order.side * size * px - pnl
        bridge[market] += change
        segment[market] += change
        if order.price is not None:
            reported_delta[market] += order.side * size * (order.price - px)
        if inventory[market] == ZERO:
            residual = segment.pop(market)
            difference = reported_delta.pop(market, ZERO)
            if residual:
                gaps.add("segment_pnl_bridge")
                _difference(counts, a["venue"], "segment", residual)
                if difference == residual:
                    counts["segment_equals_signed_vwap_difference"] += 1
        counts["fill_rows"] += 1
    for oid, (market, order) in orders.items():
        require(sizes[oid] == order.filled, "fill_quantity_mismatch")
        price = order.price
        if price is None:
            raise ValueError("unverified_vwap")
        difference = price * order.filled - notionals[oid]
        if difference:
            # Multiple distinct prices can produce a non-representable average.
            # Never treat a plausible display price as proof or round cash to it,
            # and reject discrepancies exceeding one display/grid price quantum.
            lo, hi = ranges[oid]
            spec = markets[market][0]
            q_disp = _display_price_quantum(price, spec, arcus)
            require(
                order.source == "direct"
                and lo < hi
                and lo <= price <= hi
                and abs(difference) <= q_disp * order.filled,
                "unverified_vwap",
            )
            gaps.add("unverified_vwap")
            _difference(counts, a["venue"], "vwap_notional", difference)
            counts["multi_price_vwap_conflicts"] += 1
            if not arcus and "sz_decimals" in spec:
                _quotient_check(spec, price, order.filled, notionals[oid], counts)
            continue
        counts[order.source + "_vwap"] += 1
        counts["matched_legs"] += 1
    return trade_cash, realized, bridge, corrections if compare else None


def _account(a: dict, markets: dict, counts: Counter, gaps: set[str]) -> None:
    venue, quote = a["venue"], label(a["quote"])
    require(venue in ("arcus", "trade_xyz", "entropy", "hyperliquid"))
    require(quote == ("USDG" if venue == "arcus" else "USDC") and all(v[0]["quote"] == quote for v in markets.values()))
    require(a["complete"] is True and a["flat_start"] is True, "incomplete_statement")
    # Do not attempt to explain cash transfers or interest with trade PnL.
    require(not _rows(a, "transfers") and not _rows(a, "interest"), "non_trading_ledger")
    cash, realized, bridge, corrections = _fills(a, markets, counts, gaps)
    payment = mark = upnl = pending = ZERO
    seen = set()
    changes: dict[str, list[tuple[int, Decimal]]] = defaultdict(list)
    accrual: dict[str, Decimal] = defaultdict(Decimal)
    for fill in a["fills"]:
        name = fill["market"]
        changes[name].append((fill["time_ms"], amount(fill["size"]) * (1 if fill["side"] == "buy" else -1)))
    funding_rows = _rows(a, "funding")
    if any("size" in row for row in funding_rows):
        require(all("size" in row for row in funding_rows), "partial_funding_size")
    for row in funding_rows:
        key = (label(row["market"]), natural(row["time_ms"]))
        require(key not in seen and key[0] in markets, "funding_identity")
        require(a["start_ms"] <= key[1] <= a["cutoff_ms"], "funding_time")
        seen.add(key)
        value = amount(row["payment"])
        payment += value
        moves = changes[key[0]]
        held = sum((qty for ms, qty in moves if ms < key[1]), ZERO)
        if any(ms == key[1] for ms, _ in moves):
            gaps.add("ambiguous_funding_time")
        elif not held:
            gaps.add("funding_while_flat")
        else:
            if "size" in row:
                if amount(row["size"]) != held:
                    gaps.add("wrong_funding_position")
                else:
                    counts["funding_size_verified"] += 1
            if venue == "arcus" and not any(ms > key[1] for ms, _ in moves):
                accrual[key[0]] += value
        counts["funding_rows"] += 1
    positions = {k: v[1] for k, v in markets.items() if v[1]}
    open_rows = _rows(a, "positions")
    capital = ZERO
    has_capital = venue == "arcus" and any("borrowed_capital" in r for r in open_rows)
    for row in open_rows:
        name = label(row["market"])
        qty = amount(row["qty"])
        value = amount(row["signed_value"])
        require(name in positions and qty == positions.pop(name) and qty * value > 0, "wrong_position")
        mark += value
        floating = amount(row["unrealized_pnl"])
        upnl += floating
        if has_capital:
            require("borrowed_capital" in row, "partial_capital_evidence")
            cost = amount(row["borrowed_capital"])
            require(cost * qty < ZERO, "wrong_capital_sign")
            capital += cost
            counts["capital_positions"] += 1
            if cost + value != floating:
                gaps.add("capital_mark_bridge")
                _difference(counts, venue, "capital_mark", cost + value - floating)
            if bridge[name] != cost:
                gaps.add("capital_trade_bridge")
                _difference(counts, venue, "capital_trade", bridge[name] - cost)
        bridge[name] += value - floating
        if venue == "arcus":
            unposted = amount(row["since_change"])
            if unposted != accrual.pop(name, ZERO):
                gaps.add("unmatched_accrual")
            pending += unposted
        counts["position_rows"] += 1
    require(not positions, "unreported_position")
    if any(bridge.values()):
        gaps.add("market_pnl_bridge")
        for diff in bridge.values():
            _difference(counts, venue, "market", diff)
    if accrual:
        gaps.add("funding_after_close")
    # Arcus accrues funding until size changes. It has not entered cash yet.
    opening = amount(a["opening_equity"], positive=True)
    equity = amount(a["ending_equity"])
    settled = payment - pending
    cash_close = opening + cash + settled
    if venue == "arcus":
        net = amount(a["net_quote_balance"])
        if corrections is not None:
            # A separate counterfactual, never a balancing adjustment to either statement.
            counts["arcus_public_market_bridges"] += sum(bridge[m] + corrections[m] == ZERO for m in bridge)
            counts["arcus_public_markets"] += len(bridge)
            residual = net - cash_close - sum(corrections.values(), ZERO)
            _difference(counts, venue, "public_net", residual)
            counts["arcus_public_net_exact"] += not residual
        if cash_close != net:
            gaps.add("net_quote_balance")
            _difference(counts, venue, "net", net - cash_close)
        if net + mark != equity:
            gaps.add("balance_mark_bridge")
        if has_capital and net != opening + realized + settled + capital:
            gaps.add("capital_settlement_bridge")
            _difference(counts, venue, "capital_settlement", net - opening - realized - settled - capital)
    if pending:
        counts["accounts_with_accrual"] += 1
    if equity != cash_close + mark:
        gaps.add("cash_bridge")
        _difference(counts, venue, "cash", equity - cash_close - mark)
    else:
        counts["cash_balanced"] += 1
    if equity != opening + realized + settled + upnl:
        gaps.add("realized_bridge")
        _difference(counts, venue, "realized", equity - opening - realized - settled - upnl)
    else:
        counts["realized_balanced"] += 1
    counts["accounts"] += 1
    counts["open_orders"] += natural(a["open_orders"], zero=True)


def reconcile_native(bundle: dict) -> dict:
    """Only de-identified counts and controlled categories may leave the evidence boundary."""
    require(bundle["schema"] == "pair_basis_native_v1")
    require(natural(bundle["start_ms"]) < natural(bundle["cutoff_ms"]))
    require(bundle["stable_epoch"] is True and bundle["opening_verified"] is True)
    counts: Counter = Counter()
    gaps: set[str] = set()
    with localcontext() as ctx:
        ctx.prec = 220
        books = _orders(bundle, counts, gaps)
        for a in _rows(bundle, "accounts"):
            require(_key(a) in books, "duplicate_or_wrong_account")
            require(natural(a["start_ms"]) == bundle["start_ms"] and natural(a["cutoff_ms"]) == bundle["cutoff_ms"])
            _account(a, books.pop(_key(a)), counts, gaps)
        require(not books, "missing_account")
    if not counts["matched_legs"]:
        gaps.add("no_fill_evidence")
    return {
        "status": "INCOMPLETE_EVIDENCE" if gaps else "NATIVE_BALANCED",
        "counts": dict(sorted(counts.items())),
        "gaps": sorted(gaps),
        "usd_verified": False,
        "live_authorized": False,
    }


if __name__ == "__main__":
    raise SystemExit(run_stdin(reconcile_native))
