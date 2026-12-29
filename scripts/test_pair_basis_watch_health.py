"""Use only disposable sample files."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import pair_basis_watch_health as health
from test_pair_basis_watch_stream import row


class HealthTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "sample"

    def sample(self, **changes):
        self.path.write_text(json.dumps(row(sample_index=1, **changes)))
        return health.status(self.path, 200)

    def test_stale_future_and_failed_transport_never_look_current(self):
        for at in (145, 202):
            self.assertEqual(self.sample(at=at)["state"], "unknown")
        self.assertEqual(self.sample(at=201)["state"], "observed")
        self.assertIn("iap_gap", self.sample(at=199, state="unknown", reasons=["iap_gap"])["reasons"])

    def test_cache_can_expire_while_heartbeat_remains_recent(self):
        self.assertIn("cache_age_unverified", self.sample(at=181, oldest_s=42)["reasons"])
        self.assertEqual(self.sample(at=181, oldest_s=41)["state"], "observed")

    def test_local_reconnect_retains_alert_even_after_partial_failure(self):
        out = self.sample(at=190, state="attention", fresh=0, oldest_s=None, alert_count=1,
                          critical=1, reasons=["observer_reconnected", "critical", "monitor_unavailable"])
        self.assertEqual(out["critical"], 1)
        self.assertIn("incomplete_sources", out["reasons"])
        self.assertIn("observer_reconnected", out["reasons"])
        self.assertFalse(out["live_authorized"] or out["orders_verified"])

    def test_corrupt_missing_or_private_data_do_not_escape(self):
        self.assertEqual(health.status(self.path, 200)["state"], "unknown")
        self.path.write_bytes(b'{')
        self.assertEqual(health.status(self.path, 200)["state"], "unknown")
        out = self.sample(at=193, message="private field")
        self.assertEqual(out["state"], "unknown")
        self.assertNotIn("private field", json.dumps(out))


if __name__ == "__main__":
    unittest.main()
