"""Offline negative controls for synchronized public observations."""

import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_public_observation as obs

MS = 1_000_000
MARKET = obs.depth.COINS[0]


def stream(*events):
    for index, (at, kind, fields) in enumerate(events, start=1):
        ns = at * MS
        yield dict(
            seq=index,
            receipt_ns=ns,
            monotonic_ns=ns - 500 * MS,
            available_ns=ns,
            available_mono_ns=ns - 500 * MS,
            available_ms=at,
            kind=kind,
            **fields,
        )


def sample():
    return [
        (1000, "start", {}),
        (1010, "connected", {}),
        (1020, "ack", dict(channel="l2Book", coin=MARKET)),
        (1020, "ack", dict(channel="trades", coin=MARKET)),
        (1101, "book", dict(coin=MARKET, source_ms=1090, bids=[["99", "2", 2]], asks=[["100", "1", 3]])),
    ]


class PublicObservationTest(unittest.TestCase):
    def setUp(self):
        self.good = dict(available_ms=1100, status="ok", valid_until_ms=1300, observed_ms=1020)

    def test_only_contemporaneous_inputs(self):
        result = obs.sample_grid([self.good], stream(*sample()), 1000, 1800)
        stats = result["by_coin"][MARKET]
        self.assertEqual(result["counts"]["polls"], 8)
        self.assertEqual(stats["joint"], 2)
        self.assertEqual(stats["fresh"], 5)
        self.assertEqual(stats["stale_receipt"], 1)
        self.assertEqual(stats["joint_at_least_five_each_side"], 0)
        self.assertEqual(result["counts"]["all_books_and_fx"], 0)

    def test_gap_invalidates_both_sides_immediately(self):
        gap = dict(available_ms=1200, status="missing")
        events = [*sample(), (1300, "gap", {"reason": "idle"})]
        r = obs.sample_grid([self.good, gap], stream(*events), 1000, 1500)
        self.assertEqual(r["counts"]["valid_fx"], 1)
        self.assertEqual(r["by_coin"][MARKET]["joint"], 0)
        self.assertEqual(r["by_coin"][MARKET]["fresh"], 1)

    def test_source_or_clock_regression(self):
        with self.assertRaises(ValueError):
            obs.sample_grid([dict(self.good, observed_ms=1101)], stream(*sample()), 1000, 1400)
        with self.assertRaises(ValueError):
            obs.sample_grid([self.good, self.good], stream(*sample()), 1000, 1400)
        with self.assertRaises(ValueError):
            obs.sample_grid([], stream(*sample(), (1099, "end", {})), 1000, 1400)

    def test_outside_overlap_still_checks_trailing_events(self):
        def truncated():
            yield {"available_ms": 9999}
            raise ValueError("unclosed")

        with self.assertRaisesRegex(ValueError, "unclosed"):
            obs.sample_grid([], truncated(), 1000, 1400)

    def test_intersection_requires_both_snapshots(self):
        a = dict(start_ms=100, end_ms=190)
        b = dict(start_ms=120, end_ms=200)
        before = dict(observations_through_ms=99)
        self.assertEqual(obs.envelope(before, 201 * MS, a, b), (120, 190))
        for early, late, q in [(100, 201, b), (99, 200, b), (99, 501, dict(start_ms=190, end_ms=400))]:
            with self.assertRaises(ValueError):
                obs.envelope(dict(observations_through_ms=early), late * MS, a, q)

    def test_existing_evidence_never_overwritten(self):
        with tempfile.TemporaryDirectory() as d, patch.object(obs.fees, "capture") as fee:
            with self.assertRaises(FileExistsError):
                obs.capture(Path(d), 60)
            fee.assert_not_called()

    def test_hash_and_edited_summary_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            (p / "joint.json").write_text('{"scorable":true}\n')
            with patch.object(obs, "analyze", return_value=dict(scorable=False)), self.assertRaises(ValueError):
                obs.verify(p)
            with self.assertRaises(ValueError):
                obs.verify_hash(p / "joint.json", "a" * 64)


if __name__ == "__main__":
    unittest.main()
