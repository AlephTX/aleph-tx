"""Correlate a checked Core fill suffix with independent sender and creation records.

No I/O. Callers retain the rows and any identity privately. The returned flags
describe joins in supplied data only. They cannot attest provenance, complete
coverage of a venue feed, authority over an account, or permission to trade.
See docs/LIGHTER_ORDER_ORIGIN.md for the in-memory projection contract.
"""

from __future__ import annotations

import json
import re
from fractions import Fraction

_IOC = "immediate-or-cancel"
_POST = "post-only"
_POLICIES = {("limit", _IOC), ("market", _IOC), ("limit", _POST), ("limit", "good-till-time")}
_SIGNED = re.compile(r"signed_pre_send:coi=([1-9][0-9]{0,14});qty=([0-9.]+);price=([0-9.]+)")


def _require(ok):
    if not ok:
        raise ValueError


def _rows(rows):
    _require(type(rows) is list and len(rows) <= 4096 and all(type(r) is dict for r in rows))
    return rows


def _uint(n):
    _require(type(n) is int and 0 <= n < 2**64)
    return n


def _flag(b):
    _require(type(b) is bool)
    return b


def _amount(s):
    _require(type(s) is str and re.fullmatch(r"[0-9]{1,40}(?:\.[0-9]{1,24})?", s))
    return Fraction(s)


def _scope(r, account, market):
    if "network" in r:
        _require(r["network"] == "mainnet")
    for key, value in (
        ("chain_id", 304),
        ("account_index", account),
        ("owner_account_index", account),
        ("market_id", market),
        ("market_index", market),
    ):
        if key in r:
            _require(_uint(r[key]) == value)


def _venue(account, market, orders, trades):
    """Recheck side, order identity and exact totals, including every fragment."""
    by_oid, clients, totals, seen, makers = {}, set(), {}, set(), set()
    policies, current_ids, fill_clients, ordinary = True, True, True, True
    for o in _rows(orders):
        _scope(o, account, market)
        _require(o["owner_account_index"] == account and o["market_index"] == market)
        oid, coi = _uint(o["order_index"]), _uint(o["client_order_index"])
        _require(oid and oid not in by_oid)
        by_oid[oid] = o
        clients.add(coi)
        current_ids &= 0 < coi < 2**48
        policies &= (o["type"], o["time_in_force"]) in _POLICIES
        _flag(o["is_ask"])
        _flag(o["reduce_only"])
        if o.get("side", "") != "":
            _require(o["side"] == ("sell" if o["is_ask"] else "buy"))
        _require(_amount(o["price"]) > 0)
        initial, filled, left = map(
            _amount, (o["initial_base_amount"], o["filled_base_amount"], o["remaining_base_amount"])
        )
        _require(0 < filled <= initial and left <= initial - filled)
        _require(o["status"] in ("canceled", "cancelled") or (o["status"] == "filled" and initial == filled))
    _require(by_oid)
    for f in _rows(trades):
        _scope(f, account, market)
        ordinary &= f.get("type") == "trade"
        tid, stamp = _uint(f["trade_id"]), _uint(f["timestamp"])
        _require(f["market_id"] == market and 10**12 <= stamp < 10**13 and tid and tid not in seen)
        seen.add(tid)
        ask = _uint(f["ask_account_id"]) == account
        _require(ask != (_uint(f["bid_account_id"]) == account))
        prefix = "ask" if ask else "bid"
        oid = _uint(f[prefix + "_id"])
        o = by_oid[oid]
        _require(o["is_ask"] == ask)
        coi = f.get(prefix + "_client_id")
        if coi is None:
            fill_clients = False
        else:
            _require(_uint(coi) == o["client_order_index"])
            fill_clients &= coi != 0
        maker = ask == _flag(f["is_maker_ask"])
        makers.add(maker)
        _require(o["time_in_force"] not in (_IOC, _POST) or maker == (o["time_in_force"] == _POST))
        qty, px = _amount(f["size"]), _amount(f["price"])
        _require(qty > 0 and px > 0)
        if o["type"] == "limit":
            limit = _amount(o["price"])
            _require(px >= limit if ask else px <= limit)
        size, quote, earliest = totals.get(oid, (0, 0, stamp))
        totals[oid] = size + qty, quote + qty * px, min(earliest, stamp)
    for oid, o in by_oid.items():
        size, value, _ = totals[oid]
        _require((_amount(o["filled_base_amount"]), _amount(o["filled_quote_amount"])) == (size, value))
    return (
        by_oid,
        totals,
        dict(
            all_maker=makers == {True},
            all_taker=makers == {False},
            all_fill_client_ids_matched=fill_clients,
            all_client_ids_distinct=len(clients) == len(by_oid),
            all_client_ids_in_current_range=current_ids,
            all_wire_policies_recognized=policies,
            all_regular_trades=ordinary,
        ),
    )


def _digest(s):
    _require(type(s) is str and re.fullmatch("[0-9a-f]{64}", s) and int(s, 16))
    return s


def _tx(s):
    _require(type(s) is str and re.fullmatch(r"(?:0x)?(?:[a-f0-9]{64}|[a-f0-9]{80})", s))
    s = s.removeprefix("0x")
    _require(int(s, 16))
    return s


def _creation(r, o, first_fill):
    """A projected venue create transaction, never a hash copied from a trade."""
    _require(r["event"] == "create_order" and r["chain_id"] == 304)
    for key in ("owner_account_index", "market_index", "order_index", "client_order_index"):
        _require(_uint(r[key]) == _uint(o[key]))
    # A transaction's nonce and order.nonce are separate fields. Never join on them.
    _uint(r["nonce"])
    for key in ("reduce_only", "is_ask"):
        _require(_flag(r[key]) == o[key])
    if r.get("side", "") != "":
        _require(r["side"] == ("sell" if o["is_ask"] else "buy"))
    for key in ("initial_base_amount", "price"):
        _require(_amount(r[key]) == _amount(o[key]))
    _require((r["type"], r["time_in_force"]) == (o["type"], o["time_in_force"]))
    ms, created = _uint(r["created_at_ms"]), _uint(o["created_at"])
    _require(10**12 <= ms <= first_fill and created in (ms, ms // 1000))
    return _tx(r["tx_hash"]), ms


def _session(s, o):
    """Match the actual runner's session header, including the legacy Core market field name."""
    _require(
        s["chain_id"] == 304 and s["account_index"] == o["owner_account_index"] and s["market_id"] == o["market_index"]
    )
    h = s["session"]
    _require(type(h) is dict and h["event"] == "session_start")
    _scope(h, s["account_index"], s["market_id"])
    epoch, ns = _uint(h["session_epoch"]), _uint(h["journal_ns"])
    _require(0 < epoch < 2**16 and 10**12 <= _uint(s["started_at_ms"]) <= ns // 10**6)
    _require(type(h["symbol"]) is str and 0 < len(h["symbol"]) <= 128)
    if h["track"] == "track03_lighter_queue_mm":
        _require(h["venue"] == "core" and h.get("context") is None)
    else:
        _require(h["track"] == "sequential_basis")
        _require(h["venue"] in ("arcus_x_lighter", "trade_xyz_x_lighter", "entropy_x_lighter"))
        ctx = h["context"]
        _require(type(ctx) is dict and ctx["network"] == "mainnet")
        _scope(ctx, s["account_index"], s["market_id"])
        _require(not _flag(ctx["dry_run"]) and _flag(ctx["live_enabled"]))
        _require(_uint(ctx["lighter_rh_market_id"]) == s["market_id"])
    return (
        _digest(s["binary_sha256"]),
        _digest(s["process_sha256"]),
        s["started_at_ms"],
        epoch,
        ns,
        h["venue"],
        h["symbol"],
    )


def _sender(s, o, first_fill):
    """One per-order projection from an independently scoped process journal."""
    identity = _session(s, o)
    p = s["pending"]
    _require(type(p) is dict and p["event"] == "intent_pending_create")
    _scope(p, s["account_index"], s["market_id"])
    _require(p["market_id"] == s["market_id"] and o["type"] == "limit")
    coi, client = o["client_order_index"], p["client_id"]
    _require(type(client) is str and 0 < len(client) <= 128 and client.strip() == client and 0 < coi < 2**48)
    _require(_amount(p["qty"]) == _amount(o["initial_base_amount"]) and _amount(p["price"]) == _amount(o["price"]))
    ns = _uint(p["journal_ns"])
    _require(s["session"]["journal_ns"] <= ns and ns // 10**6 <= first_fill)
    side, kind = ("sell" if o["is_ask"] else "buy"), p["kind"]
    if s["session"]["track"] == "track03_lighter_queue_mm":
        _require(p["venue"] == "core" and "terminal" not in s)
        _require(client == str(coi) and p["side"] == side and "signed" not in s and "submitted" not in s)
        if kind in ("post_only_open", "post_only_reduce"):
            _require(o["time_in_force"] == _POST and o["reduce_only"] == (kind == "post_only_reduce"))
        else:
            _require(re.fullmatch(r"(?:reduce_only_ioc:.+|shutdown_flatten_[0-9]+)", kind))
            _require(o["time_in_force"] == _IOC and o["reduce_only"])
        return identity, client, None, ns // 10**6
    _require(p["venue"] == "lighter" and p["side"] == side.upper())
    _require(re.fullmatch(r"l-[0-9a-f]{4}-[0-9a-f]{12}", client))
    _require(int(client[2:6], 16) == s["session"]["session_epoch"] and int(client[7:], 16) > 0)
    if kind == "sequential_alo":
        _require(o["time_in_force"] == _POST)
    else:
        _require(o["time_in_force"] == _IOC and kind == ("reduce_only_ioc" if o["reduce_only"] else "sequential_ioc"))
    signed = s["signed"]
    _require(type(signed) is dict and signed["event"] == "intent_accepted202" and signed["client_id"] == client)
    _scope(signed, s["account_index"], s["market_id"])
    _require(signed.get("http_status") is None and ns <= _uint(signed["journal_ns"]) < (first_fill + 1) * 10**6)
    status = signed["status"]
    _require(type(status) is str and len(status) <= 180)
    m = _SIGNED.fullmatch(status)
    if not m:
        raise ValueError
    _require(int(m[1]) == coi and _amount(m[2]) == _amount(p["qty"]) and _amount(m[3]) == _amount(p["price"]))
    tx = _tx(signed["order_id"])
    latest = signed["journal_ns"]
    if "submitted" in s:
        ack = s["submitted"]
        _require(type(ack) is dict and ack["event"] == "intent_accepted202" and ack["client_id"] == client)
        _scope(ack, s["account_index"], s["market_id"])
        _require(_uint(ack["http_status"]) == 200 and ack["status"] == f"submitted:coi={coi}")
        _require(_tx(ack["order_id"]) == tx and _uint(ack["journal_ns"]) >= signed["journal_ns"])
        latest = ack["journal_ns"]
    if "terminal" in s:
        t = s["terminal"]
        _require(type(t) is dict and t["event"] == "intent_terminal" and t["client_id"] == client)
        _scope(t, s["account_index"], s["market_id"])
        _require(_tx(t["order_id"]) == tx and _uint(t["journal_ns"]) >= latest)
        _require(t["status"] == o["status"] and _amount(t["filled_qty"]) == _amount(o["filled_base_amount"]))
        if t.get("avg_price") is not None:
            _require(_amount(t["avg_price"]) * _amount(t["filled_qty"]) == _amount(o["filled_quote_amount"]))
    return identity, client, tx, signed["journal_ns"] // 10**6


def correlate(*, account, market, orders, trades, sources, creations):
    """Each source is a candidate for one venue order, never a caller-supplied verdict."""
    blocked = dict(live_authorized=False, origin_strategy_verified=False, provenance_verified=False)
    try:
        _require(_uint(account) > 0 and _uint(market) < 2**32)
        by_oid, totals, facts = _venue(account, market, orders, trades)
        receipts, hashes = {}, set()
        for r in _rows(creations):
            _scope(r, account, market)
            oid = _uint(r["order_index"])
            tx, ms = _creation(r, by_oid[oid], totals[oid][2])
            _require(oid not in receipts and tx not in hashes)
            receipts[oid] = tx, ms
            hashes.add(tx)
        candidates, intents, signers, joined, signed_hashes = set(), set(), {}, set(), set()
        for s in _rows(sources):
            _scope(s, account, market)
            oid = _uint(s["order_index"])
            identity, client, tx, when = _sender(s, by_oid[oid], totals[oid][2])
            _require(oid not in candidates and (identity, client) not in intents)
            candidates.add(oid)
            intents.add((identity, client))
            _require(signers.setdefault(identity[1], identity) == identity)
            if tx is not None:
                _require(tx not in signed_hashes)
                signed_hashes.add(tx)
            if oid in receipts:
                expected, created = receipts[oid]
                _require(when <= created)
                if tx is not None:
                    _require(tx == expected)
                    joined.add(oid)
        all_joined = (
            joined == by_oid.keys()
            and facts["all_client_ids_distinct"]
            and facts["all_fill_client_ids_matched"]
            and facts["all_regular_trades"]
        )
        return dict(
            blocked,
            status="diagnostic_only",
            **facts,
            any_sender_candidate=bool(candidates),
            any_create_hash_join=bool(joined),
            all_create_hash_joins=all_joined,
            single_process_join=all_joined and len(signers) == 1,
        )
    except (ValueError, TypeError, LookupError, ArithmeticError, AttributeError):
        return dict(blocked, status="unverified", single_process_join=False)


def _unique_object(pairs):
    result = {}
    for k, v in pairs:
        _require(k not in result)
        result[k] = v
    return result


def _json_object(raw):
    _require(type(raw) is str and 0 < len(raw) <= 65536)
    obj = json.loads(raw, object_pairs_hook=_unique_object)
    _require(type(obj) is dict)
    return obj


def _slot(n):
    _require(_uint(n) <= 254)
    return n


def correlate_taker_tx(*, account, market, order, trades, tx, expected_key_slot, price_decimals, size_decimals):
    """Bind one Core taker order to its separately queried create transaction.

    One order can have multiple fills. Each must identify this account on
    exactly the taker side, with the same venue order, COI and transaction.
    A slot match never identifies a process, even for a single expected slot.
    """
    facts = dict(
        live_authorized=False,
        origin_strategy_verified=False,
        provenance_verified=False,
        taker_order_matched=False,
        create_tx_hash_matched=False,
        create_scope_matched=False,
        taker_tx_matched=False,
        expected_slot_match=False,
        order_nonce_equal=False,
    )
    try:
        _require(_uint(account) > 0 and _uint(market) < 2**32)
        _require(_uint(price_decimals) <= 12 and _uint(size_decimals) <= 12)
        slots = expected_key_slot if type(expected_key_slot) is list else [expected_key_slot]
        _require(0 < len(slots) <= 255 and len({_slot(k) for k in slots}) == len(slots))
        _, _, venue = _venue(account, market, [order], trades)
        _require(venue["all_taker"] and venue["all_regular_trades"] and venue["all_fill_client_ids_matched"])
        _require(venue["all_wire_policies_recognized"] and venue["all_client_ids_in_current_range"])
        facts["taker_order_matched"] = True
        _require(type(tx) is dict and _uint(tx["code"]) == 200)
        _scope(tx, account, market)
        q = tx.get("tx", tx)
        _require(type(q) is dict)
        if q is not tx:
            _require(not any(k in tx for k in ("type", "status", "hash", "info", "api_key_index")))
        _require(_uint(q.get("code", 200)) == 200 and _uint(q["type"]) == 14 and _uint(q["status"]) == 3)
        _require(_uint(q.get("tx_type", 14)) == 14)
        _scope(q, account, market)
        digest = _tx(q["hash"])
        _require(len(digest) == 80 and all(_tx(f["tx_hash"]) == digest for f in trades))
        facts["create_tx_hash_matched"] = True
        _require(_uint(q["account_index"]) == account)
        slot = _slot(q["api_key_index"])
        info = _json_object(q["info"])
        _require(_uint(info["AccountIndex"]) == account and _slot(info["ApiKeyIndex"]) == slot)
        _require(
            _uint(info["MarketIndex"]) == market and _uint(info["ClientOrderIndex"]) == order["client_order_index"]
        )
        facts["create_scope_matched"] = True
        nonce = _uint(info["Nonce"])
        order_nonce = _uint(order["nonce"])
        _require(_uint(info["IsAsk"]) == int(order["is_ask"]))
        _require(_uint(info["Price"]) == _amount(order["price"]) * 10**price_decimals)
        _require(_uint(info["BaseAmount"]) == _amount(order["initial_base_amount"]) * 10**size_decimals)
        _require(_uint(info["Type"]) == int(order["type"] == "market"))
        _require(_uint(info["TimeInForce"]) == (0 if order["time_in_force"] == _IOC else 1))
        _require(_uint(info["ReduceOnly"]) == int(order["reduce_only"]))
        _require(_uint(info.get("TriggerPrice", 0)) == 0)
        _require(not any(k in info for k in ("Orders", "Txs", "Transactions")))
        for k, v in (
            ("nonce", info["Nonce"]),
            ("order_index", order["order_index"]),
            ("client_order_index", info["ClientOrderIndex"]),
        ):
            if k in q:
                _require(_uint(q[k]) == v)
        return dict(
            facts,
            status="diagnostic_only",
            taker_tx_matched=True,
            expected_slot_match=slot in slots,
            order_nonce_equal=nonce == order_nonce,
        )
    except (ValueError, TypeError, LookupError, ArithmeticError, AttributeError, RecursionError):
        return dict(facts, status="unverified")
