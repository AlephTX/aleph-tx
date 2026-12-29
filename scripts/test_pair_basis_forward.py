"""Synthetic paired and continuous replay evidence with deliberately different P&L."""

import sys
import unittest
from datetime import datetime
from decimal import Decimal
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from _research_test_fixtures import healthy_metrics
from pair_basis_comparison import DAY_MS, _calendar, _regime, compare_exit_paths
from pair_basis_evidence import digest
from pair_basis_forward import evaluate_forward, validate_registration
from quant_breaker_suite import BreakerThresholds, run_breaker_suite

FIRST = 1_797_811_200_000  # whole UTC day
LAST = FIRST + 40 * DAY_MS


def policy(queue):
    return {"family": "exit", "queue": queue, "parameters": {"entry_z": "2", "half_life": 300}}


def pressure_input(queue):
    data = healthy_metrics(with_duration=True)
    data["pair_basis_policy"] = policy(queue)
    fingerprint = digest(data["pair_basis_policy"])
    for row in data["windows"]:
        row["policy_digest"] = fingerprint
    for v in [*data["param_neighborhood"], *data["latency_cohorts"].values()]:
        for row in v["windows"]:
            row["base_policy_digest"] = fingerprint
    return data


WINDOWS = {r["window_id"].lower(): r["tape_sha256"] for r in healthy_metrics()["windows"]}
TAPE = digest({"windows": WINDOWS})


def comparison(n=2):
    sample = {
        "schema": "pair_basis_exit_paths_v1",
        "start_ms": FIRST,
        "cutoff_ms": LAST,
        "tape_digest": TAPE,
        "A": [],
        "B": [],
        "roots": [],
        "causal_replay_verified": True,
        "coverage_complete": True,
    }
    for i in range(n):
        now = FIRST + i * DAY_MS + 16 * 3_600_000
        root = {
            "slot": f"s{i}",
            "holding_segment": "one",
            "regime": "us_rth",
            "route": "arcus_trade_xyz",
            "opened_ms": now - 360_000,
            "decision_ms": now,
            "available_ms": now - 10,
            "calendar_covered": True,
            "state_digest": "f" * 64,
            "equity": True,
            "eligible": True,
            "bypass": False,
            "timed_out": False,
            "qty": "2",
        }
        sample["roots"].append(root)
        outcome = {
            "root_digest": digest(root),
            "planned_route": "post_only",
            "actual_route": "post_only",
            "leg1_attempts": 2,
            "first_attempt_filled": "0",
            "open_qty": "2",
            "open_notional_usd": "200",
            "position_observed_ms": LAST,
            "valuation_ms": LAST,
            "terminal_complete": True,
            "followed_through_ms": LAST,
            "wait_intervals_ms": [[now, now + 100], [now + 90, now + 200]],
            "funding_complete": True,
            "fx_complete": True,
            "trade_cash_usd": "1",
            "inventory_change_usd": "-0.5",
            "net_fee_expense_usd": "0.25",
            "funding_usd": "0.5",
        }
        sample["A"].append(outcome)
        sample["B"].append(
            dict(
                outcome,
                planned_route="ioc",
                actual_route="ioc",
                leg1_attempts=1,
                first_attempt_filled="2",
                open_qty="0",
                open_notional_usd="0",
                position_observed_ms=now + 50,
                wait_intervals_ms=[],
                trade_cash_usd="2",
                inventory_change_usd="0",
                funding_usd="0",
            )
        )
    return sample


def portfolio(improved, trace="2"):
    values = {"s0": "0.75", "s1": "1.25"} if improved else {"s0": "0.5", "s1": "0.5"}
    return {
        "start_ms": FIRST,
        "cutoff_ms": LAST,
        "tape_digest": TAPE,
        "opening_equity_usd": "1000",
        "gross_cash_usd": "81" if improved else "41",
        "fees_usd": "1",
        "funding_usd": "0",
        "inventory_change_usd": "0",
        "ending_equity_usd": "1080" if improved else "1040",
        "causal_verified": True,
        "coverage_complete": True,
        "stateful_portfolio": True,
        "safety_incident": False,
        "trace_digest": trace * 64,
        "gaps": [],
        "fx_complete": True,
        "funding_complete": True,
        "all_costs_verified": True,
        "risk_checks_complete": True,
        "branch_trace_verified": True,
        "max_drawdown_usd": "0.5",
        "peak_net_exposure_usd": "1",
        "longest_unpaired_ms": 500,
        "ending_open_notional_usd": "2",
        "longest_exposure_ms": 90_000,
        "peak_gross_usd": "200",
        "days": [
            {"day_ms": FIRST + i * DAY_MS, "net_usd": "2" if improved else "1", "by_slot": dict(values)}
            for i in range(40)
        ],
    }


def registration():
    mapping = {
        f"s{i}": {
            "route": "arcus_trade_xyz",
            "equity": True,
            "primary_market": f"FAKE{i}-USD",
            "hedge_market": f"xyz:FAKE{i}",
        }
        for i in range(2)
    }
    return {
        "schema": "pair_basis_forward_plan_v1",
        "mode": "manual_offline",
        "endpoint": "portfolio_net_delta_bp",
        "change": "disable_rth_passive_equity_arcus_xyz",
        "missing": "incomplete_evidence",
        "risk_margin": "zero",
        "hypothesis": "rth only",
        "parent_study": "prior study",
        "builder": "one",
        "reviewer": "two",
        "family": "exit",
        "calendar_version": "nyse_2024_2028",
        "engine_version": "fixture",
        "holding_rule": "one root",
        "stop_rule": "immediate risk",
        "cost_policy": "full",
        "latency_policy": "synthetic",
        "code_digest": "a" * 64,
        "config_digest": "b" * 64,
        "calibration_digest": "c" * 64,
        "slot_map": mapping,
        "slot_map_digest": digest(mapping),
        "allowed_windows": sorted(WINDOWS),
        "consumed_windows": ["w79"],
        "start_ms": FIRST,
        "cutoff_ms": LAST,
        "registered_ms": FIRST - DAY_MS,
        "entry_end_ms": LAST - DAY_MS,
        "decision_due_ms": LAST + DAY_MS,
        "minimum_gain_bp": "1",
        "equity_usd": "1000",
        "min_active_days": 2,
        "min_blocks": 20,
        "min_tail_blocks": 1,
        "block_days": 2,
        "family_size": 1,
        "max_scenarios": 2,
        "slot_count": 2,
        "seed": 0,
        "scenarios": {
            "a": {"queue": "zero_ahead", "policy_digest": digest(policy("zero_ahead"))},
            "b": {"queue": "visible_ahead", "policy_digest": digest(policy("visible_ahead"))},
        },
    }


def experiment():
    m = registration()
    fingerprint = validate_registration(m)
    evidence = {
        "registration_digest": fingerprint,
        "complete": True,
        "synthetic": False,
        "safety_incident": False,
        "tape_digest": TAPE,
        "windows": sorted(WINDOWS),
        "scenarios": {
            k: {
                "policy_digest": cfg["policy_digest"],
                "queue": cfg["queue"],
                "safety_incident": False,
                "gaps": [],
                "first_route_divergence_ms": FIRST + 16 * 3_600_000,
                "paired": comparison(),
                "portfolio_A": portfolio(False, "1"),
                "portfolio_B": portfolio(True),
                "breaker": run_breaker_suite(pressure_input(cfg["queue"]), thresholds=BreakerThresholds(strict=True)),
            }
            for k, cfg in m["scenarios"].items()
        },
    }
    return {
        "schema": "pair_basis_forward_input_v1",
        "registration": m,
        "registration_digest": fingerprint,
        "evidence": evidence,
        "replica_digest": digest(evidence),
        "as_of_ms": LAST + DAY_MS,
    }


def checked(data):
    data["replica_digest"] = digest(data["evidence"])
    return evaluate_forward(data)


class PairBasisComparisonTests(unittest.TestCase):
    def test_covered_rth_labels_use_rust_calendar_boundaries(self):
        tables = _calendar()
        for raw, expected in (
            ("2026-12-23T14:29:59.999Z", "pre_market"),
            ("2026-12-23T14:30:00Z", "us_rth"),
            ("2026-12-23T21:00:00Z", "post_market"),
            ("2026-12-24T17:59:59.999Z", "us_rth"),
            ("2026-12-24T18:00:00Z", "post_market"),
            ("2026-12-24T22:00:00Z", "off_hours"),
            ("2026-12-25T15:00:00Z", "off_hours"),
            ("2026-03-09T13:30:00Z", "us_rth"),
            ("2029-03-09T16:00:00Z", "unknown"),
        ):
            now = int(datetime.fromisoformat(raw).timestamp() * 1000)
            self.assertEqual(_regime(now, *tables), expected, raw)

    def test_same_root_comparison_wait_union(self):
        report = compare_exit_paths(comparison())
        self.assertEqual(report["status"], "PAIRED_ONLY")
        self.assertEqual(report["A"]["wait_union_ms"], 400)
        self.assertEqual(report["A"]["closed"], 0)
        self.assertEqual(report["A"]["first_fill_rate"], 0)
        self.assertEqual(report["B"]["quantity_fill_rate"], 1)
        self.assertEqual(report["paired_delta_usd"], 2)

    def test_missing_candidate_and_unknown_calendar(self):
        data = comparison()
        data["A"].pop()
        with self.assertRaises(ValueError):
            compare_exit_paths(data)
        data = comparison()
        data["roots"][0]["calendar_covered"] = False
        data["A"][0]["root_digest"] = digest(data["roots"][0])
        data["B"][0] = data["A"][0].copy()
        self.assertIn("missing_calendar", compare_exit_paths(data)["reasons"])

    def test_same_segment_cannot_be_counted_twice(self):
        data = comparison()
        data["roots"][1]["slot"] = "s0"
        with self.assertRaisesRegex(ValueError, "duplicate_holding_segment"):
            compare_exit_paths(data)

    def test_missing_cash_is_not_zero(self):
        data = comparison()
        data["B"][0]["funding_usd"] = None
        report = compare_exit_paths(data)
        self.assertIsNone(report["B"]["net_usd"])
        self.assertIsNone(report["paired_delta_usd"])

    def test_forbid_non_rth_route_change(self):
        data = comparison()
        root = data["roots"][0]
        root["regime"] = "off_hours"
        for arm in ("A", "B"):
            data[arm][0]["root_digest"] = digest(root)
        with self.assertRaisesRegex(ValueError, "unexpected_policy_difference"):
            compare_exit_paths(data)

    def test_zero_submissions_and_censoring(self):
        data = comparison()
        data["A"][0].update(actual_route="no_submission", leg1_attempts=0, followed_through_ms=FIRST)
        report = compare_exit_paths(data)
        self.assertEqual(report["A"]["zero_submit"], 1)
        self.assertEqual(report["A"]["roots"], 2)
        self.assertIn("right_censored", report["reasons"])

    def test_infeasible_plans_are_not_promoted_to_actual_switches(self):
        data = comparison()
        data["A"][0] = dict(data["B"][0], reason="passive_infeasible")
        report = compare_exit_paths(data)
        self.assertEqual(report["actual_switches"], 1)
        self.assertEqual(report["actual_switch_days"], 1)
        data["A"][0].update(
            planned_route="none",
            reason="infeasible",
            actual_route="no_submission",
            leg1_attempts=0,
            first_attempt_filled="0",
            open_qty="2",
            open_notional_usd="200",
            position_observed_ms=LAST,
        )
        data["B"][0] = data["A"][0].copy()
        report = compare_exit_paths(data)
        self.assertEqual(report["A"]["zero_submit"], 1)
        self.assertEqual(report["A"]["roots"], 2)
        self.assertEqual(report["actual_switches"], 1)
        data["A"][0]["reason"] = "passive"
        with self.assertRaisesRegex(ValueError, "unexpected_policy_difference"):
            compare_exit_paths(data)


class PairBasisForwardTests(unittest.TestCase):
    def test_breaker_stops_take_priority_over_missing_or_malformed_siblings(self):
        for level, marker in (
            ("breaker", {"status": "STOP_RISK"}),
            ("summary", {"safety_incident": True}),
            ("attack", {"status": "STOP_RISK"}),
            ("breaker", {"verdict": "STOP_RISK"}),
        ):
            with self.subTest(level=level, marker=marker):
                data = experiment()
                cases = data["evidence"]["scenarios"]
                cases["a"] = None
                brk = cases["b"]["breaker"]
                target = {"breaker": brk, "summary": brk["summary"], "attack": brk["attacks"]["attack_1_loso"]}
                target[level].update(marker)
                report = checked(data)
                self.assertEqual(report["status"], "STOP_RISK")
                self.assertEqual(report["scenarios"], [])
                self.assertEqual(report["reasons"], ["safety_incident"])

    def test_model_delta_is_checked_only_after_all_scenarios_are_complete(self):
        for guess in ("399", "400", "not a number"):
            with self.subTest(guess=guess):
                data = experiment()
                first, last = data["evidence"]["scenarios"].values()
                first["model_delta_bp"] = guess
                del last["portfolio_A"]["fees_usd"]
                report = checked(data)
                self.assertEqual(report["reasons"], ["missing_cash_components"])
                self.assertEqual(report["scenarios"], [])
        data = experiment()
        data["evidence"]["scenarios"]["a"]["model_delta_bp"] = "399"
        report = checked(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual(report["reasons"], ["unresolved_evidence"])
        self.assertEqual(report["scenarios"], [])
        data["evidence"]["scenarios"]["a"]["model_delta_bp"] = "400"
        self.assertEqual(checked(data)["status"], "REVIEW_READY")

    def test_incomplete_breaker_and_cash_bridge_withhold_economic_reasons(self):
        data = experiment()
        case = data["evidence"]["scenarios"]["b"]
        case["breaker"]["summary"]["complete"] = False
        self.assertEqual(checked(data)["status"], "INCOMPLETE_EVIDENCE")
        case["breaker"]["summary"]["complete"] = True
        case["portfolio_A"]["gross_cash_usd"] = "0"
        report = checked(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual(report["scenarios"], [])
        self.assertEqual(report["reasons"], ["unresolved_evidence"])

    def test_late_gap_withholds_every_scenario_and_directional_verdict(self):
        data = experiment()
        first, last = data["evidence"]["scenarios"].values()
        first["portfolio_B"]["max_drawdown_usd"] = "1"
        for day in first["portfolio_B"]["days"]:
            day["by_slot"] = {"s0": "1.5", "s1": "0.5"}
        del last["portfolio_A"]["fees_usd"]
        report = checked(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertEqual(report["reasons"], ["missing_cash_components"])
        self.assertEqual(report["scenarios"], [])
        self.assertFalse(report["live_authorized"])

    def test_both_arms_require_all_cash_components_and_consistent_gross_peak(self):
        fields = ("gross_cash_usd", "fees_usd", "funding_usd", "inventory_change_usd")
        for arm in ("portfolio_A", "portfolio_B"):
            for mask in range(1, 16):
                with self.subTest(arm=arm, missing=mask):
                    data = experiment()
                    target = data["evidence"]["scenarios"]["a"][arm]
                    for index, field in enumerate(fields):
                        if mask & (1 << index):
                            del target[field]
                    report = checked(data)
                    self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                    self.assertIn("missing_cash_components", report["reasons"])
            for field in ("ending_open_notional_usd", "peak_net_exposure_usd"):
                with self.subTest(arm=arm, field=field):
                    data = experiment()
                    data["evidence"]["scenarios"]["a"][arm][field] = "201"
                    report = checked(data)
                    self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                    self.assertIn("inconsistent_risk", report["reasons"])

    def test_explicit_contradictions_override_complete_even_after_replication(self):
        for level, patch in (
            ("evidence", {"synthetic": True}),
            ("evidence", {"status": "STOP_RISK"}),
            ("evidence", {"status": "INCOMPLETE_EVIDENCE"}),
            ("evidence", {"reasons": ["model_only"]}),
            ("case", {"queue": "visible_ahead"}),
            ("case", {"first_route_divergence_ms": None}),
            ("case", {"first_route_divergence_ms": FIRST}),
            ("case", {"first_route_divergence_ms": FIRST + DAY_MS + 16 * 3_600_000}),
            ("case", {"gaps": ["late_cancel_print"]}),
            ("case", {"model_delta_bp": "-100"}),
            ("case", {"safety_incident": True}),
            ("portfolio_B", {"gaps": ["missing_funding"]}),
            ("portfolio_B", {"trace_digest": "1" * 64}),
            ("portfolio_B", dict(gross_cash_usd="0", fees_usd="0", funding_usd="0", inventory_change_usd="0")),
        ):
            with self.subTest(level=level, patch=patch):
                data = experiment()
                e = data["evidence"]
                case = e["scenarios"]["a"]
                target = {"evidence": e, "case": case, "portfolio_B": case["portfolio_B"]}[level]
                target.update(patch)
                risk = patch.get("safety_incident") or patch.get("status") == "STOP_RISK"
                expected = "STOP_RISK" if risk else "INCOMPLETE_EVIDENCE"
                self.assertEqual(checked(data)["status"], expected)

    def test_holidays_bypasses_and_slot_swaps_cannot_promote(self):
        for fault, expected in (
            ("holiday", "contradictory_calendar"),
            ("bypass", "insufficient_independent_blocks"),
            ("swap", "unregistered_slot"),
            ("safety", "missing_safety_status"),
            ("breaker", "inconsistent_breaker"),
        ):
            data = experiment()
            for case in data["evidence"]["scenarios"].values():
                pair = case["paired"]
                root = pair["roots"][1]
                if fault == "holiday":
                    root["decision_ms"] += 3 * DAY_MS  # Dec 25 is a Friday but closed.
                    root["opened_ms"] += 3 * DAY_MS
                    pair["A"][1]["wait_intervals_ms"] = []
                    pair["B"][1]["position_observed_ms"] += 3 * DAY_MS
                elif fault == "bypass":
                    root["bypass"] = True
                    pair["A"][1] = pair["B"][1].copy()
                elif fault == "swap":
                    root["slot"] = "other"
                    for name in ("portfolio_A", "portfolio_B"):
                        for day in case[name]["days"]:
                            day["by_slot"]["other"] = day["by_slot"].pop("s1")
                elif fault == "safety":
                    del case["portfolio_A"]["safety_incident"]
                else:
                    case["breaker"]["summary"]["attacks_killed"] = 1
                for arm in ("A", "B"):
                    pair[arm][1]["root_digest"] = digest(root)
            report = checked(data)
            self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE", fault)
            self.assertIn(expected, report["reasons"])

    def test_two_estimates_are_disjoint_and_never_authorize_trading(self):
        sample = experiment()
        report = evaluate_forward(sample)
        self.assertEqual(report["status"], "REVIEW_READY")
        self.assertFalse(report["live_authorized"])
        self.assertEqual(report["scenarios"][0]["paired"]["paired_delta_usd"], 2)
        self.assertEqual(report["scenarios"][0]["delta_bp"], 400)
        self.assertEqual(report["scenarios"][0]["lower_bp"], Decimal(400))
        self.assertEqual(report, evaluate_forward(sample))

    def test_priority_safety_before_missing_data(self):
        data = experiment()
        data["evidence"]["safety_incident"] = True
        data["evidence"]["complete"] = False
        self.assertEqual(evaluate_forward(data)["status"], "STOP_RISK")

    def test_no_unregistered_windows_or_policy_changes(self):
        m = registration()
        m["allowed_windows"] = ["w79"]
        with self.assertRaises(ValueError):
            validate_registration(m)
        m["allowed_windows"] = ["w042"]
        with self.assertRaises(ValueError):
            validate_registration(m)
        data = experiment()
        data["registration"]["seed"] = 2
        with self.assertRaises(ValueError):
            evaluate_forward(data)

    def test_pending_and_missing_independent_recheck(self):
        data = experiment()
        data["as_of_ms"] = FIRST
        self.assertEqual(evaluate_forward(data)["reasons"], ["not_final"])
        data["as_of_ms"] = LAST + DAY_MS
        del data["replica_digest"]
        self.assertEqual(evaluate_forward(data)["status"], "INCOMPLETE_EVIDENCE")

    def test_incomplete_breaker_under_top_level_survived(self):
        data = experiment()
        case = data["evidence"]["scenarios"]["a"]
        case["breaker"]["attacks"]["attack_5_latency_degradation"]["status"] = "NOT_EVALUATED"
        self.assertEqual(checked(data)["status"], "INCOMPLETE_EVIDENCE")
        case["breaker"]["attacks"]["attack_5_latency_degradation"].update(
            status="BREAKER_KILLED", counterexamples=[{"reason": "missing_latency"}]
        )
        case["breaker"]["killed_attacks"] = ["attack_5_latency_degradation"]
        report = checked(data)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        self.assertIn("breaker_missing_evidence", report["reasons"])

    def test_no_continuous_replay_or_missing_funding(self):
        data = experiment()
        del data["evidence"]["scenarios"]["a"]["portfolio_A"]
        self.assertIn("missing_continuous_replay", checked(data)["reasons"])
        data = experiment()
        data["evidence"]["scenarios"]["b"]["portfolio_B"]["funding_complete"] = False
        self.assertEqual(checked(data)["status"], "INCOMPLETE_EVIDENCE")

    def test_concentration_removal(self):
        data = experiment()
        for case in data["evidence"]["scenarios"].values():
            for day in case["portfolio_B"]["days"]:
                day["by_slot"] = {"s0": "1.5", "s1": "0.5"}
        self.assertIn("day_or_slot_concentration", checked(data)["reasons"])
        for case in data["evidence"]["scenarios"].values():
            arm = portfolio(False)
            arm.update(ending_equity_usd="1080", gross_cash_usd="81")
            arm["days"][0].update(net_usd="41", by_slot={"s0": "20.5", "s1": "20.5"})
            case["portfolio_B"] = arm
        report = checked(data)
        self.assertIn("day_or_slot_concentration", report["reasons"])
        self.assertEqual(report["status"], "INCONCLUSIVE")

    def test_no_improvement_queue_flip_and_tail_loss(self):
        data = experiment()
        data["evidence"]["scenarios"]["a"]["portfolio_B"] = portfolio(False)
        self.assertEqual(checked(data)["status"], "INCONCLUSIVE")
        data["evidence"]["scenarios"]["b"]["portfolio_B"] = portfolio(False)
        self.assertEqual(checked(data)["status"], "REJECT")
        data = experiment()
        data["evidence"]["scenarios"]["a"]["portfolio_B"]["max_drawdown_usd"] = "0.6"
        self.assertEqual(checked(data)["status"], "REJECT")

    def test_incomplete_daily_grid_or_zero_equity(self):
        m = registration()
        m["equity_usd"] = "0"
        with self.assertRaises(ValueError):
            validate_registration(m)
        data = experiment()
        data["evidence"]["scenarios"]["a"]["portfolio_B"]["days"][1]["day_ms"] = FIRST
        with self.assertRaises(ValueError):
            checked(data)

    def test_per_pair_tapes_match_independent_window_digests(self):
        data = pressure_input("visible_ahead")
        variants = [*data["param_neighborhood"], *data["latency_cohorts"].values()]
        windows = {}
        for i, row in enumerate(data["windows"]):
            tapes = {"s0": row["tape_sha256"], "s1": digest({"index": i})}
            windows[row["window_id"].lower()] = digest(tapes)
            row["tape_sha256"] = tapes
            for variant in variants:
                variant["windows"][i]["tape_sha256"] = dict(reversed(list(tapes.items())))
        report = run_breaker_suite(data, thresholds=BreakerThresholds(strict=True))
        self.assertEqual(report["verdict"], "SURVIVED")
        self.assertEqual(report["tape_digest"], digest({"windows": windows}))
        variants[0]["windows"][0]["tape_sha256"]["s0"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "variant_tape_mismatch"):
            run_breaker_suite(data, thresholds=BreakerThresholds(strict=True))

    def test_producer_uses_scored_windows_and_base_policy(self):
        for target in ("center", "neighbor", "latency", "tape", "parameters", "duplicate"):
            data = pressure_input("zero_ahead")
            if target == "center":
                del data["windows"][0]["policy_digest"]
            elif target == "neighbor":
                data["param_neighborhood"][0]["windows"][0]["base_policy_digest"] = "0" * 64
            elif target == "latency":
                del data["latency_cohorts"]["10/310"]["windows"][0]["base_policy_digest"]
            elif target == "tape":
                data["windows"][0]["tape_sha256"] = "0" * 64
            elif target == "parameters":
                data["pair_basis_policy"]["parameters"]["entry_z"] = "3"
            else:
                data["windows"][0]["window_id"] = "w02"
            with self.subTest(target=target), self.assertRaises(ValueError):
                run_breaker_suite(data, thresholds=BreakerThresholds(strict=True))
        with self.assertRaises(ValueError):
            run_breaker_suite(pressure_input("zero_ahead"))
        data = experiment()
        self.assertEqual(checked(data)["status"], "REVIEW_READY")
        report = data["evidence"]["scenarios"]["a"]["breaker"]
        report["window_tapes"]["w01"] = "0" * 64
        self.assertIn("breaker_binding_mismatch", checked(data)["reasons"])
        del report["window_tapes"]
        self.assertEqual(checked(data)["status"], "INCOMPLETE_EVIDENCE")

    def test_breaker_binding_and_extended_risk_margin(self):
        for field, value in (
            ("family", "other_family"),
            ("windows", ["w81"]),
            ("tape_digest", "9" * 64),
            ("policy_digest", "8" * 64),
            ("queue", "visible_ahead"),
        ):
            with self.subTest(field=field):
                data = experiment()
                data["evidence"]["scenarios"]["a"]["breaker"][field] = value
                report = checked(data)
                self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
                self.assertIn("breaker_binding_mismatch", report["reasons"])
        for risk_field, worse in (("longest_unpaired_ms", 501), ("peak_gross_usd", "200.01")):
            with self.subTest(risk_field=risk_field):
                data = experiment()
                data["evidence"]["scenarios"]["a"]["portfolio_B"][risk_field] = worse
                report = checked(data)
                self.assertEqual(report["status"], "REJECT")
                self.assertIn("risk_deteriorated", report["reasons"])
                data["evidence"]["scenarios"]["a"]["portfolio_B"][risk_field] = None
                missing = checked(data)
                self.assertEqual(missing["status"], "INCOMPLETE_EVIDENCE")
                self.assertIn("inconsistent_risk", missing["reasons"])
        for bad_breaker in (
            None,
            [],
            {"summary": None},
            {"summary": {}, "attacks": None},
            {"summary": {}, "attacks": []},
        ):
            with self.subTest(bad_breaker=bad_breaker):
                data = experiment()
                data["evidence"]["scenarios"]["a"]["breaker"] = bad_breaker
                self.assertEqual(checked(data)["status"], "INCOMPLETE_EVIDENCE")
        for bad_killed in (123, [{}]):
            with self.subTest(bad_killed=bad_killed):
                data = experiment()
                brk = data["evidence"]["scenarios"]["a"]["breaker"]
                brk["attacks"]["attack_1_loso"].update(
                    status="BREAKER_KILLED", passed=False, counterexamples=[{"reason": "drop"}]
                )
                brk["killed_attacks"] = bad_killed
                self.assertEqual(checked(data)["status"], "INCOMPLETE_EVIDENCE")
        data = experiment()
        data["evidence"]["scenarios"]["a"]["breaker"]["summary"]["windows"] = True
        self.assertIn("breaker_binding_mismatch", checked(data)["reasons"])
