#!/usr/bin/env python3
"""Stdlib-only unit tests for `scripts/research_track03_full_universe_speedbump_mm.py`."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import research_track03_full_universe_speedbump_mm as mm  # noqa: E402


class Track03FullUniverseSpeedbumpTests(unittest.TestCase):
    def test_stdlib_only_top_level_and_full_market_map(self) -> None:
        probe = subprocess.run(
            [
                sys.executable,
                "-S",
                "-c",
                (
                    f"import sys; sys.path.insert(0, {str(SCRIPT_DIR)!r}); "
                    "import research_track03_full_universe_speedbump_mm; "
                    "mods = [m for m in ('duckdb', 'numpy', 'pandas', 'pyarrow', 'scipy') if m in sys.modules]; "
                    "assert not mods, f'unexpected imports: {mods}'"
                ),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(probe.returncode, 0, probe.stderr or probe.stdout)

        targets, prov = mm.build_full_universe_targets()
        self.assertTrue(prov["lighter_standard_scenario"])
        rh_targets = [t for t in targets if t.venue == "lighter_robinhood"]
        lt_targets = [t for t in targets if t.venue == "lighter"]
        self.assertEqual(len(rh_targets), 18)
        self.assertEqual(len(lt_targets), 19)
        self.assertEqual({t.settlement for t in rh_targets}, {"USDG"})
        self.assertEqual({t.settlement for t in lt_targets}, {"USDC"})
        # trade_xyz index mapping check
        self.assertEqual(mm.VENUE_SYMBOL_MAP["trade_xyz"]["SPY"], "xyz:SP500")
        self.assertEqual(mm.VENUE_SYMBOL_MAP["trade_xyz"]["QQQ"], "xyz:XYZ100")

    def test_codex140_l1_depth_clamping_freshness_and_330ms_terminal_residual(self) -> None:
        # 1. Shallow displayed L1 bid depth (cur_bsz=0.50) clips 2.00-unit IOC exit,
        #    leaving terminal_residual_notional_usd > 0 and distinguishing realized_only vs mtm_incl_residual!
        arm = mm.SpeedbumpArmConfig(
            name="G5_microprice_tfi",
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=10_000,
            max_book_age_ms=5_000,
            terminal_flatten_lead_ms=0,
            **mm.G5_BASE_PARAMS,
        )
        events_clip = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            {"ts": 4_500, "kind": "book", "bids": [(99.98, 10.0)], "asks": [(100.02, 10.0)]},
            {"ts": 9_000, "kind": "book", "bids": [(99.96, 10.0)], "asks": [(100.00, 10.0)]},
            # At ts=10_300: hold timeout >= 10_000ms queues SELL IOC for 10_300 + 330 = 10_630ms.
            {"ts": 10_300, "kind": "book", "bids": [(99.92, 0.5)], "asks": [(99.96, 5.0)]},
            # Book at 10_700 has ONLY 0.50 bid depth -> clips 2.00-unit exit to 0.50!
            {"ts": 10_700, "kind": "book", "bids": [(99.90, 0.5)], "asks": [(99.94, 5.0)]},
        ]
        res_clip = mm.simulate_arm(events_clip, 0.01, arm)
        self.assertFalse(res_clip["terminal_flat"])
        self.assertGreaterEqual(res_clip["depth_clipped_exits"], 1)
        self.assertGreater(res_clip["terminal_residual_notional_usd"], 100.0)
        self.assertNotAlmostEqual(res_clip["realized_only_usd_per_m"], res_clip["mtm_incl_residual_usd_per_m"], places=1)
        self.assertAlmostEqual(
            res_clip["_exact_mtm_gross_usd"], res_clip["_exact_cash_ex_fee_usd"], places=6
        )

        # 2. Stale terminal book (> max_book_age_ms=5_000) blocks IOC exit and prevents silent 0ms flatten!
        events_stale = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            # No book after ts=0, only a trade at ts=12_000 (book age 12_000 > 5_000ms)!
            {"ts": 12_000, "kind": "trade", "side": "BUY", "price": 100.04, "size": 1.0},
        ]
        res_stale = mm.simulate_arm(events_stale, 0.01, arm)
        self.assertFalse(res_stale["terminal_flat"])
        self.assertEqual(res_stale["taker_exits"], 0)
        self.assertGreater(res_stale["terminal_residual_notional_usd"], 150.0)

        # 3. Fresh book at exec_ts >= terminal_drain + 330ms with ample depth flattens cleanly!
        arm_drain = mm.SpeedbumpArmConfig(
            name="G5_microprice_tfi",
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=10_000,
            max_book_age_ms=5_000,
            terminal_flatten_lead_ms=1_000,
            **mm.G5_BASE_PARAMS,
        )
        events_clean = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            {"ts": 4_100, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 5_000, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
        ]
        res_clean = mm.simulate_arm(events_clean, 0.01, arm_drain)
        self.assertTrue(res_clean["terminal_flat"])
        self.assertEqual(res_clean["terminal_residual_notional_usd"], 0.0)
        self.assertEqual(res_clean["taker_exits"], 1)

    def test_s1_s2_s3_speedbump_mechanisms_and_reduce_only_exemption(self) -> None:
        # S3 toxicity circuit breaker pauses opening quotes after adverse fills without blocking reduce_only!
        s3 = mm.build_stage_b_arms(
            latency_triples=[(200, 300, 330)],
            arm_names=["S3_toxicity_circuit_breaker"],
            param_overrides={
                "S3_toxicity_circuit_breaker": {
                    **mm.G5_BASE_PARAMS,
                    "toxicity_pause_ewma_bps": 1.0,
                    "toxicity_pause_ms": 5_000,
                    "toxicity_min_fills": 1,
                }
            },
        )[0]
        events_tox = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 8.0},
            # Price drops -15 bps at 1_500ms -> markout matures < -1.0 bps -> triggers toxicity pause
            # and cancels old resting ask (effective at 1_800ms).
            {"ts": 1_500, "kind": "book", "bids": [(99.85, 10.0)], "asks": [(99.89, 10.0)]},
            # At 1_850ms (during pause!), reduce_only Ask is placed at 99.88 (active at 2_050ms).
            {"ts": 1_850, "kind": "book", "bids": [(99.85, 10.0)], "asks": [(99.89, 10.0)]},
            # Trade at 2_100ms fills reduce_only Ask exit cleanly during pause!
            {"ts": 2_100, "kind": "trade", "side": "BUY", "price": 99.89, "size": 8.0},
            {"ts": 4_000, "kind": "book", "bids": [(99.85, 10.0)], "asks": [(99.89, 10.0)]},
        ]
        res_s3 = mm.simulate_arm(events_tox, 0.01, s3)
        self.assertGreaterEqual(res_s3["toxicity_pauses"], 1)
        self.assertTrue(res_s3["terminal_flat"])
        self.assertGreaterEqual(res_s3["maker_fills"], 2)

        # Verify S1 & S2 arms run cleanly and produce finite metrics.
        for arm_name in ("S1_latency_spread_floor", "S2_cross_venue_fair_shift", "S4_speedbump_combined"):
            arm_cfg = mm.build_stage_b_arms(latency_triples=[(200, 300, 330)], arm_names=[arm_name])[0]
            res = mm.simulate_arm(events_tox, 0.01, arm_cfg)
            self.assertIn("mtm_incl_residual_usd_per_m", res)
            self.assertIn("realized_only_usd_per_m", res)

    def test_p0_declared_end_ms_immunity_to_late_ref_ticks(self) -> None:
        arm = mm.SpeedbumpArmConfig(
            name="G5_microprice_tfi",
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=10_000,
            max_book_age_ms=5_000,
            terminal_flatten_lead_ms=1_000,
            **mm.G5_BASE_PARAMS,
        )
        base_events = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 0, "kind": "ref", "venue": "arcus", "bid": 100.00, "ask": 100.04},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            {"ts": 4_100, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 5_000, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
        ]
        late_ref_events = list(base_events) + [
            {"ts": 25_000, "kind": "ref", "venue": "arcus", "bid": 100.10, "ask": 100.14},
            {"ts": 30_000, "kind": "ref", "venue": "trade_xyz", "bid": 100.12, "ask": 100.16},
        ]
        res_base = mm.simulate_arm(base_events, 0.01, arm, declared_end_ms=5_000)
        res_late_explicit = mm.simulate_arm(late_ref_events, 0.01, arm, declared_end_ms=5_000)
        res_late_auto = mm.simulate_arm(late_ref_events, 0.01, arm)

        self.assertTrue(res_base["terminal_flat"])
        self.assertEqual(res_base["taker_exits"], 1)
        for res in (res_late_explicit, res_late_auto):
            self.assertTrue(res["terminal_flat"])
            self.assertEqual(res["taker_exits"], 1)
            self.assertEqual(res["terminal_residual_notional_usd"], 0.0)
            self.assertAlmostEqual(res["ntl"], res_base["ntl"], places=6)
            self.assertAlmostEqual(res["net"], res_base["net"], places=8)

        # Even if extra book events exist past declared_end_ms, declared_end_ms cuts off at 5_000 ms.
        extended_events = list(late_ref_events) + [
            {"ts": 20_000, "kind": "book", "bids": [(101.00, 10.0)], "asks": [(101.04, 10.0)]},
        ]
        res_cutoff = mm.simulate_arm(extended_events, 0.01, arm, declared_end_ms=5_000)
        self.assertTrue(res_cutoff["terminal_flat"])
        self.assertAlmostEqual(res_cutoff["net"], res_base["net"], places=8)

    def test_p0_stale_pending_ioc_requeues_330ms_and_tracks_stale_exit_blocks(self) -> None:
        arm = mm.SpeedbumpArmConfig(
            name="G5_microprice_tfi",
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=10_000,
            max_book_age_ms=5_000,
            terminal_flatten_lead_ms=0,
            **mm.G5_BASE_PARAMS,
        )
        # Book at 5_300 is fresh at 10_250 (age 4_950 <= 5_000), so maybe_queue_exit_ioc(10_250)
        # queues SELL IOC for exec_ts = 10_580. By 10_580, age is 5_280 > 5_000 (stale!).
        # When a fresh book arrives at 12_000, the expired IOC hits !book_is_fresh BEFORE update,
        # increments stale_exit_blocks, and re-queues for 12_000 + 330 = 12_330 (NOT 0 ms fill!).
        events_before_330 = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            {"ts": 4_500, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 5_300, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 10_250, "kind": "trade", "side": "BUY", "price": 100.05, "size": 0.1},
            {"ts": 12_000, "kind": "book", "bids": [(99.96, 10.0)], "asks": [(100.00, 10.0)]},
            {"ts": 12_200, "kind": "book", "bids": [(99.96, 10.0)], "asks": [(100.00, 10.0)]},
        ]
        res_early = mm.simulate_arm(events_before_330, 0.01, arm)
        self.assertEqual(res_early["stale_exit_blocks"], 1)
        self.assertEqual(res_early["taker_exits"], 0)
        self.assertFalse(res_early["terminal_flat"])

        # Once a fresh tick arrives at 12_330 (12_000 + 330 ms), the re-queued IOC fills cleanly!
        events_at_330 = list(events_before_330) + [
            {"ts": 12_330, "kind": "book", "bids": [(99.96, 10.0)], "asks": [(100.00, 10.0)]},
        ]
        res_done = mm.simulate_arm(events_at_330, 0.01, arm)
        self.assertEqual(res_done["stale_exit_blocks"], 1)
        self.assertEqual(res_done["taker_exits"], 1)
        self.assertTrue(res_done["terminal_flat"])
        self.assertEqual(res_done["terminal_residual_notional_usd"], 0.0)

    def test_cli_self_test(self) -> None:
        proc = subprocess.run(
            [sys.executable, "-S", str(SCRIPT_DIR / "research_track03_full_universe_speedbump_mm.py"), "--self-test"],
            check=True,
            capture_output=True,
            text=True,
        )
        payload = json.loads(proc.stdout)
        self.assertEqual(payload["self_test"], "ok")
        self.assertEqual(len(payload["arms_verified"]), 6)
        self.assertEqual(payload["lighter_robinhood_mkts"], 18)
        self.assertEqual(payload["lighter_mkts"], 19)

    def test_issue179_three_boundary_defects_and_wp0_and_row_tearing_fix(self) -> None:
        arm = mm.SpeedbumpArmConfig(
            name="G5_microprice_tfi",
            order_delay_ms=200,
            cancel_delay_ms=300,
            exit_delay_ms=330,
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=10_000,
            max_book_age_ms=5_000,
            terminal_flatten_lead_ms=1_000,
            **mm.G5_BASE_PARAMS,
        )

        # (a) Exact 5,000 ms gap must NOT settle pending IOC against stale pre-gap 100.00 book!
        events_5s_gap = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            {"ts": 10_000, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            # At 10_300: IOC queued for 10_630 against 100.00 book.
            {"ts": 10_300, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            # Exact 5,000 ms gap at 15_300 with repriced bid 99.50 -> pre-gap book must NOT fill at 100.00!
            {"ts": 15_300, "kind": "book", "bids": [(99.50, 10.0)], "asks": [(99.54, 10.0)]},
            {"ts": 15_630, "kind": "book", "bids": [(99.25, 10.0)], "asks": [(99.29, 10.0)]},
        ]
        res_5s = mm.simulate_arm(events_5s_gap, 0.01, arm)
        self.assertEqual(res_5s["stale_exit_blocks"], 1)
        self.assertEqual(res_5s["taker_exits"], 1)
        self.assertTrue(res_5s["terminal_flat"])
        # Exit settled at 99.25 (after re-queue), NOT 100.00!
        self.assertLess(res_5s["realized_net_usd"], -1.0)

        # (b) decide() freezes new opens while exit/reduce IOC is pending
        events_freeze = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            # At 10_300: max_hold_ms=10_000 -> SELL IOC queued for 10_630.
            # Book at 10_400 would otherwise allow opening BID if position were below cap or flipped;
            # verify no new open orders are placed while IOC is pending!
            {"ts": 10_300, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 10_400, "kind": "book", "bids": [(99.98, 10.0)], "asks": [(100.02, 10.0)]},
            {"ts": 10_500, "kind": "trade", "side": "SELL", "price": 99.97, "size": 5.0},
            {"ts": 10_650, "kind": "book", "bids": [(99.98, 10.0)], "asks": [(100.02, 10.0)]},
        ]
        res_freeze = mm.simulate_arm(events_freeze, 0.01, arm, declared_end_ms=20_000)
        # Only initial BID+ASK at t=0 + reducing ASK after fill = 3 orders; NO new opening BID during pending IOC!
        self.assertEqual(res_freeze["maker_fills"], 1)

        # (c) Backoff scheduling on rejected cancels and reduce_ioc (no 0 ms spin-retry) + deferred IOC routed through request_gate
        gate_calls: list[tuple[int, str, bool]] = []

        def reject_cancel_and_ioc_gate(at_ms: int, op: str) -> bool:
            allowed = op == "open"
            gate_calls.append((at_ms, op, allowed))
            return allowed

        events_backoff = [
            {"ts": 0, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]},
            {"ts": 250, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            # Book moves sharply at 1_000 & 1_050 (triggers cancel attempts; 1_050 must be suppressed by backoff!)
            {"ts": 1_000, "kind": "book", "bids": [(100.20, 10.0)], "asks": [(100.24, 10.0)]},
            {"ts": 1_050, "kind": "book", "bids": [(100.25, 10.0)], "asks": [(100.29, 10.0)]},
            # Pending IOC at 10_300 & 10_350 (10_350 must be suppressed by backoff!)
            {"ts": 10_300, "kind": "book", "bids": [(100.25, 10.0)], "asks": [(100.29, 10.0)]},
            {"ts": 10_350, "kind": "book", "bids": [(100.25, 10.0)], "asks": [(100.29, 10.0)]},
            # Print at 1_200 fills resting ASK (whose cancel was rejected, so it stayed fillable!)
            {"ts": 1_200, "kind": "trade", "side": "BUY", "price": 100.04, "size": 5.0},
        ]
        res_bk = mm.simulate_arm(
            events_backoff, 0.01, arm, request_gate=reject_cancel_and_ioc_gate, retry_backoff_ms=250
        )
        self.assertGreaterEqual(res_bk["cancel_rejected"], 1)
        # No duplicate same-ms or within-250ms spin-retries for reduce_ioc or cancel
        cancel_ts = [t for t, op, ok in gate_calls if op == "cancel" and not ok]
        ioc_ts = [t for t, op, ok in gate_calls if op == "reduce_ioc" and not ok]
        for a, b in zip(cancel_ts, cancel_ts[1:]):
            self.assertGreaterEqual(b - a, 250)
        for a, b in zip(ioc_ts, ioc_ts[1:]):
            self.assertGreaterEqual(b - a, 250)

        # Deferred IOC on stale book must also route through request_gate!
        def reject_ioc_at_recovery(at_ms: int, op: str) -> bool:
            allowed = not (op == "reduce_ioc" and at_ms >= 15_000)
            gate_calls.append((at_ms, op, allowed))
            return allowed

        gate_calls.clear()
        res_def = mm.simulate_arm(events_5s_gap, 0.01, arm, request_gate=reject_ioc_at_recovery, retry_backoff_ms=250)
        self.assertEqual(res_def["stale_exit_blocks"], 1)
        self.assertGreaterEqual(res_def["ioc_rejected"], 1)
        self.assertFalse(res_def["terminal_flat"])

        # WP0 exclusion filters out BTC & ETH on lighter Core
        targets_wp0, prov_wp0 = mm.build_full_universe_targets(exclude_wp0_frozen=True)
        lt_syms = {t.symbol for t in targets_wp0 if t.venue == "lighter"}
        self.assertNotIn("BTC", lt_syms)
        self.assertNotIn("ETH", lt_syms)
        self.assertIn("SOL", lt_syms)
        self.assertEqual(len(prov_wp0["wp0_excluded_targets"]), 2)

        # Row-tearing fix: no arg_min in script, uses deterministic (available_at_ms, sequence)
        src_text = (SCRIPT_DIR / "research_track03_full_universe_speedbump_mm.py").read_text(encoding="utf-8")
        self.assertNotIn("arg_min(", src_text)
        self.assertIn("ORDER BY available_at_ms ASC, sequence ASC", src_text)

    def test_overdue_ioc_uses_pre_update_book_and_preserves_exact_due_ordering(self) -> None:
        base_ms = 1_000_000_000_000
        arm = mm.SpeedbumpArmConfig(
            name="synthetic_ioc_order",
            order_delay_ms=200,
            cancel_delay_ms=200,
            exit_delay_ms=100,
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=1_000,
            terminal_flatten_lead_ms=0,
            keep_queue_ticks=0,
            queue_ahead_fraction=0.0,
            maker_fee_bps=1.5,
            taker_fee_bps=2.5,
            use_oracle_anchor=False,
            quiet_regime_only=False,
            inventory_skew_bps_per_full_limit=0.0,
            vol_spread_mult=0.0,
            markout_shield_adverse_threshold_bps=0.0,
            min_entry_edge_bps=0.0,
        )

        def make_events(side: str) -> list[dict[str, object]]:
            def book(off: int, bb: float, ba: float) -> dict[str, object]:
                return {"ts": base_ms + off, "kind": "book", "bb": bb, "bsz": 10.0, "ba": ba, "asz": 10.0}

            def trade(off: int, tside: str, px: float, qty: float) -> dict[str, object]:
                return {"ts": base_ms + off, "kind": "trade", "side": tside, "price": px, "size": qty}

            if side == "long":
                return [
                    book(-1_000, 100.00, 100.04),
                    trade(-700, "SELL", 99.99, 0.25),
                    book(0, 100.02, 100.06),
                    book(250, 100.02, 100.06),
                    trade(600, "BUY", 100.07, 5.0),
                    book(2_000, 110.00, 110.04),
                ]
            return [
                book(-1_000, 100.00, 100.04),
                trade(-700, "BUY", 100.05, 0.25),
                book(0, 99.98, 100.02),
                book(250, 99.98, 100.02),
                trade(600, "SELL", 99.97, 5.0),
                book(2_000, 90.00, 90.04),
            ]

        cmp_keys = ("maker_fills", "taker_exits", "maker_volume_usd", "taker_volume_usd", "net", "terminal_flat")
        for side in ("long", "short"):
            jump_ev = make_events(side)
            jump_res = mm.simulate_arm(jump_ev, 0.01, arm)
            due_ev = [*jump_ev[:-1], dict(jump_ev[-2], ts=base_ms + 700), jump_ev[-1]]
            due_res = mm.simulate_arm(due_ev, 0.01, arm)
            flat_ev = [*jump_ev[:-1], dict(jump_ev[3], ts=jump_ev[-1]["ts"])]
            flat_res = mm.simulate_arm(flat_ev, 0.01, arm)
            self.assertLess(jump_res["net"], -0.005)
            self.assertTrue(jump_res["terminal_flat"])
            self.assertEqual({k: jump_res[k] for k in cmp_keys}, {k: due_res[k] for k in cmp_keys})
            self.assertEqual({k: jump_res[k] for k in cmp_keys}, {k: flat_res[k] for k in cmp_keys})

            exact_due_ev = [*jump_ev[:-1], dict(jump_ev[-1], ts=base_ms + 700)]
            exact_due_res = mm.simulate_arm(exact_due_ev, 0.01, arm)
            self.assertGreater(exact_due_res["net"], 2.48)
            self.assertTrue(exact_due_res["terminal_flat"])

    def test_causal_tick_warmup_and_postwarmup_book_gate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            win_id = "w19"
            cid = "tokyo-rwa-20261123T061452Z-w19"
            for dataset, venue in (("bbo_quotes", "lighter_robinhood"), ("public_trades", "lighter_robinhood")):
                rel = f"parquet/{dataset}/collector_region=tokyo/venue={venue}/utc_date=2026-11-23/campaign_id={cid}"
                p = root / rel / "part.parquet"
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"PAR1")

            targets = [
                t
                for t in mm.build_full_universe_targets()[0]
                if t.venue == "lighter_robinhood" and t.symbol == "AAPL"
            ]
            win_map = {"rwa": {"campaign_id": cid, "utc_date": "2026-11-23"}}
            raw_mkt = targets[0].raw_market

            def make_bbo_rows(post_count: int) -> list[tuple[str, int, float, float, float, float]]:
                rows = [(raw_mkt, 0, 100.0, 10.0, 100.05, 10.0), (raw_mkt, 30_000, 100.0, 10.0, 100.05, 10.0)]
                for i in range(post_count):
                    # Finer 1e-4 post-warmup price must not mutate tick_inferred (0.01 from warmup ask).
                    rows.append((raw_mkt, 60_000 + i * 250, 100.0001, 10.0, 100.0501, 10.0))
                return rows

            def run_case(
                post_count: int,
                ref_rows_map: dict[str, list[tuple[str, int, float, float, float, float]]] | None = None,
            ) -> tuple[list[dict[str, object]], float, float, float, int]:
                bbo_rows = make_bbo_rows(post_count)
                trade_rows = [(raw_mkt, 10_000, "SELL", 95.0, 50.0)]
                ref_rows_map = ref_rows_map or {}
                for rv in ref_rows_map:
                    rp = root / f"parquet/bbo_quotes/collector_region=tokyo/venue={rv}/utc_date=2026-11-23/campaign_id={cid}/part.parquet"
                    rp.parent.mkdir(parents=True, exist_ok=True)
                    rp.write_bytes(b"PAR1")

                class _FakeCursor:
                    def __init__(self, res: object) -> None:
                        self._res = res

                    def fetchall(self) -> object:
                        return self._res

                class _FakeConn:
                    def execute(self, sql: str, params: object = None) -> _FakeCursor:
                        rows = bbo_rows
                        for rv, rv_rows in ref_rows_map.items():
                            if f"venue={rv}/" in sql:
                                rows = rv_rows
                                break
                        if "COALESCE(MAX(available_at_ms - prev_ts), 0)" in sql:
                            if not rows:
                                return _FakeCursor([])
                            span = rows[-1][1] - rows[0][1]
                            stat = (rows[0][0], len(rows), rows[0][1], rows[-1][1], min(250, span))
                            return _FakeCursor([stat])
                        if "FROM read_parquet" in sql and "aggressor_side" not in sql:
                            return _FakeCursor(rows)
                        if "aggressor_side" in sql:
                            return _FakeCursor(trade_rows)
                        return _FakeCursor([])

                    def close(self) -> None:
                        return None

                fake_duckdb = types.SimpleNamespace(connect=lambda *_a, **_k: _FakeConn())
                with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                    return mm._eval_single_window(
                        root,
                        win_id,
                        win_map,
                        targets,
                        "stage-a",
                        ((200, 300, 330),),
                        None,
                        0.0,
                        None,
                    )

            rows_short, *_ = run_case(199)
            self.assertEqual(len(rows_short), 1)
            self.assertEqual(rows_short[0]["skipped"], "too_few_post_warmup_books:199")

            rows_pass, *_ = run_case(200)
            self.assertGreaterEqual(len(rows_pass), 1)
            self.assertTrue(all("skipped" not in r for r in rows_pass))
            self.assertEqual(rows_pass[0]["tick_inferred"], 0.01)
            self.assertEqual(rows_pass[0]["replay_start_ms"], 60_000)
            self.assertFalse(rows_pass[0]["cont"])
            self.assertTrue(all(r["maker_fills"] == 0 for r in rows_pass))

            # Ref scoping: 199 in-window + 1 post-declared_end ref row must NOT qualify "arcus" in refs_used.
            arc_mkt = mm.VENUE_SYMBOL_MAP["arcus"]["AAPL"]
            last_scored_ts = 60_000 + 199 * 250
            arc_short = [(arc_mkt, 60_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(199)] + [
                (arc_mkt, last_scored_ts + 250, 100.0, 10.0, 100.05, 10.0)
            ]
            rows_ref_short, *_ = run_case(200, {"arcus": arc_short})
            self.assertEqual(rows_ref_short[0]["refs_used"], [])
            self.assertEqual(rows_ref_short[0]["ref_rows_in_scored_window"], {"arcus": 199, "trade_xyz": 0})
            self.assertEqual(rows_ref_short[0]["ref_admitted_at_ms"], {})

            arc_valid = [(arc_mkt, 60_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(200)]
            rows_ref_valid, *_ = run_case(200, {"arcus": arc_valid})
            self.assertEqual(rows_ref_valid[0]["refs_used"], ["arcus"])
            self.assertEqual(rows_ref_valid[0]["ref_rows_in_scored_window"], {"arcus": 200, "trade_xyz": 0})
            self.assertEqual(rows_ref_valid[0]["ref_admitted_at_ms"], {"arcus": last_scored_ts})


if __name__ == "__main__":
    unittest.main()
