#!/usr/bin/env python3
"""Targeted regression tests for aleph_sealed_eval_gateway bounds and Track 1 extraction."""

from __future__ import annotations

import hashlib
import json
import os
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from aleph_sealed_eval_gateway import (  # noqa: E402
    _aggregate_shadow_windows,
    _count_methodology_trials,
    _extract_shadow_window_metrics,
    _resolve_methodology_trial_budget,
    _verify_cross_venue_manifest,
    _verify_manifest_evaluator_sha256,
)
from quant_trial_ledger import (  # noqa: E402
    fingerprint as trial_record_fingerprint,
)
from quant_trial_ledger import (  # noqa: E402
    trial_attempt,
)


class SealedEvalGatewayTests(unittest.TestCase):
    def test_track1_pending_entry_and_unverified_drain_block_zero_close_cost_assumption(self) -> None:
        raw_rep = {
            "realized_pnl_usd": 1.0,
            "unrealized_pnl_usd": 0.0,
            "traded_notional_usd": 20_000.0,
            "open_notional_usd": 0.0,
            "pending_entry_notional_usd": 125.0,
            "terminal_drain_verified": False,
            "total_fees_usd": 0.5,
            "arms": [
                {
                    "symbol": "ETH",
                    "realized_pnl_usd": 1.0,
                    "unrealized_pnl_usd": 0.0,
                    "traded_notional_usd": 20_000.0,
                    "open_notional_usd": 0.0,
                    "pending_entry_notional_usd": 125.0,
                    "total_fees_usd": 0.5,
                    "trades": 1,
                }
            ],
        }
        wm = _extract_shadow_window_metrics(raw_rep, track="1")
        self.assertEqual(wm["residual_notional_usd"], 125.0)
        self.assertIsNone(wm["executable_close_cost_usd"])
        self.assertFalse(wm["terminal_drain_verified"])

    def test_mixed_known_and_unknown_close_costs_kill_when_upper_bound_negative_or_mark_not_evaluated(self) -> None:
        def _win(sym: str, real: float, residual: float, close_cost: float | None) -> dict[str, object]:
            arm = {
                "symbol": sym,
                "realized_pnl_usd": real,
                "unrealized_pnl_usd": 0.0,
                "maker_volume_usd": 10_000.0,
                "taker_volume_usd": 10_000.0,
                "terminal_residual_notional_usd": residual,
                "fees_usd": 0.2,
                "fills": 4,
            }
            rep: dict[str, object] = {
                "realized_pnl_usd": real,
                "unrealized_pnl_usd": 0.0,
                "maker_volume_usd": 10_000.0,
                "taker_volume_usd": 10_000.0,
                "terminal_residual_notional_usd": residual,
                "fees_usd": 0.2,
                "fills": 4,
                "arms": [arm],
            }
            if close_cost is not None:
                rep["executable_close_cost_usd"] = close_cost
            return rep

        # Case 1: Known close cost = 10 on +3,+3 => upper bound = 6 - 10 = -4 < 0 -> BREAKER_KILLED!
        agg_killed = _aggregate_shadow_windows(
            [
                ("W01", _win("META", 3.0, 100.0, 10.0)),
                ("W02", _win("MSFT", 3.0, 2000.0, None)),
            ],
            initial_capital_usd=400.0,
            m_cum=100,
            track="3",
        )
        self.assertEqual(agg_killed["unknown_close_cost_windows"], 1)
        self.assertIsNone(agg_killed["total_liquidatable_equity_usd"])
        self.assertEqual(agg_killed["liquidatable_equity_upper_bound_usd"], -4.0)
        self.assertEqual(agg_killed["breaker"]["attacks"]["attack_4_cost_sweep"]["status"], "BREAKER_KILLED")
        self.assertEqual(agg_killed["breaker"]["verdict"], "BREAKER_KILLED")

        # Case 2: Known close cost = 1 on +30,+30 (upper bound = +59 > threshold),
        # but one window has unknown close cost -> NOT_EVALUATED!
        agg_unknown = _aggregate_shadow_windows(
            [
                ("W01", _win("META", 30.0, 100.0, 1.0)),
                ("W02", _win("MSFT", 30.0, 200.0, None)),
            ],
            initial_capital_usd=400.0,
            m_cum=100,
            track="3",
        )
        self.assertEqual(agg_unknown["breaker"]["attacks"]["attack_4_cost_sweep"]["status"], "NOT_EVALUATED")
        self.assertNotEqual(agg_unknown["breaker"]["verdict"], "SURVIVED")

    def test_verify_manifest_evaluator_sha256_required_in_production_mode(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_bin = root / "cross_venue"
            fake_bin.write_bytes(b"binary-bytes")
            good_sha = hashlib.sha256(b"binary-bytes").hexdigest()
            manifest_path = root / "m.json"
            with self.assertRaisesRegex(ValueError, "evaluator_sha256"):
                _verify_manifest_evaluator_sha256(
                    {"track": "2"}, manifest_path, fake_bin, require_evaluator_sha256=True
                )
            with self.assertRaisesRegex(ValueError, "mismatch"):
                _verify_manifest_evaluator_sha256(
                    {"evaluator_sha256": "0" * 64},
                    manifest_path,
                    fake_bin,
                    require_evaluator_sha256=True,
                )
            _verify_manifest_evaluator_sha256(
                {"evaluator_sha256": good_sha},
                manifest_path,
                fake_bin,
                require_evaluator_sha256=True,
            )

    def test_track02_gateway_rejects_portfolio_zero_without_child_funding_audit(self) -> None:
        raw = {
            "portfolio_unverified_settlement_slots": 0,
            "portfolio_realized_funding_net_usd": 0.0,
            "symbols": [{"report": {"traded_notional_usd": 10.0, "terminal_inv_primary": 0.0}}],
        }
        aggregate = _aggregate_shadow_windows([("W01", raw)], initial_capital_usd=400.0, m_cum=100, track="2")
        self.assertFalse(aggregate["funding_evidence_complete"])
        self.assertEqual(aggregate["breaker"]["attacks"]["attack_3_worst_window"]["status"], "NOT_EVALUATED")

    def test_track02_unverified_slots_and_negative_funding_degrade_and_kill_gateway(self) -> None:
        def _t2_win(sym: str, realized: float, funding: float, unverified: int) -> dict[str, Any]:
            return {
                "track": "02_hedge_arbitrage",
                "realized_pnl_usd": realized,
                "unrealized_pnl_usd": 0.0,
                "max_drawdown_usd": 1.0,
                "total_fees_usd": 0.0,
                "maker_volume_usd": 50_000.0,
                "taker_volume_usd": 50_000.0,
                "terminal_residual_notional_usd": 0.0,
                "terminal_drain_verified": True,
                "funding_attribution": {
                    "realized_funding_net_usd": funding,
                    "unverified_settlement_slots": unverified,
                },
                "pairs": [
                    {
                        "symbol": sym,
                        "realized_pnl_usd": realized,
                        "unrealized_pnl_usd": 0.0,
                        "maker_volume_usd": 50_000.0,
                        "taker_volume_usd": 50_000.0,
                        "terminal_residual_notional_usd": 0.0,
                    }
                ],
            }

        agg_unverified = _aggregate_shadow_windows(
            [
                ("W01", _t2_win("AAPL", 10.0, 0.0, 2)),
                ("W02", _t2_win("META", 10.0, 0.0, 0)),
            ],
            initial_capital_usd=400.0,
            m_cum=100,
            track="2",
        )
        self.assertEqual(agg_unverified["unverified_settlement_slots"], 2)
        self.assertFalse(agg_unverified["funding_evidence_complete"])
        self.assertEqual(
            agg_unverified["breaker"]["attacks"]["attack_3_worst_window"]["status"],
            "NOT_EVALUATED",
        )
        self.assertEqual(agg_unverified["breaker"]["verdict"], "INCOMPLETE_DIAGNOSTIC")

        # Ex-funding net is +6.0 on $200k (+0.30 bps > 0.25), but -4.0 funding drags net to +2.0 (+0.10 bps < 0.25).
        agg_funding_drag = _aggregate_shadow_windows(
            [
                ("W01", _t2_win("AAPL", 3.0, -2.0, 0)),
                ("W02", _t2_win("META", 3.0, -2.0, 0)),
            ],
            initial_capital_usd=400.0,
            m_cum=100,
            track="2",
        )
        self.assertEqual(
            agg_funding_drag["breaker"]["attacks"]["attack_4_cost_sweep"]["status"],
            "BREAKER_KILLED",
        )
        self.assertEqual(agg_funding_drag["breaker"]["verdict"], "BREAKER_KILLED")

    def test_verify_cross_venue_manifest_recursive_nested_walkforward_dag_tamper_and_cycle(
        self,
    ) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            cfg_root = root / "configs"
            tape_root = root / "tapes"
            sub_dir = cfg_root / "w34"
            sub_dir.mkdir(parents=True)
            tape_root.mkdir(parents=True)

            tape_file = tape_root / "mu.ndjson"
            tape_file.write_text('{"now_ms": 1000}\n', encoding="utf-8")
            tape_sha = hashlib.sha256(tape_file.read_bytes()).hexdigest()

            cfg_file = sub_dir / "mu_cfg.json"
            cfg_file.write_text('{"entry_bp": 5.0}\n', encoding="utf-8")
            os.chmod(cfg_file, 0o600)
            cfg_sha = hashlib.sha256(cfg_file.read_bytes()).hexdigest()

            # Child manifest uses relative config_path ("mu_cfg.json") resolved vs child's parent.
            child_manifest = sub_dir / "manifest.json"
            child_obj = {
                "entries": [
                    {
                        "symbol": "MU",
                        "venue_pair": "entropy_lighter",
                        "config_path": "mu_cfg.json",
                        "config_sha256": cfg_sha,
                        "tape_path": str(tape_file),
                        "tape_sha256": tape_sha,
                    }
                ]
            }
            child_manifest.write_text(json.dumps(child_obj), encoding="utf-8")
            os.chmod(child_manifest, 0o600)
            child_sha = hashlib.sha256(child_manifest.read_bytes()).hexdigest()

            # Top-level WalkForwardStressSpec referencing the SAME child manifest twice (valid
            # PriorWindow DAG reuse across W34 manifest & W35 calibration_manifest).
            spec_path = cfg_root / "stress_spec.json"
            spec_obj: dict[str, Any] = {
                "walkforward": {
                    "calibration_mode": "prior_window",
                    "windows": [
                        {
                            "window_label": "W34",
                            "manifest_path": "w34/manifest.json",
                            "manifest_sha256": child_sha,
                            "calibration_manifest_path": "w34/manifest.json",
                            "calibration_manifest_sha256": child_sha,
                        }
                    ],
                }
            }
            spec_path.write_text(json.dumps(spec_obj), encoding="utf-8")
            os.chmod(spec_path, 0o600)

            # (1) Valid nested stress spec passes with require_hashes=True & reject_writable_roots
            # and returns deterministic provenance counts + bundle SHA-256.
            prov = _verify_cross_venue_manifest(
                spec_obj,
                spec_path,
                prereg_root=cfg_root,
                config_roots=(cfg_root,),
                tape_roots=(tape_root,),
                reject_writable_roots=(cfg_root,),
                require_hashes=True,
            )
            self.assertEqual(prov["verified_manifests"], 2)
            self.assertEqual(prov["verified_configs"], 1)
            self.assertEqual(prov["verified_tapes"], 1)
            self.assertEqual(len(prov["inputs_bundle_sha256"]), 64)

            # Empty tape-free shell manifest MUST fail closed in production mode (require_hashes=True).
            with self.assertRaisesRegex(ValueError, "verified 0 tape inputs"):
                _verify_cross_venue_manifest(
                    {"min_m_cum_trials": 100},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=True,
                )

            # (2) Tampering a nested leaf tape (2 levels deep!) MUST fail closed!
            tape_file.write_text('{"now_ms": 9999}\n', encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "tape_sha256 mismatch"):
                _verify_cross_venue_manifest(
                    spec_obj,
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=True,
                )
            tape_file.write_text('{"now_ms": 1000}\n', encoding="utf-8")

            # (3) Nested leaf tape escaping tape_roots MUST fail closed!
            escaped_tape = root / "outside.ndjson"
            escaped_tape.write_text('{"now_ms": 1000}\n', encoding="utf-8")
            esc_sha = hashlib.sha256(escaped_tape.read_bytes()).hexdigest()
            esc_manifest = sub_dir / "esc_manifest.json"
            esc_manifest.write_text(
                json.dumps(
                    {
                        "entries": [
                            {
                                "config_path": "mu_cfg.json",
                                "config_sha256": cfg_sha,
                                "tape_path": str(escaped_tape),
                                "tape_sha256": esc_sha,
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            os.chmod(esc_manifest, 0o600)
            esc_m_sha = hashlib.sha256(esc_manifest.read_bytes()).hexdigest()
            with self.assertRaisesRegex(ValueError, "escapes allowed roots"):
                _verify_cross_venue_manifest(
                    {
                        "windows": [
                            {
                                "manifest_path": "w34/esc_manifest.json",
                                "manifest_sha256": esc_m_sha,
                            }
                        ]
                    },
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=True,
                )

            # (4) Cyclic nested manifests (a.json -> b.json -> a.json) MUST fail closed!
            cyc_a = sub_dir / "cyc_a.json"
            cyc_b = sub_dir / "cyc_b.json"
            cyc_a.write_text(json.dumps({"manifest_path": "cyc_b.json"}), encoding="utf-8")
            cyc_b.write_text(json.dumps({"manifest_path": "cyc_a.json"}), encoding="utf-8")
            os.chmod(cyc_a, 0o600)
            os.chmod(cyc_b, 0o600)
            with self.assertRaisesRegex(ValueError, "cyclic nested"):
                _verify_cross_venue_manifest(
                    {"manifest_path": "w34/cyc_a.json"},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=False,
                )

            # (5) Nested manifest placed inside tape_roots instead of config_roots MUST fail closed!
            rogue_manifest = tape_root / "rogue_manifest.json"
            rogue_manifest.write_text("{}", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "escapes allowed roots"):
                _verify_cross_venue_manifest(
                    {"manifest_path": str(rogue_manifest)},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=False,
                )

            # (6) Group/world-writable nested config MUST fail closed!
            os.chmod(cfg_file, 0o666)
            try:
                with self.assertRaisesRegex(PermissionError, "group/world-writable"):
                    _verify_cross_venue_manifest(
                        spec_obj,
                        spec_path,
                        prereg_root=cfg_root,
                        config_roots=(cfg_root,),
                        tape_roots=(tape_root,),
                        reject_writable_roots=(cfg_root,),
                        require_hashes=True,
                    )
            finally:
                os.chmod(cfg_file, 0o600)

            # (7) Nested manifest key containing "tape"/"data" MUST still enforce config_roots
            # and reject_writable_roots (no classification-precedence bypass!).
            with self.assertRaisesRegex(ValueError, "escapes allowed roots"):
                _verify_cross_venue_manifest(
                    {"tape_manifest_path": str(rogue_manifest)},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=False,
                )
            writable_spec = sub_dir / "writable_spec.json"
            writable_spec.write_text("{}", encoding="utf-8")
            os.chmod(writable_spec, 0o666)
            try:
                with self.assertRaisesRegex(PermissionError, "group/world-writable"):
                    _verify_cross_venue_manifest(
                        {"data_spec_path": "w34/writable_spec.json"},
                        spec_path,
                        prereg_root=cfg_root,
                        config_roots=(cfg_root,),
                        tape_roots=(tape_root,),
                        reject_writable_roots=(cfg_root,),
                        require_hashes=False,
                    )
            finally:
                os.chmod(writable_spec, 0o600)

            # (8) Symlinked nested manifest file OR symlinked intermediate directory MUST fail!
            other_dir = cfg_root / "other"
            other_dir.mkdir()
            real_nested = other_dir / "real_manifest.json"
            real_nested.write_text("{}", encoding="utf-8")
            os.chmod(real_nested, 0o600)
            link_nested = sub_dir / "link_manifest.json"
            link_nested.symlink_to(real_nested)
            with self.assertRaisesRegex(ValueError, "symlinked nested"):
                _verify_cross_venue_manifest(
                    {"manifest_path": "w34/link_manifest.json"},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=False,
                )
            link_dir = cfg_root / "link_dir"
            link_dir.symlink_to(other_dir)
            with self.assertRaisesRegex(ValueError, "symlinked directory"):
                _verify_cross_venue_manifest(
                    {"manifest_path": "link_dir/real_manifest.json"},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=False,
                )

            # (9) Non-UTF-8 nested manifest and oversized nested manifest MUST normalize to ValueError!
            bad_utf8 = sub_dir / "bad_utf8_manifest.json"
            bad_utf8.write_bytes(b"\xff\xfe\xfd")
            os.chmod(bad_utf8, 0o600)
            with self.assertRaisesRegex(ValueError, "malformed or unreadable nested"):
                _verify_cross_venue_manifest(
                    {"manifest_path": "w34/bad_utf8_manifest.json"},
                    spec_path,
                    prereg_root=cfg_root,
                    config_roots=(cfg_root,),
                    tape_roots=(tape_root,),
                    reject_writable_roots=(cfg_root,),
                    require_hashes=False,
                )
            import aleph_sealed_eval_gateway as gw

            orig_limit = gw.MAX_CROSS_VENUE_MANIFEST_BYTES
            gw.MAX_CROSS_VENUE_MANIFEST_BYTES = 16
            try:
                with self.assertRaisesRegex(ValueError, "exceeds maximum size"):
                    _verify_cross_venue_manifest(
                        {"manifest_path": "w34/manifest.json"},
                        spec_path,
                        prereg_root=cfg_root,
                        config_roots=(cfg_root,),
                        tape_roots=(tape_root,),
                        reject_writable_roots=(cfg_root,),
                        require_hashes=False,
                    )
            finally:
                gw.MAX_CROSS_VENUE_MANIFEST_BYTES = orig_limit

    def test_trial_budget_honors_legacy_mcum_floor_and_crash_safe_quant_trial_ledger(self) -> None:
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            inv = root / "methodology_inventory.ndjson"

            # (1) Legacy inventory with m_cum_effective floor > line count MUST honor floor!
            inv.write_text(
                json.dumps({"trial": 1, "m_cum_effective": 420.2}) + "\n"
                + json.dumps({"trial": 2}) + "\n",
                encoding="utf-8",
            )
            eff, meta = _resolve_methodology_trial_budget(inv)
            self.assertEqual(eff, 421)
            self.assertEqual(_count_methodology_trials(inv), 421)
            self.assertEqual(meta["source"], "inventory_ndjson")
            self.assertEqual(meta["legacy_rows"] if "legacy_rows" in meta else meta["inventory_rows"], 2)
            self.assertEqual(meta["legacy_floor"], 421)

            # (2) Companion quant_trial_ledger journal: published batch (+15) + crashed RESERVED
            # attempt (+25, never published) + declared_floor (500) MUST all be charged!
            batch_a = hashlib.sha256(b"batch_a").hexdigest()
            sel_a = hashlib.sha256(b"sel_a").hexdigest()
            manifest_sha = hashlib.sha256(b"manifest_a").hexdigest()
            evidence_sha = hashlib.sha256(b"evidence_a").hexdigest()
            with trial_attempt(inv, batch=batch_a, count=15, floor=None, selection=sel_a) as att:
                rec = {
                    "trial": "batch_a",
                    "evidence_sha256": evidence_sha,
                    "trial_accounting": att.accounting,
                }
                rec_sha = trial_record_fingerprint(rec)
                att.append(
                    "DISCLOSURE",
                    manifest_sha256=manifest_sha,
                    record_sha256=rec_sha,
                    evidence_sha256=evidence_sha,
                )
                with inv.open("a", encoding="utf-8") as fh:
                    fh.write(json.dumps(rec, sort_keys=True) + "\n")

            # Simulate a crashed attempt (FAILED after RESERVED) that still charges its 25 trials
            # and declared floor = 500!
            batch_b = hashlib.sha256(b"batch_b").hexdigest()
            try:
                with trial_attempt(inv, batch=batch_b, count=25, floor=500, selection=sel_a):
                    raise RuntimeError("simulated worker crash")
            except RuntimeError:
                pass

            # Also simulate an unfinished RESERVED-only crash (direct append without FAILED).
            journal = inv.with_name(inv.name + ".trials.ndjson")
            batch_c = hashlib.sha256(b"batch_c").hexdigest()
            unfinished_row = {
                "attempt_id": "unfinished123",
                "batch_sha256": batch_c,
                "cumulative_trials": 510,
                "declared_floor": None,
                "event": "RESERVED",
                "legacy_floor": 421,
                "legacy_rows": 2,
                "new_trials": 10,
                "selection_sha256": sel_a,
                "source": "recorded_batch",
                "time_utc": "2026-12-31T00:00:00+00:00",
                "trial_count": 10,
            }
            with journal.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(unfinished_row, sort_keys=True) + "\n")

            eff_led, meta_led = _resolve_methodology_trial_budget(inv)
            self.assertEqual(eff_led, 510)
            self.assertEqual(meta_led["source"], "quant_trial_ledger")
            self.assertEqual(meta_led["distinct_batches"], 3)
            self.assertEqual(meta_led["published_attempts"], 1)
            self.assertEqual(meta_led["unfinished_attempts"], 1)

            # (3) Corrupting the journal MUST fail closed (never silently fall back to line count!).
            orig_journal = journal.read_text(encoding="utf-8")
            journal.write_text(orig_journal + "{corrupt-json\n", encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "malformed trial journal"):
                _resolve_methodology_trial_budget(inv)

            # (4) Deleting the journal while inventory still holds trial_accounting rows MUST fail!
            journal.unlink()
            with self.assertRaisesRegex(RuntimeError, "companion trial journal .* is missing"):
                _resolve_methodology_trial_budget(inv)

            # (5) Symlinked journal OR symlinked inventory MUST fail closed!
            real_j = root / "real.trials.ndjson"
            real_j.write_text(orig_journal, encoding="utf-8")
            journal.symlink_to(real_j)
            with self.assertRaisesRegex(ValueError, "refusing symlinked trial journal"):
                _resolve_methodology_trial_budget(inv)
            journal.unlink()

            link_inv = root / "link_inv.ndjson"
            link_inv.symlink_to(inv)
            with self.assertRaisesRegex(ValueError, "refusing symlinked methodology inventory"):
                _resolve_methodology_trial_budget(link_inv)

            # (6) [P1-3] Journal-less inventory MUST fail closed on duplicate-key clobbering,
            # invalid/negative/string m_cum_effective, non-newline truncation, and malformed JSON!
            dup_inv = root / "dup_inv.ndjson"
            dup_inv.write_text('{"m_cum_effective": 5000, "m_cum_effective": 1}\n', encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "duplicate JSON object key"):
                _resolve_methodology_trial_budget(dup_inv)

            str_floor = root / "str_floor.ndjson"
            str_floor.write_text('{"m_cum_effective": "5000"}\n', encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "invalid m_cum_effective"):
                _resolve_methodology_trial_budget(str_floor)

            neg_floor = root / "neg_floor.ndjson"
            neg_floor.write_text('{"m_cum_effective": -5}\n', encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "invalid m_cum_effective"):
                _resolve_methodology_trial_budget(neg_floor)

            trunc_inv = root / "trunc_inv.ndjson"
            trunc_inv.write_text('{"trial": 1}', encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "truncated non-newline-terminated"):
                _resolve_methodology_trial_budget(trunc_inv)

            # (7) [P2-1] Named pipe (FIFO) MUST fail immediately without blocking, and non-hex
            # 64-char DISCLOSURE/RESERVED digests MUST fail closed!
            fifo_inv = root / "pipe_inv.ndjson"
            os.mkfifo(fifo_inv)
            with self.assertRaisesRegex(ValueError, "not a regular file"):
                _resolve_methodology_trial_budget(fifo_inv)

            bad_hex_inv = root / "bad_hex.ndjson"
            bad_hex_inv.write_text("", encoding="utf-8")
            bad_hex_j = bad_hex_inv.with_name(bad_hex_inv.name + ".trials.ndjson")
            bad_hex_j.write_text(
                json.dumps(
                    {
                        "attempt_id": "a1",
                        "batch_sha256": "z" * 64,
                        "cumulative_trials": 5,
                        "declared_floor": None,
                        "event": "RESERVED",
                        "legacy_floor": 0,
                        "legacy_rows": 0,
                        "new_trials": 5,
                        "trial_count": 5,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(RuntimeError, "invalid batch_sha256 digest"):
                _resolve_methodology_trial_budget(bad_hex_inv)

            bad_disc_j = bad_hex_inv.with_name(bad_hex_inv.name + ".trials.ndjson")
            bad_disc_j.write_text(
                json.dumps(
                    {
                        "attempt_id": "a1",
                        "batch_sha256": "a" * 64,
                        "cumulative_trials": 5,
                        "declared_floor": None,
                        "event": "RESERVED",
                        "legacy_floor": 0,
                        "legacy_rows": 0,
                        "new_trials": 5,
                        "trial_count": 5,
                    }
                )
                + "\n"
                + json.dumps(
                    {
                        "attempt_id": "a1",
                        "event": "DISCLOSURE",
                        "manifest_sha256": "Z" * 64,
                        "record_sha256": "b" * 64,
                        "evidence_sha256": "c" * 64,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(RuntimeError, "DISCLOSURE missing 64-char hex"):
                _resolve_methodology_trial_budget(bad_hex_inv)


if __name__ == "__main__":
    unittest.main()
