"""Offline per-market latency stress from anonymous paired delay observations.

Only aggregate diagnostics leave the CLI. Arrival and terminal visibility are
separate measurements. Never infer one-way latency by halving an RTT.
"""

from __future__ import annotations

if __package__:
    from .lakehouse_grid import assert_no_sealed_reference
    from .pair_basis_evidence import digest, require, run_stdin
    from .pair_basis_replay import Latency, _run_replay, _summarize
else:
    from lakehouse_grid import assert_no_sealed_reference
    from pair_basis_evidence import digest, require, run_stdin
    from pair_basis_replay import Latency, _run_replay, _summarize


def calibrated_tape(tape: dict, samples: dict, percentile: int) -> dict:
    """Use marginal nearest ranks, not a claim about the joint delay distribution."""
    require(tape["schema"] == "pair_basis_market_tape_v1" and "latency_by_market" not in tape)
    require(type(percentile) is int and 1 <= percentile <= 100)
    require(isinstance(samples, dict) and samples)
    assert_no_sealed_reference(samples)
    profiles = {}
    for market, actions in samples.items():
        require(isinstance(actions, dict))
        profiles[market] = {}
        for action, rows in actions.items():
            require(isinstance(rows, list) and rows)
            delays = [Latency.parse(row) for row in rows]
            rank = (len(rows) * percentile - 1) // 100
            profiles[market][action] = {
                "arrival_ms": sorted(delay.arrival_ms for delay in delays)[rank],
                "ack_ms": sorted(delay.ack_ms for delay in delays)[rank],
            }
    result = tape.copy()
    for key in ("arrival_ms", "ack_ms", "cancel_ms"):
        del result[key]
    return dict(result, schema="pair_basis_market_tape_v2", latency_by_market=profiles)


def _diagnostics(report: dict) -> dict:
    for case in report["scenarios"].values():
        paired = case["paired"]
        # Count only comparable, completed evidence. A missing terminal is not a miss.
        case["fixed_root_first_fills"] = (
            {arm: sum(row["first_attempt_filled"] > 0 for row in paired[arm]) for arm in ("A", "B")}
            if paired["coverage_complete"]
            else None
        )
    return _summarize(report)


def analyze(data: dict) -> dict:
    require(data.keys() == {"schema", "tape", "samples"})
    require(data["schema"] == "pair_basis_latency_sensitivity_v1")
    tape, samples = data["tape"], data["samples"]
    baseline, roots = _run_replay(tape)
    cases = {"shared": _diagnostics(baseline)}
    for p in (50, 95, 99):
        report, _ = _run_replay(calibrated_tape(tape, samples, p), fixed_roots=roots)
        cases[f"p{p}"] = _diagnostics(report)
    return dict(
        schema="pair_basis_latency_report_v1",
        samples_digest=digest(samples),
        baseline_roots_digest=digest({"roots": [r.row for r in roots]}),
        minimum_samples_per_action=min(len(rows) for actions in samples.values() for rows in actions.values()),
        cases=cases,
        safety_incident=any(case["safety_incident"] for case in cases.values()),
        live_authorized=False,
    )


if __name__ == "__main__":
    raise SystemExit(run_stdin(analyze))
