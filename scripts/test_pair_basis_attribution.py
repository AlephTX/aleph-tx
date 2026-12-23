"""Synthetic execution records only. No production logs or external exchange calls."""

import copy
import io
import json
import sqlite3
import sys
import tempfile
import unittest
from collections import Counter
from decimal import Decimal
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

from live_attribution import load_session_telemetry
from pair_basis_attribution import attribute_portfolio
from pair_basis_evidence import run_stdin
from pair_basis_journal import LEGS, Intent, associate, identity

START = 1_700_000_000_000
END = START + 100_000_000


def make_slot(index: int) -> dict:
    slot = {
        "pair_id": f"test_{index}",
        "journal": [],
        "epoch": 1,
        "cycles": [],
        "settlements": [],
        "funding_usd": "0",
        "funding_covered_through_ms": END,
    }
    for leg, venue, scope in (("primary", "arcus", "a"), ("hedge", "trade_xyz", "b")):
        slot[leg] = {
            "venue": venue,
            "market": f"venue:FAKE{index}",
            "market_id": index,
            "scope": scope * 64,
            "contract": "linear",
            "multiplier": "1",
            "quote": "USD",
            "maker_fee_bp": "-1",
            "taker_fee_bp": "2",
            "opening_qty": "0",
            "ending_qty": "0",
            "ending_mark_ms": END,
            "ending_mark_usd": "102" if leg == "primary" else "100",
        }
    slot["journal"].append(
        {
            "event": "session_start",
            "venue": identity("demo", slot)[1],
            "symbol": slot["pair_id"],
            "session_epoch": 1,
            "journal_ns": START * 1_000_000,
            "track": "track02_pair_basis_portfolio",
        }
    )
    return slot


def add(slot, purpose, leg, side, price, filled: int | float = 1, *, backfill=False, reduce=True):
    n = len(slot["journal"]) // 2 + 1
    ns = identity("demo", slot)[0]
    cid = f"pb-{ns}0001{leg[0]}{purpose}{n:010x}"
    spec = slot[leg]
    kind = "reduce_only" if reduce else "basis"
    tif = "post_only" if purpose == "p" else "ioc"
    now = (START + n * 100) * 1_000_000
    slot["journal"].append(
        {
            "event": "intent_pending_create",
            "venue": spec["venue"],
            "market_id": spec["market_id"],
            "kind": f"{kind}:{tif}:{spec['scope']}:{spec['market']}",
            "client_id": cid,
            "side": side,
            "qty": "1",
            "price": str(price),
            "journal_ns": now,
        }
    )
    slot["journal"].append(
        {
            "event": "intent_terminal",
            "client_id": cid,
            "order_id": f"o{n}",
            "status": "filled" if filled == 1 else ("partial_fill" if filled else "rejected"),
            "filled_qty": str(filled),
            "avg_price": str(price) if filled and not backfill else None,
            "journal_ns": now,
        }
    )
    if filled:
        slot["settlements"].append(
            {"client_id": cid, "filled_qty": str(filled), "fee_usd": "0", "avg_price": str(price), "side": side}
        )


def trade(slot, enter, *, backfill=False):
    add(
        slot,
        "e" if enter else "p",
        "primary",
        "buy" if enter else "sell",
        100 if enter else 103,
        reduce=not enter,
        backfill=backfill,
    )
    add(slot, "h", "hedge", "sell" if enter else "buy", 101 if enter else 102, reduce=not enter)
    slot["cycles"].append(
        {
            "pair_id": slot["pair_id"],
            "kind": "enter" if enter else "exit",
            "first_leg": "primary",
            "first_leg_passive": not enter,
            "first_filled": "1",
            "second_filled": "1",
            "orphan_unwound": "0",
            "first_avg_px": 'Some("100")' if enter else "103",
            "second_avg_px": "101" if enter else "102",
            "inv_primary": "1" if enter else "0",
            "inv_hedge": "-1" if enter else "0",
        }
    )
    for key in LEGS:
        slot[key]["ending_qty"] = slot["cycles"][-1]["inv_" + key]


def capture():
    slots = [make_slot(i) for i in range(8)]
    for i, slot in enumerate(slots):
        trade(slot, True, backfill=i < 5)
        if i == 0:
            for _ in range(26):
                add(slot, "p", "primary", "sell", 104, 0)
        if i < 3:
            trade(slot, False)
    for _ in range(9):
        add(slots[0], "e", "primary", "buy", 99, 0, reduce=False)
    return {
        "schema": "pair_basis_capture_v1",
        "code_sha": "0" * 40,
        "config_digest": "c" * 64,
        "slot_count": 8,
        "slots": slots,
        "portfolio_id": "demo",
        "session_id": f"pair-basis-demo-{START}",
        "start_ms": START,
        "cutoff_ms": END,
        "account": {
            "start_ms": START,
            "cutoff_ms": END,
            "opening_equity_usd": "1000",
            "ending_equity_usd": "1031",
            "external_flow_usd": "10",
            "other_adjustment_usd": "0",
            "native_ledger_verified": True,
        },
    }


class PortfolioAttributionTests(unittest.TestCase):
    def test_cardinality_is_not_historical_pnl(self):
        bundle = capture()
        report = attribute_portfolio(bundle)
        self.assertEqual(report["status"], "reconciled")
        counts = report["counts"]
        for key, count in {
            "intents": 57,
            "terminal": 57,
            "filled_legs": 22,
            "paired_steps": 11,
            "entry_steps": 8,
            "exit_steps": 3,
            "closed_segments": 3,
            "open_slots": 5,
            "passive_attempts": 29,
            "passive_fills": 3,
            "passive_zero_fills": 26,
            "direct_prices": 17,
            "cycle_prices": 5,
        }.items():
            self.assertEqual(counts[key], count, key)
        cash = report["cash_bridge"]
        self.assertEqual(cash["trade_cash_usd"], 11)
        self.assertEqual(cash["inventory_change_usd"], 10)
        self.assertEqual(cash["model_net_usd"], 21)
        self.assertEqual(cash["unexplained_usd"], 0)
        self.assertAlmostEqual(float(cash["closed_prefunding_bp"]), 2 / 101 * 1e4)
        self.assertEqual(report["coverage"]["statement_fills"], 22)
        self.assertEqual(report["coverage"]["statement_covered_ms"], report["coverage"]["capture_exposure_ms"])
        self.assertEqual(report, attribute_portfolio(bundle))

    def test_duplicate_events_never_double_count(self):
        bundle = capture()
        slot = bundle["slots"][0]
        slot["journal"].extend(slot["journal"][:5])
        slot["settlements"].extend(slot["settlements"][:2])
        report = attribute_portfolio(bundle)
        self.assertEqual(report["counts"]["duplicate_rows"], 5)
        self.assertEqual(report["counts"]["intents"], 57)
        self.assertEqual(report["status"], "reconciled")

    def test_bad_identity_conflict_or_session(self):
        for field, value in (
            ("venue", "foreign"),
            ("market_id", 15),
            ("price", False),
            ("journal_ns", (END + 1) * 1_000_000),
            ("client_id", "bogus"),
        ):
            with self.subTest(field), self.assertRaises(ValueError):
                bundle = capture()
                bundle["slots"][0]["journal"][1][field] = value
                attribute_portfolio(bundle)
        bundle = capture()
        slot = bundle["slots"][0]
        slot["journal"].append(dict(slot["journal"][2], filled_qty="0"))
        with self.assertRaises(ValueError):
            attribute_portfolio(bundle)

    def test_missing_terminal_is_not_zero_even_if_flat(self):
        bundle = capture()
        row = bundle["slots"][0]["journal"][-1]
        row["event"] = "intent_accepted202"
        report = attribute_portfolio(bundle)
        self.assertEqual(report["status"], "counts_only")
        self.assertIn("unresolved_intent", report["unknown_reasons"])
        self.assertIsNone(report["cash_bridge"]["model_net_usd"])
        self.assertNotIn("closed_segments", report["counts"])

    def test_accepted_without_exchange_id_cannot_be_voided_locally(self):
        bundle = capture()
        journal = bundle["slots"][0]["journal"]
        terminal = journal[6]
        journal.insert(
            6,
            {
                "event": "intent_accepted202",
                "client_id": terminal["client_id"],
                "order_id": None,
                "journal_ns": terminal["journal_ns"],
                "status": "uncertain",
            },
        )
        self.assertEqual(attribute_portfolio(bundle)["status"], "reconciled")
        terminal.update(event="intent_cancelled_locally", order_id=None)
        with self.assertRaisesRegex(ValueError, "local_cancel_after_ack"):
            attribute_portfolio(bundle)

    def test_ambiguous_cycle_needs_order_interval(self):
        bundle = capture()
        slot = bundle["slots"][0]
        trade(slot, True)
        slot["cycles"] = slot["cycles"][:1]
        report = attribute_portfolio(bundle)
        self.assertIn("ambiguous_cycle", report["unknown_reasons"])
        self.assertIsNone(report["cash_bridge"]["closed_prefunding_bp"])
        slot["cycles"][0].update(seq_start=1, seq_end=3, session_epoch=1, decision_seq=1)
        gaps = attribute_portfolio(bundle)["unknown_reasons"]
        self.assertNotIn("ambiguous_cycle", gaps)
        self.assertIn("missing_cycle", gaps)
        slot["cycles"][0]["session_epoch"] = 2
        with self.assertRaises(ValueError):
            attribute_portfolio(bundle)

    def test_uncertain_fx_and_stale_end_mark(self):
        bundle = capture()
        slot = bundle["slots"][-1]
        slot["primary"]["quote"] = "USDC"
        slot["settlements"][0].update(fx="1", fill_ms=START + 101, fx_observed_ms=START + 102, fx_valid_until_ms=END)
        self.assertIn("missing_fx", attribute_portfolio(bundle)["unknown_reasons"])
        slot["settlements"][0]["fx_observed_ms"] = START
        self.assertEqual(attribute_portfolio(bundle)["status"], "reconciled")
        slot["hedge"]["ending_mark_ms"] -= 1
        report = attribute_portfolio(bundle)
        self.assertIsNone(report["open_risk"]["gross_marked_notional_usd"])
        self.assertIsNone(report["cash_bridge"]["model_net_usd"])

    def test_rebates_estimates_and_unexplained_residual(self):
        bundle = capture()
        slot = bundle["slots"][0]
        slot["settlements"][2]["fee_usd"] = "-0.1"
        self.assertEqual(attribute_portfolio(bundle)["cash_bridge"]["unexplained_usd"], Decimal("-0.1"))
        del slot["settlements"][2]
        report = attribute_portfolio(bundle)
        self.assertEqual(report["status"], "estimated")
        self.assertEqual(report["cash_bridge"]["net_fee_expense_usd"], Decimal("-0.0103"))
        self.assertIn("estimated_fee", report["unknown_reasons"])
        del slot["funding_usd"]
        self.assertIsNone(attribute_portfolio(bundle)["cash_bridge"]["model_net_usd"])
        del bundle["account"]["external_flow_usd"]
        self.assertIn("missing_external_flows", attribute_portfolio(bundle)["unknown_reasons"])

    def test_explicit_sequence_gap(self):
        bundle = capture()
        del bundle["slots"][0]["journal"][5:7]  # precheck or missing data
        report = attribute_portfolio(bundle)
        self.assertIn("unverified_sequence_gap", report["unknown_reasons"])
        self.assertEqual(report["status"], "counts_only")

    def test_sliced_partial_after_cancel_and_exit_unwind(self):
        bundle = capture()
        slot = bundle["slots"][0]
        slot["journal"] = slot["journal"][:5]
        slot["settlements"] = slot["settlements"][:2]
        add(slot, "p", "primary", "sell", 103)
        add(slot, "h", "hedge", "buy", 102, 0.75)
        add(slot, "u", "hedge", "buy", 102, 0.25)
        slot["cycles"][1]["orphan_unwound"] = "0.25"
        report = attribute_portfolio(bundle)
        self.assertEqual(report["status"], "reconciled")
        self.assertEqual(report["counts"]["unwind_orders"], 1)

    def test_e5_order_intervals_and_empty_shadow(self):
        bundle = capture()
        slot = bundle["slots"][-1]
        cycle = slot["cycles"][0]
        cycle.update(seq_start=1, seq_end=3, session_epoch=1, decision_seq=9)
        route = {
            "pair_id": slot["pair_id"],
            "session_epoch": 1,
            "decision_seq": 9,
            "seq_start": 1,
            "seq_end": 3,
            "kind": "enter",
            "first_leg": "primary",
            "planned_route": "ioc",
            "actual_route": "ioc",
            "decision_ms": START + 100,
            "calendar": "nominal",
            "outcome": "executed",
        }
        slot["routes"] = [
            route,
            dict(route, kind="exit", decision_seq=10, seq_start=3, seq_end=3, actual_route="none", outcome="hold"),
        ]
        report = attribute_portfolio(bundle)
        self.assertEqual(report["counts"]["route_decisions"], 2)
        self.assertEqual(report["counts"]["decisions_without_submission"], 1)
        self.assertEqual(report["status"], "reconciled")
        route["actual_route"] = "none"
        with self.assertRaisesRegex(ValueError, "route_disagreement"):
            attribute_portfolio(bundle)

    def test_decision_key_joins_single_reduction_slices_including_zero(self):
        for parts in ([0], [0.5, 0.5], [0.5, 0]):
            bundle = capture()
            slot = bundle["slots"][-1]
            for filled in parts:
                add(slot, "x", "primary", "sell", 102, filled)
                slot["journal"][-2]["qty"] = "0.5"
                if filled:
                    slot["journal"][-1]["status"] = "filled"
            slot["primary"]["ending_qty"] = str(1 - sum(parts))
            slot["cycles"][0].update(decision_seq=2, session_epoch=1, seq_start=1, seq_end=3)
            slot["cycles"].append(
                {
                    "pair_id": slot["pair_id"],
                    "leg": "primary",
                    "session_epoch": 1,
                    "decision_seq": 5,
                    "seq_start": 3,
                    "seq_end": 3 + len(parts),
                    "filled": str(sum(parts)),
                    "inv_primary": slot["primary"]["ending_qty"],
                    "inv_hedge": "-1",
                }
            )
            report = attribute_portfolio(bundle)
            self.assertEqual(report["status"], "reconciled", report["unknown_reasons"])
            self.assertEqual(report["counts"]["single_leg_reductions"], 1)
            slot["cycles"][-1]["filled"] = "2"
            with self.assertRaisesRegex(ValueError, "inconsistent_single_reduction"):
                attribute_portfolio(bundle)

    def test_clean_shutdown_cannot_close_an_open_ledger(self):
        bundle = capture()
        bundle["slots"][-1]["journal"].append(
            {"event": "clean_shutdown", "session_epoch": 1, "journal_ns": END * 1_000_000}
        )
        report = attribute_portfolio(bundle)
        self.assertEqual(report["status"], "counts_only")
        self.assertIn("inventory_mismatch", report["unknown_reasons"])

    def test_routes_need_all_attempts_including_zero_fills(self):
        bundle = capture()
        slot = bundle["slots"][-1]
        slot["cycles"][0].update(seq_start=1, seq_end=3, session_epoch=1, decision_seq=9)
        slot["routes"] = [
            dict(
                pair_id=slot["pair_id"],
                session_epoch=1,
                decision_seq=9,
                seq_start=1,
                seq_end=3,
                kind="enter",
                first_leg="primary",
                planned_route="ioc",
                actual_route="ioc",
                decision_ms=START + 100,
                calendar="nominal",
                outcome="executed",
            )
        ]
        add(slot, "p", "primary", "sell", 104, 0)
        report = attribute_portfolio(bundle)
        self.assertIn("missing_route", report["unknown_reasons"])

    def test_entry_unwind_is_not_second_leg_or_new_entry(self):
        bundle = capture()
        slot = bundle["slots"][-1]
        slot["journal"] = slot["journal"][:3]
        slot["settlements"] = slot["settlements"][:1]
        add(slot, "h", "hedge", "sell", 101, 0, reduce=False)
        add(slot, "u", "primary", "sell", 99)
        slot["cycles"][0].update(
            inv_primary="0", inv_hedge="0", orphan_unwound="1", second_filled="0", second_avg_px=None
        )
        slot["hedge"]["ending_qty"] = "0"
        slot["primary"]["ending_qty"] = "0"
        report = attribute_portfolio(bundle)
        self.assertEqual(report["counts"]["entry_steps"], 8)
        self.assertEqual(report["counts"]["open_slots"], 4)
        self.assertEqual(report["counts"]["closed_segments"], 3)
        self.assertIn("unexplained_difference", report["unknown_reasons"])

    def test_duplicate_order_across_ids_rejected(self):
        bundle = capture()
        journal = bundle["slots"][0]["journal"]
        journal[6]["order_id"] = journal[2]["order_id"]
        with self.assertRaisesRegex(ValueError, "order_id_reused"):
            attribute_portfolio(bundle)

    def test_empty_orders_never_mean_zero_pnl(self):
        bundle = capture()
        bundle["slots"] = [make_slot(1)]
        bundle["slot_count"] = 1
        report = attribute_portfolio(bundle)
        self.assertEqual(report["status"], "counts_only")
        self.assertIsNone(report["cash_bridge"]["model_net_usd"])

    def test_snapshot_only_db_requires_adapter(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = Path(tmp) / "test.db"
            with sqlite3.connect(db) as conn:
                conn.execute("CREATE TABLE sessions (session_id TEXT, exchange TEXT, started_ms INTEGER)")
                conn.execute("INSERT INTO sessions VALUES ('x', 'pair_basis_portfolio', 100)")
            conn.close()
            with self.assertRaisesRegex(ValueError, "pair-basis"):
                load_session_telemetry(db)

    def test_cli_never_echoes_private_material_or_malformed_data(self):
        for data, code in ((json.dumps(capture()), 0), ('{"key":1,"key":"sensitive"}', 2)):
            with patch("sys.stdin", io.StringIO(data)), patch("sys.stdout", new_callable=io.StringIO) as stdout:
                self.assertEqual(run_stdin(attribute_portfolio), code)
                self.assertNotRegex(stdout.getvalue(), "test_0|sensitive|client_id|demo|FAKE")

    def test_flatten_journal_checks_primary_clean_shutdown_and_terminal_ordering(self):
        bundle = capture()
        slot = bundle["slots"][-1]  # still open (+1 primary, -1 hedge)
        # Move terminal timestamp of last primary intent forward by 50ms.
        term_ns = slot["journal"][-1]["journal_ns"] + 50_000_000
        slot["journal"][-1]["journal_ns"] = term_ns
        # Primary journal falsely claims clean_shutdown while still open.
        slot["journal"].append({"event": "clean_shutdown", "session_epoch": 1, "journal_ns": term_ns + 1_000_000})
        ns, venue = identity("demo", slot)
        # Emergency flatten journal flattens both legs to 0 after primary journal.
        slot["flatten_epoch"] = 2
        f_start = term_ns + 10_000_000
        slot["flatten_journal"] = [
            {
                "event": "session_start",
                "venue": venue,
                "symbol": slot["pair_id"],
                "session_epoch": 2,
                "journal_ns": f_start,
                "track": "pair_basis_flatten",
            },
            {
                "event": "intent_pending_create",
                "venue": slot["primary"]["venue"],
                "market_id": slot["primary"]["market_id"],
                "kind": f"reduce_only:ioc:{slot['primary']['scope']}:{slot['primary']['market']}",
                "client_id": f"pf-{ns}0002pf{1:010x}",
                "side": "sell",
                "qty": "1",
                "price": "102",
                "journal_ns": f_start + 1_000_000,
            },
            {
                "event": "intent_terminal",
                "client_id": f"pf-{ns}0002pf{1:010x}",
                "order_id": "fp1",
                "status": "filled",
                "filled_qty": "1",
                "avg_price": "102",
                "journal_ns": f_start + 2_000_000,
            },
            {
                "event": "intent_pending_create",
                "venue": slot["hedge"]["venue"],
                "market_id": slot["hedge"]["market_id"],
                "kind": f"reduce_only:ioc:{slot['hedge']['scope']}:{slot['hedge']['market']}",
                "client_id": f"pf-{ns}0002hf{2:010x}",
                "side": "buy",
                "qty": "1",
                "price": "100",
                "journal_ns": f_start + 3_000_000,
            },
            {
                "event": "intent_terminal",
                "client_id": f"pf-{ns}0002hf{2:010x}",
                "order_id": "fh2",
                "status": "filled",
                "filled_qty": "1",
                "avg_price": "100",
                "journal_ns": f_start + 4_000_000,
            },
            {"event": "clean_shutdown", "session_epoch": 2, "journal_ns": f_start + 5_000_000},
        ]
        slot["primary"]["ending_qty"] = "0"
        slot["hedge"]["ending_qty"] = "0"
        report = attribute_portfolio(bundle)
        self.assertIn("inventory_mismatch", report["unknown_reasons"])
        # Placing flatten_journal start before primary's terminal/shutdown timestamp must fail closed.
        slot["flatten_journal"][0]["journal_ns"] = term_ns - 1
        with self.assertRaises(ValueError):
            attribute_portfolio(bundle)
        # Post-hoc recovery_reconciled written to primary journal AFTER flatten finishes is allowed.
        slot["flatten_journal"][0]["journal_ns"] = f_start
        slot["journal"].pop()  # remove false clean_shutdown
        slot["journal"].append(
            {"event": "recovery_reconciled", "recovered_epoch": 1, "journal_ns": f_start + 9_000_000}
        )
        rec_report = attribute_portfolio(bundle)
        self.assertIn("recovery_requires_separate_evidence", rec_report["unknown_reasons"])
        self.assertNotIn("inventory_mismatch", rec_report["unknown_reasons"])

    def test_concurrent_emergency_flatten_allows_hedge_seq2_before_primary_seq1(self):
        bundle = capture()
        slot = bundle["slots"][-1]
        term_ns = slot["journal"][-1]["journal_ns"]
        ns, venue = identity("demo", slot)
        slot["flatten_epoch"] = 2
        f_start = term_ns + 10_000_000
        # Hedge (seq=2) finishes fetch_book_paced and journals before Primary (seq=1).
        slot["flatten_journal"] = [
            {
                "event": "session_start",
                "venue": venue,
                "symbol": slot["pair_id"],
                "session_epoch": 2,
                "journal_ns": f_start,
                "track": "pair_basis_flatten",
            },
            {
                "event": "intent_pending_create",
                "venue": slot["hedge"]["venue"],
                "market_id": slot["hedge"]["market_id"],
                "kind": f"reduce_only:ioc:{slot['hedge']['scope']}:{slot['hedge']['market']}",
                "client_id": f"pf-{ns}0002hf{2:010x}",
                "side": "buy",
                "qty": "1",
                "price": "100",
                "journal_ns": f_start + 1_000_000,
            },
            {
                "event": "intent_pending_create",
                "venue": slot["primary"]["venue"],
                "market_id": slot["primary"]["market_id"],
                "kind": f"reduce_only:ioc:{slot['primary']['scope']}:{slot['primary']['market']}",
                "client_id": f"pf-{ns}0002pf{1:010x}",
                "side": "sell",
                "qty": "1",
                "price": "102",
                "journal_ns": f_start + 2_000_000,
            },
            {
                "event": "intent_terminal",
                "client_id": f"pf-{ns}0002hf{2:010x}",
                "order_id": "fh2",
                "status": "filled",
                "filled_qty": "1",
                "avg_price": "100",
                "journal_ns": f_start + 3_000_000,
            },
            {
                "event": "intent_terminal",
                "client_id": f"pf-{ns}0002pf{1:010x}",
                "order_id": "fp1",
                "status": "filled",
                "filled_qty": "1",
                "avg_price": "102",
                "journal_ns": f_start + 4_000_000,
            },
            {"event": "clean_shutdown", "session_epoch": 2, "journal_ns": f_start + 5_000_000},
        ]
        slot["primary"]["ending_qty"] = "0"
        slot["hedge"]["ending_qty"] = "0"
        report = attribute_portfolio(bundle)
        self.assertNotIn("inventory_mismatch", report["unknown_reasons"])
        self.assertEqual(report["counts"].get("unused_sequence_numbers", 0), 0)
        # Duplicate emergency sequence must still fail closed.
        dup = copy.deepcopy(bundle)
        dup["slots"][-1]["flatten_journal"][2]["client_id"] = f"pf-{ns}0002pf{2:010x}"
        dup["slots"][-1]["flatten_journal"][4]["client_id"] = f"pf-{ns}0002pf{2:010x}"
        with self.assertRaisesRegex(ValueError, "conflicting_order_sequence"):
            attribute_portfolio(dup)
        # Non-emergency main journal must still reject out-of-order sequences.
        bad_main = copy.deepcopy(capture())
        m_slot = bad_main["slots"][-1]
        p_cids = [r["client_id"] for r in m_slot["journal"] if r["event"] == "intent_pending_create"]
        self.assertGreaterEqual(len(p_cids), 2)
        c0, c1 = p_cids[0], p_cids[1]
        for r in m_slot["journal"]:
            if r.get("client_id") == c0:
                r["client_id"] = c0[:-10] + f"{2:010x}"
            elif r.get("client_id") == c1:
                r["client_id"] = c1[:-10] + f"{1:010x}"
        with self.assertRaisesRegex(ValueError, "conflicting_order_sequence"):
            attribute_portfolio(bad_main)

    def test_unlogged_reduction_checks_both_legs_at_each_sequence_boundary(self):
        slot = make_slot(1)
        slot["primary"]["opening_qty"], slot["hedge"]["opening_qty"] = "3", "-3"
        orders = [
            Intent({}, 2, "primary", "x", -1, Decimal(1), True, inventory=(Decimal(2), Decimal(-3))),
            Intent({}, 4, "hedge", "x", 1, Decimal(1), True, inventory=(Decimal(2), Decimal(-2))),
        ]
        for seq, primary, hedge in ((1, "3", "-3"), (3, "2", "-3"), (5, "2", "-2")):
            for bad in (None, "inv_primary", "inv_hedge"):
                with self.subTest(seq=seq, bad=bad):
                    row = dict(pair_id=slot["pair_id"], session_epoch=1, decision_seq=1, seq_start=seq,
                               seq_end=seq + 1, leg="primary", filled="0", inv_primary=primary, inv_hedge=hedge)
                    if bad:
                        row[bad] = "999"
                    counts, gaps = Counter(), set()
                    associate(orders, dict(slot, cycles=[row]), counts, gaps)
                    self.assertEqual(counts["single_leg_reductions"], 1)
                    self.assertEqual(gaps, {"inconsistent_single_reduction"} if bad else set())

    def test_single_leg_reduced_local_reject_zero_fill_without_pending_intent(self):
        bundle = capture()
        slot = bundle["slots"][-1]
        slot["cycles"] = [
            {
                "pair_id": slot["pair_id"],
                "session_epoch": 1,
                "decision_seq": 1,
                "seq_start": 3,
                "seq_end": 4,
                "leg": "primary",
                "filled": "0",
                "inv_primary": "1",
                "inv_hedge": "-1",
            }
        ]
        report = attribute_portfolio(bundle)
        self.assertEqual(report["counts"]["single_leg_reductions"], 1)
        self.assertIn("unverified_sequence_gap", report["unknown_reasons"])
        slot["cycles"][0]["inv_primary"] = "999"
        bundle["sequence_gaps_verified"] = True
        report = attribute_portfolio(bundle)
        self.assertIn("inconsistent_single_reduction", report["unknown_reasons"])
        self.assertNotEqual(report["status"], "reconciled")
        # Non-zero filled with no journaled intents must still fail closed.
        bad = copy.deepcopy(bundle)
        bad["slots"][-1]["cycles"][0]["filled"] = "0.1"
        with self.assertRaisesRegex(ValueError, "inconsistent_single_reduction"):
            attribute_portfolio(bad)
