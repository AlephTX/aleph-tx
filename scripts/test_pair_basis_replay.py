"""Adversarial receipt-time tapes. All prices, fees, symbols and quantities are synthetic."""

import json
import subprocess
import sys
import unittest
from copy import deepcopy
from datetime import UTC, datetime
from decimal import Decimal as D
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from pair_basis_evidence import canonical, digest
from pair_basis_forward import _daily, validate_registration
from pair_basis_replay import DAY_MS, HOUR, Arm, Tape, replay, summary
from test_pair_basis_forward import checked, experiment

START = int(datetime(2026, 12, 18, tzinfo=UTC).timestamp() * 1000)
NOW = START + 15 * HOUR
END = START + DAY_MS


def _leg(name) -> dict:
    return dict(
        market=name,
        contract="linear_unit",
        tick_rule="fixed",
        tick="0.01",
        step="0.1",
        min_qty="0.1",
        min_order_usd="1",
        taker_bp="1",
        maker_bp="-0.5",
    )


def _slot(k) -> dict:
    return dict(
        route="arcus_trade_xyz",
        equity=True,
        primary=_leg("p" + k),
        hedge=_leg("h" + k),
        opening_primary_qty="1" if k == "s0" else "0",
        opened_ms=START if k == "s0" else 0,
        clip_qty="1",
        entry_bp="10",
        exit_bp="0",
        cancel_floor_bp="0.5",
        slippage_bp="10",
    )


def _book(ms, bid, ask) -> dict:
    return dict(source_ms=ms, fx_ms=ms, fx_usd="1", bids=[[bid, "2"]], asks=[[ask, "2"]])


def pair(ms, p_bid="100", p_ask="100.02", h_bid="99.98", h_ask="100") -> list[dict]:
    return [_book(ms, p_bid, p_ask), _book(ms, h_bid, h_ask)]


def frame(ms) -> dict:
    return dict(ms=ms, poll=[], prints=[], funding={}, books={})


def tape(n=1) -> dict:
    slots = {f"s{i}": _slot(f"s{i}") for i in range(n)}
    frames = []
    for j in range(25):
        ms = START + j * HOUR
        x = frame(ms)
        x["books"] = {s: pair(ms) for s in slots}
        if j:
            x["funding"] = {s: [["0", "100", "1"], ["0", "100", "1"]] for s in slots}
        if j == 15:
            x["poll"] = ["s0"]
        frames.append(x)
    return dict(
        schema="pair_basis_market_tape_v1",
        origin="synthetic",
        windows=[],
        start_ms=START,
        entry_end_ms=END - HOUR,
        cutoff_ms=END,
        equity_usd="10000",
        gross_limit_usd="500",
        gross_leverage="1",
        max_daily_loss_usd="20",
        max_order_usd="120",
        arrival_ms=100,
        ack_ms=25,
        cancel_ms=100,
        cooldown_ms=2000,
        max_hold_ms=DAY_MS,
        max_book_age_ms=5000,
        max_fx_age_ms=5000,
        max_depeg_bp="30",
        requests_per_second=20,
        improve_inside_spread=False,
        prints_complete=True,
        slots=slots,
        frames=frames,
    )


def event(data, offset) -> dict:
    f = frame(NOW + offset)
    index = next(i for i, r in enumerate(data["frames"]) if r["ms"] >= f["ms"])
    if data["frames"][index]["ms"] == f["ms"]:
        return data["frames"][index]
    data["frames"].insert(index, f)
    return f


def trade(data, offset, qty="1", px="99.98", side="sell"):
    f = event(data, offset)
    f["prints"].append(dict(slot="s0", seq=offset, source_ms=f["ms"], aggressor=side, px=px, qty=qty))


def branch(n=38) -> dict:
    data = tape(n)
    # A is waiting in s0 when s1 presents a second opportunity. B has
    # already exited and owns both the capital and execution slot again.
    e = event(data, 500)
    e["books"]["s1"] = pair(e["ms"], p_bid="101", p_ask="101.02")
    e["poll"] = [f"s{i}" for i in range(1, n)]
    trade(data, 900, "1")
    trade(data, 3650, "2")
    return data


def visible(data) -> dict:
    return replay(data)["scenarios"]["visible_ahead"]


class DualReplayTests(unittest.TestCase):
    def test_maker_arrival_tie_is_ambiguous_even_in_arrival_frame(self):
        for src, recv in ((99, 101), (100, 100), (100, 101), (101, 101)):
            data = tape()
            trade(data, recv, "3")
            event(data, recv)["prints"][0]["source_ms"] = NOW + src
            for case in replay(data)["scenarios"].values():
                arm = case["portfolio_A"]
                self.assertEqual("ambiguous_print_at_arrival" in arm["gaps"], src == 100)
                self.assertEqual(case["model_delta_bp"] is None, src == 100)
                self.assertEqual(arm["open_slots"], int(src <= 100))
                self.assertNotIn("ambiguous_print_at_arrival", case["portfolio_B"]["gaps"])

        for px, side in (("99.99", "sell"), ("99.98", "buy")):
            data = tape()
            trade(data, 100, "3", px, side)
            self.assertFalse(visible(data)["portfolio_A"]["gaps"])

    def test_maker_event_time_and_knowledge_time(self):
        for kind in ("funding", "fx", "ordinary"):
            data = tape()
            at = 200
            if kind == "funding":
                at = HOUR - 50
                data["frames"][15]["poll"] = []
                f = event(data, HOUR - 500)
                f["books"]["s0"] = pair(f["ms"])
                f["poll"] = ["s0"]
                event(data, HOUR)["funding"]["s0"][1] = ["0.001", "100", "1"]
            if kind == "fx":
                f = event(data, 300)
                f["books"]["s0"] = pair(f["ms"])
                f["books"]["s0"][1]["fx_usd"] = "0.999"
            trade(data, at + 150, "3")
            event(data, at + 150)["prints"][0]["source_ms"] = NOW + at
            case = visible(data)
            arm = case["portfolio_A"]
            if kind == "ordinary":
                self.assertEqual(arm["longest_unpaired_ms"], 275)
            else:
                self.assertFalse(arm[kind + "_complete"])
                self.assertIsNone(arm["longest_unpaired_ms"])
                self.assertIsNone(case["model_delta_bp"])

    def test_fork_keeps_independent_books_cash_funding_and_root(self):
        data = branch()
        frozen = deepcopy(data)
        result = replay(data)
        self.assertEqual(data, frozen)
        self.assertEqual(result, replay(data))
        self.assertFalse(result["live_authorized"])
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        a = result["scenarios"]["visible_ahead"]
        b = result["scenarios"]["zero_ahead"]
        self.assertEqual(a["first_route_divergence_ms"], NOW)
        self.assertEqual(a["paired"]["roots"], b["paired"]["roots"])
        self.assertEqual(len(a["paired"]["roots"]), 1)
        self.assertEqual(a["comparison"]["actual_switches"], 1)
        self.assertEqual(a["gaps"], ["unverified_replay"])
        self.assertEqual(a["portfolio_A"]["counts"]["busy_polls"], 37)
        self.assertEqual(a["portfolio_A"]["wait_union_ms"], 3675)
        self.assertEqual(b["portfolio_A"]["wait_union_ms"], 925)
        self.assertEqual(a["portfolio_A"]["counts"]["cancel_transit_fill"], 1)
        self.assertEqual(a["portfolio_A"]["open_slots"], 0)
        self.assertEqual(a["portfolio_B"]["counts"]["entry_attempts"], 1)
        self.assertEqual(a["portfolio_B"]["open_slots"], 1)
        self.assertEqual(a["portfolio_B"], b["portfolio_B"])
        self.assertEqual(a["portfolio_B"]["wait_union_ms"], 0)
        self.assertNotEqual(a["portfolio_A"]["trace_digest"], a["portfolio_B"]["trace_digest"])
        self.assertEqual(a["portfolio_A"]["gross_cash_usd"], D("0.02"))
        self.assertEqual(a["portfolio_A"]["fees_usd"], D("0.005001"))
        self.assertEqual(a["portfolio_B"]["fees_usd"], D("0.0401"))
        self.assertEqual(a["portfolio_B"]["gross_cash_usd"], D("1"))
        self.assertEqual(a["portfolio_B"]["ending_equity_usd"], D("10000.9199"))
        self.assertEqual(a["model_delta_bp"], D("0.924901"))
        for key in ("portfolio_A", "portfolio_B"):
            portfolio = a[key]
            self.assertEqual(len(portfolio["days"][0]["by_slot"]), 38)
            m = dict(slot_map=data["slots"], equity_usd=data["equity_usd"], start_ms=START, cutoff_ms=END)
            gaps = set()
            _daily(portfolio, m, digest(data), gaps)
            self.assertEqual(gaps, {"portfolio_evidence"})

    def test_no_touch_fill_and_no_future_frame(self):
        data = tape()
        event(data, 500)["books"]["s0"] = pair(NOW + 500, h_bid="99.96", h_ask="99.98")
        tied = deepcopy(data)
        trade(tied, 3700, "4")
        trade(tied, 3900, "5")
        self.assertIn("ambiguous_print_at_cancel", visible(tied)["portfolio_A"]["gaps"])
        trade(data, 3701, "4")  # Strictly after cancel.
        trade(data, 3900, "5")
        result = visible(data)
        self.assertEqual(result["portfolio_A"]["counts"]["zero_fill"], 1)
        self.assertEqual(result["portfolio_A"]["open_slots"], 1)
        self.assertEqual(result["portfolio_A"]["wait_union_ms"], 3725)
        self.assertEqual(result["portfolio_B"]["open_slots"], 0)

    def test_limit_partial_before_confirmation_then_reduces_only_observed(self):
        data = tape()
        x = event(data, 100)
        x["books"]["s0"] = pair(x["ms"])
        x["books"]["s0"][1]["asks"] = [["100", "0.4"], ["100.1", "0.1"], ["100.11", "3"]]
        data["max_hold_ms"] = HOUR
        result = visible(data)
        self.assertEqual(result["portfolio_A"], result["portfolio_B"])
        self.assertEqual(result["paired"]["B"][0]["first_attempt_filled"], D(".5"))
        self.assertEqual(result["paired"]["B"][0]["open_qty"], D(".5"))
        self.assertEqual(result["portfolio_B"]["gross_cash_usd"], D("-0.010"))

    def test_arrival_changes_cancel_or_reject(self):
        data = tape()
        x = event(data, 100)
        x["books"]["s0"] = pair(x["ms"], h_bid="99.97", h_ask="99.98")
        case = visible(data)
        self.assertEqual(case["portfolio_A"]["counts"]["post_only_reject"], 1)
        self.assertEqual(case["portfolio_A"]["open_slots"], 1)
        data = tape()
        x = event(data, 250)
        x["books"]["s0"] = pair(x["ms"], p_bid="99.90")
        trade(data, 300, "2.5")
        case = visible(data)
        self.assertEqual(case["portfolio_A"]["counts"]["cancel_transit_fill"], 1)
        self.assertEqual(case["paired"]["A"][0]["open_qty"], D("0.5"))
        self.assertEqual(case["portfolio_A"]["wait_union_ms"], 375)

    def test_ordinary_bypass_non_equity_and_target_boundaries(self):
        for control in ("bypass", "non_equity", "off_hours", "other_route", "timeout"):
            data = tape()
            slot = data["slots"]["s0"]
            if control == "bypass":
                data["frames"][15]["books"]["s0"] = pair(NOW, p_bid="100.03", p_ask="100.04")
            if control == "non_equity":
                slot["equity"] = False
            if control == "off_hours":
                data["frames"][15]["poll"] = []
                data["frames"][22]["poll"] = ["s0"]
            if control == "other_route":
                slot["route"] = "trade_xyz_entropy"
            if control == "timeout":
                data["max_hold_ms"] = HOUR
            case = visible(data)
            self.assertEqual(case["portfolio_A"], case["portfolio_B"], control)
            self.assertIsNone(case["first_route_divergence_ms"])
            self.assertEqual(case["comparison"]["actual_switches"], 0)
            self.assertIn("ioc" if control in ("bypass", "timeout") else "post_only", case["portfolio_A"]["counts"])

    def test_cap_rejects_second_slot_without_rewriting_prior_fills(self):
        data = branch(2)
        data["gross_limit_usd"] = "195"
        case = visible(data)
        self.assertEqual(case["portfolio_B"]["counts"]["entry_cap"], 1)
        self.assertEqual(case["portfolio_B"]["open_slots"], 0)
        self.assertEqual(case["portfolio_A"]["open_slots"], 0)
        self.assertEqual(case["portfolio_B"]["gross_cash_usd"], 0)

    def test_marked_open_risk_funding_and_fx(self):
        data = tape()
        data["frames"][16]["funding"]["s0"][0] = ["0.001", "102", "0.999"]
        data["frames"][-1]["books"]["s0"][0]["fx_usd"] = "1.001"
        case = visible(data)
        self.assertEqual(case["portfolio_A"]["funding_usd"], D("-0.101898"))
        self.assertEqual(case["portfolio_B"]["funding_usd"], D(0))
        self.assertEqual(case["portfolio_A"]["inventory_change_usd"], D("0.10001"))
        self.assertGreater(case["portfolio_A"]["ending_open_notional_usd"], 0)
        self.assertEqual(case["portfolio_B"]["ending_open_notional_usd"], 0)
        self.assertEqual(case["paired"]["A"][0]["funding_usd"], D("-0.101898"))

    def test_hedge_shortfall_stops_incremental_trading(self):
        data = branch(2)
        x = event(data, 225)
        x["books"]["s0"] = pair(x["ms"], p_bid="98")
        out = replay(data)
        self.assertEqual(out["status"], "STOP_RISK")
        case = out["scenarios"]["visible_ahead"]
        self.assertTrue(case["portfolio_B"]["safety_incident"])
        self.assertEqual(case["portfolio_B"]["counts"]["unmatched_hedge"], 1)
        self.assertNotIn("entry_attempts", case["portfolio_B"]["counts"])
        self.assertGreater(case["portfolio_B"]["peak_net_exposure_usd"], 0)
        self.assertIsNone(case["model_delta_bp"])

    def test_stale_or_absent_cost_evidence_never_promotes(self):
        for issue in ("stale", "funding", "fx", "prints", "unknown_queue"):
            data = tape()
            if issue == "stale":
                data["max_book_age_ms"] = 50
            elif issue == "funding":
                data["frames"][16]["funding"] = {}
            elif issue == "fx":
                data["frames"][-1]["books"]["s0"][0]["fx_ms"] = END - 10_000
            elif issue == "unknown_queue":
                event(data, 100)["books"]["s0"] = pair(NOW + 100, h_bid="99.99")
            else:
                data["prints_complete"] = False
            case = visible(data)
            self.assertTrue(case["gaps"])
            self.assertIsNone(case["model_delta_bp"], issue)
            self.assertIsNone(case["comparison"])

    def test_duplicate_unauthorized_or_malformed_tape(self):
        for issue in (
            "sealed",
            "duplicate",
            "future",
            "off_grid",
            "duplicate_poll",
            "shared_market",
            "missing_fee",
            "float",
            "missing_hourly_leg",
        ):
            data = tape(2)
            x = data["frames"][15]
            if issue == "sealed":
                data["windows"] = ["w0041"]
            if issue == "duplicate":
                x["ms"] -= HOUR
            if issue == "future":
                x["books"]["s0"][0]["source_ms"] += 1
            if issue == "off_grid":
                x["books"]["s0"][0]["bids"][0][0] = "99.999"
            if issue == "duplicate_poll":
                x["poll"] = ["s0", "s0"]
            if issue == "shared_market":
                data["slots"]["s1"]["primary"]["market"] = "ps0"
            if issue == "missing_fee":
                del data["slots"]["s0"]["primary"]["taker_bp"]
            if issue == "float":
                data["max_order_usd"] = 1.5
            if issue == "missing_hourly_leg":
                x["funding"]["s1"].pop()
            with self.assertRaises((ValueError, KeyError), msg=issue):
                replay(data)

    def test_duplicate_print_does_not_double_count(self):
        data = tape()
        trade(data, 200)
        trade(data, 250)
        event(data, 250)["prints"][0]["seq"] = 200
        with self.assertRaises(ValueError):
            replay(data)

    def test_matching_rust_equity_wire_route_matrix(self):
        # Same quote, inventory, wait, UTC and 2 bp crossing cases as
        # paired_arcus_exit_paths_only_switch_eligible_rth_orders in Rust.
        checks = 0
        for day, hour, rth in [(18, 15, True), (18, 21, False), (24, 18, False), (25, 15, False)]:
            for bid, ask, bypass in [("100.005", "100.025", False), ("100.05", "100.06", True)]:
                data = tape()
                s = data["slots"]["s0"]
                s["primary"]["tick"] = "0.001"
                s["opening_primary_qty"] = "0.2"
                data["max_order_usd"] = "50"
                move = (day - 18) * DAY_MS
                for key in ("start_ms", "cutoff_ms", "entry_end_ms"):
                    data[key] += move
                s["opened_ms"] += move
                for f in data["frames"]:
                    f["poll"] = []
                    f["ms"] += move
                    f["books"]["s0"] = pair(f["ms"], p_bid=bid, p_ask=ask, h_bid="99.99")
                data["frames"][hour]["poll"] = ["s0"]
                result = visible(data)
                for key in ("A", "B"):
                    self.assertEqual(
                        result["paired"][key][0]["actual_route"],
                        "ioc" if bypass or (key == "B" and rth) else "post_only",
                    )
                    checks += 1
        self.assertEqual(checks, 16)

    def test_short_primary_exit_credits_rebate_and_actual_fill_fx(self):
        data = tape()
        data["slots"]["s0"]["opening_primary_qty"] = "-1"
        data["frames"][15]["books"]["s0"] = pair(NOW, p_bid="99.97", p_ask="99.98")
        trade(data, 300, "3", "100", "buy")
        x = event(data, 400)
        x["books"]["s0"] = pair(x["ms"], p_bid="99.97", p_ask="99.98")
        x["books"]["s0"][0]["fx_usd"] = "0.999"
        case = visible(data)
        self.assertEqual(case["portfolio_A"]["open_slots"], 0)
        self.assertEqual(case["portfolio_A"]["gross_cash_usd"], D("100") - D("99.98") * D("0.999"))
        self.assertEqual(case["portfolio_A"]["fees_usd"], D("99.98") * D("0.999") / 10_000 - D("0.005"))
        self.assertEqual(case["portfolio_B"]["gross_cash_usd"], 0)
        self.assertEqual(case["portfolio_B"]["fees_usd"], D("0.019996"))

    def test_no_future_rewrite_of_first_exit_decision(self):
        a = tape()
        b = deepcopy(a)
        trade(b, 310, "3")
        aa, bb = visible(a), visible(b)
        self.assertEqual(aa["paired"]["roots"], bb["paired"]["roots"])
        self.assertEqual(aa["portfolio_B"]["trace_digest"], bb["portfolio_B"]["trace_digest"])
        self.assertNotEqual(aa["portfolio_A"]["trace_digest"], bb["portfolio_A"]["trace_digest"])

    def test_late_trade_does_not_rewrite_a_cancelled_order(self):
        data = tape()
        trade(data, 4000, "4")
        event(data, 4000)["prints"][0]["source_ms"] = NOW + 3699
        c = visible(data)
        self.assertIn("late_cancel_print", c["gaps"])
        self.assertEqual(c["portfolio_A"]["open_slots"], 1)
        self.assertIsNone(c["model_delta_bp"])
        data = tape()
        trade(data, 1000, "4", px="99.97")
        c = visible(data)
        self.assertIn("unmodeled_through_trade", c["gaps"])
        self.assertEqual(c["portfolio_A"]["open_slots"], 1)

    def test_next_slot_request_gate_and_cooldown(self):
        data = branch(2)
        data["requests_per_second"] = 3
        c = visible(data)
        self.assertEqual(c["portfolio_B"]["counts"]["throttle"], 1)
        self.assertEqual(c["portfolio_B"]["open_slots"], 0)
        data = tape()
        x = event(data, 500)
        x["books"]["s0"] = pair(x["ms"], p_bid="101", p_ask="101.02")
        x["poll"] = ["s0"]
        self.assertEqual(visible(data)["portfolio_B"]["open_slots"], 0)
        data["cooldown_ms"] = 0
        self.assertEqual(visible(data)["portfolio_B"]["open_slots"], 1)

    def test_legal_second_leg_slices_on_repricing(self):
        data = tape()
        x = event(data, 120)
        x["books"]["s0"] = pair(x["ms"], p_bid="130", p_ask="130.02")
        c = visible(data)
        self.assertEqual(c["portfolio_B"]["counts"]["hedge_submit"], 2)
        self.assertEqual(c["portfolio_B"]["gross_cash_usd"], D("30"))
        self.assertEqual(c["portfolio_B"]["open_slots"], 0)
        data["slots"]["s0"]["primary"]["min_qty"] = "0.6"
        c = visible(data)
        self.assertTrue(c["safety_incident"])
        self.assertEqual(c["portfolio_B"]["counts"]["illegal_hedge_slice"], 1)

    def test_right_censor_fills_are_marked_at_cutoff(self):
        data = tape()
        data["frames"][15]["poll"] = []
        x = event(data, END - NOW - 160)
        x["books"]["s0"] = pair(x["ms"])
        x["poll"] = ["s0"]
        c = visible(data)
        self.assertIn("unresolved_terminal", c["gaps"])
        self.assertIsNone(c["model_delta_bp"])
        self.assertEqual(c["portfolio_A"]["wait_union_ms"], 160)
        data["max_hold_ms"] = HOUR
        c = visible(data)
        self.assertIsNone(c["model_delta_bp"])
        self.assertIn("unresolved_terminal", c["gaps"])
        self.assertEqual(c["portfolio_B"]["gross_cash_usd"], D("-100"))
        self.assertEqual(c["portfolio_B"]["ending_open_notional_usd"], D("100.01"))
        with self.assertRaises(ValueError):
            data["frames"].append(frame(END + 1))
            replay(data)

    def test_two_days_no_position_reset_or_funding_double_count(self):
        data = tape()
        data["cutoff_ms"] += DAY_MS
        for i in range(1, 25):
            f = frame(END + i * HOUR)
            f["funding"] = {"s0": [["0.001", "100", "1"], ["-0.001", "100", "1"]]}
            f["books"] = {"s0": pair(f["ms"])}
            data["frames"].append(f)
        result = visible(data)
        a, b = result["portfolio_A"], result["portfolio_B"]
        self.assertEqual(a["days"][1]["net_usd"], D("-4.8"))
        self.assertEqual(a["funding_usd"], D("-4.8"))
        self.assertEqual(b["days"][1]["net_usd"], 0)
        self.assertEqual(a["longest_exposure_ms"], 2 * DAY_MS)
        self.assertEqual(b["funding_usd"], 0)

    def test_same_tape_same_policy_bitwise_equivalence(self):
        data = Tape(branch())
        for q in ("visible_ahead", "zero_ahead"):
            for gate in (False, True):
                a = Arm(data, gate, q).run()
                b = Arm(data, gate, q).run()
                self.assertEqual(canonical(a.portfolio()), canonical(b.portfolio()))
                self.assertEqual(a.trace, b.trace)
                self.assertEqual(a.transitions, b.transitions)
                self.assertEqual(a.slots, b.slots)

    def test_repeat_exit_uses_one_root(self):
        data = tape()
        x = event(data, 4_000)
        x["books"]["s0"] = pair(x["ms"])
        x["poll"] = ["s0"]
        trade(data, 4_200, "3")
        c = visible(data)
        self.assertEqual(len(c["paired"]["roots"]), 1)
        self.assertEqual(c["paired"]["A"][0]["leg1_attempts"], 2)
        self.assertEqual(c["paired"]["A"][0]["first_attempt_filled"], 0)
        self.assertEqual(c["paired"]["A"][0]["open_qty"], 0)
        self.assertEqual(c["paired"]["B"][0]["leg1_attempts"], 1)

    def test_external_claim_of_completeness_cannot_promote_model(self):
        data = branch(2)
        for i in range(1, 25):
            f = frame(END + i * HOUR)
            f["funding"] = {s: [["0", "100", "1"], ["0", "100", "1"]] for s in data["slots"]}
            f["books"] = {s: pair(f["ms"]) for s in data["slots"]}
            data["frames"].append(f)
        data["cutoff_ms"] += DAY_MS
        report = replay(data)
        untrusted = experiment()
        evidence = untrusted["evidence"]
        self.assertTrue(evidence["complete"])
        m = untrusted["registration"]
        for k in ("start_ms", "entry_end_ms", "cutoff_ms", "equity_usd"):
            m[k] = data[k]
        m["registered_ms"] = START - DAY_MS
        for k, spec in m["scenarios"].items():
            case = report["scenarios"][spec["queue"]]
            spec["policy_digest"] = case["policy_digest"]
            evidence["scenarios"][k].update(case)
        evidence["tape_digest"] = report["tape_digest"]
        evidence["registration_digest"] = untrusted["registration_digest"] = validate_registration(m)
        outcome = checked(untrusted)
        self.assertEqual(outcome["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("portfolio_evidence", outcome["reasons"])
        self.assertIn("unverified_replay", outcome["reasons"])

    def test_unknown_costs_hide_unaudited_cli_cash(self):
        data = tape()
        data["frames"][20]["funding"] = {}
        case = summary(data)["scenarios"]["visible_ahead"]
        self.assertIsNone(case["portfolio_A"]["funding_usd"])
        self.assertIsNone(case["portfolio_B"]["ending_equity_usd"])
        self.assertNotIn("days", case["portfolio_B"])

    def test_idempotent_depth_with_new_timestamp(self):
        data = tape()
        slot = data["slots"]["s0"]
        slot["opening_primary_qty"] = "2"
        data["max_hold_ms"] = HOUR
        quotes = pair(NOW)
        quotes[1]["asks"] = [["100", "1"]]
        event(data, 0)["books"]["s0"] = quotes
        event(data, 1000)["books"]["s0"] = deepcopy(quotes)
        for book in event(data, 1000)["books"]["s0"]:
            book["source_ms"] = book["fx_ms"] = NOW + 1000
        event(data, 1000)["poll"] = ["s0"]
        a = visible(data)["portfolio_A"]
        self.assertEqual(a["counts"]["positive_first"], 1)
        self.assertEqual(a["counts"]["zero_fill"], 1)
        self.assertEqual(a["open_slots"], 1)
        self.assertEqual(a["longest_unpaired_ms"], 125)

    def test_unsupported_knobs_fail_closed(self):
        data = tape()
        data["slots"]["s0"]["max_hold_ms"] = 1
        with self.assertRaises(ValueError):
            replay(data)
        data = tape()
        data["slots"]["s0"]["primary"]["tick_rule"] = "tiers"
        with self.assertRaises(ValueError):
            replay(data)
        data = tape()
        trade(data, 101, "3")
        event(data, 101)["prints"][0]["source_ms"] = NOW + 100
        self.assertIn("ambiguous_print_at_arrival", visible(data)["gaps"])

    def test_summary_never_contains_market_names_or_raw_input(self):
        data = branch(2)
        data["slots"]["s0"]["primary"]["market"] = "SYNTHETIC_ONLY"
        self.assertNotIn("SYNTHETIC_ONLY", canonical(summary(data)))
        data["windows"] = ["w43"]
        result = subprocess.run(
            [sys.executable, "-B", "-S", str(Path(__file__).parent / "pair_basis_replay.py")],
            input=json.dumps(data),
            text=True,
            capture_output=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stderr, "")
        self.assertEqual(json.loads(result.stdout), {"status": "invalid_evidence"})

    def test_indexed_late_print_replay_matches_scanning_the_whole_tail(self):
        from unittest.mock import patch

        def scan(t, slot, ms):
            for row in t.frames:
                if row["ms"] >= ms:
                    for item in row["prints"]:
                        if item["slot"] == slot:
                            yield row["ms"], item

        data = tape(2)
        second = event(data, 4000)
        second["books"]["s0"] = pair(second["ms"], p_bid="100.03", p_ask="100.04")
        second["poll"] = ["s0"]
        for offset in (50, 3500, 5000, 5010):
            trade(data, offset, "1", side="buy")
            rows = event(data, offset)["prints"]
            rows.insert(0, dict(rows[0], slot="s1"))
        for late in (False, True):
            if late:
                trade(data, 5010, "1")
                event(data, 5010)["prints"][-1].update(seq=5011, source_ms=NOW + 3650)
            with patch.object(Tape, "prints_from", scan):
                reference = replay(data)
            self.assertEqual(replay(data), reference)
            t = Tape(data)
            for offset in (0, 5000, 5001, 5010, 5011):
                self.assertEqual(list(t.prints_from("s0", NOW + offset)), list(scan(t, "s0", NOW + offset)))

    def test_deferred_anchor_late_cancel_side_and_anchored_post_flat_print(self):
        # 1) Same-route anchored submission deferred past decision_ms must record gap.
        data = tape()
        data["requests_per_second"] = 3
        later = event(data, 1200)
        later["books"]["s0"] = pair(later["ms"])
        later["poll"] = ["s0"]
        t = Tape(data)
        roots = []
        Arm(t, False, "visible_ahead", roots=roots).run()
        self.assertEqual(len(roots), 1)
        roots[0].requests = [NOW - 10, NOW - 5]
        deferred = Arm(t, False, "visible_ahead", anchor=roots[0]).run()
        self.assertEqual(deferred.first_route, "post_only")
        self.assertEqual(deferred.first_actual, "post_only")
        self.assertIn("first_submission_deferred", deferred.gaps)

        # 2) At cancel due tie (ms == o.due = NOW + 3700), same-side/non-marketable print is ignored;
        #    marketable opposite-side print flags late_cancel_print AND halts the arm.
        benign = tape()
        trade(benign, 3700, qty="1", px="99.98", side="buy")  # same aggressor as resting buy -> non-marketable
        event(benign, 3700)["prints"][0]["source_ms"] = NOW + 3650
        benign_arm = visible(benign)["portfolio_A"]
        self.assertNotIn("late_cancel_print", benign_arm["gaps"])
        self.assertIsNotNone(benign_arm["longest_unpaired_ms"])

        adverse = tape()
        trade(adverse, 3700, qty="1", px="99.98", side="sell")  # marketable against resting buy @ 99.98
        event(adverse, 3700)["prints"][0]["source_ms"] = NOW + 3650
        adverse_arm = visible(adverse)["portfolio_A"]
        self.assertIn("late_cancel_print", adverse_arm["gaps"])
        self.assertIsNone(adverse_arm["longest_unpaired_ms"])

        # 3) Anchored arm that cancels ALO then exits flat via IOC must still catch a later delayed print.
        post_flat = tape()
        poll2 = event(post_flat, 4000)
        poll2["books"]["s0"] = pair(poll2["ms"], p_bid="100.03", p_ask="100.04")  # bypass -> immediate IOC close
        poll2["poll"] = ["s0"]
        trade(post_flat, 5000, qty="1", px="99.98", side="sell")
        event(post_flat, 5000)["prints"][0]["source_ms"] = NOW + 3650
        pt = Tape(post_flat)
        proots = []
        Arm(pt, False, "visible_ahead", roots=proots).run()
        anchored = Arm(pt, False, "visible_ahead", anchor=proots[0]).run()
        self.assertIn("late_cancel_print", anchored.gaps)
        self.assertTrue(anchored.halted)


if __name__ == "__main__":
    unittest.main()
