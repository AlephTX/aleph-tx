"""Serial, stateful Pair Basis replay on a shared, normalized public tape.

Each arm owns its clock, pending work, queue, depth consumption, funds and
positions. Outputs are model sensitivities, never authorization to trade.
"""

from __future__ import annotations

from bisect import bisect_left, bisect_right
from collections import Counter, deque
from collections.abc import Iterator
from copy import deepcopy
from dataclasses import dataclass
from decimal import ROUND_CEILING, Decimal, localcontext
from typing import Any

if __package__:
    from .lakehouse_grid import assert_no_sealed_reference, parse_strict_window_id
    from .pair_basis_comparison import DAY_MS, ZERO, _calendar, _duration, _regime, compare_exit_paths
    from .pair_basis_evidence import amount, digest, natural, require, run_stdin
    from .pair_basis_markouts import FillMarkouts
    from .pair_basis_replay_market import BP, HEDGE, PRIMARY, Order, Slot, grid, price
else:
    from lakehouse_grid import assert_no_sealed_reference, parse_strict_window_id
    from pair_basis_comparison import DAY_MS, ZERO, _calendar, _duration, _regime, compare_exit_paths
    from pair_basis_evidence import amount, digest, natural, require, run_stdin
    from pair_basis_markouts import FillMarkouts
    from pair_basis_replay_market import BP, HEDGE, PRIMARY, Order, Slot, grid, price

HOUR = 3_600_000
WAIT = 3500
QUEUES = ("visible_ahead", "zero_ahead")
RISK_AVERSE = "risk_averse_v1"
QUEUE_SENSITIVITY = "pair_basis_queue_sensitivity_v1"


@dataclass
class Root:
    row: dict
    slot: Slot
    frame: int
    requests: list[int]


@dataclass(frozen=True)
class Latency:
    arrival_ms: int
    ack_ms: int

    @classmethod
    def parse(cls, row: dict) -> Latency:
        require(isinstance(row, dict) and row.keys() == {"arrival_ms", "ack_ms"})
        return cls(natural(row["arrival_ms"]), natural(row["ack_ms"]))


class Tape:
    def __init__(self, data: dict):
        assert_no_sealed_reference(data)
        require(data["schema"] in ("pair_basis_market_tape_v1", "pair_basis_market_tape_v2"))
        shared = data["schema"] == "pair_basis_market_tape_v1"
        timing = {"arrival_ms", "ack_ms", "cancel_ms"} if shared else {"latency_by_market"}
        fields = (
            "schema origin windows start_ms cutoff_ms entry_end_ms equity_usd gross_limit_usd "
            "gross_leverage max_daily_loss_usd max_order_usd cooldown_ms "
            "max_hold_ms max_book_age_ms max_fx_age_ms max_depeg_bp requests_per_second "
            "improve_inside_spread prints_complete slots frames"
        )
        require(data.keys() == set(fields.split()) | timing)
        require(data["origin"] in ("synthetic", "public_development"))
        self.synthetic = data["origin"] == "synthetic"
        windows = data["windows"]
        require(isinstance(windows, list) and len({parse_strict_window_id(w) for w in windows}) == len(windows))
        require(self.synthetic or windows)
        self.start = natural(data["start_ms"])
        self.end = natural(data["cutoff_ms"])
        self.entry_end = natural(data["entry_end_ms"])
        require(self.start < self.entry_end <= self.end <= self.start + 730 * DAY_MS)
        require(self.end < 253402300800000)
        require(self.start % DAY_MS == self.end % DAY_MS == 0)
        self.equity = price(data["equity_usd"])
        self.gross = price(data["gross_limit_usd"])
        self.leverage = price(data["gross_leverage"])
        self.loss = price(data["max_daily_loss_usd"])
        self.cap = price(data["max_order_usd"])
        self.cooldown = natural(data["cooldown_ms"], zero=True)
        self.hold = natural(data["max_hold_ms"])
        self.entry_age = natural(data["max_book_age_ms"])
        self.fx_age = natural(data["max_fx_age_ms"])
        self.max_depeg = price(data["max_depeg_bp"])
        self.orders = natural(data["requests_per_second"])
        require(3 <= self.orders <= 10_000 and self.max_depeg < BP)
        self.improve = data["improve_inside_spread"]
        self.prints = data["prints_complete"]
        require(type(self.improve) is bool and type(self.prints) is bool)
        self.calendar = _calendar()
        self.slots = {k: Slot.parse(k, v, self.start) for k, v in data["slots"].items()}
        require(1 <= len(self.slots) <= 256)
        # A book with multiple consumers would need one shared FIFO pool.
        markets = [c.market for s in self.slots.values() for c in s.contracts]
        require(len(set(markets)) == len(markets), "shared_market")
        self.latencies: dict[str, dict[str, Latency]] = {}
        if shared:
            submit = Latency(natural(data["arrival_ms"]), natural(data["ack_ms"]))
            cancel = Latency(natural(data["cancel_ms"]), submit.ack_ms)
            for market in markets:
                self.latencies[market] = {"post_only": submit, "ioc": submit, "cancel": cancel}
        else:
            profiles = data["latency_by_market"]
            require(isinstance(profiles, dict) and profiles.keys() == set(markets), "latency_coverage")
            for slot in self.slots.values():
                for leg, contract in enumerate(slot.contracts):
                    profile = profiles[contract.market]
                    actions = {"ioc"} if leg == PRIMARY else {"post_only", "ioc", "cancel"}
                    require(isinstance(profile, dict) and profile.keys() == actions, "latency_actions")
                    self.latencies[contract.market] = {k: Latency.parse(v) for k, v in profile.items()}
        self.frames = data["frames"]
        require(isinstance(self.frames, list) and self.frames)
        require(self.frames[0]["ms"] == self.start and self.frames[-1]["ms"] == self.end)
        require(self.frames[0]["books"].keys() == self.slots.keys())
        self.missing: set[str] = set()
        if not self.prints:
            self.missing.add("missing_prints")
        prev = self.start - 1
        # Index by receipt, not exchange time. Late prints can be out of source order.
        self._prints_by_slot: dict[str, list[tuple[int, dict]]] = {k: [] for k in self.slots}
        settlements = 0
        for row in self.frames:
            ms = natural(row["ms"])
            require(prev < ms <= self.end, "out_of_order_frame")
            prev = ms
            require(set(row) == {"ms", "books", "prints", "funding", "poll"})
            require(isinstance(row["poll"], list) and isinstance(row["prints"], list))
            require(len(row["poll"]) == len(set(row["poll"])))
            require(set(row["poll"]) <= self.slots.keys() and row["books"].keys() <= self.slots.keys())
            require(ms != self.end or not row["poll"])
            for trade in row["prints"]:
                require(isinstance(trade, dict) and trade.get("slot") in self.slots)
                self._prints_by_slot[trade["slot"]].append((ms, trade))
            if row["funding"]:
                require(ms > self.start and ms % HOUR == 0)
                require(row["funding"].keys() <= self.slots.keys())
                if row["funding"].keys() == self.slots.keys():
                    settlements += 1
        if settlements != (self.end - self.start) // HOUR:
            self.missing.add("missing_funding")
        self.id = digest(data)
        self.model_digest = digest(
            {
                k: v
                for k, v in data.items()
                if k not in {"frames", "origin", "windows", "start_ms", "cutoff_ms", "entry_end_ms"}
            }
        )

    def prints_from(self, slot: str, ms: int) -> Iterator[tuple[int, dict]]:
        rows = self._prints_by_slot[slot]
        first = bisect_left(rows, ms, key=lambda row: row[0])
        for i in range(first, len(rows)):
            yield rows[i]


class Arm:
    def __init__(
        self, tape: Tape, variant: bool, queue: str, *, roots: list[Root] | None = None, anchor: Root | None = None
    ):
        require(queue in (*QUEUES, RISK_AVERSE), "invalid_queue")
        self.t = tape
        self.variant = variant
        self.queue = queue
        self.roots = roots
        self.anchor = anchor
        self.slots = deepcopy({anchor.slot.name: anchor.slot} if anchor else tape.slots)
        self.start = anchor.row["decision_ms"] if anchor else tape.start
        self.requests: deque[int] = deque(anchor.requests if anchor else [])
        self.active: Order | None = None
        self.gaps = set(tape.missing)
        self.incident = False
        self.counts: Counter[str] = Counter()
        self.wait: list[tuple[int, int]] = []
        self.first_route = ""
        self.first_actual = ""
        self.first_reason = ""
        self.first_fill = ZERO
        self.first_checked = False
        self.days: list[dict] = []
        self.last = {k: ZERO for k in self.slots}
        self.peak = tape.equity
        self.dd = ZERO
        self.imbalance = ZERO
        self.last_day_equity = tape.equity
        self.loss_latched = False
        self.peak_gross = ZERO
        self.max_unpaired_ms = 0
        self.unpaired_start: int | None = None
        self.trace: list[tuple[int, str, str]] = []
        self.transitions = ""
        self.halted = False
        # Matched exits replay the same fills again. Only continuous portfolios own diagnostics.
        self.markouts = (
            None if anchor else FillMarkouts(tape.entry_age, tape.fx_age, tape.max_depeg, cutoff_ms=tape.end)
        )
        if anchor:
            s = self.slots[anchor.slot.name]
            s.cash = s.fees = s.funding = ZERO
            s.initial_mark = s.mark()

    def _delay(self, slot: Slot, leg: int, action: str) -> Latency:
        return self.t.latencies[slot.contracts[leg].market][action]

    def _event(self, ms: int, s: Slot, event: str, **values: Any) -> None:
        self.transitions = digest(dict(previous=self.transitions, ms=ms, slot=s.name, event=event, values=values))
        self.counts[event] += 1

    def _risk(self, ms: int, s: Slot, why: str) -> None:
        self.incident = self.halted = True
        self._event(ms, s, why)

    def _fresh(self, ms: int, s: Slot) -> bool:
        if any(ms - b.source > self.t.entry_age for b in s.books):
            self.gaps.add("stale_book")
            return False
        if any(ms - b.fx_ms > self.t.fx_age or abs(b.fx - 1) * BP > self.t.max_depeg for b in s.books):
            self.gaps.add("missing_or_invalid_fx")
            return False
        return True

    def _equity(self) -> Decimal:
        return self.t.equity + sum((s.pnl() for s in self.slots.values()), ZERO)

    def _gross(self) -> Decimal:
        return sum((s.gross() for s in self.slots.values()), ZERO)

    def _sample(self, ms: int) -> None:
        equity = self._equity()
        self.peak = max(equity, self.peak)
        self.dd = max(self.dd, self.peak - equity)
        self.peak_gross = max(self.peak_gross, self._gross())
        if self.last_day_equity - equity >= self.t.loss:
            self.loss_latched = True
        if equity <= 0:
            self.incident = self.halted = True
        # Do not net unrelated instruments against each other.
        imbalance = sum((abs(sum(s.positions)) * s.books[HEDGE].mid_usd for s in self.slots.values()), ZERO)
        self.imbalance = max(self.imbalance, imbalance)
        if self.unpaired_start is not None:
            self.max_unpaired_ms = max(self.max_unpaired_ms, ms - self.unpaired_start)
        if not imbalance:
            self.unpaired_start = None
        elif self.unpaired_start is None:
            self.unpaired_start = ms

    def _close_day(self, ms: int) -> None:
        for s in self.slots.values():
            if any(s.positions):
                self._fresh(ms, s)
        pnl = {k: s.pnl() for k, s in self.slots.items()}
        by = {k: v - self.last[k] for k, v in pnl.items()}
        self.days.append(dict(day_ms=ms - DAY_MS, by_slot=by, net_usd=sum(by.values(), ZERO)))
        self.last = pnl
        self.last_day_equity = self._equity()
        self.loss_latched = False

    def _capacity(self, ms: int) -> int:
        while self.requests and self.requests[0] <= ms - 1000:
            self.requests.popleft()
        return self.t.orders - len(self.requests)

    def _submit(self, ms: int, s: Slot, phase: str) -> bool:
        if self._capacity(ms) == 0:
            self._risk(ms, s, "request_cap")
            return False
        self.requests.append(ms)
        self._event(ms, s, phase)
        return True

    def _legal(self, s: Slot, i: int, qty: Decimal, limit: Decimal) -> bool:
        return s.contracts[i].legal(qty, limit, s.books[i].fx, self.t.cap)

    def _plan(self, s: Slot, ms: int, d: int, qty: Decimal, closing: bool, timeout: bool, idx: int) -> bool:
        p, h = s.books
        limits = (p.limit(-d, s.slip), h.limit(d, s.slip))
        edge = s.crossed_edge(d, qty, limits)
        if not timeout and (edge is None or edge < (s.exit if closing else s.entry)):
            return False
        if not closing and s.entry_net_floor is not None:
            bounded = s.entry_limits(d, limits)
            if bounded is None:
                self._event(ms, s, "entry_net_edge_floor")
                return False
            limits = bounded
            if s.crossed_edge(d, qty, limits) is None:
                self._event(ms, s, "entry_bounded_depth")
                return False
        eligible = closing and not timeout
        bypass = eligible and edge is not None and edge >= 2
        regime = _regime(ms, *self.t.calendar)
        if regime == "unknown" and s.equity:
            self.gaps.add("calendar")
        target = s.equity and regime == "us_rth" and s.route == "arcus_trade_xyz"
        policy = eligible and not bypass and not (target and self.variant)
        if closing and not s.rooted and ms < self.t.entry_end and self.roots is not None:
            # Freeze before applying either route or filling an order.
            state = digest(
                dict(
                    positions=s.positions,
                    books=[
                        dict(
                            source=b.source,
                            bids=list(b.bids.items()),
                            asks=list(b.asks.items()),
                            fx=b.fx,
                            fx_ms=b.fx_ms,
                            used=sorted(b.consumed.items()),
                        )
                        for b in s.books
                    ],
                )
            )
            root = dict(
                slot=s.name,
                holding_segment=str(s.segment),
                opened_ms=s.opened,
                decision_ms=ms,
                available_ms=ms,
                state_digest=state,
                regime=regime,
                route=s.route,
                calendar_covered=regime != "unknown",
                eligible=eligible,
                timed_out=timeout,
                bypass=bypass,
                equity=s.equity,
                qty=abs(s.positions[PRIMARY]),
            )
            self.roots.append(Root(root, deepcopy(s), idx, list(self.requests)))
            s.rooted = True
        passive_px = s.passive_price(d, self.t.improve)
        passive = policy and self._legal(s, HEDGE, qty, passive_px)
        limit = passive_px if passive else limits[HEDGE]
        route = "post_only" if passive else "ioc"
        reason = "passive_infeasible" if policy and not passive else "policy"
        if not self._legal(s, HEDGE, qty, limit) or not self._legal(s, PRIMARY, qty, limits[PRIMARY]):
            route, reason = "none", "infeasible"
        self.trace.append(
            (
                ms,
                s.name,
                digest(
                    dict(
                        positions=s.positions,
                        route=route,
                        limit=limit,
                        qty=qty,
                        direction=d,
                        closing=closing,
                        limits=limits,
                    )
                ),
            )
        )
        if self.anchor and not self.first_route:
            self.first_route = route
            self.first_reason = reason
        if route == "none":
            self._event(ms, s, "infeasible")
            return False
        if self._capacity(ms) < (3 if passive else 2):
            self._event(ms, s, "throttle")
            return False
        if not closing:
            risk = qty * (max(p.mid_usd, limits[0] * p.fx) + max(h.mid_usd, limits[1] * h.fx))
            if self.loss_latched or self._gross() + risk > min(self.t.gross, self.t.leverage * self._equity()):
                self._event(ms, s, "entry_cap")
                return False
        self._submit(ms, s, "submitted")
        self._event(ms, s, route, limit=limit, qty=qty, closing=closing, direction=d)
        self.counts["exit_attempts" if closing else "entry_attempts"] += 1
        arrival = ms + self._delay(s, HEDGE, route).arrival_ms
        self.active = Order(s, closing, d, qty, limits, route, limit, ms, arrival)
        if self.anchor and not self.first_actual:
            if self.first_route != route or ms > self.start:
                self.gaps.add("first_submission_deferred")
            self.first_actual = route
        return True

    def _poll(self, s: Slot, ms: int, idx: int) -> None:
        if self.halted or ms < s.cooldown:
            return
        if self.active:
            self.counts["busy_polls"] += 1
            return
        if not self._fresh(ms, s):
            return
        pos = s.positions[PRIMARY]
        require(pos == -s.positions[HEDGE], "unpaired_state")
        if pos:
            self._plan(s, ms, 1 if pos > 0 else -1, min(s.clip, abs(pos)), True, ms - s.opened >= self.t.hold, idx)
        elif not self.anchor and ms < self.t.entry_end:
            if any(any(x.positions) and not self._fresh(ms, x) for x in self.slots.values()):
                self.counts["stale_entry_gate"] += 1
                return
            for d in (1, -1):
                if self._plan(s, ms, d, s.clip, False, False, idx):
                    break

    def _first_ack(self, o: Order, ms: int) -> None:
        if o.route == "post_only":
            self.wait.append((o.start, ms))
        if not self.first_checked:
            self.first_fill = o.filled
            self.first_checked = True
        if not o.filled:
            self._event(ms, o.slot, "zero_fill")
            self.active = None
            return
        self._event(ms, o.slot, "positive_first", filled=o.filled)
        self._next_slice(o, ms)

    def _next_slice(self, o: Order, ms: int) -> None:
        s = o.slot
        if not self._fresh(ms, s):
            self._risk(ms, s, "cannot_price_hedge")
            return
        p = s.books[PRIMARY]
        o.limit = p.limit(-o.direction, s.slip) if o.closing else o.limits[PRIMARY]
        if o.limit <= 0:
            self._risk(ms, s, "invalid_reprice")
            return
        remaining = o.filled - o.second_done
        cap = grid(self.t.cap / (o.limit * p.fx), p.contract.step, False)
        if cap <= 0:
            self._risk(ms, s, "cannot_size_hedge")
            return
        # Even step-aligned slices keep both ends above venue minimums.
        pieces = (remaining / cap).to_integral_value(rounding=ROUND_CEILING)
        if pieces > 64:
            self._risk(ms, s, "slice_budget")
            return
        size = grid(remaining / pieces, p.contract.step, True)
        minimum = grid(remaining / pieces, p.contract.step, False)
        if (
            remaining % p.contract.step
            or not self._legal(s, PRIMARY, size, o.limit)
            or not self._legal(s, PRIMARY, minimum, o.limit)
        ):
            self._risk(ms, s, "illegal_hedge_slice")
            return
        if not self._submit(ms, s, "hedge_submit"):
            return
        o.qty = size
        o.phase = "second"
        o.due = ms + self._delay(s, PRIMARY, "ioc").arrival_ms

    def _credit(
        self, slot: Slot, leg: int, ms: int, direction: int, qty: Decimal, value: Decimal, *, maker: bool
    ) -> None:
        cash, fee = slot.credit(leg, ms, direction, qty, value, maker=maker)
        if self.markouts:
            self.markouts.record(ms, slot, leg, direction * qty, cash, fee, maker=maker)

    def _timer(self, o: Order, ms: int) -> None:
        s = o.slot
        if o.phase == "first_ack":
            self._first_ack(o, ms)
        elif o.phase == "second_ack":
            if sum(s.positions) != 0:
                self._next_slice(o, ms)
            else:
                self.active = None
                self._event(ms, s, "closed" if not any(s.positions) else "balanced")
                if not any(s.positions):
                    s.cooldown = ms + self.t.cooldown
        elif o.phase == "cancel":
            s.cancelled.append((o.posted, ms, o.direction, o.limit))
            o.phase = "first_ack"
            o.due = ms + self._delay(s, HEDGE, "cancel").ack_ms
        elif o.phase == "resting":
            self._cancel(o, ms)
        else:
            if not self._fresh(ms, s):
                self.halted = True
                self.gaps.add("unknown_at_arrival")
                return
            first = o.phase == "first"
            i = HEDGE if first else PRIMARY
            b = s.books[i]
            d = o.direction if first else -o.direction
            if not self._legal(s, i, o.qty, o.limit):
                self._risk(ms, s, "illegal_at_arrival")
                return
            if first and o.route == "post_only":
                if d * (o.limit - b.touch(d)) >= 0:
                    self._event(ms, s, "post_only_reject")
                else:
                    # The sensitivity joins behind the entire displayed level:
                    # simulated earlier IOC consumption is not proof of priority.
                    queue = b.queue(d, o.limit, displayed=self.queue == RISK_AVERSE)
                    if queue is None and self.queue != "zero_ahead":
                        self.halted = True
                        self.gaps.add("unknown_queue")
                        return
                    o.queue = queue if self.queue != "zero_ahead" and queue is not None else ZERO
                    o.phase = "resting"
                    o.posted = ms
                    self._supervise(o, ms)
                    return
            else:
                filled, value = b.walk(d, o.qty, o.limit, consume=True)
                if filled:
                    self._credit(s, i, ms, d, filled, value, maker=False)
                    self._event(ms, s, "ioc_fill", leg=i, filled=filled, native=value)
                if first:
                    o.filled = filled
                else:
                    o.second_done += filled
                    if filled < o.qty:
                        self._risk(ms, s, "unmatched_hedge")
                        return
            o.phase = "first_ack" if first else "second_ack"
            o.due = ms + self._delay(s, i, o.route if first else "ioc").ack_ms

    def _cancel(self, o: Order, ms: int) -> None:
        if self._submit(ms, o.slot, "cancel"):
            o.cancel = ms
            o.phase = "cancel"
            o.due = ms + self._delay(o.slot, HEDGE, "cancel").arrival_ms

    def _supervise(self, o: Order, ms: int) -> None:
        if not self._fresh(ms, o.slot) or o.slot.edge_below_floor(o.direction, o.limit):
            self._cancel(o, ms)
            return
        o.due = min(
            o.posted + WAIT,
            *(b.source + self.t.entry_age + 1 for b in o.slot.books),
            *(b.fx_ms + self.t.fx_age + 1 for b in o.slot.books),
        )

    def _advance(self, ms: int) -> None:
        while not self.halted and self.active and self.active.due <= ms:
            due = self.active.due
            self._timer(self.active, due)
            self._sample(due)

    def _observe_queue(self, s: Slot, ms: int) -> None:
        o = self.active
        if not o or o.slot is not s or o.phase not in ("resting", "cancel"):
            return
        if o.phase == "cancel" and ms >= o.due:
            return
        book = s.books[HEDGE]
        visible = book.queue(o.direction, o.limit, displayed=True)
        if book.source <= o.posted or visible is None:
            # Priority at arrival is no longer supported, or the limit left
            # captured depth. Do not reseed from an assumed empty level.
            self.gaps.add("late_queue_book" if book.source <= o.posted else "unknown_queue")
            self.halted = True
            return
        o.observe_depth(book.source, visible)

    def _trade(self, s: Slot, ms: int, trade: dict) -> None:
        require(set(trade) == {"slot", "source_ms", "seq", "aggressor", "px", "qty"})
        source = natural(trade["source_ms"])
        seq = natural(trade["seq"])
        require(source <= ms and (s.last_seq is None or seq > s.last_seq), "trade_order")
        s.last_seq = seq
        aggressor = {"buy": 1, "sell": -1}[trade["aggressor"]]
        px, qty = price(trade["px"]), price(trade["qty"])
        spec = s.contracts[HEDGE]
        require(px % spec.tick == qty % spec.step == 0)
        # A late print whose exchange time overlaps an already closed
        # simulated order cannot retroactively change an earlier decision.
        index = bisect_right(s.cancelled, source, key=lambda x: x[0]) - 1
        if index >= 0:
            _, end, d, limit = s.cancelled[index]
            if source <= end and d == -aggressor and d * (px - limit) <= 0:
                self.gaps.add("ambiguous_print_at_cancel" if source == end else "late_cancel_print")
                self.halted = True
                return
        if self.queue == RISK_AVERSE:
            # A full fill may already have scheduled its hedge. Never rewrite
            # that timeline when an earlier execution is reported afterwards.
            index = bisect_right(s.filled_queues, source, key=lambda x: x[0]) - 1
            if index >= 0:
                _, end, d, limit = s.filled_queues[index]
                if source < end and d == -aggressor and d * (px - limit) <= 0:
                    self.gaps.add("queue_trade_regression")
                    self.halted = True
                    return
        o = self.active
        if not o or o.slot != s:
            return
        # Prints precede arrivals in a frame. This scheduling convention is
        # not evidence that a same-millisecond match preceded a resting order.
        if o.phase == "first" and o.route == "post_only" and source == o.due == ms:
            if o.direction * (o.limit - s.books[HEDGE].touch(o.direction)) < 0:
                self._ambiguous_arrival(o, aggressor, px)
            return
        if o.phase not in ("resting", "cancel") or source < o.posted:
            return
        if o.phase == "cancel" and ms >= o.due:
            # A millisecond tie cannot prove the cancel beat a marketable print.
            if source <= o.due and o.direction == -aggressor and o.direction * (px - o.limit) <= 0:
                self.gaps.add("ambiguous_print_at_cancel" if source == o.due else "late_cancel_print")
                self.halted = True
            return
        if source == o.posted:
            self._ambiguous_arrival(o, aggressor, px)
            return
        if o.direction == -aggressor and o.direction * (px - o.limit) < 0:
            self.gaps.add("unmodeled_through_trade")
            return
        risk_averse = self.queue == RISK_AVERSE
        if risk_averse and o.direction == -aggressor and px == o.limit and source < o.last_print:
            self.gaps.add("queue_trade_regression")
            self.halted = True
            return
        filled = o.print_qty(aggressor, px, qty, source=source if risk_averse else None)
        if not filled:
            return
        # A late fill cannot be charged against inventory already used for
        # settlement or valued with an FX observation from its future.
        if source // HOUR != ms // HOUR:
            self.gaps.update(("late_funding_print", "missing_funding"))
            if source // DAY_MS != ms // DAY_MS:
                self.gaps.add("late_day_print")
            self.halted = True
        if s.books[HEDGE].fx_ms > source:
            self.gaps.update(("late_fx_print", "missing_or_invalid_fx"))
            self.halted = True
        if self.halted:
            return
        if not self._fresh(ms, s):
            self.gaps.add("stale_maker_print")
            self.halted = True
            return
        self._credit(s, HEDGE, ms, o.direction, filled, o.limit * filled, maker=True)
        # Execution exposure begins at source, while the hedge and its
        # acknowledgement can only be scheduled once we learn of the fill.
        if self.unpaired_start is None or source < self.unpaired_start:
            self.unpaired_start = source
        o.filled += filled
        self._event(ms, s, "maker_fill", quantity=filled, px=o.limit)
        if o.cancel:
            self.counts["cancel_transit_fill"] += 1
        if o.filled == o.qty:
            if risk_averse:
                s.filled_queues.append((o.posted, source, o.direction, o.limit))
            o.phase = "first_ack"
            o.due = ms + self._delay(s, HEDGE, "post_only").ack_ms

    def _ambiguous_arrival(self, order: Order, aggressor: int, px: Decimal) -> None:
        if order.direction == -aggressor and order.direction * (px - order.limit) <= 0:
            self.gaps.add("ambiguous_print_at_arrival")

    def _fund(self, ms: int, events: dict) -> None:
        for k, rows in events.items():
            if k not in self.slots:
                continue
            slot = self.slots[k]
            require(isinstance(rows, list) and len(rows) == 2)
            for i, (rate, settled_mark, fx) in enumerate(rows):
                require(abs(amount(rate)) < 1 and price(settled_mark) > 0 and price(fx) > 0)
                if abs(price(fx) - 1) * BP > self.t.max_depeg:
                    self.gaps.add("missing_or_invalid_fx")
                flow = -slot.positions[i] * price(settled_mark) * price(fx) * amount(rate)
                slot.funding += flow
                if slot.positions[i]:
                    self._event(ms, slot, "funding", leg=i, usd=flow)

    def run(self) -> Arm:
        anchor = self.anchor
        first = anchor.frame if anchor else 0
        if anchor:
            s = self.slots[anchor.slot.name]
            self._poll(s, self.start, first)
            require(self.first_route, "missing_root_decision")
            first += 1
        for idx in range(first, len(self.t.frames)):
            frame = self.t.frames[idx]
            ms = frame["ms"]
            self._advance(ms - 1)
            # Fills at earlier timers still see the previous books. A horizon
            # exactly at this receipt uses the refreshed book, even at cutoff.
            if self.markouts and frame["books"]:
                self.markouts.settle_through(ms - 1)
            if anchor and not self.active and not any(self.slots[anchor.slot.name].positions):
                s = self.slots[anchor.slot.name]
                if (s.cancelled or s.filled_queues) and not self.halted:
                    for receipt, print_row in self.t.prints_from(s.name, ms):
                        self._trade(s, receipt, print_row)
                        if self.halted:
                            break
                break
            for k, pair in frame["books"].items():
                if k in self.slots:
                    self.slots[k].refresh(ms, pair)
                    if self.queue == RISK_AVERSE and not self.halted:
                        self._observe_queue(self.slots[k], ms)
            if ms == self.t.start:
                for slot in self.slots.values():
                    if any(slot.positions):
                        self._fresh(ms, slot)
            # At ties settle carry on the old inventory, then process prints
            # on previously resting orders, then newly arriving IOC/ALO.
            self._fund(ms, frame["funding"])
            self._sample(ms)
            for trade in frame["prints"]:
                k = trade["slot"]
                require(k in self.t.slots)
                if k in self.slots and not self.halted:
                    self._trade(self.slots[k], ms, trade)
                    self._sample(ms)
            self._advance(ms)
            if self.active and not self.halted and self.active.phase == "resting":
                self._supervise(self.active, ms)
            if ms > self.t.start and ms % DAY_MS == 0:
                self._close_day(ms)
            for k in frame["poll"]:
                if k in self.slots:
                    self._poll(self.slots[k], ms, idx)
        if self.markouts:
            self.markouts.settle_through(self.t.end)
        if self.active:
            self.gaps.add("unresolved_terminal")
            if self.active.route == "post_only" and self.active.phase in ("first", "resting", "cancel", "first_ack"):
                self.wait.append((self.active.start, self.t.end))
        return self

    def outcome(self) -> dict:
        root = self.anchor
        require(root is not None)
        assert root is not None
        s = self.slots[root.slot.name]
        return dict(
            root_digest=digest(root.row),
            planned_route=self.first_route,
            reason=self.first_reason,
            actual_route=self.first_actual or "no_submission",
            leg1_attempts=self.counts["exit_attempts"],
            first_attempt_filled=self.first_fill,
            open_qty=abs(s.positions[PRIMARY]),
            open_notional_usd=s.gross(),
            wait_intervals_ms=self.wait,
            position_observed_ms=self.t.end if s.opened else s.closed_at,
            terminal_complete=not self.active,
            valuation_ms=self.t.end,
            followed_through_ms=self.t.end,
            trade_cash_usd=s.cash,
            net_fee_expense_usd=s.fees,
            inventory_change_usd=s.mark() - s.initial_mark,
            funding_usd=s.funding,
            funding_complete="missing_funding" not in self.gaps,
            fx_complete="missing_or_invalid_fx" not in self.gaps,
        )

    def portfolio(self) -> dict:
        slots = list(self.slots.values())
        longest = max(max(s.longest, self.t.end - s.opened if s.opened else 0) for s in slots)
        net = self._equity() - self.t.equity
        require(sum((d["net_usd"] for d in self.days), ZERO) == net, "cash_bridge")
        return dict(
            start_ms=self.start,
            cutoff_ms=self.t.end,
            tape_digest=self.t.id,
            opening_equity_usd=self.t.equity,
            ending_equity_usd=self._equity(),
            days=self.days,
            safety_incident=self.incident,
            causal_verified=False,
            coverage_complete=not self.gaps,
            stateful_portfolio=True,
            fx_complete="missing_or_invalid_fx" not in self.gaps,
            funding_complete="missing_funding" not in self.gaps,
            all_costs_verified=False,
            risk_checks_complete=False,
            branch_trace_verified=False,
            max_drawdown_usd=self.dd,
            fill_markouts=self.markouts.report() if self.markouts and not self.gaps and not self.incident else None,
            peak_net_exposure_usd=self.imbalance,
            longest_unpaired_ms=None if self.halted else self.max_unpaired_ms,
            ending_open_notional_usd=self._gross(),
            longest_exposure_ms=longest,
            open_slots=sum(bool(s.opened) for s in slots),
            peak_gross_usd=self.peak_gross,
            gross_cash_usd=sum((s.cash for s in slots), ZERO),
            fees_usd=sum((s.fees for s in slots), ZERO),
            funding_usd=sum((s.funding for s in slots), ZERO),
            wait_union_ms=_duration(self.wait),
            inventory_change_usd=sum((s.mark() - s.initial_mark for s in slots), ZERO),
            trace_digest=digest({"commands": self.trace, "events": self.transitions}),
            counts=dict(self.counts),
            gaps=sorted(self.gaps),
        )


def _paired(t: Tape, roots: list[Root], queue: str) -> tuple[dict, set[str], bool]:
    outcomes: dict[str, list[dict]] = {"A": [], "B": []}
    sample: dict = dict(
        schema="pair_basis_exit_paths_v1",
        start_ms=t.start,
        cutoff_ms=t.end,
        tape_digest=t.id,
        roots=[r.row for r in roots],
        **outcomes,
        coverage_complete=True,
        causal_replay_verified=False,
    )
    gaps: set[str] = set()
    incident = False
    for root in roots:
        for key in ("A", "B"):
            arm = Arm(t, key == "B", queue, anchor=root).run()
            gaps.update(arm.gaps)
            incident |= arm.incident
            outcomes[key].append(arm.outcome())
    sample["coverage_complete"] = not gaps and not incident
    return sample, gaps, incident


def _scenario(t: Tape, queue: str, a: Arm, roots: list[Root]) -> dict:
    b = Arm(t, True, queue).run()
    paired, gaps, incident = _paired(t, roots, queue)
    incident |= a.incident or b.incident
    gaps.update(a.gaps | b.gaps)
    pa, pb = a.portfolio(), b.portfolio()
    first = None
    for x, y in zip(a.trace, b.trace, strict=False):
        if x != y:
            require(x[:2] == y[:2], "divergent_schedule_before_route")
            s = a.slots[x[1]]
            require(
                s.equity and s.route == "arcus_trade_xyz" and _regime(x[0], *t.calendar) == "us_rth",
                "unexpected_divergence",
            )
            first = x[0]
            break
    if first is None:
        require(pa == pb, "unexpected_branch")
    if not incident and not gaps:
        # The evidence reader independently checks cash coverage, eligibility,
        # paired root identity and whether the switch really occurred.
        comparison = compare_exit_paths(paired)
        gaps.update(comparison["reasons"])
    else:
        comparison = None
    delta = pb["ending_equity_usd"] - pa["ending_equity_usd"]
    return dict(
        queue=queue,
        policy_digest=digest({"model": "fixed_tick_v1", "queue": queue, "policy": t.model_digest}),
        portfolio_A=pa,
        portfolio_B=pb,
        paired=paired,
        comparison=comparison,
        safety_incident=incident,
        first_route_divergence_ms=first,
        model_delta_bp=delta * BP / t.equity
        if not incident and not gaps - {"unverified_replay", "no_observed_switch"}
        else None,
        gaps=sorted(gaps),
    )


def replay(data: dict) -> dict:
    """Produce private S2/S3-compatible components, without certifying source evidence."""
    return _run_replay(data)[0]


def _run_replay(
    data: dict, fixed_roots: list[Root] | None = None, *, queue_sensitivity: bool = False
) -> tuple[dict, list[Root]]:
    """Freeze the baseline state only for matched exits on the same frames."""
    with localcontext() as ctx:
        ctx.prec = 160
        t = Tape(data)
        roots: list[Root] = [] if fixed_roots is None else fixed_roots
        baseline = Arm(t, False, QUEUES[0], roots=roots if fixed_roots is None else None).run()
        queues = (*QUEUES, RISK_AVERSE) if queue_sensitivity else QUEUES
        scenarios = {q: _scenario(t, q, baseline if q == QUEUES[0] else Arm(t, False, q).run(), roots) for q in queues}
        incident = any(case["safety_incident"] for case in scenarios.values())
        report = dict(
            schema=QUEUE_SENSITIVITY if queue_sensitivity else "pair_basis_dual_replay_v1",
            tape_digest=t.id,
            synthetic=t.synthetic,
            scenarios=scenarios,
            complete=False,
            safety_incident=incident,
            live_authorized=False,
            status="STOP_RISK" if incident else "INCOMPLETE_EVIDENCE",
            reasons=["model_only", "no_independent_rust_parity", "unverified_market_coverage"],
        )
        return report, roots


def summary(data: dict) -> dict:
    """Only aggregates leave the offline process. Never emit slot, market or root identities."""
    return _summarize(replay(data))


def _summarize(report: dict) -> dict:
    for case in report["scenarios"].values():
        case["root_count"] = len(case.pop("paired")["roots"])
        case.pop("first_route_divergence_ms")
        for key in ("portfolio_A", "portfolio_B"):
            arm = case[key]
            if arm["gaps"] or arm["safety_incident"]:
                arm.pop("days")
                for field in ("ending_equity_usd", "gross_cash_usd", "fees_usd", "funding_usd", "inventory_change_usd"):
                    arm[field] = None
            else:
                arm["days"] = [{"net_usd": day["net_usd"]} for day in arm["days"]]
    return report


def queue_sensitivity(data: dict) -> dict:
    """Explicit offline wrapper. The forward replay keeps its two original queues."""
    require(data.keys() == {"schema", "tape"} and data["schema"] == QUEUE_SENSITIVITY)
    report, roots = _run_replay(data["tape"], queue_sensitivity=True)
    report["baseline_roots_digest"] = digest({"roots": [r.row for r in roots]})
    return _summarize(report)


def _cli(data: dict) -> dict:
    return queue_sensitivity(data) if data.get("schema") == QUEUE_SENSITIVITY else summary(data)


if __name__ == "__main__":
    raise SystemExit(run_stdin(_cli))
