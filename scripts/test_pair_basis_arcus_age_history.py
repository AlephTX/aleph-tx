"""Synthetic checks of ex-post attribution. No archive access required."""

from __future__ import annotations

import importlib.util
import random
import struct
import sys
import unittest
from pathlib import Path
from typing import Any

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

diag: Any = None
if importlib.util.find_spec("numpy"):
    if __package__:
        from . import pair_basis_arcus_age_history as diag
    else:
        import pair_basis_arcus_age_history as diag


def row(at, src=900, rx=1000, seq=1, valid=1, bid=99):
    v = [0] * 28
    v[0], v[1], v[24], v[25], v[26] = at, src, rx, seq, valid
    v[2:6] = [bid, 1, 101, 2]
    return struct.pack("<28d", *v)


@unittest.skipUnless(importlib.util.find_spec("numpy"), "requires optional NumPy")
class AgeTests(unittest.TestCase):
    def at(self, payload, *cuts, stop=5000):
        return diag.states_at(diag.distinct_states(payload), diag.np.asarray(cuts), stop)

    def test_l2_only_does_not_refresh(self):
        payload = row(1001) + row(1150) + row(1340) + row(1410, 1400, 1401, 2)
        self.assertEqual(diag.distinct_states(payload)[:, 0].tolist(), [1001, 1410])
        c, late, age = self.at(payload, 1250, 1251, 1400)
        self.assertEqual(c.tolist(), [0, diag.SPACING, diag.SPACING])
        self.assertEqual(late.tolist(), [False, True, False])
        self.assertEqual(age.tolist(), [250, 251, 400])

    def test_conflicting_repeat_rejected(self):
        with self.assertRaises(ValueError):
            diag.distinct_states(row(1000) + row(1100, bid=98))

    def test_seq_makes_distinct(self):
        events = diag.distinct_states(row(1000) + row(1000, seq=2))
        self.assertEqual(len(events), 2)
        self.assertEqual(diag.event_metrics(events, 999, 1001)[1]["source_interval"][0], 1)

    def test_offset_growth(self):
        payload = row(1000) + row(1402, 1200, 1400, 2)
        self.assertEqual(
            self.at(payload, 1299, 1300, 1400, 1402)[0].tolist(), [diag.SPACING, diag.GROWTH, diag.HIDDEN, 0]
        )

    def test_received_but_hidden(self):
        payload = row(1000) + row(1401, 1300, 1300, 2)
        self.assertEqual(self.at(payload, 1300, 1400, 1401)[0].tolist(), [diag.HIDDEN, diag.HIDDEN, 0])

    def test_stop_is_right_open(self):
        payload = row(1000) + row(1402, 1200, 1200, 2)
        self.assertEqual(self.at(payload, 1350, stop=1402)[0].tolist(), [diag.UNRESOLVED])

    def test_invalid_and_absent(self):
        payload = row(1000) + row(1401, valid=-1) + row(1450, 1200, 1410, 2)
        self.assertEqual(
            self.at(payload, 999, 1350, 1401, 1450)[0].tolist(), [diag.INVALID, diag.UNRESOLVED, diag.INVALID, 0]
        )
        self.assertEqual(self.at(b"", 1000)[0].tolist(), [diag.INVALID])

    def test_causal_boundaries(self):
        payload = row(2000, 750, 2000) + row(2300, 2301, 2300, 2)
        self.assertEqual(
            self.at(payload, 2000, 2001, 2251, 2300)[0].tolist(), [0, diag.SOURCE_STALE, diag.UNRESOLVED, diag.CLOCK]
        )

    def test_regression_unresolved(self):
        for later in (row(1500, 899, 1400, 2), row(1500, 920, 999, 2)):
            self.assertEqual(self.at(row(1000) + later, 1300)[0].tolist(), [diag.UNRESOLVED])

    def test_order_statistics(self):
        values = diag.np.arange(1, 1001)
        q = diag.stats(diag.histogram(values))
        self.assertEqual((q["p50"], q["p95"], q["p99"], q["p999"], q["gt250"]), (500, 950, 990, 999, 750))
        self.assertEqual(diag.stats(diag.histogram(values[:0])), {"n": 0})

    def test_no_gap_across_boundary(self):
        events = diag.distinct_states(row(1000) + row(1300, 1250, 1300, 2) + row(1400, 1300, 1400, 3))
        self.assertEqual(diag.event_metrics(events, 1300, 1400)[1]["source_interval"], {})
        self.assertEqual(diag.event_metrics(events, 1300, 1500)[1]["source_interval"], {50: 1})

    def test_mixed_episodes(self):
        causes = diag.np.zeros((10, 5), dtype=diag.np.uint8)
        causes[0, :3] = diag.SPACING
        causes[1, 1:3] = diag.GROWTH
        causes[-1, -1] = diag.INVALID
        xyz = diag.np.array([True, True, False, True, True])
        stats = diag.ten(causes, causes == diag.SPACING, xyz)
        self.assertEqual((stats["arcus_only"], stats["both_miss"], stats["both_fresh"]), (3, 1, 1))
        self.assertEqual(stats["arcus_only_reasons"]["mixed"], 1)
        self.assertEqual(stats["arcus_only_runs"]["100_200ms"], dict(runs=2, polls=3))
        self.assertEqual(
            (stats["arcus_only_any_next_source_after_cut"], stats["arcus_only_all_next_source_after_cut"]), (2, 1)
        )

    def test_episode_ends(self):
        mask = diag.np.array([True] * 10 + [False] * 2 + [True] * 100)
        spans = diag.span_counts(mask)
        self.assertEqual(spans["1s_to_lt10s"], dict(runs=1, polls=10))
        self.assertEqual(spans["ge10s"], dict(runs=1, polls=100))

    def test_reject_other_day_before_any_read(self):
        def unexpected(*_):
            self.fail("must not read")

        with self.assertRaises(ValueError):
            diag.day_stats(unexpected, "20261212", None, None, None, None, None)

    def test_qualifying_starts_not_ends(self):
        c = diag.np.zeros((10, 130), dtype=diag.np.uint8)
        c[0, :10] = diag.SPACING
        c[:, 12:20] = diag.GROWTH
        c[0, 50:61] = diag.SPACING
        c[:, 100:] = diag.GROWTH
        e, h = diag.cadence(
            c, c == diag.SPACING, diag.np.ones(130, dtype=bool), diag.np.arange(130) * 100, [9999, 10000, 13000]
        )
        self.assertEqual(h, {5000: 2})
        self.assertEqual(e["counts"]["runs"], 3)
        self.assertEqual(e["counts"]["polls"], 51)
        self.assertEqual(e["counts"]["near_5s"], 2)
        self.assertEqual(e["counts"]["all_ten_at_once"], 1)
        self.assertEqual(e["longest_episodes_ge3s"][0]["invalidation_ms"], [10000])

    def test_no_qualifying_starts(self):
        c = diag.np.zeros((10, 30), dtype=diag.np.uint8)
        c[:, 7:16] = diag.SPACING
        x, h = diag.cadence(c, c == diag.SPACING, diag.np.ones(30, dtype=bool), diag.np.arange(30) * 100, [])
        self.assertEqual(h, {})
        self.assertEqual(x["counts"]["runs"], 0)

    def test_random_scalar_confirmation(self):
        rng = random.Random(193)
        stop = 28000
        for _ in range(40):
            rows = []
            at = 5000
            for i in range(60):
                at += rng.randint(0, 700)
                rx = at - rng.randint(0, 130)
                src = rx - rng.randint(-15, 1300)
                rows.append((at, src, rx, i + 1, rng.choice([1, 1, 1, 1, 1, -1])))
            cuts = range(4900, stop, 100)
            payload = b"".join(row(*x) for x in rows)
            c, late, _ = self.at(payload, *cuts, stop=stop)
            self.assertEqual((c == 0).tolist(), diag.old.book(payload, diag.np.asarray(cuts), 0)[0].tolist())
            for k, t in enumerate(cuts):
                i = sum(at <= t for at, *_ in rows) - 1
                if i < 0 or rows[i][4] < 0 or rows[i][1] > rows[i][2] or t - rows[i][2] <= diag.AGE:
                    continue
                _, s, r, _, _ = rows[i]
                if i + 1 == len(rows) or rows[i + 1][0] >= stop:
                    self.assertEqual(c[k], diag.UNRESOLVED)
                    continue
                _, u, v, _, valid = rows[i + 1]
                if valid < 0 or u > v or u < s or v < r:
                    self.assertEqual(c[k], diag.UNRESOLVED)
                    continue
                self.assertEqual(late[k], u > t)
                if v <= t:
                    self.assertEqual(c[k], diag.HIDDEN)
                elif (v - u) - (r - s) >= v - t:
                    self.assertEqual(c[k], diag.GROWTH)
                else:
                    self.assertEqual(c[k], diag.SPACING)


if __name__ == "__main__":
    unittest.main()
