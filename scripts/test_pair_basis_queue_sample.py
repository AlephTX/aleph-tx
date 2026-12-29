"""Synthetic allowlisted journal inputs. No broker, credentials or market data."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pair_basis_queue_sample import sample
from test_pair_basis_queue_calibration import END, SPLIT, T0, _journal


class SampleTests(unittest.TestCase):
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
            self.assertNotIn("synthetic_", json.dumps(result))
            self.assertFalse(result["live_authorized"] or result["baseline"]["queue_fitted"])
            p, q = (root / (s + ".journal.jsonl") for s in slots[:2])
            p.write_bytes(q.read_bytes())
            with self.assertRaises(ValueError):
                sample(root, cfg, T0, SPLIT, END)
            p.unlink()
            p.symlink_to(q)
            with self.assertRaises(ValueError):
                sample(root, cfg, T0, SPLIT, END)


if __name__ == "__main__":
    unittest.main()
