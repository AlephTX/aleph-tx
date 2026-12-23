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
