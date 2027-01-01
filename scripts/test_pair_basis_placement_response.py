"""Synthetic private collector, independently scoped rate-limit receipts."""

import importlib.util
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_pair_basis_stop_terminal import Synthetic, _write, encode, terminal, timed_bundle


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional external signature library")
class PlacementResponseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.seed = timed_bundle()["records"]["normal"]

    def evidence(self, *, receipt=False) -> tuple[Synthetic, dict]:
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
            Ed25519PrivateKey,
        )

        for _ in range(4):
            tmp = tempfile.TemporaryDirectory()
            self.addCleanup(tmp.cleanup)
            root = Path(tmp.name).resolve()
            if not re.search(r"(?i)w4[1-3]|sealed|holdout", str(root)):
                break
        else:
            self.fail("unsuitable synthetic directory")
        s = Synthetic(root, self.seed, receipt=receipt)
        parent = terminal._cut(s.record).parent
        s.ctx["schema"] = terminal.PLACEMENT_SCHEMA
        s.keys["response"] = Ed25519PrivateKey.generate()
        s.ctx["collectors"]["response"] = s.keys["response"].public_key().public_bytes_raw().hex()
        for role in ("orders", "fills"):
            s.streams[role].update(events=[], count=0)
        body = dict(clientId=s.dispatch["client_id"], error="rate limited", reason="ip", retryAfterMs=1001)
        raw = dict(
            parent_seq=parent.seq,
            attempt_ns=s.at,
            headers_ns=parent.observed_ns,
            status=429,
            retry_after_s=2,
            body=body,
        )
        response = dict(seq=9, observed_ns=parent.observed_ns + 1, scope="a" * 64, raw=raw)
        s.streams["response"] = dict(s.streams["dispatch"], events=[response])
        return s, response

    def reject(self, s):
        s.save()
        with self.assertRaises(terminal.residual.ERRORS):
            s.check()

    def test_placement_reason_never_certifies_order_or_unlocks_other_primaries(self):
        for reason in ("ip", "account_empty", "account_partial"):
            s, r = self.evidence()
            r["raw"]["body"]["reason"] = reason
            s.save()
            result = s.check()
            self.assertEqual(result["placement_limit"], reason)
            self.assertEqual(result["other_arcus_slots_blocked"], 22)
            self.assertNotIn("private_terminal", result)
            self.assertNotIn(s.dispatch["client_id"], json.dumps(result))
            self.assertTrue(result["retry_hint_consistent"])
            capacity = result["retry_capacity"]
            self.assertFalse(capacity["fence_released"] or capacity["retry_authorized"])
            estimate = capacity["same_pool_without_new_credits"]
            if reason == "account_empty":
                self.assertLessEqual(estimate["drip_actions_before_cutoff"], 3)
                self.assertGreaterEqual(estimate["shortfall_if_disputed_primary_closed"], 19)
                self.assertGreaterEqual(estimate["shortfall_if_disputed_primary_open"], 20)
            else:
                self.assertIsNone(estimate)
            self.assertFalse(
                any(
                    result[k]
                    for k in (
                        "live_authorized",
                        "e4_credit",
                        "terminal_verified",
                        "flat_verified",
                        "provenance_verified",
                    )
                )
            )
            args = [
                "review",
                "--archive",
                str(s.archive),
                "--journal-dir",
                str(s.journals),
                "--authority",
                str(s.authority),
                "--portfolio",
                str(s.portfolio),
            ]
            with patch.object(sys, "argv", args), patch("builtins.print") as output:
                self.assertEqual(terminal.main(), 1)
                self.assertEqual(json.loads(output.call_args.args[0]), result)

    def test_rounded_wait_does_not_restart_stop_or_certify_headroom(self):
        s, r = self.evidence()
        r["raw"]["body"].update(reason="account_empty", retryAfterMs=29_001)
        r["raw"]["retry_after_s"] = 30
        s.save()
        bound = s.check()["retry_capacity"]
        self.assertFalse(bound["wait_fits_original_window"])
        self.assertEqual(
            bound["same_pool_without_new_credits"],
            dict(drip_actions_before_cutoff=0, shortfall_if_disputed_primary_closed=22,
                 shortfall_if_disputed_primary_open=23),
        )

    def test_drip_uses_original_strict_cutoff_and_independent_receipt(self):
        s, _ = self.evidence()
        cut = terminal._cut(s.record)
        cutoff = cut.start + terminal.timing.WRITE_NS
        for spare, actions in ((-1, 0), (0, 0), (1, 1), (10**10, 1), (10**10 + 1, 2), (2 * 10**10 + 1, 3)):
            result = terminal._retry_capacity(cut, cutoff - spare - 10**9, 1, "account_empty")
            self.assertEqual(result["wait_fits_original_window"], spare > 0)
            estimate = result["same_pool_without_new_credits"]
            self.assertEqual(estimate["drip_actions_before_cutoff"], actions)
            self.assertEqual(estimate["shortfall_if_disputed_primary_closed"], 22 - actions)
            self.assertEqual(estimate["shortfall_if_disputed_primary_open"], 23 - actions)
            self.assertFalse(result["fence_released"] or result["retry_authorized"])

    def test_cannot_bind_receipt_limit_wrong_attempt_scope_or_late_reply(self):
        s, _ = self.evidence(receipt=True)
        self.reject(s)
        for k in (
            "scope",
            "observed_ns",
            "parent_seq",
            "attempt_ns",
            "headers_ns",
            "status",
            "retry_after_s",
            "late",
            "count",
        ):
            with self.subTest(field=k):
                s, r = self.evidence()
                if k == "scope":
                    r[k] = "f" * 64
                elif k == "late":
                    r["observed_ns"] = s.streams["response"]["through_ns"] - 1
                elif k == "observed_ns":
                    r[k] = s.at - 1
                elif k == "count":
                    s.streams["response"]["count"] = 0
                else:
                    r["raw"][k] += 1
                self.reject(s)

    def test_ambiguous_body_and_inconsistent_clocks_are_blocked(self):
        for k, v in (
            ("clientIds", ["unused"]),
            ("clientId", "wrong"),
            ("reason", "unknown"),
            ("error", None),
            ("retryAfterMs", True),
            ("retryAfterMs", 1000),
            ("retryAfterMs", 0),
            ("retryAfterMs", "1001"),
        ):
            s, r = self.evidence()
            r["raw"]["body"][k] = v
            self.reject(s)

    def test_requires_distinct_response_collector_and_no_conflicting_creation_or_fill(self):
        for role in ("orders", "fills"):
            s, _ = self.evidence()
            row = s.order if role == "orders" else s.fills[0]
            s.streams[role].update(count=1, events=[dict(seq=9, observed_ns=s.at + 5000, scope="a" * 64, raw=row)])
            self.reject(s)
        s, _ = self.evidence()
        s.ctx["collectors"]["response"] = s.ctx["collectors"]["dispatch"]
        s.keys["response"] = s.keys["dispatch"]
        self.reject(s)
        s, _ = self.evidence()
        s.save()
        data = json.loads(s.passive.read_bytes())
        data["signatures"]["response"] = data["signatures"]["fills"]
        _write(s.passive, encode(data))
        with self.assertRaises(terminal.residual.ERRORS):
            s.check()


if __name__ == "__main__":
    unittest.main()
