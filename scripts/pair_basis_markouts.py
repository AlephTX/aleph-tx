"""Mark fills when the continuous Pair Basis portfolios book their cash flows.

Each horizon retains its original single-mark totals. The paired breakdown
uses only fills with both the credit and horizon mids. Positive slippage and
fees are costs, positive drift benefits the fill side. All ratios use the
executed USD notional of that same sample, never an average of fill ratios.
"""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass
from decimal import Decimal, localcontext

if __package__:
    from .pair_basis_replay_market import BP, PRIMARY, ZERO, Slot
else:
    from pair_basis_replay_market import BP, PRIMARY, ZERO, Slot

HORIZONS_MS = (0, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000)


@dataclass(frozen=True, slots=True)
class _Fill:
    credit_ms: int
    slot: Slot
    leg: int
    group: str
    signed_qty: Decimal
    cash: Decimal
    fee: Decimal
    credit_mid: Decimal | None


def _bp(value: Decimal, notional: Decimal) -> Decimal | None:
    # Only round the displayed ratio. Preserve ledger precision in USD.
    with localcontext() as ctx:
        ctx.prec = 18
        return value * BP / notional if notional else None


@dataclass
class _Totals:
    matched: int = 0
    invalid: int = 0
    notional: Decimal = ZERO
    gross: Decimal = ZERO
    fees: Decimal = ZERO
    invalid_notional: Decimal = ZERO
    invalid_after_zero: int = 0
    invalid_after_zero_notional: Decimal = ZERO
    paired: int = 0
    paired_notional: Decimal = ZERO
    slippage: Decimal = ZERO
    drift: Decimal = ZERO
    paired_fees: Decimal = ZERO

    def add(self, fill: _Fill, mid: Decimal | None) -> None:
        size = abs(fill.cash)
        if mid is None:
            self.invalid += 1
            self.invalid_notional += size
            if fill.credit_mid is not None:
                self.invalid_after_zero += 1
                self.invalid_after_zero_notional += size
            return
        self.matched += 1
        self.notional += size
        self.gross += fill.cash + fill.signed_qty * mid
        self.fees += fill.fee
        if fill.credit_mid is None:
            return
        # Never subtract the whole group's zero-horizon result. Later marks
        # can be missing for a different mix of sizes, prices and fee rates.
        self.paired += 1
        self.paired_notional += size
        self.slippage -= fill.cash + fill.signed_qty * fill.credit_mid
        self.drift += fill.signed_qty * (mid - fill.credit_mid)
        self.paired_fees += fill.fee

    def paired_report(self, zero: _Totals) -> dict:
        # Partition by the first missing observation. Only fills with a valid
        # initial mark can enter the expired or invalid future mark buckets.
        size = self.paired_notional
        net = self.drift - self.slippage - self.paired_fees
        return dict(
            fills=zero.matched + zero.invalid,
            fill_notional_usd=zero.notional + zero.invalid_notional,
            invalid_zero=zero.invalid,
            invalid_zero_notional_usd=zero.invalid_notional,
            invalid_after_zero=self.invalid_after_zero,
            invalid_after_zero_notional_usd=self.invalid_after_zero_notional,
            past_cutoff_after_zero=zero.matched - self.paired - self.invalid_after_zero,
            past_cutoff_after_zero_notional_usd=zero.notional - size - self.invalid_after_zero_notional,
            matched=self.paired,
            matched_notional_usd=size,
            slippage_usd=self.slippage if self.paired else None,
            drift_usd=self.drift if self.paired else None,
            fees_usd=self.paired_fees if self.paired else None,
            net_usd=net if self.paired else None,
            slippage_bp=_bp(self.slippage, size),
            drift_bp=_bp(self.drift, size),
            fees_bp=_bp(self.paired_fees, size),
            net_bp=_bp(net, size),
        )

    def report(self, horizon: int, fills: int) -> dict:
        net = self.gross - self.fees
        return dict(
            horizon_ms=horizon,
            matched=self.matched,
            invalid_mark=self.invalid,
            past_cutoff=fills - self.matched - self.invalid,
            matched_notional_usd=self.notional,
            gross_usd=self.gross,
            fees_usd=self.fees,
            net_usd=net,
            matched_net_bp=_bp(net, self.notional),
        )


class FillMarkouts:
    """A single ledger-ordered queue per horizon. No book history or future lookups."""

    def __init__(self, book_age: int, fx_age: int, max_depeg_bp: Decimal, *, cutoff_ms: int | None = None):
        self.cutoff_ms = cutoff_ms
        self.book_age = book_age
        self.fx_age = fx_age
        self.max_depeg_bp = max_depeg_bp
        self.pending: dict[int, deque[_Fill]] = {h: deque() for h in HORIZONS_MS if h}
        self.totals: dict[str, dict[str, dict[int, _Totals]]] = {}

    def record(
        self, ms: int, slot: Slot, leg: int, signed_qty: Decimal, cash: Decimal, fee: Decimal, *, maker: bool
    ) -> None:
        group = "primary_ioc" if leg == PRIMARY else ("hedge_maker" if maker else "hedge_ioc")
        mid = self._mid(slot, leg, ms)
        fill = _Fill(ms, slot, leg, group, signed_qty, cash, fee, mid)
        self._score(fill, 0, mid)
        # Totals already count all fills. A mark beyond the inclusive cutoff
        # is censored, so it never needs a pending reference.
        for horizon, queue in self.pending.items():
            if self.cutoff_ms is not None and ms + horizon > self.cutoff_ms:
                break
            queue.append(fill)

    def _mid(self, slot: Slot, leg: int, target: int) -> Decimal | None:
        b = slot.books[leg]
        if (
            not 0 <= target - b.source <= self.book_age
            or not 0 <= target - b.fx_ms <= self.fx_age
            or abs(b.fx - 1) * BP > self.max_depeg_bp
        ):
            return None
        return b.mid_usd

    def _score(self, fill: _Fill, horizon: int, mid: Decimal | None) -> None:
        sides = self.totals.setdefault(fill.group, {})
        for side in ("all", "buy" if fill.signed_qty > 0 else "sell"):
            if side not in sides:
                sides[side] = {h: _Totals() for h in HORIZONS_MS}
            sides[side][horizon].add(fill, mid)

    def settle_through(self, ms: int) -> None:
        """Called before replacing the current books, then once at the inclusive cutoff."""
        for horizon, queue in self.pending.items():
            while queue and queue[0].credit_ms + horizon <= ms:
                fill = queue.popleft()
                self._score(fill, horizon, self._mid(fill.slot, fill.leg, fill.credit_ms + horizon))

    def report(self) -> dict:
        groups = {}
        for name, sides in self.totals.items():
            rows = sides["all"]
            count = rows[0].matched + rows[0].invalid
            horizons = []
            for h, row in rows.items():
                result = row.report(h, count)
                result["paired"] = row.paired_report(rows[0])
                result["by_side"] = {
                    side: totals[h].paired_report(totals[0]) for side, totals in sides.items() if side != "all"
                }
                horizons.append(result)
            groups[name] = dict(fills=count, horizons=horizons)
        return dict(mark="book_mid_usd", clock="fill_credit_ms", groups=groups)
