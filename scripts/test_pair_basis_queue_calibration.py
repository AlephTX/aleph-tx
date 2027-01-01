"""Synthetic in-memory journals and precomputed frozen predictions only."""

import json
import subprocess
import sys
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_queue_calibration as qc

T0 = 1_700_000_000_000
SPLIT = T0 + 86_400_000
END = SPLIT + 86_400_000
MODULE = Path(__file__).with_name("pair_basis_queue_calibration.py")


def _header():
    return dict(
        event="session_start",
        journal_ns=T0 * 1_000_000,
        session_epoch=1,
        track="track02_pair_basis_portfolio",
        symbol="synthetic_slot",
    )


def _attempt(seq, ms, fill: int | None = 0, *, tif="post_only", purpose="p", ack=True) -> list[dict[str, Any]]:
    cid = f"pb-aaaaaaaaaaaaaaaa0001h{purpose}{seq:010x}"
    ns = ms * 1_000_000
    rows = [
        dict(
            event="intent_pending_create",
            client_id=cid,
            journal_ns=ns,
            price="100.25",
            qty="2",
            side="buy",
            kind=f"reduce_only:{tif}:synthetic_scope:venue:SYNTHETIC",
        )
    ]
    if ack:
        rows.append(
            dict(event="intent_accepted202", client_id=cid, order_id=f"order_{seq}", status="resting", journal_ns=ns)
        )
    if fill is not None:
        rows.append(
            dict(
                event="intent_terminal",
                client_id=cid,
                order_id=f"order_{seq}",
                filled_qty=str(fill),
                status=("rejected", "partial_fill", "filled")[fill],
                journal_ns=ns + (50_000_000 if ack else 0),
            )
        )
    return rows


def _journal() -> list[dict[str, Any]]:
    rows = [_header()]
    for i, (at, fill) in enumerate(((T0, 2), (T0 + 100, 1), (T0 + 200, 0), (SPLIT, 0), (SPLIT + 100, 1)), 1):
        rows += _attempt(i, at, fill)
    rows += _attempt(6, SPLIT + 200, ack=False)
    rows += _attempt(7, SPLIT + 300, 2, tif="ioc", purpose="x", ack=False)
    rows += _attempt(8, SPLIT + 400, 2, tif="ioc", purpose="h", ack=False)
    return rows


def _audit(rows):
    return qc.audit_journals([rows], start_ms=T0, split_ms=SPLIT, end_ms=END, expected_files=1)


def _panel() -> dict[str, Any]:
    rows = []
    for i, (at, fill, pred) in enumerate(
        ((T0, 2, 2), (T0 + 100, 1, 0), (T0 + 200, 0, 0), (SPLIT, 0, 2), (SPLIT + 100, 1, 0), (SPLIT + 200, 0, None)),
        1,
    ):
        rows.append(
            dict(
                ordinal=i,
                route="post_only_exit",
                intent_ms=at,
                terminal_ms=at + 50,
                admission="rejected" if pred is None else "resting",
                qty="2",
                filled_qty=str(fill),
                prediction=None
                if pred is None
                else dict(
                    arrival_ms=at + 5,
                    horizon_ms=at + 45,
                    latest_input_ms=at + 44,
                    filled_qty=str(pred),
                    gap_free=True,
                ),
            )
        )
    return dict(
        schema="pair_basis_queue_calibration_v1",
        origin="synthetic",
        model="risk_averse_v1",
        start_ms=T0,
        split_ms=SPLIT,
        end_ms=END,
        frozen_ms=SPLIT,
        min_resting=2,
        min_days=1,
        proofs=dict.fromkeys(qc._PROOFS, True),
        journal=_audit(_journal()),
        rows=rows,
    )


class CalibrationTests(unittest.TestCase):
    def test_standalone_source_aggregates_all_attempts_without_identifiers(self):
        namespace: dict[str, Any] = {"__name__": "anonymous"}
        exec(compile(MODULE.read_text(), "audit", "exec"), namespace)
        lines = (json.dumps(x).encode() for x in _journal())
        result = namespace["audit_journals"]([lines], start_ms=T0, split_ms=SPLIT, end_ms=END, expected_files=1)
        self.assertEqual(result["errors"], {})
        self.assertFalse(result["live_authorized"] or result["fitted"])
        hold = result["phases"]["holdout"]
        maker = hold["post_only_exit"]
        self.assertEqual((maker["attempts"], maker["resting_ack"], maker["zero"], maker["resting_zero"]), (3, 2, 2, 1))
        self.assertEqual(maker["resting_any_fill_bp_bounds"], [5000, 5000])
        self.assertEqual(hold["ioc_exit"]["terminal_at_intent_clock"], 1)
        self.assertEqual(hold["other_ioc"]["full"], 1)
        for token in ("order_", "pb-", "synthetic_slot", "synthetic_scope", "SYNTHETIC", "100.25", str(T0)):
            self.assertNotIn(token, json.dumps(result))

    def test_frozen_probability_and_brier_count_partial_and_zero(self):
        journal = _journal()
        result = qc.journal_baseline(_audit(journal))
        train = result["phases"]["calibration"]
        self.assertEqual((train["n"], train["full"], train["partial"], train["zero"]), (3, 1, 1, 1))
        validation = result["validation"]
        if validation is None:
            self.fail("missing held-out baseline")
        self.assertAlmostEqual(validation["frozen_probability"], 2 / 3)
        self.assertAlmostEqual(validation["brier"], ((2 / 3) ** 2 + (1 / 3) ** 2) / 2)
        self.assertEqual(validation["prediction_minus_observed_bp"], 1666.6667)
        self.assertEqual(result["phases"]["holdout"]["wilson95"], [0.09453121, 0.90546879])
        self.assertFalse(result["queue_fitted"] or result["live_authorized"])
        journal += _attempt(9, SPLIT + 500, 2)
        changed = qc.journal_baseline(_audit(journal))
        self.assertEqual(changed["phases"]["calibration"], train)
        if changed["validation"] is None:
            self.fail("missing updated held-out baseline")
        self.assertEqual(changed["validation"]["prediction_minus_observed_bp"], 0)

    def test_local_maker_partition_counts_external_needs_without_imputing_fills(self):
        audit = _audit(_journal())
        evidence = audit["maker_evidence"]
        for phase, expected in (("calibration", (3, 0, 3, 2, 2)), ("holdout", (3, 1, 2, 1, 2))):
            counts = evidence[phase]
            self.assertEqual(counts["attempts"], 3)
            self.assertEqual(counts["first_local_blocker"], {})
            self.assertEqual(
                counts["remaining_orders_needing_proof"],
                dict(
                    dispatch_and_terminal=expected[0],
                    native_rejection=expected[1],
                    entry_depth_and_prints=expected[2],
                    private_fills_and_public_matches=expected[3],
                    effective_cancellation=expected[4],
                ),
            )
        self.assertEqual(audit["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(audit["fitted"] or audit["live_authorized"])

    def test_maker_blockers_count_once_without_crossing_split(self):
        rows = _journal()
        for i, reason in enumerate(
            (
                "missing_terminal_order_id",
                "no_admission_interval",
                "uncertain_ack",
                "maker_price_conflict",
                "fill_without_resting_ack",
                "non_ms_journal_clock",
                "unresolved",
            ),
            10,
        ):
            attempt = _attempt(i, T0 + 100 * i, 2, ack=reason != "fill_without_resting_ack")
            if reason == "missing_terminal_order_id":
                attempt[-1]["order_id"] = None
            elif reason == "no_admission_interval":
                attempt[-1]["journal_ns"] = attempt[0]["journal_ns"] + 1_000_000
            elif reason == "uncertain_ack":
                attempt[1]["status"] = "uncertain"
            elif reason == "maker_price_conflict":
                attempt[-1]["avg_price"] = "100.26"
            elif reason == "non_ms_journal_clock":
                attempt[0]["journal_ns"] += 1
                attempt[1]["journal_ns"] += 1
            elif reason == "unresolved":
                attempt[-1]["journal_ns"] = SPLIT * 1_000_000
            rows.extend(attempt)
            counts = _audit(rows)["maker_evidence"]["calibration"]
            self.assertEqual(counts["first_local_blocker"][reason], 1)
            self.assertEqual(counts["remaining_orders_needing_proof"]["dispatch_and_terminal"], 3)
            self.assertEqual(sum(counts["first_local_blocker"].values()) + 3, counts["attempts"])
            self.assertNotIn("100.26", json.dumps(counts))
            self.assertNotIn("pb-", json.dumps(counts))

    def test_repeat_acknowledgements_cannot_promote_a_resting_maker(self):
        for first, second in (("resting", "resting"), ("uncertain", "resting"), ("resting", "uncertain")):
            rows = _journal()
            rows[2]["status"] = first
            rows.insert(3, dict(rows[2], status=second))
            audit = _audit(rows)
            self.assertEqual(audit["errors"], {"repeated_maker_ack": 1})
            counts = audit["maker_evidence"]["calibration"]
            self.assertEqual(counts["first_local_blocker"], {"repeated_ack": 1})
            self.assertEqual(counts["remaining_orders_needing_proof"]["private_fills_and_public_matches"], 1)
            self.assertIsNone(qc.journal_baseline(audit)["validation"])

    def test_local_maker_label_must_match_the_independent_order_id_contract(self):
        for oid in (" synthetic ", " " * 8, "x" * 257):
            rows = _journal()
            rows[2]["order_id"] = rows[3]["order_id"] = oid
            audit = _audit(rows)
            self.assertEqual(audit["maker_evidence"]["calibration"]["first_local_blocker"], {"conflict": 1})
            self.assertIsNone(qc.journal_baseline(audit)["validation"])

    def test_unresolved_recovery_duplicates_and_conflicts_block_validation(self):
        for reason in ("duplicate", "unresolved", "recovery", "invalid_qty", "oid", "tif", "cross_split", "truncated"):
            rows = _journal()
            if reason == "duplicate":
                rows.append(rows[1])
            elif reason == "unresolved":
                rows += _attempt(9, SPLIT + 600, None)
            elif reason == "recovery":
                rows.append(dict(event="recovery_reconciled", journal_ns=(SPLIT + 600) * 1_000_000))
            elif reason == "invalid_qty":
                rows[3]["filled_qty"] = "0"
            elif reason == "oid":
                rows[3]["order_id"] = "other"
            elif reason == "tif":
                rows[1]["kind"] = "reduce_only:ioc:s:VENUE"
            elif reason == "cross_split":
                rows[3]["journal_ns"] = SPLIT * 1_000_000
            data = _audit([*rows, b'{"invalid":"omit_me"'] if reason == "truncated" else rows)
            report = qc.journal_baseline(data)
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE", reason)
            self.assertIsNone(report["validation"])
            self.assertNotIn("omit_me", json.dumps(data))
            if reason == "cross_split":
                self.assertEqual(data["phases"]["calibration"]["post_only_exit"]["resting_unresolved"], 1)

    def test_frozen_forecast_error_excludes_ioc_and_unadmitted_orders(self):
        report = qc.evaluate_frozen(_panel())
        self.assertFalse(report["fitted"] or report["live_authorized"] or report["provenance_verified"])
        test = report["phases"]["holdout"]
        self.assertEqual((test["attempts"], test["evaluated"]), (3, 2))
        score = test["score"]
        if score is None:
            self.fail("missing frozen score")
        self.assertEqual((score["false_positive"], score["false_negative"]), (1, 1))
        self.assertEqual((score["fill_fraction_bias_bp"], score["fill_fraction_mae_bp"]), (2500, 7500))

    def test_lifecycle_conflicts_and_incomplete_roster(self):
        for kind in ("reused_id", "ack_after_terminal_time", "closed", "duplicate_slot", "missing_slot"):
            rows = _journal()
            if kind == "reused_id":
                rows[5]["order_id"] = rows[6]["order_id"] = rows[2]["order_id"]
            elif kind == "ack_after_terminal_time":
                rows[2]["journal_ns"] = rows[3]["journal_ns"] + 1
            elif kind == "closed":
                rows.insert(1, dict(event="clean_shutdown", session_epoch=1, journal_ns=T0 * 1_000_000))
            files = [rows, rows] if kind == "duplicate_slot" else [rows]
            audit = qc.audit_journals(
                files,
                start_ms=T0,
                split_ms=SPLIT,
                end_ms=END,
                expected_files=2 if kind in ("duplicate_slot", "missing_slot") else 1,
            )
            self.assertTrue(audit["errors"], kind)
            self.assertIsNone(qc.journal_baseline(audit)["validation"])
            panel = _panel()
            panel["journal"] = audit
            self.assertIsNone(qc.evaluate_frozen(panel)["phases"]["holdout"]["score"])

    def test_all_zero_and_no_sample_are_distinct(self):
        rows = [_header(), *_attempt(1, T0), *_attempt(2, SPLIT)]
        result = qc.journal_baseline(_audit(rows))
        if result["validation"] is None:
            self.fail("missing baseline for confirmed zero fills")
        self.assertEqual(result["validation"]["frozen_probability"], 0)
        interval = result["phases"]["calibration"]["wilson95"]
        if interval is None:
            self.fail("missing interval for confirmed zero fills")
        self.assertGreater(interval[1], 0.7)
        self.assertIsNone(qc.journal_baseline(_audit(rows[:4]))["validation"])

    def test_missing_evidence_suppresses_all_scores(self):
        for reason in ("missing_zero", "censored", "gap", "missing", "unverified", "too_small", "lookahead"):
            data = _panel()
            row = data["rows"][2]
            if reason == "missing_zero":
                data["rows"].pop(2)
                for i, item in enumerate(data["rows"], 1):
                    item["ordinal"] = i
            elif reason == "censored":
                row["terminal_ms"] = SPLIT
            elif reason == "gap":
                row["prediction"]["gap_free"] = False
            elif reason == "missing":
                row["prediction"] = None
            elif reason == "unverified":
                data["proofs"]["exchange_clock_alignment"] = False
            elif reason == "too_small":
                data["min_resting"] = 3
            else:
                row["prediction"]["latest_input_ms"] = SPLIT
            report = qc.evaluate_frozen(data)
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE", reason)
            self.assertTrue(all(not p["score"] for p in report["phases"].values()))

    def test_cli_rejects_bad_clocks_and_route_without_echoing_inputs(self):
        cmd = [sys.executable, "-B", "-S", str(MODULE)]
        data = _panel()
        result = subprocess.run(cmd, input=json.dumps(data), capture_output=True, text=True, check=True)
        self.assertEqual(json.loads(result.stdout), qc.evaluate_frozen(data))
        for kind in ("route", "dupe", "after_split"):
            data = _panel()
            if kind == "route":
                data["rows"][0]["route"] = "omit_me"
            elif kind == "dupe":
                data["rows"][1]["ordinal"] = 1
            else:
                data["frozen_ms"] += 1
            bad = subprocess.run(cmd, input=json.dumps(data), capture_output=True, text=True)
            self.assertEqual(
                (bad.returncode, json.loads(bad.stdout), bad.stderr), (2, {"status": "invalid_evidence"}, "")
            )

    def test_mid_session_window_ignores_responses_for_pre_window_intents(self):
        # Intent 99 was submitted 50ms BEFORE start_ms and completed 20ms AFTER start_ms.
        pre = _attempt(99, T0 - 50, 2)
        pre[1]["journal_ns"] = (T0 + 10) * 1_000_000
        pre[2]["journal_ns"] = (T0 + 20) * 1_000_000
        rows = [_header(), *pre, *_attempt(1, T0 + 100, 2), *_attempt(2, SPLIT + 100, 0)]
        audit = qc.audit_journals([rows], start_ms=T0, split_ms=SPLIT, end_ms=END, expected_files=1)
        self.assertEqual(audit["errors"], {}, audit)
        self.assertEqual(audit["phases"]["calibration"]["post_only_exit"]["attempts"], 1)
        # Truly unmatched response (never seen before start_ms) still triggers unmatched_response.
        orphan_rows = [_header(), pre[2], *_attempt(1, T0 + 100, 2)]
        orphan_audit = qc.audit_journals([orphan_rows], start_ms=T0, split_ms=SPLIT, end_ms=END, expected_files=1)
        self.assertEqual(orphan_audit["errors"]["unmatched_response"], 1)


if __name__ == "__main__":
    unittest.main()
