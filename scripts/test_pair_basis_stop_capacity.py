"""Synthetic stop traces only. Failed flat proofs cannot pass a capacity review."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from pair_basis_stop_capacity import CASES, check_capacity


def synthetic() -> dict:
    def trial(case: str) -> dict:
        attempts: list[dict] = [
            dict(offset_ms=-60_000, kind="external", venue="hl", weight=698),
            dict(offset_ms=-20_000, kind="runner", venue="arcus", weight=444),
        ]
        for i in range(38):
            for leg, venue in (("primary", "hl" if i < 15 else "arcus"), ("hedge", "hl")):
                attempts.append(dict(offset_ms=i * 100, kind="order", slot=i, leg=leg, venue=venue, weight=1))
        if case != "normal":
            attempts[-1]["fault"] = case
        for phase in ("final_cancel", "final_verify"):
            for v in ("hl", "arcus"):
                attempts.append(dict(offset_ms=30_000, kind=phase, venue=v, weight=20))
        return dict(
            shared_ip_complete=True,
            attempts_complete=True,
            initial_paired_slots=38,
            open_orders=0,
            unresolved_intents=0,
            remaining_positions=0,
            flat_verified_slots=list(range(38)),
            dependent_writes_without_proof=0,
            verification_finished_ms=39_999,
            attempts=attempts,
        )

    return dict(schema="pair_basis_stop_capacity_v1", trials={key: trial(key) for key in CASES})


class CapacityTests(unittest.TestCase):
    def test_stop_instant_counts_load_before_first_dispatch(self):
        data = synthetic()
        attempts = data["trials"]["normal"]["attempts"]
        attempts[0]["weight"] = 1201
        for row in attempts:
            if row["offset_ms"] == 0:
                row["offset_ms"] = 1
        result = check_capacity(data)["results"]["normal"]
        self.assertEqual(result["peak_weight"]["hl"], 1201)
        self.assertIn("shared_limit", result["gaps"])
        self.assertIn("sweep_reserve", result["gaps"])

    def test_order_venue_must_match_retries_and_portfolio(self):
        for case in ("wrong_mix", "wrong_hedge", "retry", "slot_swap"):
            with self.subTest(case=case):
                data = synthetic()
                rows = data["trials"]["timeout"]["attempts"]
                primary, hedge = rows[2:4]
                if case == "wrong_mix":
                    primary["venue"] = "arcus"
                elif case == "wrong_hedge":
                    hedge["venue"] = "arcus"
                elif case == "retry":
                    rows.insert(3, dict(primary, venue="arcus"))
                else:
                    primary["venue"], rows[32]["venue"] = "arcus", "hl"
                result = check_capacity(data)
                self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
                self.assertIn("venue_mismatch", result["results"]["timeout"]["gaps"])

    def test_wrong_portfolio_in_all_trials_fails_even_if_consistent(self):
        data = synthetic()
        for trial in data["trials"].values():
            for row in trial["attempts"]:
                if row["kind"] == "order":
                    row["venue"] = "hl"
        self.assertEqual(check_capacity(data)["status"], "INCOMPLETE_EVIDENCE")

    def test_same_millisecond_boundary_reserve_and_hard_limits(self):
        data = synthetic()
        report = check_capacity(data)
        self.assertEqual(report["status"], "TRACES_CONSISTENT")
        self.assertFalse(report["live_authorized"])
        self.assertEqual(report["results"]["normal"]["peak_weight"]["hl"], 700)
        external = data["trials"]["normal"]["attempts"][0]
        for weight, gap in ((1070, None), (1071, "sweep_reserve"), (1199, "shared_limit")):
            external["weight"] = weight
            result = check_capacity(data)["results"]["normal"]
            if gap:
                self.assertIn(gap, result["gaps"])
            else:
                self.assertEqual(result["gaps"], [])

    def test_inconclusive_scenarios_stay_incomplete(self):
        for key, value in (
            ("verification_finished_ms", 40000),
            ("shared_ip_complete", False),
            ("flat_verified_slots", [0] * 38),
            ("remaining_positions", 1),
            ("open_orders", 1),
            ("dependent_writes_without_proof", 1),
            ("unresolved_intents", 1),
        ):
            data = synthetic()
            data["trials"]["lost_receipt"][key] = value
            self.assertEqual(check_capacity(data)["status"], "INCOMPLETE_EVIDENCE")
        data = synthetic()
        data["trials"]["timeout"] = data["trials"]["normal"]
        self.assertIn("missing_or_wrong_fault", check_capacity(data)["results"]["timeout"]["gaps"])
        del data["trials"]["timeout"]
        self.assertEqual(check_capacity(data)["missing_cases"], ["timeout"])
        last = data["trials"]["partial_fill"]["attempts"][-5]
        last["offset_ms"] = 30_000
        result = check_capacity(data)["results"]["partial_fill"]
        self.assertIn("write_deadline_or_phase", result["gaps"])

    def test_zero_weight_arcus_pools_and_unpriced_attempts_fail_closed(self):
        data = synthetic()
        for row in data["trials"]["normal"]["attempts"]:
            if row["kind"] == "order" and row["venue"] == "arcus":
                row["weight"] = 0
        report = check_capacity(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(report["live_authorized"])
        self.assertIn("unverified_subaccount_pool", report["results"]["normal"]["gaps"])

        data2 = synthetic()
        data2["trials"]["normal"]["attempts"][0]["weight"] = 0
        report2 = check_capacity(data2)
        self.assertEqual(report2["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("unpriced_attempt", report2["results"]["normal"]["gaps"])

        data3 = synthetic()
        data3["trials"]["normal"]["attempts"][2]["weight"] = 0  # HL order
        with self.assertRaisesRegex(ValueError, "non_positive_ip_weight"):
            check_capacity(data3)
