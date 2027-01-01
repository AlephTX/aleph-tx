"""Synthetic allowlisted journal inputs. No broker, credentials or market data."""

import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_queue_calibration as qc
import pair_basis_queue_sample as reader
from pair_basis_queue_sample import sample
from test_pair_basis_queue_calibration import END, SPLIT, T0, _attempt, _header, _journal


def _slots(outcomes):
    result = []
    for i, (train, test) in enumerate(outcomes):
        rows = [dict(_header(), symbol=f"synthetic_{i}")]
        for start, values in ((T0, train), (SPLIT, test)):
            for n, size in enumerate(values):
                rows += _attempt(len(rows), start + 100 * n, size)
        result.append(rows)
    return result


def _sensitivity(groups):
    return qc.audit_slot_sensitivity(groups, start_ms=T0, split_ms=SPLIT, end_ms=END, expected_files=len(groups))


class SampleTests(unittest.TestCase):
    def test_slot_ranges_match_full_replays_and_ignore_enumeration_order(self):
        groups = _slots([([0, 0], [1]), ([2], [0, 0]), ([1, 0], [0, 1]), ([], [])])
        audit, base, sensitivity = _sensitivity(groups)
        self.assertEqual(base, qc.journal_baseline(audit))
        assert sensitivity is not None
        self.assertTrue(sensitivity["error_sign_can_flip"])
        self.assertEqual(_sensitivity(groups[::-1])[2], sensitivity)
        self.assertNotIn("synthetic_", json.dumps(sensitivity))
        scores = []
        for i in range(len(groups)):
            replay = qc.audit_journals(
                groups[:i] + groups[i + 1 :], start_ms=T0, split_ms=SPLIT, end_ms=END, expected_files=len(groups) - 1
            )
            scores.append(qc.journal_baseline(replay)["validation"])
        for metric, bounds in sensitivity["ranges"].items():
            values = [s[metric] for s in scores if s is not None]
            self.assertEqual(bounds, [min(values), max(values)])

    def test_no_range_on_conflict_missing_slot_or_undefined_fold(self):
        for outcomes in [([0], []), ([], [0])]:
            _, base, result = _sensitivity(_slots([([1], [0]), outcomes]))
            self.assertFalse(base["gaps"])
            self.assertIsNone(result)
        groups = _slots([([2], [1]), ([2], [0]), ([None], [0])])
        self.assertIsNone(_sensitivity(groups)[2])
        groups[-1] = groups[0]
        self.assertIsNone(_sensitivity(groups)[2])

    def test_config_order_slot_identity_and_redaction(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d).resolve()
            cfg = root / "portfolio.toml"
            slots = [f"synthetic_{i}" for i in range(38)]
            cfg.write_text("".join(f'[[pairs]]\npair_id="{s}"\n' for s in slots))
            for name in slots:
                rows = _journal()
                rows[0]["symbol"] = name
                (root / (name + ".journal.jsonl")).write_text("".join(json.dumps(r) + "\n" for r in rows))
            result = sample(root, cfg, T0, SPLIT, END)
            self.assertEqual(result["baseline"]["status"], "CONDITIONAL_BASELINE_ONLY")
            self.assertEqual(result["baseline"]["phases"]["calibration"]["n"], 38 * 3)
            inventory = result["maker_evidence"]["holdout"]
            self.assertEqual(inventory["attempts"], 38 * 3)
            self.assertEqual(inventory["remaining_orders_needing_proof"]["native_rejection"], 38)
            self.assertEqual(inventory["remaining_orders_needing_proof"]["entry_depth_and_prints"], 38 * 2)
            self.assertEqual(result["leave_one_slot_out"]["slots"], 38)
            self.assertFalse(result["leave_one_slot_out"]["error_sign_can_flip"])
            self.assertNotIn("synthetic_", json.dumps(result))
            self.assertFalse(result["live_authorized"] or result["baseline"]["queue_fitted"])
            p, q = (root / (s + ".journal.jsonl") for s in slots[:2])
            read = reader._snapshot
            seen = set()

            def changed(path, limit):
                key, data = read(path, limit)
                if path == p and path in seen:
                    data = data.replace(b"synthetic_0", b"synthetic_1")
                seen.add(path)
                return key, data

            with patch.object(reader, "_snapshot", changed), self.assertRaises(ValueError):
                sample(root, cfg, T0, SPLIT, END)
            p.write_bytes(q.read_bytes())
            with self.assertRaises(ValueError):
                sample(root, cfg, T0, SPLIT, END)
            p.unlink()
            p.symlink_to(q)
            with self.assertRaises(ValueError):
                sample(root, cfg, T0, SPLIT, END)


if __name__ == "__main__":
    unittest.main()
