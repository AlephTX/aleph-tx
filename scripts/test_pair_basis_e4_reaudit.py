"""Synthetic independent collector frames and supervisor outcomes."""

import json
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
from pair_basis_e4_reaudit import SCHEMA, reaudit
from pair_basis_egress import FRAME
from pair_basis_stop_capacity import CASES
from pair_basis_stop_capture import NS_PER_MS, WINDOW_NS
from test_pair_basis_stop_capture import capture

INVENTORY = (("arcus", 2), ("arcus", 2), ("arcus", 40), ("hl", 2), ("hl", 20))


def _with_pool_reads(rows, *, recover_primary=False):
    result = []
    seen = set()
    for row in rows:
        if row.get("leg") == "primary" and row["venue"] == "arcus":
            at = row["ns"] - 40_000_000
            result.append(dict(ns=at, kind="runner", venue="arcus", weight=2, synthetic_pool=True))
            if row["slot"] in seen:
                # The second pair includes both inventory reads before it.
                for venue, weight in INVENTORY:
                    at += 1_000_000
                    result.append(dict(ns=at, kind="runner", venue=venue, weight=weight))
            seen.add(row["slot"])
        result.append(row)
    fault = next((i for i, r in enumerate(result) if r.get("fault") in ("lost_receipt", "timeout")), None)
    if fault is not None:
        # _arcus_gaps moves the synthetic gap from the hedge to its primary.
        # Reserve space for the reads before _time_order offsets both legs.
        if recover_primary:
            fault -= 1
        if result[fault]["leg"] == "primary":
            result[fault + 1]["ns"] += 4000
        at = result[fault]["ns"] + 2000
        result[fault + 1:fault + 1] = [
            dict(ns=at + 100 * i, kind="runner", venue=venue, weight=weight)
            for i, (venue, weight) in enumerate(INVENTORY, 1)
        ]
    return result


def bundle(*, paired_partial=False, pool_reads=False) -> dict:
    data = capture(separate_stops=True)
    windows = {}
    for case, trial in data["trials"].items():
        stop, end = trial["stop_ns"], trial["verified_ns"]
        trial["lifecycle_proofs"] = {}
        trial["arcus_subaccount_pools"] = {
            "order": dict(
                verified=True,
                verification_source="synthetic",
                window_ms=60000,
                limit=100,
                initial_available=100,
                external_used=0,
            )
        }
        trial["list_bound_proof"] = dict(
            verified=True, verification_source="synthetic", worst_case_weight_included=True
        )
        trial["history_billing"] = dict(
            verified=True, verification_source="synthetic", debit_timing_bound="conservative_attempt_and_receipt"
        )
        frames: list[dict[str, Any]] = []
        faults: list[dict[str, Any]] = []
        for stream in trial["streams"]:
            source = stream["source"]
            if case == "partial_fill" and source == 0:
                events = stream["events"]
                i = next(i for i, r in enumerate(events) if r.get("fault") == case)
                if paired_partial:
                    # In a live matched stop only a primary can trigger a
                    # residual pair. Confirm the exact first hedge first.
                    primary, hedge = events[i - 1:i + 1]
                    second = hedge["ns"] + 80_000_000
                    del hedge["fault"]
                    events[i + 1:i + 1] = [dict(primary, ns=second), dict(hedge, ns=second)]
                    primary["fault"] = case
                else:
                    rest = dict(events[i], ns=events[i]["ns"] + 100)
                    del rest["fault"]
                    events.insert(i + 1, rest)
            if not source and (case == "partial_fill" or pool_reads):
                events = stream["events"]
                if pool_reads:
                    events = stream["events"] = _with_pool_reads(events)
                for seq, row in enumerate(events, 1):
                    row["seq"] = seq
                stream["count"] = len(events)
            trial["lifecycle_proofs"][str(source)] = dict(
                producer_epoch=1,
                start_seq=1,
                end_seq=stream["count"],
                clean_exit_verified=True,
                idle_confirmed=False,
            )
            for row in stream["events"]:
                kind, ns, seq = row["kind"], row["ns"], row["seq"]
                hl = row["venue"] == "hl"
                if kind == "order":
                    code, value = (2, 1) if hl else (12, 0)
                elif kind == "final_cancel":
                    code, value = (1, 20) if hl else (5, 40)
                elif source:
                    code, value = 8, 0
                    row.update(history_rows=3, receipt_ns=ns + 1)
                    receipt = FRAME.pack(b"AE42", seq, ns + 1, code, 3)
                    frames.append(dict(source=source, received_ns=ns + 1, frame_hex=receipt.hex()))
                else:
                    code, value = (1, 2) if hl else (4, 2)
                    if pool_reads and kind == "runner" and ns >= stop:
                        value = row["weight"]
                        if not hl and value == 40:
                            code = 5
                row["weight"] = value
                if row.get("leg") == "primary":
                    row["terminal_proof_ms"] = (ns - stop) // NS_PER_MS
                raw = FRAME.pack(b"AE41", seq, ns, code, value)
                frames.append(dict(source=source, received_ns=ns, frame_hex=raw.hex()))
                if "fault" in row:
                    outcome = "http_429" if case == "rate_limit" else case
                    partial = case == "partial_fill"
                    proofs = [dict(seq=seq, terminal_ns=ns + 2, requested_parts=2, filled_parts=1 if partial else 2)]
                    if partial:
                        later = next(e for e in stream["events"] if e["seq"] > seq and e.get("slot") == row["slot"]
                                     and e.get("leg") == row["leg"])
                        proofs.append(dict(seq=later["seq"], terminal_ns=later["ns"] + 1,
                                           requested_parts=1, filled_parts=1))
                    observed = ns + (2 if partial and paired_partial else 1)
                    faults.append(dict(seq=seq, attempt_ns=ns, observed_ns=observed, outcome=outcome, terminals=proofs))
        windows[case] = dict(
            sources=[0, 1],
            start_ns=stop - WINDOW_NS,
            end_ns=end,
            errors=0,
            frames=sorted(frames, key=lambda f: f["received_ns"]),
            faults=faults,
        )
    return dict(schema=SCHEMA, capture=data, windows=windows)


class ReauditTests(unittest.TestCase):
    def test_real_parser_and_missing_trial(self):
        data = bundle()
        result = reaudit(data)
        self.assertEqual(result["status"], "EXERCISE_ONLY", result)
        self.assertEqual(result["consistent_cases"], list(CASES))
        self.assertFalse(result["provenance_verified"] or result["live_authorized"])
        data["capture"]["origin"] = "observed"  # Test stricter validation with synthetic inputs only.
        self.assertEqual(reaudit(data)["status"], "TRACES_CONSISTENT")
        del data["windows"]["timeout"]
        self.assertIn("missing_observation", reaudit(data)["coverage_gaps"]["timeout"])
        del data["capture"]["trials"]["timeout"]
        result = reaudit(data)
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual(result["missing_cases"], ["timeout"])

    def test_pool_wait_is_not_http_429_and_disputed_outcomes_are_not_accepted(self):
        for change in (dict(outcome="pool_empty"), dict(seq=1), dict(attempt_ns=1), dict(observed_ns=1)):
            data = bundle()
            data["windows"]["rate_limit"]["faults"][0].update(change)
            result = reaudit(data)
            self.assertIn("fault_witness_mismatch", result["coverage_gaps"]["rate_limit"])
            self.assertNotIn("rate_limit", result["consistent_cases"])
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")

    def test_terminals_bound_to_exact_disputed_orders(self):
        for case, change in (
            ("partial_fill", dict(filled_parts=2)),
            ("partial_fill", dict(terminal_ns=1)),
            ("partial_fill", dict(terminal_ns=630_000_000_000)),
            ("partial_fill", dict(seq=1)),
            ("timeout", dict(filled_parts=0)),
            ("rate_limit", dict(filled_parts=0)),
            ("lost_receipt", dict(requested_parts=3)),
        ):
            data = bundle()
            data["windows"][case]["faults"][0]["terminals"][0].update(change)
            self.assertIn("fault_witness_mismatch", reaudit(data)["coverage_gaps"][case])
        data = bundle()
        data["windows"]["partial_fill"]["faults"][0]["terminals"].pop()
        data["windows"]["rate_limit"]["faults"][0].pop("terminals")
        data["windows"]["timeout"]["faults"][0]["observed_ns"] += 10
        self.assertEqual(reaudit(data)["consistent_cases"], ["normal", "lost_receipt"])

    def test_corruption_truncated_tail_and_receiver_errors(self):
        for tamper in ("receipt", "tail", "collector", "duplicate", "source"):
            data = bundle()
            window = data["windows"]["normal"]
            frames = window["frames"]
            if tamper == "receipt":
                del frames[1]
            elif tamper == "tail":
                frames.pop()
            elif tamper == "collector":
                window["errors"] = 1
            elif tamper == "source":
                frames[0]["source"] = 2
            else:
                frames.append(frames[-1])
            result = reaudit(data)
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE", tamper)
            self.assertNotIn("normal", result["consistent_cases"])

    def test_cli_no_frame_or_identity_leaks(self):
        cmd = [sys.executable, "-B", "-S", str(Path(__file__).with_name("pair_basis_e4_reaudit.py"))]
        data = bundle()
        good = subprocess.run(cmd, input=json.dumps(data), text=True, capture_output=True, check=True)
        self.assertEqual(json.loads(good.stdout), reaudit(data))
        self.assertNotIn("frame_hex", good.stdout)
        data["windows"]["timeout"]["frames"][0]["frame_hex"] = "omit-private-details"
        bad = subprocess.run(cmd, input=json.dumps(data), text=True, capture_output=True)
        self.assertEqual((bad.returncode, json.loads(bad.stdout), bad.stderr), (2, {"status": "invalid_evidence"}, ""))


if __name__ == "__main__":
    unittest.main()
