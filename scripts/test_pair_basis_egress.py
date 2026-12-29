"""Synthetic sockets only. No production units, process IDs or account snapshots."""

import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_egress as wire
import pair_basis_egress_checks as checks
import pair_basis_egress_history as history
import pair_basis_egress_sample as sample
from test_pair_basis_stop_capture import capture

NAMES = {("/synthetic", 71): "one", ("/synthetic", 72): "two"}
ROW = "dummy pid=71, sk:abc cgroup:/synthetic bytes_sent:10"
START = 10_000_000_000


def data(seq=1, offset=0, code=1, cost=2):
    return wire.FRAME.pack(b"AE41", seq, START + offset, code, cost)


class Sampler(unittest.TestCase):
    def test_maintenance_requires_inactive_success_and_full_external_roster(self):
        def show(*args):
            if "list-units" in args:
                return "\n".join(f"{unit}.service loaded active running" for unit in sample.UNITS[1:])
            if args[-1] == "aleph-tx-pair-basis.service":
                return "ActiveState=inactive\nSubState=dead\nResult=success\nMainPID=0\nRestart=no"
            return f"ControlGroup=/system.slice/{args[-1]}\nInvocationID={'1' * 32}\nMainPID=7"

        with patch.object(sample, "command", side_effect=show):
            self.assertEqual(set(sample.inventory(maintenance=True)), set(sample.UNITS[1:]))
            with self.assertRaisesRegex(ValueError, "service set changed"):
                sample.inventory()
        for change in ("MainPID=1", "Result=failed", "ActiveState=active", "Restart=always"):
            query = show("aleph-tx-pair-basis.service").splitlines()
            invalid = "\n".join(x if x.split("=")[0] != change.split("=")[0] else change for x in query)
            with patch.object(sample, "command", return_value=invalid), self.assertRaisesRegex(ValueError, "stopped"):
                sample.inventory(maintenance=True)

    def test_ambiguous_or_missing_socket_attribution(self):
        rows = (ROW, ROW + " pid=72", ROW.replace("pid=71", "pid=1"), "raw sensitive")
        self.assertEqual(sample.counters("\n".join(rows), NAMES), ({("one", "abc"): 10}, 3))
        with self.assertRaises(ValueError):
            sample.counters(ROW + "\n" + ROW, NAMES)
        self.assertNotIn("sensitive", json.dumps(sample.failure(ValueError("sensitive"))))

    def test_baselines_socket_churn_resets_and_no_foreign_output(self):
        with patch.object(sample, "inventory", return_value={}), patch.object(sample, "members", return_value=NAMES), \
                patch.object(sample, "command", side_effect=[ROW, ROW.replace(":10", ":35"), ROW, ""]), \
                patch.object(sample, "monitor_stamps", return_value={"Arcus": ("private", "ready")}), \
                patch.object(sample.time, "monotonic", side_effect=[0, 0, 0, 2, 2, 4, 4, 6, 6]), \
                patch.object(sample.time, "sleep"):
            result = sample.sample(6)
        self.assertEqual(result["processes"], {"one": [3, 1, 25], "two": [0, 0, 0]})
        self.assertEqual(result["counter_resets"], 1)
        self.assertEqual(result["missing_monitor_polls"], 1)
        self.assertEqual(result["socket_disappearances"], 1)
        self.assertEqual(result["sampled_peak_bytes_60s"]["one"], 25)
        self.assertFalse(result["shared_ip_complete"])
        for raw in ("private", "pid", "abc", "synthetic"):
            self.assertNotIn(raw, json.dumps(result))

    def test_restart_interrupts_observation(self):
        with patch.object(sample, "inventory", return_value={}), \
                patch.object(sample, "members", side_effect=[NAMES, {}]):
            with self.assertRaisesRegex(ValueError, "process roster changed"):
                sample.sample(2)


class WireTests(unittest.TestCase):
    def test_history_sensitivity_replays_simultaneous_attempts_only(self):
        rows = [(START, "x", 1, 60), (START + wire.WINDOW + 1_000_000, "x", 8, 0),
                (START + wire.WINDOW + 1_000_000, "x", 1, 60),
                (START + 1_000_000, "y", 10, 0), (START + wire.WINDOW + 1_000_000, "y", 4, 20)]
        sensitivity = wire.replay_history_burst(rows)
        self.assertEqual(sensitivity["mode"], "ASSUMED_ROW_COUNTS")
        self.assertEqual(sensitivity["modeled_peak"]["lower"], {"hl": 80, "arcus": 41})
        self.assertEqual(sensitivity["modeled_peak"]["upper"], {"hl": 81, "arcus": 41})
        self.assertFalse(sensitivity["live_authorized"])
        with self.assertRaises(ValueError):
            wire.replay_history_burst([*rows, (START, "z", 5, 40)])

    def test_zero_ip_cost_cannot_clear_unverified_subaccount_limits(self):
        obs = wire.Observation(NAMES, START)
        for i, code in enumerate((12, 12, 13, 14, 15, 6), 1):
            obs.accept(71, data(i, i, code, 0), START + 12)
        result = obs.summary(START + wire.WINDOW)
        self.assertEqual(result["arcus_pool_attempts"], dict(order=2, cancel=1001, schedule_calls=1))
        self.assertEqual(result["errors"], dict(unverified_subaccount_pool=5, unpriced_or_bounded=1))
        self.assertEqual(result["unresolved_attempts_peak_60s"], {"arcus": 1})
        self.assertFalse(result["live_authorized"])

    def test_funding_receipts_follow_attempts_not_response_order(self):
        obs = wire.Observation(NAMES, START)
        now = START + 12
        for pid, seq, code in ((71, 1, 8), (71, 2, 8), (72, 1, 10)):
            obs.accept(pid, data(seq, seq, code, 0), now)
        for pid, seq, code, rows in ((72, 1, 10, 24), (71, 2, 8, 3)):
            obs.accept(pid, wire.FRAME.pack(b"AE42", seq, now, code, rows), now)
        obs.accept(71, data(3, 12, 1, 2), now)
        result = obs.summary(START + wire.WINDOW)
        self.assertEqual(result["received"], 4)
        self.assertEqual(result["history_missing_receipts"], 1)
        self.assertEqual(result["errors"], {"unpriced_or_bounded": 3})
        self.assertEqual(result["fixed_weight_peak_60s"], {"hl": 2})
        self.assertEqual(result["history_totals"]["arcus"], dict(responses=1, weight_min=21, weight_max=21,
                                                                 rounding_unconfirmed=0))
        self.assertEqual(result["history_totals"]["hl"], dict(responses=1, weight_min=20, weight_max=21,
                                                              rounding_unconfirmed=1))
        self.assertFalse(result["live_authorized"])

    def test_history_peak_includes_mixed_debit_times_before_final_sweep(self):
        obs = wire.Observation(NAMES, START)
        end = START + wire.WINDOW + 2_000_000
        proof = dict(verified=True, verification_source="synthetic",
                     debit_timing_bound="conservative_attempt_and_receipt")
        obs.accept(71, data(1, 0, 8, 0), end)
        obs.accept(71, wire.FRAME.pack(b"AE42", 1, START + 1_000_000, 8, 3), end)
        for seq, cost in enumerate([60] * 17 + [20], 2):
            obs.accept(71, data(seq, 1_000_000, 1, cost), end)
        obs.accept(71, data(20, wire.WINDOW + 1_000_000, 8, 0), end)
        obs.accept(71, wire.FRAME.pack(b"AE42", 20, end, 8, 3), end)
        # The final phase starts one nanosecond after the second attempt.
        report = obs.summary(end, history_evidence=proof, final_start_ns=START + wire.WINDOW + 1_000_001)
        self.assertEqual(report["errors"], {})
        self.assertEqual(report["fixed_weight_peak_60s"], {"hl": 1040 + 21 + 21})
        self.assertEqual(report["reserve_exceeded_pre_final"], ["hl"])

    def test_reject_unmatched_duplicate_malformed_and_late_history_receipts(self):
        obs = wire.Observation(NAMES, START)
        now = START + 12
        obs.accept(71, data(1, 5, 10, 0), now)
        for pid, seq, ns, code, rows in ((72, 1, 6, 10, 2), (71, 2, 6, 10, 0), (71, 1, 6, 8, 0),
                                         (71, 1, 4, 10, 0), (71, 1, 13, 10, 2), (71, 1, 6, 10, 1001),
                                         (71, 1, 6, 10, 0), (71, 1, 7, 10, 24)):
            obs.accept(pid, wire.FRAME.pack(b"AE42", seq, START + ns, code, rows), now)
        self.assertEqual(obs.summary(now)["errors"]["invalid_history_receipt"], 7)
        self.assertEqual(obs.summary(now)["history_totals"]["arcus"]["weight_max"], 20)
        self.assertEqual(obs.summary(START + 5)["errors"]["receipt_after_window"], 1)
        self.assertEqual(obs.summary(START + 5)["history_missing_receipts"], 1)

    def test_row_charge_boundaries_and_aggregate_only(self):
        for n in (0, 1, 3, 19, 20, 21, 24, 999, 1000):
            self.assertEqual(history.charge("arcus", n), (20 + n // 20,) * 2)
            self.assertEqual(history.charge("hl", n), (20 + n // 20, 20 + (n + 19) // 20))
        for bad in json.loads("[true,-1,1001,3.0]"):
            with self.assertRaises(ValueError):
                history.charge("hl", bad)
        streams = ("rwa", "crypto")
        counts = {"aleph-perp-capture-" + k + "/child-1": {"hl_history": 1, "arcus_history": 2}
                  for k in streams}
        histograms = {k + "_" + v: {str(n): m} for k in streams for v, n, m in
                      (("hl", 3, 1), ("arcus", 24, 2))}
        meter = dict(processes=counts, schema="pair_basis_egress_v1", duration_ms=61_000,
                     errors={"runner_not_observed": 1})
        archive = dict(response_histograms=histograms, near_boundary={}, elapsed_ms=62_000, unique_public_responses=6)
        sample_data = dict(observation=meter, responses=archive)
        review = history.audit_history(sample_data)
        self.assertEqual(review["history"]["arcus"]["weight_max"], 84)
        self.assertFalse(review["individual_attempts_verified"])
        self.assertFalse(review["live_authorized"])
        for error in ("roster_change", "overflow", "clock_or_order", "sequence_gap_or_reordering"):
            with self.assertRaisesRegex(ValueError, "invalid_sample"):
                history.audit_history(dict(observation=meter | {"errors": {error: 1}}, responses=archive))
        # Non-child-1 process labels (e.g. during rotation when another child holds a lower PID) must aggregate.
        shifted = {k.replace("/child-1", "/child-2"): v for k, v in counts.items()}
        review_shifted = history.audit_history(dict(observation=meter | {"processes": shifted}, responses=archive))
        self.assertEqual(review_shifted["history"]["arcus"]["weight_max"], 84)
        for fields in (dict(near_boundary={"hl": 1}), dict(elapsed_ms=60000), dict(unique_public_responses=7)):
            with self.assertRaises(ValueError):
                history.audit_history(dict(observation=meter, responses=archive | fields))
        histograms["rwa_hl"]["3"] = 2
        with self.assertRaisesRegex(ValueError, "count_mismatch"):
            history.audit_history(sample_data)

    def test_independent_tail_loss_cannot_hide_behind_contiguous_sequences(self):
        data_set = capture()
        trial = data_set["trials"]["normal"]
        roles = {"one": 0, "two": 1}
        # A deliberately incomplete stop. The counter cross-check itself
        # should distinguish an intact pair of streams from a lost tail.
        obs = wire.Observation(NAMES, trial["stop_ns"] - wire.WINDOW)
        end = trial["verified_ns"]
        for i, stream in enumerate(trial["streams"]):
            stream["events"] = []
            stream["count"] = 2
            for seq in (1, 2):
                ns = end - 2 + seq
                kind = "external" if i else "runner"
                stream["events"].append(dict(seq=seq, ns=ns, kind=kind, venue="hl", weight=2))
                obs.accept(71 + i, wire.FRAME.pack(b"AE41", seq, ns, 1, 2), end)
        windows = {"normal": (obs, end)}
        result = wire.audit_observations(data_set, roles, windows)
        self.assertEqual(result["coverage_gaps"]["normal"], [])
        self.assertIn("missing_observation", result["coverage_gaps"]["timeout"])
        obs.rows.pop()  # No following frame to expose the missing sequence.
        result = wire.audit_observations(data_set, roles, windows)
        self.assertIn("attempt_mismatch", result["coverage_gaps"]["normal"])
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        with self.assertRaises(ValueError):
            wire.audit_observations(data_set, {"one": 0, "two": 0}, windows)

    def test_no_observed_pass_based_on_synthetic_streams_alone(self):
        data_set = capture()
        data_set["origin"] = "observed"
        result = wire.audit_observations(data_set, {"one": 0, "two": 1}, {})
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        self.assertTrue(all("missing_observation" in gap for gap in result["coverage_gaps"].values()))

    def test_merge_inclusive_window_and_non_authorization(self):
        obs = wire.Observation(NAMES, START)
        end = START + wire.WINDOW + 1_000_000
        obs.accept(71, data(1, wire.WINDOW), end)
        obs.accept(72, data(1, 0, 1, 20), end)
        obs.accept(71, data(2, wire.WINDOW + 1_000_000), end)
        report = obs.summary(end)
        self.assertEqual(report["fixed_weight_peak_60s"], {"hl": 22})
        self.assertEqual(report["errors"], {})
        self.assertFalse(report["live_authorized"])
        self.assertFalse(report["attempts_complete"])
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")

    def test_per_source_loss_bounds_unpriced_and_skew(self):
        obs = wire.Observation(NAMES, START, capacity=4)
        now = START + 5
        obs.accept(71, data(2, 1, 5, 40), now)
        obs.accept(71, data(3, 2, 8, 0), now)
        obs.accept(71, data(4, 0), now)
        obs.accept(71, data(4, 6), now)
        obs.accept(71, data(4, 3, 6, 0), now)
        obs.accept(71, data(5, 4, 4, 2), now)
        obs.accept(71, data(6, 5, 4, 2), now)
        report = obs.summary(now)
        self.assertEqual(report["no_frames"], ["two"])
        self.assertEqual(report["fixed_weight_peak_60s"], {"arcus": 2})
        self.assertEqual(report["errors"], dict(short_window=1, unpriced_or_bounded=3, overflow=1,
                                               missing_prefix=1, clock_or_order=2))
        self.assertEqual(report["unresolved_attempts_peak_60s"], {"hl": 1, "arcus": 2})

    def test_prefix_and_later_loss_stay_distinct_with_inclusive_unresolved_window(self):
        obs = wire.Observation(NAMES, START)
        end = START + wire.WINDOW + 1_000_000
        for seq, offset in ((10, 0), (12, wire.WINDOW), (13, wire.WINDOW + 1_000_000)):
            obs.accept(71, data(seq, offset, 5, 40), end)
        obs.accept(72, data(1, wire.WINDOW, 4, 20), end)
        report = obs.summary(end)
        self.assertEqual(report["errors"], dict(missing_prefix=1, sequence_gap_or_reordering=1,
                                               unpriced_or_bounded=3))
        self.assertEqual(report["unresolved_attempts_peak_60s"], {"arcus": 2})
        self.assertEqual(report["fixed_weight_peak_60s"], {"arcus": 20})

    def test_invalid_source_or_forged_weight_and_overload(self):
        obs = wire.Observation(NAMES, START)
        obs.accept(73, data(), START)
        obs.accept(71, b"private", START)
        obs.accept(71, data(cost=1), START)
        obs.accept(71, data(code=11), START)
        for seq in range(1, 19):
            obs.accept(71, data(seq, cost=60), START)
        report = obs.summary(START + wire.WINDOW)
        self.assertEqual(report["reserve_exceeded_by_fixed_only"], ["hl"])
        self.assertEqual(report["errors"], {"invalid_frame": 2, "unattributed_or_truncated": 2})
        self.assertNotIn("private", json.dumps(report))

    def test_duplicate_or_regressed_seq_does_not_regress_state_or_double_count(self):
        obs = wire.Observation(NAMES, START)
        end = START + wire.WINDOW
        obs.accept(71, data(1, 0, 1, 20), end)
        obs.accept(71, data(3, 1, 1, 20), end)
        # Out-of-order / duplicate sequence must NOT regress last_seq or double-count weight.
        obs.accept(71, data(2, 2, 1, 20), end)
        obs.accept(71, data(3, 3, 1, 20), end)
        obs.accept(71, data(4, 4, 1, 20), end)
        report = obs.summary(end)
        self.assertEqual(report["received"], 3)
        self.assertEqual(report["fixed_weight_peak_60s"], {"hl": 60})
        self.assertEqual(report["errors"], {"sequence_gap_or_reordering": 3})

    def test_post_window_frames_do_not_inflate_sources_or_missing_receipts(self):
        obs = wire.Observation(NAMES, START)
        end = START + wire.WINDOW
        obs.accept(71, data(1, wire.WINDOW + 1_000_000, 8, 0), end + 2_000_000)
        report = obs.summary(end)
        self.assertEqual(report["errors"], {"after_window": 1})
        self.assertEqual(report["processes"]["one"], {})
        self.assertEqual(report["no_frames"], ["one", "two"])
        self.assertEqual(report["history_missing_receipts"], 0)

    def test_clock_rejected_frame_does_not_double_fault_sequence(self):
        obs = wire.Observation(NAMES, START)
        end = START + wire.WINDOW
        obs.accept(71, data(1, 10, 1, 2), end)
        # Out-of-window timestamp AND skipped sequence: must record clock_or_order only.
        obs.accept(71, data(5, 5, 1, 2), end)
        obs.accept(71, data(5, wire.WINDOW + 1, 1, 2), end)
        obs.accept(71, data(2, 11, 1, 2), end)
        report = obs.summary(end)
        self.assertEqual(report["received"], 2)
        self.assertEqual(report["errors"], {"clock_or_order": 2})

    def test_real_wire_arcus_pools_and_flat_final_cancel_cross_check_cleanly(self):
        data_set = capture()
        trial = data_set["trials"]["normal"]
        roles = {"one": 0, "two": 1}
        start = trial["stop_ns"] - wire.WINDOW
        end = trial["verified_ns"]
        obs = wire.Observation(NAMES, start)
        runner_events = []
        external_events = [
            dict(seq=1, ns=start + 1_000_000, kind="external", venue="hl", weight=0),
            dict(seq=2, ns=start + 2_000_000, kind="external", venue="arcus", weight=0),
        ]
        obs.accept(72, wire.FRAME.pack(b"AE41", 1, start + 1_000_000, 8, 0), end)
        obs.accept(72, wire.FRAME.pack(b"AE41", 2, start + 2_000_000, 10, 0), end)
        seq = 0
        for i in range(38):
            ns_p = trial["stop_ns"] + i * 100_000_000
            ns_h = ns_p + 1_000_000
            if i < 15:
                seq += 1
                runner_events.append(dict(seq=seq, ns=ns_p, kind="order", venue="hl", weight=1, slot=i, leg="primary"))
                obs.accept(71, wire.FRAME.pack(b"AE41", seq, ns_p, 2, 1), end)
            else:
                seq += 1
                runner_events.append(
                    dict(seq=seq, ns=ns_p, kind="order", venue="arcus", weight=0, slot=i, leg="primary")
                )
                obs.accept(71, wire.FRAME.pack(b"AE41", seq, ns_p, 12, 0), end)
            seq += 1
            runner_events.append(dict(seq=seq, ns=ns_h, kind="order", venue="hl", weight=1, slot=i, leg="hedge"))
            obs.accept(71, wire.FRAME.pack(b"AE41", seq, ns_h, 2, 1), end)
        # Flat final_cancel emits only openOrders list checks (HL code=1 weight=20, Arcus code=5 weight=40).
        fc_ns = trial["stop_ns"] + 30_000_000_000
        for kind, venue, code, weight, dt in (
            ("final_cancel", "hl", 1, 20, 0),
            ("final_cancel", "arcus", 5, 40, 1_000_000),
            ("final_verify", "hl", 1, 2, 2_000_000),
            ("final_verify", "arcus", 4, 2, 3_000_000),
        ):
            seq += 1
            runner_events.append(dict(seq=seq, ns=fc_ns + dt, kind=kind, venue=venue, weight=weight))
            obs.accept(71, wire.FRAME.pack(b"AE41", seq, fc_ns + dt, code, weight), end)
        trial["streams"][0].update(count=len(runner_events), events=runner_events)
        trial["streams"][1].update(count=len(external_events), events=external_events)

        result = wire.audit_observations(data_set, roles, {"normal": (obs, end)})
        gaps = set(result["coverage_gaps"]["normal"])
        self.assertEqual(gaps, {"unpriced_or_bounded", "unverified_subaccount_pool"})
        self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(result["live_authorized"])

        # A late runner attempt after verified_ns (omitted from trial streams) must fail closed.
        late_ns = end + 1_000_000
        obs.accept(71, wire.FRAME.pack(b"AE41", seq + 1, late_ns, 2, 1), late_ns)
        late_result = wire.audit_observations(data_set, roles, {"normal": (obs, late_ns)})
        self.assertIn("late_runner_attempt", late_result["coverage_gaps"]["normal"])

    def test_audit_observations_rejects_mismatched_order_and_final_cancel_codes(self):
        data_set = capture()
        trial = data_set["trials"]["normal"]
        roles = {"one": 0, "two": 1}
        start = trial["stop_ns"] - wire.WINDOW
        end = trial["verified_ns"]
        # Case 1: Arcus order paired with a cancel frame (code=13) must fail missing_action.
        obs_cancel = wire.Observation(NAMES, start)
        ns = trial["stop_ns"] + 1_000_000
        trial["streams"][0].update(
            count=1,
            events=[dict(seq=1, ns=ns, kind="order", venue="arcus", weight=0, slot=15, leg="primary")],
        )
        trial["streams"][1].update(count=0, events=[])
        obs_cancel.accept(71, wire.FRAME.pack(b"AE41", 1, ns, 13, 0), end)
        res1 = wire.audit_observations(data_set, roles, {"normal": (obs_cancel, end)})
        self.assertIn("missing_action", res1["coverage_gaps"]["normal"])

        # Case 2: HL final_cancel paired with l2Book (code=1 weight=2) must fail missing_action.
        obs_book = wire.Observation(NAMES, start)
        trial["streams"][0].update(
            count=1,
            events=[dict(seq=1, ns=ns, kind="final_cancel", venue="hl", weight=2)],
        )
        obs_book.accept(71, wire.FRAME.pack(b"AE41", 1, ns, 1, 2), end)
        res2 = wire.audit_observations(data_set, roles, {"normal": (obs_book, end)})
        self.assertIn("missing_action", res2["coverage_gaps"]["normal"])

        # Case 3: Arcus final_cancel paired with /v1/orders or /v1/fills (code=5 weight=70) must fail missing_action.
        obs_hist = wire.Observation(NAMES, start)
        trial["streams"][0].update(
            count=1,
            events=[dict(seq=1, ns=ns, kind="final_cancel", venue="arcus", weight=70)],
        )
        obs_hist.accept(71, wire.FRAME.pack(b"AE41", 1, ns, 5, 70), end)
        res3 = wire.audit_observations(data_set, roles, {"normal": (obs_hist, end)})
        self.assertIn("missing_action", res3["coverage_gaps"]["normal"])


class ReadOnlyChecks(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        for name in ("aleph-matrix", "aleph-depth"):
            (self.root / name).write_bytes(b"feed")
        for item in (patch.object(checks, "FEED", self.root), patch.object(checks, "LOCKS", self.root),
                     patch.object(checks, "check_runner_stopped")):
            item.start()
            self.addCleanup(item.stop)

    def test_busy_and_inclusive_cooldown_across_phases(self):
        with patch.object(checks.time, "monotonic_ns", return_value=START):
            with checks.maintenance_window("shadow"):
                with self.assertRaises(BlockingIOError), checks.maintenance_window("preflight"):
                    self.fail("overlap")
        with patch.object(checks.time, "monotonic_ns", return_value=START + wire.WINDOW + 999_999):
            with self.assertRaisesRegex(ValueError, "busy"), checks.maintenance_window("preflight"):
                self.fail("inclusive boundary")
        with patch.object(checks.time, "monotonic_ns", return_value=START + wire.WINDOW + 1_000_000):
            with checks.maintenance_window("preflight"):
                pass

    def test_failed_child_and_missing_feed_block_reentry(self):
        feed = self.root / "aleph-depth"
        feed.write_bytes(b"")
        with self.assertRaisesRegex(ValueError, "feed_unreadable"), checks.maintenance_window("shadow"):
            self.fail("REST fallback")
        feed.write_bytes(b"feed")
        with self.assertRaises(TimeoutError), checks.maintenance_window("preflight"):
            raise TimeoutError
        with self.assertRaisesRegex(ValueError, "interrupted"), checks.maintenance_window("shadow"):
            self.fail("abandoned child")

    def test_wrong_phase_and_unsafe_lock(self):
        with self.assertRaises(ValueError), checks.maintenance_window("canary"):
            self.fail("unexpected phase")
        (self.root / "pair-basis-read-check.window").symlink_to(self.root / "aleph-matrix")
        with self.assertRaises(OSError), checks.maintenance_window("preflight"):
            self.fail("symlink")

    def test_serial_window_catches_combined_attempts_and_retains_bounds(self):
        def report(role):
            obs = wire.Observation({("/dummy", 71): role}, START)
            for seq in range(1, 36):
                obs.accept(71, data(seq, 0, 1, 20), START)
            if role == "preflight":
                obs.accept(71, data(36, 0, 5, 40), START)
            return obs.summary(START + 2_000_000_000)
        first, second = report("shadow"), report("preflight")
        self.assertFalse(first["reserve_exceeded_by_fixed_only"] or second["reserve_exceeded_by_fixed_only"])
        audit = checks.audit_serial_checks(first, second, elapsed_upper_ms=60_000)
        self.assertEqual(audit["fixed_weight_observed"], {"hl": 1400})
        self.assertEqual(audit["limit_exceeded_by_fixed_only"], ["hl"])
        self.assertEqual(audit["unresolved_attempts"], 1)
        self.assertFalse(audit["live_authorized"])
        for bound in (60_001, 3999, True):
            with self.assertRaises(ValueError):
                checks.audit_serial_checks(first, second, elapsed_upper_ms=bound)
        with self.assertRaises(ValueError):
            checks.audit_serial_checks(first, first, elapsed_upper_ms=5000)
        second["errors"]["missing_prefix"] = 1
        with self.assertRaises(ValueError):
            checks.audit_serial_checks(first, second, elapsed_upper_ms=5000)
        # A 60_000ms single phase risks 1ms eviction inside Observation.summary.
        long_phase = dict(first, duration_ms=60_000)
        with self.assertRaisesRegex(ValueError, "phase_exceeds_window"):
            checks.audit_serial_checks(long_phase, second, elapsed_upper_ms=60_000)

    def test_reboot_with_new_boot_id_clears_monotonic_lockout(self):
        boot_a = "11111111-2222-3333-4444-555555555555"
        boot_b = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
        with patch.object(checks, "_boot_id", return_value=boot_a), \
                patch.object(checks.time, "monotonic_ns", return_value=10_000_000_000_000):
            with checks.maintenance_window("shadow"):
                pass
        # Same boot with lower/nearby monotonic clock still blocks.
        with patch.object(checks, "_boot_id", return_value=boot_a), \
                patch.object(checks.time, "monotonic_ns", return_value=10_000_030_000_000):
            with self.assertRaisesRegex(ValueError, "shared_window_busy"), \
                    checks.maintenance_window("preflight"):
                self.fail("same boot cooldown")
        # Verified reboot resets the monotonic clock domain cleanly.
        with patch.object(checks, "_boot_id", return_value=boot_b), \
                patch.object(checks.time, "monotonic_ns", return_value=5_000_000_000):
            with checks.maintenance_window("preflight"):
                pass


class SpreadFundingEnvAuditTests(unittest.TestCase):
    def _write_proc(
        self,
        proc_root: Path,
        pid: int,
        *,
        comm: str,
        state: str = "S",
        cmdline: list[str] | None = None,
        environ: bytes | None = b"",
    ) -> None:
        pdir = proc_root / str(pid)
        pdir.mkdir(parents=True, exist_ok=True)
        (pdir / "stat").write_text(f"{pid} ({comm}) {state} 1 1 1 0\n", encoding="utf-8")
        (pdir / "comm").write_text(comm + "\n", encoding="utf-8")
        argv = cmdline if cmdline is not None else [comm]
        (pdir / "cmdline").write_bytes(b"\x00".join(a.encode("utf-8") for a in argv) + b"\x00")
        env_path = pdir / "environ"
        if environ is None:
            if env_path.exists():
                env_path.unlink()
        else:
            env_path.write_bytes(environ)

    def test_capture_spread_funding_status_detects_env_drift_and_ignores_zombies(self):
        with tempfile.TemporaryDirectory() as td:
            proc_root = Path(td)
            roster = {
                "aleph-perp-capture-rwa": ("/system.slice/aleph-perp-capture-rwa.service", 100, "1" * 32),
                "aleph-perp-capture-crypto": ("/system.slice/aleph-perp-capture-crypto.service", 200, "2" * 32),
                "aleph-perp-capture-bulk": ("/system.slice/aleph-perp-capture-bulk.service", 300, "3" * 32),
            }
            names = {
                ("/system.slice/aleph-perp-capture-rwa.service", 100): "aleph-perp-capture-rwa",
                ("/system.slice/aleph-perp-capture-rwa.service", 101): "aleph-perp-capture-rwa/child-1",
                ("/system.slice/aleph-perp-capture-rwa.service", 102): "aleph-perp-capture-rwa/child-2",
                ("/system.slice/aleph-perp-capture-crypto.service", 200): "aleph-perp-capture-crypto",
                ("/system.slice/aleph-perp-capture-crypto.service", 201): "aleph-perp-capture-crypto/child-1",
                ("/system.slice/aleph-perp-capture-bulk.service", 300): "aleph-perp-capture-bulk",
            }
            active_env = b"ALEPH_E4_SOCKET=/run/aleph-tx-e4/rest.sock\x00ALEPH_SPREAD_FUNDING_HISTORY=1\x00"
            stale_env = b"ALEPH_E4_SOCKET=/run/aleph-tx-e4/rest.sock\x00"

            self._write_proc(proc_root, 100, comm="python3", environ=active_env)
            self._write_proc(
                proc_root, 101, comm="perp-capture", cmdline=["/opt/aleph-tx/current/bin/perp-capture"],
                environ=active_env,
            )
            # Zombie helper with empty environ must not trigger false inactive status.
            self._write_proc(proc_root, 102, comm="python3", state="Z", environ=b"")
            self._write_proc(proc_root, 200, comm="python3", environ=active_env)
            self._write_proc(
                proc_root, 201, comm="perp-capture", cmdline=["/opt/aleph-tx/current/bin/perp-capture"],
                environ=active_env,
            )
            # Bulk does not opt into spread funding and must not be flagged.
            self._write_proc(proc_root, 300, comm="python3", environ=stale_env)

            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": [], "unverified": []},
            )

            # Un-restarted rwa supervisor missing ALEPH_SPREAD_FUNDING_HISTORY=1 fails closed.
            self._write_proc(proc_root, 100, comm="python3", environ=stale_env)
            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": ["aleph-perp-capture-rwa"], "unverified": []},
            )
            obs = wire.Observation(names, START)
            wire._record_spread_funding_errors(obs, roster, names, proc_root=proc_root)
            self.assertEqual(obs.errors["capture_spread_funding_inactive"], 1)

            # Restore rwa parent, disable crypto perp-capture child -> flags crypto inactive.
            self._write_proc(proc_root, 100, comm="python3", environ=active_env)
            self._write_proc(
                proc_root, 201, comm="perp-capture", cmdline=["/opt/aleph-tx/current/bin/perp-capture"],
                environ=b"ALEPH_SPREAD_FUNDING_HISTORY=0\x00",
            )
            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": ["aleph-perp-capture-crypto"], "unverified": []},
            )

            # Missing/unreadable /proc/<pid>/environ fails closed as unverified.
            self._write_proc(proc_root, 201, comm="perp-capture", environ=active_env)
            self._write_proc(proc_root, 101, comm="perp-capture", environ=None)
            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": [], "unverified": ["aleph-perp-capture-rwa"]},
            )
            obs2 = wire.Observation(names, START)
            wire._record_spread_funding_errors(obs2, roster, names, proc_root=proc_root)
            self.assertEqual(obs2.errors["capture_spread_funding_unverified"], 1)

            # Empty /proc/<pid>/environ (zombie race) fails closed as unverified, not inactive.
            self._write_proc(proc_root, 101, comm="perp-capture", environ=b"")
            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": [], "unverified": ["aleph-perp-capture-rwa"]},
            )

            # Zombie perp-capture with NO live perp-capture child fails closed as unverified.
            self._write_proc(proc_root, 101, comm="perp-capture", state="Z", environ=b"")
            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": [], "unverified": ["aleph-perp-capture-rwa"]},
            )

            # Unreadable child stat/comm/cmdline fails closed as unverified.
            self._write_proc(proc_root, 101, comm="perp-capture", environ=active_env)
            (proc_root / "102" / "stat").unlink()
            self.assertEqual(
                sample.capture_spread_funding_status(roster, names, proc_root=proc_root),
                {"inactive": [], "unverified": ["aleph-perp-capture-rwa"]},
            )
            self._write_proc(proc_root, 102, comm="python3", state="Z", environ=b"")

            # Missing unit in roster or names=None fails closed as unverified.
            self.assertEqual(
                sample.capture_spread_funding_status({}, names, proc_root=proc_root),
                {"inactive": [], "unverified": ["aleph-perp-capture-crypto", "aleph-perp-capture-rwa"]},
            )
            self.assertEqual(
                sample.capture_spread_funding_status(roster, None, proc_root=proc_root),
                {"inactive": [], "unverified": ["aleph-perp-capture-crypto", "aleph-perp-capture-rwa"]},
            )

            # Linux PermissionError on /proc/<pid>/environ falls back to narrow `sudo -n cat`.
            import subprocess as sp

            with patch.object(Path, "read_bytes", side_effect=PermissionError("denied")), \
                    patch.object(
                        sample.subprocess,
                        "run",
                        return_value=sp.CompletedProcess(
                            ["sudo", "-n", "cat"], 0, stdout=active_env, stderr=b""
                        ),
                    ) as mock_run:
                self.assertEqual(
                    sample._proc_env_value(100, "ALEPH_SPREAD_FUNDING_HISTORY", proc_root=Path("/proc")),
                    (True, "1"),
                )
                mock_run.assert_called_once()
            with patch.object(Path, "read_bytes", side_effect=PermissionError("denied")), \
                    patch.object(
                        sample.subprocess,
                        "run",
                        side_effect=sp.CalledProcessError(1, ["sudo"]),
                    ):
                self.assertEqual(
                    sample._proc_env_value(100, "ALEPH_SPREAD_FUNDING_HISTORY", proc_root=Path("/proc")),
                    (False, None),
                )

            # Unstable roster at end of sample() must NOT probe stale PIDs.
            with patch.object(sample, "inventory", side_effect=[roster, {}]), \
                    patch.object(sample, "members", return_value=names), \
                    patch.object(sample, "command", return_value=""), \
                    patch.object(sample, "monitor_stamps", return_value={}), \
                    patch.object(sample.time, "monotonic", side_effect=[0, 0, 0, 2, 2]), \
                    patch.object(sample.time, "sleep"), \
                    patch.object(
                        sample,
                        "capture_spread_funding_status",
                        side_effect=AssertionError("must not probe stale PIDs when unstable"),
                    ):
                unstable_out = sample.sample(2)
            self.assertFalse(unstable_out["stable_roster"])
            self.assertEqual(
                unstable_out["spread_funding_unverified"],
                ["aleph-perp-capture-crypto", "aleph-perp-capture-rwa"],
            )

            # Downstream E4 auditors must reject both spread-funding errors fail-closed.
            streams = ("rwa", "crypto")
            counts = {"aleph-perp-capture-" + k + "/child-1": {"hl_history": 1, "arcus_history": 1}
                      for k in streams}
            histograms = {k + "_" + v: {"3": 1} for k in streams for v in ("hl", "arcus")}
            archive = dict(response_histograms=histograms, near_boundary={}, elapsed_ms=62_000,
                           unique_public_responses=4)
            for err_key in ("capture_spread_funding_inactive", "capture_spread_funding_unverified"):
                meter = dict(processes=counts, schema="pair_basis_egress_v1", duration_ms=61_000,
                             errors={err_key: 1})
                with self.assertRaisesRegex(ValueError, "invalid_sample"):
                    history.audit_history(dict(observation=meter, responses=archive))
                data_set = capture()
                trial = data_set["trials"]["normal"]
                obs_stop = wire.Observation(NAMES, trial["stop_ns"] - wire.WINDOW)
                obs_stop.errors[err_key] += 1
                res = wire.audit_observations(data_set, {"one": 0, "two": 1},
                                              {"normal": (obs_stop, trial["verified_ns"])})
                self.assertIn("incomplete_meter", res["coverage_gaps"]["normal"])
                self.assertEqual(res["status"], "INCOMPLETE_EVIDENCE")

    def test_members_filters_only_verified_monitor_read_probes(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            proc_root = root / "proc"
            cg_root = root / "cgroup"
            bin_dir = root / "bin"
            bin_dir.mkdir()
            fake_systemctl = bin_dir / "systemctl"
            fake_systemctl.write_bytes(b"bin")
            fake_systemctl.chmod(0o755)
            fake_chronyc = bin_dir / "chronyc"
            fake_chronyc.write_bytes(b"bin")
            fake_chronyc.chmod(0o755)
            fake_journalctl = bin_dir / "journalctl"
            fake_journalctl.write_bytes(b"bin")
            fake_journalctl.chmod(0o755)
            writable_dir = root / "writable_bin"
            writable_dir.mkdir()
            writable_probe = writable_dir / "journalctl"
            writable_probe.write_bytes(b"bin")
            writable_probe.chmod(0o775)
            fake_curl = bin_dir / "curl"
            fake_curl.write_bytes(b"bin")
            fake_curl.chmod(0o755)

            allowed = frozenset({
                str(fake_systemctl),
                str(fake_chronyc),
                str(fake_journalctl),
                str(writable_probe),
            })
            mon_cg = "/system.slice/aleph-tx-monitor.service"
            rwa_cg = "/system.slice/aleph-perp-capture-rwa.service"
            (cg_root / mon_cg[1:]).mkdir(parents=True)
            (cg_root / rwa_cg[1:]).mkdir(parents=True)
            # Monitor PIDs:
            # Allowed (filtered): 11 (systemctl show), 16 (chronyc tracking), 19 (journalctl read-only)
            # Blocked (fail-closed): 12 (writable bin), 13 (curl), 14 (missing exe), 15 (systemctl stop),
            #   17 (chronyc makestep), 18 (empty cmdline), 22 (journalctl --vacuum-size),
            #   23 (journalctl --rotate), 24 (journalctl -f), 25 (journalctl no --no-pager),
            #   26 (systemctl show -H remote), 27 (chronyc tracking -h remote),
            #   28 (internal empty NUL arg), 29 (leading NUL arg).
            mon_pids = (10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32)
            (cg_root / mon_cg[1:] / "cgroup.procs").write_text(
                "\n".join(str(p) for p in mon_pids) + "\n", encoding="utf-8"
            )
            # RWA has main=20, valid systemctl show=21 -> MUST NOT be filtered outside aleph-tx-monitor!
            (cg_root / rwa_cg[1:] / "cgroup.procs").write_text("20\n21\n", encoding="utf-8")

            jc_ok = (
                b"journalctl\x00-u\x00aleph-tx-flywheel.service\x00"
                b"-n\x0060\x00--no-pager\x00-o\x00cat\x00"
            )
            sc_ok = (
                b"systemctl\x00show\x00--no-pager\x00"
                b"--property=Id,ActiveState\x00aleph-tx-feeder.service\x00"
            )
            fixtures = (
                (11, fake_systemctl, sc_ok),
                (12, writable_probe, jc_ok),
                (13, fake_curl, b"curl\x00https://example.invalid\x00"),
                (15, fake_systemctl, b"systemctl\x00stop\x00--no-block\x00aleph-tx-pair-basis.service\x00"),
                (16, fake_chronyc, b"chronyc\x00tracking\x00"),
                (17, fake_chronyc, b"chronyc\x00makestep\x00"),
                (18, fake_systemctl, b""),
                (19, fake_journalctl, jc_ok),
                (21, fake_systemctl, b"systemctl\x00show\x00--no-pager\x00aleph-tx-feeder.service\x00"),
                (22, fake_journalctl, b"journalctl\x00--vacuum-size=1M\x00--no-pager\x00"),
                (23, fake_journalctl, b"journalctl\x00--rotate\x00--no-pager\x00"),
                (24, fake_journalctl, b"journalctl\x00-u\x00aleph-tx-flywheel.service\x00-f\x00--no-pager\x00"),
                (25, fake_journalctl, b"journalctl\x00-u\x00aleph-tx-flywheel.service\x00-n\x0060\x00-o\x00cat\x00"),
                (
                    26,
                    fake_systemctl,
                    b"systemctl\x00show\x00--no-pager\x00-H\x00evil.host\x00aleph-tx-feeder.service\x00",
                ),
                (27, fake_chronyc, b"chronyc\x00tracking\x00-h\x00evil.host\x00"),
                (28, fake_systemctl, b"systemctl\x00\x00show\x00--no-pager\x00"),
                (29, fake_systemctl, b"\x00systemctl\x00show\x00--no-pager\x00"),
                (30, fake_systemctl, b"systemctl\x00show\x00--no-pager\x00-Hattacker@evil.service\x00"),
                (31, fake_journalctl, b"journalctl\x00-u\x00-f.service\x00--no-pager\x00"),
                (32, fake_systemctl, b"reboot\x00show\x00--no-pager\x00aleph-tx-feeder.service\x00"),
            )
            for pid, target, cmdline in fixtures:
                (proc_root / str(pid)).mkdir(parents=True)
                (proc_root / str(pid) / "exe").symlink_to(target)
                (proc_root / str(pid) / "cmdline").write_bytes(cmdline)
            (proc_root / "14").mkdir(parents=True)

            roster = {
                "aleph-tx-monitor": (mon_cg, 10, "1" * 32),
                "aleph-perp-capture-rwa": (rwa_cg, 20, "2" * 32),
            }
            for ok_pid in (11, 16, 19):
                self.assertTrue(
                    sample._is_monitor_read_probe(
                        ok_pid, proc_root=proc_root, allowed_exes=allowed, require_root_owner=False
                    ),
                    msg=f"pid {ok_pid} should be accepted as verified read probe",
                )
            blocked_pids = (12, 13, 14, 15, 17, 18, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32)
            for blocked_pid in blocked_pids:
                self.assertFalse(
                    sample._is_monitor_read_probe(
                        blocked_pid, proc_root=proc_root, allowed_exes=allowed, require_root_owner=False
                    ),
                    msg=f"pid {blocked_pid} must fail closed",
                )
            # Inode mismatch (e.g. mount-namespace bind-mount) must fail closed.
            with patch.object(
                sample,
                "_read_proc_exe_identity",
                return_value=(str(fake_systemctl), (0, 0)),
            ):
                self.assertFalse(
                    sample._is_monitor_read_probe(
                        11, proc_root=proc_root, allowed_exes=allowed, require_root_owner=False
                    )
                )

            orig_probe = sample._is_monitor_read_probe
            with patch.object(
                sample,
                "_is_monitor_read_probe",
                side_effect=lambda pid, proc_root=proc_root: orig_probe(
                    pid, proc_root=proc_root, allowed_exes=allowed, require_root_owner=False
                ),
            ):
                got = sample.members(roster, proc_root=proc_root, cgroup_root=cg_root)
            for ok_pid in (11, 16, 19):
                self.assertNotIn((mon_cg, ok_pid), got)
            for kept_pid in blocked_pids:
                self.assertIn((mon_cg, kept_pid), got)
            self.assertIn((rwa_cg, 21), got)

            # Non-root operator PermissionError under /proc falls back to `sudo -n readlink` + `stat`,
            # and fails closed on sudo CalledProcessError.
            import os
            import subprocess
            from types import SimpleNamespace

            with patch.object(os, "readlink", side_effect=PermissionError("EACCES")), \
                    patch.object(
                        sample.subprocess,
                        "run",
                        side_effect=[
                            SimpleNamespace(stdout="/usr/bin/systemctl\n"),
                            SimpleNamespace(stdout="2049 123456\n"),
                        ],
                    ) as mock_run:
                ident = sample._read_proc_exe_identity(99, proc_root=Path("/proc"))
                self.assertEqual(ident, ("/usr/bin/systemctl", (2049, 123456)))
                self.assertEqual(mock_run.call_count, 2)

            with patch.object(os, "readlink", side_effect=PermissionError("EACCES")), \
                    patch.object(
                        sample.subprocess,
                        "run",
                        side_effect=subprocess.CalledProcessError(1, "sudo"),
                    ):
                self.assertIsNone(sample._read_proc_exe_identity(99, proc_root=Path("/proc")))

    def test_align_socket_group_chowns_for_root_and_fails_closed_for_non_root_mismatch(self):
        import os
        import stat

        def fake_stat(*, gid: int, dev: int = 7, ino: int = 42) -> os.stat_result:
            return os.stat_result((stat.S_IFSOCK | 0o600, ino, dev, 1, 0, gid, 0, 0, 0, 0))

        sock_path = Path("/tmp/synthetic-unused.sock")
        sock_stat = fake_stat(gid=0)
        aligned_stat = fake_stat(gid=999)

        # Already matching group -> no chown needed.
        self.assertIs(wire._align_socket_group(sock_path, aligned_stat, 999), aligned_stat)

        # Root aligns mismatched socket group to directory gid.
        with patch.object(os, "geteuid", return_value=0), \
                patch.object(os, "lchown") as mock_lchown, \
                patch.object(Path, "lstat", return_value=aligned_stat):
            out = wire._align_socket_group(sock_path, sock_stat, 999)
            self.assertEqual(out.st_gid, 999)
            mock_lchown.assert_called_once_with(sock_path, -1, 999)

        # Non-root mismatch fails closed instead of silently dropping producer frames.
        with patch.object(os, "geteuid", return_value=1000), \
                self.assertRaisesRegex(ValueError, "socket group mismatch"):
            wire._align_socket_group(sock_path, sock_stat, 999)

        # Inode or device swap during chown fails closed.
        for swapped in (fake_stat(gid=999, ino=43), fake_stat(gid=999, dev=8)):
            with patch.object(os, "geteuid", return_value=0), \
                    patch.object(os, "lchown"), \
                    patch.object(Path, "lstat", return_value=swapped), \
                    self.assertRaisesRegex(ValueError, "socket replaced"):
                wire._align_socket_group(sock_path, sock_stat, 999)

    def test_e2e_single_origin_exercise_passes_and_rejects_every_tamper(self):
        import copy

        from pair_basis_stop_capture import NS_PER_MS, WINDOW_NS, PairedAttemptEmitter

        def build_full_exercise(*, observed=False, crossed_fault=False, verify_reads=None):
            base = capture(separate_stops=observed)
            if observed:
                base["origin"] = "observed"
            windows = {}
            for case, trial in base["trials"].items():
                stop = trial["stop_ns"]
                start = stop - WINDOW_NS
                end = trial["verified_ns"]
                obs = wire.Observation(NAMES, start)
                clk = [start]
                e0 = PairedAttemptEmitter(
                    0,
                    epoch=1,
                    clock=lambda c=clk: c[0],
                    wire_sink=lambda frame, now, o=obs: o.accept(71, frame, now),
                )
                e1 = PairedAttemptEmitter(
                    1,
                    epoch=1,
                    clock=lambda c=clk: c[0],
                    wire_sink=lambda frame, now, o=obs: o.accept(72, frame, now),
                )
                emitters = (e0, e1)
                # Emit two identical-timestamp verified external history queries + AE42 receipts
                # to exercise multiset matching (sum(Counter.values()), never len(Counter)).
                clk[0] = start + 1_000 * NS_PER_MS
                e1.emit("hl", 8, 0, "external", history_rows=3)
                e1.emit("hl", 8, 0, "external", history_rows=3)
                # Replay all events from the trial using realistic wire codes (including
                # Arcus code 12 weight 0 and Arcus code 5 weight 40).
                all_rows = sorted(
                    (
                        (row["ns"], stream["source"], row["seq"], row)
                        for stream in trial["streams"]
                        for row in stream["events"]
                    ),
                    key=lambda item: (item[0], item[1], item[2]),
                )
                for ns, src_id, _seq, row in all_rows:
                    clk[0] = max(clk[0], ns)
                    hl = row["venue"] == "hl"
                    kind = row["kind"]
                    if kind == "order":
                        code, weight = (2, 1) if hl else (12, 0)
                    elif kind == "final_cancel":
                        code, weight = (1, 20) if hl else (5, 40)
                    else:
                        code, weight = (1, 2) if hl else (4, 2)
                    if crossed_fault and row.get("fault") == "timeout":
                        # The order code belongs to a different request at
                        # the same time, venue and weight as the claimed fault.
                        e0.emit("hl", 2, 2, "runner")
                        code, weight = 1, 2
                    if kind == "final_verify" and verify_reads:
                        # A real account-class read for a different sequence
                        # at the same time must not rescue a mislabeled write.
                        e0.emit(row["venue"], 1 if hl else 4, 2, "runner")
                        for read_code, read_weight in verify_reads[row["venue"]]:
                            e0.emit(row["venue"], read_code, read_weight, kind)
                        continue
                    emitters[src_id].emit(
                        row["venue"],
                        code,
                        weight,
                        kind,
                        slot=row.get("slot"),
                        leg=row.get("leg"),
                        fault=row.get("fault"),
                        terminal_proof_ms=(
                            (ns - stop) // NS_PER_MS if observed and row.get("leg") == "primary" else None
                        ),
                    )
                clk[0] = end
                s0, l0 = e0.finish()
                s1, l1 = e1.finish()
                trial["streams"] = [s0, s1]
                trial["lifecycle_proofs"] = {0: l0, 1: l1}
                trial["arcus_subaccount_pools"] = {
                    "order": {
                        "verified": True,
                        "verification_source": "exercise_pool_ledger_v1",
                        "window_ms": 60_000,
                        "limit": 100,
                        "initial_available": 100,
                        "external_used": 0,
                    },
                }
                trial["list_bound_proof"] = {
                    "verified": True,
                    "verification_source": "exercise_list_bound_v1",
                    "worst_case_weight_included": True,
                }
                trial["history_billing"] = {
                    "verified": True,
                    "verification_source": "exercise_history_receipts_v1",
                    "debit_timing_bound": "conservative_attempt_and_receipt",
                }
                windows[case] = (obs, end)
            return base, windows

        # 1. Clean end-to-end exercise passes as EXERCISE_ONLY (never live_authorized).
        clean_data, clean_windows = build_full_exercise()
        res = wire.audit_observations(clean_data, {"one": 0, "two": 1}, clean_windows)
        self.assertEqual(res["status"], "EXERCISE_ONLY", res)
        self.assertFalse(res["live_authorized"])
        self.assertTrue(all(not g for g in res["coverage_gaps"].values()), res["coverage_gaps"])
        self.assertTrue(all(not r["gaps"] for r in res["results"].values()), res["results"])

        roles = {"one": 0, "two": 1}
        observed, windows = build_full_exercise(observed=True)
        valid = wire.audit_observations(observed, roles, windows)
        self.assertEqual(valid["status"], "TRACES_CONSISTENT")
        self.assertFalse(valid["live_authorized"])
        reads = {"hl": [(1, 2), (1, 20)], "arcus": [(4, 2), (5, 40)]}
        full, measured = build_full_exercise(observed=True, verify_reads=reads)
        self.assertEqual(wire.audit_observations(full, roles, measured)["status"], "TRACES_CONSISTENT")
        for venue, bad_reads in (
            ("hl", [(2, 2)]),  # Same IP weight as clearinghouseState, but a write.
            ("hl", [(1, 2), (2, 2)]),  # A valid read cannot mask a second mismatched attempt.
            ("hl", [(1, 60)]),  # userRole
            ("hl", [(1, 20)]),  # Open orders alone say nothing about positions.
            ("arcus", [(5, 40)]),
            ("arcus", [(4, 3)]),
            ("arcus", [(4, 20)]),  # /v1/markets
            ("arcus", [(4, 2), (5, 70)]),  # /v1/orders or /v1/fills history
        ):
            with self.subTest(venue=venue, verify_reads=bad_reads):
                bad, meter = build_full_exercise(observed=True, verify_reads=reads | {venue: bad_reads})
                report = wire.audit_observations(bad, roles, meter)
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                self.assertIn("missing_verification_read", report["coverage_gaps"]["normal"])
                self.assertFalse(report["live_authorized"])
        with self.subTest(case="relabel_one_normal_stop"):
            copies, repeated = {}, {}
            for name in observed["trials"]:
                trial = copy.deepcopy(observed["trials"]["normal"])
                if name != "normal":
                    next(r for r in trial["streams"][0]["events"] if r.get("leg") == "primary")["fault"] = name
                copies[name] = trial
                repeated[name] = copy.deepcopy(windows["normal"])
            report = wire.audit_observations(dict(observed, trials=copies), roles, repeated)
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
            self.assertTrue(all("reused_observation" in gaps for gaps in report["coverage_gaps"].values()))
        with self.subTest(case="identical_collector_window"):
            duplicate = copy.deepcopy(windows)
            normal, _ = duplicate["normal"]
            timeout, end = duplicate["timeout"]
            timeout.start = normal.start
            duplicate["normal"] = normal, end
            report = wire.audit_observations(observed, roles, duplicate)
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
            self.assertEqual({k for k, v in report["coverage_gaps"].items() if "reused_observation" in v},
                             {"normal", "timeout"})
        with self.subTest(case="fault_on_the_wrong_sequence"):
            wrong, disputed = build_full_exercise(observed=True, crossed_fault=True)
            report = wire.audit_observations(wrong, roles, disputed)
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
            self.assertIn("missing_action", report["coverage_gaps"]["timeout"])

        # 2. Removing Arcus pool proof reverts to INCOMPLETE_EVIDENCE (unverified_subaccount_pool).
        d1, w1 = build_full_exercise()
        del d1["trials"]["normal"]["arcus_subaccount_pools"]
        r1 = wire.audit_observations(d1, {"one": 0, "two": 1}, w1)
        self.assertEqual(r1["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("unverified_subaccount_pool", r1["coverage_gaps"]["normal"])

        # 3. Exhausted Arcus order pool fails closed with subaccount_pool_limit.
        d2, w2 = build_full_exercise()
        d2["trials"]["timeout"]["arcus_subaccount_pools"]["order"]["initial_available"] = 10
        r2 = wire.audit_observations(d2, {"one": 0, "two": 1}, w2)
        self.assertEqual(r2["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("subaccount_pool_limit", r2["coverage_gaps"]["timeout"])

        # 4. Missing AE42 history receipt fails closed as unpriced_or_bounded.
        d3, w3 = build_full_exercise()
        w3["rate_limit"][0].receipts.clear()
        r3 = wire.audit_observations(d3, {"one": 0, "two": 1}, w3)
        self.assertEqual(r3["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("unpriced_or_bounded", r3["coverage_gaps"]["rate_limit"])

        # 5. Tampered lifecycle end_seq fails closed with lifecycle_unverified.
        d4, w4 = build_full_exercise()
        d4["trials"]["partial_fill"]["lifecycle_proofs"][0]["end_seq"] += 1
        r4 = wire.audit_observations(d4, {"one": 0, "two": 1}, w4)
        self.assertEqual(r4["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("lifecycle_unverified", r4["coverage_gaps"]["partial_fill"])

        # 6. Removing list_bound_proof fails closed on Arcus code 5 (unpriced_or_bounded).
        d5, w5 = build_full_exercise()
        del d5["trials"]["lost_receipt"]["list_bound_proof"]
        r5 = wire.audit_observations(d5, {"one": 0, "two": 1}, w5)
        self.assertEqual(r5["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("unpriced_or_bounded", r5["coverage_gaps"]["lost_receipt"])

        # 7. Tampering history_rows in trial["streams"] vs wire AE42 receipt triggers attempt_mismatch.
        d6, w6 = build_full_exercise()
        for ev in d6["trials"]["normal"]["streams"][1]["events"]:
            if "history_rows" in ev:
                ev["history_rows"] = 0
                break
        r6 = wire.audit_observations(d6, {"one": 0, "two": 1}, w6)
        self.assertEqual(r6["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("attempt_mismatch", r6["coverage_gaps"]["normal"])

        # A matching histogram cannot prove which simultaneous retry was billed.
        for tamper in ("missing_time", "shifted_time", "swapped_rows"):
            with self.subTest(tamper=tamper):
                case_data, case_windows = build_full_exercise()
                first, second = case_data["trials"]["normal"]["streams"][1]["events"][:2]
                if tamper == "missing_time":
                    del first["receipt_ns"]
                elif tamper == "shifted_time":
                    first["receipt_ns"] += 1
                else:
                    first["history_rows"] = 25
                    obs = case_windows["normal"][0]
                    obs.receipts[("two", second["seq"])] = (second["receipt_ns"], 25)
                report = wire.audit_observations(case_data, {"one": 0, "two": 1}, case_windows)
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                self.assertIn("attempt_mismatch", report["coverage_gaps"]["normal"])

        # 8. Pre-final history weight pushing HL past LIMIT - RESERVE (1072) triggers sweep_reserve.
        d7, w7 = build_full_exercise()
        obs7, end7 = w7["normal"]
        # Replace AE42 receipt with 1000 rows (weight 70) and bump external pre-stop weight to 1050.
        for key in list(obs7.receipts):
            when, _ = obs7.receipts[key]
            obs7.receipts[key] = (when, 1000)
        for ev in d7["trials"]["normal"]["streams"][1]["events"]:
            if "history_rows" in ev:
                ev["history_rows"] = 1000
            elif ev["venue"] == "hl" and ev["weight"] > 0:
                ev["weight"] = 1050
        obs7.rows = [
            (ns, nm, cd, 1050 if nm == "two" and cd == 1 else w)
            for ns, nm, cd, w in obs7.rows
        ]
        obs7.row_seqs = [
            (ns, nm, sq, cd, 1050 if nm == "two" and cd == 1 else w)
            for ns, nm, sq, cd, w in obs7.row_seqs
        ]
        r7 = wire.audit_observations(d7, {"one": 0, "two": 1}, w7)
        self.assertEqual(r7["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("sweep_reserve", r7["coverage_gaps"]["normal"])
        _ = copy.deepcopy(d5)
