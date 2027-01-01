"""Synthetic Arcus HTTP signatures. No live requests or process discovery."""

import copy
import json
import os
import socket
import sys
import tempfile
import time
import unittest
from contextlib import nullcontext
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_archive as archive
import pair_basis_e4_chain as chain
import pair_basis_e4_http as headers
import pair_basis_egress as wire
from test_pair_basis_e4_chain import live_records
from test_pair_basis_stop_capacity import synthetic


def _packet(seq, ns, kind, endpoint, status=200):
    raw = headers.HEADER.pack(b"AE46", seq, ns, ns + 1, kind, endpoint, status)
    return dict(received_ns=ns + 1, frame_hex=raw.hex())


def sample(*, read=False, first_receipt_wait_ms=0) -> dict:
    plan = synthetic()
    # Keep the first Arcus hedge and later orders behind receipt polling.
    if first_receipt_wait_ms:
        for row in plan["trials"]["normal"]["attempts"]:
            if row["kind"] == "order" and (row["slot"] > 15 or row["slot"] == 15 and row["leg"] == "hedge"):
                row["offset_ms"] += first_receipt_wait_ms
    actions = plan["trials"]["rate_limit"]["attempts"]
    del actions[-5]["fault"]  # Old exercise used a different venue.
    if read:
        actions.insert(-4, dict(kind="runner", venue="arcus", weight=2, offset_ms=5000, fault="rate_limit"))
    else:
        actions[-6]["fault"] = "rate_limit"
    with patch("test_pair_basis_stop_capture.synthetic", return_value=plan):
        data = live_records()
    data["capture"]["origin"] = "observed"
    trial = data["capture"]["trials"]["rate_limit"]
    record = data["records"]["rate_limit"]
    fault, = record["faults"]
    if read:
        del fault["terminals"]
    side = record["orders"]
    frames = []
    for frame in record["meter"]["window"]["frames"]:
        magic, seq, ns, kind, _ = wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))
        if magic != b"AE41" or frame["source"] or kind not in (4, 5, 12) or ns < trial["stop_ns"]:
            continue
        frames.append(_packet(seq, ns, kind, 1 if kind == 12 else 3, 429 if seq == fault["seq"] else 200))
    record["http"] = dict(side, schema=headers.SCHEMA, frames=frames)
    return data


def _limited(record):
    return next(row for row in record["http"]["frames"] if headers.HEADER.unpack(bytes.fromhex(row["frame_hex"]))[-1]
                == 429)


def _change(row, **kwargs):
    raw = headers.decode(bytes.fromhex(row["frame_hex"]), row["received_ns"])
    row["frame_hex"] = headers.HEADER.pack(b"AE46", *raw._replace(**kwargs)).hex()


class HeaderTests(unittest.TestCase):
    def test_complete_exercise_chain_get_and_post(self):
        for read in (True, False):
            data = sample(read=read)
            data["capture"]["origin"] = "exercise"
            result = chain.audit(data)
            self.assertEqual(result["consistent_cases"], list(chain.CASES), result["coverage_gaps"])
            self.assertEqual(result["status"], "EXERCISE_ONLY")
            self.assertTrue(result["http_429_consistent"])
            self.assertEqual(result["http_429_by_method"], {"GET": int(read), "POST": int(not read)})
            self.assertFalse(result["live_authorized"] or result["provenance_verified"])

    def test_observed_post_cannot_recover_through_the_rate_limit_fence(self):
        # The actual sender emits [1,4] for a placement 429. Even an apparent
        # [1,4,6] must not be accepted as evidence of the current runner.
        for terminal in (True, False):
            data = sample()
            if not terminal:
                frames = data["records"]["rate_limit"]["orders"]["frames"]
                frames.remove(next(f for f in frames if bytes.fromhex(f["frame_hex"])[31:32] == bytes([6])))
            result = self.assert_no_signature(data)
            self.assertIn("unreachable_post_429", result["coverage_gaps"]["rate_limit"])
            self.assertEqual(result["http_429_by_method"], {})
            diag = result["http_429_diagnostics"]
            self.assertEqual(diag["GET"]["headers"], 0)
            self.assertEqual(diag["POST"], dict(headers=1, placements=1, attempt_bound=1, attempt_unbound=0,
                                                stage_bound=0, stage_unbound=1))

    def test_other_post_cannot_stand_in_for_a_placement(self):
        data = sample()
        _change(_limited(data["records"]["rate_limit"]), endpoint=4)
        result = self.assert_no_signature(data)
        self.assertIn("unverified_other_post_429_stage", result["coverage_gaps"]["rate_limit"])
        self.assertNotIn("unreachable_post_429", result["coverage_gaps"]["rate_limit"])
        self.assertEqual(result["http_429_diagnostics"]["POST"]["placements"], 0)

    def test_get_needs_independent_stop_stage_and_attempt_identity(self):
        for endpoint in (2, 3, 5):
            for matched in (True, False):
                data = sample(read=True)
                packet = _limited(data["records"]["rate_limit"])
                _change(packet, endpoint=endpoint, **({} if matched else {"seq": 1}))
                result = self.assert_no_signature(data)
                self.assertIn("unverified_get_429_stage", result["coverage_gaps"]["rate_limit"])
                diag = result["http_429_diagnostics"]
                self.assertEqual(diag["POST"]["headers"], 0)
                self.assertEqual(diag["GET"], dict(headers=1, attempt_bound=int(matched),
                                                   attempt_unbound=int(not matched), stage_bound=0, stage_unbound=1))

    def test_untrusted_headers_cannot_supply_counts_or_invent_a_new_schema(self):
        for changes in (dict(errors=1), dict(schema="pair_basis_e4_http_v2"), dict(boot_domain="b" * 64),
                        dict(runner_epoch_digest="a" * 64), dict(clock="CLOCK_REALTIME"), dict(end_ns=1)):
            data = sample()
            data["records"]["rate_limit"]["http"].update(changes)
            result = self.assert_no_signature(data)
            self.assertEqual(result["http_429_diagnostics"], {}, changes)

    def test_a_read_never_proves_a_placement_or_the_reverse(self):
        for read, changes in (
            (True, dict(kind=12, endpoint=1)), (False, dict(kind=4, endpoint=2)),
            (False, dict(endpoint=4)), (True, dict(endpoint=4)),
            (False, dict(status=200)), (False, dict(seq=1)), (False, dict(attempt_ns=1)),
        ):
            with self.subTest(read=read, changes=changes):
                data = sample(read=read)
                data["capture"]["origin"] = "exercise"  # Check the underlying join without the live stage gate.
                _change(_limited(data["records"]["rate_limit"]), **changes)
                self.assert_no_signature(data)

    def assert_no_signature(self, data):
        result = chain.audit(data)
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        self.assertNotIn("rate_limit", result["consistent_cases"])
        self.assertFalse(result["http_429_consistent"] or result["live_authorized"])
        return result

    def test_loss_reuse_identity_and_time(self):
        seed = sample()
        seed["capture"]["origin"] = "exercise"  # Each mutation must fail even in the exercise parser.
        for mode in ("early", "late", "missing", "wrong_boot", "wrong_epoch", "transport", "no_terminal",
                     "no_gap", "duplicate", "unreported", "missing_success", "early_response", "late_response"):
            with self.subTest(mode=mode):
                data = copy.deepcopy(seed)
                rec = data["records"]["rate_limit"]
                http = rec["http"]
                limited = _limited(rec)
                if mode == "early":
                    http["end_ns"] -= 2
                if mode == "late":
                    http["start_ns"] += 2
                if mode == "missing":
                    http["frames"].remove(limited)
                if mode == "wrong_boot":
                    http["boot_domain"] = "1" * 64
                if mode == "wrong_epoch":
                    http["runner_epoch_digest"] = "2" * 64
                if mode == "transport":
                    http["errors"] = 1
                if mode in ("no_terminal", "no_gap"):
                    phase = 6 if mode == "no_terminal" else 4
                    frames = rec["orders"]["frames"]
                    frames.remove(next(f for f in frames if bytes.fromhex(f["frame_hex"])[31:32] == bytes([phase])))
                if mode == "duplicate":
                    http["frames"].insert(0, http["frames"][0])
                if mode == "unreported":
                    _change(http["frames"][0], status=429)
                if mode == "missing_success":
                    http["frames"].pop()
                if mode == "early_response":
                    _change(limited, observed_ns=limited["received_ns"] - 1)
                if mode == "late_response":
                    limited["received_ns"] += 1
                    _change(limited, observed_ns=limited["received_ns"])
                self.assert_no_signature(data)

    def test_reordered_responses_and_invalid_domains(self):
        http = sample()["records"]["rate_limit"]["http"]
        first, second = http["frames"][:2]
        first["received_ns"] = second["received_ns"] + 1
        http["frames"][:2] = [second, first]
        self.assertEqual(len(headers.replay(http)), len(http["frames"]))
        for mode in ("bad_method", "clock", "truncated", "before", "regression", "range"):
            with self.subTest(mode=mode), self.assertRaises(ValueError):
                rec = copy.deepcopy(http)
                frame = rec["frames"][1]
                if mode == "bad_method":
                    _change(frame, endpoint=3)
                if mode == "clock":
                    rec["clock"] = "CLOCK_REALTIME"
                if mode == "truncated":
                    frame["frame_hex"] = frame["frame_hex"][:-2]
                if mode == "before":
                    _change(frame, observed_ns=1)
                if mode == "regression":
                    frame["received_ns"] -= 10
                if mode == "range":
                    _change(frame, status=600)
                headers.replay(rec)

    def test_archive_no_downgrade_when_http_removed(self):
        seed = sample()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            files = {"capture.json": seed["capture"]}
            for name, record in seed["records"].items():
                for part, value in record.items():
                    files[f"{name}.{part}.json"] = value
            for name, value in files.items():
                path = root / name
                path.write_text(json.dumps(value))
                path.chmod(0o600)
            report = archive.review(root)
            self.assertFalse(report["http_429_consistent"])
            self.assertEqual(report["http_429_diagnostics"]["POST"]["attempt_bound"], 1)
            journal = root / "rate_limit.journal.json"
            journal.unlink()
            report = archive.review(root)
            self.assertEqual(report["missing_parts"], dict(rate_limit=["journal"]))
            self.assertEqual(report["http_429_diagnostics"]["POST"]["stage_unbound"], 1)
            journal.write_text(json.dumps(files[journal.name]))
            journal.chmod(0o600)
            target = root / "rate_limit.http.json"
            target.unlink()
            report = archive.review(root)
            self.assertEqual(report["missing_parts"], dict(rate_limit=["http"]))
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
            self.assertFalse(report["http_429_consistent"])
            target.symlink_to(root / "rate_limit.orders.json")
            with self.assertRaises(OSError):
                archive.review(root)

    def test_authenticated_sender_and_bounded_packet(self):
        listener = Mock()
        packet = bytes.fromhex(_packet(7, 100, 12, 1, 429)["frame_hex"])
        self.assertEqual(len(packet), 32)
        credentials = [(socket.SOL_SOCKET, 2, wire.CRED.pack(123, 456, 7))]
        with patch.dict(vars(socket), {"SCM_CREDENTIALS": 2}):
            listener.recvmsg.return_value = packet, credentials, 0, None
            self.assertIsNotNone(headers._receive(listener, 123, 456, 1))
            self.assertIsNotNone(headers._receive(listener, 123, 456, 101))  # Retain in-flight requests.
            for pid, uid, flags, data, ctrl in (
                (123, 456, 0, packet, []), (123, 456, 0, packet, credentials * 2),
                (123, 456, 1, packet, credentials), (456, 456, 0, packet, credentials),
                (123, 123, 0, packet, credentials), (123, 456, 0, packet[:-1], credentials),
            ):
                listener.recvmsg.return_value = data, ctrl, flags, None
                with self.assertRaises(ValueError):
                    headers._receive(listener, pid, uid, 1)

    def test_recycled_pid_is_rejected_even_with_matching_credentials(self):
        boot = "1" * 64
        epoch = headers.meter.runner_epoch_digest(boot, 12, 34)
        with (
            patch.object(headers.meter, "_boot_domain", return_value=boot),
            patch.object(headers.meter, "_start_ticks", side_effect=[34, 35]),
            patch.object(headers, "_receive", return_value=_packet(1, 1, 12, 1)),
        ):
            record = headers._listen(Mock(), 1, (12, 23, boot, epoch))
        self.assertEqual((record["frames"], record["errors"]), ([], 1))

    def test_private_exclusive_output_and_busy_socket(self):
        record = sample()["records"]["rate_limit"]["http"]
        with (
            tempfile.TemporaryDirectory() as d,
            patch.object(headers.sys, "platform", "linux"),
            patch.object(headers.orders, "_identity", return_value=(1, 1, "a" * 64, "b" * 64)),
            patch.object(headers.meter, "_boundary_socket", return_value=nullcontext(Mock())),
            patch.object(headers, "_listen", return_value=record),
        ):
            root = Path(d).resolve()
            path, dst = root / "receiver", root / "result"
            path.touch()
            with self.assertRaises(ValueError):
                headers.collect(path, 1, dst)
            self.assertFalse(dst.exists())
            path.unlink()
            public = root / "unsafe"
            public.mkdir()
            public.chmod(0o750)
            with self.assertRaises(ValueError):
                headers.collect(path, 1, public / "record")
            result = headers.collect(path, 1, dst)
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
            self.assertEqual(set(result), {"status", "live_authorized", "received", "errors"})
            self.assertEqual(dst.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(FileExistsError):
                headers.collect(path, 1, dst)
            self.assertEqual(json.loads(dst.read_text()), record)

    @unittest.skipUnless(sys.platform == "linux", "SCM_CREDENTIALS requires Linux")
    def test_linux_private_socket(self):
        with tempfile.TemporaryDirectory() as d:
            target = Path(d).resolve() / "http"
            with (
                headers.meter._boundary_socket(target) as listener,
                socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as s,
            ):
                listener.settimeout(1)
                start = time.monotonic_ns()
                packet = headers.HEADER.pack(b"AE46", 7, start, start, 4, 2, 429)
                s.sendto(packet, str(target))
                self.assertIsNotNone(headers._receive(listener, os.getpid(), os.getuid(), start))
            self.assertFalse(target.exists())


if __name__ == "__main__":
    unittest.main()
