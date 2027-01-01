"""Read-only projections of retained venue events. No order submission, signing or network access."""

from __future__ import annotations

import hashlib
from collections import defaultdict
from decimal import Decimal

if __package__:
    from .pair_basis_evidence import HEX64, label, natural, require
    from .pair_basis_journal import ORDER
    from .pair_basis_queue_calibration import _decimal
    from .pair_basis_queue_join import _fields
else:
    from pair_basis_evidence import HEX64, label, natural, require
    from pair_basis_journal import ORDER
    from pair_basis_queue_calibration import _decimal
    from pair_basis_queue_join import _fields


def _side(value: str, arcus: bool) -> str:
    return ({"BUY": "buy", "SELL": "sell"} if arcus else {"B": "buy", "A": "sell"})[value]


def _order_fields(payload, arcus):
    # Same required fields as ArcusWsOrder and HL LocatedOrder. No inferred
    # acceptance from a later fill and no invented cancel time from a request.
    if arcus:
        raw = payload
        _fields(
            raw,
            "clientId marketId side price originalSize remainingSize orderId createdAt updatedAt status "
            "timeInForce reduceOnly",
        )
        require(raw["timeInForce"] == "ALO" and raw["reduceOnly"] is True)
        status = {
            "OPEN": "open",
            "PARTIALLY_FILLED": "partial",
            "CANCELED": "canceled",
            "REJECTED": "rejected",
            "FILLED": "filled",
        }[raw["status"]]
        market = natural(raw["marketId"], zero=True)
        wire, oid = label(raw["clientId"]), raw["orderId"]
        if oid is not None:
            label(oid)
        price, qty, remaining = raw["price"], raw["originalSize"], raw["remainingSize"]
        created, at = natural(raw["createdAt"]), natural(raw["updatedAt"])
    else:
        _fields(payload, "order status statusTimestamp")
        raw = payload["order"]
        _fields(raw, "coin side limitPx origSz sz oid cloid timestamp")
        status = payload["status"]
        require(status in ("open", "filled", "canceled", "rejected", "badAloPxRejected"))
        if status == "badAloPxRejected":
            status = "rejected"
        market = label(raw["coin"])
        wire = label(raw["cloid"]).lower()
        oid = str(natural(raw["oid"])) if raw["oid"] is not None else None
        price, qty, remaining = raw["limitPx"], raw["origSz"], raw["sz"]
        created, at = 1000 * natural(raw["timestamp"]), 1000 * natural(payload["statusTimestamp"])
    require(created <= at and (oid is not None or status == "rejected"))
    return wire, oid, market, _side(raw["side"], arcus), price, qty, remaining, created, at, status


def _private_binding(row, market, *, fill):
    fields = "venue scope raw"
    if row["venue"] == "arcus":
        if fill:
            fields += " matches"
        for name in ("native_seq", "batch_seq"):
            if name in row:
                fields += " " + name
        if "market_sha256" in row:
            fields += " market_sha256"
            require(row["market_sha256"] == hashlib.sha256(market.encode()).hexdigest())
    _fields(row, fields)


class Lifecycle:
    """Bind an independently observed dispatch to a venue-native admission and terminal."""

    def __init__(self, stamps, split, end):
        self.stamps = stamps
        self.split = split
        self.end = end
        self.sent = {}
        self.opened = {}
        self.terminal = {}
        self.owners = {}
        self.term_us = {}
        self.last_fill = defaultdict(int)
        self.partials = defaultdict(list)
        self.totals = defaultdict(Decimal)
        self.checkpoints = defaultdict(set)
        self.arcus_market_ids = {}
        self.arcus_market_names = {}
        self.arcus_fills = set()
        self.prints = {}
        self.used = set()

    def bind_arcus_market(self, name, mid):
        require(self.arcus_market_ids.setdefault(name, mid) == mid < 2**16)
        require(self.arcus_market_names.setdefault(mid, name) == name)

    def dispatch(self, now: int, row: dict):
        _fields(row, "client_id symbol primary_scope hedge_scope venue market market_id side qty price reduce_only tif")
        cid = label(row["client_id"])
        match = ORDER.fullmatch(cid)
        require(match is not None and match[5] == "p" and row["tif"] == "post_only" and row["reduce_only"] is True)
        require(row["venue"] in ("arcus", "trade_xyz", "entropy", "hyperliquid"))
        scope = row["primary_scope" if match and match[4] == "p" else "hedge_scope"]
        require(HEX64.fullmatch(scope) and int(scope, 16))
        arcus = row["venue"] == "arcus"
        if arcus:
            mid = natural(row["market_id"], zero=True)
            self.bind_arcus_market(label(row["market"]), mid)
        wire = cid if arcus else "0x" + hashlib.sha256(cid.encode()).hexdigest()[:32]
        key = row["venue"], scope, wire
        start, _ = self.stamps[cid]
        require(start // 1_000_000 <= now < (self.split if start // 1_000_000 < self.split else self.end))
        require(key not in self.sent and _decimal(row["qty"]) > 0 and _decimal(row["price"]) > 0)
        self.sent[key] = now, {k: v for k, v in row.items() if k not in ("reduce_only", "tif")}

    def order(self, now: int, row: dict):
        venue, scope = row["venue"], row["scope"]
        arcus = venue == "arcus"
        wire, oid, market, side, px, qty, rem, created, at, status = _order_fields(row["raw"], arcus)
        key = venue, scope, wire
        sent, req = self.sent[key]
        _private_binding(row, req["market"], fill=False)
        cid = req["client_id"]
        require(cid not in self.terminal and sent <= created // 1000 <= at // 1000 <= now)
        require(req["market_id" if arcus else "market"] == market and req["side"] == side)
        require(_decimal(px) == _decimal(req["price"]) and _decimal(qty) == _decimal(req["qty"]))
        size, left = _decimal(qty), _decimal(rem)
        require(0 <= left <= size)
        if status == "open" and cid not in self.opened:
            require(left == size)
            self.opened[cid] = oid, created, at, now
            return
        if status == "rejected":
            require(cid not in self.opened and left == size)
            arrival = at
        else:
            known, start, arrival, seen = self.opened[cid]
            require(oid == known and created == start and arrival < at and seen <= now)
            prior_at, prior_fill = self.partials[cid][-1] if self.partials[cid] else (arrival, 0)
            require(prior_at < at and size - left >= prior_fill)
            if status == "partial" or (status == "open" and not arcus):
                require(0 < left < size and size - left > prior_fill)
                self.partials[cid].append((at, size - left))
                return
            require((status == "filled" and not left) or (status == "canceled" and left > 0))
        if oid is not None:
            owner = (venue, scope, oid)
            require(owner not in self.owners)
            self.owners[owner] = wire, cid
        intent_ns, terminal_ns = self.stamps[cid]
        self.term_us[cid] = at
        self.terminal[cid] = dict(
            req,
            order_id=oid,
            intent_ns=intent_ns,
            terminal_ns=terminal_ns,
            admission="rejected" if status == "rejected" else "resting",
            arrival_ms=arrival // 1000,
            terminal_ms=at // 1000,
            observed_ms=now,
            cancel_ms=at // 1000 if status == "canceled" else None,
            filled_qty=format(size - left, "f"),
            window_digest=None,
        )

    def trade(self, now: int, venue, market, raw):
        """Retain the native print identity and microseconds until all private matches are checked."""
        arcus = venue == "arcus"
        if arcus:
            _fields(raw, "tradeId marketId marketDisplayName timestamp side price size")
            require(label(raw["marketDisplayName"]) == market)
            mid = natural(raw["marketId"], zero=True)
            self.bind_arcus_market(market, mid)
            tid, at = label(raw["tradeId"]), natural(raw["timestamp"])
            px, qty = raw["price"], raw["size"]
        else:
            _fields(raw, "tid time coin px sz side")
            require(label(raw["coin"]) == market)
            mid = None
            tid, at = str(natural(raw["tid"])), natural(raw["time"]) * 1000
            px, qty = raw["px"], raw["sz"]
        side = _side(raw["side"], arcus)
        key = (venue, market, tid)
        require(key not in self.prints and _decimal(px) > 0 and _decimal(qty) > 0)
        self.prints[key] = mid, at, side, _decimal(px), _decimal(qty), now
        return dict(kind="trade", trade_id=tid, source_ms=at // 1000, aggressor=side, px=px, qty=qty), at

    def fill(self, now: int, row: dict, slots: dict):
        """Do not use coincident price or millisecond volume as the proof of a private match."""
        venue, scope, raw = row["venue"], row["scope"], row["raw"]
        arcus = venue == "arcus"
        if arcus:
            fields = "tradeId orderId clientId marketId side size price role createdAt"
            for name in ("originalSize", "remainingSize"):
                if name in raw:
                    fields += " " + name
            _fields(raw, fields)
            require(raw["role"] == "MAKER")
            oid, fid = label(raw["orderId"]), label(raw["tradeId"])
            at, px, qty = natural(raw["createdAt"]), raw["price"], raw["size"]
            require((scope, fid) not in self.arcus_fills)
            self.arcus_fills.add((scope, fid))
            matches = row["matches"]
            require(isinstance(matches, list) and matches)
        else:
            _fields(raw, "tid time oid cloid coin side px sz crossed")
            require(raw["crossed"] is False)
            oid, fid = str(natural(raw["oid"])), str(natural(raw["tid"]))
            at, px, qty = natural(raw["time"]) * 1000, raw["px"], raw["sz"]
            matches = [fid]
        wire, cid = self.owners[venue, scope, oid]
        order = self.terminal[cid]
        _private_binding(row, order["market"], fill=True)
        require(order["admission"] == "resting" and wire == (raw["clientId"] if arcus else label(raw["cloid"]).lower()))
        market, side = order["market"], _side(raw["side"], arcus)
        if arcus:
            require(natural(raw["marketId"], zero=True) == order["market_id"])
        else:
            require(raw["coin"] == market)
        require(self.last_fill[cid] <= at <= self.term_us[cid])
        self.last_fill[cid] = at
        # Matches can arrive beyond the replay tail. An on-grid fill total
        # cannot establish that each constituent public print was on-grid.
        identity = ORDER.fullmatch(cid)
        require(identity is not None)
        leg = "primary" if identity and identity[4] == "p" else "hedge"
        step = _decimal(slots[order["symbol"]][leg]["step"])
        require(step > 0)
        total = 0
        for match in matches:
            key = (venue, market, label(match))
            mid, stamp, aggressor, price, size, available = self.prints[key]
            require(key not in self.used and stamp == at and aggressor != side and price == _decimal(px))
            require(size % step == 0)
            require(available < (self.split if order["arrival_ms"] < self.split else self.end))
            if arcus:
                require(mid == order["market_id"])
            total += size
            self.used.add(key)
        require(total == _decimal(qty))
        if arcus:
            # Arrival order is the attested channel order. Never reorder
            # same-time fills to manufacture a consistent remaining balance.
            original = _decimal(order["qty"])
            if "originalSize" in raw:
                require(_decimal(raw["originalSize"]) == original)
            if "remainingSize" in raw:
                require(_decimal(raw["remainingSize"]) == original - self.totals[cid] - total)
        self.totals[cid] += total
        self.checkpoints[cid].add((at, self.totals[cid]))
        return dict(
            client_id=cid,
            order_id=oid,
            venue=venue,
            market=market,
            scope=scope,
            side=side,
            fill_id=fid,
            qty=qty,
            price=px,
            maker=True,
            source_ms=at // 1000,
            observed_ms=now,
        )

    def check(self):
        require(self.terminal.keys() == self.stamps.keys() and len(self.sent) == len(self.stamps))
        for cid, row in self.terminal.items():
            require(all(point in self.checkpoints[cid] for point in self.partials[cid]))
            if _decimal(row["qty"]) == _decimal(row["filled_qty"]):
                require(self.last_fill[cid] == self.term_us[cid])
