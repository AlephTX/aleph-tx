"""Synthetic independent clocks, credentials, attempts and scopes only."""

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
import pair_basis_e4_http as http
import pair_basis_e4_orders as orders
import pair_basis_e4_witness as witness
import pair_basis_egress as wire
from test_pair_basis_e4_chain import side_record
from test_pair_basis_e4_http import sample


def _packet(data, now):
    return dict(frame_hex=data.hex(), received_ns=now)


def _receipt(trial, rec):
    # Schedule the synthetic GET between the placement response and its
    # receipt gap. The venue fence prevents a terminal and a complete trial.
    rows = trial["streams"][0]["events"]
    parent, hedge, lookup = rows[-7:-4]
    lookup["ns"] = parent["ns"] + 1
    hedge["seq"], lookup["seq"] = lookup["seq"], hedge["seq"]
    rows[-6:-4] = [lookup, hedge]
    frames = rec["meter"]["window"]["frames"]
    for frame in frames:
        _, seq, _, _, _ = wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))
        for row, kind, cost in ((lookup, 4, 2), (hedge, 2, 1)):
            if frame["source"] == 0 and seq == row["seq"]:
                frame.update(_packet(wire.FRAME.pack(b"AE41", seq, row["ns"], kind, cost), row["ns"]))
    frames.sort(key=lambda f: f["received_ns"])
    rec["faults"][0].update(seq=lookup["seq"], attempt_ns=lookup["ns"], observed_ns=lookup["ns"] + 1)
    rec.update(side_record(trial, rec["meter"], rec["faults"]))
    for frame in rec["orders"]["frames"]:
        blob = bytes.fromhex(frame["frame_hex"])
        if len(blob) != orders.ORDER.size:
            continue
        magic, seq, ns, at, kind, slot, leg, phase, _, _ = orders.ORDER.unpack(blob)
        if seq == parent["seq"] and phase == 5:
            frame["frame_hex"] = orders.ORDER.pack(magic, seq, ns, at, kind, slot, leg, 4, 0, 0).hex()


def _direct_lookups(trial, rec, *, delays_ms=()):
    """The synthetic venue answers a fresh lookup for each direct Arcus fill."""
    _, orders_by_seq = orders._events(rec["orders"])
    runner = trial["streams"][0]
    seq = runner["events"][0]["seq"]
    rows, mapping, parents, terminals = [], {}, {}, {}
    for row in runner["events"]:
        original = row["seq"]
        mapping[original] = row["seq"] = seq
        rows.append(row)
        seq += 1
        if row["kind"] == "order" and row["venue"] == "arcus" and orders_by_seq[original][-1][1] == 5:
            at = row["ns"]
            for delay in (0, *delays_ms) if not parents else (0,):
                at += 1 + delay * 1_000_000
                parents[seq] = row
                rows.append(dict(ns=at, seq=seq, venue="arcus", weight=2, kind="runner"))
                seq += 1
            terminals[original] = at + 1
            row["terminal_proof_ms"] = (at + 1 - trial["stop_ns"]) // 1_000_000
    runner.update(events=rows, count=len(rows))
    raw = rec["meter"]
    frames = raw["window"]["frames"]
    for item in frames:
        if item["source"] == 0:
            magic, old, ns, kind, cost = wire.FRAME.unpack(bytes.fromhex(item["frame_hex"]))
            item["frame_hex"] = wire.FRAME.pack(magic, mapping[old], ns, kind, cost).hex()
    for child in parents:
        at = rows[child - rows[0]["seq"]]["ns"]
        frames.append(dict(source=0, **_packet(wire.FRAME.pack(b"AE41", child, at, 4, 2), at)))
    frames.sort(key=lambda f: f["received_ns"])
    raw["diagnostics"]["sources"][0]["last_seq"] += len(parents)
    for item in raw["boundaries"]:
        magic, phase, ns, value, losses, pending = orders.meter.BOUNDARY.unpack(bytes.fromhex(item["frame_hex"]))
        if phase == 2:
            final = orders.meter.BOUNDARY.pack(magic, phase, ns, value + len(parents), losses, pending)
            item["frame_hex"] = final.hex()
    for event in rec["faults"]:
        event["seq"] = mapping[event["seq"]]
        for proof in event.get("terminals", []):
            proof["seq"] = mapping[proof["seq"]]
    for item in rec["orders"]["frames"]:
        raw = bytes.fromhex(item["frame_hex"])
        if len(raw) == orders.ORDER.size:
            magic, old, attempt, ns, code, slot, leg, phase, *parts = orders.ORDER.unpack(raw)
            if old in terminals and phase == 5:
                item["received_ns"] = ns = terminals[old]
            item["frame_hex"] = orders.ORDER.pack(
                magic, mapping[old], attempt, ns, code, slot, leg, phase, *parts
            ).hex()
    return parents


def bundle(mode="post", *, observed=False, delays_ms=()):
    data = sample(read=mode != "post", first_receipt_wait_ms=sum(delays_ms))
    data["schema"] = chain.SCHEMA_V2
    data["capture"]["origin"] = "observed" if observed else "exercise"
    for name, rec in data["records"].items():
        trial = data["capture"]["trials"][name]
        if mode == "receipt" and name == "rate_limit":
            _receipt(trial, rec)
        parents = _direct_lookups(trial, rec, delays_ms=delays_ms if name == "normal" else ())
        side, start = rec["orders"], trial["stop_ns"]
        first, second = [], []
        for row in trial["streams"][0]["events"]:
            ns, seq = row["ns"], row["seq"]
            if row["venue"] != "arcus" or ns < start:
                continue
            kind, method, endpoint = (5 if row["kind"] == "final_cancel" else 4), 1, 3
            parent, scope, slot, leg = 0, 0, 255, 255
            if row["kind"] == "order":
                kind, method, endpoint = 12, 2, 1
                parent, scope, slot, leg = seq, 1, row["slot"], 0
            if mode == "receipt" and row.get("fault") == "rate_limit":
                endpoint, parent, scope, slot, leg = 2, seq - 1, 2, 37, 0
            if seq in parents:
                endpoint, parent, scope, slot, leg = 2, parents[seq]["seq"], 2, parents[seq]["slot"], 0
            status = 429 if row.get("fault") == "rate_limit" else 200
            first.append(_packet(http.HEADER.pack(b"AE46", seq, ns, ns + 1, kind, endpoint, status), ns + 7))
            stamp = witness.HEADER.pack(
                b"AE47", seq, ns, ns + 1, parent, kind, method, endpoint, scope, slot, leg, status
            )
            second.append(_packet(stamp, ns + 9))
        rec["http"] = dict(side, start_ns=start - 30, frames=first, schema=http.SCHEMA)
        rec["witness"] = dict(side, start_ns=start - 20, frames=second, schema=witness.SCHEMA)
    return data


def _limited(data):
    return next(
        f
        for f in data["records"]["rate_limit"]["witness"]["frames"]
        if witness.HEADER.unpack(bytes.fromhex(f["frame_hex"]))[-1] == 429
    )


def _change(frame, **changes):
    item = witness.decode(bytes.fromhex(frame["frame_hex"]), frame["received_ns"])
    frame["frame_hex"] = witness.HEADER.pack(b"AE47", *item._replace(**changes)).hex()


def _both(record, i, **changes):
    _change(record["witness"]["frames"][i], **changes)
    twin = record["http"]["frames"][i]
    event = http.decode(bytes.fromhex(twin["frame_hex"]), twin["received_ns"])
    twin["frame_hex"] = http.HEADER.pack(b"AE46", *event._replace(**changes)).hex()


class WitnessTests(unittest.TestCase):
    def test_distinct_receipt_clocks_all_cases_and_no_permission(self):
        data = bundle()
        result = chain.audit(data)
        self.assertEqual(result["status"], "EXERCISE_ONLY", result["coverage_gaps"])
        self.assertEqual(result["consistent_cases"], list(chain.CASES))
        evidence = result["witness_diagnostics"]["rate_limit"]
        self.assertEqual((evidence["placement"], evidence["placement_429"]), (23, 1))
        self.assertEqual(evidence["receipt"], 22)
        self.assertTrue(evidence["same_runner"])
        self.assertFalse(evidence["third_party_verified"] or result["live_authorized"] or result["provenance_verified"])

    def test_no_429_can_authenticate_its_own_terminal(self):
        for mode, reason, counter in (
            ("receipt", "unreachable_receipt_429_terminal", "receipt_429"),
            ("post", "unreachable_post_429", "placement_429"),
            ("unbound", "unverified_get_429_stage", "unbound_429"),
        ):
            data = bundle(mode, observed=True)
            result = chain.audit(data)
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
            self.assertNotIn("rate_limit", result["consistent_cases"])
            self.assertIn(reason, result["coverage_gaps"]["rate_limit"])
            self.assertEqual(result["witness_diagnostics"]["rate_limit"][counter], 1)
            self.assertFalse(result["http_429_consistent"])
            if mode == "receipt":
                self.assertEqual(result["http_429_diagnostics"]["POST"]["headers"], 0)
                self.assertEqual(result["http_429_diagnostics"]["GET"]["headers"], 1)

    def test_claimed_direct_fill_requires_bound_successful_lookup(self):
        for mode in ("not_bound", "not_successful"):
            data = bundle(observed=True)
            rec = data["records"]["normal"]
            frame = rec["witness"]["frames"][1]
            if mode == "not_bound":
                _change(frame, parent_seq=0, scope=0, slot=255, leg=255)
            else:
                _both(rec, 1, status=404)
            result = chain.audit(data)
            self.assertIn("unverified_direct_arcus_terminal", result["coverage_gaps"]["normal"])
            self.assertEqual(result["witness_diagnostics"]["normal"]["direct_fills_without_receipt"], 1)
            self.assertNotIn("normal", result["consistent_cases"])

    def test_matching_headers_cannot_prove_overlapping_receipts_for_one_placement(self):
        data = bundle(observed=True, delays_ms=(35,))
        rec = data["records"]["normal"]
        first, second = list(witness.replay(rec["witness"]).values())[1:3]
        self.assertEqual(first.parent_seq, second.parent_seq)
        _both(rec, 1, status=404, observed_ns=second.attempt_ns + 1)
        for side in ("witness", "http"):
            rec[side]["frames"][1]["received_ns"] = second.attempt_ns + 2
        result = chain.audit(data)
        self.assertNotIn("normal", result["consistent_cases"])
        self.assertIn("inconsistent_http_witness", result["coverage_gaps"]["normal"])
        # A delayed receiver may observe a valid retry before its predecessor.
        _both(rec, 1, observed_ns=first.observed_ns)
        for side in ("witness", "http"):
            frames = rec[side]["frames"]
            frames[1]["received_ns"] = frames[2]["received_ns"]
            frames[1], frames[2] = frames[2], frames[1]
        result = chain.audit(data)
        self.assertIn("normal", result["consistent_cases"], result["coverage_gaps"]["normal"])
        self.assertFalse(result["live_authorized"])

    def test_direct_receipt_cannot_resume_after_terminal_client_error(self):
        base = bundle(observed=True, delays_ms=(35,))
        for status in (400, 401, 403, 404, 408, 409, 422, 499, 500):
            with self.subTest(status=status):
                data = copy.deepcopy(base)
                rec = data["records"]["normal"]
                first, second = list(witness.replay(rec["witness"]).values())[1:3]
                self.assertEqual(first.parent_seq, second.parent_seq)
                _both(rec, 1, status=status)
                result = chain.audit(data)
                if status in (404, 408, 500):
                    self.assertIn("normal", result["consistent_cases"])
                else:
                    self.assertNotIn("normal", result["consistent_cases"])
                    self.assertIn("inconsistent_http_witness", result["coverage_gaps"]["normal"])
                self.assertFalse(result["live_authorized"])

    def test_direct_poll_budget_is_per_placement(self):
        for count in (6, 7):
            with self.subTest(count=count):
                data = bundle(observed=True, delays_ms=(35, 75, 150, 300, 500, 500)[: count - 1])
                rec = data["records"]["normal"]
                events = list(witness.replay(rec["witness"]).values())
                for i in range(1, count):
                    self.assertEqual(events[i].parent_seq, events[count].parent_seq)
                    _both(rec, i, status=404)
                result = chain.audit(data)
                self.assertEqual("normal" in result["consistent_cases"], count == 6)
                if count > 6:
                    self.assertIn("inconsistent_http_witness", result["coverage_gaps"]["normal"])
                self.assertFalse(result["live_authorized"])

    def test_direct_receipt_backoff_starts_after_the_previous_header(self):
        for index in range(5):
            with self.subTest(index=index):
                delays = [35, 75, 150, 300, 500]
                delays[index] -= 1
                data = bundle(observed=True, delays_ms=delays)
                for i in range(1, 6):
                    _both(data["records"]["normal"], i, status=404)
                result = chain.audit(data)
                self.assertNotIn("normal", result["consistent_cases"])
                self.assertIn("inconsistent_http_witness", result["coverage_gaps"]["normal"])
                self.assertFalse(result["live_authorized"])

    def test_ae47_cannot_cure_independent_account_and_exit_gaps(self):
        seed = bundle(observed=True)
        for problem in ("not_flat", "pending", "shadow", "not_clean", "lost_exit", "reused_epoch", "missing"):
            with self.subTest(problem=problem):
                data = copy.deepcopy(seed)
                rec = data["records"]["normal"]
                trial = data["capture"]["trials"]["normal"]
                if problem == "not_flat":
                    trial["summary"]["remaining_positions"] = 1
                if problem == "pending":
                    trial["summary"]["unresolved_intents"] = 1
                if problem == "shadow":
                    trial["unresolved_intents"] = 1
                if problem == "not_clean":
                    rec["journal"]["clean_slots"] = 37
                if problem == "lost_exit":
                    rec["meter"]["diagnostics"]["runner_exit_ns"] = None
                if problem == "reused_epoch":
                    rec["orders"]["runner_epoch_digest"] = "b" * 64
                if problem == "missing":
                    del rec["witness"]
                result = chain.audit(data)
                self.assertNotIn("normal", result["consistent_cases"])
                self.assertFalse(result["live_authorized"] or result["provenance_verified"])

    def test_agreeing_receivers_do_not_cure_other_contradictions(self):
        seed = bundle(observed=True)
        for mode in ("post", "time", "cancel_error", "verify_error", "late_cancel", "journal", "other_429"):
            with self.subTest(mode=mode):
                data = copy.deepcopy(seed)
                rec = data["records"]["normal"]
                frames = rec["witness"]["frames"]
                if mode == "post":
                    _change(frames[0], scope=0, parent_seq=0, slot=255, leg=255)
                if mode == "time":
                    # Both headers agree, but this response follows its own child GET.
                    parent = witness.decode(bytes.fromhex(frames[0]["frame_hex"]), frames[0]["received_ns"])
                    _both(rec, 0, observed_ns=parent.attempt_ns + 2)
                if mode == "cancel_error":
                    _both(rec, -2, status=503)
                if mode == "verify_error":
                    _both(rec, -1, status=503)
                if mode == "late_cancel":
                    at = orders.replay(rec["orders"])[0][2] + 1
                    _both(rec, -2, observed_ns=at)
                    for channel in ("witness", "http"):
                        rec[channel]["frames"][-2]["received_ns"] = at + 1
                if mode == "journal":
                    rec["journal"]["orders"][-2]["filled_parts"] = 0
                if mode == "other_429":
                    _both(rec, -1, status=429)
                result = chain.audit(data)
                self.assertNotIn("normal", result["consistent_cases"])
                if mode == "other_429":
                    self.assertIn("unexpected_http_429", result["coverage_gaps"]["normal"])
                    self.assertEqual(result["witness_diagnostics"]["normal"]["unbound_429"], 1)

    def test_late_429_on_one_channel_never_disappears(self):
        data = bundle(observed=True)
        rec = data["records"]["normal"]
        end = data["capture"]["trials"]["normal"]["verified_ns"]
        rec["http"]["end_ns"] = end + 10
        late = http.HEADER.pack(b"AE46", 900, end + 1, end + 2, 4, 3, 429)
        rec["http"]["frames"].append(_packet(late, end + 3))
        report = chain.audit(data)
        self.assertNotIn("normal", report["consistent_cases"])
        self.assertIn("unexpected_http_429", report["coverage_gaps"]["normal"])

    def test_corruption_is_rejected_in_legacy_and_strict_review(self):
        for mode in ("post", "receipt"):
            seed = bundle(mode)
            for change in (
                dict(parent_seq=1),
                dict(method=3),
                dict(method=2 if mode == "receipt" else 1),
                dict(endpoint=5),
                dict(kind=5),
                dict(slot=36),
                dict(leg=1),
                dict(scope=0),
                dict(seq=1),
                dict(attempt_ns=1),
                dict(observed_ns=1),
                dict(status=200),
            ):
                with self.subTest(mode=mode, change=change):
                    data = copy.deepcopy(seed)
                    _change(_limited(data), **change)
                    result = chain.audit(data)
                    self.assertIn("inconsistent_http_witness", result["coverage_gaps"]["rate_limit"])
                    self.assertNotIn("rate_limit", result["witness_diagnostics"])
        data = bundle()
        data["schema"] = chain.SCHEMA
        _change(_limited(data), slot=36)
        self.assertNotIn("rate_limit", chain.audit(data)["consistent_cases"])

    def test_mismatches_even_with_identical_public_fields(self):
        seed = bundle()
        for mode in (
            "epoch",
            "boot",
            "clock",
            "transport",
            "loss",
            "both_lost",
            "http_missing",
            "duplicate",
            "future",
            "other_schema",
            "other_magic",
            "replayed",
            "stale",
            "short",
        ):
            with self.subTest(mode=mode):
                data = copy.deepcopy(seed)
                rec = data["records"]["normal"]
                proof, frames = rec["witness"], rec["witness"]["frames"]
                if mode == "epoch":
                    proof["runner_epoch_digest"] = "0" * 64
                if mode == "boot":
                    proof["boot_domain"] = "1" * 64
                if mode == "clock":
                    proof["clock"] = "CLOCK_REALTIME"
                if mode == "transport":
                    proof["errors"] = 1
                if mode in ("loss", "both_lost"):
                    frames.pop()
                    if mode == "both_lost":
                        rec["http"]["frames"].pop()
                if mode == "http_missing":
                    del rec["http"]
                if mode == "duplicate":
                    frames.append(frames[-1])
                if mode == "future":
                    frames[0]["received_ns"] -= 9
                if mode == "other_schema":
                    proof["schema"] = http.SCHEMA
                if mode == "other_magic":
                    frames[0]["frame_hex"] = b"AE46".hex() + frames[0]["frame_hex"][8:]
                if mode == "replayed":
                    rec["witness"] = data["records"]["partial_fill"]["witness"]
                if mode == "stale":
                    proof["start_ns"] += 21
                if mode == "short":
                    proof["end_ns"] -= 2
                result = chain.audit(data)
                self.assertIn("inconsistent_http_witness", result["coverage_gaps"]["normal"])
                self.assertNotIn("normal", result["consistent_cases"])

    def test_carry_in_is_preserved_and_cannot_replace_a_stop_attempt(self):
        for crossing in (False, True):
            data = bundle()
            start = data["capture"]["trials"]["normal"]["stop_ns"]
            rec = data["records"]["normal"]
            at = start if crossing else start - 10
            ae46 = http.HEADER.pack(b"AE46", 1, start - 50, at, 4, 3, 200)
            ae47 = witness.HEADER.pack(b"AE47", 1, start - 50, at, 0, 4, 1, 3, 0, 255, 255, 200)
            rec["http"]["frames"].insert(0, _packet(ae46, at + 1))
            rec["witness"]["frames"].insert(0, _packet(ae47, at + 2))
            result = chain.audit(data)
            info = result["witness_diagnostics"]["normal"]
            self.assertEqual((info["http_carry_in"], info["witness_carry_in"]), (1, 1))
            self.assertEqual(info["pending_at_stop"], int(crossing))
            self.assertEqual("normal" in result["consistent_cases"], not crossing)

    def test_credential_attribution_and_truncation(self):
        sender = Mock()
        frame = bytes.fromhex(_limited(bundle())["frame_hex"])
        self.assertEqual(len(frame), 44)
        cred = [(socket.SOL_SOCKET, 2, wire.CRED.pack(12, 34, 0))]
        with (
            patch.dict(vars(socket), {"SCM_CREDENTIALS": 2}),
            patch.object(orders.time, "monotonic_ns", return_value=10**15),
        ):
            sender.recvmsg.return_value = frame, cred, 0, None
            row = witness._receive(sender, 12, 34, 1)
            self.assertEqual(row["received_ns"], 10**15)
            for pid, uid, control, flags, msg in (
                (12, 34, [], 0, frame),
                (11, 34, cred, 0, frame),
                (12, 35, cred, 0, frame),
                (12, 34, cred, 1, frame),
                (12, 34, cred, 0, frame[:-1]),
            ):
                sender.recvmsg.return_value = msg, control, flags, None
                with self.assertRaises(ValueError):
                    witness._receive(sender, pid, uid, 1)

    def test_private_creation_and_archive(self):
        data = bundle()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            output = root / "normal.witness.json"
            with (
                patch.object(http.sys, "platform", "linux"),
                patch.object(orders, "_identity", return_value=(1, 2, "a" * 64, "b" * 64)) as identity,
                patch.object(orders.meter, "_boundary_socket", return_value=nullcontext(Mock())),
                patch.object(http, "_listen", return_value=data["records"]["normal"]["witness"]),
            ):
                result = witness.collect(root / "receiver", 1, output)
                self.assertFalse(result["live_authorized"])
                self.assertEqual(output.stat().st_mode & 0o777, 0o600)
                identity.assert_called_once_with(root / "receiver", http=False, witness=True)
                with self.assertRaises(FileExistsError):
                    witness.collect(root / "receiver", 1, output)
            files = {"capture.json": data["capture"]}
            for name, record in data["records"].items():
                for part, value in record.items():
                    files[f"{name}.{part}.json"] = value
            for name, value in files.items():
                path = root / name
                if path != output:
                    path.write_text(json.dumps(value))
                    path.chmod(0o600)
            self.assertEqual(archive.review(root, require_witness=True)["status"], "EXERCISE_ONLY")
            output.unlink()
            self.assertEqual(archive.review(root, require_witness=True)["missing_parts"], {"normal": ["witness"]})
            self.assertEqual(archive.review(root, require_witness=True)["status"], "INCOMPLETE_EVIDENCE")
            output.symlink_to(root / "timeout.witness.json")
            with self.assertRaises(OSError):
                archive.review(root, require_witness=True)

    def test_identity_rejects_aliased_or_missing_channels(self):
        runner = orders.meter.UNITS[0]
        roster = {runner: ("test", 1, "synthetic")}
        env = dict(
            ALEPH_E4_SOCKET="/synthetic/rest",
            ALEPH_E4_BOUNDARY_SOCKET="/synthetic/boundary",
            ALEPH_E4_ORDER_SOCKET="/synthetic/orders",
            ALEPH_E4_HTTP_SOCKET="/synthetic/http",
            ALEPH_E4_WITNESS_SOCKET="/synthetic/witness",
        )
        target = Path(env["ALEPH_E4_WITNESS_SOCKET"])
        with (
            patch.object(orders.meter.wire, "inventory", return_value=roster),
            patch.object(orders.meter.wire, "members", return_value={("test", 1): runner}),
            patch.object(orders.meter, "_boot_domain", return_value="a" * 64),
            patch.object(orders.meter, "_start_ticks", return_value=5),
            patch.object(orders.meter, "_proc_env_value", side_effect=lambda pid, key: (True, env.get(key))),
            patch.object(Path, "stat", return_value=Mock(st_uid=123)),
            patch.object(Path, "resolve", lambda path: path),
        ):
            self.assertEqual(orders._identity(target, witness=True)[:2], (1, 123))
            for name in set(env) - {"ALEPH_E4_WITNESS_SOCKET"}:
                with patch.dict(env, {name: str(target)}), self.assertRaises(ValueError):
                    orders._identity(target, witness=True)
            del env["ALEPH_E4_BOUNDARY_SOCKET"]
            with self.assertRaises(ValueError):
                orders._identity(target, witness=True)

    @unittest.skipUnless(sys.platform == "linux", "SCM_CREDENTIALS requires Linux")
    def test_linux_private_socket(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d).resolve() / "witness"
            with (
                orders.meter._boundary_socket(path) as listener,
                socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sender,
            ):
                start = time.monotonic_ns()
                raw = witness.HEADER.pack(b"AE47", 7, start, start, 7, 12, 2, 1, 1, 15, 0, 429)
                sender.sendto(raw, str(path))
                listener.settimeout(1.0)
                self.assertEqual(witness._receive(listener, os.getpid(), os.getuid(), start)["frame_hex"], raw.hex())
            self.assertFalse(path.exists())


if __name__ == "__main__":
    unittest.main()
