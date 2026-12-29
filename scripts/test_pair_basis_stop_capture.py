"""Exercise the same-host recorder with synthetic attempts, never private traffic."""

import copy
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from pair_basis_stop_capture import NS_PER_MS, WINDOW_NS, AttemptRecorder, audit_capture
from test_pair_basis_stop_capacity import synthetic

STOP = 2 * WINDOW_NS


def capture(*, separate_stops: bool = False) -> dict:
    data = synthetic()
    for index, trial in enumerate(data["trials"].values()):
        # Use the real capture API with a controlled clock and independent streams.
        stop = STOP + index * 2 * WINDOW_NS if separate_stops else STOP
        clock = [stop - WINDOW_NS]
        streams = [AttemptRecorder(i, clock=lambda c=clock: c[0]) for i in range(2)]
        for raw in trial.pop("attempts"):
            clock[0] = stop + raw.pop("offset_ms") * NS_PER_MS
            source = int(raw["kind"] == "external")
            streams[source].record(**raw)
        clock[0] = stop + trial.pop("verification_finished_ms") * NS_PER_MS
        del trial["attempts_complete"], trial["shared_ip_complete"]
        summary = dict(trial)
        trial.clear()
        trial.update(stop_ns=stop, verified_ns=clock[0], streams=[s.finish() for s in streams],
                     summary=summary, same_clock_verified=True, roster_verified=True)
    return dict(schema="pair_basis_stop_capture_v1", sources=[0, 1], origin="exercise", trials=data["trials"])


class CaptureTests(unittest.TestCase):
    def test_observed_requires_exact_producer_lifecycles_including_idle_sources(self):
        data = capture(separate_stops=True)
        data["origin"] = "observed"
        missing = audit_capture(data)
        self.assertEqual(missing["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("lifecycle_unverified", missing["coverage_gaps"]["normal"])

        # Include a declared idle source. JSON keys are strings, while the
        # in-memory emitter can also supply integer source IDs.
        data["sources"].append(2)
        for trial in data["trials"].values():
            stop = trial["stop_ns"]
            trial["streams"].append(dict(source=2, start_ns=stop - WINDOW_NS, end_ns=trial["verified_ns"],
                                         count=0, events=[]))
            for row in trial["streams"][0]["events"]:
                if row.get("leg") == "primary":
                    row["terminal_proof_ms"] = (row["ns"] - stop) // NS_PER_MS
            trial["lifecycle_proofs"] = {
                str(stream["source"]): dict(producer_epoch=1, start_seq=1, end_seq=stream["count"],
                                            clean_exit_verified=True, idle_confirmed=stream["count"] == 0)
                for stream in trial["streams"]
            }
        result = audit_capture(data)
        self.assertEqual(result["status"], "TRACES_CONSISTENT")
        self.assertFalse(result["live_authorized"])
        # Relative timelines and sequence numbers may repeat across stops.
        # Changing an endpoint and the claimed epoch cannot separate reused writes.
        reused = copy.deepcopy(data)
        clone = copy.deepcopy(data["trials"]["normal"])
        clone["verified_ns"] -= 1
        clone["lifecycle_proofs"]["0"]["producer_epoch"] += 1
        next(r for r in clone["streams"][0]["events"] if r.get("leg") == "primary")["fault"] = "timeout"
        reused["trials"]["timeout"] = clone
        result = audit_capture(reused)
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual({k for k, v in result["coverage_gaps"].items() if "reused_observation" in v},
                         {"normal", "timeout"})
        # A zero summary counter cannot replace actual evidence on the leg.
        no_proof = copy.deepcopy(data)
        primary = next(row for row in no_proof["trials"]["normal"]["streams"][0]["events"]
                       if row.get("leg") == "primary")
        del primary["terminal_proof_ms"]
        report = audit_capture(no_proof)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("missing_primary_proof", report["coverage_gaps"]["normal"])
        for name, change in (
            ("missing_source", lambda p: p.pop("1")),
            ("duplicate_alias", lambda p: p.update({0: p["0"]})),
            ("boolean_alias", lambda p: p.update({False: p.pop("0")})),
            ("extra_idle", lambda p: p.update({"3": p["2"]})),
            ("active_claims_idle", lambda p: p["0"].update(idle_confirmed=True)),
            ("idle_not_confirmed", lambda p: p["2"].pop("idle_confirmed")),
            ("idle_forged_start", lambda p: p["2"].update(start_seq=7)),
            ("bad_epoch", lambda p: p["1"].update(producer_epoch=0)),
            ("lost_tail", lambda p: p["1"].update(end_seq=2)),
            ("unclean_exit", lambda p: p["0"].update(clean_exit_verified=False)),
        ):
            with self.subTest(name=name):
                altered = copy.deepcopy(data)
                change(altered["trials"]["normal"]["lifecycle_proofs"])
                report = audit_capture(altered)
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                self.assertIn("lifecycle_unverified", report["coverage_gaps"]["normal"])

    def test_complete_exercise_is_not_measured_load(self):
        result = audit_capture(capture())
        self.assertEqual(result["status"], "EXERCISE_ONLY")
        self.assertFalse(result["live_authorized"])
        self.assertEqual(result["results"]["normal"]["peak_weight"]["hl"], 700)
        self.assertTrue(all(not gaps for gaps in result["coverage_gaps"].values()))

    def test_missing_incomplete_or_unsynchronized_stream_blocks(self):
        seed = capture()
        for change, gap in (
            (lambda t: t["streams"].pop(), "source_mismatch"),
            (lambda t: t.update(roster_verified=False), "roster_unverified"),
            (lambda t: t.update(same_clock_verified=False), "clock_unverified"),
            (lambda t: t["streams"][1].update(end_ns=t["verified_ns"] - 1), "short_window"),
            (lambda t: t["streams"][0].update(start_ns=STOP - WINDOW_NS + 1), "short_window"),
            (lambda t: t["streams"][0]["events"][2].update(seq=2), "sequence_gap"),
            (lambda t: t["streams"][1].update(count=2), "count_mismatch"),
        ):
            with self.subTest(gap=gap):
                data = copy.deepcopy(seed)
                change(data["trials"]["timeout"])
                result = audit_capture(data)
                self.assertIn(gap, result["coverage_gaps"]["timeout"])
                self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")

    def test_no_double_counted_source_or_clock_regression(self):
        data = capture()
        streams = data["trials"]["normal"]["streams"]
        streams.append(streams[0])
        with self.assertRaisesRegex(ValueError, "duplicate_stream"):
            audit_capture(data)
        streams.pop()
        streams[0]["events"][2]["ns"] -= 1
        with self.assertRaisesRegex(ValueError, "clock_discontinuity"):
            audit_capture(data)

    def test_retries_at_the_same_time_are_charged_and_overflow_is_visible(self):
        data = capture()
        trial = data["trials"]["rate_limit"]
        ns = STOP - WINDOW_NS
        recorder = AttemptRecorder(1, clock=lambda: ns, capacity=2)
        recorder.record("hl", 600, "external")
        recorder.record("hl", 600, "external")
        recorder.record("hl", 600, "external")
        ns = trial["verified_ns"]
        trial["streams"][1] = recorder.finish()
        result = audit_capture(data)
        self.assertIn("shared_limit", result["results"]["rate_limit"]["gaps"])
        self.assertIn("count_mismatch", result["coverage_gaps"]["rate_limit"])
        with self.assertRaisesRegex(ValueError, "closed_capture"):
            recorder.record("hl", 1, "external")

    def test_drop_out_of_window_external_calls_and_reject_late_runner_writes(self):
        data = capture()
        trial = data["trials"]["normal"]
        s = trial["streams"][1]
        s["start_ns"] -= 1
        s["events"][0]["ns"] -= 1
        self.assertLess(audit_capture(data)["results"]["normal"]["peak_weight"]["hl"], 700)
        s = trial["streams"][0]
        s["end_ns"] += 1
        s["events"].append(dict(s["events"][1], ns=s["end_ns"], seq=s["count"] + 1))
        s["count"] += 1
        self.assertIn("late_runner_attempt", audit_capture(data)["coverage_gaps"]["normal"])

    def test_no_unclassified_fields_or_false_roles(self):
        data = capture()
        row = data["trials"]["lost_receipt"]["streams"][1]["events"][0]
        row["payload"] = "synthetic"
        with self.assertRaisesRegex(ValueError, "unexpected_attempt_fields"):
            audit_capture(data)
        del row["payload"]
        row["kind"] = "runner"
        with self.assertRaises(ValueError):
            audit_capture(data)

    def test_no_observed_status_without_all_cases(self):
        data = capture()
        data["origin"] = "observed"
        del data["trials"]["partial_fill"]
        result = audit_capture(data)
        self.assertEqual(result["missing_cases"], ["partial_fill"])
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(result["live_authorized"])

    def test_zero_ip_weight_allowed_only_for_arcus_pools_and_unpriced_external(self):
        ns = STOP
        rec = AttemptRecorder(0, clock=lambda: ns)
        rec.record("arcus", 0, "order", slot=15, leg="primary")
        rec.record("arcus", 0, "final_cancel")
        rec.record("hl", 0, "runner")
        for venue, kind, slot, leg in (
            ("hl", "order", 0, "primary"),
            ("hl", "final_cancel", None, None),
            ("hl", "final_verify", None, None),
            ("arcus", "final_verify", None, None),
        ):
            with self.assertRaisesRegex(ValueError, "non_positive_ip_weight"):
                rec.record(venue, 0, kind, slot=slot, leg=leg)
        ext = AttemptRecorder(1, clock=lambda: ns)
        ext.record("hl", 0, "external")
        ext.record("arcus", 0, "external")
