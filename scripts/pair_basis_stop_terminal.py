"""Offline, aggregate-only cross-check of a disputed Arcus IOC after a 429.

A coherent private terminal does not close a pair or clear the Arcus fence.
The independent authority is read outside the archive. Nothing is signed here.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tomllib
from collections import Counter, defaultdict
from fractions import Fraction
from pathlib import Path
from typing import NamedTuple

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from . import pair_basis_e4_fence as fence
    from . import pair_basis_e4_residual as residual
    from . import pair_basis_e4_timing as timing
    from . import pair_basis_queue_sources as sources
    from .pair_basis_evidence import amount, canonical, digest, label, natural, require
    from .pair_basis_queue_join import _fields
else:
    import pair_basis_e4_fence as fence
    import pair_basis_e4_residual as residual
    import pair_basis_e4_timing as timing
    import pair_basis_queue_sources as sources
    from pair_basis_evidence import amount, canonical, digest, label, natural, require
    from pair_basis_queue_join import _fields

SCHEMA = "pair_basis_stop_terminal_v2"
PLACEMENT_SCHEMA = "pair_basis_stop_placement_429_v1"
FENCED_RECEIPT = "pair_basis_stop_fenced_receipt_v1"
MS = 1_000_000
FORBIDDEN = re.compile("w4[1-3]|sealed|holdout", re.IGNORECASE)
ROLES = ("dispatch", "orders", "fills")
PARTS = (*fence.PARTS, "timing")
COMMON = {
    "clientId",
    "orderId",
    "marketId",
    "marketDisplayName",
    "side",
    "price",
    "originalSize",
    "remainingSize",
    "createdAt",
    "sequenceNumber",
}
WIRE = {
    "orders": COMMON
    | {
        "status",
        "state",
        "cancelReason",
        "rejectionReason",
        "updatedAt",
        "timeInForce",
        "reduceOnly",
        "positionEffect",
    },
    "fills": COMMON | {"tradeId", "size", "role", "liquidation", "positionEffect"},
}
RESULT = dict(
    status="INCOMPLETE_EVIDENCE", live_authorized=False, flat_verified=False, e4_credit=False, provenance_verified=False
)


class Cut(NamedTuple):
    report: dict
    parent: fence.witness.Witness
    start: int
    dispatch_return: int
    end: int
    prior: list
    groups: dict
    observed: int
    closing: int


def attestation(context, role, stream):
    return dict(schema="pair_basis_stop_stream_v1", context_sha256=digest(context), role=role, stream=stream)


def _authenticate(data: dict, key: str) -> dict:
    _fields(data, "context streams signatures")
    # Reject fractional JSON numbers before canonicalization can coerce a
    # Decimal to a string. Signed execution quantities must be strings.
    json.dumps(data, allow_nan=False)
    ctx, streams, signatures = data["context"], data["streams"], data["signatures"]
    fields = (
        "schema collectors receivers streams_sha256 portfolio_sha256 journal_sha256 "
        "clock_evidence coverage_evidence sequence_evidence sequence_domain stop_wall_ns "
        "invocation_digest position_evidence initial_positions"
    )
    if "journals_sha256" in ctx:
        sources._check_id(ctx["journals_sha256"])
        fields += " journals_sha256"
    _fields(ctx, fields)
    require(ctx["schema"] in (SCHEMA, PLACEMENT_SCHEMA, FENCED_RECEIPT))
    if ctx["schema"] == FENCED_RECEIPT:
        require("journals_sha256" in ctx)
    roles = ROLES if ctx["schema"] == SCHEMA else (*ROLES, "response")
    _fields(ctx["receivers"], " ".join(PARTS))
    # Native userFills and order sequences are not known to be comparable
    # in general. Only review captures with this explicit external contract.
    require(ctx["sequence_domain"] == "account_inclusive_terminal")
    evidence = {
        sources._check_id(ctx[k])
        for k in ("clock_evidence", "coverage_evidence", "sequence_evidence", "position_evidence")
    }
    require(len(evidence) == 4)
    natural(ctx["stop_wall_ns"])
    keys = ctx["collectors"]
    for obj in (keys, streams):
        _fields(obj, " ".join(roles))
    _fields(signatures, "authority " + " ".join(roles))
    require(len({key, *evidence, *(sources._check_id(k) for k in keys.values())}) == 1 + len(evidence) + len(roles))
    require(sources._check_id(ctx["streams_sha256"]) == digest(streams))
    sources._verify(key, signatures["authority"], ctx)
    for role in roles:
        sources._verify(keys[role], signatures[role], attestation(ctx, role, streams[role]))
    return ctx


def _cut(record):
    # Keep all of the existing AE41/43/44/45/46/47 agreement checks, then
    # bind the signed dispatch to the placement, never to a throttled GET.
    report = fence.diagnose({key: record[key] for key in fence.PARTS})
    require(
        not any(
            report[k]
            for k in (
                "runner_unstable",
                "claimed_terminal_after_fence",
                "subsequent_arcus_submissions",
                "dependent_hedges_after_trigger",
            )
        )
    )
    marks, groups = fence.orders._events(record["orders"])
    stamp = record["timing"]
    _fields(
        stamp, "schema clock boot_domain runner_epoch_digest invocation_digest signal_name before_ns after_ns delivered"
    )
    require(stamp["schema"] == timing.SCHEMA and stamp["signal_name"] in timing.SIGNALS and stamp["delivered"] is True)
    sources._check_id(stamp["invocation_digest"])
    diag = record["meter"]["diagnostics"]
    require(all(stamp[k] == diag[k] for k in ("boot_domain", "runner_epoch_digest", "clock")))
    start, dispatch_return = natural(stamp["before_ns"]), natural(stamp["after_ns"])
    end = min(
        start + timing.VERIFY_NS - 1,
        record["meter"]["window"]["end_ns"],
        *(record[k]["end_ns"] for k in ("orders", "http", "witness")),
    )
    begin = marks[0][0]
    require(start <= begin <= end and start <= dispatch_return < start + timing.WRITE_NS)
    require(marks[-1][1] == 3 and marks[-1][0] <= end)
    # The diagnostic uses AE44. Recheck the quiet anchor, all attempts,
    # and both header channels from the independent sender's lower bound.
    frames = fence._runner_prefix(record["meter"], start, end)
    counts = fence.witness.compare(record, start, end, frames)
    require(not counts["pending_at_stop"] and not counts["late_429"])
    # A new private terminal cannot repair an earlier fill whose own
    # direct or post-gap receipt did not qualify as a complete read.
    require(not counts["direct_fills_without_receipt"] and not counts["recoveries_without_receipt"])
    # Any Arcus order in this prefix lies outside the scoped AE43
    # groups on which the bound for the remaining slots depends.
    order_codes = fence.meter.wire.ORDER_CODES["arcus"]
    require(all(kind not in order_codes for at, kind in frames.values() if at < begin))
    headers = fence.witness.replay(record["witness"])
    (cut,) = [r for r in headers.values() if r.status == 429 and start <= r.attempt_ns <= end]
    require(cut.attempt_ns >= begin)
    parent = headers[cut.parent_seq]
    require(dispatch_return <= parent.attempt_ns < start + timing.WRITE_NS)
    require(cut.observed_ns <= end and groups[parent.seq][-1][1] in (2, 4))
    # An AE41 timestamp from the process cannot establish independent
    # in-window receipt of its own order.
    (arrived,) = [
        natural(frame["received_ns"])
        for frame in record["meter"]["window"]["frames"]
        if frame["source"] == 0
        and fence.meter.wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))[:2] == (b"AE41", parent.seq)
    ]
    require(parent.attempt_ns <= arrived < start + timing.WRITE_NS)
    # A failed receiver may have stopped early. Do not truncate independent
    # coverage and thereby discard a later contradictory fill or order update.
    same_slot = [group for _, group in sorted(groups.items()) if group[0][5] == parent.slot]
    require(same_slot[-1][0][2] == parent.seq)
    observed = max(arrived, cut.observed_ns, groups[parent.seq][-1][0])
    return Cut(
        report, parent, start, dispatch_return, start + timing.VERIFY_NS, same_slot[:-1], groups, observed, marks[-1][0]
    )


def _events(stream, start, end, window):
    _fields(stream, "begin_ns through_ns count first_seq drops disconnects events")
    previous = natural(stream["begin_ns"])
    require(window["start_ns"] <= previous <= start and end <= natural(stream["through_ns"]) <= window["end_ns"])
    require(natural(stream["drops"], zero=True) == natural(stream["disconnects"], zero=True) == 0)
    events = stream["events"]
    require(isinstance(events, list) and natural(stream["count"], zero=True) == len(events) <= fence.orders.MAX_FRAMES)
    for seq, row in enumerate(events, natural(stream["first_seq"])):
        _fields(row, "seq observed_ns scope raw")
        sources._check_id(row["scope"])
        at = natural(row["observed_ns"])
        require(natural(row["seq"]) == seq and previous <= at < end)
        previous = at
    return events


def _identifier(value):
    token = label(value)
    require(token.isascii() and token.isprintable() and " " not in token)
    require(not re.fullmatch("(?:0x)?0+", token, re.IGNORECASE))
    return token


def _portfolio(settings, groups):
    # Check all identity-bearing fields against PairPortfolioConfig, even
    # for omitted legs. Strategy and risk settings still require Rust preflight.
    require(re.fullmatch("[A-Za-z0-9_-]+", label(settings["portfolio_id"])))
    pairs = settings["pairs"]
    require(isinstance(pairs, list) and len(pairs) == len(fence.SLOTS))
    ids, legs, codes = set(), set(), {}
    for idx, pair in enumerate(pairs):
        name = label(pair["pair_id"])
        require(re.fullmatch("[A-Za-z0-9_-]+", name) and name not in ids and not FORBIDDEN.search(name))
        ids.add(name)
        for leg, role in enumerate(residual.LEGS):
            default = settings["base"][role]["venue"]
            allowed = residual.HL if leg else residual.HL | {"arcus"}
            venue = pair.get(role + "_venue", default)
            require(default in allowed and venue in allowed)
            market = label(pair[role + "_market"])
            require(market.isprintable() and market.isascii() and " " not in market)
            key = (venue, market.upper())
            require(key not in legs)
            legs.add(key)
            codes[idx, leg] = 12 if venue == "arcus" else 2
    require(sum(code == 12 for code in codes.values()) == fence.PRIMARY_BUCKETS["arcus"])
    for group in groups.values():
        code, idx, leg = group[0][4:7]
        require(codes[idx, leg] == code)
    return pairs


def _quantity(value, *, zero=False):
    # No floating-point conversion, rounding by decimal context or dust exception.
    require(isinstance(value, str) and re.fullmatch(r"(?:0|[1-9][0-9]{0,28})(?:\.[0-9]{1,28})?", value))
    require(int(value.replace(".", "")) < 2**96)
    result = Fraction(amount(value))
    require(result >= 0 if zero else result > 0)
    return result


def _positions(initial, cut, dispatch):
    # The external snapshot commits to pre-stop quantities independently
    # of the disputed IOC. Never derive a position from a submitted size.
    _fields(initial, "slot market_id scope hedge_scope observed_ns primary_qty hedge_qty")
    req = dispatch["raw"]
    require(natural(initial["slot"], zero=True) == cut.parent.slot)
    require(natural(initial["market_id"], zero=True) == req["market_id"])
    require(initial["scope"] == dispatch["scope"] and initial["hedge_scope"] == req["hedge_scope"])
    first = cut.prior[0][0][3] if cut.prior else cut.parent.attempt_ns
    # Only a snapshot strictly after the sender returned can prove it
    # postdates the signal. The earlier bound still controls both deadlines.
    require(cut.dispatch_return < natural(initial["observed_ns"]) < first)
    qty = _quantity(req["qty"])
    if cut.prior:
        requested, filled = cut.prior[0][-1][7:]
        require(0 < filled < requested)
        qty *= Fraction(requested, requested - filled)
    for field, negative in (("primary_qty", req["side"] == "buy"), ("hedge_qty", req["side"] == "sell")):
        value = initial[field]
        require(isinstance(value, str) and value.startswith("-") == negative)
        require(_quantity(value.removeprefix("-")) == qty)


def _earlier_round(prior, attempts, pending):
    """Only a synchronous partial primary and full hedge permit a residual IOC."""
    if not prior and not attempts:
        return
    primary, hedge = prior
    require((primary.leg, hedge.leg) == ("primary", "hedge") and primary.side == pending.side == -hedge.side)
    require(Fraction(primary.requested) == Fraction(primary.filled) + Fraction(pending.requested))
    require(0 < primary.filled < primary.requested and primary.filled == hedge.filled == hedge.requested)
    for group, intent, code, leg in zip(attempts, prior, (12, 2), (0, 1), strict=True):
        require([item[1] for item in group] == [1, 5] and group[0][4] == code and group[0][6] == leg)
        qty, filled = group[-1][7:]
        require(Fraction(intent.requested) * filled == Fraction(intent.filled) * qty)


def _journal_evidence(rows, pending, cut, wall, events):
    stop = rows[-1]
    reasons = stop["reason"].split("; ")
    # A stopped runner can report two local cache snapshots. They may
    # veto a contradiction, never supply the private stream or timestamps.
    hints = set()
    marker = "arcus_fenced_ws_observation_only"
    if marker in stop["reason"]:
        require(stop["reason"].count(marker) == 1 and len(reasons) > 1)
        require(cut.groups[cut.parent.seq][-1][1] == 4)
        tag, leg, first, last = reasons.pop().split(":")
        require(tag == marker and leg == "primary")
        outcomes = {"filled": "full", "partial": "partial", "canceled_zero": "zero"}
        for observation in (first, last):
            if observation != "unproven":
                require(observation in outcomes)
                hints.add(outcomes[observation])
        require(len(hints) <= 1)
    require(reasons[-1] == "unresolved_journal_intents:1")
    require(sum(r.startswith("unresolved_journal_intents:") for r in reasons) == 1)
    require("uncertain_shutdown_dispatch" in reasons or "shutdown has unresolved journal intents" in reasons)
    require(residual.MARKER not in stop["reason"] and stop.get("positions") is None)
    wal = pending.pending
    # Result records reuse the dispatch timestamp. For an IOC there can
    # only be one uncertain acknowledgement with a bound venue ID.
    after = rows[rows.index(wal) + 1 : -1]
    if after:
        (ack,) = after
        _fields(ack, "event client_id order_id journal_ns status")
        require(ack["event"] == "intent_accepted202" and ack["status"] == "uncertain")
        require(ack["client_id"] == wal["client_id"] and _identifier(ack["order_id"]) == pending.oid)
        require(ack["journal_ns"] == wal["journal_ns"] and cut.parent.status in (200, 202))
    for row in rows[1:-1]:
        if row.get("order_id") is not None:
            _identifier(row["order_id"])
        for field in ("price", "qty", "filled_qty", "avg_price"):
            if row.get(field) is not None:
                _quantity(row[field], zero=field == "filled_qty")
    # Both Rust records floor the wall clock to milliseconds. Never round
    # backwards into the dispatch or forwards past failure and verification.
    close = natural(stop["journal_ns"])
    sent = wall + cut.parent.attempt_ns - cut.start
    require(wal["journal_ns"] % MS == close % MS == 0)
    require(wall // MS <= wal["journal_ns"] // MS <= sent // MS)
    last = max([cut.observed] + [row["observed_ns"] for stream in events.values() for row in stream])
    require(wall + last - cut.start < close <= wall + cut.closing - cut.start)
    require(close + MS <= wall + timing.VERIFY_NS)
    return sent // 1000, hints


def _intent(settings, pair, rows, events, cut, wall_start):
    (dispatch,) = events["dispatch"]
    parent, start, attempts = cut.parent, cut.start, cut.prior
    stop = rows[-1]
    require(stop["event"] == "shutdown_unverified" and natural(stop["unresolved_count"]) == 1)
    slot = residual._slot(settings, pair, rows, defaultdict(set))
    req = dispatch["raw"]
    _fields(req, "slot parent_seq attempt_ns client_id market_id hedge_scope side price qty tif reduce_only")
    require(natural(req["slot"], zero=True) == parent.slot and natural(req["parent_seq"]) == parent.seq)
    require(natural(req["attempt_ns"]) == parent.attempt_ns <= dispatch["observed_ns"])
    require(dispatch["observed_ns"] < start + timing.WRITE_NS)
    require(req["tif"] == "ioc" and req["reduce_only"] is True)
    primary = slot["primary"]
    require(primary["venue"] == "arcus" and primary["scope"] == dispatch["scope"])
    require(natural(req["market_id"], zero=True) == primary["market_id"] < 2**16)
    hedge = sources._check_id(req["hedge_scope"])
    require(slot["hedge"].setdefault("scope", hedge) == hedge)
    counts = Counter()
    intents = residual.read_journal(
        slot, settings["portfolio_id"].strip(), 0, stop["journal_ns"] // 1_000_000, counts, set()
    )
    (pending,) = [intent for intent in intents if intent.terminal is None]
    require(not counts["duplicate_rows"] and pending is intents[-1])
    require(all(a["journal_ns"] <= b["journal_ns"] for a, b in zip(rows, rows[1:], strict=False)))
    require(rows[0]["journal_ns"] // 1_000_000 <= wall_start // 1_000_000)
    prior_ids = {i.oid for i in intents[:-1] if i.leg == "primary" and i.oid is not None}
    require(pending.purpose == "s" and pending.leg == "primary" and pending.reduce_only)
    _earlier_round([i for i in intents[:-1] if i.purpose == "s"], attempts, pending)
    wal = pending.pending
    require(req["client_id"] == wal["client_id"] and req["side"] == wal["side"])
    require(_quantity(req["qty"]) == pending.requested and _quantity(req["price"]) == amount(wal["price"]))
    sent_us, hints = _journal_evidence(rows, pending, cut, wall_start, events)
    return pending, primary["market"], sent_us, prior_ids, hints


def _terminal(events, pending, market, sent_us, wall_start, start, prior_ids):
    # Terminal event and fills can arrive on independent sockets in either order.
    # A closed interval with no fills counts only with an explicit zero terminal.
    (dispatch,) = events["dispatch"]
    req = dispatch["raw"]
    oid = pending.oid
    side = req["side"].upper()
    price, original = _quantity(req["price"]), _quantity(req["qty"])

    def rows(role):
        nonlocal oid
        previous = 0
        for row in events[role]:
            raw = row["raw"]
            require(isinstance(raw, dict) and raw.keys() <= WIRE[role])
            require(row["scope"] == dispatch["scope"] and row["observed_ns"] >= dispatch["observed_ns"])
            require(raw["clientId"] == req["client_id"] and raw["side"] == side)
            require(
                natural(raw["marketId"], zero=True) == req["market_id"]
                and raw.get("marketDisplayName", market) == market
            )
            oid = oid or _identifier(raw["orderId"])
            require(oid == _identifier(raw["orderId"]) and oid not in prior_ids)
            require(_quantity(raw["originalSize"]) == original)
            seq = natural(raw["sequenceNumber"])
            require(seq > previous)
            previous = seq
            received_us = (wall_start + row["observed_ns"] - start) // 1000
            require(sent_us <= natural(raw["createdAt"]) <= received_us)
            yield raw, _quantity(raw["remainingSize"], zero=True), received_us

    terminal = created = None
    updated = opened_at = opened_seq = closed_seq = 0
    for order, left, received in rows("orders"):
        require(terminal is None and order["timeInForce"] == "IOC" and order["reduceOnly"] is True)
        require(_quantity(order["price"]) == price and left <= original)
        created = created or order["createdAt"]
        require(order["createdAt"] == created and max(updated, created) <= natural(order["updatedAt"]) <= received)
        updated = order["updatedAt"]
        status, reason = order["status"], order.get("cancelReason")
        require(reason is None or (reason == "MARKET_HALTED" and status == "CANCELED"))
        # Arcus conveys the implicit IOC remainder in a single event. An
        # explicit later cancel and a resting partial have different states.
        state = order.get("state", status)
        if state == "PARTIALLY_FILLED":
            require(status == "CANCELED" and reason is None and 0 < left < original)
        else:
            require(state == status)
        if order.get("positionEffect") is not None:
            require(left < original and order["positionEffect"] == ("CLOSE_LONG" if side == "SELL" else "CLOSE_SHORT"))
        # REJECTED can describe a later modify/cancel operation. No
        # attested placement-specific rejection exists on this stream.
        require(order.get("rejectionReason") is None)
        if status == "OPEN":
            require(left == original)
            opened_at, opened_seq = updated, order["sequenceNumber"]
            continue
        require((status == "FILLED" and not left) or (status == "CANCELED" and left > 0))
        closed_seq = order["sequenceNumber"]
        terminal = original - left
    if terminal is None or created is None:
        raise ValueError("missing_terminal")
    seen = set()
    total = Fraction(0)
    last = max(created, opened_at)
    for fill, left, _ in rows("fills"):
        tid = _identifier(fill["tradeId"])
        require(opened_seq < fill["sequenceNumber"] <= closed_seq)
        if fill["sequenceNumber"] == closed_seq:
            require(fill["createdAt"] == updated and left == original - terminal)
        require(tid not in seen and last <= fill["createdAt"] <= updated)
        seen.add(tid)
        last = fill["createdAt"]
        require(fill["role"] == "TAKER" and fill.get("liquidation") is None)
        require(fill.get("positionEffect") in (None, "CLOSE_LONG" if side == "SELL" else "CLOSE_SHORT"))
        executed = _quantity(fill["price"])
        require(executed >= price if side == "SELL" else executed <= price)
        total += _quantity(fill["size"])
        require(total + left == original)
    require(total == terminal)
    return "full" if total == original else "partial" if total else "zero"


def _retry_capacity(cut: Cut, received_ns: int, wait_s: int, reason: str) -> dict:
    """Conditional single-pool bound, never an instruction to submit.

    Keep the independent stop origin. Charge the full rounded header delay
    from receipt. Even the optimistic branch assumes one successful IOC
    per untouched primary, no competing debits and no saved or new credits.
    """
    remaining = cut.start + timing.WRITE_NS - received_ns - wait_s * 1000 * MS
    untouched = cut.report["other_arcus_slots_blocked"]
    estimate = None
    if reason == "account_empty":
        # A write exactly on the independent 30 s boundary is too late.
        actions = 0 if remaining <= 0 else 1 + (remaining - 1) // (10_000 * MS)
        estimate = dict(
            drip_actions_before_cutoff=actions,
            shortfall_if_disputed_primary_closed=max(0, untouched - actions),
            shortfall_if_disputed_primary_open=max(0, untouched + 1 - actions),
        )
    return dict(
        retry_authorized=False,
        fence_released=False,
        wait_fits_original_window=remaining > 0,
        same_pool_without_new_credits=estimate,
    )


def _placement_response(events: dict, cut: Cut, pending) -> dict:
    """Identify a throttled placement. This cannot resolve the order or release the fence."""
    parent = cut.parent
    require(cut.report["trigger"] == "placement" and parent.status == 429)
    require(parent.scope == fence.witness.PLACEMENT and parent.method == fence.witness.POST)
    require(pending.oid is None)
    (sent,) = events["dispatch"]
    (reply,) = events["response"]
    require(reply["scope"] == sent["scope"])
    require(sent["observed_ns"] <= parent.observed_ns <= reply["observed_ns"])
    raw = reply["raw"]
    _fields(raw, "parent_seq attempt_ns headers_ns status retry_after_s body")
    require(natural(raw["parent_seq"]) == parent.seq and natural(raw["attempt_ns"]) == parent.attempt_ns)
    require(natural(raw["headers_ns"]) == parent.observed_ns and natural(raw["status"]) == 429)
    body = raw["body"]
    _fields(body, "error reason retryAfterMs clientId")
    require(body["error"] == "rate limited" and body["reason"] in ("ip", "account_empty", "account_partial"))
    require(_identifier(body["clientId"]) == sent["raw"]["client_id"])
    delay = natural(body["retryAfterMs"])
    seconds = natural(raw["retry_after_s"])
    require(seconds == (delay + 999) // 1000)
    return dict(
        placement_limit=body["reason"],
        retry_hint_consistent=True,
        terminal_verified=False,
        retry_capacity=_retry_capacity(cut, reply["observed_ns"], seconds, body["reason"]),
    )


def _passive_prefix(record, cut):
    """Reject interleaved orders and active Arcus probes disguised as final reads."""
    marks, _ = fence.orders._events(record["orders"])
    phases = {phase: at for at, phase in marks}
    wire = fence.meter.wire
    previous_end, previous_slot = -1, -1
    slots = set()
    for _, group in sorted(cut.groups.items()):
        _, _, _, attempt, _, slot, *_ = group[0]
        require(previous_end < attempt and (slot == previous_slot or slot not in slots))
        slots.add(slot)
        previous_slot, previous_end = slot, group[-1][0]

    orders = set()
    reads = {}
    for frame in record["meter"]["window"]["frames"]:
        if frame["source"] != 0:
            continue
        magic, seq, at, kind, cost = wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))
        if magic != b"AE41" or not cut.start <= at < cut.end:
            continue
        if kind in (2, 12):
            orders.add(seq)
        if wire.KINDS[kind][0] == "arcus":
            reads[seq] = (kind, cost)
    require(orders == set(cut.groups))
    listing = wire.OPEN_ORDERS_READ["arcus"]
    for row in fence.witness.replay(record["witness"]).values():
        if row.seq == cut.parent.seq or not cut.start <= row.attempt_ns < cut.end:
            continue
        if row.seq < cut.parent.seq:
            require(row.observed_ns < cut.parent.attempt_ns)
            continue
        require(row.endpoint == 3 and row.scope == fence.witness.UNBOUND)
        # OtherRead also includes history. Only allow classes compatible
        # with the reserved final sweep, never credit an account response.
        require(4 in phases and 5 in phases and phases[4] < row.attempt_ns < cut.closing)
        if row.attempt_ns < phases[5]:
            require(reads[row.seq] == listing and row.observed_ns < phases[5])
        else:
            require(phases[5] < row.attempt_ns and row.observed_ns < cut.closing)
            require(reads[row.seq] in (listing, wire.ACCOUNT_READ["arcus"]))


def _fenced_receipt(record, events, cut, pending, outcome):
    """Bind both sides of one placement gap without manufacturing a runner receipt."""
    reply = _placement_response(events, cut, pending)
    parent = cut.parent
    begin, gap = cut.groups[parent.seq]
    require((begin[1], gap[1]) == (1, 4))
    # A receiver stopping with the failed runner would hide late conflicts.
    require(all(record[k]["end_ns"] >= cut.end for k in ("orders", "http", "witness")))
    require(record["meter"]["window"]["end_ns"] >= cut.end)
    # Compare independent arrival clocks, not just the producer's timestamps.
    # All frames have already passed strict decoding, sequence and scope checks.
    (gap_seen,) = [
        frame["received_ns"]
        for frame in record["orders"]["frames"]
        if fence.orders.decode(bytes.fromhex(frame["frame_hex"]), record["orders"]["start_ns"], frame["received_ns"])
        == gap
    ]
    barrier = max(cut.observed, gap_seen, events["response"][0]["observed_ns"])
    for key, decoder in (("http", fence.witness.http.decode), ("witness", fence.witness.decode)):
        (arrived,) = [
            frame["received_ns"]
            for frame in record[key]["frames"]
            if decoder(bytes.fromhex(frame["frame_hex"]), frame["received_ns"]).seq == parent.seq
        ]
        barrier = max(barrier, arrived)
    _passive_prefix(record, cut)
    # The final order update itself must follow the gap. A late fragment
    # cannot turn an earlier terminal into a post-gap observation.
    closed = events["orders"][-1]["observed_ns"]
    require(barrier < closed)
    last = max([closed] + [row["observed_ns"] for row in events["fills"]])
    require(last < cut.start + timing.WRITE_NS)
    return dict(
        private_terminal=outcome,
        placement_limit=reply["placement_limit"],
        retry_hint_consistent=True,
        retry_capacity=reply["retry_capacity"],
        independent_post_gap_receipt=True,
        runner_recovery_verified=False,
        retry_authorized=False,
        hedge_authorized=False,
        fence_released=False,
    )


def _at_failure(events, cut):
    """Only the WAL causality check uses this prefix. Always replay the full signed streams."""
    before = {}
    late = False
    for role, stream in events.items():
        before[role] = []
        for row in stream:
            if row["observed_ns"] <= cut.closing:
                before[role].append(row)
            else:
                require(role in ("orders", "fills"))
                late = True
    require(late, "no_evidence_after_failed_mark")
    return before


def _before_journal(events, cut, wall, close):
    """Isolate private observations between the slot failure and the portfolio's failed AE44."""
    # The journal floors wall time to a millisecond. No order can be
    # inferred within that millisecond, or at the exact AE44 timestamp.
    floor = cut.start + natural(close) - wall
    before = {}
    between = False
    for role, stream in events.items():
        before[role] = []
        for row in stream:
            at = row["observed_ns"]
            if at < floor:
                before[role].append(row)
            else:
                require(role in ("orders", "fills") and at >= floor + MS and at != cut.closing)
                between |= at < cut.closing
    require(between, "no_private_evidence_between_journal_and_failed_mark")
    return before


def review(
    archive: Path, portfolio: Path, journals: Path, authority: Path, *, after_failure=False, after_journal=False
) -> dict:
    require(type(after_failure) is bool and type(after_journal) is bool and not (after_failure and after_journal))
    require(not authority.is_relative_to(archive) and not authority.is_relative_to(journals))
    paths = (archive, portfolio, journals, authority)
    # Reject prohibited components before attempting any filesystem access.
    require(all(p.is_absolute() and ".." not in p.parts and not FORBIDDEN.search(str(p)) for p in paths))
    for p in paths:
        require(not any(q.is_symlink() for q in (*reversed(p.parents), p)))
    key = sources._private(authority, 65)
    require(len(key[1]) == 65)
    root = sources._check_id(key[1].decode("ascii").removesuffix("\n"))
    with fence.archive._snapshot(archive) as read:
        data = read("rate_limit.passive.json")
        ctx = _authenticate(data, root)
        record = {
            k: read(f"rate_limit.{k}.json", expected_sha256=sources._check_id(ctx["receivers"][k])) for k in PARTS
        }
        cut = _cut(record)
        require(sources._check_id(ctx["invocation_digest"]) == record["timing"]["invocation_digest"])
        events = {
            role: _events(stream, cut.start, cut.end, record["meter"]["window"])
            for role, stream in data["streams"].items()
        }
        config = residual.watch._snapshot(portfolio, residual.watch.LIMIT)
        require(hashlib.sha256(config[1]).hexdigest() == ctx["portfolio_sha256"])
        settings = tomllib.loads(config[1].decode())
        pair = _portfolio(settings, cut.groups)[cut.parent.slot]
        name = pair["pair_id"]
        path = journals / f"{name}.journal.jsonl"
        journal = sources._private(path, residual.watch.MAX_BYTES)
        require(hashlib.sha256(journal[1]).hexdigest() == ctx["journal_sha256"])
        wall = ctx["stop_wall_ns"]
        require(not (after_failure or after_journal) or ctx["schema"] == SCHEMA)
        rows = residual._tail(journal[1], name.strip())
        prefix = events
        if after_failure:
            prefix = _at_failure(events, cut)
        elif after_journal:
            prefix = _before_journal(events, cut, wall, rows[-1]["journal_ns"])
        pending, market, sent_us, prior_ids, hints = _intent(settings, pair, rows, prefix, cut, wall)
        _positions(ctx["initial_positions"], cut, events["dispatch"][0])
        extra: dict[str, object] = {}
        if ctx["schema"] == PLACEMENT_SCHEMA:
            require(not events["orders"] and not events["fills"])
            extra.update(_placement_response(events, cut, pending))
        else:
            outcome = _terminal(events, pending, market, sent_us, wall, cut.start, prior_ids)
            require(not hints or hints == {outcome})
            if ctx["schema"] == FENCED_RECEIPT:
                extra.update(_fenced_receipt(record, events, cut, pending, outcome))
            elif after_failure or after_journal:
                # Replay above includes every late order and fill in the signed
                # window, even when the final fill also comes after AE44.
                extra.update(retry_authorized=False, fence_released=False, hedge_authorized=False)
                if after_journal:
                    extra.update(post_journal_private_terminal=outcome, available_at_journal=False)
                else:
                    extra.update(late_private_terminal=outcome, available_at_failure=False)
            else:
                extra["private_terminal"] = outcome
        if "journals_sha256" in ctx:
            final_ns = rows[-1]["journal_ns"] if ctx["schema"] == FENCED_RECEIPT else None
            extra["omitted_journal_claims"] = residual.signed_omissions(
                journals, settings, sources._private, ctx, cut, common_close_ns=final_ns
            )
        require(journal == sources._private(path, len(journal[1])))
        require(
            config == residual.watch._snapshot(portfolio, len(config[1])) and key == sources._private(authority, 65)
        )
    return dict(
        RESULT,
        trigger=cut.report["trigger"],
        other_arcus_slots_blocked=cut.report["other_arcus_slots_blocked"],
        **extra,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("archive", "portfolio", "journal-dir", "authority"):
        parser.add_argument("--" + flag, type=Path, required=True)
    phase = parser.add_mutually_exclusive_group()
    phase.add_argument(
        "--after-failure", action="store_true", help="Review private evidence arriving after failed AE44"
    )
    phase.add_argument(
        "--after-journal", action="store_true", help="Review private evidence arriving after slot failure before AE44"
    )
    args = parser.parse_args()
    try:
        result = review(
            args.archive,
            args.portfolio,
            args.journal_dir,
            args.authority,
            after_failure=args.after_failure,
            after_journal=args.after_journal,
        )
    except FileNotFoundError:
        result = dict(RESULT, private_terminal="missing")
    except residual.ERRORS:
        result = dict(RESULT, private_terminal="unavailable")
    print(canonical(result))
    return 1 if result.get("private_terminal") not in ("missing", "unavailable") else 2


if __name__ == "__main__":
    raise SystemExit(main())
