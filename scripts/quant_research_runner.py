#!/usr/bin/env python3
"""Unified deterministic 5-stage quant research runner (`QS-IMP-10c`).

Pure Python stdlib only (verified under `python3 -S`, zero network calls).
Chains all standardized research controls end-to-end:
  1. Sealed holdout vault guard (blocks unauthorized w41/w42/w43 payloads)
  2. Dead-hypothesis firewall (`dead_hypothesis_gate.py`)
  3. 5-attack adversarial Breaker (`quant_breaker_suite.py`)
  4. Institutional TearSheet JSON + zero-CDN HTML (`quant_tearsheet.py`)
  5. Provenance `run_manifest.json` (+ optional append-only NDJSON record)
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from dead_hypothesis_gate import DeadHypothesisError, assert_hypothesis_allowed  # noqa: E402
from quant_breaker_suite import BreakerThresholds, run_breaker_suite  # noqa: E402
from quant_tearsheet import generate_tearsheet, write_tearsheet  # noqa: E402

GATE_BLOCKED_EXIT = 2


class RunnerGateBlockedError(RuntimeError):
    """Raised when sealed holdout isolation or dead-hypothesis gate blocks a run."""


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(65_536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _load_sealed_holdout_guard() -> Any:
    hook_path = REPO_ROOT / ".claude" / "hooks" / "guard_sealed_holdout.py"
    spec = importlib.util.spec_from_file_location("alephtx_guard_sealed_holdout", hook_path)
    if spec is None or spec.loader is None:
        raise RunnerGateBlockedError(f"Unable to load sealed holdout guard at {hook_path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def check_sealed_holdout_paths(
    paths: Sequence[Path | str | None],
    *,
    env: Mapping[str, str] | None = None,
) -> None:
    """Block unauthorized sealed W41-W43 holdout market-data paths fail-closed."""
    guard = _load_sealed_holdout_guard()
    env_dict = dict(os.environ) if env is None else dict(env)
    for item in paths:
        if item is None:
            continue
        allowed, reason = guard.evaluate_hook_payload(
            {"tool_name": "Read", "tool_input": {"file_path": str(item)}},
            env=env_dict,
        )
        if not allowed:
            raise RunnerGateBlockedError(f"Blocked sealed holdout input ({reason})")


def _format_kill_reason(breaker_report: Mapping[str, Any]) -> str:
    killed = breaker_report.get("killed_attacks") or []
    counterexamples = breaker_report.get("counterexamples") or []
    if not killed and not counterexamples:
        return ""
    parts: list[str] = []
    if killed:
        parts.append("killed=" + ",".join(str(x) for x in killed))
    first_ce = counterexamples[0] if counterexamples else None
    if isinstance(first_ce, Mapping):
        ce_type = first_ce.get("type") or first_ce.get("reason") or "counterexample"
        parts.append(f"first_ce={ce_type}")
    return "; ".join(parts)


def run_research_pipeline(
    *,
    family: str,
    input_path: Path | str,
    out_dir: Path | str,
    reopen_reason: str | None = None,
    inventory_path: Path | str | None = None,
    record_inventory_path: Path | str | None = None,
    markout_path: Path | str | None = None,
    param_grid_path: Path | str | None = None,
    degraded_path: Path | str | None = None,
    suite: str | None = None,
    arm: str | None = None,
    track: str | None = None,
    thresholds: BreakerThresholds | None = None,
    hac_max_lag: int | None = None,
    bootstrap_block_len: float = 4.0,
    bootstrap_n: int = 2000,
    bootstrap_seed: int = 42,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Execute all 5 research runner stages and return the provenance manifest."""
    in_path = Path(input_path)
    out_path = Path(out_dir)
    mk_path = Path(markout_path) if markout_path is not None else None
    pg_path = Path(param_grid_path) if param_grid_path is not None else None
    dg_path = Path(degraded_path) if degraded_path is not None else None

    # Stage 1: Sealed holdout guard
    check_sealed_holdout_paths([in_path, mk_path, pg_path, dg_path], env=env)

    # Stage 2: Dead-hypothesis firewall
    try:
        gate_decision = assert_hypothesis_allowed(
            family,
            reopen_reason=reopen_reason,
            inventory_path=inventory_path,
        )
    except DeadHypothesisError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc

    payload = json.loads(in_path.read_text(encoding="utf-8"))
    markout_payload = json.loads(mk_path.read_text(encoding="utf-8")) if mk_path is not None else None
    param_payload = json.loads(pg_path.read_text(encoding="utf-8")) if pg_path is not None else None
    degraded_payload = json.loads(dg_path.read_text(encoding="utf-8")) if dg_path is not None else None

    cfg = thresholds or BreakerThresholds()

    # Stage 3: Adversarial 5-attack Breaker
    breaker_report = run_breaker_suite(
        payload,
        param_neighborhood=param_payload,
        latency_cohorts=degraded_payload,
        arm=arm,
        suite=suite,
        thresholds=cfg,
    )

    out_path.mkdir(parents=True, exist_ok=True)
    breaker_file = out_path / "breaker_report.json"
    breaker_file.write_text(
        json.dumps(breaker_report, indent=2, sort_keys=True, allow_nan=False) + "\n",
        encoding="utf-8",
    )

    # Stage 4: Institutional TearSheet (JSON + zero-CDN HTML)
    tearsheet = generate_tearsheet(
        payload,
        markout_payload=markout_payload,
        breaker_payload=breaker_report,
        track=track,
        arm=arm,
        suite=suite,
        initial_capital=cfg.initial_capital_usd,
        hac_max_lag=hac_max_lag,
        bootstrap_block_len=bootstrap_block_len,
        bootstrap_n=bootstrap_n,
        bootstrap_seed=bootstrap_seed,
    )
    tearsheet_json = out_path / "tearsheet.json"
    tearsheet_html = out_path / "tearsheet.html"
    write_tearsheet(tearsheet, output_json=tearsheet_json, output_html=tearsheet_html)

    # Stage 5: Provenance manifest + optional append-only inventory record
    observed_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    verdict = str(breaker_report["verdict"])
    recommended_status = "DEAD" if verdict == "BREAKER_KILLED" else "CANDIDATE"
    kill_reason = _format_kill_reason(breaker_report) if recommended_status == "DEAD" else ""
    evidence_sha256 = _sha256_file(tearsheet_json)

    manifest: dict[str, Any] = {
        "schema": "alephtx_quant_research_run_v1",
        "observed_utc": observed_utc,
        "strategy_family": gate_decision["family"],
        "track": tearsheet["track_badge"]["track_id"],
        "suite": suite,
        "arm": tearsheet.get("selected_arm"),
        "dead_gate": gate_decision,
        "breaker_verdict": verdict,
        "recommended_status": recommended_status,
        "kill_reason": kill_reason,
        "evidence_sha256": evidence_sha256,
        "summary": {
            "window_count": tearsheet["window_count"],
            "total_pnl_usd": tearsheet["risk"]["total_pnl_usd"],
            "total_traded_notional_usd": tearsheet["cost_breakeven"]["total_traded_notional_usd"],
            "breakeven_extra_bps": tearsheet["cost_breakeven"]["breakeven_extra_bps"],
            "hac_t_stat": (tearsheet["statistics"]["hac"] or {}).get("hac_t_stat"),
            "bootstrap_mean_ci95_lower": (tearsheet["statistics"]["bootstrap"] or {}).get("mean_ci95_lower"),
            "killed_attacks": breaker_report["killed_attacks"],
            "not_evaluated_attacks": breaker_report["not_evaluated_attacks"],
        },
        "artifacts": {
            "input": {"path": str(in_path), "sha256": _sha256_file(in_path)},
            "breaker_report_json": {"path": str(breaker_file), "sha256": _sha256_file(breaker_file)},
            "tearsheet_json": {"path": str(tearsheet_json), "sha256": evidence_sha256},
            "tearsheet_html": {"path": str(tearsheet_html), "sha256": _sha256_file(tearsheet_html)},
        },
    }
    manifest_file = out_path / "run_manifest.json"
    manifest_file.write_text(
        json.dumps(manifest, indent=2, sort_keys=True, allow_nan=False) + "\n",
        encoding="utf-8",
    )

    if record_inventory_path is not None:
        rec_path = Path(record_inventory_path)
        rec_path.parent.mkdir(parents=True, exist_ok=True)
        record = {
            "strategy_family": manifest["strategy_family"],
            "status": recommended_status,
            "kill_reason": kill_reason,
            "evidence_sha256": evidence_sha256,
            "observed_utc": observed_utc,
            "track": manifest["track"],
            "arm": manifest["arm"],
            "reopen_reason": (reopen_reason or "").strip(),
        }
        with rec_path.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(record, sort_keys=True, allow_nan=False) + "\n")

    return manifest


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--family", required=True, help="Hypothesis family identifier checked against dead-hypothesis gate")
    parser.add_argument("--input", type=Path, required=True, help="Primary strategy JSON report")
    parser.add_argument("--out-dir", type=Path, required=True, help="Directory to write breaker/tearsheet/manifest artifacts")
    parser.add_argument("--reopen-reason", default=None, help="Explicit structural change reason if reopening a killed family")
    parser.add_argument("--inventory", type=Path, default=None, help="Optional inventory NDJSON override")
    parser.add_argument("--record-inventory", type=Path, default=None, help="Optional NDJSON ledger path to append result record")
    parser.add_argument("--markout", type=Path, default=None, help="Optional markout / IS attribution JSON")
    parser.add_argument("--param-grid", type=Path, default=None, help="Optional parameter neighborhood JSON")
    parser.add_argument("--degraded", type=Path, default=None, help="Optional latency / 429 degraded cohort JSON")
    parser.add_argument("--suite", default=None, help="Optional suite selector (v5b / Track 03)")
    parser.add_argument("--arm", default=None, help="Optional arm selector")
    parser.add_argument("--track", default=None, help="Explicit track badge (track01|track02|track03)")
    parser.add_argument("--initial-capital", type=float, default=500.0)
    parser.add_argument("--max-symbol-share", type=float, default=0.50)
    parser.add_argument("--min-neighbor-survival", type=float, default=0.75)
    parser.add_argument("--min-breakeven-bps", type=float, default=0.25)
    parser.add_argument("--max-latency-drop-pct", type=float, default=50.0)
    parser.add_argument("--strict", action="store_true", help="Fail closed if any of the 5 Breaker attacks lacks data")
    parser.add_argument("--hac-max-lag", type=int, default=None)
    parser.add_argument("--bootstrap-block-len", type=float, default=4.0)
    parser.add_argument("--bootstrap-n", type=int, default=2000)
    parser.add_argument("--bootstrap-seed", type=int, default=42)
    parser.add_argument(
        "--allow-killed-exit-zero",
        action="store_true",
        help="Return exit code 0 on BREAKER_KILLED (for batch diagnostics; gate blocks still exit 2)",
    )
    args = parser.parse_args(argv)

    thresholds = BreakerThresholds(
        initial_capital_usd=args.initial_capital,
        max_single_symbol_share=args.max_symbol_share,
        min_neighbor_survival_fraction=args.min_neighbor_survival,
        min_breakeven_extra_bps=args.min_breakeven_bps,
        max_latency_drop_pct=args.max_latency_drop_pct,
        strict=args.strict,
    )
    try:
        manifest = run_research_pipeline(
            family=args.family,
            input_path=args.input,
            out_dir=args.out_dir,
            reopen_reason=args.reopen_reason,
            inventory_path=args.inventory,
            record_inventory_path=args.record_inventory,
            markout_path=args.markout,
            param_grid_path=args.param_grid,
            degraded_path=args.degraded,
            suite=args.suite,
            arm=args.arm,
            track=args.track,
            thresholds=thresholds,
            hac_max_lag=args.hac_max_lag,
            bootstrap_block_len=args.bootstrap_block_len,
            bootstrap_n=args.bootstrap_n,
            bootstrap_seed=args.bootstrap_seed,
        )
    except RunnerGateBlockedError as exc:
        payload = {"blocked": True, "family": args.family, "error": str(exc)}
        print(json.dumps(payload, allow_nan=False))
        print(f"ERROR: {exc}", file=sys.stderr)
        return GATE_BLOCKED_EXIT

    print(json.dumps(manifest, indent=2, sort_keys=True, allow_nan=False))
    if manifest["breaker_verdict"] == "BREAKER_KILLED" and not args.allow_killed_exit_zero:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
