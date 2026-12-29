"""Anonymous local examples. No signing key or signed fixture is retained."""

from __future__ import annotations

import hashlib
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest.mock import patch

if __package__:
    from . import pair_basis_storage_check as check
else:
    import pair_basis_storage_check as check

NOW = check.custody.OPEN - 86_400_000
BUDGET = check.SCREEN + 1_000_000


def sha(data):
    return hashlib.sha256(data).hexdigest()


def duplicate(path: Path, data: bytes):
    with open(path, "xb", opener=lambda p, f: os.open(p, f, 0o600)) as out:
        out.write(data)
        out.flush()
        os.fsync(out.fileno())


class Local(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name).resolve()
        self.control = self.base / "control"
        self.pin = check.challenge(self.control, NOW)["challenge_digest"]
        self.paths = (self.base / "first", self.base / "second")
        for location in self.paths:
            location.mkdir(mode=0o700)
            for name in ("probe.bin", "restored.bin"):
                duplicate(location / name, (self.control / "probe.bin").read_bytes())

    def read(self):
        return check.measure(self.control, self.pin, *self.paths, NOW)

    def test_same_volume_capacity_is_not_added(self):
        report = check.inspect(*self.paths)
        self.assertTrue(report["same_filesystem"])
        self.assertIsNone(report["independently_allocated_bytes"])
        self.assertFalse(report["ready_for_opening"])
        self.assertEqual(report["weekend_scale_per_copy"], 228287077339)

    def test_all_bytes_match_but_no_independence(self):
        report = self.read()
        self.assertEqual(report["probe_matches"], [True] * 4)
        self.assertTrue(report["same_filesystem"])
        self.assertEqual(report["challenge_bytes_read"], 4 * check.CHALLENGE_BYTES)
        self.assertIsNone(report["independent_storage_verified"])

    def test_recovery_corruption(self):
        path = self.paths[1] / "restored.bin"
        with path.open("r+b") as f:
            b = f.read(1)[0]
            f.seek(0)
            f.write(bytes([b ^ 1]))
        self.assertEqual(self.read()["probe_matches"], [True, True, True, False])

    def test_truncated_copy(self):
        (self.paths[0] / "probe.bin").write_bytes(b"missing")
        with self.assertRaises(ValueError):
            self.read()

    def test_symlinked_parent(self):
        alias = self.base / "alias"
        alias.symlink_to(self.paths[0])
        with self.assertRaises(OSError):
            check.measure(self.control, self.pin, alias, self.paths[1], NOW)

    def test_linked_file(self):
        path = self.paths[0] / "restored.bin"
        path.unlink()
        path.hardlink_to(self.paths[0] / "probe.bin")
        with self.assertRaises(ValueError):
            self.read()

    def test_swapped_request(self):
        with self.assertRaises(ValueError):
            check.measure(self.control, "1" * 64, *self.paths, NOW)

    def test_request_after_open(self):
        with self.assertRaises(ValueError):
            check.challenge(self.base / "late", check.custody.OPEN)

    def test_wrong_clock(self):
        with self.assertRaises(ValueError):
            check.measure(self.control, self.pin, *self.paths, NOW - 1)

    def test_control_file_truncated(self):
        (self.control / "probe.bin").write_bytes(b"")
        with self.assertRaises(ValueError):
            self.read()

    def test_stderr_redacted(self):
        f = subprocess.run(
            [sys.executable, "-IBS", check.__file__, "inspect", self.base / "missing-id", self.base],
            check=False,
            capture_output=True,
        )
        self.assertNotEqual(f.returncode, 0)
        self.assertNotIn(b"missing-id", f.stderr + f.stdout)
        self.assertEqual(f.stderr.strip(), b"invalid_or_incomplete_storage_evidence")


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional external signature library")
class Signed(unittest.TestCase):
    def setUp(self):
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
            Ed25519PrivateKey,
        )

        self.fixture = Local("test_same_volume_capacity_is_not_added")
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.keys = {key: Ed25519PrivateKey.generate() for key in ("authority", "reviewer", "receiver")}
        self.anchor = self.keys["authority"].public_key().public_bytes_raw()
        self.proofs: dict = {
            name: dict(
                kind=name, observed_ms=NOW, challenge_digest=self.fixture.pin, audit_commitment=sha(name.encode())
            )
            for name in check.PROOFS
        }
        self.proofs["isolation_evidence"].update(
            builder_read_denied=True, builder_write_denied=True, independent_access_review=True
        )
        reserve: dict[str, Any] = self.proofs["retention_evidence"]
        reserve.update(planned_bytes_per_copy=check.SCREEN, reserve_bytes_per_copy=BUDGET - check.SCREEN)
        for site in check.LOCATIONS:
            reserve[site] = dict(
                capacity_alarm=True,
                versioned=True,
                reserved_bytes=BUDGET,
                retain_until_ms=check.custody.CUTOFF + check.custody.DAY,
                **{s: sha((s + site).encode()) for s in (*check.COMMITMENTS, "restore_audit")},
            )

    def issue(self, **overrides):
        role = {k: v.public_key().public_bytes_raw().hex() for k, v in self.keys.items() if k != "authority"}
        links = {}
        for key, value in self.proofs.items():
            check.chain.store(self.fixture.control / (key + ".json"), value)
            links[key] = sha(check.chain.encode(value))
        statement = dict(request=check.custody.request(check.custody.tooling()), issued_ms=NOW, **role, **links)
        statement.update(overrides)
        signed = {k: v.sign(check.chain.encode(statement)).hex() for k, v in self.keys.items()}
        check.chain.store(self.fixture.control / "assignment.json", dict(statement=statement, signatures=signed))

    def verify(self, *, mock_other=True, pin=None, free=BUDGET, anchor=None):
        args = (
            self.fixture.control,
            self.fixture.pin,
            *self.fixture.paths,
            anchor or self.anchor,
            pin or sha(self.anchor),
            NOW,
        )
        if not mock_other:
            return check.verify(*args)
        # Only unit-test policy branches not exercisable on one local device.
        fake = dict(self.fixture.read(), same_filesystem=False, available_bytes=[BUDGET, free])
        with patch.object(check, "_copies", return_value=fake):
            return check.verify(*args)

    def test_readback_and_signatures_are_not_a_launch_gate(self):
        self.issue()
        result = self.verify()
        self.assertTrue(result["copy_and_restore_readback"])
        self.assertTrue(result["assignment_signatures_checked"])
        self.assertFalse(result["ready_for_opening"])
        self.assertIsNone(result["independent_storage_verified"])

    def test_real_same_mount_rejected_even_with_signatures(self):
        self.issue()
        with self.assertRaisesRegex(ValueError, "shared_or_corrupt"):
            self.verify(mock_other=False)

    def test_wrong_authority_pin(self):
        self.issue()
        with self.assertRaises(ValueError):
            self.verify(pin="f" * 64)

    def test_wrong_authority_pubkey(self):
        from cryptography.exceptions import InvalidSignature  # type: ignore[import-not-found]
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
            Ed25519PrivateKey,
        )

        self.issue()
        rogue = Ed25519PrivateKey.generate().public_key().public_bytes_raw()
        with self.assertRaises(InvalidSignature):
            self.verify(pin=sha(rogue), anchor=rogue)

    def test_self_attestation(self):
        self.issue(receiver=self.anchor.hex())
        with self.assertRaises(ValueError):
            self.verify()

    def test_signed_hash_not_matching_actual_evidence(self):
        self.issue()
        path = self.fixture.control / "source_review.json"
        path.write_bytes(check.chain.encode({}))
        with self.assertRaisesRegex(ValueError, "unbound_evidence"):
            self.verify()

    def test_unverified_isolation(self):
        self.proofs["isolation_evidence"]["builder_read_denied"] = None
        self.issue()
        with self.assertRaises(ValueError):
            self.verify()

    def test_future_observation(self):
        self.proofs["isolation_evidence"]["observed_ms"] = NOW + 1
        self.issue()
        with self.assertRaises(ValueError):
            self.verify()

    def test_capacity_too_small(self):
        self.issue()
        with self.assertRaisesRegex(ValueError, "insufficient_storage"):
            self.verify(free=BUDGET - 1)

    def test_insufficient_quota(self):
        self.proofs["retention_evidence"]["replica"]["reserved_bytes"] = BUDGET - 1
        self.issue()
        with self.assertRaisesRegex(ValueError, "insufficient_storage"):
            self.verify()

    def test_shared_administrator(self):
        retention = self.proofs["retention_evidence"]
        retention["replica"]["administrator"] = retention["original"]["administrator"]
        self.issue()
        with self.assertRaisesRegex(ValueError, "shared_domain_or_audit"):
            self.verify()

    def test_no_recovery_history(self):
        self.proofs["retention_evidence"]["original"]["versioned"] = False
        self.issue()
        with self.assertRaises(ValueError):
            self.verify()

    def test_retention_ends_before_review(self):
        self.proofs["retention_evidence"]["replica"]["retain_until_ms"] = check.custody.CUTOFF
        self.issue()
        with self.assertRaises(ValueError):
            self.verify()

    def test_bad_challenge_response(self):
        self.proofs["clock_evidence"]["challenge_digest"] = "3" * 64
        self.issue()
        with self.assertRaises(ValueError):
            self.verify()


if __name__ == "__main__":
    unittest.main()
