"""Decimal, receipt-time matching primitives for the Pair Basis offline sensitivity model."""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass, field
from decimal import ROUND_CEILING, ROUND_FLOOR, Decimal

if __package__:
    from .pair_basis_comparison import ROUTES, ZERO
    from .pair_basis_evidence import amount, label, natural, require
else:
    from pair_basis_comparison import ROUTES, ZERO
    from pair_basis_evidence import amount, label, natural, require

BP = Decimal(10_000)
PRIMARY, HEDGE = 0, 1


def price(raw: object) -> Decimal:
    return amount(raw, positive=True)


def grid(value: Decimal, tick: Decimal, up: bool) -> Decimal:
    units = (value / tick).to_integral_value(rounding=ROUND_CEILING if up else ROUND_FLOOR)
    return tick * units


def walk_levels(
    levels: dict[Decimal, Decimal],
    direction: int,
    qty: Decimal,
    limit: Decimal,
    consumed: dict[tuple[int, Decimal], Decimal],
    *,
    consume: bool = False,
) -> tuple[Decimal, Decimal]:
    """One normalized side, best to worst. Preserve earlier simulated consumption."""
    done = value = ZERO
    for px, visible in levels.items():
        if direction * (px - limit) > 0 or done >= qty:
            break
        key = (direction, px)
        used = consumed.get(key, ZERO)
        require(ZERO <= used <= visible)
        take = min(qty - done, visible - used)
        if consume and take:
            consumed[key] = used + take
        done += take
        value += take * px
    return done, value


def cash_delta(direction: int, native: Decimal, fx: Decimal, fee_bp: Decimal) -> tuple[Decimal, Decimal]:
    """Return signed trade value and independent fee expense. Rebates are negative."""
    converted = native * fx
    return -direction * converted, converted * fee_bp / BP


@dataclass(frozen=True)
class Contract:
    market: str
    tick: Decimal
    step: Decimal
    minimum: Decimal
    min_usd: Decimal
    maker: Decimal
    taker: Decimal

    @classmethod
    def parse(cls, raw: dict) -> Contract:
        require(set(raw) == set("market tick_rule contract tick step min_qty min_order_usd maker_bp taker_bp".split()))
        require(raw["tick_rule"] == "fixed" and raw["contract"] == "linear_unit")
        maker, taker = amount(raw["maker_bp"]), amount(raw["taker_bp"])
        require(abs(maker) < BP and ZERO <= taker < BP)
        return cls(
            label(raw["market"]),
            price(raw["tick"]),
            price(raw["step"]),
            price(raw["min_qty"]),
            price(raw["min_order_usd"]),
            maker,
            taker,
        )

    def legal(self, qty: Decimal, limit: Decimal, fx: Decimal, cap: Decimal) -> bool:
        return (
            qty >= self.minimum
            and qty % self.step == 0
            and limit > 0
            and limit % self.tick == 0
            and self.min_usd <= qty * limit * fx <= cap
        )


@dataclass
class Book:
    contract: Contract
    source: int
    fx_ms: int
    fx: Decimal
    bids: dict[Decimal, Decimal]
    asks: dict[Decimal, Decimal]
    consumed: dict[tuple[int, Decimal], Decimal] = field(default_factory=dict)

    @classmethod
    def parse(cls, row: dict, contract: Contract, ms: int, prev: Book | None) -> Book:
        require(set(row) == {"source_ms", "fx_ms", "fx_usd", "bids", "asks"})
        source = natural(row["source_ms"])
        fx_ms = natural(row["fx_ms"])
        require(source <= ms and fx_ms <= ms, "future_quote")
        if prev:
            require(source > prev.source and fx_ms >= prev.fx_ms, "duplicate_or_reordered_quote")
            require(fx_ms != prev.fx_ms or price(row["fx_usd"]) == prev.fx, "fx_conflict")

        def side(raw: list, sign: int) -> dict[Decimal, Decimal]:
            levels: dict[Decimal, Decimal] = {}
            require(isinstance(raw, list) and 0 < len(raw) <= 128)
            for px, qty in raw:
                p, q = price(px), price(qty)
                require(p % contract.tick == q % contract.step == 0, "book_off_grid")
                require(not levels or sign * (p - next(reversed(levels))) > 0, "unsorted_levels")
                levels[p] = q
            return levels

        bids, asks = side(row["bids"], -1), side(row["asks"], 1)
        require(next(iter(bids)) < next(iter(asks)), "crossed_book")
        # Repeated snapshots cannot refill our own simulated liquidity. A decrease
        # in displayed quantity retires the same amount of already consumed depth.
        used = {}
        if prev:
            for (direction, p), q in prev.consumed.items():
                old, new = prev.side(direction), asks if direction > 0 else bids
                if p in new:
                    used[direction, p] = max(ZERO, q - max(ZERO, old[p] - new[p]))
        return cls(contract, source, fx_ms, price(row["fx_usd"]), bids, asks, used)

    @property
    def mid_usd(self) -> Decimal:
        return (next(iter(self.bids)) + next(iter(self.asks))) * self.fx / 2

    def side(self, direction: int) -> dict[Decimal, Decimal]:
        return self.asks if direction > 0 else self.bids

    def touch(self, direction: int) -> Decimal:
        return next(iter(self.side(direction)))

    def limit(self, direction: int, slip: Decimal) -> Decimal:
        # Stay inside the protective bound, even at the cost of a missed fill.
        raw = self.touch(direction) * (1 + direction * slip / BP)
        return grid(raw, self.contract.tick, direction < 0)

    def walk(self, direction: int, qty: Decimal, limit: Decimal, *, consume: bool = False) -> tuple[Decimal, Decimal]:
        """Fill volume and native quote value. Probe mode never consumes depth."""
        return walk_levels(self.side(direction), direction, qty, limit, self.consumed, consume=consume)

    def queue(self, direction: int, limit: Decimal, *, displayed: bool = False) -> Decimal | None:
        # A non-displayed deeper level beyond the last level is unknown.
        side = self.side(-direction)
        if direction * (limit - next(reversed(side))) < 0:
            return None
        visible = side.get(limit, ZERO)
        return visible if displayed else visible - self.consumed.get((-direction, limit), ZERO)


@dataclass
class Slot:
    name: str
    route: str
    equity: bool
    contracts: tuple[Contract, Contract]
    positions: list[Decimal]
    clip: Decimal
    opened: int
    entry: Decimal
    exit: Decimal
    floor: Decimal
    slip: Decimal
    entry_net_floor: Decimal | None = None
    books: list[Book] = field(default_factory=list)
    initial_mark: Decimal = ZERO
    cash: Decimal = ZERO
    fees: Decimal = ZERO
    funding: Decimal = ZERO
    cooldown: int = 0
    segment: int = 0
    rooted: bool = False
    closed_at: int = 0
    longest: int = 0
    last_seq: int | None = None
    cancelled: list[tuple[int, int, int, Decimal]] = field(default_factory=list)
    filled_queues: list[tuple[int, int, int, Decimal]] = field(default_factory=list)

    @classmethod
    def parse(cls, name: str, raw: dict, start: int) -> Slot:
        key = "leg1_edge_bounded_min_net_bps"
        net_floor = amount(raw[key]) if key in raw else None
        require(net_floor is None or -50 <= net_floor <= 200)
        require(
            set(raw) - {key}
            == set(
                (
                    "route equity primary hedge opening_primary_qty opened_ms clip_qty entry_bp "
                    "exit_bp cancel_floor_bp slippage_bp"
                ).split()
            )
        )
        require(raw["route"] in ROUTES and type(raw["equity"]) is bool)
        pair = (Contract.parse(raw["primary"]), Contract.parse(raw["hedge"]))
        q = amount(raw["opening_primary_qty"])
        opened = natural(raw["opened_ms"], zero=True)
        require(bool(q) == bool(opened) and opened <= start)
        clip = price(raw["clip_qty"])
        require(all(abs(q) % c.step == 0 and clip % c.step == 0 for c in pair))
        slip = amount(raw["slippage_bp"])
        floor = amount(raw["cancel_floor_bp"])
        entry, exit_bp = price(raw["entry_bp"]), amount(raw["exit_bp"])
        require(0 <= slip < BP and 0 <= floor < BP and -BP < exit_bp < entry < BP)
        return cls(
            label(name),
            raw["route"],
            raw["equity"],
            pair,
            [q, -q],
            clip,
            opened,
            entry,
            exit_bp,
            floor,
            slip,
            entry_net_floor=net_floor,
        )

    def refresh(self, ms: int, rows: list) -> None:
        require(isinstance(rows, list) and len(rows) == 2)
        initial = not self.books
        self.books = [
            Book.parse(rows[i], spec, ms, None if initial else self.books[i]) for i, spec in enumerate(self.contracts)
        ]
        if initial:
            self.initial_mark = self.mark()

    def mark(self) -> Decimal:
        return sum((b.mid_usd * q for b, q in zip(self.books, self.positions, strict=True)), ZERO)

    def gross(self) -> Decimal:
        return sum((b.mid_usd * abs(q) for b, q in zip(self.books, self.positions, strict=True)), ZERO)

    def pnl(self) -> Decimal:
        return self.cash + self.mark() - self.initial_mark - self.fees + self.funding

    def credit(
        self, i: int, ms: int, direction: int, qty: Decimal, value: Decimal, *, maker: bool
    ) -> tuple[Decimal, Decimal]:
        book = self.books[i]
        require(qty > 0 and value > 0 and qty % book.contract.step == 0)
        if not any(self.positions):
            self.opened = ms
            self.segment += 1
            self.rooted = False
        self.positions[i] += direction * qty
        cash, fee = cash_delta(direction, value, book.fx, book.contract.maker if maker else book.contract.taker)
        self.cash += cash
        self.fees += fee
        if not any(self.positions):
            self.closed_at = ms
            self.longest = max(self.longest, ms - self.opened)
            self.opened = 0
        return cash, fee

    def entry_limits(self, direction: int, limits: tuple[Decimal, Decimal]) -> tuple[Decimal, Decimal] | None:
        """Hedge-first IOC. Reserve two taker fees per leg at the final rounded entry prices."""
        if self.entry_net_floor is None:
            return limits
        p, h = self.books
        primary, hedge = limits
        hedge_buy = direction > 0
        buy, sell = (h, p) if hedge_buy else (p, h)
        credit = BP - 2 * sell.contract.taker
        debit = max(credit, BP + 2 * buy.contract.taker + self.entry_net_floor)
        if credit <= 0:
            return None
        # Include FX on both sides. Only tighten the static protection, with a 35 bp absolute cap.
        cap = h.limit(direction, Decimal(35))
        if hedge_buy:
            ceiling = primary * p.fx * credit / (h.fx * debit)
            hedge = min(hedge, cap, grid(ceiling, h.contract.tick, False))
            cost, proceeds = hedge * h.fx, primary * p.fx
        else:
            minimum = primary * p.fx * debit / (h.fx * credit)
            hedge = max(hedge, cap, grid(minimum, h.contract.tick, True))
            cost, proceeds = primary * p.fx, hedge * h.fx
        if cost <= 0 or proceeds * credit < cost * debit or direction * (hedge - h.touch(direction)) < 0:
            return None
        return primary, hedge

    def crossed_edge(self, direction: int, qty: Decimal, limits: tuple[Decimal, Decimal]) -> Decimal | None:
        """Require executable L2 on both legs, first leg is the hedge."""
        p, h = self.books
        q1, v1 = h.walk(direction, qty, limits[HEDGE])
        q2, v2 = p.walk(-direction, qty, limits[PRIMARY])
        if q1 != qty or q2 != qty:
            return None
        return (v2 * p.fx - v1 * h.fx) * direction * BP / (v1 * h.fx)

    def passive_price(self, direction: int, improve: bool) -> Decimal:
        p, h = self.books
        join = h.touch(-direction)
        tick = h.contract.tick
        if not improve or h.touch(1) - h.touch(-1) <= tick:
            return join
        bound = p.touch(-direction) * p.fx / h.fx / (1 + direction * self.exit / BP)
        inside = h.touch(direction) - direction * tick
        return (
            max(join, grid(min(bound, inside), tick, False))
            if direction > 0
            else min(join, grid(max(bound, inside), tick, True))
        )

    def edge_below_floor(self, direction: int, limit: Decimal) -> bool:
        p, h = self.books
        return (p.touch(-direction) * p.fx - limit * h.fx) * direction * BP < (self.exit - self.floor) * limit * h.fx


@dataclass
class Order:
    slot: Slot
    closing: bool
    direction: int
    qty: Decimal
    limits: tuple[Decimal, Decimal]
    route: str
    limit: Decimal
    start: int
    due: int
    phase: str = "first"
    filled: Decimal = ZERO
    second_done: Decimal = ZERO
    queue: Decimal = ZERO
    posted: int = 0
    cancel: int = 0
    pending_depth: deque[tuple[int, Decimal]] = field(default_factory=deque)
    last_print: int = 0

    def observe_depth(self, source: int, visible: Decimal) -> None:
        # Book.parse guarantees increasing book clocks. A snapshot received
        # after a later trade cannot improve a queue estimate retroactively.
        if source >= self.last_print:
            self.pending_depth.append((source, visible))

    def print_qty(self, aggressor: int, px: Decimal, qty: Decimal, *, source: int | None = None) -> Decimal:
        """Only actual at-price prints consume queue. Never infer a fill from a touch."""
        if self.direction != -aggressor or px != self.limit:
            return ZERO
        if source is not None:
            # Only use earlier snapshots already received. Book-first delivery
            # of a delayed trade (including a clock tie) must not charge the
            # same reduction as both a cancellation and a print. New volume
            # joins behind us; cancellations hit that volume first, so ahead
            # shrinks only when the entire remaining level is smaller.
            require(source >= self.last_print)
            self.last_print = source
            while self.pending_depth and self.pending_depth[0][0] < source:
                _, visible = self.pending_depth.popleft()
                self.queue = min(self.queue, visible)
        spent = min(qty, self.queue)
        self.queue -= spent
        return min(qty - spent, self.qty - self.filled)
