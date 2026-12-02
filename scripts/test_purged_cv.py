#!/usr/bin/env python3
"""Unit tests for scripts/purged_cv.py."""

from __future__ import annotations

import math
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from purged_cv import (
    CombinatorialPurgedCV,
    PurgedKFold,
    verify_split_isolation,
)


class PurgedCVTests(unittest.TestCase):
    def test_purged_kfold_5s_and_30s_overlapping_markout_zero_leakage(self) -> None:
        # Simulate 120 microstructure events spaced every 1_000 ms with 30_000 ms markout horizon.
        intervals = [(t * 1_000, t * 1_000 + 30_000) for t in range(120)]
        embargo_ms = 5_000
        cv = PurgedKFold(n_splits=5, embargo_ms=embargo_ms)
        self.assertEqual(cv.get_n_splits(), 5)

        detailed = list(cv.split_detailed(intervals))
        self.assertEqual(len(detailed), 5)

        seen_test: list[int] = []
        for sp in detailed:
            seen_test.extend(sp.test_indices)
            self.assertGreater(len(sp.train_indices), 0)
            self.assertGreater(len(sp.test_indices), 0)
            verify_split_isolation(intervals, sp.train_indices, sp.test_indices, embargo_ms=embargo_ms)

            # Verify exact boundary exclusion: pre-test must end < test_min_start,
            # post-test must start > test_max_end + embargo_ms.
            test_min_start = min(intervals[j][0] for j in sp.test_indices)
            test_max_end = max(intervals[j][1] for j in sp.test_indices)
            for i in sp.train_indices:
                s_i, e_i = intervals[i]
                self.assertTrue(
                    e_i < test_min_start or s_i > test_max_end + embargo_ms,
                    msg=f"Sample {i} [{s_i}, {e_i}] leaked near [{test_min_start}, {test_max_end}] + {embargo_ms}",
                )

        # Every sample appears in exactly one test fold.
        self.assertEqual(sorted(seen_test), list(range(120)))
        # Middle folds purge both leading and trailing overlap plus embargo.
        self.assertGreater(detailed[2].purged_count, 0)
        self.assertGreater(detailed[2].embargoed_count, 0)

    def test_purged_kfold_handles_unsorted_inputs_and_exact_embargo_boundary(self) -> None:
        # 5s markout horizon on reversed timestamps; verify original indices are returned cleanly.
        ordered = [(i * 1_000, i * 1_000 + 5_000) for i in range(40)]
        reversed_intervals = list(reversed(ordered))
        embargo_ms = 5_000
        cv = PurgedKFold(n_splits=4, embargo_ms=embargo_ms)

        all_test: list[int] = []
        for train_idx, test_idx in cv.split(reversed_intervals):
            all_test.extend(test_idx)
            verify_split_isolation(reversed_intervals, train_idx, test_idx, embargo_ms=embargo_ms)
        self.assertEqual(sorted(all_test), list(range(40)))

    def test_cpcv_combinations_paths_and_isolation(self) -> None:
        # 60 events with 5s markout toxicity horizon, 6 groups, 2 test groups -> C(6,2)=15 splits, 5 paths.
        intervals = [(i * 1_000, i * 1_000 + 5_000) for i in range(60)]
        embargo_ms = 2_000
        cpcv = CombinatorialPurgedCV(n_groups=6, n_test_groups=2, embargo_ms=embargo_ms)

        self.assertEqual(cpcv.get_n_splits(), math.comb(6, 2))
        self.assertEqual(cpcv.n_splits, 15)
        self.assertEqual(cpcv.n_paths, 5)

        splits = list(cpcv.split_detailed(intervals))
        self.assertEqual(len(splits), 15)

        for sp in splits:
            self.assertGreater(len(sp.train_indices), 0)
            self.assertEqual(len(sp.test_indices), 20)
            verify_split_isolation(intervals, sp.train_indices, sp.test_indices, embargo_ms=embargo_ms)

        paths = cpcv.backtest_paths()
        self.assertEqual(len(paths), 5)
        for path in paths:
            self.assertEqual([gid for _, gid in path], list(range(6)))
            for split_id, gid in path:
                self.assertIn(gid, splits[split_id].test_groups)

    def test_verify_split_isolation_catches_overlap_and_embargo_violation(self) -> None:
        intervals = [
            (0, 5_000),      # 0
            (2_000, 7_000),  # 1 (overlaps 0)
            (6_000, 8_000),  # 2 (starts within 2_000 ms embargo after 0 ends at 5_000)
            (7_001, 9_000),  # 3 (outside 2_000 ms embargo after 0)
        ]
        with self.assertRaises(AssertionError):
            verify_split_isolation(intervals, [1], [0], embargo_ms=0)
        with self.assertRaises(AssertionError):
            verify_split_isolation(intervals, [2], [0], embargo_ms=2_000)
        # Sample 3 starts at 7_001 > 5_000 + 2_000, so it passes cleanly.
        verify_split_isolation(intervals, [3], [0], embargo_ms=2_000)

    def test_invalid_inputs_raise_value_error(self) -> None:
        with self.assertRaises(ValueError):
            PurgedKFold(n_splits=1)
        with self.assertRaises(ValueError):
            PurgedKFold(n_splits=3, embargo_ms=-1)
        with self.assertRaises(ValueError):
            CombinatorialPurgedCV(n_groups=4, n_test_groups=4)
        with self.assertRaises(ValueError):
            list(PurgedKFold(n_splits=2).split([(100, 50), (200, 300)]))


if __name__ == "__main__":
    unittest.main()
