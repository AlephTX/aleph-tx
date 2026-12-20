#!/usr/bin/env python3
"""Unit tests for scripts/dead_hypothesis_gate.py."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dead_hypothesis_gate import (
    ALLOWED_STATUSES,
    BLOCKED_STATUSES,
    CANONICAL_KILLED_FAMILIES,
    DeadHypothesisError,
    assert_hypothesis_allowed,
    build_family_registry,
    load_inventory_records,
    query_research_memory,
)


class DeadHypothesisGateTests(unittest.TestCase):
    def test_related_failures_do_not_change_family_gate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inv = root / ".agent-state" / "research" / "methodology_inventory.ndjson"
            inv.parent.mkdir(parents=True)
            signature = {
                "track": "02", "venues": ["arcus", "trade_xyz"], "session_regime": "US_RTH",
                "execution_mode": "ALO", "cost_model": "actual_fees", "evidence_version": "v2",
            }
            failures = [
                {"family": "first", "status": "KILLED", **signature, "failure_mechanism": "adverse_selection"},
                {"payload": {"strategy_family": "renamed", "verdict": "falsified",
                             "failure_tags": ["adverse-selection", "queue_drag"],
                             "structural_signature": signature, "evidence_sha256": "f" * 64}},
                {"family": "renamed", "reopen_reason": "new data", "status": "REOPENED"},
                {"family": "incomplete", "status": "INCOMPLETE_EVIDENCE", **signature,
                 "failure_mechanism": "adverse_selection"},
                {"family": "legacy", "kill_reason": "hypothesis was rejected"},
                {"family": "runner", "status": "DEAD", "track": "02_hedge_arbitrage",
                 "kill_reason": "killed=attack_1_loso,attack_4_cost_sweep; first_ce=fee_drag"},
            ]
            before = "\n".join(json.dumps(r) for r in failures)
            inv.write_text(before)
            result = query_research_memory(root, track="02", venues=["trade_xyz", "Arcus"], regime="us-rth",
                                           execution_mode="alo", cost_model="actual_fees", evidence_version="v2",
                                           failure_tags=["adverse_selection"])
            self.assertEqual([r["family"] for r in result["matches"]], ["renamed", "first"])
            self.assertEqual(result["matches"][0]["current_status"], "REOPENED")
            self.assertEqual(result["matches"][0]["evidence_sha256"], "f" * 64)
            self.assertEqual(result["matches"][1]["line_no"], 1)
            limited = query_research_memory(root, failure_tags=["adverse_selection"], limit=1)
            self.assertEqual(limited["match_count"], 2)
            self.assertTrue(limited["truncated"])
            self.assertEqual(len(limited["matches"]), 1)
            legacy = query_research_memory(root, keywords=["legacy"])["matches"][0]
            self.assertIsNone(legacy["signature"]["regime"])
            self.assertIn("failure_tags", legacy["unknown_fields"])
            self.assertIsNone(legacy["evidence_sha256"])
            runner = query_research_memory(root, track="track02", failure_tags=["attack_1_loso", "fee_drag"])
            self.assertEqual([r["family"] for r in runner["matches"]], ["runner"])
            self.assertEqual(query_research_memory(root, keywords=["legacy"], regime="us_rth")["match_count"], 0)
            self.assertTrue(assert_hypothesis_allowed("renamed", inventory_path=inv)["allowed"])
            self.assertTrue(assert_hypothesis_allowed("another", inventory_path=inv)["allowed"])
            with self.assertRaises(DeadHypothesisError):
                assert_hypothesis_allowed("first", inventory_path=inv)
            self.assertEqual(inv.read_text(), before)

    def test_missing_inventory_and_unsafe_selectors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            result = query_research_memory(root, keywords=["simultaneous"])
            self.assertFalse(result["inventory_available"])
            self.assertEqual(result["matches"][0]["source"], "builtin")
            self.assertFalse(list(root.iterdir()))
            for limit in (False, 51):
                with self.subTest(limit=limit), self.assertRaises(ValueError):
                    query_research_memory(root, limit=limit)
            with self.assertRaises(ValueError):
                query_research_memory(root, track=" ")
            with self.assertRaises(ValueError):
                query_research_memory(root, venues=[""])
            with self.assertRaises(ValueError):
                query_research_memory(root, keywords=["ab"] * 17)
            with self.assertRaises(ValueError):
                query_research_memory(root, regime="X" * 97)
            (root / ".agent-state").symlink_to(root / "synthetic", target_is_directory=True)
            with self.assertRaisesRegex(ValueError, "Inventory links"):
                query_research_memory(root, track="02")

    def test_blocked_family_needs_explicit_reopen_even_after_a_new_run(self) -> None:
        outcomes = {"INCOMPLETE_EVIDENCE", "REJECTED_INCOMPLETE_COVERAGE", "REJECTED_EXECUTION_CAPACITY"}
        with tempfile.TemporaryDirectory() as tmp:
            inv = Path(tmp) / "inventory"
            cases: list[tuple[str, str]] = [("B0_simultaneous_taker", "")]
            cases.extend(("demo", status) for status in sorted(BLOCKED_STATUSES))
            for family, previous in cases:
                history = json.dumps({"family": family, "verdict": previous, "reason": "original"}) + "\n"
                if not previous:
                    history = ""
                for status in sorted(ALLOWED_STATUSES | outcomes | {"UNKNOWN"}):
                    with self.subTest(family=family, previous=previous, status=status):
                        rec = dict(strategy_family=family, status=status, reopen_reason="  ", kill_reason="new")
                        inv.write_text(history + (json.dumps({"payload": rec}) + "\n") * 2)
                        with self.assertRaises(DeadHypothesisError):
                            assert_hypothesis_allowed(family, inventory_path=inv)
                        if previous:
                            self.assertEqual(build_family_registry(inv)["demo"]["kill_reason"], "original")
                record = dict(strategy_family=family, status="CANDIDATE", reopen_reason="Revised model")
                inv.write_text(history + json.dumps(record))
                self.assertTrue(assert_hypothesis_allowed(family, inventory_path=inv)["allowed"])

            for status in outcomes:
                inv.write_text(json.dumps(dict(strategy_family="demo", status=status)))
                self.assertTrue(assert_hypothesis_allowed("demo", inventory_path=inv)["allowed"])

    def test_builtin_canonical_killed_families_fail_closed(self) -> None:
        expected = {
            "B0_simultaneous_taker",
            "t50_iso0",
            "paired_breakeven_exit",
            "four_coin_cross_sectional",
            "track01_lead_lag_defense_exp_c",
            "track01_lead_lag_eth_sol_ioc330_w45_w48_zero_incentive",
            "track02_arcus_x_lighter",
            "track03_g4_high_freq_250rpm",
            "unconditional_vvv_static_hedge",
        }
        self.assertEqual(len(CANONICAL_KILLED_FAMILIES), 9)
        missing = Path("/tmp/definitely_missing_methodology_inventory_99999.ndjson")
        for fam in expected:
            with self.subTest(family=fam):
                with self.assertRaises(DeadHypothesisError):
                    assert_hypothesis_allowed(fam, inventory_path=missing)
                with self.assertRaises(DeadHypothesisError):
                    assert_hypothesis_allowed(fam, reopen_reason="   ", inventory_path=missing)
                res = assert_hypothesis_allowed(
                    fam,
                    reopen_reason="New structural maker queue model on v6 feed",
                    inventory_path=missing,
                )
                self.assertTrue(res["allowed"])
                self.assertTrue(res["reopened"])

    def test_missing_inventory_graceful_and_novel_family_allowed(self) -> None:
        missing = Path("/tmp/nonexistent_inventory_for_gate_test.ndjson")
        self.assertEqual(load_inventory_records(missing), [])
        res = assert_hypothesis_allowed("track02_fresh_causal_basis_v7", inventory_path=missing)
        self.assertTrue(res["allowed"])
        self.assertEqual(res["status"], "UNREGISTERED")
        self.assertFalse(res["reopened"])

    def test_parses_legacy_18_key_and_newer_4_key_envelopes(self) -> None:
        legacy_18 = {
            "schema_version": 1,
            "record_id": "rec-001",
            "recorded_at_utc": "2026-11-17T08:00:00Z",
            "track": "02_hedge_arbitrage",
            "source_id": "vertox-review",
            "family": "legacy_static_spread_scalper",
            "verdict": "KILLED",
            "reason": "Failed W19 continuous 10h net cash after taker fees",
            "manifest_sha256": "abc123",
            "window_ids": ["w19"],
            "market": "NVDA",
            "venue": "lighter",
            "author": "researcher",
            "tags": ["legacy"],
            "metrics": {"net_usd": -12.4},
            "notes": "legacy envelope",
            "reopen_reason": "",
            "extra_legacy_flag": True,
        }
        self.assertEqual(len(legacy_18), 18)

        compact_4 = {
            "strategy_family": "compact_toxic_taker_v2",
            "status": "DEAD",
            "kill_reason": "Breaker attack D collapsed at +0.25 bps",
            "evidence_sha256": "def456",
        }
        self.assertEqual(len(compact_4), 4)

        active_4 = {
            "strategy_family": "candidate_clean_basis_v3",
            "status": "CANDIDATE",
            "kill_reason": "",
            "evidence_sha256": "999aaa",
        }
        literature_only = {
            "schema_version": 1,
            "source_id": "rwa-audit",
            "sha256": "fedcba",
        }

        with tempfile.TemporaryDirectory() as tmp:
            inv = Path(tmp) / "methodology_inventory.ndjson"
            inv.write_text(
                "\n".join(
                    [
                        json.dumps(literature_only),
                        json.dumps(legacy_18),
                        "not-valid-json-line",
                        json.dumps(compact_4),
                        json.dumps(active_4),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            reg = build_family_registry(inv)
            self.assertIn("legacy_static_spread_scalper", reg)
            self.assertIn("compact_toxic_taker_v2", reg)
            self.assertIn("candidate_clean_basis_v3", reg)

            with self.assertRaises(DeadHypothesisError):
                assert_hypothesis_allowed("legacy_static_spread_scalper", inventory_path=inv)
            with self.assertRaises(DeadHypothesisError):
                assert_hypothesis_allowed("compact_toxic_taker_v2", inventory_path=inv)

            reopened = assert_hypothesis_allowed(
                "compact_toxic_taker_v2",
                reopen_reason="Switched from taker to post-only maker quote",
                inventory_path=inv,
            )
            self.assertTrue(reopened["allowed"])
            self.assertTrue(reopened["reopened"])
            self.assertEqual(reopened["evidence_sha256"], "def456")

            cand = assert_hypothesis_allowed("candidate_clean_basis_v3", inventory_path=inv)
            self.assertTrue(cand["allowed"])
            self.assertEqual(cand["status"], "CANDIDATE")

    def test_append_only_status_transition_and_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            inv = Path(tmp) / "methodology_inventory.ndjson"
            inv.write_text(
                "\n".join(
                    [
                        json.dumps(
                            {
                                "strategy_family": "dynamic_hyp_x",
                                "status": "CANDIDATE",
                                "kill_reason": "",
                                "evidence_sha256": "111",
                            }
                        ),
                        json.dumps(
                            {
                                "strategy_family": "dynamic_hyp_x",
                                "status": "FROZEN",
                                "kill_reason": "PBO=0.72 > 0.50",
                                "evidence_sha256": "222",
                            }
                        ),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            script = Path(__file__).resolve().parent / "dead_hypothesis_gate.py"
            blocked = subprocess.run(
                [sys.executable, str(script), "--family", "dynamic_hyp_x", "--inventory", str(inv)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(blocked.returncode, 0)
            self.assertIn("PBO=0.72", blocked.stderr)

            allowed = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--family",
                    "dynamic_hyp_x",
                    "--reopen-reason",
                    "Purged CV with HAC correction applied",
                    "--inventory",
                    str(inv),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(allowed.returncode, 0)
            payload = json.loads(allowed.stdout)
            self.assertTrue(payload["allowed"])
            self.assertTrue(payload["reopened"])

    def test_benign_notes_without_status_not_falsely_killed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            inv = Path(tmp) / "methodology_inventory.ndjson"
            inv.write_text(
                "\n".join(
                    [
                        json.dumps(
                            {
                                "family": "benign_note_only",
                                "notes": "passed W39 regression cleanly",
                                "summary": "diagnostic note only",
                            }
                        ),
                        json.dumps(
                            {
                                "family": "explicit_kill_only",
                                "kill_reason": "collapsed at +0.25bps cost stress",
                            }
                        ),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            script = Path(__file__).resolve().parent / "dead_hypothesis_gate.py"
            benign = subprocess.run(
                [sys.executable, str(script), "--family", "benign_note_only", "--inventory", str(inv)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(benign.returncode, 0, benign.stderr)
            self.assertTrue(json.loads(benign.stdout)["allowed"])

            killed = subprocess.run(
                [sys.executable, str(script), "--family", "explicit_kill_only", "--inventory", str(inv)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(killed.returncode, 0)
            self.assertIn("collapsed at +0.25bps", killed.stderr)

    def test_prior_dead_cannot_silently_flip_to_candidate_without_reopen(self) -> None:
        from dead_hypothesis_gate import build_family_registry

        with tempfile.TemporaryDirectory() as tmp:
            inv = Path(tmp) / "inv.ndjson"
            inv.write_text(
                "\n".join([
                    json.dumps({"strategy_family": "zombie_fam", "status": "DEAD", "kill_reason": "negative_oos"}),
                    json.dumps({"strategy_family": "zombie_fam", "status": "CANDIDATE", "reopen_reason": ""}),
                ]) + "\n",
                encoding="utf-8",
            )
            reg = build_family_registry(inv)
            self.assertEqual(reg["zombie_fam"]["status"], "DEAD")
            self.assertEqual(reg["zombie_fam"]["kill_reason"], "negative_oos")

    def test_query_research_memory_blocks_sealed_inputs_and_records(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inv = root / ".agent-state" / "research" / "methodology_inventory.ndjson"
            inv.parent.mkdir(parents=True)
            rows = [
                {"family": "safe_case", "status": "DEAD", "track": "02", "primary_venue": "arcus"},
                {"family": "safe_case", "status": "PASSED", "reopen_reason": "w41 eval",
                 "split_role": "sealed_holdout"},
                {"family": "leak_w41_case", "status": "DEAD", "track": "02", "primary_venue": "arcus"},
                {"family": "sealed_vault_case", "status": "DEAD", "track": "02", "primary_venue": "arcus"},
                {"family": "hidden_note_case", "status": "DEAD", "track": "02", "primary_venue": "arcus",
                 "kill_reason": "touched w042 holdout"},
            ]
            inv.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            for bad_kw in ("w41", "w042", "W43", "sealed_holdout", "vault"):
                with self.subTest(bad_kw=bad_kw), self.assertRaisesRegex(ValueError, "Sealed holdout"):
                    query_research_memory(root, keywords=[bad_kw])
            for bad_track in ("track02_w41", "01_sealed", "02_w042", "track03_vault"):
                with self.subTest(bad_track=bad_track), self.assertRaisesRegex(ValueError, "Sealed holdout"):
                    query_research_memory(root, track=bad_track)
            res = query_research_memory(root, track="02", venues=["arcus"])
            self.assertEqual(res["match_count"], 1)
            self.assertEqual([m["family"] for m in res["matches"]], ["safe_case"])
            self.assertEqual(res["matches"][0]["current_status"], "DEAD")
            builtin = query_research_memory(root, track="02", venues=["lighter", "arcus"])
            self.assertIn("track02_arcus_x_lighter", [m["family"] for m in builtin["matches"]])


if __name__ == "__main__":
    unittest.main()
