"""Exhaustive small-lot checks and full-size synthetic stop curves."""

import itertools
import json
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_fence_exposure as model


def projection(*, held=True) -> dict:
    return dict(
        schema=model.SCHEMA,
        post_cancel=True,
        no_pending=True,
        no_orders=True,
        slots=[
            dict(
                slot=i,
                primary_bucket="hl" if i < 15 else "arcus",
                primary=2 if held else 0,
                hedge=-2 if held else 0,
                primary_step=1,
                hedge_step=1,
                priority_score=1000 if held else 0,
                risk_per_atom=1,
            )
            for i in range(38)
        ],
    )


def cuts(data, bucket, leg="primary"):
    return [c for c in model.analyze(data)["cuts"] if c["bucket"] == bucket and c["leg"] == leg]


class FenceExposureTests(unittest.TestCase):
    def test_complete_arcus_curve_matches_existing_rehearsal_endpoints(self):
        data = projection()
        result = model.analyze(data)
        self.assertEqual(len(result["cuts"]), 76)
        self.assertFalse(
            any(result[k] for k in ("e4_credit", "live_authorized", "flat_verified", "provenance_verified"))
        )
        self.assertEqual((result["e4_write_ms"], result["e4_verify_ms"]), (30_000, 40_000))
        arcus = cuts(data, "arcus")
        for i, cut in enumerate(arcus):
            self.assertEqual(cut["untouched_nonzero_locked_legs"], 22 - i)
            self.assertEqual(cut["verified_ceiling_pending"], 15 + i)
            self.assertEqual(cut["physical_flat_ceiling"], 15 + i)
            self.assertEqual(cut["verified_ceiling_if_proven_full"], 16 + i)
            self.assertEqual(cut["legs_remaining_zero_fill"], 46 - 2 * i)
            self.assertEqual(cut["legs_remaining_full_fill"], 45 - 2 * i)
            self.assertEqual(cut["imbalance_zero_fill_bps"], 0)
            self.assertEqual(cut["imbalance_full_fill_bps"], 132)
            self.assertEqual(cut["tail_gross_relief_ceiling_bps"], 0)
        self.assertEqual(arcus[0]["depleted_no_credits_floor_ms"], 210_000)
        self.assertTrue(arcus[-5]["exceeds_e4_write_even_from_signal"])
        self.assertFalse(arcus[-4]["exceeds_e4_write_even_from_signal"])

    def test_flat_siblings_still_need_a_fresh_sweep(self):
        data = projection(held=False)
        data["slots"][17].update(primary=-4, hedge=4)
        (only,) = cuts(data, "arcus")
        self.assertEqual(only["untouched_nonzero_locked_legs"], 0)
        self.assertEqual(only["physical_flat_ceiling"], 37)
        self.assertEqual(only["omitted_flat_pairs"], 22)
        self.assertEqual(only["verified_ceiling_pending"], 15)
        self.assertEqual(only["verified_ceiling_if_proven_full"], 16)
        self.assertEqual(only["imbalance_full_fill_bps"], 5000)

    def test_shared_hl_fence_blocks_hedges_in_both_primary_lanes(self):
        data = projection()
        first = cuts(data, "hl")[0]
        self.assertEqual(first["untouched_nonzero_locked_legs"], 51)
        self.assertEqual(first["legs_remaining_full_fill"], 75)
        self.assertEqual(first["verified_ceiling_if_proven_full"], 0)
        self.assertNotIn("depleted_no_credits_floor_ms", first)
        hedge = cuts(data, "hl", "hedge")[0]
        self.assertEqual(hedge["legs_remaining_zero_fill"], 75)
        self.assertEqual(hedge["legs_remaining_full_fill"], 74)
        self.assertEqual(hedge["verified_ceiling_pending"], 0)
        self.assertEqual(hedge["verified_ceiling_if_proven_full"], 1)
        self.assertEqual(hedge["imbalance_zero_fill_bps"], 132)
        self.assertEqual(hedge["imbalance_full_fill_bps"], 0)

    def test_runtime_priority_ties_use_slot_index_and_never_json_order(self):
        data = projection(held=False)
        rows = data["slots"]
        rows[0].update(primary=12, hedge=-12, priority_score=9999)
        rows[15].update(primary=2, hedge=-2, priority_score=9999)
        rows[16].update(primary=-1, priority_score=2)
        rows[17].update(hedge=4, priority_score=9)
        a = model.analyze(data)
        rows.reverse()
        self.assertEqual(model.analyze(data), a)
        self.assertEqual(
            [(c["dispatch_rank"], c["bucket"], c["leg"]) for c in a["cuts"]],
            [
                (1, "hl", "hedge"),
                (2, "arcus", "primary"),
                (3, "hl", "primary"),
                (3, "hl", "hedge"),
                (4, "arcus", "primary"),
                (4, "hl", "hedge"),
            ],
        )
        self.assertEqual(cuts(data, "arcus")[0]["physical_flat_ceiling"], 37)

    def test_protected_inventory_step_rounding_and_no_cross_market_netting(self):
        data = projection(held=False)
        rows = data["slots"]
        rows[15].update(primary=1, priority_score=1000)
        rows[16].update(primary=-3, hedge=8, hedge_step=2, risk_per_atom=2)
        rows[17].update(primary=3, hedge=-8, hedge_step=2, risk_per_atom=2)
        rows[18].update(primary=1, hedge=4, hedge_step=2)
        first = cuts(data, "arcus")[0]
        # 50 marked gross. Each healthy +/-8 can lose only four lots.
        # The same-sign hedge is unpaired. The two opposing imbalances cannot cancel.
        self.assertEqual(first["tail_gross_floor_bps"], 5800)
        self.assertEqual(first["tail_fenced_gross_bps"], 2600)
        self.assertEqual(first["tail_protected_or_step_bound_bps"], 3200)
        self.assertEqual(first["tail_gross_relief_ceiling_bps"], 4000)
        self.assertEqual(first["imbalance_full_fill_bps"], 1000)
        self.assertEqual(first["imbalance_zero_fill_bps"], 1200)

    def test_bruteforce_all_non_crossing_single_leg_reductions(self):
        for a, b, step in itertools.product(range(-8, 9), range(-8, 9), range(1, 6)):
            if a % step:
                continue
            remain = model._healthy(a, b, step)
            possible = []
            for fill in range(0, abs(a) + 1, step):
                after = a - fill if a >= 0 else a + fill
                if a * b < 0 and abs(after) < min(abs(a), abs(b)):
                    continue
                possible.append(after)
            self.assertEqual(remain, min(possible, key=abs))
            self.assertLessEqual(abs(remain + b), abs(a + b))

    def test_every_partial_is_inside_endpoint_envelope(self):
        for p, h in itertools.product(range(-5, 6), repeat=2):
            if p == 0:
                continue
            data = projection(held=False)
            data["slots"][15].update(primary=p, hedge=h)
            (only,) = cuts(data, "arcus")
            gross = abs(p) + abs(h)
            risks = [(10_000 * abs((k if p > 0 else -k) + h) + gross - 1) // gross for k in range(abs(p) + 1)]
            self.assertEqual(max(risks), max(only["imbalance_zero_fill_bps"], only["imbalance_full_fill_bps"]))

    def test_small_gross_and_non_integral_ratio_bounds_are_outward_rounded(self):
        data = projection(held=False)
        rows = data["slots"]
        rows[15].update(primary=-1, priority_score=9)
        rows[16].update(primary=1, hedge=1)
        first = cuts(data, "arcus")[0]
        self.assertEqual(first["tail_gross_floor_bps"], 3333)
        self.assertEqual(first["tail_gross_relief_ceiling_bps"], 3334)
        self.assertEqual(first["imbalance_zero_fill_bps"], 6667)

    def test_single_healthy_orphan_can_dispatch_and_get_a_sweep(self):
        data = projection(held=False)
        rows = data["slots"]
        rows[15].update(primary=-3, priority_score=9)
        rows[16].update(hedge=2, priority_score=1)
        first = cuts(data, "arcus")[0]
        self.assertEqual(first["physical_flat_ceiling"], 38)
        self.assertEqual(first["omitted_flat_pairs"], 21)
        self.assertEqual(first["verified_ceiling_pending"], 16)
        self.assertEqual(first["verified_ceiling_if_proven_full"], 17)

    def test_dual_domain_tail_matches_independent_feasible_set(self):
        # Enumerate both legs and both shared domains, including pairs
        # whose two legs draw from the same venue-family budget.
        for venue, fence, p, h in itertools.product(("hl", "arcus"), ("hl", "arcus"), range(-3, 4), range(-4, 5, 2)):
            pair = model.Pair(0, venue, p, h, 1, 2, 1, 0)

            def candidates(q, step, blocked):
                return [q] if blocked else [(k if q > 0 else -k) for k in range(0, abs(q) + 1, step)]

            pairs = itertools.product(candidates(p, 1, venue == fence), candidates(h, 2, fence == "hl"))
            preserve = p * h < 0 and (venue == fence or fence == "hl")
            feasible = [(x, y) for x, y in pairs if not preserve or min(abs(x), abs(y)) >= min(abs(p), abs(h))]
            best = min(feasible, key=lambda xy: abs(xy[0]) + abs(xy[1]))
            actual = model._suffix(pair, fence)
            self.assertEqual((actual.primary, actual.hedge), best)
            self.assertEqual(actual.sweepable, (venue != fence and fence != "hl") or best != (p, h))

    def test_zero_population_cannot_gain_credit(self):
        result = model.analyze(projection(held=False))
        self.assertEqual(result["status"], "NO_SUBMISSION_CUT")
        self.assertFalse(result["flat_verified"])
        self.assertEqual(result["cuts"], [])

    def test_invalid_projection_rejected_without_leaking_input(self):
        for change in (
            dict(slot=1),
            dict(slot=False),
            dict(primary_bucket="arcus"),
            dict(primary_bucket="entropy"),
            dict(primary=False),
            dict(hedge=-2.0),
            dict(primary_step=3),
            dict(hedge_step=0),
            dict(risk_per_atom=0),
            dict(priority_score=-1),
            dict(priority_score=2**63),
            dict(order_id="private"),
        ):
            data = projection()
            data["slots"][0].update(change)
            with self.assertRaises(ValueError):
                model.analyze(data)
        for flag in ("post_cancel", "no_pending", "no_orders"):
            data = projection()
            data[flag] = 1
            with self.assertRaises(ValueError):
                model.analyze(data)
        for raw, code in ((json.dumps(projection()), 1), ('{"schema":"private","schema":3}', 2)):
            p = subprocess.run([sys.executable, "-IBS", model.__file__], input=raw, text=True, capture_output=True)
            self.assertEqual(p.returncode, code, p.stderr)
            self.assertFalse(p.stderr)
            self.assertNotIn("private", p.stdout)
            self.assertNotIn("risk_per_atom", p.stdout)
            self.assertNotIn("priority_score", p.stdout)


def local_projection(*, held=False):
    data = projection(held=held)
    data["schema"] = "pair_basis_fence_exposure_v2"
    for row in data["slots"]:
        row.update(local_primary=row["primary"], local_hedge=row["hedge"])
    return data


class ConfirmationTests(unittest.TestCase):
    def test_orphan_cannot_claim_a_dispatch_when_position_probe_needs_locked_pool(self):
        data = local_projection()
        rows = data["slots"]
        rows[15].update(primary=-3, local_primary=-3, priority_score=9)
        rows[16].update(hedge=2, priority_score=1)
        first = cuts(data, "arcus")[0]
        self.assertEqual(first["physical_flat_ceiling"], 37)
        self.assertEqual(first["verified_ceiling_pending"], 15)
        self.assertEqual(first["confirmation_blocked_slots"], 1)
        self.assertEqual(first["tail_confirmation_blocked_bps"], 4000)
        self.assertEqual(first["tail_gross_relief_ceiling_bps"], 0)
        self.assertNotIn("cold_local_tail", first)
        rows[16].update(local_hedge=2)
        confirmed = cuts(data, "arcus")[0]
        self.assertEqual(confirmed["verified_ceiling_pending"], 16)
        self.assertEqual(confirmed["tail_gross_relief_ceiling_bps"], 4000)
        self.assertEqual(confirmed["confirmation_blocked_slots"], 0)

    def test_all_22_excess_hedges_need_local_match_even_if_each_excess_is_legal(self):
        data = projection(held=False)
        rows = data["slots"]
        rows[15].update(primary=8, priority_score=9)
        for row in rows[16:]:
            row.update(primary=-3, hedge=8, hedge_step=2)
        warm = cuts(data, "arcus")[0]
        cold = warm["cold_local_tail"]
        # 250 total atoms. 22 x 4 otherwise removable atoms require a fresh probe.
        self.assertEqual(warm["tail_gross_relief_ceiling_bps"], 3520)
        self.assertEqual(cold["tail_gross_relief_ceiling_bps"], 0)
        self.assertEqual(cold["tail_gross_floor_bps"], 9680)
        self.assertEqual(cold["tail_confirmation_blocked_bps"], 3520)
        self.assertEqual(cold["confirmation_blocked_slots"], 22)
        self.assertEqual(cold["imbalance_full_fill_bps"], 4400)
        self.assertEqual(warm["imbalance_full_fill_bps"], 880)
        self.assertFalse(model.analyze(data)["local_inventory_supplied"])

    def test_mixed_local_inventory_does_not_lock_unrelated_domain(self):
        data = local_projection()
        rows = data["slots"]
        rows[0].update(hedge=2)
        rows[15].update(primary=3, local_primary=3, priority_score=9)
        rows[16].update(primary=-1, hedge=4, local_primary=1, local_hedge=4)
        rows[17].update(primary=2, hedge=-6, local_primary=2, local_hedge=-6)
        rows[18].update(primary=1, hedge=-1)
        rows[19].update(primary=1, hedge=1, local_primary=-1, local_hedge=-1)
        first = cuts(data, "arcus")[0]
        # Gross 22. Only the HL orphan and the matched-local excess can be removed.
        self.assertEqual(first["confirmation_blocked_slots"], 2)
        self.assertEqual(first["tail_gross_relief_ceiling_bps"], 2728)
        self.assertEqual(first["tail_confirmation_blocked_bps"], 1819)
        self.assertEqual(first["tail_fenced_gross_bps"], 2273)
        self.assertEqual(first["tail_protected_or_step_bound_bps"], 1819)
        self.assertEqual(first["tail_gross_floor_bps"], 5909)
        before = model.analyze(data)
        self.assertTrue(before["local_inventory_supplied"])
        self.assertFalse(before["live_authorized"] or before["e4_credit"] or before["flat_verified"])
        rows.reverse()
        self.assertEqual(before, model.analyze(data))

    def test_local_disagreement_blocks_primary_excess_when_hl_hedge_locked(self):
        data = local_projection()
        data["slots"][0].update(primary=1, local_primary=1, priority_score=9)
        data["slots"][15].update(primary=7, hedge=-2, local_primary=7, local_hedge=-1)
        first = cuts(data, "hl")[0]
        self.assertEqual(first["confirmation_blocked_slots"], 1)
        self.assertEqual(first["tail_confirmation_blocked_bps"], 5000)
        self.assertEqual(first["tail_gross_relief_ceiling_bps"], 0)

    def test_local_schema_requires_all_fields_and_no_inferred_or_invalid_quantities(self):
        for key, value in (
            ("local_hedge", -2.0),
            ("local_primary", True),
            ("local_hedge", 2**63),
            ("local_primary", 1),
            ("needs_confirmation", False),
        ):
            data = local_projection(held=True)
            data["slots"][0].update({key: value}, primary_step=2)
            with self.assertRaises(ValueError):
                model.analyze(data)
        data = local_projection(held=True)
        del data["slots"][-1]["local_primary"]
        with self.assertRaises(ValueError):
            model.analyze(data)
        data["schema"] = model.SCHEMA
        with self.assertRaises(ValueError):
            model.analyze(data)

    def test_partial_primary_then_hedge_limit_keeps_matched_remainder(self):
        data = projection()
        hedge = cuts(data, "hl", "hedge")[0]
        partial = hedge["after_partial_primary"]
        self.assertEqual(hedge["legs_remaining_full_fill"], 74)
        self.assertEqual(partial["legs_remaining_full_fill"], 76)
        self.assertEqual(partial["legs_remaining_zero_fill"], 76)
        self.assertEqual(partial["verified_ceiling_if_proven_full"], 0)
        self.assertEqual(partial["physical_flat_ceiling"], 0)
        self.assertEqual(partial["imbalance_zero_fill_peak_bps"], 66)
        self.assertEqual(partial["imbalance_full_fill_bound_bps"], 0)

    def test_partial_primary_hedge_bounds_exhaustive_on_signed_step_lattice(self):
        for ps, hs, p_count, h_count, direction in itertools.product(
            (1, 2, 3), (1, 2, 3), range(1, 6), range(1, 6), (-1, 1)
        ):
            p, h = p_count * ps, direction * h_count * hs
            pair = model.Pair(0, "arcus", p, h, ps, hs, 1, 0)
            gross = p + abs(h)
            partial = model._cut([pair], 0, "hedge", gross).get("after_partial_primary")
            peaks = []
            for rem in range(ps, p, ps):
                # Enumerate legal hedge targets preserving every remaining matched atom.
                targets = [q for q in range(hs, abs(h) + 1, hs) if h > 0 or abs(h) - q >= rem]
                if not targets:
                    continue
                after = h - direction * max(targets)
                self.assertIsNotNone(partial)
                assert partial is not None
                self.assertEqual(partial["legs_remaining_full_fill"], 1 + int(bool(after)))
                self.assertLessEqual(10_000 * abs(rem + after), gross * partial["imbalance_full_fill_bound_bps"])
                peaks.append(abs(rem + h))
            self.assertEqual(partial is not None, bool(peaks))
            if partial:
                self.assertEqual(partial["imbalance_zero_fill_peak_bps"], (10_000 * max(peaks) + gross - 1) // gross)

    def test_v2_cli_returns_aggregates_even_for_inconsistent_local_inventory(self):
        data = local_projection(held=True)
        data["slots"][16].update(local_primary=876543210, hedge=-8, hedge_step=2)
        p = subprocess.run(
            [sys.executable, "-IBS", model.__file__], input=json.dumps(data), text=True, capture_output=True
        )
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertFalse(p.stderr)
        self.assertNotIn("876543210", p.stdout)
        self.assertNotIn("local_primary", p.stdout)
        self.assertNotIn("needs_confirmation", p.stdout)
        self.assertFalse(json.loads(p.stdout)["live_authorized"])
