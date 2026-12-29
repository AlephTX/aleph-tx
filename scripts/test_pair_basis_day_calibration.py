"""Synthetic-only tests for paired trading-day calibration."""

import itertools
import json
import math
import statistics
import unittest
from datetime import date
from typing import Any, cast
from unittest.mock import patch

if __package__:
    from . import pair_basis_day_calibration as dc
else:
    import pair_basis_day_calibration as dc


DATES = tuple(date(2026, 1, i) for i in range(5, 10))
ROWS = ((-0.5, 1.0, -3.0), (0.1, 2.0, 3.0), (0.7, 3.0, 1.0), (0.3, 4.0, -4.0), (0.2, 5.0, 2.0))
PANEL = dc.DailyPanel(DATES, ("a", "target", "c"), ROWS)


class DailyPanelTests(unittest.TestCase):
    def test_uses_all_pairs_and_subtracts_matched_baseline(self):
        panel = dc.paired_days([(d, {"a": (i * 8.0, i * 9.0)}) for i, d in enumerate(DATES)], ["a"])
        self.assertEqual(panel.deltas, tuple((float(i),) for i in range(5)))
        for value in (None, float("nan"), True, math.inf):
            with self.subTest(value=value), self.assertRaises(ValueError):
                dc.paired_days([(d, {"a": (1.0, cast(float, value))}) for d in DATES], ["a"])

    def test_no_implicit_day_or_arm_drops(self):
        valid = {"a": (1.0, 2.0)}
        for days in ((DATES[0], DATES[0]), (DATES[1], DATES[0]), (DATES[0],)):
            with self.assertRaises(ValueError):
                dc.paired_days([(d, {"a": (i, 1.0)}) for i, d in enumerate(days)], ["a"])
        with self.assertRaises(ValueError):
            dc.paired_days([(DATES[0], valid), (DATES[1], {})], ["a"])
        with self.assertRaises(ValueError):
            dc.paired_days([(d, valid) for d in DATES], ["a"])
        with self.assertRaises(ValueError):
            dc.paired_days([(d, valid) for d in DATES], ["a", "a"])

    def test_v3_reconciliation_never_uses_halt_cash(self):
        summary = {
            "scorable": True,
            "terminal_unpriced": False,
            "unresolved_residuals": [],
            "stop_reason": "cutoff",
            "missing_funding_mid_events": 0,
            "missing_funding_rate_events": 0,
            "gross_cash_usd": 5,
            "term_liq_mtm_usd": -1,
            "fees_usd": 0.5,
            "funding_usd": 0.25,
            "net_liq_usd": 3.75,
            "known_cash_to_halt_usd": 15,
            "buckets": {"0": 2, "900000": 1.75},
        }
        self.assertEqual(dc.v3_diagnostic_net(summary, 0, 1_800_000), 3.75)
        for k in summary:
            if k != "known_cash_to_halt_usd":
                with self.subTest(k=k), self.assertRaises(ValueError):
                    dc.v3_diagnostic_net({i: v for i, v in summary.items() if i != k}, 0, 1_800_000)
        for change in (
            {"missing_funding_mid_events": 1},
            {"terminal_unpriced": True},
            {"unresolved_residuals": [1]},
            {"scorable": False, "net_liq_usd": None},
            {"fees_usd": 0.4},
            {"buckets": {"0": 3.75}},
            {"buckets": {"0": 1, "900000": 1}},
            {"buckets": {"0": 2, "900000": math.nan}},
            {"buckets": {"0": 2, "1800000": 1.75}},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                dc.v3_diagnostic_net(summary | change, 0, 1_800_000)

    def test_no_silent_substitute_if_numpy_missing(self):
        with patch.object(dc, "np", None), self.assertRaises(RuntimeError):
            dc.observed_test(PANEL)


@unittest.skipIf(dc.np is None, "NumPy optional for offline numerical diagnostics")
class SignTestTests(unittest.TestCase):
    def test_max_t_against_direct_studentized_enumeration(self):
        def t(row):
            return statistics.mean(row) * math.sqrt(len(row)) / statistics.stdev(row)

        cols = tuple(zip(*ROWS, strict=True))
        obs = [t(col) for col in cols]
        perm = [
            [t([a * b for a, b in zip(col, sign, strict=True)]) for col in cols]
            for sign in itertools.product([-1, 1], repeat=5)
        ]
        actual = dc.observed_test(PANEL)
        self.assertTrue(actual["exact_enumeration"])
        order = sorted(range(len(obs)), key=lambda i: -obs[i])
        prior = 0
        for j, k in enumerate(order):
            arm = actual["arms"][PANEL.arms[k]]
            count = sum(max(row[i] for i in order[j:]) >= obs[k] for row in perm)
            prior = max(prior, count)
            self.assertEqual(arm["p_stepdown"], prior / 32)
            self.assertEqual(arm["p_single"], sum(row[k] >= obs[k] for row in perm) / 32)
        self.assertEqual(actual["arms"]["target"]["p_single"], 1 / 32)
        self.assertEqual(actual["arms"]["target"]["p_stepdown"], 2 / 32)

    def test_duplicate_and_mirror_columns_share_signs(self):
        values = (1.0, 2.0, 3.0, 4.0, 5.0)
        copy = dc.DailyPanel(DATES, ("x", "copy"), tuple((x, x) for x in values))
        reverse = dc.DailyPanel(DATES, ("x", "reverse"), tuple((x, -x) for x in values))
        self.assertEqual(dc.observed_test(copy)["arms"]["x"]["p_stepdown"], 1 / 32)
        self.assertEqual(dc.observed_test(reverse)["arms"]["x"]["p_stepdown"], 2 / 32)
        both = dc.observed_test(copy, both_directions=True)
        self.assertEqual(both["arms"]["x"]["p_stepdown"], 2 / 32)
        self.assertEqual(both["min_attainable_p_bound"], 2 / 32)

    def test_zero_days_are_kept_ties_counted(self):
        panel = dc.DailyPanel(DATES, ("x",), ((1.0,), (2.0,), (3.0,), (0.0,), (0.0,)))
        self.assertEqual(dc.observed_test(panel)["arms"]["x"]["p_single"], 4 / 32)

    def test_monte_carlo_add_one_and_reproducibility(self):
        dates = tuple(date(2026, 1, i) for i in range(1, 15))
        panel = dc.DailyPanel(dates, ("x",), tuple((float(i + 1),) for i in range(len(dates))))
        result = dc.observed_test(panel, draws=99, seed=11)
        self.assertFalse(result["exact_enumeration"])
        self.assertGreaterEqual(result["arms"]["x"]["p_single"], 1 / 100)
        self.assertEqual(result, dc.observed_test(panel, draws=99, seed=11))

    def test_power_counts_target_and_false_positives_even_when_both_reject(self):
        opts: dict[str, Any] = dict(days=15, reps=250, draws=99, effects_usd=(0.0, 100.0), seed=4242)
        result = dc.power_study(PANEL, "target", **opts)
        self.assertEqual(result, dc.power_study(PANEL, "target", **opts))
        self.assertTrue(result["diagnostic_only"])
        json.dumps(result, allow_nan=False)
        null, alt = result["cells"]
        self.assertEqual(null["any_rejection"], null["true_null_fwer"])
        self.assertGreater(null["any_rejection"]["hits"], null["target_rejection"]["hits"])
        self.assertEqual(alt["target_rejection"]["hits"], 250)
        self.assertGreater(alt["true_null_fwer"]["hits"], 0)
        self.assertLess(alt["true_null_fwer"]["hits"], alt["any_rejection"]["hits"])

    def test_shift_is_fixed_per_day_only_on_named_column(self):
        opts: dict[str, Any] = dict(days=7, reps=8, effects_usd=(0.0, 0.05, 0.1))
        with patch.object(dc, "_scores", wraps=dc._scores) as spy:
            dc.power_study(PANEL, "c", **opts)
        base, first, second = [call.args[0] for call in spy.call_args_list]
        self.assertEqual(first.shape, (8, 7, 1))
        self.assertLess(abs(first[:, :, 0] - base[:, :, 2] - 0.05).max(), 1e-12)
        self.assertLess(abs(second[:, :, 0] - base[:, :, 2] - 0.1).max(), 1e-12)

    def test_invalid_power_requests(self):
        cases: tuple[dict[str, Any], ...] = (
            {"effects_usd": (0.1,)},
            {"effects_usd": (0, -0.1)},
            {"model": "cross_day"},
            {"days": 1},
        )
        for args in cases:
            call_args: dict[str, Any] = {"days": 5} | args
            with self.assertRaises(ValueError):
                dc.power_study(PANEL, "a", **call_args)
        with self.assertRaises(ValueError):
            dc.power_study(PANEL, "missing", days=5)

    def test_dependence_stress_observes_whole_joint_days(self):
        with patch.object(dc, "_scores", wraps=dc._scores) as spy:
            dc.power_study(PANEL, "a", days=5, reps=8, effects_usd=(0.0,), model="repeat_pairs")
        x = spy.call_args_list[0].args[0]
        self.assertTrue((x[:, :4:2] == x[:, 1:4:2]).all())
        self.assertTrue((x[:, 0] != x[:, 2]).any())


if __name__ == "__main__":
    unittest.main()
