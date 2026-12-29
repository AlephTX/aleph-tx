"""Synthetic configuration, journals, and per-process boundary checks."""

import json
import struct
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from urllib.request import Request

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "deploy/oasis"))

import monitor
import pair_basis_e4_watch as watch
import perp_rolling_runner as supervisor
from test_pair_basis_e4_journal import sample


def _toml(config):
    out = ['portfolio_id = "synthetic"', "[base.primary]", 'venue = "arcus"', "[base.hedge]", 'venue = "trade_xyz"']
    for pair in config["pairs"]:
        out.append("[[pairs]]")
        out.extend(f"{k}={json.dumps(v)}" for k, v in pair.items())
    return "\n".join(out) + "\n"


class WatchTests(unittest.TestCase):
    def _fixture(self, root, mode):
        config, slots = sample()
        portfolio = root / "config.toml"
        portfolio.write_text(_toml(config))
        held = set()
        for name, rows in slots:
            p = root / (name + ".journal.jsonl")
            p.write_text(json.dumps(rows[0]) + "\n")
            held.add((p.stat().st_dev, p.stat().st_ino))
        if mode == "fd":
            held.pop()
        with patch.object(watch, "_held", return_value=held):
            witness = watch.JournalWatch(root, portfolio, 123)
        for i, (name, rows) in enumerate(slots):
            p = root / (name + ".journal.jsonl")
            if not i:
                if mode == "rotate":
                    p.rename(root / "old")
                    p.write_text(json.dumps(rows[0]) + "\n")
                elif mode == "header":
                    p.write_text(json.dumps(dict(rows[0], journal_ns=2000000)) + "\n")
                elif mode == "epoch":
                    rows.insert(1, rows[0])
                elif mode == "prefix":
                    rows = rows[:1]
                elif mode == "config":
                    portfolio.write_text(_toml(config) + "\n")
            with p.open("a") as handle:
                for row in rows[1:]:
                    handle.write(json.dumps(row) + "\n")
        return witness.finish("e" * 64, "4" * 64, time.monotonic_ns())

    def test_immutable_prefix_live_owner_and_config(self):
        with tempfile.TemporaryDirectory() as d:
            proof = self._fixture(Path(d).resolve(), "ok")
        self.assertEqual(proof["runner_epoch_digest"], "4" * 64)
        self.assertEqual(proof["clean_slots"], 38)
        self.assertEqual(proof["venue_buckets"][15], dict(primary="arcus", hedge="hl"))
        self.assertNotIn("anon_", json.dumps(proof))
        for mode in ["rotate", "header", "epoch", "prefix", "config", "fd"]:
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as d, self.assertRaises(ValueError):
                self._fixture(Path(d).resolve(), mode)

    def test_python_boundaries_have_separate_sequences_and_fail_closed(self):
        with patch.object(monitor.socket, "socket") as maker:
            handler = monitor.EgressHandler("/synthetic/meter")
            send = maker.return_value.sendto
            send.side_effect = [OSError(), 25, 37]
            for _ in range(2):
                handler.https_request(Request("https://api.arcus.xyz/v1/positions"))
            handler.publish_boundary("/synthetic/b")
            raw, target = send.call_args.args
            self.assertEqual(target, "/synthetic/b")
            magic, phase, ns, seq, fail, pending = struct.unpack("!4sBQQQQ", raw)
            self.assertEqual((magic, phase, seq, fail, pending), (b"AE45", 1, 2, 1, 0))
            self.assertGreater(ns, 0)
            with patch.object(monitor.threading, "Thread") as thread:
                handler.start_boundaries("/synthetic/meter")
                handler.start_boundaries("relative")
                thread.assert_not_called()
        sender = Mock()
        supervisor._supervisor_boundary(sender, "/synthetic/b")
        raw, target = sender.sendto.call_args.args
        self.assertEqual(struct.unpack("!4sBQQQQ", raw)[3:], (0, 0, 0))


if __name__ == "__main__":
    unittest.main()
