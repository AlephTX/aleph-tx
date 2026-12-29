"""Artificial v3 books for historical coverage diagnostics."""

from __future__ import annotations

import importlib.util
import struct
import unittest
from datetime import UTC, datetime
from typing import Any

rth: Any = None
if importlib.util.find_spec("numpy"):
    if __package__:
        from . import pair_basis_rth_history as rth
    else:
        import pair_basis_rth_history as rth


def record(at=3000, src=3000, rx=3000, code=1, depth_source=None, depth_rx=None, bad_level=False):
    v = [0] * 28
    v[0], v[1], v[24], v[26] = at, src, rx, code
    v[2:6] = [99, 1, 101, 2]
    v[6] = depth_source if depth_source is not None else src
    v[7] = depth_rx if depth_rx is not None else rx
    for j in range(4):
        i = 8 + 4 * j
        v[i : i + 4] = [98 - j, 1, 102 + j, 2]
    if bad_level:
        v[20] = v[16]
    return struct.pack("<28d", *v)


@unittest.skipUnless(importlib.util.find_spec("numpy"), "requires optional NumPy")
class History(unittest.TestCase):
    def book(self, raw, *times, leg=0):
        return rth.book(raw, rth.np.asarray(times), leg)

    def test_reception_inclusive(self):
        self.assertEqual(self.book(record(), 3250, 3251)[0].tolist(), [True, False])
        self.assertEqual(self.book(record(), 3500, 3501, leg=1)[0].tolist(), [True, False])

    def test_source_inclusive(self):
        self.assertEqual(self.book(record(src=1750), 3000, 3001)[0].tolist(), [True, False])
        self.assertEqual(self.book(record(src=1500), 3000, 3001, leg=1)[0].tolist(), [True, False])

    def test_late_availability(self):
        self.assertEqual(self.book(record(at=3005), 3000, 3005)[0].tolist(), [False, True])

    def test_duplicate_time_takes_final_state(self):
        q = record()
        removed = record(code=-1)
        self.assertFalse(self.book(q + removed, 3000)[0][0])
        self.assertTrue(self.book(removed + q, 3000)[0][0])

    def test_disconnected_no_fallback(self):
        raw = record() + record(at=3001, code=-1)
        self.assertEqual(self.book(raw, 3000, 3001, 3100)[0].tolist(), [True, False, False])

    def test_future_source_ineligible(self):
        q = self.book(record(src=3001), 3000, 3100)
        self.assertFalse(q[0].any())
        self.assertEqual(q[3]["bad_clock"], 2)

    def test_clock_and_record_integrity(self):
        for q in [record()[:-1], record(at=3010) + record(), record(rx=3001), record(code=7)]:
            with self.assertRaises(ValueError):
                self.book(q, 3000)

    def test_unsuitable_l2_keeps_top_only(self):
        for r in [
            record(code=2),
            record(code=3),
            record(code=0),
            record(bad_level=True),
            record(depth_source=1600),
            record(depth_rx=2800, depth_source=2800),
        ]:
            top, depth, _, _ = self.book(r, 3100)
            self.assertTrue(top[0])
            self.assertFalse(depth[0])

    def test_aligned_top_and_size_is_not_time_match(self):
        top, depth, same, _ = self.book(record(depth_source=2999), 3000)
        self.assertTrue(top[0] and depth[0])
        self.assertFalse(same[0])

    def test_compression_does_not_change_left_aligned_100ms_polls(self):
        # v3 retains the last state in (k*50-50,k*50] and every invalidation.
        raw = [
            record(at=2980, src=2960, rx=2970),
            record(),
            record(at=3001, code=-1),
            record(at=3010, src=3005, rx=3006),
            record(at=3050, src=3010, rx=3040, code=3),
        ]
        compressed = [raw[i] for i in (1, 2, 4)]
        for idx in (0, 1, 2):
            full = self.book(b"".join(raw), 2900, 3000, 3100)[idx]
            short = self.book(b"".join(compressed), 2900, 3000, 3100)[idx]
            rth.np.testing.assert_array_equal(full, short)
        self.assertFalse(self.book(b"".join(compressed), 3020)[0][0])
        self.assertTrue(self.book(b"".join(raw), 3020)[0][0])

    def test_empty_tape_denominator_and_session_gaps(self):
        empty = self.book(b"", 3000, 3100, 3200)
        full = self.book(record(), 3000, 3100, 3200)
        self.assertEqual(rth.fold([empty[3], full[3]])["touch"], 3)
        gap = rth.coverage(empty[0])
        self.assertEqual(rth.fold([gap, gap])["max_gap_checks"], 3)
        self.assertEqual(rth.fold([gap, gap])["gaps"], 2)
        self.assertEqual(rth.coverage(full[0])["max_gap_checks"], 0)

    def test_trade_ack_inclusive_and_gap(self):
        active, prints = rth.trades(
            b"3000 0 0 1 0\n3070 3040 -1 20 1\n3100 0 0 0 0\n3200 3200 1 20 2\n", rth.np.array([2900, 3000, 3100])
        )
        self.assertEqual(active.tolist(), [False, True, False])
        self.assertEqual(prints, 1)

    def test_rth_bounds_and_half_day(self):
        start, stop = rth.session("20261224")
        self.assertEqual(datetime.fromtimestamp(start / 1000, UTC).hour, 14)
        self.assertEqual(datetime.fromtimestamp(stop / 1000, UTC).hour, 18)
        self.assertEqual((stop - start) // 100, 126000)
        self.assertEqual(sum((rth.session(d)[1] - rth.session(d)[0]) // 100 for d in rth.DAYS), 1530000)
        with self.assertRaises(ValueError):
            rth.session("20270104")


if __name__ == "__main__":
    unittest.main()
