"""Offline classification of an already source-bound sequential stop journal.

Pass one complete session in journal order after the caller has checked file
identity, duplicate keys, stable reads, route and account attribution. A text
match identifies a local error branch only. It cannot establish delivery.
"""

import json
import math
import re
from fractions import Fraction

_PREFIX = "Submission outcome is uncertain; reconcile before releasing exposure: socket disconnected before ACK: "
_END = " (clean_flat=false)"
_HASH = re.compile(r"(?:0x)?([a-f0-9]{64}|[a-f0-9]{80})")
_SIGNED = re.compile(r"signed_pre_send:coi=([1-9][0-9]{0,14});qty=([0-9.]+);price=([0-9.]+)")
_CID = re.compile(r"l-([a-f0-9]{4})-([a-f0-9]{12})")
_DECIMAL = re.compile(r"[0-9]{1,30}(?:[.][0-9]{1,28})?")
_HISTORY = {"ws_gap", "ws_complete", "rest_blocked", "rest_gap", "rest_error", "rest_complete", "skipped"}
_STOP_TAGS = re.compile(
    r" \[lighter_stop_stage=([a-z_]+)\]"
    r"(?: \[lighter_stop_signing=([a-z_]+)\])?"
    r"(?: \[lighter_history_before=([a-z_,]+)\])?"
    r"(?: \[lighter_history_after=([a-z_,]+)\])?"
)


def _check(ok):
    if not ok:
        raise ValueError


def _amount(value):
    _check(isinstance(value, str) and _DECIMAL.fullmatch(value))
    return Fraction(value)


def _stop_tags(suffix):
    # This classifier only accepts a reduction with NO signed_pre_send row.
    # The absence of that row is compatible with more than one signing stage.
    if not suffix:
        return "unknown", "unknown"
    match = _STOP_TAGS.fullmatch(suffix)
    if match is None:
        raise ValueError
    stage, signing, before, after = match.groups()
    for history, limit in ((before, 5), (after, 3)):
        if history is not None:
            values = history.split(",")
            _check(len(values) <= limit and set(values) <= _HISTORY)
    if stage == "position_read":
        _check(signing is None)
    elif stage == "signed_journal":
        _check(signing == "append_failed")
    else:
        _check(stage in ("tracker_reconciliation", "order_pre_submit"))
        _check(signing in (None, "signed_before_callback", "not_observed"))
    return stage, signing or "unknown"


def _branch(reason):
    _check(type(reason) is str and len(reason) <= 1024)
    body, end, suffix = reason.partition(_END)
    _check(body.startswith(_PREFIX) and end and "[lighter_" not in body)
    stage, signing = _stop_tags(suffix)
    detail = body[len(_PREFIX) :]
    _check(detail.isprintable() and "before ACK" not in detail and "clean_flat=" not in detail)
    if detail.startswith("stream read error: ") and detail.removeprefix("stream read error: ").strip():
        return "stream_read", stage, signing
    if detail.startswith("socket write error: ") and detail.removeprefix("socket write error: ").strip():
        return "socket_write", stage, signing
    if detail == "stream EOF" or detail.startswith("remote close: "):
        return "peer_close", stage, signing
    raise ValueError


def _attempts(records):
    start, stop = records[0], records[-1]
    _check(start["event"] == "session_start" and start["track"] == "sequential_basis")
    _check(stop["event"] == "shutdown_unverified")
    epoch = start["session_epoch"]
    _check(type(epoch) is int and 0 <= epoch <= 65535)
    _check(type(stop["session_epoch"]) is int and stop["session_epoch"] == epoch)
    rows = {}
    previous = 0
    previous_seq = 0
    for index, item in enumerate(records):
        stamp = item["journal_ns"]
        _check(type(stamp) is int and 0 < stamp < 2**64 and stamp >= previous)
        previous = stamp
        if index in (0, len(records) - 1):
            continue
        event = item["event"]
        _check(event not in ("session_start", "clean_shutdown", "shutdown_unverified"))
        client = item.get("client_id")
        if event == "intent_pending_create" and item["venue"] == "lighter":
            match = _CID.fullmatch(client)
            if match is None or int(match[1], 16) != epoch:
                raise ValueError
            seq = int(match[2], 16)
            _check(seq > previous_seq)
            previous_seq = seq
            rows[client] = []
        if client in rows:
            rows[client].append(item)
        elif isinstance(client, str) and client.startswith("l-"):
            raise ValueError
    _check(len(rows) >= 2)
    *prior, pending, reduction = rows.values()
    _check(all(row[-1]["event"] == "intent_terminal" for row in prior))
    _check(len(pending) == len(reduction) == 2)
    order, signed = pending
    close, failed = reduction
    _check(order["kind"] == "sequential_ioc" and close["kind"] == "reduce_only_ioc")
    _check(order["market_id"] == close["market_id"] and type(order["market_id"]) is int)
    _check(type(close["market_id"]) is int and order["market_id"] >= 0)
    _check(order["side"] in ("BUY", "SELL") and close["side"] in ("BUY", "SELL"))
    _check(_amount(close["qty"]) > 0 and _amount(close["price"]) > 0)
    _check(signed["event"] == "intent_accepted202" and signed.get("http_status") is None)
    _check(signed["journal_ns"] < close["journal_ns"] <= failed["journal_ns"] <= stop["journal_ns"])
    match = _SIGNED.fullmatch(signed["status"])
    if match is None:
        raise ValueError
    _check(_amount(match[2]) == _amount(order["qty"]) > 0)
    _check(_amount(match[3]) == _amount(order["price"]) > 0)
    digest = _HASH.fullmatch(signed["order_id"])
    _check(digest and int(digest[1], 16) != 0)
    _check(failed["event"] == "intent_terminal" and failed["status"] == "pre_submit_failed")
    _check(failed.get("order_id") is None and failed.get("avg_price") is None and _amount(failed["filled_qty"]) == 0)
    branch, stage, signing = _branch(stop["reason"])
    # Older sessions only carry the shutdown suffix. A new per-attempt
    # label must belong to this reduction and agree with the final summary.
    for item in records:
        if "lighter_pre_submit_stage" in item:
            _check(item is failed and stage != "unknown" and item["lighter_pre_submit_stage"] == stage)
    return (branch, stage, signing), order, close, prior, signed


def _legacy_signed_id(order, signed):
    _check(signed["event"] == "intent_accepted202" and signed.get("http_status") is None)
    match = _SIGNED.fullmatch(signed["status"])
    digest = _HASH.fullmatch(signed["order_id"])
    if not match or not digest:
        raise ValueError
    _check(_amount(match[2]) == _amount(order["qty"]) > 0)
    _check(_amount(match[3]) == _amount(order["price"]) > 0)
    _check(int(match[1]) < 2**48 and int(digest[1], 16) != 0)
    return int(match[1]), digest[1]


def _legacy_owned_replay(records, prior, order, signed, close):
    """Rebuild only locally confirmed inventory predating the disputed IOC."""
    _check(prior)
    # Equal wall timestamps cannot sort an interleaved pair of orders.
    events = [r for r in records[1:-8] if str(r.get("client_id", "")).startswith("l-")]
    _check(events == [r for group in prior for r in group])
    next_coi, pending_digest = _legacy_signed_id(order, signed)
    seen = {pending_digest}
    previous_coi = previous_ns = 0
    net = Fraction()
    for intent, signature, ack, terminal in prior:
        _check(previous_ns <= intent["journal_ns"] <= terminal["journal_ns"] <= order["journal_ns"])
        previous_ns = terminal["journal_ns"]
        _check(type(intent["market_id"]) is int and intent["market_id"] == order["market_id"])
        _check(intent["kind"] in ("sequential_ioc", "reduce_only_ioc") and intent["side"] in ("BUY", "SELL"))
        coi, digest = _legacy_signed_id(intent, signature)
        _check(digest not in seen and (not previous_coi or coi == previous_coi + 1))
        previous_coi = coi
        seen.add(digest)
        _check(ack["event"] == "intent_accepted202" and ack["status"] == f"submitted:coi={coi}")
        _check(type(ack["http_status"]) is int and ack["http_status"] == 200)
        _check(signature["order_id"] == ack["order_id"] == terminal["order_id"])
        status = terminal["status"]
        _check(status in ("filled", "canceled", "rejected", "expired") or re.fullmatch("canceled-[a-z_-]+", status))
        filled, qty = _amount(terminal["filled_qty"]), _amount(intent["qty"])
        _check(filled <= qty and (status == "filled") == (filled == qty))
        _check(status != "rejected" or not filled)
        direction = 1 if intent["side"] == "BUY" else -1
        if intent["kind"] == "reduce_only_ioc":
            _check(-direction * net >= qty)
        if terminal.get("avg_price") is not None:
            avg = _amount(terminal["avg_price"])
            _check(filled > 0 and avg > 0 and direction * (avg - _amount(intent["price"])) <= 0)
        net += direction * filled
    _check(next_coi == previous_coi + 1)
    # live_exec checks against owned before persisting the reduction. Require
    # exact equality here, even though reducible can cap a larger inventory.
    _check(net == _amount(close["qty"]) * (1 if close["side"] == "SELL" else -1))
    if order["side"] != close["side"]:
        return "would_increase"
    qty = _amount(order["qty"])
    if qty == abs(net):
        return "would_flatten"
    return "would_reduce" if qty < abs(net) else "would_reverse"


def _positive_round(value):
    whole = int(value)
    return whole + int(value - whole >= 0.5)


def _legacy_float(raw):
    """rust_decimal 1.43 as_f64 for positive ticks/lots from e33be142."""
    _check(_amount(raw) > 0)
    whole, _, fractional = raw.partition(".")
    _check(len(fractional) <= 12 and int(whole + fractional) < 2**96)
    factor = 10 ** len(fractional)
    fraction = int(fractional or "0") / factor
    if not fraction:
        return float(whole)
    return _positive_round((float(whole) + fraction) * factor) / factor


def _legacy_units(raw, side, price, scale):
    """Return None for a local normalize_order / encode_order rejection."""
    units = _legacy_float(raw) * scale
    nearest = _positive_round(units)
    if abs(units - nearest) < 1e-7:
        units = nearest
    rounded = math.ceil(units) if price and side == "SELL" else math.floor(units)
    encoded = (float(rounded) / scale) * scale
    n = _positive_round(encoded)
    if not 1 <= n < (2**31 if price else 2**63) or abs(encoded - n) > 1e-6:
        return None
    return n


def _legacy_normalization(order, close):
    # The trading client could have fetched different decimals from the
    # preflight. Retain every scale compatible with the prior signed IOC.
    for field in ("qty", "price"):
        price = field == "price"
        signed = _amount(order[field])
        matched = False
        for digits in range(13):
            scale = 10**digits
            prior = _legacy_units(order[field], order["side"], price, scale)
            if prior is None:
                continue
            # quantized_dec falls back to float conversion above this range.
            # Do not use the fallback to exclude a possible scale.
            if prior < 10**15:
                if signed * scale != prior:
                    continue
                matched = True
            if _legacy_units(close[field], close["side"], price, scale) is None:
                return False
        if not matched:
            return False
    return True


def _legacy_positions(record):
    positions = record["positions"]
    _check(type(positions) is dict)
    values = []
    for name in ("arc_pos", "rh_pos"):
        value = positions[name]
        _check(type(value) is str)
        values.append(-_amount(value[1:]) if value.startswith("-") else _amount(value))
    for name in ("open_orders_arcus", "open_orders_rh"):
        n = positions[name]
        _check(type(n) is int and 0 <= n < 2**64)
        values.append(n)
    return values


def _legacy_stop_path(records, order, close):
    """Check the local two-leg reduction tail, never an exchange position."""
    _check(len(records) >= 9 and records[-8] is order and records[-3] is close)
    signed, arc, ack, terminal, _, failed, stop = records[-7:]
    # Both legs use the same sequential engine counter, despite different IDs.
    _check(arc["event"] == "intent_pending_create" and arc["venue"] == "entropy")
    _check(arc["kind"] == "reduce_only_ioc" and arc["side"] in ("BUY", "SELL"))
    _check(type(arc["market_id"]) is int and 0 <= arc["market_id"] < 2**16)
    cid = arc["client_id"]
    _check(re.fullmatch(r"0x[a-f0-9]{32}", cid) and cid == ack["client_id"] == terminal["client_id"])
    seq = int(order["client_id"][-12:], 16)
    _check(int(cid[-16:], 16) == seq + 1 and int(close["client_id"][-12:], 16) == seq + 2)
    _check(all(r.get("client_id") != cid for r in records[:-8]))
    _check(ack["event"] == "intent_accepted202" and ack["status"] == "accepted")
    _check(type(ack["http_status"]) is int and ack["http_status"] in (200, 202))
    _check(type(ack["order_id"]) is str and ack["order_id"].strip() and ack["order_id"] == terminal["order_id"])
    _check(terminal["event"] == "intent_terminal" and terminal["status"] == "filled")
    qty = _amount(terminal["filled_qty"])
    _check(qty == _amount(arc["qty"]) > 0 and _amount(terminal["avg_price"]) > 0)

    # Arcus emits IntentTerminal before applying this fill to the engine.
    # The unresolved Lighter reservation blocks subsequent refreshes from
    # replacing the engine's inventory, even on successful account reads.
    p, h, active, coverage = _legacy_positions(terminal)
    _check(p == (qty if arc["side"] == "SELL" else -qty))
    _check(h == (_amount(close["qty"]) if close["side"] == "SELL" else -_amount(close["qty"])))
    _check(_legacy_positions(failed) == _legacy_positions(stop) == [0, h, active, coverage])
    # open_orders_arcus is the engine-wide OMS count in this build.
    _check(type(stop["unresolved_count"]) is int and stop["unresolved_count"] == active + 1)

    # JournalNs uses the wall clock, unlike the poll timers. Check only
    # compatibility with four pre-flatten and two post-flatten 200 ms waits.
    before = arc["journal_ns"] - signed["journal_ns"]
    after = stop["journal_ns"] - failed["journal_ns"]
    return "compatible" if before >= 800_000_000 and after >= 400_000_000 else "shorter_than_poll_waits"


def review_stop_trace(records):
    """Return fixed labels only. This neither reconciles nor accepts risk."""
    blocked = {
        "status": "unverified",
        "disconnect_branch": "unknown",
        "later_reduction": "unknown",
        "reported_stop_stage": "unknown",
        "reported_signing": "unknown",
        "e33be142_normalization": "unknown",
        "e33be142_stop_path": "unknown",
        "e33be142_poll_clock": "unknown",
        "e33be142_read_timeout_clock": "unknown",
        "e33be142_same_client_candidates": "unknown",
        "e33be142_owned_replay": "unknown",
        "e33be142_disputed_effect": "unknown",
        "venue_delivery_verified": False,
        "terminal_verified": False,
        "live_authorized": False,
    }
    try:
        _check(type(records) is list and len(records) >= 6 and all(type(r) is dict for r in records))
        (branch, stage, signing), order, close, prior, signed = _attempts(records)
    except (ValueError, TypeError, KeyError, ArithmeticError):
        return blocked
    # A historical precision replay can only narrow the local failure path.
    # The caller must separately establish the build and the same client.
    result = dict(blocked, status="diagnostic_only", disconnect_branch=branch, later_reduction="pre_submit_failed")
    if stage != "unknown":
        return dict(result, reported_stop_stage=stage, reported_signing=signing)
    try:
        if _legacy_normalization(order, close):
            result["e33be142_normalization"] = "all_compatible_scales_pass"
    except (ValueError, TypeError, KeyError, ArithmeticError):
        pass
    if branch == "stream_read":
        try:
            result["e33be142_poll_clock"] = _legacy_stop_path(records, order, close)
            result["e33be142_stop_path"] = "arcus_fill_lighter_engine_unchanged"
            # Conditional on the same legacy client and tracker. The first
            # ensure_can_place(None) would reject after a successful position
            # read. Neither the timer nor the old journal identifies which
            # branch actually failed. Never populate reported_stop_stage here.
            if result["e33be142_normalization"] == "all_compatible_scales_pass":
                elapsed = records[-2]["journal_ns"] - close["journal_ns"]
                result["e33be142_read_timeout_clock"] = (
                    "below_full_timeout" if elapsed < 15_000_000_000 else "compatible"
                )
                result["e33be142_same_client_candidates"] = "position_read_or_tracker_reconciliation"
            effect = _legacy_owned_replay(records, prior, order, signed, close)
            result["e33be142_owned_replay"] = "prior_net_matches_reduction"
            result["e33be142_disputed_effect"] = effect
        except (ValueError, TypeError, KeyError, ArithmeticError):
            pass
    return result


def _uint(value, limit=2**63):
    _check(type(value) is int and 0 <= value < limit)
    return value


def _unique_pairs(pairs):
    obj = dict(pairs)
    _check(len(obj) == len(pairs))
    return obj


def _reject_constant(_):
    raise ValueError


def _control_scope(row, account, market, slot):
    _check(type(row) is dict and row.get("network", "mainnet") == "mainnet")
    _check(not row.keys() & {"error", "errors"})
    for key, target in (
        ("account_index", account),
        ("owner_account_index", account),
        ("api_key_index", slot),
        ("market_id", market),
        ("market_index", market),
        ("chain_id", 304),
        ("AccountIndex", account),
        ("MarketIndex", market),
        ("ApiKeyIndex", slot),
        ("ChainId", 304),
    ):
        if key in row:
            _check(_uint(row[key]) == target)


def _control_nonce(tx, group, account, market, slot, price_decimals, size_decimals):
    intent, signed, _, terminal = group
    _check(_amount(terminal["filled_qty"]) > 0)
    coi, digest = _legacy_signed_id(intent, signed)
    _check(len(digest) == 80 and type(tx) is dict and _uint(tx["code"]) == 200)
    row = tx.get("tx", tx)
    if row is not tx:
        _check(not tx.keys() & {"hash", "info", "status", "type", "tx_type", "api_key_index"})
    _control_scope(tx, account, market, slot)
    _control_scope(row, account, market, slot)
    _check(_uint(row.get("code", 200)) == 200 and _uint(row["type"]) == _uint(row.get("tx_type", 14)) == 14)
    _check(_uint(row["status"]) == 3 and row["hash"] in (digest, "0x" + digest))
    _check(_uint(row["account_index"]) == account and _uint(row["api_key_index"]) == slot)
    raw = row["info"]
    _check(type(raw) is str and 0 < len(raw) <= 65536)
    info = json.loads(raw, object_pairs_hook=_unique_pairs, parse_constant=_reject_constant)
    _control_scope(info, account, market, slot)
    _check(not info.keys() & {"Orders", "Txs", "Transactions"})
    nonce = _uint(info["Nonce"])
    for layer in (tx, row, info):
        _check(_uint(layer.get("nonce", nonce)) == nonce and _uint(layer.get("client_order_index", coi)) == coi)
        _check(_uint(layer.get("Nonce", nonce)) == nonce and _uint(layer.get("ClientOrderIndex", coi)) == coi)
    _check(_uint(info["AccountIndex"]) == account and _uint(info["ApiKeyIndex"]) == slot)
    _check(_uint(info["MarketIndex"]) == market and _uint(info["ClientOrderIndex"]) == coi)
    _check(_uint(info["IsAsk"]) == int(intent["side"] == "SELL"))
    _check(_uint(info["ReduceOnly"]) == int(intent["kind"] == "reduce_only_ioc"))
    _check(_uint(info["Type"]) == _uint(info["TimeInForce"]) == _uint(info["OrderExpiry"]) == 0)
    _check(_uint(info.get("TriggerPrice", 0)) == 0)
    _check(_uint(info["Price"], 2**31) == _amount(intent["price"]) * 10**price_decimals)
    _check(_uint(info["BaseAmount"]) == _amount(intent["qty"]) * 10**size_decimals)
    return nonce


def _nonce_sample(sample, account, slot):
    _check(sample.keys() == {"started_ns", "ended_ns", "account_index", "api_key_index", "reply"})
    _check(_uint(sample["account_index"]) == account and _uint(sample["api_key_index"]) == slot)
    reply = sample["reply"]
    _check(type(reply) is dict and reply.keys() == {"code", "nonce"} and _uint(reply["code"]) == 200)
    return _uint(reply["nonce"], 2**63 - 1024)


def review_stop_nonce(
    records, *, account, market, expected_key_slot, price_decimals, size_decimals, tx, before, position, after
):
    """Compare two post-stop nextNonce reads with a *different*, settled control transaction.

    The caller must independently bind the build, network, account, registered
    taker slot, market precision and live read provenance. Never infer the
    disputed nonce from its COI, or turn a stable nextNonce into an outcome.
    """
    blocked = dict(
        status="unverified",
        control_matched=False,
        nonce_stable=False,
        next_is_control_plus_one=False,
        next_beyond_control_plus_one=False,
        net_matches_prior=False,
        disputed_nonce_verified=False,
        venue_delivery_verified=False,
        terminal_verified=False,
        live_authorized=False,
    )
    try:
        _check(_uint(account) > 0)
        _uint(market, 2**32)
        slot = _uint(expected_key_slot, 255)
        _uint(price_decimals, 13)
        _uint(size_decimals, 13)
        trace = review_stop_trace(records)
        _check(trace["e33be142_owned_replay"] == "prior_net_matches_reduction")
        _check(trace["e33be142_normalization"] == "all_compatible_scales_pass")
        _check(trace["e33be142_poll_clock"] == "compatible")
        _, pending, close, prior, signed = _attempts(records)
        header = records[0]
        context = header["context"]
        _check(header["venue"] == "entropy_x_lighter" and _uint(header["session_epoch"]) > 0)
        _check(header["journal_ns"] >= 10**18)
        _check(context["network"] == "mainnet" and context["dry_run"] is False and context["live_enabled"] is True)
        _check(_uint(context["lighter_rh_market_id"]) == market == pending["market_id"])
        primary, _, hedge = header["symbol"].partition("/")
        _check(primary and hedge and primary == context["arcus_symbol"])
        for item in (header, context, pending, signed, close, records[-2], records[-1]):
            _control_scope(item, account, market, slot)
        for group in prior:
            for item in group:
                _control_scope(item, account, market, slot)
        # The same legacy trading client encoded its orders on fixed grids.
        # A valid scale for the control may still contradict a later signature.
        for intent in (pending, *(group[0] for group in prior)):
            for field, digits in (("price", price_decimals), ("qty", size_decimals)):
                scale = 10**digits
                units = _legacy_units(intent[field], intent["side"], field == "price", scale)
                _check(units is not None and units == _amount(intent[field]) * scale)
        nonce = _control_nonce(tx, prior[-1], account, market, slot, price_decimals, size_decimals)
        # All three measurements must be independently sourced after shutdown.
        last = records[-1]["journal_ns"]
        for sample in (before, position, after):
            _check(type(sample) is dict)
            start, end = _uint(sample["started_ns"]), _uint(sample["ended_ns"])
            _check(last < start < end)
            last = end
        _check(last - before["started_ns"] <= 60_000_000_000)
        first = _nonce_sample(before, account, slot)
        final = _nonce_sample(after, account, slot)
        _check(before["reply"] is not after["reply"] and nonce < first == final)
        _check(position.keys() == {"started_ns", "ended_ns", "account_index", "market_id", "net"})
        _check(_uint(position["account_index"]) == account and _uint(position["market_id"]) == market)
        net = position["net"]
        observed = -_amount(net[1:]) if net.startswith("-") else _amount(net)
        _check((observed * 10**size_decimals).denominator == 1)
        prior_net = _amount(close["qty"]) * (1 if close["side"] == "SELL" else -1)
        return dict(
            blocked,
            status="diagnostic_only",
            control_matched=True,
            nonce_stable=True,
            next_is_control_plus_one=first == nonce + 1,
            next_beyond_control_plus_one=first > nonce + 1,
            net_matches_prior=observed == prior_net,
        )
    except (ValueError, TypeError, LookupError, ArithmeticError, AttributeError, RecursionError):
        return blocked


_TRACKER_REJECT = "Order state requires reconciliation before unverified reduce-only order"
_READ_ERRORS = frozenset(
    {
        "Position response does not match the Lighter account",
        "Position response lists the Lighter account more than once",
        "Position response lists the Lighter market more than once",
        "Invalid Lighter position snapshot",
        "get_position HTTP 429 Too Many Requests",
        "get_position HTTP 403 Forbidden",
        "get_position HTTP 405 Method Not Allowed",
        "get_position HTTP 503 Service Unavailable",
    }
)
_SOURCE = {"invocation_id", "boot_id", "pid"}
_EVENT = _SOURCE | {"message", "emitted_us"}
_STAGES = ("risk_to_signed_ns", "signed_to_submit_ns", "submit_to_ack_ns", "ack_to_terminal_ns")
_LATENCY = (
    _EVENT
    | set(_STAGES)
    | {"venue", "network", "transport", "clock_domain", "tif", "reduce_only", "is_buy", "terminal_proven"}
)


def _matched_reduction(records, invocation):
    trace = review_stop_trace(records)
    _check(trace["e33be142_same_client_candidates"] == "position_read_or_tracker_reconciliation")
    _check(trace["e33be142_poll_clock"] == "compatible")
    _check(trace["e33be142_owned_replay"] == "prior_net_matches_reduction")
    start = records[0]
    context = start["context"]
    _check(start["venue"] == "entropy_x_lighter" and _uint(start["session_epoch"]) > 0)
    _check(start["journal_ns"] >= 10**18)
    _check(context["network"] == "mainnet" and context["dry_run"] is False and context["live_enabled"] is True)
    _check(_uint(context["lighter_rh_market_id"]) == records[-3]["market_id"])
    primary, _, hedge = start["symbol"].partition("/")
    _check(primary and hedge and primary == context["arcus_symbol"])
    _check(type(invocation) is dict and invocation.keys() == _SOURCE)
    for key in ("invocation_id", "boot_id"):
        tag = invocation[key]
        _check(type(tag) is str and re.fullmatch("[0-9a-f]{32}", tag) and int(tag, 16))
    _check(invocation["boot_id"] != invocation["invocation_id"])
    _check(_uint(invocation["pid"], 2**31) > 0)
    return records[-3]


def _failure_window(invocation, events, tail):
    _check(type(events) is list and len(events) == 4)
    # The signed order failed after signing. The successful Arcus reduction
    # journals its terminal BEFORE emitting latency. The failed reduction
    # emits latency BEFORE journaling pre_submit_failed, then logs the error.
    for event, (left, right) in zip(events, ((1, 2), (4, 5), (5, 6), (6, 7)), strict=True):
        _check(type(event) is dict and type(event["pid"]) is int)
        _check(all(event[key] == invocation[key] for key in _SOURCE))
        emitted = _uint(event["emitted_us"]) * 1000
        _check(tail[left]["journal_ns"] < emitted and emitted + 999 < tail[right]["journal_ns"])
    measured_ns = 0
    for i, event in enumerate(events[:3]):
        _check(event.keys() == _LATENCY and event["message"] == "track02_order_latency")
        _check(event["venue"] == ("arcus" if i == 1 else "lighter_core"))
        _check(event["network"] == "mainnet" and event["clock_domain"] == "monotonic_delta")
        _check(event["tif"] == "Ioc" and event["reduce_only"] is (i != 0))
        _check(event["terminal_proven"] is (i == 1))
        _check(event["is_buy"] is (tail[(0, 2, 5)[i]]["side"] == "BUY"))
        for j, key in enumerate(_STAGES):
            # Arcus REST sets Signed and VenueAck but never WireSent.
            if j in ((0, 1), (0, 3), ())[i]:
                measured_ns += _uint(event[key])
            else:
                _check(event[key] is None)
    # These sequential, disjoint stages share one process clock in e33be142.
    # Its stamps range from 1 to u64::MAX. Wall times give no duration bound.
    _check(measured_ns <= 2**64 - 2)
    _check(events[0]["transport"] == "lighter_ws" and events[1]["transport"] == "rest")
    error = events[3]
    _check(error.keys() == _EVENT | {"leg", "error"})
    _check(error["message"] == "shutdown flatten error" and error["leg"] == "Lighter")
    _check(type(error["error"]) is str)
    if events[2]["transport"] == "rest":
        # The default label survives only if placement was not entered,
        # conditional on the same WS bundle and compatible normalization.
        _check(error["error"] in _READ_ERRORS)
        return "position_read"
    _check(events[2]["transport"] in ("lighter_ws", "rest_fallback") and error["error"] == _TRACKER_REJECT)
    return "tracker_reconciliation"


def review_stop_failure(records, *, invocation, events):
    """Correlate one e33be142 stderr tail with an independently bound invocation.

    The caller verifies source integrity, application clock, build, account,
    uninterrupted WS client identity and completeness of the projected events.
    An invocation is not a call ID. Never attest the disputed order here.
    """
    blocked = dict(
        status="unverified",
        failure_branch="unknown",
        local_trace_matched=False,
        venue_delivery_verified=False,
        terminal_verified=False,
        live_authorized=False,
    )
    try:
        _matched_reduction(records, invocation)
        branch = _failure_window(invocation, events, records[-8:])
        return dict(blocked, status="diagnostic_only", failure_branch=branch, local_trace_matched=True)
    except (ValueError, TypeError, KeyError, AttributeError, ArithmeticError, IndexError):
        return blocked


def review_stop_filtered_error(records, *, invocation, rust_log, errors):
    """Check a complete ERROR projection when INFO was disabled at launch.

    Require independently retained RUST_LOG, uninterrupted application stderr
    and the same process, client and tracker bindings as review_stop_failure.
    Supply every shutdown flatten error for this invocation. A missing INFO
    record does not establish filtering. Never use this path for a log gap.
    """
    blocked = dict(
        status="unverified",
        failure_branch="unknown",
        venue_delivery_verified=False,
        terminal_verified=False,
        live_authorized=False,
    )
    try:
        _matched_reduction(records, invocation)
        _check(rust_log in ("error", "warn"))
        _check(type(errors) is list and len(errors) == 1)
        event = errors[0]
        _check(type(event) is dict and event.keys() == _EVENT | {"level", "target", "leg", "error"})
        _check(type(event["pid"]) is int and all(event[k] == invocation[k] for k in _SOURCE))
        _check(event["level"] == "ERROR" and event["target"] == "aleph_tx::runtime::runners::arcus_lighter::live_exec")
        _check(event["message"] == "shutdown flatten error" and event["leg"] == "Lighter")
        # e33be142 live_exec.rs:578-649 visits Arcus then Lighter once.
        # The latter emits this error after recording its failed intent.
        emitted = _uint(event["emitted_us"]) * 1000
        _check(records[-2]["journal_ns"] < emitted and emitted + 999 < records[-1]["journal_ns"])
        reason = event["error"]
        _check(type(reason) is str and (reason == _TRACKER_REJECT or reason in _READ_ERRORS))
        branch = "tracker_reconciliation" if reason == _TRACKER_REJECT else "position_read"
        return dict(blocked, status="diagnostic_only", failure_branch=branch)
    except (ValueError, TypeError, LookupError, AttributeError, ArithmeticError):
        return blocked


_POSITION_CALL = _SOURCE | {
    "client_id",
    "caller",
    "method",
    "url",
    "started_ns",
    "headers_ns",
    "returned_ns",
    "http_status",
    "error",
    "position_evidence",
}


def review_stop_position_call(records, *, invocation, account, market, calls, events=None):
    """Check a retained application call trace of the e33be142 reduction.

    Requires independently bound build, invocation, unchanged tracker and
    client, reliable application clock and complete trace of the nested call.
    The call's parent client ID and returned PositionEvidence must come from
    the application trace. Never infer them from a URL or a 200 response.
    Pass any retained stderr evidence too. Nothing here proves delivery.
    """
    blocked = dict(
        status="unverified",
        failure_branch="unknown",
        venue_delivery_verified=False,
        terminal_verified=False,
        live_authorized=False,
    )
    try:
        close = _matched_reduction(records, invocation)
        _check(_uint(account) > 0 and _uint(market, 2**32) == close["market_id"])
        for item in (records[0], records[0]["context"], records[-8], records[-7], *records[-3:]):
            _fill_scope(item, account, market)
        _check(type(calls) is list and len(calls) == 1)
        call = calls[0]
        _check(type(call) is dict and call.keys() == _POSITION_CALL)
        _check(type(call["pid"]) is int and all(call[k] == invocation[k] for k in _SOURCE))
        _check(call["client_id"] == close["client_id"])
        _check(call["caller"] == "execute_lighter_leg/lighter_position_ws_or_rest/position_evidence")
        _check(
            call["method"] == "GET"
            and call["url"] == f"https://mainnet.zklighter.elliot.ai/api/v1/account?by=index&value={account}"
        )
        start, headers, end = (_uint(call[k]) for k in ("started_ns", "headers_ns", "returned_ns"))
        _check(close["journal_ns"] < start < headers < end < records[-2]["journal_ns"])
        status, proof = _uint(call["http_status"]), call["position_evidence"]
        if status == 200:
            # Require the *returned* typed value, not bytes that might never
            # have been consumed, parsed or accepted by the trading client.
            _check(call["error"] is None and type(proof) is dict)
            _check(proof.keys() == {"account_index", "market_id", "position", "transaction_time"})
            _check(_uint(proof["account_index"]) == account and _uint(proof["market_id"]) == market)
            stamp = proof["transaction_time"]
            _check(stamp is None or _uint(stamp, 2**64) > 0)
            raw = proof["position"]
            _check(type(raw) is str and _DECIMAL.fullmatch(raw.removeprefix("-")))
            _check(int(raw.removeprefix("-").replace(".", "")) < 2**96)
            # The previous ambiguous submit dropped the armed SubmissionGuard.
            # After a successful position read and compatible normalization,
            # ensure_can_place(None) checks the tracker before nonce sync.
            branch = "tracker_reconciliation"
        else:
            # fetch_account bails immediately on the final response status.
            # A WAF latch before the GET or a gateway trace cannot supply it.
            _check(proof is None and 400 <= status <= 599)
            _check(call["error"] in _READ_ERRORS and call["error"].startswith(f"get_position HTTP {status} "))
            branch = "position_read"
        if events is not None:
            _check(_failure_window(invocation, events, records[-8:]) == branch)
            _check(end < events[2]["emitted_us"] * 1000)
            _check(status == 200 or call["error"] == events[3]["error"])
        return dict(blocked, status="diagnostic_only", failure_branch=branch)
    except (ValueError, TypeError, LookupError, AttributeError, ArithmeticError):
        return blocked


_FILL_FIELDS = {"market_id", "timestamp", "is_ask", "base_amount", "quote_amount", "type", "order_id", "trade_id"}


def _fill_scope(row, account, market):
    _check(row.get("network", "mainnet") == "mainnet")
    for key, expected in (
        ("chain_id", 304),
        ("account_index", account),
        ("owner_account_index", account),
        ("market_id", market),
        ("market_index", market),
    ):
        if key in row:
            _check(_uint(row[key]) == expected)


def _order_fill_index(account, market, orders):
    index, clients = {}, set()
    for row in orders:
        _fill_scope(row, account, market)
        _check(row["owner_account_index"] == account and row["market_index"] == market)
        oid = _uint(row["order_index"])
        coi = _uint(row["client_order_index"], 2**48)
        _check(oid > 0 and oid not in index and coi > 0 and coi not in clients)
        _check(row.get("order_id", str(oid)) == str(oid))
        ask = row["is_ask"]
        _check(type(ask) is bool and row.get("side", "") in ("", "sell" if ask else "buy"))
        initial, done, left, value = (
            _amount(row[key])
            for key in ("initial_base_amount", "filled_base_amount", "remaining_base_amount", "filled_quote_amount")
        )
        _check(0 < done <= initial and left <= initial - done and value > 0)
        status = row["status"]
        _check(status in ("filled", "canceled", "cancelled") and (status == "filled") == (done == initial))
        index[oid] = (coi, ask, done, value)
        clients.add(coi)
    return index, clients


def _execution_totals(entries, account, market, index, *, trade_history):
    seen, totals, clocks = set(), {}, {}
    all_clients = True
    for row in entries:
        _fill_scope(row, account, market)
        _check(row["market_id"] == market)
        ts = _uint(row["timestamp"])
        _check(10**12 <= ts < 10**13)
        if trade_history:
            tid = _uint(row["trade_id"])
            _check(row["type"] == "trade" and tid > 0 and tid not in seen)
            seen.add(tid)
            ask = _uint(row["ask_account_id"]) == account
            _check(ask != (_uint(row["bid_account_id"]) == account))
            side = "ask" if ask else "bid"
            oid = _uint(row[side + "_id"])
            client = row.get(side + "_client_id")
            if client is None:
                all_clients = False
            else:
                _check(index[oid][0] == _uint(client))
            qty = _amount(row["size"])
            value = _amount(row["price"]) * qty
        else:
            # The account fill projection has no usable ordinary trade identity.
            _check(row.keys() == _FILL_FIELDS and row["type"] == "order" and row["trade_id"] == "0")
            _check(re.fullmatch("[1-9][0-9]{0,18}", row["order_id"]))
            oid = _uint(int(row["order_id"]))
            _check(oid not in totals)
            ask = row["is_ask"]
            qty = _amount(row["base_amount"])
            value = _amount(row["quote_amount"])
        _check(index[oid][1] is ask and qty > 0 and value > 0)
        base, quote = totals.get(oid, (Fraction(), Fraction()))
        totals[oid] = base + qty, quote + value
        base, quote = clocks.get((oid, ts), (Fraction(), Fraction()))
        clocks[oid, ts] = base + qty, quote + value
    return totals, clocks, all_clients


def review_order_fills(*, account, market, orders, trades, fills, disputed_coi=None):
    """Cross-check a common, independently scoped interval of positive orders.

    The caller verifies full pages, account, network and receipt provenance.
    Matching fill totals cannot establish non-delivery or an order terminal.
    """
    blocked = dict(
        status="unverified",
        orders_matched=False,
        clocks_matched=False,
        amounts_matched=False,
        all_trade_clients_checked=False,
        disputed_coi_checked=False,
        disputed_coi_matched=False,
        venue_delivery_verified=False,
        terminal_verified=False,
        live_authorized=False,
    )
    try:
        _check(_uint(account) > 0)
        _uint(market, 2**32)
        if disputed_coi is not None:
            _check(_uint(disputed_coi, 2**48) > 0)
        for entries in (orders, trades, fills):
            _check(type(entries) is list and 0 < len(entries) <= 4096 and all(type(v) is dict for v in entries))
        index, clients = _order_fill_index(account, market, orders)
        ledger, times, checked = _execution_totals(trades, account, market, index, trade_history=True)
        snapshot, stamps, _ = _execution_totals(fills, account, market, index, trade_history=False)
        _check(ledger == snapshot == {oid: row[2:] for oid, row in index.items()})
        _check(times == stamps)
        return dict(
            blocked,
            status="diagnostic_only",
            orders_matched=True,
            clocks_matched=True,
            amounts_matched=True,
            all_trade_clients_checked=checked,
            disputed_coi_checked=disputed_coi is not None,
            disputed_coi_matched=disputed_coi in clients,
        )
    except (TypeError, ArithmeticError, ValueError, LookupError, AttributeError):
        return blocked
