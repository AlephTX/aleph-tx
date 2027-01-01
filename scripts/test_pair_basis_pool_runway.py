"""Synthetic v3, meter and capacity checks for cumulative Arcus action headroom."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_chain as chain
import pair_basis_egress as wire
from pair_basis_stop_capacity import ARCUS_POOLS, RollingCharges, order_pool_snapshot, validate_arcus_pool_proof
from test_pair_basis_e4_pool_actions import add_action
from test_pair_basis_e4_timing import timed_bundle


def _proof(available, *, window: object = 60_000, external=0):
    return dict(
        verified=True,
        verification_source="synthetic",
        window_ms=window,
        limit=50_000,
        initial_available=available,
        external_used=external,
    )


class PoolRunwayTests(unittest.TestCase):
    def test_snapshot_boundaries_competing_usage_and_no_credit(self):
        address = "0x" + "a" * 40
        for used in (-500, 0, 1, 22, 23, 24, 46, 47):
            for extra in (0, 1, 22):
                pool = dict(used=used, cap=46, nextAvailableMs=0)
                raw = dict(address=address, accountIndex=3, order=pool, cancel=pool.copy())
                report = order_pool_snapshot(
                    raw, address=address, account_index=3, elapsed_ns=749_999_999, other_debits=extra
                )
                available = 46 - max(0, used) - extra
                self.assertEqual(report["covers_primaries"], available >= 23)
                self.assertEqual(report["covers_one_residual"], available >= 24)
                self.assertEqual(report["covers_one_residual_per_slot"], available >= 46)
                self.assertFalse(report["e4_credit"] or report["live_authorized"] or report["fence_released"])
                self.assertNotIn(address, str(report))

    def test_reject_unbound_late_and_contradictory_snapshots(self):
        address = "0x" + "a" * 40
        pool = dict(used=1, cap=46, nextAvailableMs=0)
        raw = dict(address=address, accountIndex=3, order=pool, cancel=pool.copy())
        args = dict(address=address, account_index=3, elapsed_ns=1, other_debits=0)
        for field, value in (
            ("address", "0x" + "b" * 40),
            ("account_index", 4),
            ("elapsed_ns", 750_000_000),
            ("other_debits", -1),
            ("other_debits", True),
        ):
            with self.assertRaises(ValueError):
                order_pool_snapshot(raw, **dict(args, **{field: value}))
        for key in ("order", "cancel"):
            for field, value in (("used", False), ("cap", 2**63), ("nextAvailableMs", 1), ("used", -(2**63) - 1)):
                with self.assertRaises(ValueError):
                    order_pool_snapshot(dict(raw, **{key: dict(pool, **{field: value})}), **args)

    def test_v3_one_remaining_unit_cannot_cover_23_markets(self):
        data = timed_bundle()
        for trial in data["capture"]["trials"].values():
            trial["arcus_subaccount_pools"]["order"] = _proof(1, window=1)
        verdict = chain.audit(data)
        self.assertFalse(verdict["live_authorized"])
        self.assertIn("unreachable_post_429", verdict["coverage_gaps"]["rate_limit"])
        for case in data["capture"]["trials"]:
            self.assertNotIn(case, verdict["consistent_cases"])
            self.assertIn("subaccount_pool_limit", verdict["results"][case]["gaps"])

    def test_v3_proof_requires_every_reduction_including_partial_retry(self):
        data = timed_bundle()
        for trial in data["capture"]["trials"].values():
            trial["arcus_subaccount_pools"]["order"] = _proof(25, window=1, external=2)
        verdict = chain.audit(data)
        self.assertEqual(set(verdict["consistent_cases"]), {"normal", "lost_receipt"})
        self.assertIn("unreachable_portfolio_deadline", verdict["coverage_gaps"]["timeout"])
        self.assertNotIn("subaccount_pool_limit", verdict["coverage_gaps"]["timeout"])
        self.assertIn("subaccount_pool_limit", verdict["coverage_gaps"]["partial_fill"])
        self.assertIn("unreachable_post_429", verdict["coverage_gaps"]["rate_limit"])
        data["capture"]["trials"]["partial_fill"]["arcus_subaccount_pools"]["order"]["initial_available"] += 1
        verdict = chain.audit(data)
        self.assertIn("partial_fill", verdict["consistent_cases"])
        self.assertNotIn("rate_limit", verdict["consistent_cases"])
        self.assertFalse(verdict["live_authorized"] or verdict["provenance_verified"])

    def test_v3_pre_stop_order_outlives_sixty_second_ip_window(self):
        data = timed_bundle()
        row, proof = add_action(data, 12)
        trial = data["capture"]["trials"]["normal"]
        row["ns"] = trial["stop_ns"] - 59_000_000_000
        frames = data["records"]["normal"]["meter"]["window"]["frames"]
        for frame in frames:
            if frame["source"] == 0:
                magic, seq, _, code, weight = wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))
                if seq == row["seq"]:
                    blob = wire.FRAME.pack(magic, seq, row["ns"], code, weight)
                    frame.update(frame_hex=blob.hex(), received_ns=row["ns"])
                    break
        else:
            self.fail("missing synthetic action")
        frames.sort(key=lambda f: f["received_ns"])
        proof.update(limit=50_000, initial_available=23)
        verdict = chain.audit(data)
        self.assertEqual(verdict["coverage_gaps"]["normal"], ["subaccount_pool_limit"])
        self.assertIn("subaccount_pool_limit", verdict["results"]["normal"]["gaps"])
        self.assertNotIn("normal", verdict["consistent_cases"])
        proof["initial_available"] = 24
        self.assertIn("normal", chain.audit(data)["consistent_cases"])

    def test_independent_meter_cannot_reclaim_units_by_waiting_or_changing_producer(self):
        meter = wire.Observation({(1, 10): "one", (1, 20): "two"}, 1)
        for pid, stamp in ((10, 1_000_000), (20, 61_000_000_000)):
            meter.accept(pid, wire.FRAME.pack(b"AE41", 1, stamp, 12, 0), stamp)
        summary = meter.summary(62_000_000_000, pool_evidence={"order": _proof(1)})
        self.assertEqual(summary["arcus_pool_attempts"], {"order": 2})
        self.assertEqual(summary["errors"], {"subaccount_pool_limit": 1})

    def test_background_debits_before_ip_window_keep_their_account_cost(self):
        # This producer is covered by AE45. Its last action is outside the IP
        # minute yet still shares an account pool with all 23 submissions.
        for code, gap in (
            (12, "subaccount_pool_limit"),
            (13, None),
            (14, "unverified_arcus_cancel_all_charge"),
            (15, "unverified_arcus_schedule_cancel_charge"),
        ):
            with self.subTest(code=code):
                data = timed_bundle()
                trial = data["capture"]["trials"]["normal"]
                meter = data["records"]["normal"]["meter"]
                when = trial["stop_ns"] - 60_500_000_000
                stream = next(s for s in trial["streams"] if s["source"] == 4)
                (event,) = stream["events"]
                event.update(ns=when, venue="arcus")
                del event["history_rows"], event["receipt_ns"]
                frames = meter["window"]["frames"]
                frames[:] = [row for row in frames if row["source"] != 4]
                blob = wire.FRAME.pack(b"AE41", event["seq"], when, code, 0)
                frames.append(dict(source=4, received_ns=when, frame_hex=blob.hex()))
                frames.sort(key=lambda row: row["received_ns"])
                diag = next(s for s in meter["diagnostics"]["sources"] if s["source"] == 4)
                diag["last_attempt_ns"] = when
                trial["arcus_subaccount_pools"] = {
                    k: _proof(23 if k == "order" else 5000) for k in ("order", "cancel", "schedule_calls")
                }
                result = chain.audit(data)
                self.assertEqual(result["coverage_gaps"]["normal"], [gap] if gap else [])
                self.assertEqual("normal" in result["consistent_cases"], gap is None)
                self.assertFalse(result["live_authorized"])

    def test_no_automatic_credits_on_any_action_or_external_load(self):
        for name, units in ARCUS_POOLS.values():
            for window in (1, 60_000, 100_000):
                for remaining in (0, 1, 21, 22, 23, 24):
                    events = {name: [(-59_999, units), *((i * 100, units) for i in range(23))]}
                    proof = {name: _proof(remaining * units + 3, window=window, external=3)}
                    want = {"subaccount_pool_limit"} if remaining < 24 else set()
                    self.assertEqual(validate_arcus_pool_proof(proof, events), want)
                    events[name].reverse()
                    self.assertEqual(validate_arcus_pool_proof(proof, events), want)

    def test_malformed_evidence_stays_unverified_and_ip_limit_remains_rolling(self):
        for bad in (None, False, 0, -1, "60000"):
            gaps = validate_arcus_pool_proof({"order": _proof(23, window=bad)}, {"order": [(1, 1)]})
            self.assertEqual(gaps, {"unverified_subaccount_pool"})
        ledger = RollingCharges()
        self.assertEqual(ledger.add(-60_000, "arcus", 5), 5)
        self.assertEqual(ledger.add(0, "arcus", 1), 6)
        self.assertEqual(ledger.add(1, "arcus", 1), 2)


if __name__ == "__main__":
    unittest.main()
