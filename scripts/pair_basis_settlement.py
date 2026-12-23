"""Recheck two de-identified native exports against independent cost and posting statements."""

from __future__ import annotations

from collections import defaultdict
from decimal import Decimal, localcontext

if __package__:
    from .pair_basis_evidence import amount, label, natural, require, run_stdin
    from .pair_basis_native import reconcile_native
else:
    from pair_basis_evidence import amount, label, natural, require, run_stdin
    from pair_basis_native import reconcile_native

ZERO = Decimal(0)


def _costs(account: dict, gaps: set[str]) -> None:
    """Compare gross notional, never an average reconstructed by rounding."""
    fills = defaultdict(list)
    for fill in account["fills"]:
        fills[fill["market"], fill["order_id"]].append(fill)
    needed = {k for k, batch in fills.items() if len({amount(f["price"]) for f in batch}) > 1}
    for row in account.get("order_costs", []):
        key = label(row["market"]), label(row["order_id"])
        require(key in fills, "unknown_or_duplicate_cost")
        batch = fills.pop(key)
        needed.discard(key)
        total = sum((amount(f["price"]) * amount(f["size"]) for f in batch), ZERO)
        size = sum((amount(f["size"]) for f in batch), ZERO)
        if amount(row["gross_notional"]) != total or amount(row["size"]) != size:
            gaps.add("order_cost_mismatch")
    if needed:
        gaps.add("missing_multi_price_cost")


def _postings(account: dict, gaps: set[str]) -> None:
    """Each Arcus size change posts the preceding market accrual to the account."""
    rows = account.get("postings")
    if rows is None:
        gaps.add("missing_postings")
        return
    require(isinstance(rows, list))
    fills = {f["trade_id"]: f for f in account["fills"]}
    balance = amount(account["opening_equity"])
    cumulative = amount(account["opening_posted_funding"])
    funding = sorted(account["funding"], key=lambda r: r["time_ms"])
    due: dict[str, Decimal] = defaultdict(Decimal)
    cursor = last = 0
    for row in rows:
        trade = label(row["trade_id"])
        require(trade in fills, "unknown_or_duplicate_posting")
        fill = fills.pop(trade)
        ms = natural(row["time_ms"])
        market = label(row["market"])
        require(ms >= last and ms == fill["time_ms"] and market == fill["market"], "wrong_posting")
        last = ms
        while cursor < len(funding) and funding[cursor]["time_ms"] < ms:
            event = funding[cursor]
            due[event["market"]] += amount(event["payment"])
            cursor += 1
        posted = amount(row["posted_funding"])
        if posted != due.pop(market, ZERO):
            gaps.add("segment_funding_mismatch")
        if amount(row["balance_before"]) != balance:
            gaps.add("posting_discontinuity")
        side = 1 if fill["side"] == "buy" else -1
        trade_cash = -side * amount(fill["size"]) * amount(fill["price"]) - amount(fill["fee"])
        balance += trade_cash + posted
        cumulative += posted
        if amount(row["balance_after"]) != balance:
            gaps.add("posting_balance_mismatch")
        if amount(row["cumulative_posted_funding"]) != cumulative:
            gaps.add("cumulative_funding_mismatch")
    if fills:
        gaps.add("missing_postings")
    if balance != amount(account["net_quote_balance"]) or cumulative != amount(account["ending_posted_funding"]):
        gaps.add("posting_closing_mismatch")
    # Funding after the last size change remains unposted. reconcile_native
    # independently checks its amount against each position's since_change.


def _snapshot(bundle: dict) -> list[str]:
    gaps = set(reconcile_native(bundle)["gaps"])
    for account in bundle["accounts"]:
        if any("size" not in row for row in account["funding"]):
            gaps.add("missing_funding_size")
        if account["venue"] == "arcus":
            if any("borrowed_capital" not in row for row in account["positions"]):
                gaps.add("missing_capital")
            _postings(account, gaps)
        else:
            _costs(account, gaps)
    return sorted(gaps)


def recheck_settlement(data: dict) -> dict:
    require(data["schema"] == "pair_basis_settlement_v1")
    original, current = data["original"], data["current"]
    require(original["portfolio_id"] == current["portfolio_id"], "different_portfolio")
    require(original["cutoff_ms"] < current["cutoff_ms"], "stale_snapshot")
    require(
        original["start_ms"] == current["start_ms"] or original["cutoff_ms"] <= current["start_ms"],
        "overlapping_epochs",
    )
    with localcontext() as ctx:
        ctx.prec = 220
        checks = {name: _snapshot(bundle) for name, bundle in (("original", original), ("current", current))}
    scopes = [{(a["scope"], a["venue"]) for a in b["accounts"]} for b in (original, current)]
    require(scopes[0] == scopes[1], "different_accounts")
    return {
        "status": "INCOMPLETE_EVIDENCE" if any(checks.values()) else "NATIVE_STATEMENTS_CONSISTENT",
        "gaps": checks,
        "usd_verified": False,
        "live_authorized": False,
    }


if __name__ == "__main__":
    raise SystemExit(run_stdin(recheck_settlement))
