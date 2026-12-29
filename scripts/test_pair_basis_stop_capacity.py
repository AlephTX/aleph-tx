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

    def test_partial_fill_cannot_be_a_read(self):
        data = synthetic()
        rows = data["trials"]["partial_fill"]["attempts"]
        del rows[-5]["fault"]
        rows.insert(2, dict(kind="runner", offset_ms=0, venue="arcus", weight=2, fault="partial_fill"))
        result = check_capacity(data)
        self.assertIn("partial_fill_without_order", result["results"]["partial_fill"]["gaps"])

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

    def test_hedge_before_primary_and_terminal_proof_ordering_fail_closed(self):
        # Codex diagnostics.py counterexample: swapping slot 0 hedge before primary must fail closed.
        data = synthetic()
        for t in data["trials"].values():
            first = t["attempts"][2:4]
            self.assertEqual(first[1]["leg"], "hedge")
            first[0]["offset_ms"] = 50
            t["attempts"][2:4] = first[::-1]
        report = check_capacity(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(report["live_authorized"])
        for case in CASES:
            self.assertIn("hedge_before_primary", report["results"][case]["gaps"])

        # Hedge dispatched before primary's explicit terminal_proof_ms flags dependent_write_unverified.
        data2 = synthetic()
        rows = data2["trials"]["normal"]["attempts"]
        rows[2]["terminal_proof_ms"] = 50  # slot 0 primary at 0ms, proven at 50ms
        rows[3]["offset_ms"] = 25          # slot 0 hedge at 25ms < 50ms
        rep2 = check_capacity(data2)
        self.assertEqual(rep2["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("dependent_write_unverified", rep2["results"]["normal"]["gaps"])

        # Multi-slice primary retry: latest terminal_proof_ms (max, not min) governs hedge safety.
        data3 = synthetic()
        rows3 = data3["trials"]["normal"]["attempts"]
        rows3[2]["terminal_proof_ms"] = 20
        rows3.insert(
            3,
            dict(offset_ms=30, kind="order", slot=0, leg="primary", venue="hl", weight=1, terminal_proof_ms=80),
        )
        rows3[4]["offset_ms"] = 50  # slot 0 hedge at 50ms < retry proof 80ms
        rep3 = check_capacity(data3)
        self.assertEqual(rep3["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("dependent_write_unverified", rep3["results"]["normal"]["gaps"])

        # Arcus cancel_all (pool_units=1000) enforces 1000-unit cancel pool budget.
        data4 = synthetic()
        for row in data4["trials"]["normal"]["attempts"]:
            if row["kind"] == "final_cancel" and row["venue"] == "arcus":
                row["weight"] = 0
                row["pool_units"] = 1000
        data4["trials"]["normal"]["arcus_subaccount_pools"] = {
            "cancel": {
                "verified": True,
                "verification_source": "exercise_pool_ledger_v1",
                "window_ms": 60_000,
                "limit": 1000,
                "initial_available": 500,
                "external_used": 0,
            }
        }
        rep4 = check_capacity(data4)
        self.assertEqual(rep4["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("subaccount_pool_limit", rep4["results"]["normal"]["gaps"])

    def test_history_charges_can_land_at_opposite_ends_of_their_intervals(self):
        data = synthetic()
        trial = data["trials"]["normal"]
        trial["history_billing"] = dict(
            verified=True, verification_source="synthetic", debit_timing_bound="conservative_attempt_and_receipt"
        )
        rows = trial["attempts"]
        first = dict(kind="external", venue="hl", weight=0, history_rows=3,
                     offset_ms=-60_000, receipt_offset_ms=-59_999)
        rows[0:1] = [first, dict(rows[0], offset_ms=-59_999, weight=1040)]
        rows.insert(5, dict(first, offset_ms=1, receipt_offset_ms=2))
        # At +1ms both history charges, the background load and the first two
        # orders fit the inclusive window. Neither uniform endpoint scan sees this.
        result = check_capacity(data)["results"]["normal"]
        self.assertEqual(result["peak_weight"]["hl"], 1040 + 2 + 21 + 21)
        self.assertEqual(result["gaps"], ["sweep_reserve"])

        first["receipt_offset_ms"] = -60_000
        result = check_capacity(data)["results"]["normal"]
        self.assertEqual(result["peak_weight"]["hl"], 1063)
        self.assertEqual(result["gaps"], [])

    def test_verified_arcus_pool_and_history_billing_enforce_limits(self):
        data = synthetic()
        for t in data["trials"].values():
            for row in t["attempts"]:
                if row["kind"] == "order" and row["venue"] == "arcus":
                    row["weight"] = 0
            t["arcus_subaccount_pools"] = {
                "order": {
                    "verified": True,
                    "verification_source": "exercise_pool_ledger_v1",
                    "window_ms": 60_000,
                    "limit": 100,
                    "initial_available": 100,
                    "external_used": 0,
                }
            }
        ok_rep = check_capacity(data)
        self.assertEqual(ok_rep["status"], "TRACES_CONSISTENT")
        self.assertFalse(ok_rep["live_authorized"])

        # Exceeding subaccount order pool headroom fails closed with subaccount_pool_limit.
        data["trials"]["normal"]["arcus_subaccount_pools"]["order"]["initial_available"] = 20
        over_rep = check_capacity(data)
        self.assertEqual(over_rep["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("subaccount_pool_limit", over_rep["results"]["normal"]["gaps"])

        # Verified conservative history billing prices zero-weight history attempts into IP peak.
        data_h = synthetic()
        data_h["trials"]["normal"]["history_billing"] = {
            "verified": True,
            "verification_source": "exercise_history_receipts_v1",
            "debit_timing_bound": "conservative_attempt_and_receipt",
        }
        data_h["trials"]["normal"]["attempts"].insert(
            1, dict(offset_ms=-30_000, kind="external", venue="hl", weight=0, history_rows=25,
                    receipt_offset_ms=-29_999)
        )
        rep_h = check_capacity(data_h)
        self.assertEqual(rep_h["status"], "TRACES_CONSISTENT")
        # HL charge(25)[1] == 20 + ceil(25/20) = 22 added to peak 700 -> 722.
        self.assertEqual(rep_h["results"]["normal"]["peak_weight"]["hl"], 722)
        history = data_h["trials"]["normal"]["attempts"][1]
        history["weight"] = 1
        with self.assertRaisesRegex(ValueError, "history_rows_requires_zero_weight_history"):
            check_capacity(data_h)
        history["weight"] = 0
        del history["receipt_offset_ms"]
        self.assertIn("unpriced_attempt", check_capacity(data_h)["results"]["normal"]["gaps"])
