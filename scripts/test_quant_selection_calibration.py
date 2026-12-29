"""Synthetic regression and falsification tests for the offline selection diagnostic."""

import json
import math
import random
import unittest
from typing import Any
from unittest.mock import patch

if __package__:
    from . import quant_selection_calibration as calibration
else:
    import quant_selection_calibration as calibration


class SelectionCalibrationTests(unittest.TestCase):
    def setUp(self) -> None:
        rng = random.Random(21)
        self.x = {i: rng.gauss(0, 1) for i in range(80)}
        self.zero = dict.fromkeys(self.x, 0.0)
        self.reverse = {t: -v for t, v in self.x.items()}

    def test_same_grid_with_common_baseline_and_permuted_columns(self):
        base = {t: t % 5 - 2 for t in self.x}
        a = {t: 2 * (t % 2) - 1 for t in base}
        b = {t: t % 7 - 2 for t in base}
        candidates = {"a": a, "b": b}
        shifted = {k: {t: col[t] + base[t] for t in reversed(base)} for k, col in reversed(candidates.items())}
        first = calibration.compare_net_cash(candidates, self.zero, seed=17, n_boot=99)
        second = calibration.compare_net_cash(shifted, base, seed=17, n_boot=99)
        self.assertEqual(first, second)
        self.assertTrue(first["diagnostic_only"])
        json.dumps(first, allow_nan=False)
        self.assertEqual(first["trials"]["a"]["mean_delta_usd"], 0.0)

    def test_exact_copies_do_not_raise_the_joint_threshold(self):
        one = calibration.compare_net_cash({"a": self.x}, self.zero, n_boot=399)
        many = calibration.compare_net_cash({"a": self.x, "b": self.x, "c": self.x}, self.zero, n_boot=399)
        self.assertEqual(many["duplicate_groups"], [["a", "b", "c"]])
        self.assertEqual(many["spa_p_value"], one["spa_p_value"])
        self.assertEqual(many["stepdown_p_values"], dict.fromkeys(("a", "b", "c"), one["stepdown_p_values"]["a"]))
        self.assertEqual(many["dsr"]["num_trials_raw"], 3)
        self.assertAlmostEqual(many["dsr"]["effective_independent_trials"], 1.0)

    def test_mirrors_expand_the_search_despite_effective_rank_one(self):
        one = calibration.compare_net_cash({"a": self.x}, self.zero, n_boot=399)
        both = calibration.compare_net_cash({"a": self.x, "b": self.reverse}, self.zero, n_boot=399)
        self.assertEqual(both["mirror_pairs"], [["a", "b"]])
        self.assertAlmostEqual(both["dsr"]["effective_independent_trials"], 1.0)
        self.assertGreater(both["stepdown_p_values"]["a"], one["stepdown_p_values"]["a"])
        self.assertGreater(both["spa_p_value"], one["spa_p_value"])
        shifted = {t: 3 * v - 0.02 for t, v in self.reverse.items()}
        offset = calibration.compare_net_cash({"a": self.x, "b": shifted}, self.zero, n_boot=39)
        self.assertEqual(offset["mirror_pairs"], [["a", "b"]])

    def test_joint_draws_consistent_recentering_and_monotone_stepdown(self):
        # Four length-16 panels with every index equal to the draw number.
        # Centered bootstrap t-vectors: (0,3,0), (0,0,3), (3,0,0), (-3,-3,-3).
        cols = {
            "a": [0, 0, 3 / 16, -3 / 16] + [0] * 12,
            "b": [3 / 16, 0, 0, -3 / 16] + [0] * 12,
            "c": [0, 3 / 16, 0, -3 / 16] + [0] * 12,
        }
        with patch.object(calibration.random, "Random") as rng:
            rng.return_value.randrange.side_effect = [i for i in range(4) for _ in range(16)]
            rng.return_value.random.return_value = 0.0
            spa, rw = calibration._joint_p_values(cols, {"a": 2.0, "b": 1.0, "c": -4.0}, 1.0, 4, 7)
        # SPA shifts only c by -4. RW uses unshifted suffix maxima, so its
        # initial 3/5 for b is raised to the preceding 4/5.
        self.assertEqual(spa, 3 / 5)
        self.assertEqual(rw, {"a": 4 / 5, "b": 4 / 5, "c": 1.0})

    def test_serial_dependence_and_block_choice_are_visible(self):
        x = {t: (1.1 if t % 20 < 10 else -0.9) for t in self.x}
        iid = calibration.compare_net_cash({"a": x}, self.zero, avg_block_len=1, n_boot=199)
        blocked = calibration.compare_net_cash({"a": x}, self.zero, avg_block_len=4, n_boot=199)
        trial = blocked["trials"]["a"]
        self.assertGreater(trial["lag1_autocorrelation"], 0.7)
        self.assertLess(trial["hac_t"], trial["naive_t"])
        self.assertGreater(blocked["spa_p_value"], iid["spa_p_value"])

    def test_strong_signal_and_negative_control(self):
        loss = {t: v - 2 for t, v in self.x.items()}
        win = {t: v + 2 for t, v in self.x.items()}
        negative = calibration.compare_net_cash({"loss": loss}, self.zero, n_boot=99)
        self.assertEqual(negative["spa_p_value"], 1)
        positive = calibration.compare_net_cash({"loss": loss, "win": win}, self.zero, n_boot=99)
        self.assertEqual(positive["spa_p_value"], 0.01)
        self.assertEqual(positive["stepdown_p_values"], {"win": 0.01, "loss": 1.0})

    def test_reject_partial_shifted_empty_constant_and_invalid_panels(self):
        for col in (
            {}, {t: v for t, v in self.x.items() if t}, {t + 1: v for t, v in self.x.items()},
            self.zero, dict.fromkeys(self.x, 0.01), {**self.x, 3: None}, {**self.x, 4: False},
            {**self.x, 3: math.nan}, {**self.x, 1: math.inf}, {**self.x, 2: 1e300},
        ):
            with self.assertRaises(ValueError):
                calibration.compare_net_cash({"ok": self.x, "bad": col}, self.zero, n_boot=9)
        for baseline in ({}, {t: 0 for t in self.x if t != 2}, dict.fromkeys(range(15), 0), {**self.zero, 4: math.nan}):
            with self.assertRaises(ValueError):
                calibration.compare_net_cash({"a": {t: self.x[t] for t in baseline}}, baseline, n_boot=9)
        with self.assertRaises(ValueError):
            calibration.compare_net_cash({}, self.zero)
        bad_kwargs: tuple[dict[str, Any], ...] = (
            {"n_boot": 0},
            {"seed": True},
            {"avg_block_len": math.nan},
            {"avg_block_len": 21},
        )
        for kwargs in bad_kwargs:
            with self.assertRaises(ValueError):
                calibration.compare_net_cash({"a": self.x}, self.zero, **kwargs)

    def test_synthetic_harness_determinism_and_denominators(self):
        result = calibration.synthetic_calibration(repetitions=3, n_boot=39)
        self.assertEqual(result, calibration.synthetic_calibration(repetitions=3, n_boot=39))
        self.assertTrue(result["synthetic_only"])
        for name, row in result["cases"].items():
            counts = row["counts"]
            self.assertTrue(all(0 <= x <= 3 for x in counts.values()))
            if name.endswith("_null"):
                self.assertEqual(counts["stepdown_any_le_005"], counts["stepdown_false_positive"])
            else:
                self.assertGreater(counts["stepdown_long_0_le_005"], 0)


if __name__ == "__main__":
    unittest.main()
