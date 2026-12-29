"""Synthetic queue snapshots only. No accounts or sockets."""

import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_public_alignment as m
from test_pair_basis_public_observation import MARKET, sample, stream


def make_book(source=1090, wide=False, qty="2"):
    rows = sample()
    book = rows[-1][-1]
    book["source_ms"] = source
    book["bids"][0][1] = qty
    if wide:
        book["bids"].append(["98", "1", 1])
    state = m.depth.QueueState()
    for event in stream(*rows):
        state.push(event)
    return state


class AlignmentTest(unittest.TestCase):
    def test_old_depth_never_backfills_fresh_top(self):
        r = m.arrival(make_book(1092), make_book(wide=True), MARKET, "buy", "98", 1200)
        self.assertIsNone(r["visible_ahead"])
        self.assertIsNone(r["actual_priority"])
        self.assertEqual(r["reason"], "unknown_queue")

    def test_equal_consistent_source_uses_whole_deep_snapshot(self):
        r = m.arrival(make_book(), make_book(wide=True), MARKET, "buy", "98", 1200)
        self.assertEqual((r["visible_ahead"], r["zero_ahead"], r["source"]), ("1", "0", "regular"))

    def test_same_source_conflict_unknown_for_both(self):
        r = m.arrival(make_book(), make_book(qty="1"), MARKET, "buy", "99", 1200)
        self.assertIsNone(r["visible_ahead"])
        self.assertIsNone(r["zero_ahead"])
        self.assertEqual(r["reason"], "conflicting_snapshot")

    def test_reject_cross_stale_or_already_read_future(self):
        first, second = make_book(), make_book()
        for side, px in [("sell", "99"), ("buy", "100")]:
            self.assertEqual(m.arrival(first, second, MARKET, side, px, 1200)["reason"], "post_cross")
        self.assertEqual(m.arrival(first, second, MARKET, "sell", "100", 1602)["reason"], "no_fresh_depth")
        with self.assertRaises(ValueError):
            m.arrival(first, second, MARKET, "buy", "98", 1100)

    def test_multiplicity_and_both_time_axes(self):
        x = dict(kind="trade", coin=MARKET, source_ms=1050, available_ms=1052, aggressor="buy", px="99", qty="1")
        events = [x, dict(x, px="99.0"), dict(x, source_ms=990), dict(x, available_ms=1200)]
        c, d = m.print_multiset(events, 1000, 1200)
        self.assertEqual(list(c.values()), [2])
        self.assertEqual(d, dict(before_both_subscribed=1, outside_common_end=1))

    def test_gap_blocks_whole_interval(self):
        summary = {
            "fast_queue": {"sha256": "b" * 64},
            "queue": {"sha256": "a" * 64},
            "fx": {"events_sha256": "c" * 64},
            "overlap": {"start_ms": 1000, "end_ms": 1500, "counts": {"polls": 5}},
        }
        with (
            patch.object(m.observation, "verify", return_value=summary),
            patch.object(m.depth, "read_events", return_value=[{"kind": "gap"}]),
        ):
            r = m.audit(Path("simulated"))
            self.assertEqual(r["reason"], "disconnected")
            self.assertIsNone(r["multiset_match"])
            self.assertIsNone(r["complete_prints"])
