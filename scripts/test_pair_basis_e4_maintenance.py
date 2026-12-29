"""Maintenance evidence must never be usable as a live stop."""

import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_e4_maintenance as check
from pair_basis_e4_collector import BOUNDARY
from pair_basis_egress import FRAME

S = 10**9
CHILD = check.EXTERNAL.index("aleph-perp-capture-crypto/child-1") + 1


def pulse(src, at, seq, pending=0, failures=0):
    data = BOUNDARY.pack(b"AE45", 1, at * S, seq, failures, pending)
    return dict(source=src, received_ns=at * S + 1, frame_hex=data.hex())


def request(at, seq, code, weight, magic=b"AE41"):
    data = FRAME.pack(magic, seq, at * S, code, weight)
    return dict(source=CHILD, received_ns=at * S + 1, frame_hex=data.hex())


def sample() -> dict:
    names = {name: i for i, name in enumerate(check.EXTERNAL, 1)}
    sources = list(names.values())
    baseline = {
        i: 0 if name.startswith("aleph-perp-capture-") and "/" not in name else 11
        for name, i in names.items()
    }
    frames = [
        request(5, 12, 8, 0),
        request(8, 12, 8, 21, b"AE42"),
        request(68, 13, 1, 2),
        request(72, 14, 10, 0),
        request(73, 14, 10, 20, b"AE42"),
    ]
    checkpoints = [
        *(pulse(i, 2, baseline[i]) for i in sources),
        pulse(CHILD, 6, 12, pending=1), pulse(CHILD, 71, 13),
        *(pulse(i, 312, 14 if i == CHILD else baseline[i]) for i in sources),
    ]
    return dict(
        schema=check.SCHEMA, status="INCOMPLETE_EVIDENCE", runner_observed=False, live_authorized=False,
        boot_domain="0" * 64, source_map=names, sockets={str(i): [True, True] for i in sources},
        identity_stable=True, errors={"runner_not_observed": 1, "missing_prefix": 1}, invalid_boundaries=0,
        boundaries=checkpoints, window=dict(sources=sources, start_ns=S, end_ns=320 * S, frames=frames),
    )


class ExternalAudit(unittest.TestCase):
    def test_absolute_counters_idle_and_overlapping_charge(self):
        out = check.audit(sample())
        self.assertEqual((out["active"], out["silent"], out["external_intervals"]), (1, 7, 8))
        self.assertEqual(out["requests"], 3)
        self.assertEqual(out["modeled_peak_60s"], {"hl": 24, "arcus": 21})
        self.assertEqual(out["history"]["hl"]["weight_min"], 21)
        self.assertEqual(out["prefix_sources"], 1)
        self.assertEqual(out["unchanged_sources"], 7)
        self.assertEqual(out["supervisor_zero_declarations"], 3)
        self.assertFalse(out["egress_attribution_verified"])
        self.assertEqual(len(out["missing_schedules"]), 3)
        for key in ("live_authorized", "runner_observed", "billing_verified", "shared_ip_complete"):
            self.assertIs(out[key], False)

    def test_count_on_a_sibling_cannot_replace_a_missing_producer_or_call(self):
        seen = {str(i): set() for i in range(1, 9)}
        for i in ("4", "6"):
            seen[i].update(((8, 0), (10, 0), (4, 20)))
        seen["8"].update(((1, 2), (4, 2)))
        self.assertEqual(check._schedule_gaps(seen), [])
        seen["4"].remove((4, 20))
        seen["4"].add((4, 3))
        seen["3"].add((4, 20))
        self.assertEqual(check._schedule_gaps(seen), ["4"])

    def test_change_of_roster_maintenance_status_or_loss_is_fatal(self):
        for field, value in (
            ("runner_observed", True), ("status", "TRACES_CONSISTENT"), ("live_authorized", True),
            ("identity_stable", False), ("invalid_boundaries", 1),
            ("errors", {"runner_not_observed": 1}), ("boot_domain", ""),
            ("source_map", {"omitted": 1}), ("sockets", {"1": [True, True]}),
        ):
            with self.subTest(field=field), self.assertRaises(ValueError):
                check.audit(dict(sample(), **{field: value}))

    def test_missing_idle_source_false_tail_and_unresolved_intermediate_are_fatal(self):
        for where, replacement in (
            (-1, None), (-1, pulse(8, 312, 12)), (8, pulse(CHILD, 6, 12)),
            (8, pulse(CHILD, 6, 11)), (-1, pulse(8, 312, 11, failures=1)),
            (CHILD - 1, pulse(CHILD, 2, 10)), (9, pulse(CHILD, 71, 14)),
        ):
            raw = sample()
            if replacement:
                raw["boundaries"][where] = replacement
            else:
                raw["boundaries"].pop(where)
            with self.subTest(where=where), self.assertRaises(ValueError):
                check.audit(raw)

    def test_no_interpolation_or_repair_of_raw_frames(self):
        for index in range(5):
            raw = sample()
            raw["window"]["frames"].pop(index)
            with self.subTest(index=index), self.assertRaises(ValueError):
                check.audit(raw)
        raw = sample()
        raw["window"]["frames"][1] = request(8, 12, 10, 100, b"AE42")
        with self.assertRaises(ValueError):
            check.audit(raw)

    def test_common_overlap_is_required_even_with_all_eight_counters(self):
        raw = sample()
        raw["boundaries"][-1] = pulse(8, 301, 11)
        raw["boundaries"].sort(key=lambda p: p["received_ns"])
        with self.assertRaisesRegex(ValueError, "insufficient_common_interval"):
            check.audit(raw)

    def test_cancel_all_and_schedule_cannot_be_priced_from_a_maintenance_meter(self):
        for code in (14, 15):
            raw = sample()
            raw["window"]["frames"][2] = request(68, 13, code, 0)
            result = check.audit(raw)
            self.assertEqual(result["unpriced"], 1)
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
            self.assertFalse(result["billing_verified"] or result["live_authorized"])

    def test_zero_charge_is_not_invented_for_unknown_endpoint(self):
        raw = sample()
        raw["window"]["frames"][2] = request(68, 13, 7, 0)
        result = check.audit(raw)
        self.assertEqual(result["unpriced"], 1)
        self.assertEqual(result["peak_coverage"]["unpriced"], 1)
        self.assertTrue(result["peak_coverage"]["priced_calls_only"])
        self.assertFalse(result["peak_coverage"]["full_overlap_verified"])

    def test_pending_history_crosses_the_common_start_without_changing_attempt_counts(self):
        raw = sample()
        raw["boundaries"][7] = pulse(8, 7, 11)
        raw["boundaries"].sort(key=lambda frame: frame["received_ns"])
        result = check.audit(raw)
        self.assertEqual((result["overlap_ms"], result["requests"]), (305000, 2))
        self.assertEqual(result["history"]["hl"]["responses"], 0)
        self.assertEqual(result["modeled_peak_60s"]["hl"], 2)
        self.assertEqual((result["history_pending_at_start"], result["history_pending_at_end"]), (1, 0))
        self.assertEqual((result["preload_requests"], result["preload_unpriced"]), (1, 0))
        # The 21-row HL history costs up to 22 and expires just after 68s.
        self.assertEqual(result["modeled_peak_60s_with_preload"]["hl"], 24)
        self.assertEqual(result["modeled_peak_60s_covered"]["hl"], 24)
        self.assertEqual(result["peak_coverage"]["duration_ms"], 244999)
        self.assertFalse(result["billing_verified"])

    def test_first_complete_window_can_peak_without_another_attempt(self):
        raw = sample()
        raw["boundaries"][7] = pulse(8, 9, 11)
        raw["boundaries"].sort(key=lambda frame: frame["received_ns"])
        result = check.audit(raw)
        self.assertEqual(result["history_pending_at_start"], 0)
        self.assertEqual(result["preload_requests"], 1)
        self.assertEqual(result["modeled_peak_60s_with_preload"]["hl"], 24)
        self.assertEqual(result["modeled_peak_60s_covered"]["hl"], 2)
        self.assertEqual(result["peak_coverage"]["from_offset_ns"], 60_001_000_000)

    def test_expired_prefix_never_sets_the_overlap_peak(self):
        for unknown in (False, True):
            raw = sample()
            raw["window"]["end_ns"] = 380 * S
            raw["boundaries"][7] = pulse(8, 69, 11)
            for row in raw["boundaries"][-8:]:
                row.update(pulse(row["source"], 372, BOUNDARY.unpack(bytes.fromhex(row["frame_hex"]))[3]))
            raw["boundaries"].sort(key=lambda frame: frame["received_ns"])
            if unknown:
                raw["window"]["frames"][2] = request(68, 13, 7, 0)
            result = check.audit(raw)
            self.assertEqual(result["preload_requests"], 1)
            self.assertEqual(result["preload_unpriced"], int(unknown))
            self.assertEqual(result["modeled_peak_60s_with_preload"].get("hl"), None if unknown else 2)
            self.assertNotIn("hl", result["modeled_peak_60s_covered"])

    def test_receipt_after_overlap_and_fractional_last_millisecond(self):
        raw = sample()
        raw["boundaries"][-1] = dict(
            source=8, received_ns=310 * S + 150001,
            frame_hex=BOUNDARY.pack(b"AE45", 1, 310 * S + 150000, 11, 0, 0).hex(),
        )
        raw["boundaries"].sort(key=lambda frame: frame["received_ns"])
        raw["window"]["frames"][-2:] = [request(310, 14, 10, 0), request(311, 14, 10, 20, b"AE42")]
        result = check.audit(raw)
        self.assertEqual(result["history_pending_at_end"], 1)
        self.assertEqual(result["history"]["arcus"]["responses"], 1)
        self.assertEqual(result["modeled_peak_60s_with_preload"]["arcus"], 21)
        self.assertNotIn("arcus", result["modeled_peak_60s_covered"])
        self.assertEqual(result["peak_coverage"]["until_offset_ns"], 308 * S)

    def test_same_clock_pending_depends_on_exact_attempt_sequence(self):
        for seq, pending in ((11, 1), (12, 0)):
            raw = sample()
            raw["boundaries"][8] = pulse(CHILD, 5, seq, pending)
            with self.subTest(seq=seq), self.assertRaises(ValueError):
                check.audit(raw)
        for at, seq, pending in ((5, 11, 0), (5, 12, 1), (8, 12, 1), (8, 12, 0)):
            raw = sample()
            raw["boundaries"][8] = pulse(CHILD, at, seq, pending)
            self.assertEqual(check.audit(raw)["requests"], 3)

    def test_receipt_and_next_attempt_at_same_ns_keep_original_wire_order(self):
        raw = sample()
        raw["window"]["frames"][2] = request(8, 13, 1, 2)
        raw["boundaries"].insert(9, pulse(CHILD, 8, 13, 1))
        with self.assertRaisesRegex(ValueError, "pending_mismatch"):
            check.audit(raw)
        frames = raw["window"]["frames"]
        frames[1], frames[2] = frames[2], frames[1]
        self.assertEqual(check.audit(raw)["requests"], 3)

    def test_no_new_pending_without_an_attempt_even_after_the_last_idle_cut(self):
        raw = sample()
        raw["boundaries"].append(pulse(8, 315, 11, pending=1))
        with self.assertRaisesRegex(ValueError, "pending_without_attempt"):
            check.audit(raw)

    def test_count_advance_does_not_prove_fringe_history(self):
        for before in (True, False):
            raw = sample()
            if before:
                raw["boundaries"].insert(0, pulse(8, 1, 11, pending=1))
            else:
                raw["boundaries"].append(pulse(8, 315, 12, pending=1))
            with self.subTest(before=before), self.assertRaises(ValueError):
                check.audit(raw)

    def test_confirmed_history_on_both_fringes_never_extends_billing_coverage(self):
        seed = sample()
        expected = check.audit(seed)
        seed["boundaries"].insert(0, pulse(CHILD, 1, 11, pending=1))
        seed["boundaries"].append(pulse(CHILD, 315, 15, pending=1))
        frames = seed["window"]["frames"]
        frames[:0] = [request(1, 11, 8, 0), request(2, 11, 8, 1000, b"AE42")]
        frames.extend([request(313, 15, 10, 0), request(315, 15, 10, 1000, b"AE42")])
        # The opening pulse ties its write, the closing pulse its receipt.
        # Both histories are wholly outside the independently idle interval.
        self.assertEqual(check.audit(seed), expected)
        for where, replacement in (
            (0, pulse(CHILD, 1, 10, pending=1)),
            (-1, pulse(CHILD, 315, 16, pending=1)),
            (-1, pulse(CHILD, 315, 15, pending=2)),
            (-1, pulse(CHILD, 316, 15, pending=1)),
        ):
            raw = dict(seed, boundaries=list(seed["boundaries"]))
            raw["boundaries"][where] = replacement
            with self.subTest(where=where, frame=replacement), self.assertRaises(ValueError):
                check.audit(raw)

    def test_fringe_receipt_requires_original_order_even_at_equal_clocks(self):
        raw = sample()
        frames = raw["window"]["frames"]
        frames.extend([request(313, 15, 10, 0), request(314, 15, 10, 1, b"AE42"), request(314, 16, 1, 2)])
        raw["boundaries"].append(pulse(CHILD, 314, 16, pending=1))
        with self.assertRaises(ValueError):
            check.audit(raw)
        frames[-2], frames[-1] = frames[-1], frames[-2]
        self.assertEqual(check.audit(raw), check.audit(sample()))

    def test_supervisor_must_never_claim_its_childs_traffic(self):
        for parent in (1, 3, 5):
            raw = sample()
            raw["boundaries"][parent - 1] = pulse(parent, 2, 1)
            raw["boundaries"][9 + parent] = pulse(parent, 312, 1)
            with self.assertRaisesRegex(ValueError, "supervisor_counter"):
                check.audit(raw)
        raw = sample()
        raw["window"]["frames"].append(dict(request(315, 1, 1, 2), source=1))
        with self.assertRaisesRegex(ValueError, "supervisor_request"):
            check.audit(raw)

    def test_no_live_exit_code_or_private_stdout(self):
        result = subprocess.run(
            [sys.executable, "-B", "-S", check.__file__],
            text=True, input=json.dumps(sample()), capture_output=True,
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(json.loads(result.stdout)["status"], "INCOMPLETE_EVIDENCE")
        for private in ("frame_hex", "boot_domain", "aleph-perp", "received_ns"):
            self.assertNotIn(private, result.stdout)

