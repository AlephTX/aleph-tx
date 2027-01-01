"""Ingest one independently sequenced, pre-scoped JSONL pipe. No signing, sockets or order actions."""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import select
import stat
import sys
import time
from collections.abc import Iterator
from contextlib import contextmanager
from decimal import Decimal
from fractions import Fraction
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from . import pair_basis_queue_sources as sources
    from .pair_basis_evidence import _unique, canonical, label, natural, require
    from .pair_basis_journal import ORDER
    from .pair_basis_queue_calibration import _decimal
    from .pair_basis_queue_join import _fields
    from .pair_basis_queue_wire import _order_fields, _side
else:
    import pair_basis_queue_sources as sources
    from pair_basis_evidence import _unique, canonical, label, natural, require
    from pair_basis_journal import ORDER
    from pair_basis_queue_calibration import _decimal
    from pair_basis_queue_join import _fields
    from pair_basis_queue_wire import _order_fields, _side

BASE = "role collector observed_ms seqs "
BOUNDARY = "type role collector plan_sha256 "
VENUES = ("arcus", "hyperliquid", "trade_xyz", "entropy")
ORDER_ARRAYS = {"orders", "orderUpdates", "updates", "data"}
WRAPPERS = ORDER_ARRAYS | {"order", "fill", "fills", "openOrders", "recentClosedOrders"}
# Execution identity and constraints belong to a single order or fill.
# A conflicting envelope must not project to the same bytes as a clean row.
ARCUS_PRIVATE_FIELDS = {
    "clientId",
    "orderId",
    "tradeId",
    "role",
    "status",
    "side",
    "price",
    "size",
    "createdAt",
    "updatedAt",
    "cancelReason",
    "rejectionReason",
    "state",
    "liquidation",
    "positionEffect",
    "originalSize",
    "remainingSize",
    "reduceOnly",
    "timeInForce",
}


def _registration(root: Path, registration: Path, authority: Path):
    require(root.is_absolute() and root.resolve() == root and root.is_dir())
    st = root.stat()
    require(st.st_uid == os.geteuid() and not st.st_mode & 0o077)
    require(not registration.is_relative_to(root) and not authority.is_relative_to(root))
    files = tuple(sources._private(p, sources.LIMIT) for p in (root / "plan.json", registration, authority))
    (_, raw), (_, signed), (_, key) = files
    require(len(key) == 65)
    anchor = sources._check_id(key[:-1].decode("ascii"))
    plan = sources.parse_plan(raw)
    require(
        natural(plan["frozen_ms"]) <= natural(plan["start_ms"]) < natural(plan["split_ms"]) < natural(plan["end_ms"])
    )
    for name in ("horizon_ms", "max_book_age_ms", "max_delivery_ms", "min_days", "min_resting"):
        natural(plan[name])
    require(isinstance(plan["slots"], dict) and plan["slots"])
    require(plan["collectors"].keys() == set(sources.ROLES))
    envelope = sources._decode(signed)
    _fields(envelope, "assignment signature")
    assignment = envelope["assignment"]
    require(assignment == sources.assignment(plan, assignment))
    natural(assignment["frozen_ms"])
    require(assignment["plan_sha256"] == sources._sha(raw))
    sources._check_id(assignment["portfolio_sha256"])
    identities = [anchor, assignment["journal_collector"], assignment["reviewer"], *plan["collectors"].values()]
    require(len({sources._check_id(k) for k in identities}) == len(identities))
    sources._verify(anchor, envelope["signature"], assignment)
    return plan, assignment["plan_sha256"], (st.st_dev, st.st_ino, files)


def _pick(item, keys):
    # Copy only scalars. Never persist nested account metadata, users, fees or transport fields.
    require(isinstance(item, dict) and item.get("isSnapshot", False) is False and "error" not in item)
    result = {k: item[k] for k in keys.split()}
    # Arcus allows numeric price/size fields and decimal strings for microsecond clocks.
    for k, value in result.items():
        if k in ("price", "originalSize", "remainingSize", "size") and isinstance(value, Decimal):
            result[k] = format(value, "f")
        if k in ("createdAt", "updatedAt") and isinstance(value, str):
            require(value.isascii() and value.isdecimal())
            result[k] = natural(int(value))
    require(all(type(v) in (int, str, bool, type(None)) for v in result.values()))
    return result


def _batch(payload, arcus, orders):
    """Reject ambiguous wrappers before dropping surplus fields from the wire."""
    if isinstance(payload, dict):
        keys = WRAPPERS.intersection(payload)
        if arcus and not keys:
            payload = [payload]
        else:
            (key,) = keys
            if arcus:
                require(ARCUS_PRIVATE_FIELDS.isdisjoint(payload))
            if arcus and key == ("order" if orders else "fill"):
                payload = [payload[key]]
            else:
                require(key in ORDER_ARRAYS if orders and arcus else key == ("orders" if orders else "fills"))
                payload = payload[key]
    require(isinstance(payload, list) and payload)
    if arcus:
        # Apply the same rules to single updates and every batch member.
        # A fill carries both IDs, an order carries only the order ID.
        for item in payload:
            require(isinstance(item, dict) and WRAPPERS.isdisjoint(item))
            require("orderId" in item and ("tradeId" in item) != orders)
            require(not orders or "role" not in item)
    return payload


def _trade(raw, arcus, observed):
    _side(raw["side"], arcus)
    if arcus:
        label(raw["tradeId"])
        require(natural(raw["marketId"], zero=True) < 2**16)
        price, size = raw["price"], raw["size"]
        stamp = natural(raw["createdAt"] if "createdAt" in raw else raw["timestamp"]) // 1000
    else:
        label(raw["coin"])
        natural(raw["tid"])
        price, size = raw["px"], raw["sz"]
        stamp = natural(raw["time"])
    require(_decimal(price) > 0 and _decimal(size) > 0 and 0 < stamp <= observed)


def _arcus_execution(item):
    # A maker can be the counterparty of an ADL. Do not treat that as
    # ordinary queue depletion, or persist the liquidation account metadata.
    require(item.get("liquidation") is None)
    require(item.get("reduceOnly", True) is True and item.get("timeInForce", "ALO") == "ALO")
    effect = item.get("positionEffect")
    if effect is not None:
        require(effect == {"BUY": "CLOSE_SHORT", "SELL": "CLOSE_LONG"}[item["side"]])


def _arcus_fill(item):
    # Order states have no place in the independent userFills projection.
    require(item.get("status") is None and item.get("state") is None)
    require(item.get("rejectionReason") is None and item.get("cancelReason") is None)
    # These native fields can arrive independently. Preserve each present
    # amount until the join can compare it with the order and every slice.
    fields = "tradeId orderId clientId marketId side size price role createdAt"
    for key in ("originalSize", "remainingSize"):
        if item.get(key) is not None:
            fields += " " + key
    raw = _pick(item, fields)
    left = _decimal(raw.get("remainingSize", 0))
    if "originalSize" in raw:
        require(Fraction(_decimal(raw["size"])) + Fraction(left) <= _decimal(raw["originalSize"]))
    return raw


def _arcus_order(item):
    # Match order_reason_consistent before stripping exchange-only fields.
    # A modify cancels and replaces the same OID. Its first leg is not final.
    raw = _pick(
        item,
        "clientId marketId side price originalSize remainingSize orderId createdAt updatedAt status "
        "timeInForce reduceOnly",
    )
    status = raw["status"]
    rejection = item.get("rejectionReason")
    if rejection is not None:
        # Rejected amendments and cancellations say nothing about admission.
        require(status == "REJECTED" and rejection in ("POST_ONLY_WOULD_CROSS", "REDUCE_ONLY_WOULD_INCREASE"))
    if item.get("positionEffect") is not None:
        require(_decimal(raw["remainingSize"]) < _decimal(raw["originalSize"]))
    reason = item.get("cancelReason")
    require(reason is None or (reason == "MARKET_HALTED" and status == "CANCELED"))
    state = item.get("state", status)
    if status == "OPEN" and state == "PARTIALLY_FILLED":
        # Only ALO reaches the lifecycle join. OPEN alone cannot attest a
        # partial. The join checks the cumulative amount against maker fills.
        raw["status"] = state
    else:
        require(state == status)
    return raw


# HL-family orders carry optional constraints at the order itself. A fill
# can also state its position effect. Validate before the privacy projection.
HL_EXECUTION_FIELDS = {
    "reduceOnly",
    "tif",
    "orderType",
    "isTrigger",
    "isPositionTpsl",
    "dir",
    "startPosition",
    "crossed",
    "liquidation",
    "twapId",
}


def _hl_execution(item, *, fill):
    require(item.get("liquidation") is None and item.get("twapId") is None)
    require(item.get("reduceOnly", True) is True and item.get("tif", "Alo") in ("Alo", "ALO"))
    require(item.get("orderType", "Limit") == "Limit")
    require(item.get("isTrigger", False) is False and item.get("isPositionTpsl", False) is False)
    require(item.get("crossed", False) is False)
    if not fill:
        require("dir" not in item and "startPosition" not in item)
        return
    close = {"B": "Close Short", "A": "Close Long"}[item["side"]]
    require(item.get("dir", close) == close)
    if "startPosition" in item:
        # A zero position, increasing its magnitude or crossing flat cannot
        # be a reduce-only execution. Compare magnitudes without rounding.
        position = item["startPosition"]
        require(type(position) in (str, int))
        text = str(position)
        require(text.startswith("-") == (item["side"] == "B"))
        require(_decimal(text.removeprefix("-")) >= _decimal(item["sz"]) > 0)


def _arcus_market(frame, payload, items):
    # orders and userFills channel_data are per-market even when subscribing
    # without a filter. Never retain the private subscription identifier.
    ids = {natural(item["marketId"], zero=True) for item in items}
    require(len(ids) == 1 and max(ids) < 2**16)
    names = {label(item[k]) for item in items for k in ("market", "marketDisplayName") if k in item}
    for layer in (frame, payload):
        if isinstance(layer, dict):
            if "marketId" in layer:
                require(natural(layer["marketId"], zero=True) in ids)
            for key in ("market", "marketDisplayName"):
                if key in layer:
                    names.add(label(layer[key]))
    require(len(names) <= 1)
    # Bind any explicit public market name to the dispatch in Lifecycle.
    # Never use the private subscription ID or expose surplus frame fields.
    return sources._sha(names.pop().encode()) if names else None


def _sequence(value):
    # Arcus private updates can carry decimal strings, including on individual rows.
    if isinstance(value, str):
        require(value.isascii() and value.isdecimal() and len(value) <= 20)
        value = int(value)
    return natural(value)


def _private(row, arcus, payload, channel):
    orders = row["role"] == "orders"
    require(channel == (("orders" if arcus else "orderUpdates") if orders else "userFills"))
    needs_matches = arcus and not orders
    _fields(row, BASE + "venue frame scope" + (" matches" if needs_matches else ""))
    scope = sources._check_id(row["scope"])
    if arcus:
        require(ARCUS_PRIVATE_FIELDS.isdisjoint(row["frame"]) and WRAPPERS.isdisjoint(row["frame"]))
    else:
        for layer in (row["frame"], payload):
            if isinstance(layer, dict):
                require(HL_EXECUTION_FIELDS.isdisjoint(layer))
    items = _batch(payload, arcus, orders)
    market_digest = _arcus_market(row["frame"], payload, items) if arcus else None
    batch = set()
    if arcus:
        # Do not treat a batch watermark as an individual order/fill counter.
        for layer in (row["frame"], payload):
            if isinstance(layer, dict):
                if "sequenceNumber" in layer and layer is not items[0]:
                    batch.add(_sequence(layer["sequenceNumber"]))
                if "lastSequenceId" in layer:
                    batch.add(_sequence(layer["lastSequenceId"]))
        require(len(batch) <= 1)
    if needs_matches:
        require(isinstance(row["matches"], list) and len(row["matches"]) == len(items))
    for i, item in enumerate(items):
        entry = dict(venue=row["venue"], scope=scope)
        if arcus:
            _arcus_execution(item)
            if "sequenceNumber" in item:
                entry["native_seq"] = _sequence(item["sequenceNumber"])
            if batch:
                entry["batch_seq"] = next(iter(batch))
            if market_digest is not None:
                entry["market_sha256"] = market_digest
        else:
            _hl_execution(item, fill=not orders)
            if orders:
                _hl_execution(item["order"], fill=False)
        if orders:
            if arcus:
                raw = _arcus_order(item)
            else:
                raw = _pick(item, "status statusTimestamp")
                raw["order"] = _pick(item["order"], "coin side limitPx origSz sz oid cloid timestamp")
            _, _, _, _, price, qty, left, _, at, status = _order_fields(raw, arcus)
            original, remainder = _decimal(qty), _decimal(left)
            require(_decimal(price) > 0 and original > 0 and 0 <= remainder <= original)
            require((status == "filled") == (remainder == 0))
            require(status != "rejected" or remainder == original)
            require(not arcus or status != "open" or remainder == original)
            require(status != "partial" or remainder < original)
            require(0 < at // 1000 <= row["observed_ms"])
        elif arcus:
            raw = _arcus_fill(item)
            require(raw["role"] == "MAKER" and label(raw["orderId"]) and label(raw["clientId"]))
            matches = row["matches"][i]
            require(isinstance(matches, list) and matches and len({label(m) for m in matches}) == len(matches))
            entry["matches"] = matches
        else:
            raw = _pick(item, "tid time oid cloid coin side px sz crossed")
            require(raw["crossed"] is False and natural(raw["oid"]) and label(raw["cloid"]))
        if not orders:
            _trade(raw, arcus, row["observed_ms"])
        yield dict(entry, raw=raw)


def _levels(rows, arcus, *, asks):
    require(isinstance(rows, list) and 0 < len(rows) <= 128)
    levels, previous = [], None
    for item in rows:
        if arcus:
            require(isinstance(item, list) and len(item) == 2)
            px, qty = item
        else:
            px, qty = item["px"], item["sz"]
            natural(item["n"])
        value = _decimal(px)
        require(value > 0 and _decimal(qty) > 0)
        if previous is not None:
            require(value > previous if asks else value < previous)
        levels.append([px, qty])
        previous = value
    return levels


def _public_market(frame, item):
    market = label(frame["id"])
    ids = set()
    for layer in (frame, item):
        for field in ("market", "marketDisplayName"):
            if field in layer:
                require(layer[field] == market)
        if "marketId" in layer:
            ids.add(natural(layer["marketId"], zero=True))
    require(len(ids) <= 1 and (not ids or max(ids) < 2**16))
    return market, next(iter(ids), None)


def _market(row, arcus, payload, channel):
    frame = row["frame"]
    if channel == "trades":
        _fields(row, BASE + "venue frame")
        require(isinstance(payload, list) and payload)
        if arcus:
            # One Arcus batch represents one taker match, possibly many fills.
            require(len({item.get("sequenceNumber") for item in payload}) == 1)
        for item in payload:
            if arcus:
                raw = _pick(item, "tradeId marketId marketDisplayName timestamp side price size")
                if "sequenceNumber" in item:
                    raw["sequenceNumber"] = natural(item["sequenceNumber"])
                market, _ = _public_market(frame, item)
            else:
                raw = _pick(item, "tid time coin px sz side")
                market = label(raw["coin"])
            _trade(raw, arcus, row["observed_ms"])
            yield dict(venue=row["venue"], market=market, kind="trade", raw=raw)
        return
    _fields(row, BASE + "venue frame fx_ms fx_usd")
    require(channel == ("l2Orderbook" if arcus else "l2Book"))
    for obj in (frame, payload):
        require(all(obj.get(key) is None for key in ("sigFigs", "roundStep", "nSigFigs", "mantissa")))
    mid = None
    if arcus:
        market, mid = _public_market(frame, payload)
        stamp = natural(payload["timestamp"]) // 1000
        bids, asks = payload["bids"], payload["asks"]
    else:
        market, stamp = label(payload["coin"]), natural(payload["time"])
        bids, asks = payload["levels"]
    require(0 < stamp <= row["observed_ms"] and natural(row["fx_ms"]) <= row["observed_ms"])
    require(_decimal(row["fx_usd"]) > 0)
    bids, asks = _levels(bids, arcus, asks=False), _levels(asks, arcus, asks=True)
    require(_decimal(bids[0][0]) < _decimal(asks[0][0]))
    book = dict(source_ms=stamp, bids=bids, asks=asks, fx_ms=row["fx_ms"], fx_usd=row["fx_usd"])
    if arcus:
        if mid is not None:
            book["marketId"] = mid
        for field in ("lastSequenceId", "globalSequenceId"):
            if field in payload:
                book[field] = natural(payload[field], zero=field == "lastSequenceId")
    yield dict(venue=row["venue"], market=market, kind="book", raw=book)


def _project(row) -> Iterator[dict]:
    if row["role"] == "dispatch":
        _fields(row, BASE + "data")
        data = row["data"]
        _fields(
            data, "client_id symbol primary_scope hedge_scope venue market market_id side qty price reduce_only tif"
        )
        match = ORDER.fullmatch(data["client_id"])
        require(match is not None and match[5] == "p" and data["tif"] == "post_only" and data["reduce_only"] is True)
        require(data["venue"] in VENUES and data["side"] in ("buy", "sell"))
        sources._check_id(data["primary_scope"])
        sources._check_id(data["hedge_scope"])
        limit = 2**16 if data["venue"] == "arcus" else 2**32
        require(label(data["symbol"]) and label(data["market"]) and natural(data["market_id"], zero=True) < limit)
        require(_decimal(data["qty"]) > 0 and _decimal(data["price"]) > 0)
        yield data
        return
    frame = row["frame"]
    require(row["venue"] in VENUES)
    arcus = row["venue"] == "arcus"
    require(("data" if arcus else "contents") not in frame)
    require(frame["type"] == "channel_data" if arcus else "type" not in frame)
    payload = frame["contents" if arcus else "data"]
    for obj in (frame, payload):
        if isinstance(obj, dict):
            require(obj.get("isSnapshot", False) is False and "error" not in obj)
    project = _market if row["role"] == "market" else _private
    yield from project(row, arcus, payload, frame["channel"])


def _decimal_token(text):
    value = Decimal(text)
    require(value.is_finite() and -40 <= value.adjusted() <= 40 and len(value.as_tuple().digits) <= 80)
    return value


def _read(stream):
    line = stream.readline(sources.LIMIT + 1)
    require(len(line) <= sources.LIMIT and line.endswith(b"\n"))
    row = json.loads(
        line.decode("utf-8"), object_pairs_hook=_unique, parse_float=_decimal_token, parse_constant=_decimal_token
    )
    require(isinstance(row, dict))
    return row


def _now():
    return time.time_ns() // 1_000_000


def _mono_ms():
    return time.monotonic_ns() // 1_000_000


class _ControlledPipe(io.RawIOBase):
    """One monotonic budget covers the whole input, including partial lines and EOF."""

    def __init__(self, stream, plan):
        super().__init__()
        self.stream = stream
        self.poller = select.poll()
        self.poller.register(stream.fileno(), select.POLLIN)
        self.wall = _now()
        self.offset = self.wall - _mono_ms()
        self.until = plan["start_ms"]
        self.delay = plan["max_delivery_ms"]
        self.finish = plan["end_ms"] + self.delay
        require(self.wall <= self.until)

    def readable(self):
        return True

    def readinto(self, buffer):
        # A readable pipe need not contain a complete line. Nonblocking reads
        # also preserve bytes already prefetched by the caller's binary stream.
        while True:
            remaining = self.until - self.offset - _mono_ms()
            if remaining < 0:
                raise TimeoutError
            count = self.stream.readinto(buffer)
            if count is not None:
                return count
            if not self.poller.poll(min(remaining + 1, 60_000)) and remaining < 60_000:
                raise TimeoutError

    def received(self):
        wall, projected = _now(), self.offset + _mono_ms()
        require(self.wall <= wall <= self.until and projected <= self.until)
        require(abs(wall - projected) <= self.delay)
        self.wall, self.until = wall, self.finish
        return wall


@contextmanager
def _input(stream, plan):
    if plan["origin"] == "synthetic":
        yield stream, None
        return
    fd = stream.fileno()
    require(stat.S_ISFIFO(os.fstat(fd).st_mode))
    blocking = os.get_blocking(fd)
    os.set_blocking(fd, False)
    try:
        clock = _ControlledPipe(stream, plan)
        with io.BufferedReader(clock) as reader:
            yield reader, clock
    finally:
        os.set_blocking(fd, blocking)


@contextmanager
def _directory(root, frozen):
    # Keep writes attached to the verified directory across long pipe waits.
    directory = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        st = os.fstat(directory)
        require((st.st_dev, st.st_ino) == frozen[:2] and not st.st_mode & 0o077)
        yield directory
    finally:
        os.close(directory)


def _exclusive(directory, target):
    flags = os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
    return os.fdopen(os.open(target.with_suffix(".partial").name, flags, 0o600, dir_fd=directory), "w+b")


def _publish(directory, file, target, expected):
    file.flush()
    os.fsync(file.fileno())
    file.seek(0)
    require(hashlib.file_digest(file, "sha256").hexdigest() == expected)
    partial = target.with_suffix(".partial").name
    st = os.fstat(file.fileno())
    require(st.st_nlink == 1 and st.st_uid == os.geteuid() and not st.st_mode & 0o077)
    require(os.path.samestat(st, os.stat(partial, dir_fd=directory, follow_symlinks=False)))
    os.link(partial, target.name, src_dir_fd=directory, dst_dir_fd=directory, follow_symlinks=False)
    require(os.path.samestat(st, os.stat(target.name, dir_fd=directory, follow_symlinks=False)))
    os.unlink(partial, dir_fd=directory)
    os.fsync(directory)


def _receive(stream, clock, plan, head, output):
    role, collector, token = head["role"], head["collector"], head["plan_sha256"]
    first, previous = head["first_seq"], head["begin_ms"]
    count = size = 0
    digest = hashlib.sha256()
    arcus = sources.ArcusWatermarks()
    counters = sources.PrivateCounters()
    while True:
        row = _read(stream)
        require(row["role"] == role and row["collector"] == collector)
        if row.get("type") == "end":
            break
        observed = natural(row["observed_ms"])
        require(previous <= observed)
        if clock is not None:
            require(0 <= clock.received() - observed <= clock.delay)
        previous = observed
        require(isinstance(row["seqs"], list) and row["seqs"])
        for seq, data in zip(row["seqs"], _project(row), strict=True):
            require(natural(seq) == first + count)
            counters.observe(role, data)
            if role == "market" and data["venue"] == "arcus":
                arcus.check_event(data["market"], data["kind"], data["raw"], observed - plan["max_delivery_ms"])
            record = dict(role=role, collector=collector, seq=seq, observed_ms=observed, data=data)
            raw = (canonical(record) + "\n").encode()
            size += len(raw)
            require(len(raw) <= sources.LIMIT and size <= sources.MAX_BYTES)
            require(output.write(raw) == len(raw))
            digest.update(raw)
            count += 1
    _fields(row, BOUNDARY + "through_ms count drops disconnects")
    require(row["plan_sha256"] == token and natural(row["count"]) == count)
    require(natural(row["drops"], zero=True) == natural(row["disconnects"], zero=True) == 0)
    through = natural(row["through_ms"])
    require(through >= max(previous, plan["end_ms"]))
    if clock is not None:
        require(0 <= clock.received() - through <= clock.delay)
        require(_mono_ms() + clock.offset >= plan["end_ms"])
    require(stream.read(1) == b"")
    return dict(
        collector=collector,
        first_seq=first,
        count=count,
        begin_ms=head["begin_ms"],
        through_ms=through,
        drops=row["drops"],
        disconnects=row["disconnects"],
        sha256=digest.hexdigest(),
    )


def capture(root, registration, authority, role, stream):
    """Publish only a complete projection and its UNSIGNED statement. Never truncate a failed attempt."""
    require(role in sources.ROLES)
    plan, token, frozen = _registration(root, registration, authority)
    target, proposal = root / f"{role}.jsonl", root / f"{role}.unsigned.json"
    for path in (target, proposal):
        require(not os.path.lexists(path) and not os.path.lexists(path.with_suffix(".partial")))
    with _directory(root, frozen) as directory, _input(stream, plan) as (reader, clock):
        head = _read(reader)
        _fields(head, BOUNDARY + "first_seq begin_ms")
        require(head["type"] == "begin" and head["plan_sha256"] == token)
        require(head["role"] == role and head["collector"] == plan["collectors"][role])
        natural(head["first_seq"])
        require(plan["frozen_ms"] <= natural(head["begin_ms"]) <= plan["start_ms"])
        if clock is not None:
            require(head["begin_ms"] <= clock.received())
        with _exclusive(directory, target) as output:
            seal = _receive(reader, clock, plan, head, output)
            require(_registration(root, registration, authority)[2] == frozen)
            message = (canonical(sources.attestation(token, role, seal)) + "\n").encode()
            with _exclusive(directory, proposal) as pending:
                require(pending.write(message) == len(message))
                _publish(directory, output, target, seal["sha256"])
                _publish(directory, pending, proposal, sources._sha(message))
    return dict(
        status="PENDING_EXTERNAL_SIGNATURE",
        role=role,
        origin=plan["origin"],
        count=seal["count"],
        live_authorized=False,
    )


class _Arguments(argparse.ArgumentParser):
    def error(self, message):
        # argparse otherwise echoes private paths and malformed role values.
        raise ValueError("invalid_arguments")


def main():
    parser = _Arguments(description=__doc__, allow_abbrev=False)
    for arg in ("queue-sources", "queue-registration", "queue-authority"):
        parser.add_argument("--" + arg, type=Path, required=True)
    parser.add_argument("--role", choices=sources.ROLES, required=True)
    try:
        args = parser.parse_args()
        result = capture(args.queue_sources, args.queue_registration, args.queue_authority, args.role, sys.stdin.buffer)
    except (OSError, ValueError, LookupError, TypeError, AttributeError, ArithmeticError, RecursionError, RuntimeError):
        print('{"status":"CAPTURE_INCOMPLETE","live_authorized":false}')
        return 2
    print(canonical(result))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
