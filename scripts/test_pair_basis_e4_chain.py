"""All examples use synthetic frame times, quantities, process handles and fixtures."""

import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_archive as archive
import pair_basis_e4_chain as chain
import pair_basis_e4_orders as order
import pair_basis_egress as wire
from test_pair_basis_e4_boundaries import HISTORY, bundle_v2
from test_pair_basis_e4_collector import NAMES
from test_pair_basis_e4_reaudit import bundle


def _time_order(trial, frames, faults):
    rows = trial["streams"][0]["events"]
    for r in rows:
        delta = 0
        if r["kind"] == "order":
            delta = 1000 if r["leg"] == "primary" else 2000
        if r["kind"] == "final_verify":
            delta = 5000
        r["ns"] += delta
        for f in frames:
            magic, seq, ns, code, value = wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))
            if not f["source"] and r["seq"] == seq:
                f.update(frame_hex=wire.FRAME.pack(magic, seq, ns + delta, code, value).hex(), received_ns=ns + delta)
        for fault in faults:
            if fault["seq"] == r["seq"]:
                fault["attempt_ns"] += delta
                fault["observed_ns"] += delta
            for proof in fault["terminals"]:
                if r["seq"] == proof["seq"]:
                    proof["terminal_ns"] = r["ns"] + 2
    frames.sort(key=lambda f: f["received_ns"])


def side_record(trial, raw, faults) -> dict:
    start, finish = trial["stop_ns"], trial["verified_ns"]
    diag = raw["diagnostics"]
    rows = next(s for s in trial["streams"] if s["source"] == 0)["events"]
    frames, journal = [], []

    def push(ns, blob):
        frames.append(dict(received_ns=ns, frame_hex=blob.hex()))

    cancel = min(r["ns"] for r in rows if r["kind"] == "final_cancel")
    verify = min(r["ns"] for r in rows if r["kind"] == "final_verify")
    for ns, phase in [(start, 1), (cancel, 4), (verify, 5), (finish, 2)]:
        push(ns, order.MARK.pack(b"AE44", ns, phase))
    for r in rows:
        if r["kind"] != "order":
            continue
        ns, seq = r["ns"], r["seq"]
        slot, leg = r["slot"], r["leg"]
        fault = r.get("fault")
        code = 2 if r["venue"] == "hl" else 12
        gap = {"lost_receipt": 2, "timeout": 3, "rate_limit": 4}.get(fault)
        qty, filled = (2, 1) if fault == "partial_fill" else (1, 1)
        journal.append(dict(slot=slot, leg=leg, requested_parts=qty, filled_parts=filled))
        for delta, phase in [(0, 1), (1, gap), (2, 6 if gap else 5)]:
            if phase:
                parts = (0, 0) if phase < 5 else (qty, filled)
                push(
                    ns + delta,
                    order.ORDER.pack(b"AE43", seq, ns, ns + delta, code, slot, int(leg == "hedge"), phase, *parts),
                )
    frames.sort(key=lambda f: f["received_ns"])
    side = dict(
        schema=order.SCHEMA,
        start_ns=start - 1,
        end_ns=finish + 1,
        frames=frames,
        errors=0,
        clock="CLOCK_MONOTONIC",
        boot_domain=diag["boot_domain"],
        runner_epoch_digest=diag["runner_epoch_digest"],
    )
    independent = dict(schema="pair_basis_e4_journal_v1", config_verified=True, clean_slots=38, orders=journal)
    independent.update(
        boot_domain=diag["boot_domain"],
        runner_epoch_digest=diag["runner_epoch_digest"],
        sessions_digest=f"{start:064x}",
        anchor_ns=start - 10,
        exit_ns=diag["runner_exit_ns"],
        venue_buckets=[dict(primary="hl" if idx < 15 else "arcus", hedge="hl") for idx in range(38)],
    )
    return dict(meter=raw, orders=side, journal=independent, faults=faults)


def records() -> dict:
    data = bundle()
    extra = list(range(2, len(NAMES)))
    data["capture"]["sources"].extend(extra)
    entries = {}
    for idx, (case, trial) in enumerate(data["capture"]["trials"].items(), 1):
        window = data["windows"][case]
        start, finish = window["start_ns"], window["end_ns"]
        for src in extra:
            trial["streams"].append(dict(source=src, start_ns=start, end_ns=finish, count=0, events=[]))
            trial["lifecycle_proofs"][str(src)] = dict(
                producer_epoch=1, start_seq=1, end_seq=0, idle_confirmed=True, clean_exit_verified=True
            )
        _time_order(trial, window["frames"], window["faults"])
        r = chain.meter.Recorder(NAMES, start)
        r.boot, r.epoch, r.checks, r.exit_ns = "a" * 64, str(idx) * 64, 2, finish
        pids = {r.source_map[label]: pid for pid, label in r.labels.items()}
        for event in window["frames"]:
            r.accept(pids[event["source"]], bytes.fromhex(event["frame_hex"]), event["received_ns"])
        entries[case] = side_record(trial, r.archive(finish), window["faults"])
    return dict(schema=chain.SCHEMA, capture=data["capture"], records=entries)


def live_records(*, history=HISTORY) -> dict:
    # Synthetic version of the absolute-counter stream including capture children.
    seed = bundle_v2(history=history)
    entries = {}
    data = dict(schema=chain.SCHEMA, capture=seed["capture"], records=entries)
    for case, trial in seed["capture"]["trials"].items():
        window = seed["windows"][case]
        raw, faults = window["record"], window["faults"]
        _time_order(trial, raw["window"]["frames"], faults)
        raw["diagnostics"]["sources"][0]["last_attempt_ns"] = trial["streams"][0]["events"][-1]["ns"]
        entries[case] = side_record(trial, raw, faults)
    return data


class ChainTests(unittest.TestCase):
    def test_all_cases_independently_joined(self):
        result = chain.audit(records())
        self.assertEqual(result["consistent_cases"], list(chain.CASES), result["coverage_gaps"])
        self.assertEqual(result["status"], "EXERCISE_ONLY")
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])
        data = records()
        data["capture"]["origin"] = "observed"
        self.assertEqual(chain.audit(data)["consistent_cases"], [])  # only parents, no capture children

    def test_live_process_absolute_sequence_chain(self):
        data = live_records()
        result = chain.audit(data)
        self.assertEqual(result["consistent_cases"], list(chain.CASES), result["coverage_gaps"])
        self.assertEqual(result["status"], "EXERCISE_ONLY")
        self.assertFalse(result["http_429_consistent"])
        data["capture"]["origin"] = "observed"  # Exercise the strict parser, still synthetic.
        strict = chain.audit(data)
        self.assertEqual(strict["consistent_cases"], [c for c in chain.CASES if c != "rate_limit"])
        self.assertIn("missing_http_evidence", strict["coverage_gaps"]["rate_limit"])
        self.assertEqual(strict["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(strict["provenance_verified"] or strict["live_authorized"])
        data["records"]["normal"]["meter"]["boundaries"].pop()
        self.assertNotIn("normal", chain.audit(data)["consistent_cases"])

    def test_history_from_rolling_parent_cannot_support_observed_stop(self):
        for unit in chain.meter.UNITS:
            if not unit.startswith("aleph-perp-capture-"):
                continue
            with self.subTest(unit=unit):
                data = live_records(history=unit)
                # Every sequence and independent receipt still matches.
                self.assertEqual(chain.audit(data)["status"], "EXERCISE_ONLY")
                data["capture"]["origin"] = "observed"
                out = chain.audit(data)
                self.assertEqual(out["consistent_cases"], [])
                self.assertIn("producer_role_mismatch", out["coverage_gaps"]["normal"])
                self.assertFalse(out["live_authorized"] or out["provenance_verified"])

    def test_timed_chain_rejects_even_unchanged_nonzero_parent(self):
        from test_pair_basis_e4_timing import timed_bundle

        for seq, failures in ((400, 0), (0, 1)):
            data = timed_bundle()
            for record in data["records"].values():
                raw = record["meter"]
                parent = raw["source_map"]["aleph-perp-capture-rwa"]
                for item in raw["boundaries"]:
                    if item["source"] == parent:
                        magic, phase, ns, *_ = chain.meter.BOUNDARY.unpack(bytes.fromhex(item["frame_hex"]))
                        item["frame_hex"] = chain.meter.BOUNDARY.pack(magic, phase, ns, seq, failures, 0).hex()
            out = chain.audit(data)
            self.assertEqual(out["consistent_cases"], [])
            self.assertIn("producer_role_mismatch", out["coverage_gaps"]["normal"])
            self.assertEqual(out["status"], "INCOMPLETE_EVIDENCE")

    def test_private_archive_requires_every_part(self):
        seed = records()
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()

            def write(name, value):
                path = root / name
                path.write_text(json.dumps(value))
                path.chmod(0o600)

            write("capture.json", seed["capture"])
            for name, record in seed["records"].items():
                for part, value in record.items():
                    write(name + "." + part + ".json", value)
            self.assertEqual(archive.review(root)["status"], "EXERCISE_ONLY")
            target = root / "normal.faults.json"
            target.unlink()
            self.assertEqual(archive.review(root)["missing_parts"], dict(normal=["faults"]))
            target.symlink_to(root / "timeout.faults.json")
            with self.assertRaises(OSError):
                archive.review(root)

    def test_order_missing_or_ambiguous(self):
        for problem in (
            "mark",
            "prefix",
            "terminal",
            "duplicate",
            "epoch",
            "boot",
            "credential",
            "unproved",
            "scale",
            "config",
            "fault",
            "receiver",
            "clock",
            "sequence",
        ):
            data = records()
            case = "partial_fill"
            record = data["records"][case]
            side, report = record["orders"], record["journal"]
            frames = side["frames"]
            if problem == "mark":
                frames.pop(-1)
            if problem == "prefix":
                frames.pop(1)
            if problem == "terminal":
                frames.pop(2)
            if problem == "duplicate":
                frames.insert(2, frames[1])
            if problem == "epoch":
                side["runner_epoch_digest"] = "9" * 64
            if problem == "boot":
                side["boot_domain"] = "0" * 64
            if problem == "credential":
                side["errors"] = 1
            if problem == "unproved":
                report["clean_slots"] = 37
            if problem == "scale":
                report["orders"][-1].update(requested_parts=2, filled_parts=2)
            if problem == "config":
                report["config_verified"] = False
            if problem == "fault":
                record["faults"].clear()
            if problem == "receiver":
                side["start_ns"] += 2
            if problem == "clock":
                frames[1]["received_ns"] -= 1
            if problem == "sequence":
                row = list(order.ORDER.unpack(bytes.fromhex(frames[1]["frame_hex"])))
                row[1] += 1
                frames[1]["frame_hex"] = order.ORDER.pack(*row).hex()
            result = chain.audit(data)
            self.assertNotIn(case, result["consistent_cases"], problem)
            self.assertEqual(len(result["consistent_cases"]), 4, problem)
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")

    def test_missing_and_duplicated_stops(self):
        data = records()
        rec = data["records"]
        rec.pop("normal")
        rec["timeout"]["orders"]["runner_epoch_digest"] = rec["lost_receipt"]["orders"]["runner_epoch_digest"]
        rec["timeout"]["meter"]["diagnostics"]["runner_epoch_digest"] = rec["timeout"]["orders"]["runner_epoch_digest"]
        rec["timeout"]["journal"]["runner_epoch_digest"] = rec["timeout"]["orders"]["runner_epoch_digest"]
        self.assertEqual(chain.audit(data)["consistent_cases"], ["rate_limit", "partial_fill"])

    def test_replayed_journal_or_mismatched_slot(self):
        data = records()
        rec = data["records"]
        rec["timeout"]["journal"]["sessions_digest"] = rec["normal"]["journal"]["sessions_digest"]
        rec["lost_receipt"]["journal"]["venue_buckets"][1]["hedge"] = "arcus"
        rec["rate_limit"]["journal"]["exit_ns"] += 1
        self.assertEqual(chain.audit(data)["consistent_cases"], ["partial_fill"])

    def test_private_data_never_echoed(self):
        data = records()
        data["records"]["normal"]["orders"]["frames"][1]["frame_hex"] = "sensitive"
        p = subprocess.run(
            [sys.executable, "-B", "-S", chain.__file__],
            text=True,
            capture_output=True,
            input=json.dumps(data),
            check=True,
        )
        self.assertNotIn("sensitive", p.stdout)
        self.assertNotIn("frame_hex", p.stdout)
        self.assertFalse(p.stderr)
        self.assertEqual(json.loads(p.stdout)["status"], "INCOMPLETE_EVIDENCE")

    def test_credentials_unknown_and_noncanonical_quantity(self):
        sender = Mock()
        token = wire.CRED.pack(123, 456, 1)
        good = order.MARK.pack(b"AE44", 100, 1)
        bad = order.ORDER.pack(b"AE43", 2, 100, 101, 2, 0, 0, 5, 4, 2)
        credentials = [(socket.SOL_SOCKET, 2, token)]
        with patch.dict(vars(socket), {"SCM_CREDENTIALS": 2}):
            for data, control, flags, pid in [
                (good, [], 0, 123),
                (good, credentials, 1, 123),
                (good, credentials, 0, 456),
                (bad, credentials, 0, 123),
            ]:
                sender.recvmsg.return_value = data, control, flags, None
                with self.assertRaises(ValueError):
                    order._receive(sender, pid, 456, 1)

    @unittest.skipUnless(sys.platform == "linux", "SCM_CREDENTIALS requires Linux")
    def test_linux_credential_attribution(self):
        with tempfile.TemporaryDirectory() as d:
            target = str(Path(d) / "receiver")
            with (
                socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as a,
                socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as b,
            ):
                a.setsockopt(socket.SOL_SOCKET, vars(socket)["SO_PASSCRED"], 1)
                a.bind(target)
                a.settimeout(1.0)
                start = time.monotonic_ns()
                b.sendto(order.MARK.pack(b"AE44", start, 1), target)
                self.assertEqual(order._receive(a, os.getpid(), os.getuid(), start)[1], 1)


if __name__ == "__main__":
    unittest.main()
