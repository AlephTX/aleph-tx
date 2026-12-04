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
import fcntl
import hashlib
import importlib.util
import json
import os
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from dead_hypothesis_gate import (  # noqa: E402
    DEFAULT_INVENTORY_REL,
    DeadHypothesisError,
    assert_hypothesis_allowed,
)
from quant_breaker_suite import BreakerThresholds, run_breaker_suite  # noqa: E402
from quant_tearsheet import generate_tearsheet, resolve_track_badge, write_tearsheet  # noqa: E402

GATE_BLOCKED_EXIT = 2
PORTFOLIO_REPLAY_SUBCOMMAND = "basis-portfolio-replay"
DEFAULT_INVENTORY_PATH = REPO_ROOT / DEFAULT_INVENTORY_REL
SPLIT_ROLES = ("selection_dev", "diagnostic", "sealed_holdout")


def _parse_positive_int_env(
    name: str = "ALEPH_MCUM_TRIALS",
    env: Mapping[str, str] | None = None,
) -> int | None:
    src = os.environ if env is None else env
    raw = (src.get(name) or "").strip()
    if not raw:
        return None
    try:
        val = int(raw)
    except ValueError:
        return None
    return val if val > 0 else None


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


def _is_missing_evidence_only_kill(breaker_report: Mapping[str, Any]) -> bool:
    """Return True when every killed attack failed solely on missing/unrun evidence."""
    killed_attacks = list(breaker_report.get("killed_attacks") or [])
    attacks = breaker_report.get("attacks")
    if not killed_attacks or not isinstance(attacks, Mapping):
        return False
    saw_reason = False
    for atk_name in killed_attacks:
        entry = attacks.get(atk_name)
        if not isinstance(entry, Mapping):
            return False
        ces = entry.get("counterexamples")
        if not isinstance(ces, list) or not ces:
            return False
        for ce in ces:
            if not isinstance(ce, Mapping):
                return False
            if ce.get("type"):
                return False
            reason = str(ce.get("reason") or "").strip().lower()
            if not (reason.startswith("missing_") or reason == "not_evaluated"):
                return False
            saw_reason = True
    return saw_reason


def _is_coverage_only_kill(breaker_report: Mapping[str, Any]) -> bool:
    """Return True when every killed attack failed solely on 10h coverage / unrun evidence."""
    killed_attacks = list(breaker_report.get("killed_attacks") or [])
    attacks = breaker_report.get("attacks")
    if not killed_attacks or not isinstance(attacks, Mapping):
        return False
    saw_coverage = False
    for atk_name in killed_attacks:
        entry = attacks.get(atk_name)
        if not isinstance(entry, Mapping):
            return False
        ces = entry.get("counterexamples")
        if not isinstance(ces, list) or not ces:
            return False
        for ce in ces:
            if not isinstance(ce, Mapping):
                return False
            ce_type = str(ce.get("type") or "").strip().lower()
            reason = str(ce.get("reason") or "").strip().lower()
            if ce_type in ("incomplete_10h_coverage", "unverified_funding_settlement_slots"):
                saw_coverage = True
            elif not ce_type and (reason.startswith("missing_") or reason == "not_evaluated"):
                continue
            else:
                return False
    return saw_coverage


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
    split_role: str = "selection_dev",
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
    if isinstance(payload, Mapping):
        declared_split = str(payload.get("split_role") or payload.get("split") or "").strip().lower()
        if declared_split:
            is_holdout_payload = declared_split in ("holdout", "sealed_holdout", "holdout_vault")
            if is_holdout_payload and split_role != "sealed_holdout":
                raise RunnerGateBlockedError(
                    f"payload declares split {declared_split!r}, refusing evaluation under split_role={split_role!r}"
                )
            if not is_holdout_payload and split_role == "sealed_holdout":
                raise RunnerGateBlockedError(
                    f"payload declares split {declared_split!r}, refusing evaluation under split_role='sealed_holdout'"
                )
    markout_payload = json.loads(mk_path.read_text(encoding="utf-8")) if mk_path is not None else None
    param_payload = json.loads(pg_path.read_text(encoding="utf-8")) if pg_path is not None else None
    degraded_payload = json.loads(dg_path.read_text(encoding="utf-8")) if dg_path is not None else None

    cfg = thresholds or BreakerThresholds()

    # Stage 3: Adversarial 5-attack Breaker
    try:
        breaker_report = run_breaker_suite(
            payload,
            param_neighborhood=param_payload,
            latency_cohorts=degraded_payload,
            arm=arm,
            suite=suite,
            split_role=split_role,
            thresholds=cfg,
            track=resolve_track_badge(payload, track)["track_id"],
        )
    except ValueError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc

    out_path.mkdir(parents=True, exist_ok=True)
    breaker_file = out_path / "breaker_report.json"
    breaker_file.write_text(
        json.dumps(breaker_report, indent=2, sort_keys=True, allow_nan=False) + "\n",
        encoding="utf-8",
    )

    # Stage 4: Institutional TearSheet (JSON + zero-CDN HTML)
    try:
        tearsheet = generate_tearsheet(
            payload,
            markout_payload=markout_payload,
            breaker_payload=breaker_report,
            track=track,
            arm=arm,
            suite=suite,
            split_role=split_role,
            initial_capital=cfg.initial_capital_usd,
            hac_max_lag=hac_max_lag,
            bootstrap_block_len=bootstrap_block_len,
            bootstrap_n=bootstrap_n,
            bootstrap_seed=bootstrap_seed,
            env=env,
        )
    except ValueError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc
    tearsheet_json = out_path / "tearsheet.json"
    tearsheet_html = out_path / "tearsheet.html"
    input_sha256 = _sha256_file(in_path)
    tearsheet["input_sha256"] = input_sha256

    # Stage 5: Provenance manifest + optional append-only inventory record
    observed_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    verdict = str(breaker_report["verdict"])
    cov_flag = tearsheet.get("coverage_sufficient_10h")
    coverage_ok = cov_flag is True
    terminal_ok = tearsheet["coverage_evidence"]["terminal_confirmed_all_windows"]
    capacity = breaker_report.get("capacity_evidence")
    if capacity and capacity["execution_feasible"] is False:
        recommended_status = "REJECTED_EXECUTION_CAPACITY"
    elif verdict == "BREAKER_KILLED":
        if _is_missing_evidence_only_kill(breaker_report):
            recommended_status = "INCOMPLETE_EVIDENCE"
        elif _is_coverage_only_kill(breaker_report):
            recommended_status = "REJECTED_INCOMPLETE_COVERAGE"
        else:
            recommended_status = "DEAD"
    elif not coverage_ok or breaker_report["summary"]["funding_evidence_complete"] is False:
        recommended_status = "REJECTED_INCOMPLETE_COVERAGE"
    elif (not terminal_ok or breaker_report["not_evaluated_attacks"]
          or (capacity and capacity["execution_feasible"] is None)):
        recommended_status = "INCOMPLETE_EVIDENCE"
    else:
        recommended_status = "CANDIDATE"
    formatted_reason = _format_kill_reason(breaker_report)
    if recommended_status == "REJECTED_EXECUTION_CAPACITY":
        kill_reason = "infeasible_execution_capacity"
    elif recommended_status in ("DEAD", "INCOMPLETE_EVIDENCE"):
        kill_reason = formatted_reason or (
            "missing_terminal_evidence" if not terminal_ok
            else "missing_breaker_or_execution_evidence"
        )
    elif recommended_status == "REJECTED_INCOMPLETE_COVERAGE":
        if not coverage_ok:
            kill_reason = (
                f"incomplete_10h_coverage; {formatted_reason}"
                if (verdict == "BREAKER_KILLED" and formatted_reason)
                else "incomplete_10h_coverage"
            )
        else:
            kill_reason = formatted_reason or "unverified_funding_settlement_slots"
    else:
        kill_reason = ""
    tearsheet["recommended_status"] = recommended_status
    tearsheet["kill_reason"] = kill_reason
    tearsheet["capacity_evidence"] = capacity
    write_tearsheet(tearsheet, output_json=tearsheet_json, output_html=tearsheet_html)
    evidence_sha256 = _sha256_file(tearsheet_json)
    m_cum_env = _parse_positive_int_env("ALEPH_MCUM_TRIALS", env=env)
    ts_summary = tearsheet.get("summary") or {}
    m_cum_effective = ts_summary.get("dsr_effective_trials", max(1, m_cum_env) if m_cum_env else 1)

    manifest: dict[str, Any] = {
        "schema": "alephtx_quant_research_run_v1",
        "observed_utc": observed_utc,
        "strategy_family": gate_decision["family"],
        "track": tearsheet["track_badge"]["track_id"],
        "suite": suite,
        "arm": tearsheet.get("selected_arm"),
        "split_role": split_role,
        "decision_unit": tearsheet.get("decision_unit"),
        "coverage_sufficient_10h": tearsheet.get("coverage_sufficient_10h"),
        "m_cum_effective": m_cum_effective,
        "m_cum_env_applied": m_cum_env,
        "dead_gate": gate_decision,
        "breaker_verdict": verdict,
        "recommended_status": recommended_status,
        "capacity_evidence": capacity,
        "kill_reason": kill_reason,
        "input_sha256": input_sha256,
        "evidence_sha256": evidence_sha256,
        "summary": {
            "window_count": tearsheet["window_count"],
            "total_pnl_usd": tearsheet["risk"]["total_pnl_usd"],
            "total_traded_notional_usd": tearsheet["cost_breakeven"]["total_traded_notional_usd"],
            "breakeven_extra_bps": tearsheet["cost_breakeven"]["breakeven_extra_bps"],
            "hac_t_stat": (tearsheet["statistics"]["hac"] or {}).get("hac_t_stat"),
            "bootstrap_mean_ci95_lower": (tearsheet["statistics"]["bootstrap"] or {}).get("mean_ci95_lower"),
            "dsr_effective_trials": m_cum_effective,
            "m_cum_effective": m_cum_effective,
            "m_cum_env_applied": m_cum_env,
            "decision_unit": tearsheet.get("decision_unit"),
            "coverage_sufficient_10h": tearsheet.get("coverage_sufficient_10h"),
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
            "split_role": split_role,
            "m_cum_effective": m_cum_effective,
            "reopen_reason": (reopen_reason or "").strip(),
        }
        with rec_path.open("a+", encoding="utf-8") as handle:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
            try:
                try:
                    assert_hypothesis_allowed(
                        family,
                        reopen_reason=reopen_reason,
                        inventory_path=rec_path,
                    )
                except DeadHypothesisError as exc:
                    raise RunnerGateBlockedError(str(exc)) from exc
                handle.write(json.dumps(record, sort_keys=True, allow_nan=False) + "\n")
                handle.flush()
            finally:
                fcntl.flock(handle.fileno(), fcntl.LOCK_UN)

    return manifest


def _resolve_cross_venue_bin(explicit: Path | str | None = None) -> Path:
    if explicit is not None:
        p = Path(explicit)
        if not p.is_file():
            raise FileNotFoundError(f"cross_venue binary not found at {p}")
        return p
    target_env = os.environ.get("CARGO_TARGET_DIR", "").strip()
    target_root = (
        (Path(target_env) if Path(target_env).is_absolute() else REPO_ROOT / target_env)
        if target_env
        else (REPO_ROOT / "target")
    )
    for profile in ("release", "debug"):
        cand = target_root / profile / "cross_venue"
        if cand.is_file():
            return cand
    raise FileNotFoundError(
        f"cross_venue binary not found under {target_root}/{{release,debug}}/cross_venue"
    )


def _extract_referenced_paths(config_obj: Any) -> list[str]:
    paths: list[str] = []
    if isinstance(config_obj, dict):
        for key, val in config_obj.items():
            if key in ("tape_path", "config_path", "input_path", "path") and isinstance(val, str):
                paths.append(val)
            else:
                paths.extend(_extract_referenced_paths(val))
    elif isinstance(config_obj, list):
        for item in config_obj:
            paths.extend(_extract_referenced_paths(item))
    return paths


def run_closed_loop_research_pipeline(
    *,
    family: str,
    replay_suite_config: Path | str,
    out_dir: Path | str,
    cross_venue_bin: Path | str | None = None,
    replay_subcommand: str = PORTFOLIO_REPLAY_SUBCOMMAND,
    reopen_reason: str | None = None,
    inventory_path: Path | str | None = None,
    record_inventory_path: Path | str | None = None,
    markout_path: Path | str | None = None,
    param_grid_path: Path | str | None = None,
    degraded_path: Path | str | None = None,
    suite: str | None = None,
    arm: str | None = None,
    track: str | None = None,
    split_role: str = "selection_dev",
    thresholds: BreakerThresholds | None = None,
    hac_max_lag: int | None = None,
    bootstrap_block_len: float = 4.0,
    bootstrap_n: int = 2000,
    bootstrap_seed: int = 42,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Invoke compiled Rust replay binary from config/tape inputs and run full 5-stage evaluation."""
    cfg_path = Path(replay_suite_config)
    out_path = Path(out_dir)

    # Check outer paths BEFORE reading cfg_path, then validate nested references against cwd & cfg parent.
    outer_paths: list[Path | str | None] = [cfg_path, markout_path, param_grid_path, degraded_path]
    check_sealed_holdout_paths(outer_paths, env=env)
    if cfg_path.is_file():
        try:
            cfg_obj = json.loads(cfg_path.read_text(encoding="utf-8"))
            ref_paths: list[Path | str | None] = []
            for raw_ref in _extract_referenced_paths(cfg_obj):
                ref_paths.append(raw_ref)
                ref_p = Path(raw_ref)
                if not ref_p.is_absolute():
                    ref_paths.append(cfg_path.parent / ref_p)
                    ref_paths.append(Path.cwd() / ref_p)
            if ref_paths:
                check_sealed_holdout_paths(ref_paths, env=env)
        except json.JSONDecodeError:
            pass

    try:
        assert_hypothesis_allowed(
            family,
            reopen_reason=reopen_reason,
            inventory_path=inventory_path,
        )
    except DeadHypothesisError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc

    bin_path = _resolve_cross_venue_bin(cross_venue_bin)
    proc = subprocess.run(
        [str(bin_path), replay_subcommand, str(cfg_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"{bin_path.name} {replay_subcommand} failed (rc={proc.returncode}): {proc.stderr.strip()}"
        )

    out_path.mkdir(parents=True, exist_ok=True)
    raw_report_path = out_path / "rust_replay_raw.json"
    raw_report_path.write_text(proc.stdout, encoding="utf-8")

    manifest = run_research_pipeline(
        family=family,
        input_path=raw_report_path,
        out_dir=out_path,
        reopen_reason=reopen_reason,
        inventory_path=inventory_path,
        record_inventory_path=record_inventory_path,
        markout_path=markout_path,
        param_grid_path=param_grid_path,
        degraded_path=degraded_path,
        suite=suite,
        arm=arm,
        track=track,
        split_role=split_role,
        thresholds=thresholds,
        hac_max_lag=hac_max_lag,
        bootstrap_block_len=bootstrap_block_len,
        bootstrap_n=bootstrap_n,
        bootstrap_seed=bootstrap_seed,
        env=env,
    )
    manifest["closed_loop"] = {
        "replay_suite_config": str(cfg_path),
        "replay_suite_config_sha256": _sha256_file(cfg_path),
        "replay_subcommand": replay_subcommand,
        "binary_path": str(bin_path),
        "binary_sha256": _sha256_file(bin_path),
    }
    (out_path / "run_manifest.json").write_text(
        json.dumps(manifest, indent=2, sort_keys=True, allow_nan=False) + "\n",
        encoding="utf-8",
    )
    return manifest


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--family",
        required=True,
        help="Hypothesis family identifier checked against dead-hypothesis gate",
    )
    source_group = parser.add_mutually_exclusive_group(required=True)
    source_group.add_argument("--input", type=Path, help="Primary strategy JSON report")
    source_group.add_argument(
        "--replay-suite-config",
        type=Path,
        help="Closed-loop mode: portfolio replay manifest with per-symbol config and tape paths",
    )
    parser.add_argument("--cross-venue-bin", type=Path, default=None, help="Explicit `cross_venue` binary path")
    parser.add_argument(
        "--replay-subcommand",
        default=PORTFOLIO_REPLAY_SUBCOMMAND,
        help="Rust `cross_venue` subcommand used with --replay-suite-config",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        required=True,
        help="Directory to write breaker/tearsheet/manifest artifacts",
    )
    parser.add_argument(
        "--reopen-reason",
        default=None,
        help="Explicit structural change reason if reopening a killed family",
    )
    parser.add_argument("--inventory", type=Path, default=None, help="Optional inventory NDJSON override")
    parser.add_argument(
        "--record-inventory",
        type=Path,
        default=None,
        help="Optional NDJSON ledger path to append result record",
    )
    parser.add_argument(
        "--split-role",
        choices=SPLIT_ROLES,
        default="selection_dev",
        help="Dataset split role; selection_dev records to DEFAULT_INVENTORY_PATH unless --no-record-inventory is set",
    )
    parser.add_argument(
        "--no-record-inventory",
        action="store_true",
        help="Disable default methodology inventory recording when --split-role=selection_dev",
    )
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
    record_inventory_path = args.record_inventory
    if (
        args.split_role == "selection_dev"
        and record_inventory_path is None
        and not args.no_record_inventory
    ):
        record_inventory_path = DEFAULT_INVENTORY_PATH

    try:
        if args.replay_suite_config is not None:
            manifest = run_closed_loop_research_pipeline(
                family=args.family,
                replay_suite_config=args.replay_suite_config,
                out_dir=args.out_dir,
                cross_venue_bin=args.cross_venue_bin,
                replay_subcommand=args.replay_subcommand,
                reopen_reason=args.reopen_reason,
                inventory_path=args.inventory,
                record_inventory_path=record_inventory_path,
                markout_path=args.markout,
                param_grid_path=args.param_grid,
                degraded_path=args.degraded,
                suite=args.suite,
                arm=args.arm,
                track=args.track,
                split_role=args.split_role,
                thresholds=thresholds,
                hac_max_lag=args.hac_max_lag,
                bootstrap_block_len=args.bootstrap_block_len,
                bootstrap_n=args.bootstrap_n,
                bootstrap_seed=args.bootstrap_seed,
            )
        else:
            manifest = run_research_pipeline(
                family=args.family,
                input_path=args.input,
                out_dir=args.out_dir,
                reopen_reason=args.reopen_reason,
                inventory_path=args.inventory,
                record_inventory_path=record_inventory_path,
                markout_path=args.markout,
                param_grid_path=args.param_grid,
                degraded_path=args.degraded,
                suite=args.suite,
                arm=args.arm,
                track=args.track,
                split_role=args.split_role,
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
