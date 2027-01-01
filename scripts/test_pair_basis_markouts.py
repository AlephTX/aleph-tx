"""Clock, coverage and ledger checks on synthetic Pair Basis tapes."""

import sys
import unittest
from decimal import Decimal as D
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from pair_basis_markouts import FillMarkouts
from pair_basis_replay_market import HEDGE, Slot
from test_pair_basis_replay import END, HOUR, NOW, canonical, event, pair, summary, tape, trade, visible


def horizon(portfolio, group, ms):
    rows = portfolio["fill_markouts"]["groups"][group]["horizons"]
    return next(row for row in rows if row["horizon_ms"] == ms)


class MarkoutTests(unittest.TestCase):
    def test_fill_mark_and_fees_match_ledger_for_both_routes(self):
        data = tape()
        trade(data, 300, "3")
        case = visible(data)
        a, b = case["portfolio_A"], case["portfolio_B"]
        maker = horizon(a, "hedge_maker", 0)
        self.assertEqual(maker["gross_usd"], D("0.01"))
        self.assertEqual(maker["fees_usd"], D("-0.004999"))
        self.assertEqual(maker["net_usd"], D("0.014999"))
        buy = maker["by_side"]["buy"]
        self.assertEqual(buy, maker["paired"])
        self.assertEqual((buy["slippage_usd"], buy["drift_usd"]), (D("-0.01"), 0))
        self.assertEqual((buy["fees_bp"], buy["net_usd"]), (D("-0.5"), D("0.014999")))
        self.assertEqual(horizon(b, "hedge_ioc", 0)["matched_net_bp"], D("-2"))
        for portfolio in (a, b):
            report = portfolio["fill_markouts"]
            self.assertEqual(report["mark"], "book_mid_usd")
            self.assertEqual(report["clock"], "fill_credit_ms")
            rows = [horizon(portfolio, name, 0) for name in report["groups"]]
            self.assertEqual(sum(r["matched"] for r in rows), 2)
            self.assertEqual(sum(r["fees_usd"] for r in rows), portfolio["fees_usd"])
            # This tape is flat at the end and has a constant mid and zero funding.
            self.assertEqual(sum(r["net_usd"] for r in rows), portfolio["days"][0]["net_usd"])

    def test_ioc_is_marked_when_credited_even_if_ack_arrives_later(self):
        data = tape()
        # IOC executes at +100 and its acknowledgement becomes visible at +125.
        for ms, bid, ask in ((110, "101", "101.02"), (1110, "102", "102.02")):
            f = event(data, ms)
            f["books"]["s0"] = pair(f["ms"], h_bid=bid, h_ask=ask)
        b = visible(data)["portfolio_B"]
        self.assertEqual(horizon(b, "hedge_ioc", 0)["gross_usd"], D("-0.01"))
        self.assertEqual(horizon(b, "hedge_ioc", 1000)["gross_usd"], D("1.01"))

    def test_maker_receipt_clock_and_exact_boundary_without_lookahead(self):
        data = tape()
        trade(data, 400, "3")
        event(data, 400)["prints"][0]["source_ms"] = NOW + 200
        for ms, bid, ask in ((1400, "101", "101.02"), (1401, "200", "200.02")):
            f = event(data, ms)
            f["books"]["s0"] = pair(f["ms"], h_bid=bid, h_ask=ask)
        a = visible(data)["portfolio_A"]
        self.assertEqual(horizon(a, "hedge_maker", 1000)["gross_usd"], D("1.03"))
        self.assertEqual(horizon(a, "hedge_maker", 2000)["gross_usd"], D("100.03"))

    def test_partial_fills_only_charge_the_fees_of_valid_observations(self):
        data = tape()
        data["max_book_age_ms"] = 1300
        trade(data, 300, "2.4")
        trade(data, 600, "0.6")
        a = visible(data)["portfolio_A"]
        self.assertEqual(horizon(a, "hedge_maker", 0)["matched"], 2)
        one = horizon(a, "hedge_maker", 1000)
        self.assertEqual((one["matched"], one["invalid_mark"], one["past_cutoff"]), (1, 1, 0))
        self.assertEqual(one["matched_notional_usd"], D("39.992"))
        self.assertEqual(one["fees_usd"], D("-0.0019996"))
        two = horizon(a, "hedge_maker", 2000)
        self.assertEqual(two["invalid_mark"], 2)
        self.assertEqual(two["fees_usd"], 0)
        self.assertIsNone(two["matched_net_bp"])
        self.assertEqual(two["paired"]["invalid_after_zero"], 2)
        self.assertIsNone(two["paired"]["net_usd"])
        self.assertIsNone(two["paired"]["fees_bp"])

    def test_paired_decomposition_uses_the_same_fills_on_both_sides_of_each_horizon(self):
        # Exercise the scorer directly. The trading simulation normally rejects
        # stale entry books before booking a fill.
        marks = FillMarkouts(book_age=100, fx_age=1000, max_depeg_bp=D(30))
        slot = Slot.parse("s0", tape()["slots"]["s0"], NOW)
        for offset, signed, spread in ((0, 5, 1), (10, 1, 1), (20, -2, 1), (300, 3, 3), (400, 4, 4)):
            ms = NOW + offset
            quote = ms if offset else ms - 500
            slot.refresh(ms, pair(quote, h_bid=str(100 - spread), h_ask=str(100 + spread)))
            direction = 1 if signed > 0 else -1
            size = D(abs(signed))
            value = size * (100 + direction * spread)
            cash, fee = slot.credit(HEDGE, ms, direction, size, value, maker=False)
            marks.record(ms, slot, HEDGE, D(signed), cash, fee, maker=False)
        slot.refresh(NOW + 1000, pair(NOW + 1000, h_bid="100", h_ask="102"))
        marks.settle_through(NOW + 1350)
        zero, one, two = marks.report()["groups"]["hedge_ioc"]["horizons"][:3]
        self.assertEqual(zero["paired"]["slippage_usd"], 28)
        # The first fill recovered at 1s, the fourth has stale prices, the
        # fifth is censored. Only the second buy and the sell have both mids.
        self.assertEqual((one["matched"], one["matched_notional_usd"], one["fees_usd"]), (3, 804, D("0.0804")))
        matched = one["paired"]
        self.assertEqual((matched["fills"], matched["fill_notional_usd"]), (5, 1529))
        for key, count, amount in (
            ("invalid_zero", 1, 505),
            ("invalid_after_zero", 1, 309),
            ("past_cutoff_after_zero", 1, 416),
            ("matched", 2, 299),
        ):
            self.assertEqual((matched[key], matched[key + "_notional_usd"]), (count, amount))
        buy, sell = one["by_side"]["buy"], one["by_side"]["sell"]
        self.assertEqual((buy["slippage_usd"], buy["drift_usd"]), (1, 1))
        self.assertEqual((sell["slippage_usd"], sell["drift_usd"]), (2, -2))
        self.assertEqual((matched["fees_bp"], matched["net_usd"]), (1, D("-4.0299")))
        self.assertEqual(matched["net_usd"], buy["net_usd"] + sell["net_usd"])
        self.assertEqual(matched["net_bp"], D("-134.779264214046823"))
        self.assertEqual(two["paired"]["past_cutoff_after_zero"], 4)
        self.assertIsNone(two["paired"]["net_bp"])

    def test_long_horizons_are_inclusive_and_do_not_reprice_the_short_window(self):
        cutoff = NOW + 256_000
        marks = FillMarkouts(100, 100, D(30), cutoff_ms=cutoff)
        slot = Slot.parse("s0", tape()["slots"]["s0"], NOW)
        slot.refresh(NOW, pair(NOW, h_bid="99", h_ask="101"))
        marks.record(NOW, slot, HEDGE, D(1), D(-100), D("0.01"), maker=True)
        marks.record(NOW + 1, slot, HEDGE, D(-1), D(100), D("0.01"), maker=True)

        def rows():
            return marks.report()["groups"]["hedge_maker"]["horizons"]

        def quote(seconds, mid):
            at = NOW + seconds * 1000
            marks.settle_through(at - 1)
            slot.refresh(at, pair(at, h_bid=str(mid - 1), h_ask=str(mid + 1)))
            marks.settle_through(min(at + 1, cutoff))

        for seconds in (1, 2, 4, 8, 16):
            quote(seconds, 100)
        short = rows()[:6]
        for seconds in (32, 64, 128, 256):
            quote(seconds, 98)
        result = rows()
        self.assertEqual(result[:6], short)
        self.assertEqual([r["horizon_ms"] for r in result], [0] + [1000 << i for i in range(9)])
        for row in result[6:-1]:
            self.assertEqual(row["matched"], 2)
            self.assertEqual(row["by_side"]["buy"]["drift_usd"], -2)
            self.assertEqual(row["by_side"]["sell"]["drift_usd"], 2)
        last = result[-1]
        self.assertEqual((last["matched"], last["past_cutoff"], last["invalid_mark"]), (1, 1, 0))
        self.assertEqual(last["paired"]["net_usd"], D("-2.01"))
        self.assertEqual(last["by_side"]["sell"]["past_cutoff_after_zero"], 1)
        self.assertFalse(any(marks.pending.values()))

    def test_missing_late_marks_never_carry_short_prices_or_charge_fees(self):
        marks = FillMarkouts(100, 100, D(30))
        slot = Slot.parse("s0", tape()["slots"]["s0"], NOW)
        slot.refresh(NOW, pair(NOW, h_bid="99", h_ask="101"))
        marks.record(NOW, slot, HEDGE, D(1), D(-100), D("0.01"), maker=False)
        marks.settle_through(NOW + 256_000)
        last = marks.report()["groups"]["hedge_ioc"]["horizons"][-1]
        self.assertEqual((last["horizon_ms"], last["invalid_mark"], last["fees_usd"]), (256_000, 1, 0))
        self.assertIsNone(last["paired"]["net_bp"])

    def test_fill_fx_and_mark_fx_are_independent_and_invalid_leg_is_local(self):
        data = tape()
        data["frames"][15]["books"]["s0"][1]["fx_usd"] = "0.999"
        f = event(data, 1100)
        f["books"]["s0"] = pair(f["ms"])
        f["books"]["s0"][1]["fx_usd"] = "1.001"
        f["books"]["s0"][0]["fx_usd"] = "1.005"
        b = visible(data)["portfolio_B"]
        row = horizon(b, "hedge_ioc", 1000)
        self.assertEqual(row["gross_usd"], D("99.99") * D("1.001") - D("99.9"))
        self.assertEqual(row["fees_usd"], D("0.00999"))
        self.assertEqual(row["paired"]["slippage_usd"], D("0.00999"))
        self.assertEqual(row["paired"]["drift_usd"], D("99.99") * D("0.002"))
        self.assertEqual(row["paired"]["net_usd"], row["net_usd"])
        self.assertEqual(horizon(b, "primary_ioc", 1000)["invalid_mark"], 1)

    def test_inclusive_cutoff_distinguishes_not_yet_due_from_stale(self):
        data = tape()
        data["max_hold_ms"] = HOUR
        data["frames"][15]["poll"] = []
        f = event(data, END - NOW - 1100)
        f["books"]["s0"] = pair(f["ms"])
        f["poll"] = ["s0"]
        data["frames"][-1]["books"]["s0"] = pair(END, h_bid="101", h_ask="101.02")
        b = visible(data)["portfolio_B"]
        self.assertEqual(horizon(b, "hedge_ioc", 1000)["gross_usd"], D("1.01"))
        late = horizon(b, "primary_ioc", 1000)
        self.assertEqual((late["matched"], late["past_cutoff"], late["invalid_mark"]), (0, 1, 0))
        self.assertIsNone(late["matched_net_bp"])

    def test_sell_and_sliced_ioc_are_weighted_by_executed_notional(self):
        data = tape()
        f = event(data, 120)
        f["books"]["s0"] = pair(f["ms"], p_bid="130", p_ask="130.02")
        f = event(data, 250)
        f["books"]["s0"] = pair(f["ms"], p_bid="140", p_ask="140.02")
        b = visible(data)["portfolio_B"]
        row = horizon(b, "primary_ioc", 0)
        self.assertEqual(row["matched"], 2)
        self.assertEqual(row["matched_notional_usd"], D("135"))
        self.assertEqual(row["net_usd"], D("-0.0235"))
        self.assertEqual(row["matched_net_bp"], D("-1.74074074074074074"))

    def test_aggregate_only_and_no_cash_disclosure_for_an_incomplete_arm(self):
        data = tape()
        data["slots"]["s0"]["primary"]["market"] = "PRIVATE_TEST_MARKET"
        clean = summary(data)
        self.assertNotIn("PRIVATE_TEST_MARKET", canonical(clean))
        self.assertFalse(clean["live_authorized"])
        self.assertEqual(clean["scenarios"]["visible_ahead"]["portfolio_A"]["fill_markouts"]["groups"], {})
        trade(data, 100, "3")
        case = summary(data)["scenarios"]["visible_ahead"]
        self.assertIsNone(case["portfolio_A"]["fill_markouts"])
        self.assertTrue(case["portfolio_B"]["fill_markouts"]["groups"])
        self.assertIsNone(case["model_delta_bp"])


if __name__ == "__main__":
    unittest.main()
