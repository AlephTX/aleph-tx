"""Only synthetic, non-routable ledger rows."""

import copy
import unittest
from typing import Any

if __package__:
    from .lighter_exposure_review import review, review_order_snapshots
else:
    from lighter_exposure_review import review, review_order_snapshots


def example() -> dict[str, Any]:
    pos = dict(
        market_id=71,
        symbol="TEST",
        position="2",
        sign=1,
        avg_entry_price="11",
        open_order_count=0,
        pending_order_count=0,
        position_tied_order_count=0,
    )
    s = dict(
        index=42,
        account_index=42,
        transaction_time=80,
        total_order_count=0,
        pending_order_count=0,
        total_isolated_order_count=0,
        positions=[pos],
    )
    orders, trades = [], []
    for i, (amount, price, ask, quantity, quote) in enumerate(
        [("2", "10", False, "0", "0"), ("1", "10", True, "2", "20"), ("1", "12", False, "1", "10")], 1
    ):
        orders.insert(
            0,
            dict(
                order_index=i,
                owner_account_index=42,
                market_index=71,
                is_ask=ask,
                reduce_only=ask,
                initial_base_amount=amount,
                filled_base_amount=amount,
                remaining_base_amount="0",
                status="filled",
                filled_quote_amount=str(int(amount) * int(price)),
            ),
        )
        trades.insert(
            0,
            dict(
                market_id=71,
                trade_id=i,
                timestamp=1700000000000 + i,
                ask_account_id=42 if ask else 7,
                bid_account_id=7 if ask else 42,
                ask_id=i if ask else 9,
                bid_id=9 if ask else i,
                is_maker_ask=True,
                size=amount,
                price=price,
                **{
                    ("maker" if ask else "taker") + "_position_size_before": quantity,
                    ("maker" if ask else "taker") + "_entry_quote_before": quote,
                },
            ),
        )
    return dict(
        account=42,
        cutoff_ms=1700000000005,
        before=dict(code=200, accounts=[s]),
        after=dict(code=200, accounts=[copy.deepcopy(s)]),
        active=dict(code=200, orders=[]),
        inactive=dict(code=200, orders=orders),
        history=dict(code=200, trades=trades),
        details=dict(
            code=200,
            order_book_details=[
                dict(market_id=71, market_type="perp", symbol="TEST", size_decimals=2, price_decimals=2)
            ],
        ),
    )


def orders_sample() -> dict[str, Any]:
    d = example()
    frames = dict(type="subscribed/account_all_orders", channel="account_all_orders:42", orders={})
    return dict(
        account=42,
        before=d["before"],
        after=d["after"],
        active=d["active"],
        market_active=dict(code=200, orders=[], market_id=71),
        ws_first=frames,
        ws_last=copy.deepcopy(frames),
        elapsed_ms=7_000,
    )


class OrderSnapshots(unittest.TestCase):
    def check(self, d, ok=False):
        result = review_order_snapshots(**d)
        self.assertIs(result["empty_at_samples"], ok)
        self.assertEqual(result["status"], "diagnostic_only" if ok else "unverified")
        self.assertFalse(result["continuous_coverage"] or result["live_authorized"] or result["provenance_verified"])
        self.assertTrue(all(type(v) is bool for k, v in result.items() if k != "status"))

    def test_separate_fresh_snapshots(self):
        self.check(orders_sample(), True)
        d = orders_sample()
        d["ws_last"]["channel"] = "account_all_orders/42"
        d["ws_first"]["transaction_time"] = 8
        d["ws_last"]["transaction_time"] = 9
        self.check(d, True)
        d["ws_last"]["transaction_time"] = 7
        self.check(d)
        del d["ws_last"]["transaction_time"]
        self.check(d)

    def test_empty_delta_foreign_channel_pagination_and_order_are_not_empty_proof(self):
        for key in ("active", "market_active", "ws_first", "ws_last"):
            cases = [
                ("account_index", 99),
                ("code", 429),
                ("market_index", 55),
                ("orders", [{"x": 1}]),
                ("has_more", True),
                ("total_isolated_order_count", 1),
                ("position_tied_order_count", True),
                ("next_cursor", "x"),
                ("partial", True),
                ("chain_id", 466324),
            ]
            if key.startswith("ws"):
                cases += [
                    ("type", "update/account_all_orders"),
                    ("channel", "account_all_orders:43"),
                    ("orders", []),
                    ("orders", {"71": []}),
                ]
            else:
                cases += [("orders", {})]
            if key != "market_active":
                cases.append(("market_id", 71))
            for field, bad in cases:
                with self.subTest(key=key, field=field):
                    d = orders_sample()
                    d[key][field] = bad
                    self.check(d)

    def test_no_reuse_or_unbounded_clock(self):
        for value in (-1, 0, True, "500", 20001):
            self.check(dict(orders_sample(), elapsed_ms=value))
        for a, b in (("active", "market_active"), ("ws_first", "ws_last"), ("before", "after")):
            d = orders_sample()
            d[b] = d[a]
            self.check(d)

    def test_adjacent_accounts_and_all_positions_must_agree(self):
        for snapshot in ("before", "after"):
            for key in (
                "index",
                "account_index",
                "total_order_count",
                "pending_order_count",
                "total_isolated_order_count",
                "transaction_time",
            ):
                d = orders_sample()
                d[snapshot]["accounts"][0][key] += 1
                self.check(d)
            for key in ("open_order_count", "pending_order_count", "position_tied_order_count"):
                d = orders_sample()
                rows = d[snapshot]["accounts"][0]["positions"]
                rows.append(dict(rows[0], market_id=72, position="0"))
                rows[1][key] = 1
                self.check(d)


class Review(unittest.TestCase):
    def test_exact(self):
        result = review(**example())
        self.assertTrue(
            all(
                result[k]
                for k in (
                    "quantity_reconciled",
                    "full_order_quote_matched",
                    "before_quotes_exact",
                    "last_step_average_exact",
                    "average_exact",
                    "all_fills_precede_cutoff",
                    "current_side_predates_cutoff",
                    "empty_active_response",
                )
            )
        )
        self.assertFalse(
            result["live_authorized"] or result["origin_strategy_verified"] or result["provenance_verified"]
        )
        self.assertNotIn("TEST", str(result))

    def test_bad_links(self):
        for key, change in [
            ("account", True),
            ("cutoff_ms", 0),
            ("active.orders", [{}]),
            ("active.next_cursor", "more"),
            ("after.accounts.0.transaction_time", 81),
            ("before.accounts.0.index", True),
            ("inactive.orders.0.owner_account_index", 43),
            ("inactive.orders.0.market_index", True),
            ("inactive.orders.0.status", "open"),
            ("inactive.orders.0.filled_base_amount", "0.25"),
            ("inactive.orders.0.is_ask", True),
            ("inactive.orders.0.reduce_only", True),
            ("inactive.orders.0.remaining_base_amount", "0.01"),
            ("inactive.orders.0.order_index", 2),
            ("history.trades.0.bid_id", 9),
            ("history.trades.0.bid_account_id", 41),
            ("history.trades.0.size", "NaN"),
            ("history.trades.0.size", "0.001"),
            ("history.trades.0.taker_position_size_before", "2"),
            ("history.trades.0.trade_id", 2),
            ("history.trades.0.timestamp", 1700000000001),
            ("history.trades.1.is_maker_ask", False),
            ("details.order_book_details.0.symbol", "OTHER"),
            ("details.order_book_details.0.price_decimals", 99),
        ]:
            with self.subTest(key=key):
                args = example()
                d: Any = args
                path = key.split(".")
                for part in path[:-1]:
                    d = d[int(part) if part.isnumeric() else part]
                d[path[-1]] = change
                self.assertEqual(review(**args)["status"], "unverified")

    def test_partial_history_and_duplicates(self):
        for name, key in [("history", "trades"), ("inactive", "orders")]:
            args = example()
            args[name][key].pop()
            self.assertEqual(review(**args)["status"], "unverified")
        args = example()
        for k in ["before", "after"]:
            rows = args[k]["accounts"][0]["positions"]
            rows.append(rows[0].copy())
        self.assertEqual(review(**args)["status"], "unverified")

    def test_validate_the_entire_trade_page_but_only_cost_the_current_run(self):
        args = example()
        rows = args["history"]["trades"]
        older = dict(rows[0], trade_id=17, bid_id=45, timestamp=rows[-1]["timestamp"] - 1)
        rows.append(older)
        self.assertEqual(review(**args), review(**example()))
        for change in (
            dict(timestamp=args["cutoff_ms"] + 1),
            dict(trade_id=rows[0]["trade_id"]),
            dict(bid_account_id=7),
            dict(ask_account_id=42),
            dict(market_id=72),
            dict(bid_id=rows[0]["bid_id"]),
        ):
            with self.subTest(change=change):
                rows[-1] = dict(older, **change)
                self.assertEqual(review(**args)["status"], "unverified")

    def test_cancellation_requires_possible_on_grid_remainder(self):
        for status in ("canceled", "cancelled"):
            args = example()
            order = args["inactive"]["orders"][0]
            order.update(status=status, initial_base_amount="2", remaining_base_amount="1")
            self.assertEqual(review(**args)["status"], "diagnostic_only")
            for invalid in ("-17", "1.01", "0.001", None):
                order["remaining_base_amount"] = invalid
                self.assertEqual(review(**args)["status"], "unverified")
            del order["remaining_base_amount"]
            self.assertEqual(review(**args)["status"], "unverified")
            order.update(initial_base_amount="2.001", remaining_base_amount="1")
            self.assertEqual(review(**args)["status"], "unverified")

    def test_quote_magnitudes_require_consistent_signs_for_each_position_side(self):
        args = example()
        rows = args["history"]["trades"]
        rows[0]["taker_entry_quote_before"] = "-10"
        self.assertEqual(review(**args)["status"], "unverified")
        rows[1]["maker_entry_quote_before"] = "-20"
        self.assertEqual(review(**args), review(**example()))

    def test_conflicting_scope_pagination_or_count_cannot_confirm_an_empty_response(self):
        for source in ("active", "inactive", "history"):
            for conflict in (dict(account_index=43), dict(market_id=72), dict(owner_account_index=True)):
                args = example()
                args[source].update(conflict)
                self.assertEqual(review(**args)["status"], "unverified")
        for conflict in (dict(total=1), dict(order_count=1), dict(count=False), dict(has_more=True), dict(cursor="x")):
            args = example()
            args["active"].update(conflict)
            self.assertEqual(review(**args)["status"], "unverified")
        args = example()
        args["active"].update(account_index=42, market_id=71, has_more=False, total=0)
        self.assertEqual(review(**args), review(**example()))

    def test_unmatched_recent_filled_order_contradicts_replayed_suffix(self):
        args = example()
        orders = args["inactive"]["orders"]
        unlinked = dict(orders[0], order_index=4, timestamp=args["cutoff_ms"] + 1)
        orders.append(unlinked)
        self.assertEqual(review(**args)["status"], "unverified")
        unlinked["timestamp"] = args["history"]["trades"][-1]["timestamp"]
        self.assertEqual(review(**args)["status"], "unverified")
        unlinked["timestamp"] -= 1
        self.assertEqual(review(**args), review(**example()))

    def test_seconds_require_prior_matched_fills_and_disjoint_second(self):
        args = example()
        orders = args["inactive"]["orders"]
        first = args["history"]["trades"][-1]
        order = dict(orders[-1], order_index=55, timestamp=1699999999)
        orders.append(order)
        self.assertEqual(review(**args)["status"], "unverified")
        args["history"]["trades"].append(dict(first, trade_id=456, bid_id=55, timestamp=1699999999999))
        self.assertEqual(review(**args), review(**example()))
        order["timestamp"] = 1700000000
        self.assertEqual(review(**args)["status"], "unverified")
        order.update(timestamp=1699999999, filled_quote_amount="0.01")
        self.assertEqual(review(**args)["status"], "unverified")

    def test_cost_discrepancies_do_not_grant_clearance(self):
        args = example()
        for k in ("before", "after"):
            args[k]["accounts"][0]["positions"][0]["avg_entry_price"] = "11.001"
        args["history"]["trades"][0]["taker_entry_quote_before"] = "10.001"
        args["inactive"]["orders"][0]["filled_quote_amount"] = "12.001"
        args["cutoff_ms"] = 1700000000003
        out = review(**args)
        self.assertTrue(out["quantity_reconciled"] and out["average_gap_below_one_tick"])
        self.assertFalse(
            any(
                out[k]
                for k in (
                    "average_exact",
                    "full_order_quote_matched",
                    "last_step_average_exact",
                    "before_quotes_exact",
                    "live_authorized",
                    "all_fills_precede_cutoff",
                )
            )
        )

    def test_signed_short_and_crossing(self):
        args = example()
        trade = args["history"]["trades"][0]
        trade.update(size="3", ask_account_id=42, bid_account_id=7, ask_id=3, bid_id=9, is_maker_ask=False)
        args["inactive"]["orders"][0].update(
            is_ask=True, initial_base_amount="3", filled_base_amount="3", filled_quote_amount="36"
        )
        for k in ["before", "after"]:
            args[k]["accounts"][0]["positions"][0].update(sign=-1, avg_entry_price="12")
        args["cutoff_ms"] = 1700000000002
        out = review(**args)
        self.assertTrue(out["crossed_zero"] and out["average_exact"])
        self.assertFalse(out["current_side_predates_cutoff"])


if __name__ == "__main__":
    unittest.main()
