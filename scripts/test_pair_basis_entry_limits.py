"""Synthetic Hedge-first entry and independent Arcus exit arms. No venue connections."""

import sys
import unittest
from decimal import Decimal as D
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from pair_basis_replay import HOUR, Tape, replay
from test_pair_basis_replay import END, NOW, event, frame, pair, tape, trade

FLOOR = "leg1_edge_bounded_min_net_bps"


def cycle(*, high="100.20", slip="8", fx="1", delay=100, mode="stable", adverse=False) -> dict:
    """Open from flat and settle on the next hour's old inventory, then allow both exits."""
    data = tape()
    data["arrival_ms"] = delay
    slot = data["slots"]["s0"]
    slot.update(
        opening_primary_qty="0", opened_ms=0, slippage_bp=slip, entry_bp="10.5", leg1_edge_bounded_min_net_bps="1"
    )
    slot["primary"]["taker_bp"] = "2.25"
    slot["hedge"]["taker_bp"] = "0.90"
    slot["hedge"]["maker_bp"] = "0.30"

    def book(offset, bid):
        row = event(data, offset)
        books = pair(row["ms"], "99.99", "100", bid, str(D(bid) + D(".01")))
        books[0]["fx_usd"] = fx
        row["books"]["s0"] = books
        return books

    initial = book(0, high)
    if mode == "thin_decision":
        initial[1]["bids"] = [[high, "0.3"], ["100.13", "2"]]
    elif mode == "move":
        book(90, "100.13")
    elif mode == "partial_first":
        book(90, high)[1]["bids"] = [[high, "0.5"]]
    elif mode == "partial_second":
        book(delay + 40, high)[0]["asks"] = [["100", "0.5"]]
    elif mode not in ("stable", "queue"):
        raise ValueError("unknown stress")
    settlement = event(data, HOUR)
    if adverse:
        settlement["funding"]["s0"] = [["0.001", "100", "1"], ["-0.001", "100", "1"]]
    settlement["poll"] = ["s0"]
    trade(data, HOUR + 900, "1" if mode == "queue" else "3")
    retry = event(data, HOUR + 4600)
    retry["books"]["s0"] = pair(retry["ms"], p_bid="100.03", p_ask="100.04")
    retry["poll"] = ["s0"]
    return data


def time_stop(rate="0.0001") -> dict:
    """Twelve synthetic hourly settlements, then the example's 12 h forced exit."""
    data = cycle()
    data["max_hold_ms"] = 12 * HOUR
    data["cutoff_ms"] = END + 24 * HOUR
    data["frames"] = [r for r in data["frames"] if r["ms"] <= NOW]
    for ms in range(NOW + HOUR, data["cutoff_ms"] + 1, HOUR):
        row = frame(ms)
        row["books"]["s0"] = pair(ms)
        row["funding"]["s0"] = [[rate, "100", "1"], [str(-D(rate)), "100", "1"]]
        data["frames"].append(row)
    timeout = event(data, 12 * HOUR + 1000)
    timeout["books"]["s0"] = pair(timeout["ms"])
    timeout["poll"] = ["s0"]
    return data


def portfolios(data):
    for scenario in replay(data)["scenarios"].values():
        for arm in ("portfolio_A", "portfolio_B"):
            yield scenario[arm]


class EntryLimitsTests(unittest.TestCase):
    def test_rounded_limits_in_both_directions_with_fx_and_unequal_fees(self):
        for d in (-1, 1):
            for fx in ("0.9997", "1", "1.0003"):
                data = cycle(fx=fx)
                slot = Tape(data).slots["s0"]
                books = event(data, 0)["books"]["s0"]
                if d > 0:
                    books.reverse()
                    books[0]["fx_usd"], books[1]["fx_usd"] = fx, "1"
                slot.refresh(NOW, books)
                p, h = slot.books
                limits = (p.limit(-d, slot.slip), h.limit(d, slot.slip))
                bounded = slot.entry_limits(d, limits)
                self.assertIsNotNone(bounded)
                assert bounded is not None
                primary, hedge = bounded
                self.assertEqual(primary, limits[0])
                self.assertLessEqual(d * (hedge - limits[1]), 0)
                if fx == "1" and d == -1:
                    self.assertEqual(bounded, (D("100.08"), D("100.16")))
                pp = primary * D(fx)
                cost = hedge if d == 1 else pp
                net = (pp - hedge) * d * 10000 - pp * D("4.5") - hedge * D("1.8")
                self.assertGreaterEqual(net, cost)

    def test_impossible_price_and_thin_depth_reject_before_submission(self):
        for data, reason in [
            (cycle(slip="15"), "entry_net_edge_floor"),
            (cycle(high="100.14"), "entry_net_edge_floor"),
            (cycle(mode="thin_decision"), "entry_bounded_depth"),
        ]:
            for arm in portfolios(data):
                self.assertEqual(arm["counts"][reason], 1)
                self.assertNotIn("entry_attempts", arm["counts"])
                self.assertEqual(arm["ending_open_notional_usd"], 0)

    def test_floor_is_opt_in_and_does_not_block_exits(self):
        data = cycle(slip="15")
        guarded = Tape(data)
        del data["slots"]["s0"][FLOOR]
        legacy = Tape(data)
        self.assertNotEqual(guarded.model_digest, legacy.model_digest)
        for arm in portfolios(data):
            self.assertEqual(arm["counts"]["closed"], 1)
        for hold in [1, 86_400_000]:
            data = tape()
            data["max_hold_ms"] = hold
            data["slots"]["s0"][FLOOR] = "200"
            trade(data, 900, "3")
            for arm in portfolios(data):
                self.assertEqual(arm["counts"]["closed"], 1)

    def test_execution_changes_at_arrival_and_partial_hedges_stop_scoring(self):
        for arm in portfolios(cycle(mode="move", delay=100)):
            self.assertEqual(arm["counts"]["zero_fill"], 1)
        for arm in portfolios(cycle(mode="move", delay=50)):
            self.assertEqual(arm["counts"]["closed"], 1)
        for arm in portfolios(cycle(mode="partial_first", adverse=True)):
            self.assertEqual(arm["funding_usd"], D("-0.1"))
            self.assertEqual(arm["ending_open_notional_usd"], 0)
        for case in replay(cycle(mode="partial_second"))["scenarios"].values():
            self.assertTrue(case["safety_incident"])
            self.assertIsNone(case["model_delta_bp"])

    def test_signed_settlements_change_cash_without_lookahead_or_credit_for_missing(self):
        base = replay(cycle())
        adverse = replay(cycle(adverse=True))
        missing = cycle()
        event(missing, HOUR)["funding"] = {}
        unverified = replay(missing)
        for queue, case in adverse["scenarios"].items():
            self.assertEqual(case["first_route_divergence_ms"], NOW + HOUR)
            self.assertEqual(case["comparison"]["actual_switches"], 1)
            self.assertIsNone(unverified["scenarios"][queue]["model_delta_bp"])
            for key in ("portfolio_A", "portfolio_B"):
                flat = base["scenarios"][queue][key]
                paid = case[key]
                self.assertEqual(flat["counts"], paid["counts"])
                self.assertEqual(paid["ending_open_notional_usd"], 0)
                self.assertEqual(paid["funding_usd"], D("-0.2"))
                self.assertGreater(flat["ending_equity_usd"], 10000)
                self.assertLess(paid["ending_equity_usd"], 10000)
                self.assertEqual(paid["ending_equity_usd"] - flat["ending_equity_usd"], D("-0.2"))
                self.assertFalse(unverified["scenarios"][queue][key]["funding_complete"])

    def test_conservative_hold_crosses_twelve_settlements_and_forces_exit(self):
        for arm in portfolios(time_stop()):
            self.assertEqual(arm["counts"]["closed"], 1)
            self.assertNotIn("post_only", arm["counts"])
            self.assertEqual(arm["ending_open_notional_usd"], 0)
            self.assertEqual(arm["funding_usd"], D("-0.24"))
            self.assertEqual(arm["ending_equity_usd"], D("9999.896982"))

    def test_invalid_floor_is_never_treated_as_disabled(self):
        for invalid in ("201", "-51", None, "NaN", True, 1.2):
            data = cycle()
            data["slots"]["s0"][FLOOR] = invalid
            with self.assertRaises(ValueError):
                Tape(data)


if __name__ == "__main__":
    unittest.main()
