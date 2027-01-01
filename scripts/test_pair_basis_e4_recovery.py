"""Synthetic AE43 and AE47 recovery links with no accounts or live transport."""

import copy
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_chain as chain
import pair_basis_e4_orders as orders
import pair_basis_egress as wire
from test_pair_basis_e4_reaudit import INVENTORY, _with_pool_reads
from test_pair_basis_e4_timing import timed_bundle
from test_pair_basis_e4_witness import _both, _change
from test_pair_basis_stop_capacity import synthetic

CASES = ("lost_receipt", "timeout")
# Three Arcus inventory GETs between the disputed receipt and four final reads.
RECEIPT = -8
PLACEMENT = RECEIPT - 1


def _arcus_gaps(*, lookup=4, observed=5):
    """Dispute the synthetic final primary and retain the subsequent healthy hedge."""
    with patch("test_pair_basis_e4_reaudit._with_pool_reads",
               side_effect=lambda rows: _with_pool_reads(rows, recover_primary=True)):
        data = timed_bundle()
    for case in CASES:
        record = data["records"][case]
        rows = data["capture"]["trials"][case]["streams"][0]["events"]
        idx = next(i for i, r in enumerate(rows) if r.get("fault") == case)
        parent, read = rows[idx - len(INVENTORY) - 2:idx - len(INVENTORY)]
        hedge = rows[idx]
        parent["fault"] = hedge.pop("fault")
        ns, seq = parent["ns"], parent["seq"]
        read["ns"] = ns + lookup
        event, = record["faults"]
        event.update(seq=seq, attempt_ns=ns, observed_ns=ns + 2)
        event["terminals"][0].update(seq=seq, terminal_ns=ns + 7)

        # Place the exact child sequence in the independently recorded channels.
        attempt, = (f for f in record["meter"]["window"]["frames"]
                    if f["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] == read["seq"])
        packet = wire.FRAME.pack(b"AE41", read["seq"], read["ns"], 4, 2)
        attempt.update(frame_hex=packet.hex(), received_ns=read["ns"])
        _both(record, RECEIPT, attempt_ns=read["ns"], observed_ns=ns + observed)

        frames = record["orders"]["frames"]
        for frame in frames:
            raw = bytes.fromhex(frame["frame_hex"])
            if len(raw) != orders.ORDER.size:
                continue
            magic, old, at, stamp, kind, slot, leg, phase, qty, fill = orders.ORDER.unpack(raw)
            if old == seq and phase == 5:
                phase, stamp = 6, ns + 7
            elif old == hedge["seq"] and phase in (2, 3):
                old, at, stamp, kind, leg = seq, ns, ns + 3, 12, 0
            elif old == hedge["seq"] and phase == 6:
                phase = 5
            else:
                continue
            blob = orders.ORDER.pack(magic, old, at, stamp, kind, slot, leg, phase, qty, fill)
            frame.update(frame_hex=blob.hex(), received_ns=stamp)
        frames.sort(key=lambda f: f["received_ns"])
    return data


class RecoveryTests(unittest.TestCase):
    def test_bound_receipt_timeout_cannot_also_prove_a_direct_fill(self):
        data = timed_bundle()
        for cases in (data["capture"]["trials"], data["records"]):
            cases["timeout"] = cases.pop("normal")
        trial = data["capture"]["trials"]["timeout"]
        record = data["records"]["timeout"]
        headers = chain.witness.replay(record["witness"])
        target = next(
            r for r in trial["streams"][0]["events"]
            if r["kind"] == "runner" and r["ns"] >= trial["stop_ns"] and r["seq"] in headers
            and headers[r["seq"]].scope == chain.witness.RECEIPT
        )
        receipt = headers[target["seq"]]
        self.assertEqual(receipt.status, 200)
        target["fault"] = "timeout"
        record["faults"] = [
            dict(seq=target["seq"], attempt_ns=target["ns"], observed_ns=receipt.observed_ns + 1, outcome="timeout")
        ]
        verdict = chain.audit(data)
        self.assertNotIn("timeout", verdict["consistent_cases"])
        self.assertIn("unverified_direct_arcus_terminal", verdict["coverage_gaps"]["timeout"])

    def test_only_the_bound_recovery_attempt_can_satisfy_a_receipt_read(self):
        data = _arcus_gaps()
        name = "lost_receipt"
        trial, record = data["capture"]["trials"][name], data["records"][name]
        begin, end = trial["stop_ns"], trial["verified_ns"]
        attempts = chain._runner_frames(record["meter"]["window"], begin, end)
        headers = chain.witness.replay(record["witness"])
        parent = record["faults"][0]["seq"]
        receipt, = [h for h in headers.values() if h.scope == chain.witness.RECEIPT and h.parent_seq == parent]
        event = dict(seq=receipt.seq, attempt_ns=receipt.attempt_ns, observed_ns=receipt.observed_ns + 1,
                     outcome="timeout")
        # Exercise the witness layer separately from the one-fault-per-trial gate.
        before = chain.witness.compare(record, begin, end, attempts)
        self.assertEqual(before["recoveries_without_receipt"], 0)
        record["faults"].append(event)
        after = chain.witness.compare(record, begin, end, attempts)
        self.assertEqual(after["recoveries_without_receipt"], 1)
        self.assertEqual(after["direct_fills_without_receipt"], 0)

    def test_timed_out_pool_body_does_not_prove_headroom_even_with_http_200(self):
        data = timed_bundle()
        for cases in (data["capture"]["trials"], data["records"]):
            cases["timeout"] = cases.pop("normal")
        trial = data["capture"]["trials"]["timeout"]
        record = data["records"]["timeout"]
        row = next(r for r in trial["streams"][0]["events"] if r["kind"] == "runner" and r["ns"] >= trial["stop_ns"])
        header = chain.headers.replay(record["http"])[row["seq"]]
        self.assertEqual((header.endpoint, header.status), (5, 200))
        row["fault"] = "timeout"
        record["faults"] = [
            dict(seq=row["seq"], attempt_ns=row["ns"], observed_ns=header.observed_ns + 1, outcome="timeout")
        ]
        result = chain.audit(data)
        self.assertNotIn("timeout", result["consistent_cases"])
        self.assertIn("missing_arcus_pool_read", result["coverage_gaps"]["timeout"])
        self.assertNotIn("unreachable_portfolio_deadline", result["coverage_gaps"]["timeout"])

    def check_cases(self, data, accepted, gap=None):
        result = chain.audit(data)
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])
        self.assertIn("normal", result["consistent_cases"])
        self.assertNotIn("rate_limit", result["consistent_cases"])
        for case in CASES:
            self.assertEqual(case in result["consistent_cases"], accepted, result["coverage_gaps"][case])
            if gap:
                self.assertIn(gap, result["coverage_gaps"][case])
        return result

    def test_recovered_hedge_cannot_borrow_the_final_sweep(self):
        for omitted in range(len(INVENTORY)):
            def drop_read(rows, offset=omitted):
                result = _with_pool_reads(rows)
                for index, row in enumerate(result):
                    if row.get("fault") in CASES:
                        del result[index + 1 + offset]
                        break
                return result

            with self.subTest(omitted=omitted), patch(
                "test_pair_basis_e4_reaudit._with_pool_reads", side_effect=drop_read
            ):
                data = timed_bundle()
                self.check_cases(data, False, "missing_recovery_inventory")
                data["capture"]["origin"] = "exercise"
                exercise = chain.audit(data)
                self.assertEqual(exercise["status"], "EXERCISE_ONLY")
                self.assertTrue(set(CASES) <= set(exercise["consistent_cases"]))
                self.assertFalse(exercise["live_authorized"])

    def test_inventory_attempt_must_be_strictly_after_terminal(self):
        def tie_read(rows):
            result = _with_pool_reads(rows)
            for i, row in enumerate(result):
                if row.get("fault") in CASES:
                    # _time_order moves the hedge 2000 ns. Its synthetic
                    # terminal is 2 ns later, tied with the first GET.
                    result[i + 1]["ns"] = row["ns"] + 2002
            return result

        with patch("test_pair_basis_e4_reaudit._with_pool_reads", side_effect=tie_read):
            self.check_cases(timed_bundle(), False, "missing_recovery_inventory")

    def test_recovered_primary_requires_both_accounts_before_hedge(self):
        # A receipt, a pool probe or an incomplete response cannot stand
        # in for a successful inventory GET, even on both HTTP channels.
        for change in (dict(endpoint=5), dict(status=206), dict(status=404)):
            data = _arcus_gaps()
            for case in CASES:
                _both(data["records"][case], RECEIPT + 1, **change)
            self.check_cases(data, False, "missing_recovery_inventory")
        for primary in (True, False):
            data = _arcus_gaps() if primary else timed_bundle()
            for case in CASES:
                record = data["records"][case]
                rows = data["capture"]["trials"][case]["streams"][0]["events"]
                bound = next(r["ns"] for r in rows if r["kind"] == "final_cancel")
                if primary:
                    bound = max(r["ns"] for r in rows if r.get("leg") == "hedge")
                # Delay the last inventory header to the next order or
                # cancel boundary. Neither belongs to this proof window.
                for side in ("http", "witness"):
                    record[side]["frames"][RECEIPT + 3]["received_ns"] = bound
                _both(record, RECEIPT + 3, observed_ns=bound)
            self.check_cases(data, False, "missing_recovery_inventory")

    def test_recovery_requires_an_actual_bound_read(self):
        plan = synthetic()
        for case in CASES:
            rows = plan["trials"][case]["attempts"]
            rows[-6]["fault"] = rows[-5].pop("fault")
        with patch("test_pair_basis_e4_http.synthetic", return_value=plan):
            data = timed_bundle()
        self.check_cases(data, False, "unverified_arcus_recovery_terminal")
        data["schema"] = chain.SCHEMA_V2
        self.check_cases(data, True)
        # A missing HL receipt can be recovered without Arcus placement
        # evidence. Expiry of the portfolio send deadline is a different event.
        result = chain.audit(timed_bundle())
        self.assertIn("lost_receipt", result["consistent_cases"])
        self.assertNotIn("timeout", result["consistent_cases"])
        self.assertIn("unreachable_portfolio_deadline", result["coverage_gaps"]["timeout"])

    def test_phase_three_cannot_fit_the_observed_38_slot_stop(self):
        for make in (timed_bundle, _arcus_gaps):
            data = make()
            result = chain.audit(data)
            self.assertIn("unreachable_portfolio_deadline", result["coverage_gaps"]["timeout"])
            self.assertNotIn("timeout", result["consistent_cases"])
            self.assertIn("unreachable_post_429", result["coverage_gaps"]["rate_limit"])
            self.assertNotIn("unreachable_portfolio_deadline", result["coverage_gaps"]["lost_receipt"])
            data["capture"]["origin"] = "exercise"
            control = chain.audit(data)
            self.assertIn("timeout", control["consistent_cases"])
            self.assertEqual(control["status"], "EXERCISE_ONLY")

    def test_recovery_requires_the_same_parent_and_a_complete_response(self):
        seed = _arcus_gaps()
        for status in (200, 202):
            data = copy.deepcopy(seed)
            for case in CASES:
                _both(data["records"][case], PLACEMENT, status=status)
            result = chain.audit(data)
            self.assertIn("lost_receipt", result["consistent_cases"])
            self.assertNotIn("timeout", result["consistent_cases"])
            self.assertIn("unreachable_arcus_timeout_binding", result["coverage_gaps"]["timeout"])
            for case in CASES:
                self.assertEqual(result["witness_diagnostics"][case]["recovery_reads"], 1)
            # Only a synthetic protocol control can retain this expired ID.
            data["capture"]["origin"] = "exercise"
            control = chain.audit(data)
            self.assertIn("timeout", control["consistent_cases"])
            self.assertEqual(control["status"], "EXERCISE_ONLY")
        for status in (202, 204, 206, 301, 404, 429, 500):
            with self.subTest(status=status):
                data = copy.deepcopy(seed)
                for case in CASES:
                    _both(data["records"][case], RECEIPT, status=status)
                self.check_cases(data, False)
        for fields in (dict(parent_seq=1), dict(slot=36), dict(leg=1), dict(endpoint=5),
                       dict(scope=0, parent_seq=0, slot=255, leg=255)):
            with self.subTest(fields=fields):
                data = copy.deepcopy(seed)
                for case in CASES:
                    _change(data["records"][case]["witness"]["frames"][RECEIPT], **fields)
                self.check_cases(data, False)

    def test_timing_does_not_create_a_recovery_link(self):
        # The receipt must be distinct from an earlier submission poll.
        for at, seen in ((1, 2), (1, 5), (3, 5), (4, 7), (4, 8)):
            with self.subTest(at=at, seen=seen):
                self.check_cases(_arcus_gaps(lookup=at, observed=seen), False)
        data = _arcus_gaps()
        for case in CASES:
            record = data["records"][case]
            _change(record["witness"]["frames"][RECEIPT], scope=0, parent_seq=0, slot=255, leg=255)
            _both(record, RECEIPT, endpoint=3)
        self.check_cases(data, False, "unverified_arcus_recovery_terminal")

    def test_recovery_cannot_cross_source_placement_or_rate_limit_fence(self):
        for change in ("wrong_source", "unconfirmed_parent", "limited"):
            with self.subTest(change=change):
                data = _arcus_gaps()
                for case in CASES:
                    record = data["records"][case]
                    seq = record["faults"][0]["seq"]
                    if change == "wrong_source":
                        attempt, = (
                            f for f in record["meter"]["window"]["frames"]
                            if f["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] == seq + 1
                        )
                        attempt["source"] = 1
                    if change == "unconfirmed_parent":
                        _both(record, PLACEMENT, status=206)
                    if change == "limited":
                        for frame in record["orders"]["frames"]:
                            raw = bytes.fromhex(frame["frame_hex"])
                            if len(raw) != orders.ORDER.size:
                                continue
                            event = list(orders.ORDER.unpack(raw))
                            if event[1] == seq and event[7] in (2, 3):
                                event[7] = 4
                                frame["frame_hex"] = orders.ORDER.pack(*event).hex()
                self.check_cases(data, False, "inconsistent_http_witness")

    def test_failed_recovery_preserves_real_429_diagnostic(self):
        data = _arcus_gaps()
        for case in CASES:
            record = data["records"][case]
            _both(record, RECEIPT, status=429)
            frames = record["orders"]["frames"]
            frames.remove(next(f for f in frames if len(f["frame_hex"]) == 2 * orders.ORDER.size
                               and orders.ORDER.unpack(bytes.fromhex(f["frame_hex"]))[7] == 6))
        report = self.check_cases(data, False, "unexpected_http_429")
        for case in CASES:
            counts = report["witness_diagnostics"][case]
            self.assertEqual((counts["recovery_reads"], counts["receipt_429"]), (1, 1))


if __name__ == "__main__":
    unittest.main()
