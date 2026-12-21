"""Reproducible synthetic drift, rank, coverage and HAC checks."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from pair_basis_diagnostics import FACTORS, diagnose
from pair_basis_evidence import digest

START = 1_750_000_000_000


def sample(mode: str, plan: dict, data: dict) -> dict:
    plan.update(mode=mode, baseline_digest="d" * 64, frozen_ms=START - 100, start_ms=START)
    return {"schema": "pair_basis_diagnostics_v1", "plan": plan, "plan_digest": digest(plan), "data": data}


def risk_sample():
    # Orthogonal Walsh columns. The fifth alternating block is autocorrelated residual noise.
    rows = []
    for i in range(128):
        x = [1 if i & 2**k else -1 for k in range(4)]
        y = 3 + sum((k + 1) * v for k, v in enumerate(x)) + (1 if i & 16 else -1)
        rows.append(
            dict(
                zip(FACTORS, x, strict=True),
                net_bp=y,
                start_ms=START + i * 1000,
                end_ms=START + (i + 1) * 1000,
                carry_fixed_ms=START + i * 1000,
                funding_covered=True,
            )
        )
    return sample(
        "risk",
        {"lag": 1, "minimum_periods": 100, "period_ms": 1000, "periods": 128},
        {"cash_status": "reconciled", "grid": rows},
    )


def drift_sample():
    scope = {"slot": "synthetic", "regime": "us_rth", "intent": "exit", "route": "ioc"}
    limits = {
        "first_fill_rate": "0.4",
        "quantity_fill_rate": "0.3",
        "net_bp": "0",
        "markout_bp": "-2",
        "mean_wait_ms": 2000,
        "open_share": "0.1",
    }
    decisions = []
    for i in range(6):
        if i == 3:  # missing after degradation
            continue
        for k in range(2):
            t = START + 1000 * i + k
            decisions.append(
                dict(
                    scope,
                    decision_key=f"event{i}-{k}",
                    decision_ms=t,
                    observed_ms=t + 100,
                    submitted=True,
                    qty="10",
                    first_filled=0 if i < 3 else "10",
                    net_usd="1",
                    initial_notional_usd=100,
                    open_notional_usd=0,
                    future_mid=99,
                    decision_price=100,
                    side="sell",
                    wait_ms=300,
                    complete=True,
                )
            )
    return sample(
        "drift",
        {
            "slices": [dict(scope, limits=limits)],
            "window_ms": 1000,
            "markout_ms": 100,
            "minimum_decisions": 2,
            "consecutive": 2,
        },
        {"decisions": decisions, "complete_until_ms": START + 6000},
    )


class DiagnosticTests(unittest.TestCase):
    def test_hac_intercept_and_influence(self):
        data = risk_sample()
        report = diagnose(data)
        self.assertEqual(report["status"], "EXPLANATORY_ONLY")
        self.assertAlmostEqual(report["intercept_bp"], 3)
        for i, k in enumerate(FACTORS):
            self.assertAlmostEqual(report["loadings"][k], i + 1)
        # lag-1 products sum to 113, with seven flips at block seams.
        self.assertAlmostEqual(report["hac_se_bp"], ((1 + 113 / 128) / 128) ** 0.5)
        self.assertFalse(report["live_authorized"])

    def test_insufficient_rank_and_incomplete_grid(self):
        data = risk_sample()
        for row in data["data"]["grid"]:
            row["direction_bp"] = 1
        self.assertEqual(diagnose(data)["status"], "INSUFFICIENT_RANK")
        data["data"]["grid"][0]["carry_fixed_ms"] += 1
        self.assertEqual(diagnose(data)["status"], "INSUFFICIENT_COVERAGE")
        data = risk_sample()
        data["data"]["cash_status"] = "estimated"
        self.assertNotIn("t_alpha", diagnose(data))
        data = risk_sample()
        data["data"]["grid"].pop()
        self.assertNotIn("t_alpha", diagnose(data))

    def test_triggers_only_on_transitions_with_no_false_recovery(self):
        data = drift_sample()
        report = diagnose(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        states = report["slices"][0]
        self.assertEqual(states["missing_windows"], 1)
        self.assertEqual(states["last"]["markout_bp"], 100)
        self.assertEqual([(e["window"], e["state"]) for e in states["events"]], [(1, "degraded"), (5, "recovered")])
        data["data"]["decisions"].append(data["data"]["decisions"][0].copy())
        self.assertEqual(diagnose(data)["slices"], report["slices"])
        data["data"]["decisions"][-1]["qty"] = 50
        with self.assertRaisesRegex(ValueError, "contradictory_duplicate"):
            diagnose(data)

    def test_missing_price_holds_alert_and_frozen_digest(self):
        data = drift_sample()
        data["data"]["decisions"][-1]["future_mid"] = None
        self.assertTrue(diagnose(data)["slices"][0]["active"])
        data["plan"]["markout_ms"] = 101
        with self.assertRaises(ValueError):
            diagnose(data)
