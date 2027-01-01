"""Synthetic same-stop binding for the omitted Arcus primary legs."""

import importlib.util
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_pair_basis_e4_residual import _fixture, _reason
from test_pair_basis_stop_terminal import Synthetic, _write, encode, terminal, timed_bundle


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional signature library")
class OmissionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.seed = timed_bundle()["records"]["normal"]

    def setUp(self):
        for _ in range(8):
            tmp = tempfile.TemporaryDirectory()
            self.addCleanup(tmp.cleanup)
            root = Path(tmp.name).resolve()
            if not re.search(r"(?i)w4[1-3]|sealed|holdout", str(root)):
                break
        else:
            self.fail("unsuitable synthetic directory")
        self.s = Synthetic(root, self.seed)
        self.wall = self.s.ctx["stop_wall_ns"]
        self.slots = _fixture()[1]
        self.slots[15] = self.slots[15][0], self.s.session
        for i, (_, rows) in enumerate(self.slots):
            if i != 15:
                rows[0]["journal_ns"] = self.wall - terminal.MS
                for row in rows[1:-1]:
                    row["journal_ns"] = self.wall
                rows[-1]["journal_ns"] = self.wall + 35_000_000_000

    def save(self):
        hashes = {}
        for name, rows in self.slots:
            filename = name + ".journal.jsonl"
            blob = b"".join(encode(r) for r in rows)
            hashes[filename] = _write(self.s.journals / filename, blob)
        self.s.ctx["journals_sha256"] = terminal.digest(hashes)
        self.s.save()

    def fenced(self) -> dict:
        s = self.s
        parent = terminal._cut(s.record).parent
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (
            Ed25519PrivateKey,  # type: ignore[import-not-found]
        )

        key = Ed25519PrivateKey.generate()
        s.keys["response"] = key
        s.ctx["collectors"]["response"] = key.public_key().public_bytes_raw().hex()
        s.ctx["schema"] = terminal.FENCED_RECEIPT
        raw = dict(
            parent_seq=parent.seq,
            attempt_ns=parent.attempt_ns,
            headers_ns=parent.observed_ns,
            status=429,
            retry_after_s=2,
            body=dict(
                clientId=s.dispatch["client_id"], error="rate limited", reason="account_empty", retryAfterMs=1001
            ),
        )
        reply = dict(seq=9, observed_ns=s.at + 10, scope="a" * 64, raw=raw)
        s.streams["response"] = dict(s.streams["dispatch"], events=[reply])
        end = s.record["timing"]["before_ns"] + terminal.timing.VERIFY_NS
        for name in ("http", "orders", "witness"):
            s.record[name]["end_ns"] = end
        return reply

    def test_fenced_receipt_requires_one_429_and_one_private_terminal(self):
        s = self.s
        self.fenced()
        for result, size, left in (("full", 2, "0"), ("partial", 1, "0.008"), ("zero", 0, "0.018")):
            s.order.update(status="FILLED" if size == 2 else "CANCELED", remainingSize=left)
            fills = s.streams["fills"]
            fills.update(count=size, events=fills["events"][:size])
            self.save()
            joined = s.check()
            self.assertEqual(joined["private_terminal"], result)
            self.assertTrue(joined["independent_post_gap_receipt"])
            self.assertEqual(joined["other_arcus_slots_blocked"], 22)
            self.assertEqual(joined["omitted_journal_claims"]["unchanged"], 22)
            self.assertEqual(joined["placement_limit"], "account_empty")
            self.assertEqual(joined["status"], "INCOMPLETE_EVIDENCE")
            for k in (
                "live_authorized",
                "e4_credit",
                "flat_verified",
                "retry_authorized",
                "hedge_authorized",
                "fence_released",
                "runner_recovery_verified",
            ):
                self.assertFalse(joined[k])

    def test_fenced_receipt_cannot_splice_another_reply_or_drop_the_journal_set(self):
        s = self.s
        reply = self.fenced()
        s.save()
        with self.assertRaises(ValueError):
            s.check()
        for row, key, value in (
            (reply["raw"], "parent_seq", 1),
            (reply["raw"]["body"], "clientId", "different_client"),
            (reply, "scope", "b" * 64),
            (s.order, "remainingSize", "0.01"),
            (s.ctx, "schema", terminal.PLACEMENT_SCHEMA),
            (s.ctx, "schema", terminal.SCHEMA),
        ):
            with self.subTest(key=key), patch.dict(row, {key: value}):
                self.save()
                with self.assertRaises(ValueError):
                    s.check()

    def test_fenced_receipt_binds_arrival_and_full_receiver_coverage(self):
        s = self.s
        response = self.fenced()
        close = s.streams["orders"]["events"][-1]["observed_ns"]
        for name in ("orders", "http", "witness"):
            receiver = s.record[name]
            with self.subTest(name=name), patch.dict(receiver, end_ns=receiver["end_ns"] - 1):
                self.save()
                with self.assertRaises(ValueError):
                    s.check()
            frame = receiver["frames"][-2 if name == "orders" else -1]
            with self.subTest(late=name), patch.dict(frame, received_ns=close):
                self.save()
                with self.assertRaises(ValueError):
                    s.check()
        with patch.dict(response, observed_ns=close):
            self.save()
            with self.assertRaises(ValueError):
                s.check()

    def test_fenced_receipt_never_extends_the_write_deadline(self):
        s = self.s
        self.fenced()
        deadline = s.record["timing"]["before_ns"] + terminal.timing.WRITE_NS
        fill = s.streams["fills"]["events"][-1]
        fill["observed_ns"] = deadline - 1
        self.save()
        self.assertTrue(s.check()["independent_post_gap_receipt"])
        fill["observed_ns"] += 1
        self.save()
        with self.assertRaises(ValueError):
            s.check()

    def test_fenced_receipt_requires_a_common_close_and_serial_orders(self):
        self.fenced()
        self.slots[37][1][-1]["journal_ns"] -= terminal.MS
        self.save()
        with self.assertRaises(ValueError):
            self.s.check()
        cut = terminal._cut(self.s.record)
        seq = sorted(cut.groups)[-2]
        prior = cut.groups[seq]
        prior[-1] = (cut.parent.attempt_ns, *prior[-1][1:])
        with self.assertRaises(ValueError):
            terminal._passive_prefix(self.s.record, cut)

    def test_fenced_receipt_rejects_history_disguised_as_other_read(self):
        from test_pair_basis_e4_witness import _packet

        s = self.s
        self.fenced()
        orders, wire, witness = terminal.fence.orders, terminal.fence.meter.wire, terminal.fence.witness
        cancel, verify = s.at + 10_000, s.at + 20_000
        s.record["orders"]["frames"][-1:-1] = [
            _packet(orders.MARK.pack(b"AE44", at, phase), at) for at, phase in ((cancel, 4), (verify, 5))
        ]
        source = s.record["meter"]["diagnostics"]["sources"][0]
        frames = s.record["meter"]["window"]["frames"]
        seq = source["last_seq"] + 1
        for at, kind, cost, ok in (
            (cancel - 5, 5, 40, False),
            (cancel + 1, 5, 40, True),
            (cancel + 1, 4, 2, False),
            (verify + 1, 5, 40, True),
            (verify + 1, 4, 2, True),
            (verify + 1, 4, 20, False),
            (verify + 1, 5, 70, False),
        ):
            with self.subTest(at=at, kind=kind, cost=cost):
                attempt = dict(_packet(wire.FRAME.pack(b"AE41", seq, at, kind, cost), at), source=0)
                http = witness.http.HEADER.pack(b"AE46", seq, at, at + 1, kind, 3, 200)
                peer = witness.HEADER.pack(b"AE47", seq, at, at + 1, 0, kind, 1, 3, 0, 255, 255, 200)
                with (
                    patch.dict(source, last_seq=seq, last_attempt_ns=at),
                    patch.dict(
                        s.record["meter"]["window"], frames=sorted([*frames, attempt], key=lambda f: f["received_ns"])
                    ),
                    patch.dict(s.record["http"], frames=[*s.record["http"]["frames"], _packet(http, at + 2)]),
                    patch.dict(s.record["witness"], frames=[*s.record["witness"]["frames"], _packet(peer, at + 3)]),
                ):
                    self.save()
                    if ok:
                        self.assertTrue(s.check()["independent_post_gap_receipt"])
                    else:
                        with self.assertRaises(ValueError):
                            s.check()

    def test_bound_22_do_not_gain_flat_or_execution_credit(self):
        self.save()
        result = self.s.check()
        self.assertEqual(result["omitted_journal_claims"], dict(unchanged=22, changed=0, imbalanced=0, unknown=0))
        self.assertEqual(result["other_arcus_slots_blocked"], 22)
        for key in ("live_authorized", "flat_verified", "e4_credit", "provenance_verified"):
            self.assertFalse(result[key])
        for i, tag in enumerate(("changed", "imbalanced", "unknown")):
            self.slots[16 + i][1][-1]["reason"] = _reason(tag)
        self.save()
        self.assertEqual(
            self.s.check()["omitted_journal_claims"], dict(unchanged=19, changed=1, imbalanced=1, unknown=1)
        )

    def test_omitted_slot_cannot_disappear_or_change_after_signing(self):
        self.save()
        path = self.s.journals / (self.slots[37][0] + ".journal.jsonl")
        blob = path.read_bytes()
        path.unlink()
        with self.assertRaises(terminal.residual.ERRORS):
            self.s.check()
        _write(path, blob.replace(b"unchanged", b"changed"))
        with self.assertRaises(terminal.residual.ERRORS):
            self.s.check()

    def test_resigning_an_extra_write_or_prior_shutdown_cannot_create_a_match(self):
        rows = self.slots[32][1]
        for stamp in [self.wall, self.wall + 38_000_000_000]:
            rows[-1]["journal_ns"] = stamp
            self.save()
            with self.assertRaises(terminal.residual.ERRORS):
                self.s.check()
        rows[-1]["journal_ns"] = self.wall + 35_000_000_000
        rows[-1] = dict(rows[-1], event="clean_shutdown")
        for key in ("reason", "unresolved_count"):
            rows[-1].pop(key)
        self.save()
        with self.assertRaises(terminal.residual.ERRORS):
            self.s.check()

    def test_reported_execution_must_match_ae43(self):
        self.slots[0][1][2].update(status="partial_fill", filled_qty="0.006")
        self.save()
        with self.assertRaises(terminal.residual.ERRORS):
            self.s.check()

    def test_resigning_an_opaque_summary_cannot_skip_an_unbound_slot(self):
        self.slots[16][1][0]["venue"] = "arcus_trade_xyz@v1-" + "c" * 64
        self.save()
        with self.assertRaises(terminal.residual.ERRORS):
            self.s.check()

    def test_read_is_stable_across_all_38_slots(self):
        self.save()
        snapshot = terminal.sources._private
        path = self.s.journals / (self.slots[37][0] + ".journal.jsonl")
        calls = []

        def replace(file, budget):
            if file == path:
                calls.append(file)
                if len(calls) == 2:
                    path.write_bytes(path.read_bytes().replace(b"unchanged", b"changed"))
            return snapshot(file, budget)

        with (
            patch.object(terminal.sources, "_private", side_effect=replace),
            self.assertRaises(terminal.residual.ERRORS),
        ):
            self.s.check()
        self.assertEqual(len(calls), 2)
