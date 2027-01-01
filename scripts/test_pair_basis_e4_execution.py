"""Synthetic validation of the serial 38-slot stop and its single residual pair."""

import copy
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_chain as chain
import pair_basis_e4_http as headers
import pair_basis_e4_orders as orders
from test_pair_basis_e4_reaudit import bundle as raw_bundle
from test_pair_basis_e4_timing import timed_bundle
from test_pair_basis_e4_witness import _both


def terminal(record, slot, leg):
    for item in record["orders"]["frames"]:
        raw = bytes.fromhex(item["frame_hex"])
        if len(raw) == orders.ORDER.size:
            parts = list(orders.ORDER.unpack(raw))
            if parts[5:8] == [slot, leg, 5]:
                return item, parts
    raise AssertionError("missing direct terminal")


class ExecutionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.seed = timed_bundle()

    def check_gap(self, data, case, gap):
        report = chain.audit(data)
        self.assertNotIn(case, report["consistent_cases"])
        self.assertIn(gap, report["coverage_gaps"][case])
        self.assertIn("unreachable_post_429", report["coverage_gaps"]["rate_limit"])
        self.assertEqual(report["http_429_diagnostics"]["POST"]["placements"], 1)
        self.assertFalse(report["live_authorized"] or report["provenance_verified"])

    def test_terminal_zero_never_proves_a_flat_pair(self):
        for slot, leg in ((0, 0), (0, 1), (15, 0)):
            with self.subTest(slot=slot, leg=leg):
                data = copy.deepcopy(self.seed)
                record = data["records"]["normal"]
                item, parts = terminal(record, slot, leg)
                parts[-1] = 0
                item["frame_hex"] = orders.ORDER.pack(*parts).hex()
                record["journal"]["orders"][2 * slot + leg]["filled_parts"] = 0
                self.check_gap(data, "normal", "zero_fill_stop_order")
                if slot == 15:
                    # Both HTTP receivers agree the first Arcus GET returned 404.
                    _both(record, 2, status=404)
                    self.check_gap(data, "normal", "zero_fill_stop_order")
                data["schema"] = chain.SCHEMA_V2
                self.assertIn("normal", chain.audit(data)["consistent_cases"])

    def test_previous_hedge_must_finish_before_next_slot(self):
        for delta in (-1, 0, 10):
            with self.subTest(delta=delta):
                data = copy.deepcopy(self.seed)
                record = data["records"]["normal"]
                item, parts = terminal(record, 0, 1)
                _, following = terminal(record, 1, 0)
                parts[3] = following[2] + delta
                item.update(frame_hex=orders.ORDER.pack(*parts).hex(), received_ns=parts[3])
                record["orders"]["frames"].sort(key=lambda f: f["received_ns"])
                if delta < 0:
                    self.assertIn("normal", chain.audit(data)["consistent_cases"])
                else:
                    self.check_gap(data, "normal", "overlapping_stop_orders")

    def test_original_slot_is_not_the_dispatch_rank(self):
        # The portfolio can put the larger matched HL position first.
        # The independent trial and AE43 must still agree on each original
        # slot. Journal rows are grouped per slot, not by portfolio rank.
        data = copy.deepcopy(self.seed)
        record = data["records"]["normal"]
        trial = data["capture"]["trials"]["normal"]
        for event in trial["streams"][0]["events"]:
            if event.get("slot") in (0, 1):
                event["slot"] = 1 - event["slot"]
        self.check_gap(data, "normal", "missing_or_inconsistent_chain")
        for item in record["orders"]["frames"]:
            raw = bytes.fromhex(item["frame_hex"])
            if len(raw) == orders.ORDER.size:
                frame = list(orders.ORDER.unpack(raw))
                if frame[5] in (0, 1):
                    frame[5] = 1 - frame[5]
                    item["frame_hex"] = orders.ORDER.pack(*frame).hex()
        report = chain.audit(data)
        self.assertIn("normal", report["consistent_cases"], report["coverage_gaps"]["normal"])
        self.assertFalse(report["dispatch_priority_verified"])
        self.assertFalse(report["live_authorized"] or report["provenance_verified"])
        self.assertIn("unreachable_post_429", report["coverage_gaps"]["rate_limit"])

    def test_serial_pass_cannot_return_to_an_earlier_partial_slot(self):
        # Each slot alone would satisfy the fill and residual quantities.
        # A released slot must not be revisited after switching slots.
        first = [(16, 0, 2, 1), (16, 1, 1, 1)]
        residual = [(16, 0, 1, 1), (16, 1, 1, 1)]
        pair = [(15, 0, 1, 1), (15, 1, 1, 1)]

        def gap(steps):
            groups, quantities = {}, {}
            for seq, (slot, leg, qty, fill) in enumerate(steps, 1):
                groups[seq] = [(2 * seq, 5, seq, 2 * seq - 1, 2 if leg else 12, slot, leg, qty, fill)]
                quantities[seq] = qty
            return chain._execution_gap(groups, quantities)

        self.assertIsNone(gap(first + residual + pair))
        self.assertEqual(gap(first + pair + residual), "unreachable_stop_order_sequence")
        self.assertEqual(gap(pair[:1] + first + residual + pair[1:]), "unreachable_stop_order_sequence")

    def test_partial_primary_pairs_once_and_matches_relative_hedge_sizes(self):
        data = copy.deepcopy(self.seed)
        case = "partial_fill"
        self.assertIn(case, chain.audit(data)["consistent_cases"])
        items = data["records"][case]["journal"]["orders"][-4:]
        self.assertEqual([row["leg"] for row in items], ["primary", "hedge"] * 2)
        # A full terminal reduces to 1/1 regardless of the requested size.
        # The journal still reveals a second hedge twice the correct size.
        items[-1].update(requested_parts=2, filled_parts=2)
        self.check_gap(data, case, "residual_quantity_mismatch")

    def test_unequal_slices_agree_on_both_legs(self):
        data = copy.deepcopy(self.seed)
        case = "partial_fill"
        record = data["records"][case]
        first, _, second, hedge = record["journal"]["orders"][-4:]
        item, parts = terminal(record, first["slot"], 0)
        first["requested_parts"] = parts[-2] = 3
        item["frame_hex"] = orders.ORDER.pack(*parts).hex()
        proofs = record["faults"][0]["terminals"]
        proofs[0]["requested_parts"] = 3
        for row in (second, hedge, proofs[1]):
            row.update(requested_parts=2, filled_parts=2)
        self.assertIn(case, chain.audit(data)["consistent_cases"])
        for row in (second, hedge, proofs[1]):
            row.update(requested_parts=1, filled_parts=1)
        self.check_gap(data, case, "residual_quantity_mismatch")

    def test_pool_read_precedes_every_primary_including_residual(self):
        for case, expected in (("normal", 23), ("partial_fill", 24)):
            frames = self.seed["records"][case]["http"]["frames"]
            probes = [i for i, f in enumerate(frames) if headers.decode(
                bytes.fromhex(f["frame_hex"]), f["received_ns"]).endpoint == 5]
            self.assertEqual(len(probes), expected)
            for index in (probes[0], probes[-1]):
                for changes in (dict(endpoint=3), dict(status=202), dict(status=503)):
                    with self.subTest(case=case, index=index, changes=changes):
                        data = copy.deepcopy(self.seed)
                        record = data["records"][case]
                        _both(record, index, **changes)
                        self.check_gap(data, case, "missing_arcus_pool_read")

    def test_pool_header_must_arrive_before_submission(self):
        data = copy.deepcopy(self.seed)
        record = data["records"]["normal"]
        _, order = record["http"]["frames"][:2]
        attempt = headers.decode(bytes.fromhex(order["frame_hex"]), order["received_ns"]).attempt_ns
        for channel in ("http", "witness"):
            record[channel]["frames"][0]["received_ns"] = attempt
        _both(record, 0, observed_ns=attempt)
        self.check_gap(data, "normal", "missing_arcus_pool_read")

    def test_older_exercises_cannot_prove_observed_pool_checks(self):
        data = timed_bundle(pool_reads=False)
        self.check_gap(data, "normal", "missing_arcus_pool_read")
        data["schema"] = chain.SCHEMA_V2
        self.assertIn("normal", chain.audit(data)["consistent_cases"])

    def test_residual_requires_two_complete_account_class_reads_and_listing(self):
        case = "partial_fill"
        frames = self.seed["records"][case]["http"]["frames"]
        last_probe = max(i for i, row in enumerate(frames) if headers.decode(
            bytes.fromhex(row["frame_hex"]), row["received_ns"]).endpoint == 5)
        for offset in (1, 2, 3):
            for status in (202, 206, 503):
                with self.subTest(offset=offset, status=status):
                    data = copy.deepcopy(self.seed)
                    _both(data["records"][case], last_probe + offset, status=status)
                    self.check_gap(data, case, "missing_residual_inventory")

    def test_inventory_attempt_must_follow_the_residual_pool_response(self):
        data = copy.deepcopy(self.seed)
        case = "partial_fill"
        record = data["records"][case]
        events = [headers.decode(bytes.fromhex(f["frame_hex"]), f["received_ns"])
                  for f in record["http"]["frames"]]
        i = max(k for k, event in enumerate(events) if event.endpoint == 5)
        tied = events[i + 1].attempt_ns
        for channel in ("http", "witness"):
            record[channel]["frames"][i]["received_ns"] = tied
        _both(record, i, observed_ns=tied)
        self.check_gap(data, case, "missing_residual_inventory")

    def test_residual_needs_both_hl_reads_after_the_first_hedge(self):
        from test_pair_basis_e4_reaudit import _with_pool_reads

        for venue in ("hl", "arcus"):
            for weight in ((2, 20) if venue == "hl" else (2, 40)):
                def without_read(rows, v=venue, w=weight):
                    result = _with_pool_reads(rows)
                    for i, row in enumerate(result):
                        if (row["kind"] == "runner" and not row.get("synthetic_pool")
                                and row["venue"] == v and row["weight"] == w
                                and i > 5 and any(x.get("synthetic_pool") for x in result[i-5:i])):
                            del result[i]
                            break
                    return result

                with self.subTest(venue=venue, weight=weight), patch(
                    "test_pair_basis_e4_reaudit._with_pool_reads", side_effect=without_read
                ):
                    data = timed_bundle()
                    self.check_gap(data, "partial_fill", "missing_residual_inventory")

    def test_partial_hedge_retry_is_exercise_only(self):
        with patch("test_pair_basis_e4_timing.raw_bundle", side_effect=lambda **_: raw_bundle()):
            data = timed_bundle()
        self.check_gap(data, "partial_fill", "unreachable_stop_order_sequence")
        data["capture"]["origin"] = "exercise"
        self.assertIn("partial_fill", chain.audit(data)["consistent_cases"])


if __name__ == "__main__":
    unittest.main()
