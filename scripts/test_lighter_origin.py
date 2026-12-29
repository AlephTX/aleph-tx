"""Synthetic order, fill, journal, and independent creation projections only."""

import copy
import json
import unittest
from typing import Any

if __package__:
    from .lighter_origin import correlate, correlate_taker_tx
else:
    from lighter_origin import correlate, correlate_taker_tx

_TIME = 1_700_000_000_000


def example(*, ask=False, maker=False, i=1) -> dict[str, Any]:
    oid, coi, tx = i + 10, i + 30, str(i) * 80
    pending = dict(
        event="intent_pending_create",
        client_id=f"l-000f-{i:012x}",
        venue="lighter",
        market_id=71,
        side="SELL" if ask else "BUY",
        qty="2",
        price="10",
        kind="sequential_alo" if maker else "sequential_ioc",
        journal_ns=(_TIME + 1) * 10**6,
    )
    signed = dict(
        event="intent_accepted202",
        client_id=pending["client_id"],
        order_id=tx,
        status=f"signed_pre_send:coi={coi};qty=2.00;price=10",
        journal_ns=(_TIME + 2) * 10**6,
    )
    submitted = dict(signed, status=f"submitted:coi={coi}", http_status=200, journal_ns=(_TIME + 8) * 10**6)
    source = dict(
        order_index=oid,
        chain_id=304,
        account_index=42,
        market_id=71,
        binary_sha256="a" * 64,
        process_sha256="b" * 64,
        started_at_ms=_TIME,
        session=dict(
            event="session_start",
            session_epoch=15,
            track="sequential_basis",
            venue="entropy_x_lighter",
            symbol="FAKE/TEST",
            journal_ns=_TIME * 10**6,
            context=dict(network="mainnet", dry_run=False, live_enabled=True, lighter_rh_market_id=71),
        ),
        pending=pending,
        signed=signed,
        submitted=submitted,
    )
    terms = dict(
        owner_account_index=42,
        market_index=71,
        order_index=oid,
        client_order_index=coi,
        nonce=100 + i,
        is_ask=ask,
        reduce_only=False,
        type="limit",
        time_in_force="post-only" if maker else "immediate-or-cancel",
        initial_base_amount="2",
        price="10.0",
    )
    creation = dict(terms, event="create_order", chain_id=304, tx_hash=tx, created_at_ms=_TIME + 3)
    order = dict(
        terms,
        status="filled",
        created_at=_TIME // 1000,
        filled_base_amount="2.0",
        filled_quote_amount="20",
        remaining_base_amount="0",
    )
    fills = [
        dict(
            type="trade",
            market_id=71,
            trade_id=i * 10 + n,
            ask_account_id=42 if ask else 99,
            bid_account_id=99 if ask else 42,
            ask_id=oid if ask else 93,
            bid_id=93 if ask else oid,
            ask_client_id=coi if ask else 87,
            bid_client_id=87 if ask else coi,
            is_maker_ask=ask == maker,
            size="1",
            price="10",
            timestamp=_TIME + 4 + n,
        )
        for n in (1, 0)
    ]
    return dict(account=42, market=71, orders=[order], trades=fills, sources=[source], creations=[creation])


def two():
    a, b = example(), example(i=2, maker=True, ask=True)
    for key in ("orders", "trades", "sources", "creations"):
        a[key].extend(b[key])
    return a


class TestOrigin(unittest.TestCase):
    def check(self, payload, *, joined=False, status="diagnostic_only"):
        response = correlate(**payload)
        self.assertEqual(response["status"], status)
        self.assertIs(response["single_process_join"], joined)
        for key in ("origin_strategy_verified", "provenance_verified", "live_authorized"):
            self.assertIs(response[key], False)
        self.assertTrue(all(type(v) is bool for k, v in response.items() if k != "status"))
        return response

    def test_each_owner_and_liquidity_side(self):
        for ask in (True, False):
            for maker in (True, False):
                d = example(ask=ask, maker=maker)
                original = copy.deepcopy(d)
                r = self.check(d, joined=True)
                self.assertEqual(d, original)
                self.assertIs(r["all_maker"], maker)
                self.assertIs(r["all_taker"], not maker)

    def test_legacy_side_blank_or_absent_keeps_owner_checks(self):
        for ask in (True, False):
            d = example(ask=ask)
            self.check(d, joined=True)
            for row in (d["orders"][0], d["creations"][0]):
                for side in ("", "sell" if ask else "buy"):
                    row["side"] = side
                    self.check(d, joined=True)
                for bad in (None, " ", False, "buy" if ask else "sell"):
                    row["side"] = bad
                    self.check(d, status="unverified")
                row["side"] = ""
            d["trades"][0]["size"] = "0.5"
            self.check(d, status="unverified")
            d["trades"][0]["size"] = "1"
            d["orders"][0]["is_ask"] = not ask
            self.check(d, status="unverified")

    def test_partial_ioc_ack_loss_needs_venue_creation(self):
        d = example()
        d["sources"][0].pop("submitted")
        d["trades"].pop()
        d["orders"][0].update(
            status="canceled", filled_base_amount="1", filled_quote_amount="10", remaining_base_amount="1"
        )
        self.check(d, joined=True)
        d["creations"].clear()
        self.assertTrue(self.check(d)["any_sender_candidate"])

    def test_weak_evidence_never_joins(self):
        d = example(maker=True)
        for f in d["trades"]:
            f["tx_hash"] = d["sources"][0]["signed"]["order_id"]
        d["creations"].clear()
        self.assertFalse(self.check(d)["any_create_hash_join"])
        d["sources"].clear()
        self.assertFalse(self.check(d)["any_sender_candidate"])
        d["sources"] = [dict(event="order", origin_strategy_verified=True)]
        self.check(d, status="unverified")

    def test_queue_coi_even_with_create_does_not_bind(self):
        d = example(maker=True)
        s = d["sources"][0]
        del s["signed"], s["submitted"]
        s["session"].update(track="track03_lighter_queue_mm", venue="core", context=None)
        s["pending"].update(venue="core", kind="post_only_open", side="buy", client_id="31")
        self.assertTrue(self.check(d)["any_sender_candidate"])
        s["pending"]["venue"] = "robinhood"
        self.check(d, status="unverified")

    def test_check_optional_terminal(self):
        d = example()
        s = d["sources"][0]
        s["terminal"] = dict(
            event="intent_terminal",
            client_id=s["pending"]["client_id"],
            order_id=s["signed"]["order_id"],
            journal_ns=(_TIME + 9) * 10**6,
            filled_qty="2",
            avg_price="10",
            status="filled",
        )
        self.check(d, joined=True)
        s["terminal"]["filled_qty"] = "1"
        self.check(d, status="unverified")

    def test_coverage_and_ambiguity(self):
        self.check(two(), joined=True)
        for key in ("sources", "creations"):
            d = two()
            d[key].pop()
            self.assertTrue(self.check(d)["any_create_hash_join"])
        d = two()
        d["sources"][1]["process_sha256"] = "d" * 64
        self.assertTrue(self.check(d)["all_create_hash_joins"])
        d = two()
        d["sources"][1]["binary_sha256"] = "e" * 64
        self.check(d, status="unverified")
        for key in ("sources", "creations", "trades", "orders"):
            d = example()
            d[key].append(copy.deepcopy(d[key][0]))
            self.check(d, status="unverified")

    def test_non_unique_client_ids(self):
        d = two()
        for k in ("orders", "creations"):
            d[k][1]["client_order_index"] = 31
        for f in d["trades"][2:]:
            f["ask_client_id"] = 31
        for k in ("signed", "submitted"):
            r = d["sources"][1][k]
            r["status"] = r["status"].replace("coi=32", "coi=31")
        self.assertFalse(self.check(d)["all_client_ids_distinct"])

    def test_missing_owner_client_id_non_trade_or_foreign_counter(self):
        d = example()
        del d["trades"][0]["bid_client_id"]
        self.assertFalse(self.check(d)["all_fill_client_ids_matched"])
        d = example()
        d["trades"][0]["type"] = "liquidation"
        self.assertFalse(self.check(d)["all_regular_trades"])
        d = example()
        d.update(sources=[], creations=[])
        for coi in (0, 2**48, 2**47 + 500):
            d["orders"][0]["client_order_index"] = coi
            for f in d["trades"]:
                f["bid_client_id"] = coi
            self.assertIs(self.check(d)["all_client_ids_in_current_range"], 0 < coi < 2**48)

    def test_mismatches_fail_closed(self):
        for path, value in (
            ("account", True),
            ("sources.0.chain_id", 466324),
            ("sources.0.market_id", 23),
            ("sources.0.account_index", 41),
            ("sources.0.started_at_ms", _TIME + 2),
            ("sources.0.session.session_epoch", 14),
            ("sources.0.session.venue", "arcus_x_robinhood"),
            ("sources.0.session.context.live_enabled", False),
            ("sources.0.session.context.dry_run", True),
            ("sources.0.session.context.lighter_rh_market_id", 81),
            ("sources.0.process_sha256", "0" * 64),
            ("sources.0.pending.qty", "2.00001"),
            ("sources.0.pending.kind", "reduce_only_ioc"),
            ("sources.0.pending.journal_ns", (_TIME + 3) * 10**6),
            ("sources.0.signed.status", "signed_pre_send:coi=31;qty=2;price=11"),
            ("sources.0.signed.status", "signed_pre_send:coi=30;qty=2;price=10"),
            ("sources.0.signed.client_id", "other"),
            ("sources.0.signed.order_id", "2" * 80),
            ("sources.0.signed.journal_ns", (_TIME + 4) * 10**6),
            ("sources.0.submitted.order_id", "2" * 80),
            ("sources.0.submitted.http_status", 202),
            ("creations.0.event", "trade"),
            ("creations.0.nonce", False),
            ("creations.0.created_at_ms", _TIME + 5),
            ("creations.0.tx_hash", "3" * 80),
            ("creations.0.reduce_only", True),
            ("orders.0.owner_account_index", 43),
            ("orders.0.market_index", 73),
            ("orders.0.status", "open"),
            ("orders.0.filled_quote_amount", "20.000000000000001"),
            ("orders.0.side", "sell"),
            ("trades.0.bid_id", 93),
            ("trades.0.bid_client_id", 0),
            ("trades.0.ask_account_id", 42),
            ("trades.0.is_maker_ask", False),
            ("trades.0.price", "1e1"),
            ("trades.0.timestamp", _TIME // 1000),
            ("trades.0.network", "testnet"),
            ("trades.0.trade_id", True),
            ("trades", []),
            ("sources", None),
        ):
            with self.subTest(path=path):
                d = example()
                current: Any = d
                *keys, key = path.split(".")
                for k in keys:
                    current = current[int(k) if k.isdigit() else k]
                current[key] = value
                self.check(d, status="unverified")


def taker(*, ask=True) -> dict[str, Any]:
    example_data = example(ask=ask)
    order = example_data["orders"][0]
    order["side"] = ""
    info = dict(
        AccountIndex=42,
        ApiKeyIndex=8,
        MarketIndex=71,
        ClientOrderIndex=31,
        Nonce=101,
        IsAsk=int(ask),
        BaseAmount=2000,
        Price=1000,
        Type=0,
        TimeInForce=0,
        ReduceOnly=0,
        TriggerPrice=0,
    )
    query = dict(account_index=42, api_key_index=8, hash="1" * 80, info=json.dumps(info), type=14, status=3)
    for trade in example_data["trades"]:
        trade["tx_hash"] = query["hash"]
    return dict(
        account=42,
        market=71,
        order=order,
        trades=example_data["trades"],
        tx=dict(code=200, tx=query),
        expected_key_slot=8,
        price_decimals=2,
        size_decimals=3,
    )


class TestTakerTx(unittest.TestCase):
    def check(self, d, *, valid=False, slot=False):
        r = correlate_taker_tx(**d)
        self.assertIs(r["taker_tx_matched"], valid)
        self.assertIs(r["expected_slot_match"], slot)
        self.assertEqual(r["status"], "diagnostic_only" if valid else "unverified")
        self.assertTrue(all(type(v) is bool for k, v in r.items() if k != "status"))
        self.assertFalse(r["live_authorized"] or r["origin_strategy_verified"] or r["provenance_verified"])

    def test_sides_and_key_scope(self):
        for ask in (True, False):
            d = taker(ask=ask)
            self.check(d, valid=True, slot=True)
            d["tx"] = dict(d["tx"]["tx"], code=200)
            d["expected_key_slot"] = [3, 8]
            self.check(d, valid=True, slot=True)
            d["expected_key_slot"] = 3
            self.check(d, valid=True)

    def test_order_nonce_is_not_the_transaction_nonce(self):
        d = taker()
        self.assertTrue(correlate_taker_tx(**d)["order_nonce_equal"])
        d["order"]["nonce"] = 931
        self.check(d, valid=True, slot=True)
        self.assertFalse(correlate_taker_tx(**d)["order_nonce_equal"])

    def test_prior_layers_do_not_authorize_slot_claim(self):
        d = taker()
        d["price_decimals"] = 1
        r = correlate_taker_tx(**d)
        self.check(d)
        self.assertTrue(r["taker_order_matched"] and r["create_tx_hash_matched"] and r["create_scope_matched"])
        d["tx"]["tx"]["hash"] = "a" * 80
        r = correlate_taker_tx(**d)
        self.assertFalse(r["create_tx_hash_matched"] or r["create_scope_matched"])
        self.assertTrue(r["taker_order_matched"])

    def test_partial_fill_uses_initial_quantity(self):
        d = taker()
        d["trades"].pop()
        d["order"].update(
            status="canceled", filled_base_amount="1", filled_quote_amount="10", remaining_base_amount="1"
        )
        self.check(d, valid=True, slot=True)
        q = d["tx"]["tx"]
        q["info"] = json.dumps(dict(json.loads(q["info"]), BaseAmount=1000))
        self.check(d)

    def test_missing_signed_fields_fail_closed(self):
        sample = json.loads(taker()["tx"]["tx"]["info"])
        for field in sample.keys() - {"TriggerPrice"}:
            with self.subTest(key=field):
                d = taker()
                d["tx"]["tx"]["info"] = json.dumps({k: v for k, v in sample.items() if k != field})
                self.check(d)

    def test_taker_is_not_maker_even_if_hash_matches(self):
        d = taker()
        for f in d["trades"]:
            f["is_maker_ask"] = True
        d["order"]["time_in_force"] = "good-till-time"
        q = d["tx"]["tx"]
        q["info"] = json.dumps(dict(json.loads(q["info"]), TimeInForce=1))
        self.check(d)

    def test_fills_and_hash(self):
        for key, value in (
            ("tx_hash", "2" * 80),
            ("ask_client_id", None),
            ("ask_account_id", 99),
            ("ask_id", 93),
            ("type", "liquidation"),
            ("is_maker_ask", True),
        ):
            with self.subTest(key=key):
                d = taker()
                d["trades"][1][key] = value
                self.check(d)
        d = taker()
        d["trades"].pop()
        self.check(d)

    def test_exact_create_info(self):
        for k, v in (
            ("AccountIndex", 43),
            ("ApiKeyIndex", 9),
            ("MarketIndex", 72),
            ("ClientOrderIndex", 32),
            ("Nonce", True),
            ("BaseAmount", 2001),
            ("Price", 1001),
            ("IsAsk", True),
            ("IsAsk", 0),
            ("Type", 1),
            ("TimeInForce", 1),
            ("ReduceOnly", 1),
            ("TriggerPrice", 7),
            ("Orders", []),
        ):
            with self.subTest(key=k):
                d = taker()
                query = d["tx"]["tx"]
                info = json.loads(query["info"])
                info[k] = v
                query["info"] = json.dumps(info)
                self.check(d)
        d = taker()
        q = d["tx"]["tx"]
        q["info"] = '{"Nonce": 101, ' + q["info"][1:]
        self.check(d)

    def test_tx_envelope_and_numeric_types(self):
        for k, v in (
            ("account_index", 24),
            ("api_key_index", 7),
            ("nonce", 104),
            ("hash", "0" * 80),
            ("type", 15),
            ("status", 2),
            ("tx_type", 15),
            ("chain_id", 466324),
            ("info", "[]"),
        ):
            with self.subTest(key=k):
                d = taker()
                d["tx"]["tx"][k] = v
                self.check(d)
        for k, v in (
            ("price_decimals", False),
            ("size_decimals", 2),
            ("expected_key_slot", True),
            ("expected_key_slot", [8, 8]),
            ("expected_key_slot", []),
        ):
            d = taker()
            d[k] = v
            self.check(d)


if __name__ == "__main__":
    unittest.main()
