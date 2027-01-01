"""Synthetic, account-free historical maker evidence."""

import hashlib
import json
import sys
import unittest
from copy import deepcopy
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pair_basis_queue_history import (
    review_hl_archives,
    review_hl_fill_history,
    review_hl_history,
    review_hl_zero_cancels,
    review_hl_zero_history,
)

SCOPE = "a" * 64


def history() -> tuple[list[tuple[dict, dict, dict]], list[dict], dict[int, list[dict]]]:
    cid = "pb-" + "a" * 16 + "0001pp0000000001"
    first = dict(
        client_id=cid,
        journal_ns=10_000_000,
        event="intent_pending_create",
        qty="1",
        price="20",
        side="buy",
        venue="trade_xyz",
        kind=f"reduce_only:post_only:{SCOPE}:xyz:TEST",
    )
    ack = dict(event="intent_accepted202", client_id=cid, order_id="456", status="resting", journal_ns=11_000_000)
    end = dict(
        event="intent_terminal",
        client_id=cid,
        order_id="456",
        journal_ns=19_000_000,
        avg_price="20",
        filled_qty="0.3",
        status="partial_fill",
    )
    common = dict(oid=456, cloid="0x" + hashlib.sha256(cid.encode()).hexdigest()[:32], coin="xyz:TEST", side="B")
    fills = [
        dict(common, time=t, tid=i, px="20.0", sz=s, crossed=False) for i, t, s in ((21, 14, "0.1"), (22, 16, "0.2"))
    ]
    order = dict(common, origSz="1", limitPx="20", sz="0.7", tif="Alo", reduceOnly=True, timestamp=12)
    terminal = dict(status="order", order=dict(order=order, status="canceled", statusTimestamp=17))
    return [(first, ack, end)], fills, {456: [terminal]}


def with_prints():
    args = history()
    prints = []
    for row, before in zip(args[1], ("-1", "-0.9"), strict=True):
        row.update(startPosition=before, dir="Close Short", hash="0x" + "c" * 64)
        trade = {k: row[k] for k in ("coin", "tid", "time", "px", "sz", "hash")}
        prints.append(dict(trade, side="A"))
    return args, prints


def canceled():
    triples, _, lookup = history()
    triples[0][2].update(filled_qty="0", avg_price=None, status="rejected")
    lookup[456][0]["order"]["order"]["sz"] = "1.00"
    return triples, [], lookup


def order_events():
    triples, fills, statuses = canceled()
    close = statuses[456][0]["order"]
    close["order"].update(
        orderType="Limit", children=[], isTrigger=False, triggerCondition="N/A", triggerPx="0", isPositionTpsl=False
    )
    return triples, fills, [close, dict(deepcopy(close), status="open", statusTimestamp=12)]


class HistoricalControls(unittest.TestCase):
    def test_historical_open_and_cancel_required_in_either_order(self):
        args = order_events()
        for _ in range(2):
            args[2].reverse()
            report = review_hl_zero_history(*args, account_scope=SCOPE, horizon_ms=4)
            self.assertEqual(report, review_hl_zero_cancels(*canceled(), account_scope=SCOPE, horizon_ms=4))
            self.assertEqual(report["resting_beyond_horizon"], 1)
        for events in ([], args[2][:1], args[2][1:]):
            report = review_hl_zero_history(args[0], [], events, account_scope=SCOPE)
            self.assertEqual((report["status"], report["terminal_unknown"]), ("INCOMPLETE", 1))
            self.assertEqual((report["cancellations_matched"], report["resting_beyond_horizon"]), (0, 0))

    def test_historical_controls_reject_duplicates_aliases_and_conflicting_fills(self):
        for defect in ("duplicate", "oid", "cloid", "fill", "extra", "wire", "drift", "late_open", "tie"):
            args = order_events()
            close, opened = args[2]
            if defect == "duplicate":
                args[2].append(deepcopy(close))
            elif defect == "oid":
                opened["order"]["oid"] = 789
            elif defect == "cloid":
                opened["order"]["cloid"] = "0x" + "f" * 32
            elif defect == "fill":
                args[1].append(history()[1][0])
            elif defect == "extra":
                opened["statusCode"] = 200
            elif defect == "wire":
                for event in args[2]:
                    event["order"]["extra"] = True
            elif defect == "drift":
                opened["order"]["sz"] = "1.000"
            elif defect == "late_open":
                opened["statusTimestamp"] += 1
            else:
                close["statusTimestamp"] = 12
            report = review_hl_zero_history(*args, account_scope=SCOPE)
            self.assertEqual(report["status"], "UNVERIFIED", defect)

    def test_historical_controls_reject_shared_contradictions(self):
        for field, value in (
            ("sz", "0.1"),
            ("limitPx", "40"),
            ("orderType", "Market"),
            ("reduceOnly", 1),
            ("children", [{}]),
            ("isTrigger", True),
            ("triggerPx", "1"),
            ("triggerCondition", "Triggered"),
            ("isPositionTpsl", True),
        ):
            args = order_events()
            for row in args[2]:
                row["order"][field] = value
            self.assertEqual(review_hl_zero_history(*args, account_scope=SCOPE)["status"], "UNVERIFIED", field)


class ZeroControlTests(unittest.TestCase):
    def check(self, args, status="HISTORICAL_ZERO_ONLY", *, horizon: Any = 4):
        report = review_hl_zero_cancels(*args, account_scope=SCOPE, horizon_ms=horizon)
        self.assertEqual(report["status"], status)
        self.assertFalse(
            any(report[key] for key in ("live_authorized", "scorable", "fitted", "coverage_verified", "e4_credit"))
        )
        self.assertTrue(all(type(v) in (bool, int) for k, v in report.items() if k != "status"))
        if status == "UNVERIFIED":
            self.assertNotIn("cancellations_matched", report)
        return report

    def test_resting_zero_requires_a_distinct_exchange_cancel(self):
        args = canceled()
        good = self.check(args)
        self.assertEqual(
            (good["zero_orders"], good["cancellations_matched"], good["resting_beyond_horizon"]), (1, 1, 1)
        )
        self.assertEqual(self.check(args, horizon=5)["resting_beyond_horizon"], 0)
        args[2][456].insert(0, {"status": "unknownOid"})
        self.assertEqual(self.check(args), good)
        args[2][456].pop()
        report = self.check(args, "INCOMPLETE")
        self.assertEqual((report["cancellations_matched"], report["terminal_unknown"]), (0, 1))
        self.assertEqual((report["compatible_clock_intervals"], report["resting_beyond_horizon"]), (0, 0))
        self.check(history(), "UNVERIFIED")
        self.assertEqual(review_hl_history(*canceled(), account_scope=SCOPE)["status"], "UNVERIFIED")

    def test_cancellation_rejects_fill_on_either_identifier_even_across_markets(self):
        args = canceled()
        foreign = dict(history()[1][0], oid=999, coin="io:TEST", cloid=None)
        args[1].append(foreign)
        self.check(args)
        wire = history()[1][0]["cloid"]
        for updates in (dict(oid=456), dict(cloid=wire), dict(cloid=wire.upper()), dict(oid="456"), dict(cloid=True)):
            bad = deepcopy(args)
            bad[1][0].update(updates)
            self.check(bad, "UNVERIFIED")

    def test_zero_must_have_unambiguous_local_resting_evidence(self):
        for index, changes in (
            (0, dict(qty="0")),
            (0, dict(venue="entropy")),
            (0, dict(kind=f"reduce_only:post_only:{SCOPE}:xyz:TEST:EXTRA")),
            (1, dict(order_id="0456")),
            (1, dict(http_status=429)),
            (1, dict(status="uncertain")),
            (1, dict(journal_ns=20_000_000)),
            (2, dict(filled_qty="0.0000000000000000000001")),
            (2, dict(avg_price="20")),
            (2, dict(status="canceled")),
            (2, dict(client_id="other")),
        ):
            args = canceled()
            args[0][0][index].update(changes)
            self.check(args, "UNVERIFIED")
        self.assertEqual(review_hl_zero_cancels(*canceled(), account_scope="b" * 64)["status"], "UNVERIFIED")
        for duration in (0, -1, 1.0, True):
            self.check(canceled(), "UNVERIFIED", horizon=duration)

    def test_zero_rejects_quantity_or_native_order_conflicts(self):
        for layer, changes in (
            ("reply", dict(status="unknownOid")),
            ("event", dict(oid=999)),
            ("event", dict(status="rejected")),
            ("event", dict(status="filled")),
            ("event", dict(status="open")),
            ("event", dict(statusTimestamp=9)),
            ("row", dict(origSz="1.1")),
            ("row", dict(sz="0.9999999999999999999999999999999")),
            ("row", dict(reduceOnly=1)),
            ("row", dict(orderType="Market")),
            ("row", dict(tif="Gtc")),
            ("row", dict(oid=999)),
            ("row", dict(cloid=None)),
            ("row", dict(side="A")),
            ("row", dict(coin="io:TEST")),
            ("row", dict(limitPx="20.01")),
            ("row", dict(status="filled")),
            ("row", dict(crossed=True)),
        ):
            args = canceled()
            reply = args[2][456][0]
            {"reply": reply, "event": reply["order"], "row": reply["order"]["order"]}[layer].update(changes)
            self.check(args, "UNVERIFIED")

    def test_zero_clock_checks_do_not_impute_a_resting_interval(self):
        for field in ("intent", "end", "tie", "early", "late"):
            args = canceled()
            event = args[2][456][0]["order"]
            if field in ("intent", "end"):
                args[0][0][0 if field == "intent" else 2]["journal_ns"] += 1
            elif field == "late":
                event["statusTimestamp"] = 20
            else:
                event["order"]["timestamp"] = 17 if field == "tie" else 10
            report = self.check(args, "INCOMPLETE")
            self.assertEqual(report["cancellations_matched"], 1)
            self.assertEqual((report["compatible_clock_intervals"], report["resting_beyond_horizon"]), (0, 0))

    def test_zero_batch_keeps_unknown_orders_in_denominator_and_rejects_aliases(self):
        triples, fills, replies = canceled()
        other = deepcopy(triples[0])
        for row in other:
            row["client_id"] = row["client_id"][:-1] + "2"
        other[1]["order_id"] = other[2]["order_id"] = "789"
        triples.append(other)
        replies[789] = [{"status": "unknownOid"}]
        args = triples, fills, replies
        report = self.check(args, "INCOMPLETE")
        self.assertEqual(
            (report["zero_orders"], report["terminal_unknown"], report["cancellations_matched"]), (2, 1, 1)
        )
        for row in other:
            row["client_id"] = triples[0][0]["client_id"]
        self.check(args, "UNVERIFIED")
        args = canceled()
        extra = deepcopy(args[2][456][0])
        extra["order"]["statusTimestamp"] += 1
        args[2][456].append(extra)
        self.check(args, "UNVERIFIED")


class HistoryTests(unittest.TestCase):
    def check(self, args, verified=True, prints=None):
        report = review_hl_history(*args, account_scope=SCOPE, public_trades=prints)
        self.assertEqual(report["status"], "HISTORICAL_MATCH_ONLY" if verified else "UNVERIFIED")
        self.assertFalse(
            any(report[key] for key in ("live_authorized", "scorable", "fitted", "coverage_verified", "e4_credit"))
        )
        for fragment in ("xyz:TEST", "pb-", "456", "0x"):
            self.assertNotIn(fragment, json.dumps(report))
        return report

    def test_close_effect_and_public_prints_are_separate_evidence(self):
        for side in ("B", "A"):
            args, prints = with_prints()
            if side == "A":
                args[0][0][0]["side"] = "sell"
                args[2][456][0]["order"]["order"]["side"] = "A"
                for row, trade in zip(args[1], prints, strict=True):
                    row.update(side="A", dir="Close Long", startPosition=row["startPosition"][1:])
                    trade["side"] = "B"
            args[1].reverse()
            report = self.check(args)
            self.assertEqual(report["close_consistent_fragments"], 2)
            self.assertEqual(report["clock_and_close_orders"], 1)
            self.assertEqual(report["public_matched_fragments"], 0)
            report = self.check(args, prints=prints)
            self.assertEqual(report["public_matched_fragments"], 2)
            self.assertEqual(report["clock_close_and_print_orders"], 1)
            args[2][456] = [{"status": "unknownOid"}]
            report = self.check(args, prints=prints)
            self.assertEqual(report["public_matched_orders"], 1)
            self.assertEqual(report["clock_close_and_print_orders"], 0)

    def test_same_millisecond_or_inventory_gap_cannot_establish_reduction_chain(self):
        for case in ("tie", "gap", "missing_position", "missing_direction"):
            args, _ = with_prints()
            row = args[1][1]
            if case == "tie":
                row["time"] = args[1][0]["time"]
            elif case == "gap":
                row["startPosition"] = "-0.9000000000000000000000000000000001"
            else:
                del row["dir" if case == "missing_direction" else "startPosition"]
            report = self.check(args)
            self.assertEqual(report["matched_fragments"], 2)
            self.assertEqual(report["close_consistent_orders"], 0)
            self.assertEqual(report["clock_and_close_orders"], 0)

    def test_interleaved_fills_cannot_silently_confirm_a_continuous_position(self):
        args, prints = with_prints()
        peer = dict(args[1][0], oid=999, cloid=None, tid=110, time=15, coin="io:TEST")
        args[1].append(peer)
        self.assertEqual(self.check(args, prints=prints)["clock_close_and_print_orders"], 1)
        peer["coin"] = "xyz:TEST"
        report = self.check(args, prints=prints)
        self.assertEqual(report["public_matched_orders"], 1)
        self.assertEqual(report["close_consistent_orders"], 0)
        peer["tid"] = args[1][0]["tid"]
        self.check(args, False, prints)

    def test_reject_contradictory_historical_execution_fields(self):
        for key, value in (
            ("twapId", 0),
            ("liquidation", {}),
            ("orderType", "Market"),
            ("reduceOnly", 1),
            ("dir", "Open Long"),
            ("isPositionTpsl", True),
            ("startPosition", "1"),
            ("startPosition", "-0.0999999999999999999999999999999"),
            ("startPosition", True),
        ):
            args, _ = with_prints()
            args[1][0][key] = value
            self.check(args, False)
        for nested in (False, True):
            args = history()
            event = args[2][456][0]["order"]
            (event["order"] if nested else event)["isTrigger"] = True
            self.check(args, False)

    def test_public_print_identifier_is_market_scoped_and_missing_hash_is_not_a_match(self):
        for case in ("missing", "other_market", "public_hash", "private_hash"):
            args, prints = with_prints()
            if case == "missing":
                prints.pop()
            elif case == "other_market":
                prints[1]["coin"] = "io:TEST"
            else:
                del (prints if case == "public_hash" else args[1])[1]["hash"]
            report = self.check(args, prints=prints)
            self.assertEqual(report["public_matched_fragments"], 1)
            self.assertEqual(report["public_matched_orders"], 0)
            self.assertEqual(report["clock_close_and_print_orders"], 0)

    def test_public_match_rejects_conflicting_print_or_private_alias(self):
        for key, value in (
            ("side", "B"),
            ("side", "X"),
            ("time", 15),
            ("tid", True),
            ("px", "19"),
            ("sz", "0.2"),
            ("hash", "0x" + "f" * 64),
            ("oid", 456),
        ):
            args, prints = with_prints()
            prints[0][key] = value
            self.check(args, False, prints)
        args, prints = with_prints()
        self.check(args, False, prints + [prints[0]])

    def test_public_capture_without_hash_supplies_candidates_only(self):
        args, prints = with_prints()
        for trade in prints:
            del trade["hash"]
        report = self.check(args, prints=prints)
        self.assertEqual((report["public_candidate_fragments"], report["public_candidate_orders"]), (2, 1))
        self.assertEqual((report["public_matched_fragments"], report["clock_close_and_print_orders"]), (0, 0))
        prints[0]["time"] += 1
        self.check(args, False, prints)

    def test_fill_match_and_effective_cancellation_are_separate(self):
        args = history()
        args[1].reverse()
        report = self.check(args)
        self.assertEqual((report["partial"], report["matched_fragments"], report["cancellations_matched"]), (1, 2, 1))
        self.assertEqual(report["compatible_clock_intervals"], 1)
        args[2][456].insert(0, {"status": "unknownOid"})
        self.assertEqual(self.check(args), report)
        args[2][456].pop()
        missing = self.check(args)
        self.assertEqual(
            (missing["terminal_matches"], missing["terminal_unknown"], missing["cancellations_matched"]), (0, 1, 0)
        )

    def test_full_fill_and_same_millisecond_do_not_prove_entry(self):
        triples, fills, lookup = history()
        triples[0][2].update(status="filled", filled_qty="1")
        fills[0]["sz"] = "0.8"
        terminal = lookup[456][0]["order"]
        terminal.update(status="filled", statusTimestamp=16)
        terminal["order"].update(sz="0", timestamp=10)
        report = self.check((triples, fills, lookup))
        self.assertEqual((report["full"], report["terminal_matches"], report["compatible_clock_intervals"]), (1, 1, 0))

    def test_clock_fit_requires_strict_entry_fill_and_exit_ordering(self):
        for case in ("entry_tie", "cancel_tie", "delayed_full", "sub_ms_start", "sub_ms_end"):
            with self.subTest(case=case):
                triples, fills, lookup = history()
                terminal = lookup[456][0]["order"]
                if case == "entry_tie":
                    terminal["order"]["timestamp"] = 14
                elif case == "cancel_tie":
                    terminal["statusTimestamp"] = 16
                elif case == "delayed_full":
                    triples[0][2].update(status="filled", filled_qty="1")
                    fills[0]["sz"] = "0.8"
                    terminal["status"] = "filled"
                    terminal["order"]["sz"] = "0"
                else:
                    triples[0][0 if case == "sub_ms_start" else 2]["journal_ns"] += 1
                report = self.check((triples, fills, lookup))
                self.assertEqual((report["terminal_matches"], report["compatible_clock_intervals"]), (1, 0))

    def test_conflicting_missing_duplicate_or_taker_fragment_is_unverified(self):
        for bad in (
            dict(cloid="0x123"),
            dict(oid=999),
            dict(side="A"),
            dict(coin="io:TEST"),
            dict(sz="0.1000000000000000000000000000000001"),
            dict(crossed=True),
            dict(crossed=0),
            dict(liquidation={"cause": "other"}),
            dict(tid=True),
            dict(tid=22),
            dict(px="19"),
            dict(time=18),
        ):
            with self.subTest(fields=list(bad)):
                args = history()
                args[1][0].update(bad)
                self.check(args, False)
        for action in ("duplicate", "missing", "alias", "foreign_order"):
            triples, fills, lookup = history()
            if action == "duplicate":
                fills.append(fills[0])
            if action == "missing":
                fills.pop()
            if action == "alias":
                triples.append(triples[0])
            if action == "foreign_order":
                fills.append(dict(fills[0], oid=999, tid=103))
            self.check((triples, fills, lookup), False)

    def test_positive_archive_requires_both_events_and_unaggregated_fills(self):
        for full in (False, True):
            triples, fills, lookup = history()
            end = lookup[456][0]["order"]
            if full:
                triples[0][2].update(status="filled", filled_qty="1")
                fills[0]["sz"] = "0.8"
                end.update(status="filled", statusTimestamp=16)
                end["order"]["sz"] = "0"
            start: dict[str, Any] = dict(order=dict(end["order"], sz="1"), status="open", statusTimestamp=12)
            expected = self.check((triples, fills, lookup))
            for pair in ([end, start], [start, end]):
                self.assertEqual(review_hl_fill_history(triples, fills, pair, account_scope=SCOPE), expected)
            for part in ([start], [end], []):
                report = review_hl_fill_history(triples, fills, part, account_scope=SCOPE)
                self.assertEqual((report["terminal_unknown"], report["terminal_matches"]), (1, 0))
            for bad in (
                [end, start, start],
                [end, dict(start, order=dict(start["order"], sz="0.7"))],
                [start, dict(end, order=dict(end["order"], sz="0.2"))],
                [start, dict(end, order=dict(end["order"], children=[]))],
            ):
                self.assertEqual(
                    review_hl_fill_history(triples, fills, bad, account_scope=SCOPE)["status"], "UNVERIFIED"
                )
            for missing in ([], fills[:1], fills * 2):
                report = review_hl_fill_history(triples, missing, [start, end], account_scope=SCOPE)
                self.assertEqual(report["status"], "UNVERIFIED")

    def test_same_millisecond_archive_requires_contained_fills_and_never_proves_priority(self):
        triples, fills, lookup = history()
        end = lookup[456][0]["order"]
        start = dict(order=dict(end["order"], sz="1"), status="open", statusTimestamp=12)
        end["statusTimestamp"] = 12
        rows = [end, start]
        for fill in fills:
            fill["time"] = 12
        result = review_hl_fill_history(triples, fills, rows, account_scope=SCOPE)
        self.assertEqual(result, self.check((triples, fills, lookup)))
        self.assertEqual((result["terminal_matches"], result["same_ms_terminals"]), (1, 1))
        for key in ("compatible_clock_intervals", "clock_and_close_orders", "scorable", "e4_credit", "live_authorized"):
            self.assertFalse(result[key])
        for at in (11, 13):
            fills[0]["time"] = at
            self.assertEqual(review_hl_fill_history(triples, fills, rows, account_scope=SCOPE)["status"], "UNVERIFIED")
        fills[0]["time"] = 12
        end["statusTimestamp"] = 11
        self.assertEqual(review_hl_fill_history(triples, fills, rows, account_scope=SCOPE)["status"], "UNVERIFIED")

    def test_mixed_case_alias_and_hidden_trigger_cannot_confirm_a_terminal(self):
        args = history()
        args[1].append(dict(args[1][0], oid=888, tid=123, cloid=args[1][0]["cloid"].upper()))
        self.check(args, False)
        for fields in (dict(children=[{}]), dict(triggerPx="0.1"), dict(triggerCondition="above")):
            args = history()
            args[2][456][0]["order"]["order"].update(fields)
            self.check(args, False)

    def test_wrong_terminal_or_conflicting_wire_rejected(self):
        for bad in (
            dict(cloid=None),
            dict(oid=True),
            dict(tif="Ioc"),
            dict(reduceOnly=1),
            dict(limitPx="21"),
            dict(origSz="2"),
            dict(sz="0.3"),
            dict(timestamp=16),
        ):
            args = history()
            args[2][456][0]["order"]["order"].update(bad)
            self.check(args, False)
        args = history()
        reply = deepcopy(args[2][456][0])
        reply["order"]["statusTimestamp"] += 1
        args[2][456].append(reply)
        self.check(args, False)
        args[2][456] = []
        self.check(args, False)

    def test_local_route_and_order_identifiers_are_checked(self):
        for index, fields in (
            (0, dict(side="SELL")),
            (0, dict(venue="arcus")),
            (0, dict(kind=f"reduce_only:ioc:{SCOPE}:xyz:TEST")),
            (0, dict(kind="reduce_only:post_only:" + "b" * 64 + ":xyz:TEST")),
            (1, dict(status="uncertain")),
            (2, dict(order_id="0456")),
            (2, dict(filled_qty=0.3)),
            (2, dict(avg_price="19")),
            (2, dict(journal_ns=2)),
        ):
            args = history()
            args[0][0][index].update(fields)
            self.check(args, False)


def paired_positive():
    args = history()
    end = deepcopy(args[2][456][0]["order"])
    start = dict(order=dict(end["order"], sz="1"), status="open", statusTimestamp=12)
    return args, [start, end]


class OverlappingArchivesTests(unittest.TestCase):
    def check(self, args, archives, expected="HISTORICAL_MATCH_ONLY", **kwargs):
        triples, fills, replies = args
        report = review_hl_archives(triples, fills, archives, replies, account_scope=SCOPE, **kwargs)
        self.assertEqual(report["status"], expected)
        self.assertFalse(
            any(report[key] for key in ("live_authorized", "scorable", "fitted", "coverage_verified", "e4_credit"))
        )
        self.assertTrue(all(type(v) in (bool, int) for k, v in report.items() if k != "status"))
        if expected == "UNVERIFIED":
            self.assertNotIn("terminal_matches", report)
            self.assertNotIn("both_sources", report)
        return report

    def test_overlaps_count_once_and_preserve_position_and_print_checks(self):
        args, prints = with_prints()
        _, pair = paired_positive()
        for snapshots in ([pair], [pair, pair[::-1]], [[pair[0]], pair, [pair[1]]]):
            report = self.check(args, snapshots, public_trades=prints)
            self.assertEqual(report["terminal_matches"], 1)
            self.assertEqual(report["clock_close_and_print_orders"], 1)
            self.assertEqual(report["both_sources"], 1)
            for metric in ("archive_only", "lookup_only", "archive_fragments_only", "not_queried", "terminal_unknown"):
                self.assertEqual(report[metric], 0, metric)

    def test_separate_sources_can_never_splice_an_interval(self):
        args, pair = paired_positive()
        pieces = [[pair[1]], [pair[0]]]
        report = self.check(args, pieces)
        self.assertEqual((report["lookup_only"], report["both_sources"]), (1, 0))
        args[2][456] = [{"status": "unknownOid"}] * 2
        for lookups in (args[2], {}):
            report = self.check((*args[:2], lookups), pieces)
            self.assertEqual((report["archive_fragments_only"], report["terminal_unknown"]), (1, 1))
            self.assertEqual((report["compatible_clock_intervals"], report["terminal_matches"]), (0, 0))
            self.assertEqual(report["not_queried"], int(not lookups))
            report = self.check((*args[:2], lookups), pieces + [pair])
            self.assertEqual((report["archive_only"], report["both_sources"]), (1, 0))

    def test_disjoint_ids_count_separate_complete_sources_and_all_unknowns(self):
        triples, fills, _ = canceled()
        _, _, pair = order_events()
        responses = {}
        for i, oid in enumerate((789, 879), 2):
            other = deepcopy(triples[0])
            cid = other[0]["client_id"][:-1] + str(i)
            for row in other:
                row["client_id"] = cid
            other[1]["order_id"] = other[2]["order_id"] = str(oid)
            triples.append(other)
            if i == 2:
                reply = canceled()[2][456][0]
                reply["order"]["order"].update(oid=oid, cloid="0x" + hashlib.sha256(cid.encode()).hexdigest()[:32])
                responses[oid] = [reply]
        args = triples, fills, responses
        report = self.check(args, [pair, pair], "INCOMPLETE", zero=True, horizon_ms=4)
        self.assertEqual((report["archive_only"], report["lookup_only"], report["both_sources"]), (1, 1, 0))
        self.assertEqual((report["zero_orders"], report["terminal_unknown"], report["not_queried"]), (3, 1, 2))
        self.assertEqual((report["cancellations_matched"], report["resting_beyond_horizon"]), (2, 2))
        fills.append(history()[1][0])
        self.check(args, [pair], "UNVERIFIED", zero=True)

    def test_a_single_disagreement_vetoes_otherwise_complete_proof(self):
        for defect in ("start", "end", "oid", "precision", "duplicate", "fill", "unsupported", "other"):
            args, pair = paired_positive()
            start, end = deepcopy(pair)
            snapshots = [pair]
            if defect == "start":
                start["statusTimestamp"] = start["order"]["timestamp"] = 13
                snapshots = [[start]]
            elif defect == "end":
                end["statusTimestamp"] = 18
                snapshots = [[end]]
            elif defect == "oid":
                end["order"]["oid"] = 999
                snapshots.append([end])
            elif defect == "precision":
                end["order"]["sz"] = "0.70"
                snapshots.append([end])
            elif defect == "duplicate":
                snapshots.append([end, end])
            elif defect == "fill":
                args[1].pop()
            elif defect == "unsupported":
                args[2][456][0]["order"]["order"]["nativeOrderId"] = 999
            else:
                args[2][999] = [{"status": "unknownOid"}]
            self.check(args, snapshots, "UNVERIFIED")

    def test_single_archive_fragment_cannot_contradict_a_private_fill(self):
        args, pair = paired_positive()
        args[2].clear()
        start, end = pair
        start["statusTimestamp"] = start["order"]["timestamp"] = 15
        end["statusTimestamp"] = 15
        for row in (start, end):
            self.check(args, [[row]], "UNVERIFIED")

    def test_same_timestamp_can_match_but_never_invents_priority(self):
        args, pair = paired_positive()
        pair[1]["statusTimestamp"] = args[2][456][0]["order"]["statusTimestamp"] = 12
        for row in args[1]:
            row["time"] = 12
        report = self.check(args, [pair])
        self.assertEqual((report["both_sources"], report["same_ms_terminals"]), (1, 1))
        self.assertEqual(report["compatible_clock_intervals"], 0)
        self.check(args, [], "UNVERIFIED")
        self.check(args, [pair], "UNVERIFIED", zero=1)
