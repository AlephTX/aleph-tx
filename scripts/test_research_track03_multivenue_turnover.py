#!/usr/bin/env python3
"""Stdlib-only unit tests for `scripts/research_track03_multivenue_turnover.py`."""

from __future__ import annotations

import json
import re
import subprocess
import sys
import tempfile
import types
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import eval_volume_farming_cost as vf  # noqa: E402
import research_track03_multivenue_turnover as t3  # noqa: E402


class ResearchTrack03MultivenueTurnoverTests(unittest.TestCase):
    def test_stdlib_only_isolated_subprocess_blocking_third_party(self) -> None:
        code = "\n".join(
            [
                "import builtins, sys",
                "blocked = {'numpy', 'duckdb', 'pyarrow', 'pandas', 'scipy'}",
                "orig_import = builtins.__import__",
                "def guarded(name, globals=None, locals=None, fromlist=(), level=0):",
                "    if name.split('.')[0] in blocked:",
                "        raise ImportError(f'blocked third-party import: {name}')",
                "    return orig_import(name, globals, locals, fromlist, level)",
                "builtins.__import__ = guarded",
                f"sys.path.insert(0, {str(SCRIPT_DIR)!r})",
                "import research_track03_multivenue_turnover as m",
                "res = m.run_self_test()",
                "assert res['self_test'] == 'ok'",
            ]
        )
        proc = subprocess.run(
            [sys.executable, "-c", code],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr or proc.stdout)

    def test_dynamic_campaign_discovery_splits_and_cross_midnight_glob(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Populate synthetic W01..W25 Hive dirs: crypto skips w08, rwa omits w06/w08/w10..w12/w22, bulk has w01..w25
            for w in range(1, 26):
                cid_bulk = f"tokyo-bulk-20261120T000000Z-w{w:02d}"
                (root / "parquet/bbo_quotes/collector_region=tokyo/venue=bulk/utc_date=2026-11-20" / f"campaign_id={cid_bulk}").mkdir(parents=True)
                if w != 8:
                    cid_cr = f"tokyo-crypto-20261120T000000Z-w{w:02d}"
                    (root / "parquet/bbo_quotes/collector_region=tokyo/venue=lighter/utc_date=2026-11-20" / f"campaign_id={cid_cr}").mkdir(parents=True)
                if w in (1, 2, 3, 4, 5, 7, 9, 13, 14, 15, 16, 17, 18, 19, 20, 21, 23, 24, 25):
                    cid_rw = f"tokyo-rwa-20261120T000000Z-w{w:02d}"
                    (root / "parquet/bbo_quotes/collector_region=tokyo/venue=arcus/utc_date=2026-11-20" / f"campaign_id={cid_rw}").mkdir(parents=True)

            full_dev = t3.discover_campaigns(root, "full_dev")
            holdout = t3.discover_campaigns(root, "holdout")
            crypto_dev = [w for w, d in full_dev.items() if "crypto" in d]
            rwa_dev = [w for w, d in full_dev.items() if "rwa" in d]
            bulk_dev = [w for w, d in full_dev.items() if "bulk" in d]
            self.assertEqual(len(crypto_dev), 19)
            self.assertNotIn("w08", crypto_dev)
            self.assertEqual(len(rwa_dev), 15)
            self.assertEqual(len(bulk_dev), 20)

            crypto_ho = [w for w, d in holdout.items() if "crypto" in d]
            rwa_ho = [w for w, d in holdout.items() if "rwa" in d]
            bulk_ho = [w for w, d in holdout.items() if "bulk" in d]
            self.assertEqual(crypto_ho, ["w21", "w22", "w23", "w24", "w25"])
            self.assertEqual(rwa_ho, ["w21", "w23", "w24", "w25"])
            self.assertEqual(bulk_ho, ["w21", "w22", "w23", "w24", "w25"])

            # Cross-midnight parquet globbing
            cid = "tokyo-crypto-20261124T231506Z-w23"
            d0 = root / "parquet/bbo_quotes/collector_region=tokyo/venue=lighter/utc_date=2026-11-24" / f"campaign_id={cid}"
            d1 = root / "parquet/bbo_quotes/collector_region=tokyo/venue=lighter/utc_date=2026-11-25" / f"campaign_id={cid}"
            d2 = root / "parquet/bbo_quotes/collector_region=tokyo/venue=lighter/utc_date=2026-11-26" / f"campaign_id={cid}"
            for d in (d0, d1, d2):
                d.mkdir(parents=True, exist_ok=True)
            f0, f1, f2 = d0 / "a.parquet", d1 / "b.parquet", d2 / "c.parquet"
            for f in (f0, f1, f2):
                f.write_bytes(b"PAR1")
            found = t3._campaign_parquet_files(root, "bbo_quotes", "lighter", "2026-11-24", cid)
            self.assertEqual(found, sorted([str(f0.resolve()), str(f1.resolve())]))

    def test_targets_settlements_and_utc_session_boundaries(self) -> None:
        targets = t3.build_default_targets(include_bulk_diagnostic=True)
        self.assertEqual({t.symbol for t in targets if t.domain == "crypto"}, {"BTC", "ETH", "SOL"})
        self.assertEqual(
            {t.symbol for t in targets if t.domain == "rwa"},
            {"AAPL", "SPY", "QQQ", "NVDA", "TSLA", "DRAM", "SNDK"},
        )
        by_venue = {(t.venue, t.settlement, t.account_fee_status, t.has_public_trades) for t in targets}
        self.assertIn(("lighter", "USDC", "public_tier0_unverified", True), by_venue)
        self.assertIn(("lighter_robinhood", "USDG", "public_tier0_unverified", True), by_venue)
        self.assertIn(("extended", "USDC", "account_evidence_required", True), by_venue)
        self.assertIn(("arcus", "USDG", "public_tier0_schedule_only", True), by_venue)
        self.assertIn(("bulk", "USDC", "account_evidence_required", False), by_venue)

        t_asia = int(datetime(2026, 11, 24, 10, 59, 0, tzinfo=timezone.utc).timestamp() * 1000)
        t_ext1 = int(datetime(2026, 11, 24, 11, 0, 0, tzinfo=timezone.utc).timestamp() * 1000)
        t_rth0 = int(datetime(2026, 11, 24, 13, 30, 0, tzinfo=timezone.utc).timestamp() * 1000)
        t_ext2 = int(datetime(2026, 11, 24, 20, 0, 0, tzinfo=timezone.utc).timestamp() * 1000)
        self.assertEqual(t3.classify_utc_session(t_asia), "overnight_asia")
        self.assertEqual(t3.classify_utc_session(t_ext1), "us_extended")
        self.assertEqual(t3.classify_utc_session(t_rth0), "us_rth")
        self.assertEqual(t3.classify_utc_session(t_ext2), "us_extended")

    def test_rwa_session_gating_blocks_us_rth_openings_but_keeps_reducing_exits(self) -> None:
        t_ext = int(datetime(2026, 11, 24, 13, 29, 55, tzinfo=timezone.utc).timestamp() * 1000)
        t_rth = int(datetime(2026, 11, 24, 13, 30, 2, tzinfo=timezone.utc).timestamp() * 1000)
        events = [
            {"ts": t_ext, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.04, "asz": 10.0},
            {"ts": t_ext + 300, "kind": "trade", "side": "SELL", "price": 99.99, "size": 8.0},
            {"ts": t_rth, "kind": "book", "bb": 100.02, "bsz": 10.0, "ba": 100.06, "asz": 10.0},
            {"ts": t_rth + 250, "kind": "book", "bb": 100.02, "bsz": 10.0, "ba": 100.06, "asz": 10.0},
            {"ts": t_rth + 600, "kind": "trade", "side": "BUY", "price": 100.07, "size": 8.0},
            {"ts": t_rth + 700, "kind": "trade", "side": "SELL", "price": 100.01, "size": 8.0},
            {"ts": t_rth + 2_000, "kind": "book", "bb": 100.02, "bsz": 10.0, "ba": 100.06, "asz": 10.0},
        ]
        g4_quiet = t3.build_ablation_arms("lighter", "rwa", arm_names=["G4_quiet_sessions_only"])[0]
        res = t3.simulate_turnover_arm(events, 0.01, g4_quiet)
        self.assertTrue(res["terminal_flat"])
        self.assertEqual(res["maker_fills"], 2)
        self.assertLess(res["taker_exit_share_s"], 0.005)
        self.assertGreater(res["session_gated_ticks"], 0)
        self.assertAlmostEqual(res["_exact_gross_usd"], res["_exact_cash_ex_fee_usd"], places=9)

    def test_crypto_causal_vol_quartile_gate_and_exact_cost_identity(self) -> None:
        t0 = int(datetime(2026, 11, 24, 1, 0, 0, tzinfo=timezone.utc).timestamp() * 1000)
        events = []
        for i in range(20):
            ts = t0 + i * 5_000
            events.append({"ts": ts, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]})
        t_q = t0 + 20 * 5_000
        events.append({"ts": t_q, "kind": "book", "bids": [(100.00, 10.0)], "asks": [(100.04, 10.0)]})
        events.append({"ts": t_q + 300, "kind": "trade", "side": "SELL", "price": 99.99, "size": 8.0})
        events.append({"ts": t_q + 1_000, "kind": "book", "bids": [(100.02, 10.0)], "asks": [(100.06, 10.0)]})
        events.append({"ts": t_q + 1_060, "kind": "book", "bids": [(100.02, 10.0)], "asks": [(100.06, 10.0)]})
        events.append({"ts": t_q + 1_300, "kind": "trade", "side": "BUY", "price": 100.07, "size": 8.0})

        t_v = t_q + 5_000
        events.append({"ts": t_v, "kind": "book", "bids": [(100.20, 10.0)], "asks": [(100.24, 10.0)]})
        events.append({"ts": t_v + 300, "kind": "trade", "side": "SELL", "price": 100.19, "size": 8.0})
        events.append({"ts": t_v + 2_000, "kind": "book", "bids": [(100.20, 10.0)], "asks": [(100.24, 10.0)]})

        arm = t3.TurnoverArmConfig(
            name="G4_low_vol_q25",
            ablation_group="quiet_sessions_only",
            order_delay_ms=40,
            cancel_delay_ms=40,
            exit_delay_ms=45,
            maker_fee_bps=0.0,
            taker_fee_bps=2.50,
            rebate_bps=0.0,
            use_as_skew=True,
            quiet_regime_only=True,
            quiet_max_sigma_bps=1.2,
            causal_vol_quantile_max=0.25,
            causal_vol_min_samples=10,
        )
        res = t3.simulate_turnover_arm(events, 0.01, arm)
        self.assertTrue(res["terminal_flat"])
        self.assertEqual(res["maker_fills"], 2)
        self.assertGreater(res["vol_quantile_gated_ticks"], 0)
        self.assertAlmostEqual(res["_exact_gross_usd"], res["_exact_cash_ex_fee_usd"], places=9)
        self.assertAlmostEqual(res["net"], res["gross_usd"] - res["fee_usd"], places=6)
        bd = vf.compute_volume_farming_cost(
            res["gross_ex_fee_bps"],
            res["taker_exit_share_s"],
            arm.taker_fee_bps,
            maker_fee_bps=arm.maker_fee_bps,
            rebate_bps=0.0,
        )
        self.assertAlmostEqual(res["double_sided_usd_per_m"], bd.double_sided_usd_per_m, places=3)

    def test_regime_stratification_tail_risk_and_bulk_separation(self) -> None:
        def _row(win: str, venue: str, ev_mode: str, vol: float, spr: float, drft: float, fee: float) -> dict:
            return {
                "win": win,
                "domain": "crypto",
                "arm": "G4_all_hours",
                "ablation_group": "all_hours",
                "venue": venue,
                "symbol": "BTC",
                "settlement": "USDC",
                "account_fee_status": "public_tier0_unverified",
                "fill_evidence_mode": ev_mode,
                "continuity": {"hours": 10.25},
                "cont": True,
                "realized_1s_vol_bps": vol,
                "p99_1s_abs_ret_bps": vol * 3.0,
                "cyc": 10,
                "fills": 20,
                "spr": spr,
                "drft": drft,
                "pex": 0.0,
                "tslp": 0.0,
                "fee_usd": fee,
                "net": spr + drft - fee,
                "double_sided_usd_per_m": 0.0,
                "ntl": 2000.0,
                "maker_volume_usd": 3800.0,
                "taker_volume_usd": 200.0,
                "maker_fee_bps": 0.0,
                "taker_fee_bps": 0.0,
                "rebate_bps": 0.0,
                "markout_1s_bps": 0.1,
                "markout_1s_den": 2000.0,
                "markout_5s_bps": None,
                "markout_5s_den": 0.0,
                "markout_10s_bps": None,
                "markout_10s_den": 0.0,
            }

        rows = [
            _row("w01", "lighter", "public_trades", 0.50, 2.0, -0.5, 0.0),   # calm: +1.5
            _row("w03", "lighter", "public_trades", 1.00, 1.0, -4.0, 0.0),   # extreme_crash (w03): -3.0
            _row("w04", "lighter", "public_trades", 0.90, 2.0, -1.0, 0.0),   # normal: +1.0
            _row("w01", "bulk", "book_diff_diagnostic", 0.50, 1.0, -0.5, 0.2),
        ]
        summary = t3.annotate_and_aggregate_turnover(rows)
        lt = summary["by_domain_arm_venue"]["crypto|G4_all_hours|lighter|public_trades"]
        self.assertEqual(lt["windows_covered"], 3)
        self.assertAlmostEqual(lt["hours_covered"], 30.75, places=2)
        self.assertAlmostEqual(lt["positive_window_ratio"], 2.0 / 3.0, places=3)
        self.assertAlmostEqual(lt["max_drawdown_usd"], 3.0, places=4)
        self.assertEqual(lt["worst_10h_window"]["win"], "w03")
        self.assertEqual(lt["worst_10h_window"]["regime"], "extreme_crash")
        self.assertIn("calm", lt["regime_breakdown"])
        self.assertIn("normal", lt["regime_breakdown"])
        self.assertIn("extreme_crash", lt["regime_breakdown"])
        self.assertEqual(len(lt["cumulative_curve"]), 3)
        self.assertIn("crypto|G4_all_hours|bulk|book_diff_diagnostic", summary["by_domain_arm_venue"])
        self.assertEqual(len(summary["w03_extreme_highlight"]), 1)

    def test_cli_self_test(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(SCRIPT_DIR / "research_track03_multivenue_turnover.py"), "--self-test"],
            check=True,
            capture_output=True,
            text=True,
        )
        payload = json.loads(proc.stdout)
        self.assertEqual(payload["self_test"], "ok")
        self.assertEqual(payload["bulk_mode"], "book_diff_diagnostic")

    def test_opt01_snapshot_and_fee_evidence_overrides(self) -> None:
        venues_rs = (SCRIPT_DIR.parent / "src" / "venues.rs").read_text(encoding="utf-8")
        m = re.search(r'VENUE_CAPABILITY_SNAPSHOT_VERSION[^"]*"([^"]+)"', venues_rs)
        self.assertIsNotNone(m)
        self.assertEqual(t3.VENUE_CAPABILITY_SNAPSHOT_VERSION, m.group(1))

        ev_payload = {
            "schema_version": "aleph_account_fee_evidence_v1",
            "audited_at_utc": "2026-11-22T17:26:28+00:00",
            "venues": {
                "arcus": {
                    "account_fee_status": "public_tier0_schedule_only",
                    "maker_fee_bps": None,
                    "taker_fee_bps": None,
                    "public_tier0_schedule_summary": {
                        "tier0_fee_profiles": [
                            {"maker_fee_bps": "0", "taker_fee_bps": "2.25"},
                            {"maker_fee_bps": "1.5", "taker_fee_bps": "4.5"},
                        ],
                        "custom_schedule_tier0_bps": {
                            "AAPL-USD": {"maker_fee_bps": "0", "taker_fee_bps": "2.25"},
                        },
                    },
                },
                "lighter": {
                    "account_fee_status": "public_schedule_only_unverified_account_tier",
                    "maker_fee_bps": None,
                    "taker_fee_bps": None,
                    "public_schedule_maker_fee_bps": "0",
                    "public_schedule_taker_fee_bps": "0",
                },
                "extended": {
                    "account_fee_status": "unknown_requires_account_evidence",
                    "maker_fee_bps": None,
                    "taker_fee_bps": None,
                },
                "bulk": {
                    "account_fee_status": "unknown_requires_account_evidence",
                    "maker_fee_bps": None,
                    "taker_fee_bps": None,
                },
            },
        }
        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "fee_ev.json"
            ev_path.write_text(json.dumps(ev_payload), encoding="utf-8")

            targets, prov = t3.build_targets_with_provenance(
                include_bulk_diagnostic=True, fee_evidence_path=ev_path, arcus_fee_tier="level_0"
            )
            self.assertTrue(prov["fee_evidence_loaded"])
            self.assertEqual(prov["venue_capability_snapshot_version"], m.group(1))
            by_key = {(t.venue, t.domain, t.symbol): t for t in targets}
            self.assertEqual(by_key[("lighter", "crypto", "BTC")].account_fee_status, "public_schedule_only_unverified_account_tier")
            self.assertEqual(by_key[("lighter_robinhood", "crypto", "BTC")].account_fee_status, "public_tier0_unverified")
            self.assertEqual(by_key[("extended", "crypto", "BTC")].account_fee_status, "unknown_requires_account_evidence")
            self.assertEqual(by_key[("bulk", "crypto", "BTC")].account_fee_status, "unknown_requires_account_evidence")
            self.assertEqual(by_key[("arcus", "crypto", "BTC")].maker_fee_bps, 1.50)
            self.assertEqual(by_key[("arcus", "crypto", "BTC")].taker_fee_bps, 4.50)
            self.assertEqual(by_key[("arcus", "rwa", "AAPL")].fee_source, "evidence_public_tier0_custom_market")
            self.assertEqual(by_key[("arcus", "rwa", "AAPL")].taker_fee_bps, 2.25)

            sens_targets, _ = t3.build_targets_with_provenance(
                include_bulk_diagnostic=False, fee_evidence_path=ev_path, arcus_fee_tier="level_4"
            )
            sens_map = {(t.venue, t.domain, t.symbol): t for t in sens_targets}
            self.assertEqual(sens_map[("arcus", "crypto", "BTC")].taker_fee_bps, 2.30)
            self.assertEqual(sens_map[("arcus", "rwa", "AAPL")].taker_fee_bps, 1.15)
            self.assertEqual(sens_map[("arcus", "rwa", "AAPL")].account_fee_status, "account_evidence_required")

            bad_path = Path(tmp) / "bad.json"
            bad_path.write_text(json.dumps({"venues": {"lighter": {"maker_fee_bps": True, "taker_fee_bps": "0"}}}), encoding="utf-8")
            with self.assertRaises(ValueError):
                t3.build_targets_with_provenance(fee_evidence_path=bad_path)

    def test_reducing_quotes_size_to_position_and_guard_ioc_race(self) -> None:
        boundary_ms = int(datetime(2000, 1, 3, 13, 30, tzinfo=timezone.utc).timestamp() * 1000)
        init_qty = 0.25

        def make_arm(max_hold_ms: int) -> t3.TurnoverArmConfig:
            return t3.TurnoverArmConfig(
                name="synthetic_session_reduction",
                ablation_group="silent_control",
                quote_usd=200.0,
                max_pos_usd=400.0,
                max_hold_ms=max_hold_ms,
                order_delay_ms=200,
                cancel_delay_ms=200,
                queue_ahead_fraction=0.0,
                maker_fee_bps=1.5,
                taker_fee_bps=2.5,
                rebate_bps=0.0,
                allowed_utc_sessions=("us_extended",),
            )

        def make_events(first_side: str, red_liq: float) -> list[dict[str, object]]:
            def book(off: int, bb: float, ba: float) -> dict[str, object]:
                return {"ts": boundary_ms + off, "kind": "book", "bb": bb, "bsz": 10.0, "ba": ba, "asz": 10.0}

            def trade(off: int, side: str, px: float, qty: float) -> dict[str, object]:
                return {"ts": boundary_ms + off, "kind": "trade", "side": side, "price": px, "size": qty}

            if first_side == "long":
                en_side, en_px, ex_side, ex_px = "SELL", 99.99, "BUY", 100.07
                rep_bb, rep_ba, adv_bb, adv_ba = 100.02, 100.06, 110.00, 110.04
            else:
                en_side, en_px, ex_side, ex_px = "BUY", 100.05, "SELL", 99.97
                rep_bb, rep_ba, adv_bb, adv_ba = 99.98, 100.02, 90.00, 90.04
            return [
                book(-1000, 100.00, 100.04),
                trade(-700, en_side, en_px, init_qty),
                book(0, rep_bb, rep_ba),
                book(250, rep_bb, rep_ba),
                trade(600, ex_side, ex_px, red_liq),
                book(2000, adv_bb, adv_ba),
            ]

        for side in ("long", "short"):
            res = t3.simulate_turnover_arm(make_events(side, 5.0), 0.01, make_arm(60_000))
            self.assertTrue(res["terminal_flat"])
            self.assertGreater(res["session_gated_ticks"], 0)
            self.assertEqual(res["maker_fills"], 2)
            self.assertEqual(res["orders_placed"], 3)
            self.assertEqual(res["can"], 2)
            self.assertEqual(res["taker_exits"], 0)
            self.assertGreater(res["net"], 0.0)
            self.assertLess(res["maker_volume_usd"], 60.0)
            self.assertAlmostEqual(res["_exact_gross_usd"], res["_exact_cash_ex_fee_usd"], places=9)

            ioc_race = t3.simulate_turnover_arm(make_events(side, 5.0), 0.01, make_arm(800))
            ioc_zero = t3.simulate_turnover_arm(make_events(side, 0.0), 0.01, make_arm(800))
            self.assertTrue(ioc_race["terminal_flat"])
            self.assertEqual(ioc_race["maker_fills"], 1)
            self.assertEqual(ioc_race["taker_exits"], 1)
            self.assertEqual(ioc_race["orders_placed"], 3)
            self.assertEqual(ioc_race["alo_rejected"], 0)
            cmp_keys = (
                "maker_fills",
                "taker_exits",
                "maker_volume_usd",
                "taker_volume_usd",
                "fee_usd",
                "net",
                "orders_placed",
                "can",
                "session_gated_ticks",
                "terminal_flat",
            )
            self.assertEqual({k: ioc_race[k] for k in cmp_keys}, {k: ioc_zero[k] for k in cmp_keys})

            open_ev = make_events(side, init_qty)[:2]
            open_ev[1]["size"] = 5.0
            open_ev.append(dict(open_ev[0], ts=boundary_ms - 100))
            open_res = t3.simulate_turnover_arm(open_ev, 0.01, make_arm(60_000))
            self.assertEqual(open_res["session_gated_ticks"], 0)
            self.assertEqual(open_res["maker_fills"], 1)
            self.assertEqual(open_res["maker_volume_usd"], 200.0)

            rows = make_events(side, 5.0)
            ord_cross_ev = [*rows[:2], dict(rows[4], ts=boundary_ms - 600), dict(rows[0], ts=boundary_ms - 100)]
            ord_cross = t3.simulate_turnover_arm(ord_cross_ev, 0.01, make_arm(60_000))
            self.assertEqual(ord_cross["session_gated_ticks"], 0)
            self.assertEqual(ord_cross["maker_fills"], 2)
            self.assertGreaterEqual(ord_cross["maker_volume_usd"], 225.0)
            self.assertEqual(ord_cross["taker_exits"], 1)

    def test_causal_tick_warmup_and_postwarmup_book_gate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "tokyo-rwa-20261123T061452Z-w19"
            for dataset, venue in (("bbo_quotes", "lighter_robinhood"), ("public_trades", "lighter_robinhood")):
                rel = f"parquet/{dataset}/collector_region=tokyo/venue={venue}/utc_date=2026-11-23/campaign_id={cid}"
                p = root / rel / "part.parquet"
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"PAR1")

            def make_bbo_rows(post_count: int) -> list[tuple[int, float, float, float, float]]:
                rows = [(0, 100.0, 10.0, 100.05, 10.0), (30_000, 100.0, 10.0, 100.05, 10.0)]
                for i in range(post_count):
                    rows.append((60_000 + i * 250, 100.0001, 10.0, 100.0501, 10.0))
                return rows

            def run_case(post_count: int, extra_trade_ts: int | None = None) -> dict[str, object]:
                bbo_rows = make_bbo_rows(post_count)
                trade_rows = [(10_000, "SELL", 95.0, 50.0)]
                if extra_trade_ts is not None:
                    trade_rows.append((extra_trade_ts, "SELL", 99.75, 50.0))

                class _FakeCursor:
                    def __init__(self, res: object) -> None:
                        self._res = res

                    def fetchone(self) -> object:
                        return self._res

                    def fetchall(self) -> object:
                        return self._res

                class _FakeConn:
                    def execute(self, sql: str, params: object = None) -> _FakeCursor:
                        if "COALESCE(MAX(available_at_ms - prev_ts), 0)" in sql:
                            span = bbo_rows[-1][0] - bbo_rows[0][0]
                            return _FakeCursor((len(bbo_rows), bbo_rows[0][0], bbo_rows[-1][0], min(250, span)))
                        if "FROM read_parquet" in sql and "aggressor_side" not in sql:
                            return _FakeCursor(bbo_rows)
                        if "aggressor_side" in sql:
                            return _FakeCursor(trade_rows)
                        return _FakeCursor([])

                    def close(self) -> None:
                        return None

                fake_duckdb = types.SimpleNamespace(connect=lambda *_a, **_k: _FakeConn())
                with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                    return t3.run_duckdb_multivenue_eval(
                        root,
                        split="selection_dev",
                        window_ids=["w19"],
                        domains=("rwa",),
                        venues=("lighter_robinhood",),
                        symbols=("AAPL",),
                        include_bulk_diagnostic=False,
                    )

            out_short = run_case(199)
            rows_short = out_short["rows"]
            self.assertEqual(len(rows_short), 1)
            self.assertEqual(rows_short[0]["skipped"], "too_few_post_warmup_books:199")

            out_pass = run_case(200)
            rows_pass = out_pass["rows"]
            self.assertGreaterEqual(len(rows_pass), 1)
            self.assertTrue(all("skipped" not in r for r in rows_pass))
            self.assertEqual(rows_pass[0]["tick_inferred"], 0.01)
            self.assertEqual(rows_pass[0]["replay_start_ms"], 60_000)
            self.assertFalse(rows_pass[0]["cont"])
            self.assertTrue(all(r["maker_fills"] == 0 for r in rows_pass))

            last_scored_ts = 60_000 + 199 * 250
            out_beyond = run_case(200, extra_trade_ts=last_scored_ts + 5_000)
            self.assertEqual(out_beyond["rows"], rows_pass)

            out_boundary = run_case(200, extra_trade_ts=last_scored_ts)
            rows_boundary = out_boundary["rows"]
            self.assertGreaterEqual(sum(r["maker_fills"] for r in rows_boundary), 1)
            self.assertGreater(sum(r["maker_volume_usd"] for r in rows_boundary), 0.0)

    def test_reference_venue_selection_uses_scored_window_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "tokyo-rwa-20261123T061452Z-w19"
            for dataset, venue in (
                ("bbo_quotes", "arcus"),
                ("public_trades", "arcus"),
                ("bbo_quotes", "lighter_robinhood"),
                ("bbo_quotes", "lighter"),
            ):
                rel = f"parquet/{dataset}/collector_region=tokyo/venue={venue}/utc_date=2026-11-23/campaign_id={cid}"
                p = root / rel / "part.parquet"
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"PAR1")

            bbo_target = [(0, 100.0, 10.0, 100.05, 10.0), (30_000, 100.0, 10.0, 100.05, 10.0)]
            for i in range(200):
                bbo_target.append((60_000 + i * 250, 100.0001, 10.0, 100.0501, 10.0))
            last_scored_ts = bbo_target[-1][0]
            core_refs = [(60_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(200)]

            def run_case(rh_refs: list[tuple[int, float, float, float, float]]) -> list[dict[str, object]]:
                class _FakeCursor:
                    def __init__(self, res: object) -> None:
                        self._res = res

                    def fetchone(self) -> object:
                        return self._res

                    def fetchall(self) -> object:
                        return self._res

                class _FakeConn:
                    def execute(self, sql: str, params: object = None) -> _FakeCursor:
                        if "venue=lighter_robinhood" in sql:
                            rows = rh_refs
                        elif "venue=lighter/" in sql:
                            rows = core_refs
                        elif "venue=arcus" in sql and "aggressor_side" not in sql:
                            rows = bbo_target
                        else:
                            rows = []
                        if "COALESCE(MAX(available_at_ms - prev_ts), 0)" in sql:
                            if not rows:
                                return _FakeCursor((0, 0, 0, 0))
                            span = rows[-1][0] - rows[0][0]
                            return _FakeCursor((len(rows), rows[0][0], rows[-1][0], min(250, span)))
                        if "FROM read_parquet" in sql:
                            return _FakeCursor(rows)
                        return _FakeCursor([])

                    def close(self) -> None:
                        return None

                fake_duckdb = types.SimpleNamespace(connect=lambda *_a, **_k: _FakeConn())
                with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                    out = t3.run_duckdb_multivenue_eval(
                        root,
                        split="selection_dev",
                        window_ids=["w19"],
                        domains=("rwa",),
                        venues=("arcus",),
                        symbols=("NVDA",),
                        arm_names=("S0_all_hours",),
                        include_bulk_diagnostic=False,
                    )
                return out["rows"]

            # RH has 199 in-window rows plus 200 post-declared_end rows -> must fall back to Core.
            rh_short_scoped = [(60_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(199)] + [
                (last_scored_ts + 5_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(200)
            ]
            fallback_rows = run_case(rh_short_scoped)
            self.assertEqual(len(fallback_rows), 1)
            self.assertEqual(fallback_rows[0]["ref_venue_used"], "lighter")

            # RH with 200 in-window rows qualifies normally.
            rh_valid = [(60_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(200)]
            valid_rows = run_case(rh_valid)
            self.assertEqual(len(valid_rows), 1)
            self.assertEqual(valid_rows[0]["ref_venue_used"], "lighter_robinhood")

    def test_causal_reference_promotion_and_ewma_basis_reset(self) -> None:
        # Part 1: exclusive_reference evicts old source and resets EWMA basis on switch.
        t0 = 100_000
        events = [
            {"ts": t0, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.05, "asz": 10.0},
            {"ts": t0 + 100, "kind": "ref", "venue": "lighter", "bid": 100.00, "ask": 100.05},
            {"ts": t0 + 500, "kind": "ref", "venue": "lighter_robinhood", "bid": 99.875, "ask": 99.925},
            {"ts": t0 + 600, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.05, "asz": 10.0},
            {"ts": t0 + 1_000, "kind": "trade", "side": "SELL", "price": 99.99, "size": 5.0},
            {"ts": t0 + 2_000, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.05, "asz": 10.0},
        ]
        g4 = t3.build_ablation_arms("arcus", "rwa", arm_names=["G4_all_hours"])[0]
        stream = t3.prepare_replay_stream(events, exclusive_reference=True)
        res = t3.simulate_prepared_arm(stream, 0.01, g4)
        self.assertGreaterEqual(res["maker_fills"], 1)

        # Part 2: Late RH admission must not alter earlier prefix replay under Core,
        # while promoting ref_venue_used from Core to RH at RH's 200th valid row.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "tokyo-rwa-20261123T061452Z-w19"
            for dataset, venue in (
                ("bbo_quotes", "arcus"),
                ("public_trades", "arcus"),
                ("bbo_quotes", "lighter_robinhood"),
                ("bbo_quotes", "lighter"),
            ):
                rel = f"parquet/{dataset}/collector_region=tokyo/venue={venue}/utc_date=2026-11-23/campaign_id={cid}"
                p = root / rel / "part.parquet"
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"PAR1")

            bbo_target = [(0, 100.0, 10.0, 100.05, 10.0), (30_000, 100.0, 10.0, 100.05, 10.0)]
            for i in range(300):
                bbo_target.append((60_000 + i * 250, 100.00, 10.0, 100.05, 10.0))
            core_refs = [(60_000 + i * 250, 100.00, 10.0, 100.05, 10.0) for i in range(300)]
            core_admit_ts = 60_000 + 199 * 250  # 109_750
            early_trade_ts = 115_000
            rh_admit_ts = 60_000 + 299 * 250  # 134_750
            trades = [(early_trade_ts, "SELL", 99.99, 5.0)]

            def run_eval(rh_refs: list[tuple[int, float, float, float, float]]) -> dict[str, object]:
                class _FakeCursor:
                    def __init__(self, res: object) -> None:
                        self._res = res

                    def fetchone(self) -> object:
                        return self._res

                    def fetchall(self) -> object:
                        return self._res

                class _FakeConn:
                    def execute(self, sql: str, params: object = None) -> _FakeCursor:
                        if "venue=lighter_robinhood" in sql:
                            rows = rh_refs
                        elif "venue=lighter/" in sql:
                            rows = core_refs
                        elif "venue=arcus" in sql and "aggressor_side" not in sql:
                            rows = bbo_target
                        elif "aggressor_side" in sql:
                            rows = trades
                        else:
                            rows = []
                        if "COALESCE(MAX(available_at_ms - prev_ts), 0)" in sql:
                            if not rows:
                                return _FakeCursor((0, 0, 0, 0))
                            span = rows[-1][0] - rows[0][0]
                            return _FakeCursor((len(rows), rows[0][0], rows[-1][0], min(250, span)))
                        if "FROM read_parquet" in sql:
                            return _FakeCursor(rows)
                        return _FakeCursor([])

                    def close(self) -> None:
                        return None

                fake_duckdb = types.SimpleNamespace(connect=lambda *_a, **_k: _FakeConn())
                with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                    out = t3.run_duckdb_multivenue_eval(
                        root,
                        split="selection_dev",
                        window_ids=["w19"],
                        domains=("rwa",),
                        venues=("arcus",),
                        symbols=("NVDA",),
                        arm_names=("G4_all_hours",),
                        include_bulk_diagnostic=False,
                    )
                return out["rows"][0]

            core_only_row = run_eval([])
            # RH reaches 200th valid row only at 134_750 (plus a corrupted non-finite quote skipped at 134_500).
            rh_late = [
                (60_000 + i * 250, 99.875, 10.0, 99.925, 10.0) for i in range(199)
            ] + [
                (rh_admit_ts - 250, float("nan"), 10.0, 99.925, 10.0),
                (rh_admit_ts, 99.875, 10.0, 99.925, 10.0),
            ]
            promoted_row = run_eval(rh_late)
            self.assertGreaterEqual(core_only_row["maker_fills"], 1)
            self.assertEqual(core_only_row["maker_fills"], promoted_row["maker_fills"])
            self.assertEqual(core_only_row["fills"], promoted_row["fills"])
            self.assertEqual(core_only_row["haz"], promoted_row["haz"])
            self.assertEqual(core_only_row["net"], promoted_row["net"])
            self.assertEqual(promoted_row["ref_venue_used"], "lighter_robinhood")
            self.assertEqual(
                promoted_row["ref_rows_in_scored_window"],
                {"lighter_robinhood": 200, "lighter": 300, "trade_xyz": 0},
            )
            self.assertEqual(
                promoted_row["ref_selection_transitions"],
                [
                    {"venue": "lighter", "available_at_ms": core_admit_ts},
                    {"venue": "lighter_robinhood", "available_at_ms": rh_admit_ts},
                ],
            )

    def test_duckdb_bbo_queries_require_isfinite_prices(self) -> None:
        captured_sqls: list[str] = []
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "tokyo-rwa-20261123T061452Z-w19"
            rel = f"parquet/bbo_quotes/collector_region=tokyo/venue=lighter_robinhood/utc_date=2026-11-23/campaign_id={cid}"
            p = root / rel / "part.parquet"
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(b"PAR1")

            bbo_rows = [(60_000 + i * 250, 100.0, 10.0, 100.05, 10.0) for i in range(5)]

            class _FakeCursor:
                def __init__(self, res: object) -> None:
                    self._res = res

                def fetchone(self) -> object:
                    return self._res

                def fetchall(self) -> object:
                    return self._res

            class _FakeConn:
                def execute(self, sql: str, params: object = None) -> _FakeCursor:
                    captured_sqls.append(sql)
                    if "COALESCE(MAX(available_at_ms - prev_ts), 0)" in sql:
                        return _FakeCursor((len(bbo_rows), bbo_rows[0][0], bbo_rows[-1][0], 250))
                    if "FROM read_parquet" in sql and "aggressor_side" not in sql:
                        return _FakeCursor(bbo_rows)
                    return _FakeCursor([])

                def close(self) -> None:
                    return None

            fake_duckdb = types.SimpleNamespace(connect=lambda *_a, **_k: _FakeConn())
            with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                t3.run_duckdb_multivenue_eval(
                    root,
                    split="selection_dev",
                    window_ids=["w19"],
                    domains=("rwa",),
                    venues=("lighter_robinhood",),
                    symbols=("AAPL",),
                    include_bulk_diagnostic=False,
                )

        bbo_sqls = [s for s in captured_sqls if "bid_px_f64" in s]
        self.assertEqual(len(bbo_sqls), 2)
        for sql in bbo_sqls:
            self.assertIn("isfinite(bid_px_f64)", sql)
            self.assertIn("isfinite(ask_px_f64)", sql)

        loader_names = (
            "research_track03_multivenue_turnover.py",
            "research_track03_patient_profit_frontier.py",
            "research_track03_core4_hold_ablation.py",
            "research_track03_full_universe_speedbump_mm.py",
            "eval_multivenue_three_tracks.py",
        )
        matched_clauses = 0
        for name in loader_names:
            lines = (SCRIPT_DIR / name).read_text(encoding="utf-8").splitlines()
            for idx, line in enumerate(lines):
                if "ask_px_f64 > bid_px_f64" in line:
                    matched_clauses += 1
                    window_text = "\n".join(lines[idx : idx + 3])
                    self.assertIn("isfinite(bid_px_f64) AND isfinite(ask_px_f64)", window_text, name)
        self.assertEqual(matched_clauses, 11)

    def test_duckdb_trade_queries_require_finite_positive_valid_side_and_exclude_transfers(self) -> None:
        loader_names = (
            "research_track03_multivenue_turnover.py",
            "research_track03_patient_profit_frontier.py",
            "research_track03_core4_hold_ablation.py",
            "research_track03_full_universe_speedbump_mm.py",
            "eval_multivenue_three_tracks.py",
        )
        matched_clauses = 0
        for name in loader_names:
            lines = (SCRIPT_DIR / name).read_text(encoding="utf-8").splitlines()
            for idx, line in enumerate(lines):
                if "price_f64 > 0" in line:
                    matched_clauses += 1
                    block = "\n".join(lines[max(0, idx - 2) : idx + 6])
                    self.assertIn("NOT is_zero_price_transfer", block, name)
                    self.assertIn("isfinite(price_f64) AND isfinite(size_f64)", block, name)
                    self.assertIn("upper(aggressor_side) IN ('BUY','B','BID','SELL','S','ASK')", block, name)
        self.assertEqual(matched_clauses, 6)

        captured_sqls: list[str] = []
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cid = "tokyo-rwa-20261123T061452Z-w19"
            for dataset in ("bbo_quotes", "public_trades"):
                rel = f"parquet/{dataset}/collector_region=tokyo/venue=lighter_robinhood/utc_date=2026-11-23/campaign_id={cid}"
                p = root / rel / "part.parquet"
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"PAR1")
            bbo_rows = [(0, 100.0, 10.0, 100.04, 10.0), (30_000, 100.0, 10.0, 100.04, 10.0)] + [
                (60_000 + i * 250, 100.0, 10.0, 100.04, 10.0) for i in range(200)
            ]
            bad_trades = [
                (70_000, "UNCLASSIFIED", 99.9, 5.0),
                (70_100, "BUY", float("inf"), 5.0),
                (70_200, "SELL", 99.9, float("nan")),
            ]

            class _FakeCursor:
                def __init__(self, res: object) -> None:
                    self._res = res

                def fetchone(self) -> object:
                    return self._res

                def fetchall(self) -> object:
                    return self._res

            class _FakeConn:
                def execute(self, sql: str, params: object = None) -> _FakeCursor:
                    captured_sqls.append(sql)
                    if "COALESCE(MAX(available_at_ms - prev_ts), 0)" in sql:
                        return _FakeCursor((len(bbo_rows), bbo_rows[0][0], bbo_rows[-1][0], 250))
                    if "FROM read_parquet" in sql and "aggressor_side" not in sql:
                        return _FakeCursor(bbo_rows)
                    if "aggressor_side" in sql:
                        return _FakeCursor(bad_trades)
                    return _FakeCursor([])

                def close(self) -> None:
                    return None

            fake_duckdb = types.SimpleNamespace(connect=lambda *_a, **_k: _FakeConn())
            with mock.patch.dict(sys.modules, {"duckdb": fake_duckdb}):
                out = t3.run_duckdb_multivenue_eval(
                    root,
                    split="selection_dev",
                    window_ids=["w19"],
                    domains=("rwa",),
                    venues=("lighter_robinhood",),
                    symbols=("AAPL",),
                    arm_names=("S0_all_hours",),
                    include_bulk_diagnostic=False,
                )
        self.assertEqual(len(out["rows"]), 1)
        self.assertEqual(out["rows"][0]["maker_fills"], 0)
        trade_sqls = [s for s in captured_sqls if "aggressor_side" in s]
        self.assertEqual(len(trade_sqls), 1)
        self.assertIn("upper(aggressor_side) IN ('BUY','B','BID','SELL','S','ASK')", trade_sqls[0])

    def test_prepare_replay_stream_rejects_nonfinite_book_and_ref_quotes(self) -> None:
        events = [
            {"ts": 1000, "kind": "book", "bb": 100.0, "bsz": 5.0, "ba": 100.04, "asz": 5.0},
            {"ts": 1100, "kind": "book", "bb": 100.0, "bsz": float("nan"), "ba": 100.04, "asz": 5.0},
            {"ts": 1200, "kind": "book", "bb": 100.0, "bsz": 5.0, "ba": float("inf"), "asz": 5.0},
            {"ts": 1300, "kind": "book", "bb": float("nan"), "bsz": 5.0, "ba": 100.04, "asz": 5.0},
            {"ts": 1400, "kind": "ref", "venue": "arcus", "bid": 100.0, "ask": float("inf")},
            {"ts": 1500, "kind": "ref", "venue": "arcus", "bid": float("nan"), "ask": 100.04},
            {"ts": 1600, "kind": "ref", "venue": "arcus", "bid": 100.0, "ask": 100.04},
        ]
        stream = t3.prepare_replay_stream(events)
        book_ts = [row[0] for row in stream.tuples if row[1] == 0]
        ref_ts = [row[0] for row in stream.tuples if row[1] == 1]
        self.assertEqual(book_ts, [1000])
        self.assertEqual(ref_ts, [1600])

    def test_queue_preservation_cancels_oversized_non_reduce_only_order_in_blocked_regime(self) -> None:
        boundary_ms = int(datetime(2000, 1, 3, 13, 30, tzinfo=timezone.utc).timestamp() * 1000)
        arm = t3.TurnoverArmConfig(
            name="synthetic_keep_queue_reduce_only",
            ablation_group="silent_control",
            quote_usd=200.0,
            max_pos_usd=400.0,
            max_hold_ms=60_000,
            order_delay_ms=200,
            cancel_delay_ms=200,
            keep_queue_ticks=3,
            queue_ahead_fraction=0.0,
            maker_fee_bps=0.0,
            taker_fee_bps=0.0,
            rebate_bps=0.0,
            allowed_utc_sessions=("us_extended",),
        )
        for first_side in ("long", "short"):
            en_side, en_px, ex_side, ex_px = (
                ("SELL", 99.99, "BUY", 100.05) if first_side == "long" else ("BUY", 100.05, "SELL", 99.99)
            )
            # Keep book price unchanged across the session boundary so keep_queue_ticks=3 would have preserved
            # the oversized $200 non-reduce_only resting order on the opposite side unless reduce_only mismatch cancels it!
            events = [
                {"ts": boundary_ms - 1000, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.04, "asz": 10.0},
                {"ts": boundary_ms - 700, "kind": "trade", "side": en_side, "price": en_px, "size": 0.25},
                {"ts": boundary_ms, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.04, "asz": 10.0},
                {"ts": boundary_ms + 250, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.04, "asz": 10.0},
                {"ts": boundary_ms + 600, "kind": "trade", "side": ex_side, "price": ex_px, "size": 5.0},
                {"ts": boundary_ms + 2000, "kind": "book", "bb": 100.00, "bsz": 10.0, "ba": 100.04, "asz": 10.0},
            ]
            res = t3.simulate_turnover_arm(events, 0.01, arm)
            self.assertTrue(res["terminal_flat"], first_side)
            self.assertEqual(res["maker_fills"], 2, first_side)
            self.assertLess(res["maker_volume_usd"], 60.0, first_side)


if __name__ == "__main__":
    unittest.main()
