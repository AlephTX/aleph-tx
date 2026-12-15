"""Synthetic two-leg obligations. No private or archived exchange data."""

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import track02_settlement_contract as c  # noqa: E402

T = 11 * c.HOUR
D = T + 175000
PINS = {
    "roster": [["xyz:META", 117, "META"]],
    "pins": {"lighter-117.json": "a" * 64, "hyperliquid-xyz-META.json": "b" * 64},
}


def ledger() -> dict:
    return dict(
        eval_start_ms=D - c.DRAIN - c.TEN_HOURS_MS,
        eval_end_ms=D - c.DRAIN,
        drain_end_ms=D,
        markets=["xyz:META", "117"],
        settlement=["USDC", "USDC"],
        held_without_funding_clock=False,
        report=dict(
            terminal_drain_verified=True,
            eval_ticks=144001,
            max_eval_gap_ms=250,
            terminal_inv_primary=0,
            terminal_inv_hedge=0,
        ),
        slots=[
            dict(at_ms=t, signed_base=["0", "0"] if t < T else ["2", "-3"]) for t in range(2 * c.HOUR, T + 1, c.HOUR)
        ],
    )


def receipt(core: bool) -> dict:
    return dict(
        venue="lighter" if core else "hyperliquid",
        market="117" if core else "xyz:META",
        symbol="META",
        at_ms=T,
        exchange_time_ms=T + 1,
        available_at_ms=D + 9942 if core else T + 82000,
        receipt_sha256=("c" if core else "d") * 64,
        batch_sha256=("a" if core else "b") * 64,
        long_cash_low_per_base="-0.3",
        long_cash_high_per_base="-0.1",
    )


class Contract(unittest.TestCase):
    def setUp(self):
        self.r = ledger()
        self.proofs = [receipt(False), receipt(True)]

    def run_case(self, ts=D + 9942, lag=300000):
        return c.reconcile(self.r, self.proofs, PINS, as_of_ms=ts, lag_ms=lag)

    def test_after_drain_does_not_move_the_clock(self):
        early = self.run_case(D + 9941)
        self.assertEqual(early["unverified_slots"], [T])
        self.assertIsNone(early["obligations"][1]["available_at_ms"])
        self.assertIsNone(early["funding_usdc_bounds"])
        self.assertEqual(self.run_case()["post_drain_reconciled_slots"], [T])
        self.assertEqual(self.r, ledger())

    def test_signed_interval(self):
        self.assertEqual(self.run_case()["funding_usdc_bounds"], ["-0.3", "0.7"])

    def test_idempotent_and_order_invariant(self):
        result = self.run_case()
        self.proofs.reverse()
        self.assertEqual(self.run_case(), result)

    def test_drain_inclusive(self):
        self.proofs[1]["available_at_ms"] = D
        self.assertEqual(self.run_case(D)["in_window_witnessed_slots"], [T])

    def test_permitted_lag(self):
        self.assertTrue(self.run_case(lag=184942)["evidence_complete"])
        self.assertFalse(self.run_case(lag=184941)["cash_complete"])
        with self.assertRaises(ValueError):
            self.run_case(lag=300001)

    def test_unknown_not_zero(self):
        self.proofs.pop()
        result = self.run_case()
        self.assertEqual(len(result["obligations"]), 2)
        self.assertIsNone(result["funding_usdc_bounds"])

    def test_one_leg_only(self):
        self.r["slots"][-1]["signed_base"][1] = "0"
        self.proofs.pop()
        self.assertEqual(self.run_case()["funding_usdc_bounds"], ["-0.6", "-0.2"])

    def test_never_clear_gap(self):
        self.r["held_without_funding_clock"] = True
        result = self.run_case()
        self.assertTrue(result["cash_complete"])
        self.assertFalse(result["evidence_complete"])

    def test_flat_still_requires_market_binding(self):
        self.r["slots"][-1]["signed_base"] = ["0", "0"]
        self.proofs.clear()
        self.assertEqual(len(self.run_case()["flat_slots"]), 10)
        self.r["markets"][1] = "110"
        with self.assertRaises(ValueError):
            self.run_case()

    def test_grid_missing_or_repeated(self):
        for key in ("eval_start_ms", "drain_end_ms"):
            self.r = ledger()
            self.r[key] -= 1
            with self.assertRaises(ValueError):
                self.run_case()
        self.r = ledger()
        self.r["slots"].pop()
        with self.assertRaises(ValueError):
            self.run_case()
        self.r = ledger()
        self.r["slots"][2] = self.r["slots"][1]
        with self.assertRaises(ValueError):
            self.run_case()

    def test_terminal_state(self):
        for k, v in [
            ("eval_ticks", 144000),
            ("terminal_drain_verified", False),
            ("terminal_inv_primary", 1),
            ("max_eval_gap_ms", 251),
        ]:
            self.r = ledger()
            self.r["report"][k] = v
            with self.assertRaises(ValueError):
                self.run_case()

    def test_duplicate_receipt(self):
        self.proofs.append(self.proofs[0].copy())
        with self.assertRaises(ValueError):
            self.run_case()
        self.proofs.pop()
        self.proofs[0]["receipt_sha256"] = self.proofs[1]["receipt_sha256"]
        with self.assertRaises(ValueError):
            self.run_case()

    def test_bad_witness(self):
        for k, v in [
            ("symbol", "NVDA"),
            ("batch_sha256", "0" * 64),
            ("exchange_time_ms", T - 1),
            ("available_at_ms", T),
            ("venue", "wrong"),
            ("long_cash_low_per_base", "NaN"),
            ("long_cash_high_per_base", "-0.4"),
            ("verified", False),
            ("currency", "UNKNOWN"),
        ]:
            self.proofs[1] = {**receipt(True), k: v}
            with self.assertRaises(ValueError):
                self.run_case()

    def test_after_action_and_noncanonical_numbers(self):
        self.r["slots"][-1]["post_action"] = True
        with self.assertRaises(ValueError):
            self.run_case()
        for v in ("1_0", "10 ", "１２３", "1.1e9999", "NaN"):
            with self.assertRaises(ValueError):
                c.amount(v)

    def test_real_zero(self):
        for p in self.proofs:
            p.update(long_cash_low_per_base="0", long_cash_high_per_base="0")
        self.assertEqual(self.run_case()["funding_usdc_bounds"], ["0", "0"])

    def test_rejects_funded_replay_cash(self):
        self.r["report"]["funding_attribution"] = {"cash_includes_realized_funding": False}
        self.assertTrue(self.run_case()["evidence_complete"])
        for bad in ({"cash_includes_realized_funding": True}, {}, "bad"):
            self.r["report"]["funding_attribution"] = bad
            with self.assertRaises(ValueError):
                self.run_case()

    def test_reconciles_overlapping_flat_to_flat_cycle_with_post_drain_funding(self):
        self.r["report"]["cycle_ledger"] = {
            "status": "reconciled_ex_funding",
            "max_cycle_drawdown_usd": 0.0,
            "cycles": [
                {
                    "cycle_index": 0,
                    "open_ms": T - 5000,
                    "first_fill_venue_ms": T - 4000,
                    "close_ms": D - 1000,
                    "opening_count": 2,
                    "entries_filled": 2,
                    "realized_pnl_usd": 0.5,
                    "fees_usd": 0.1,
                }
            ],
        }
        res = self.run_case()
        self.assertTrue(res["evidence_complete"])
        self.assertTrue(res["cycle_evidence_complete"])
        cr = res["cycle_reconciliation"]
        self.assertEqual(cr["status"], "reconciled")
        self.assertEqual(len(cr["cycles"]), 1)
        self.assertEqual(cr["cycles"][0]["opening_count"], 2)
        self.assertEqual(cr["cycles"][0]["trade_net_usdc"], "0.4")
        # 2 * [-0.3, -0.1] + (-3) * [-0.3, -0.1] = [-0.6, -0.2] + [0.3, 0.9] = [-0.3, 0.7]
        self.assertEqual(cr["cycles"][0]["funding_usdc_bounds"], ["-0.3", "0.7"])
        self.assertEqual(cr["cycles"][0]["net_usdc_bounds"], ["0.1", "1.1"])

    def test_failed_cycle_ledger_blocks_evidence_complete_and_cli_exit_zero(self):
        for bad_status in ("reconciliation_failed", "terminal_exposure"):
            self.r["report"]["cycle_ledger"] = {
                "status": bad_status,
                "max_cycle_drawdown_usd": 0.0,
                "cycles": [],
            }
            res = self.run_case()
            self.assertTrue(res["cash_complete"])
            self.assertTrue(res["clock_complete"])
            self.assertIsNotNone(res["funding_usdc_bounds"])
            self.assertFalse(res["cycle_evidence_complete"])
            self.assertFalse(res["evidence_complete"])
            self.assertEqual(res["cycle_reconciliation"]["status"], "unreconciled")
        # Verify real CLI exits non-zero (1) when cycle_ledger is requested and unreconciled.
        with tempfile.TemporaryDirectory() as d:
            replay_p = Path(d) / "r.json"
            audit_p = Path(d) / "a.json"
            pin_p = Path(d) / "p.json"
            rb = json.dumps(self.r).encode("utf-8")
            ab = json.dumps({"observations": self.proofs}).encode("utf-8")
            pb = json.dumps(PINS).encode("utf-8")
            replay_p.write_bytes(rb)
            audit_p.write_bytes(ab)
            pin_p.write_bytes(pb)
            proc = subprocess.run(
                [
                    sys.executable,
                    str(Path(c.__file__).resolve()),
                    "--replay",
                    str(replay_p),
                    "--replay-sha256",
                    hashlib.sha256(rb).hexdigest(),
                    "--audit",
                    str(audit_p),
                    "--audit-sha256",
                    hashlib.sha256(ab).hexdigest(),
                    "--pins",
                    str(pin_p),
                    "--pins-sha256",
                    hashlib.sha256(pb).hexdigest(),
                    "--as-of-ms",
                    str(D + 9942),
                    "--lag-ms",
                    "300000",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            out_doc = json.loads(proc.stdout)
            self.assertFalse(out_doc["cycle_evidence_complete"])
            self.assertFalse(out_doc["evidence_complete"])
            self.assertTrue(out_doc["cash_complete"])
            self.assertIsNotNone(out_doc["funding_usdc_bounds"])

    def test_same_ms_cycle_close_and_reopen_attributes_slot_to_closing_cycle(self):
        self.r["report"]["cycle_ledger"] = {
            "status": "reconciled_ex_funding",
            "max_cycle_drawdown_usd": 0.0,
            "cycles": [
                {
                    "cycle_index": 0,
                    "open_ms": T - 5000,
                    "first_fill_venue_ms": T - 4000,
                    "close_ms": T,
                    "opening_count": 1,
                    "entries_filled": 1,
                    "realized_pnl_usd": 0.5,
                    "fees_usd": 0.1,
                },
                {
                    "cycle_index": 1,
                    "open_ms": T,
                    "first_fill_venue_ms": T,
                    "close_ms": D - 1000,
                    "opening_count": 1,
                    "entries_filled": 1,
                    "realized_pnl_usd": 0.2,
                    "fees_usd": 0.05,
                },
            ],
        }
        res = self.run_case()
        self.assertTrue(res["evidence_complete"])
        self.assertTrue(res["cycle_evidence_complete"])
        cycles = res["cycle_reconciliation"]["cycles"]
        self.assertEqual(len(cycles), 2)
        self.assertEqual(cycles[0]["funding_usdc_bounds"], ["-0.3", "0.7"])
        self.assertEqual(cycles[1]["funding_usdc_bounds"], ["0", "0"])

    def test_rejects_out_of_order_or_invalid_cycle_indices_while_preserving_cash(self):
        c0 = {
            "cycle_index": 0,
            "open_ms": T - 5000,
            "first_fill_venue_ms": T - 4000,
            "close_ms": T,
            "opening_count": 1,
            "entries_filled": 1,
            "realized_pnl_usd": -2.0,
            "fees_usd": 0.0,
        }
        c1 = {
            "cycle_index": 1,
            "open_ms": T + 100,
            "first_fill_venue_ms": T + 100,
            "close_ms": T + 500,
            "opening_count": 1,
            "entries_filled": 1,
            "realized_pnl_usd": 3.0,
            "fees_usd": 0.0,
        }
        c2 = {
            "cycle_index": 2,
            "open_ms": T + 600,
            "first_fill_venue_ms": T + 600,
            "close_ms": D - 1000,
            "opening_count": 1,
            "entries_filled": 1,
            "realized_pnl_usd": -2.0,
            "fees_usd": 0.0,
        }
        bad_cases = [
            # Swapped rows keeping original indices
            [c0, c2, c1],
            # Swapped rows renumbered 0,1,2 (timestamps still out of order)
            [c0, {**c2, "cycle_index": 1}, {**c1, "cycle_index": 2}],
            # Inverted open_ms > close_ms
            [{**c0, "open_ms": T + 10, "close_ms": T}],
            # Boolean cycle_index (isinstance(False, int) trap)
            [{**c0, "cycle_index": False}],
        ]
        for bad_cycles in bad_cases:
            self.r["report"]["cycle_ledger"] = {
                "status": "reconciled_ex_funding",
                "max_cycle_drawdown_usd": 0.0,
                "cycles": bad_cycles,
            }
            res = self.run_case()
            self.assertTrue(res["cash_complete"])
            self.assertTrue(res["clock_complete"])
            self.assertEqual(res["funding_usdc_bounds"], ["-0.3", "0.7"])
            self.assertFalse(res["cycle_evidence_complete"])
            self.assertFalse(res["evidence_complete"])
            self.assertEqual(res["cycle_reconciliation"]["status"], "unreconciled")
            self.assertIsNone(res["cycle_reconciliation"]["max_cycle_drawdown_usdc_bounds"])

    def test_rejects_missing_or_invalid_cycle_fill_and_counter_fields(self):
        base = {
            "cycle_index": 0,
            "open_ms": T - 5000,
            "first_fill_venue_ms": T - 4000,
            "close_ms": T,
            "opening_count": 1,
            "entries_filled": 1,
            "realized_pnl_usd": 0.5,
            "fees_usd": 0.1,
        }
        missing_fill = {k: v for k, v in base.items() if k != "first_fill_venue_ms"}
        bad_rows = [
            "not-a-dict",
            missing_fill,
            {**base, "first_fill_venue_ms": None},
            {**base, "first_fill_venue_ms": True},
            {**base, "first_fill_venue_ms": str(T - 4000)},
            {**base, "first_fill_venue_ms": 0},
            {**base, "first_fill_venue_ms": T + 1},
            {**base, "opening_count": None},
            {**base, "opening_count": False},
            {**base, "opening_count": -1},
            {**base, "entries_filled": None},
            {**base, "entries_filled": True},
            {**base, "entries_filled": -1},
            {**base, "realized_pnl_usd": None},
            {**base, "realized_pnl_usd": True},
            {**base, "realized_pnl_usd": "NaN"},
            {**base, "realized_pnl_usd": 1e200, "fees_usd": 0.1},
            {**base, "realized_pnl_usd": "1." + ("0" * 170) + "1", "fees_usd": "0.1"},
            {**base, "realized_pnl_usd": "1e1000000000", "fees_usd": "0.1"},
            {**base, "realized_pnl_usd": {"nested": 1}},
            {**base, "fees_usd": None},
            {**base, "fees_usd": False},
            {**base, "fees_usd": "Infinity"},
            {**base, "fees_usd": [0.1]},
        ]
        for bad_row in bad_rows:
            self.r["report"]["cycle_ledger"] = {
                "status": "reconciled_ex_funding",
                "max_cycle_drawdown_usd": 0.0,
                "cycles": [bad_row],
            }
            res = self.run_case()
            self.assertTrue(res["cash_complete"])
            self.assertEqual(res["funding_usdc_bounds"], ["-0.3", "0.7"])
            self.assertFalse(res["cycle_evidence_complete"])
            self.assertFalse(res["evidence_complete"])
            self.assertEqual(res["cycle_reconciliation"]["status"], "unreconciled")
            self.assertIsNone(res["cycle_reconciliation"]["max_cycle_drawdown_usdc_bounds"])
        # Multi-cycle Inexact during cumulative drawdown addition must also fail closed cleanly.
        self.r["report"]["cycle_ledger"] = {
            "status": "reconciled_ex_funding",
            "max_cycle_drawdown_usd": 0.0,
            "cycles": [
                {**base, "realized_pnl_usd": "1e165", "fees_usd": "0"},
                {
                    **base,
                    "cycle_index": 1,
                    "open_ms": T,
                    "first_fill_venue_ms": T,
                    "close_ms": D - 1000,
                    "realized_pnl_usd": "0.1",
                    "fees_usd": "0",
                },
            ],
        }
        res_multi = self.run_case()
        self.assertEqual(res_multi["cycle_reconciliation"]["status"], "unreconciled")
        self.assertFalse(res_multi["evidence_complete"])

    def test_health_independent_of_age(self):
        ok = dict(stats_age_ms=7000, clock_refresh=False, disconnected=False, l2_continuous=True, heartbeat_ok=True)
        h = c.health(
            [
                {**ok, **item}
                for item in [
                    {},
                    {"stats_age_ms": 7001},
                    {"stats_age_ms": 8001},
                    {"heartbeat_ok": None},
                    {"disconnected": True},
                    {"l2_continuous": False},
                    {"clock_refresh": True},
                ]
            ]
        )
        self.assertEqual(
            h,
            dict(
                points=7,
                fresh=1,
                age_over_8s=1,
                stats_silent_with_transport=2,
                disconnect=1,
                l2_gap=1,
                unknown=1,
                planned_reset=1,
                clock_or_transport_blocked=6,
            ),
        )


if __name__ == "__main__":
    unittest.main()
