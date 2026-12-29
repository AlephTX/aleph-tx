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
import math
import os
import subprocess
import sys
from dataclasses import asdict
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from dead_hypothesis_gate import (  # noqa: E402
    DEFAULT_INVENTORY_REL,
    DeadHypothesisError,
    _resolve_inventory_path,
    assert_hypothesis_allowed,
)
from lakehouse_grid import assert_no_sealed_reference  # noqa: E402
from purged_cv import (  # noqa: E402
    CombinatorialPurgedCV,
    PurgedKFold,
    PurgedSplit,
    verify_split_isolation,
)
from quant_breaker_suite import BreakerThresholds, run_breaker_suite  # noqa: E402
from quant_tearsheet import (  # noqa: E402
    estimate_trial_count,
    generate_tearsheet,
    resolve_track_badge,
    resolve_trial_suite,
    unique_fields,
    unwrap_v5b_suite,
    write_tearsheet,
)
from quant_trial_ledger import TrialAttempt, TrialLedgerError, fingerprint, trial_attempt  # noqa: E402

GATE_BLOCKED_EXIT = 2
PORTFOLIO_REPLAY_SUBCOMMAND = "basis-portfolio-replay"
DEFAULT_INVENTORY_PATH = REPO_ROOT / DEFAULT_INVENTORY_REL
SPLIT_ROLES = ("selection_dev", "diagnostic", "sealed_holdout")
CV_MODES = ("none", "purged_kfold", "cpcv")
DEFAULT_SYNTHETIC_WINDOW_MS = 36_000_000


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
    except ValueError as exc:
        raise RunnerGateBlockedError("invalid cumulative trial floor") from exc
    if val <= 0:
        raise RunnerGateBlockedError("invalid cumulative trial floor")
    return val


class RunnerGateBlockedError(RuntimeError):
    """Raised when sealed holdout isolation or dead-hypothesis gate blocks a run."""


def _unique_fields(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    try:
        return unique_fields(pairs)
    except ValueError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc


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


def _evidence_rejection(breaker_report: Mapping[str, Any]) -> tuple[str, list[str]] | None:
    """Classify missing experiments and missing coverage before recording a strategy as dead."""
    attacks = breaker_report.get("attacks")
    killed = breaker_report.get("killed_attacks") or []
    if not killed or not isinstance(attacks, Mapping):
        return None
    coverage_reasons = {
        "incomplete_10h_coverage", "unverified_funding_settlement_slots", "missing_funding_slot_audit",
        "incomplete_neighbor_funding", "incomplete_latency_cohort_funding",
    }
    missing_coverage = []
    for name in killed:
        attack = attacks.get(name)
        examples = attack.get("counterexamples") if isinstance(attack, Mapping) else None
        if not isinstance(examples, list) or not examples:
            return None
        for example in examples:
            if not isinstance(example, Mapping):
                return None
            reason = str(example.get("type") or example.get("reason") or "")
            if reason in coverage_reasons:
                if reason not in missing_coverage:
                    missing_coverage.append(reason)
            elif not (reason.startswith("missing_") or reason == "not_evaluated"):
                return None
    status = "REJECTED_INCOMPLETE_COVERAGE" if missing_coverage else "INCOMPLETE_EVIDENCE"
    return status, missing_coverage


def _finite_float(value: Any) -> float | None:
    if isinstance(value, bool) or value is None:
        return None
    try:
        parsed = float(value)
    except (TypeError, ValueError):
        return None
    return parsed if math.isfinite(parsed) else None


def _strict_int(value: Any) -> int | None:
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and math.isfinite(value) and value.is_integer():
        return int(value)
    return None


def _extract_window_return(row: Mapping[str, Any]) -> float | None:
    funding = row.get("funding_attribution")
    if isinstance(funding, Mapping):
        with_funding = _finite_float(funding.get("net_cash_with_realized_funding_usd"))
        if with_funding is not None:
            return with_funding
    for key in (
        "net_cash_with_realized_funding_usd",
        "net_cash_usd",
        "portfolio_net_cash_usd",
        "net_usd",
        "mtm_net_usd",
        "pnl_usd",
        "pnl",
        "return",
        "value",
        "net",
    ):
        val = _finite_float(row.get(key))
        if val is not None:
            return val
    return None


def _extract_interval_pair(row: Mapping[str, Any]) -> tuple[int, int] | None:
    start_ms: int | None = None
    for key in ("event_start_ms", "eval_start_ms", "first_frame_ms", "start_ms"):
        start_ms = _strict_int(row.get(key))
        if start_ms is not None:
            break
    end_ms: int | None = None
    for key in ("label_end_ms", "eval_end_ms", "last_frame_ms", "end_ms"):
        end_ms = _strict_int(row.get(key))
        if end_ms is not None:
            break
    if start_ms is not None and end_ms is None:
        dur = _strict_int(row.get("eval_duration_ms"))
        if dur is not None and dur >= 0:
            end_ms = start_ms + dur
    if start_ms is None or end_ms is None:
        return None
    if end_ms < start_ms:
        raise ValueError(f"invalid sample interval: end_ms ({end_ms}) < start_ms ({start_ms})")
    return (start_ms, end_ms)


def _extract_candidate_matrix(payload: Mapping[str, Any], expected_len: int) -> dict[str, list[float]] | None:
    key_name: str | None = None
    raw: Any = None
    for candidate_key in ("candidate_matrix", "trials"):
        if candidate_key in payload and payload[candidate_key] is not None:
            key_name = candidate_key
            raw = payload[candidate_key]
            break
    if key_name is None:
        return None
    if not isinstance(raw, Mapping):
        raise ValueError(f"{key_name} must be a JSON object mapping strategy names to return lists")
    if len(raw) < 2:
        raise ValueError(f"{key_name} requires at least 2 strategy arms for PBO, got {len(raw)}")
    matrix: dict[str, list[float]] = {}
    for name, series in raw.items():
        if not isinstance(series, list) or len(series) != expected_len:
            raise ValueError(
                f"{key_name}[{name!r}] must be a list of length {expected_len}, "
                f"got {type(series).__name__} of length {len(series) if isinstance(series, list) else 'n/a'}"
            )
        parsed_arm: list[float] = []
        for idx, item in enumerate(series):
            val = _finite_float(item)
            if val is None:
                raise ValueError(f"{key_name}[{name!r}][{idx}] is not a finite number: {item!r}")
            parsed_arm.append(val)
        matrix[str(name)] = parsed_arm
    return matrix


def _extract_cv_inputs(
    payload: Any,
    *,
    arm: str | None = None,
    suite: str | None = None,
) -> tuple[list[tuple[int, int]], list[float], dict[str, list[float]] | None, str]:
    unwrapped, _, _ = unwrap_v5b_suite(payload, suite=suite, arm=arm)
    if not isinstance(unwrapped, Mapping):
        raise ValueError("purged_cv requires a JSON object payload with cv_samples, intervals, or windows")

    intervals: list[tuple[int, int]] = []
    returns: list[float] = []
    interval_source = "payload"

    if isinstance(unwrapped.get("cv_samples"), list) and unwrapped["cv_samples"]:
        for idx, item in enumerate(unwrapped["cv_samples"]):
            if not isinstance(item, Mapping):
                raise ValueError(f"cv_samples[{idx}] must be an object")
            pair = _extract_interval_pair(item)
            if pair is None:
                raise ValueError(f"cv_samples[{idx}] missing valid start/end timestamps")
            ret = _extract_window_return(item)
            if ret is None:
                raise ValueError(f"cv_samples[{idx}] missing finite return/PnL value")
            intervals.append(pair)
            returns.append(ret)
    elif isinstance(unwrapped.get("intervals"), list) and unwrapped["intervals"]:
        raw_intervals = unwrapped["intervals"]
        raw_returns = unwrapped.get("returns")
        if not isinstance(raw_returns, list):
            raw_returns = unwrapped.get("period_pnl")
        if not isinstance(raw_returns, list) or len(raw_returns) != len(raw_intervals):
            raise ValueError("payload `intervals` requires matching-length `returns` or `period_pnl` list")
        for idx, (raw_iv, raw_ret) in enumerate(zip(raw_intervals, raw_returns, strict=True)):
            if not isinstance(raw_iv, (list, tuple)) or len(raw_iv) != 2:
                raise ValueError(f"intervals[{idx}] must be a 2-element [start_ms, end_ms] pair")
            s_ms = _strict_int(raw_iv[0])
            e_ms = _strict_int(raw_iv[1])
            ret = _finite_float(raw_ret)
            if s_ms is None or e_ms is None or e_ms < s_ms:
                raise ValueError(f"intervals[{idx}] has invalid timestamps: {raw_iv!r}")
            if ret is None:
                raise ValueError(f"returns[{idx}] is not a finite number")
            intervals.append((s_ms, e_ms))
            returns.append(ret)
    elif isinstance(unwrapped.get("windows"), list) and unwrapped["windows"]:
        raw_windows = unwrapped["windows"]
        parsed_pairs: list[tuple[int, int] | None] = []
        for idx, win in enumerate(raw_windows):
            if not isinstance(win, Mapping):
                raise ValueError(f"windows[{idx}] must be an object")
            ret = _extract_window_return(win)
            if ret is None:
                raise ValueError(f"windows[{idx}] missing finite return/PnL value")
            returns.append(ret)
            parsed_pairs.append(_extract_interval_pair(win))
        if all(pair is not None for pair in parsed_pairs):
            intervals = [pair for pair in parsed_pairs if pair is not None]
        elif any(pair is not None for pair in parsed_pairs):
            raise ValueError(
                "windows contains partially populated timestamps; provide valid start/end timestamps for all windows"
            )
        else:
            interval_source = "synthetic_ordinal"
            intervals = [
                (idx * DEFAULT_SYNTHETIC_WINDOW_MS, (idx + 1) * DEFAULT_SYNTHETIC_WINDOW_MS - 1)
                for idx in range(len(returns))
            ]
    else:
        raise ValueError("purged_cv requires `cv_samples`, `intervals`+`returns`, or `windows` in payload")

    candidate_matrix = _extract_candidate_matrix(unwrapped, len(intervals))
    return intervals, returns, candidate_matrix, interval_source


def _series_stats(values: Sequence[float]) -> tuple[float | None, float | None, float]:
    if not values:
        return None, None, 0.0
    mean = math.fsum(values) / len(values)
    sharpe: float | None = None
    if len(values) >= 2:
        var = math.fsum((x - mean) ** 2 for x in values) / (len(values) - 1)
        std = math.sqrt(max(0.0, var))
        if std > 1e-12:
            sharpe = mean / std
            score = sharpe
        else:
            # Keep ranking units homogeneous with dimensionless Sharpe on >=2-sample folds.
            score = math.copysign(1e12, mean) if abs(mean) > 1e-12 else 0.0
    else:
        score = mean
    return mean, sharpe, score


def _compute_cpcv_pbo(
    splits: Sequence[PurgedSplit],
    candidate_matrix: Mapping[str, Sequence[float]],
) -> dict[str, Any] | None:
    names = sorted(candidate_matrix.keys())
    m = len(names)
    if m < 2:
        return None

    logits: list[tuple[float, float]] = []
    oos_nonpos = 0.0
    tied_splits = 0
    evaluated_splits = 0
    skipped_splits = 0

    for sp in splits:
        if not sp.train_indices or not sp.test_indices:
            raise ValueError(
                f"CPCV split {sp.split_id} has empty fold "
                f"(train={len(sp.train_indices)}, test={len(sp.test_indices)})"
            )
        is_scores: dict[str, float] = {}
        oos_scores: dict[str, float] = {}
        for name in names:
            series = candidate_matrix[name]
            _, _, is_scores[name] = _series_stats([series[i] for i in sp.train_indices])
            _, _, oos_scores[name] = _series_stats([series[i] for i in sp.test_indices])

        best_is = max(is_scores.values())
        winners = [name for name in names if is_scores[name] == best_is]
        if len(winners) > 1:
            tied_splits += 1
        weight = 1.0 / len(winners)
        for winner in winners:
            score = oos_scores[winner]
            if score <= 0.0:
                oos_nonpos += weight
            lower = sum(other < score for other in oos_scores.values())
            tied = sum(other == score for other in oos_scores.values())
            rel_rank = (lower + (tied + 1.0) / 2.0) / (m + 1.0)
            logits.append((math.log(rel_rank / (1.0 - rel_rank)), weight))
        evaluated_splits += 1

    if evaluated_splits == 0:
        return None

    pbo = (
        math.fsum(
            (0.5 * w if abs(value) <= 1e-12 else (w if value < 0.0 else 0.0))
            for value, w in logits
        )
        / evaluated_splits
    )
    cumulative = 0.0
    median_logit = 0.0
    for value, weight in sorted(logits):
        median_logit = value
        cumulative += weight
        if cumulative >= evaluated_splits / 2.0:
            break
    return {
        "strategies": m,
        "evaluated_splits": evaluated_splits,
        "skipped_splits": skipped_splits,
        "pbo": round(pbo, 6),
        "prob_is_winner_oos_nonpositive": round(oos_nonpos / evaluated_splits, 6),
        "median_logit": round(median_logit, 6),
        "in_sample_tied_splits": tied_splits,
    }


def evaluate_purged_cv(
    payload: Any,
    *,
    cv_mode: str,
    cv_splits: int = 5,
    cv_groups: int = 6,
    cv_test_groups: int = 2,
    cv_embargo_ms: int = 0,
    arm: str | None = None,
    suite: str | None = None,
) -> dict[str, Any]:
    """Run PurgedKFold or CombinatorialPurgedCV with strict isolation checks and optional CPCV PBO."""
    if cv_mode not in ("purged_kfold", "cpcv"):
        raise ValueError(f"unsupported cv_mode {cv_mode!r}; expected 'purged_kfold' or 'cpcv'")
    if cv_embargo_ms < 0:
        raise ValueError(f"cv_embargo_ms must be >= 0, got {cv_embargo_ms}")

    intervals, returns, candidate_matrix, interval_source = _extract_cv_inputs(payload, arm=arm, suite=suite)
    if interval_source == "synthetic_ordinal" and cv_embargo_ms > 0:
        raise ValueError(
            "cv_embargo_ms > 0 is invalid with synthetic_ordinal windows; "
            "provide explicit timestamps via cv_samples, intervals, or window start/end ms"
        )
    params: dict[str, Any]
    if cv_mode == "purged_kfold":
        cv = PurgedKFold(n_splits=cv_splits, embargo_ms=cv_embargo_ms)
        splits = list(cv.split_detailed(intervals))
        params = {"n_splits": cv.n_splits, "embargo_ms": cv.embargo_ms}
    else:
        cpcv = CombinatorialPurgedCV(
            n_groups=cv_groups,
            n_test_groups=cv_test_groups,
            embargo_ms=cv_embargo_ms,
        )
        splits = list(cpcv.split_detailed(intervals))
        params = {
            "n_groups": cpcv.n_groups,
            "n_test_groups": cpcv.n_test_groups,
            "n_paths": cpcv.n_paths,
            "embargo_ms": cpcv.embargo_ms,
        }

    folds: list[dict[str, Any]] = []
    oos_sums: list[float] = []
    oos_means: list[float] = []
    for sp in splits:
        if not sp.train_indices or not sp.test_indices:
            raise ValueError(
                f"purged_cv split {sp.split_id} has empty fold "
                f"(train={len(sp.train_indices)}, test={len(sp.test_indices)}); "
                "reduce cv_embargo_ms or label horizon overlap"
            )
        verify_split_isolation(intervals, sp.train_indices, sp.test_indices, embargo_ms=cv_embargo_ms)
        train_vals = [returns[i] for i in sp.train_indices]
        test_vals = [returns[i] for i in sp.test_indices]
        train_sum = math.fsum(train_vals)
        oos_sum = math.fsum(test_vals)
        train_mean, _, _ = _series_stats(train_vals)
        oos_mean, oos_sharpe, _ = _series_stats(test_vals)
        oos_sums.append(oos_sum)
        if oos_mean is not None:
            oos_means.append(oos_mean)
        folds.append(
            {
                "split_id": sp.split_id,
                "test_groups": list(sp.test_groups),
                "train_count": len(sp.train_indices),
                "test_count": len(sp.test_indices),
                "purged_count": sp.purged_count,
                "embargoed_count": sp.embargoed_count,
                "train_sum": round(train_sum, 6),
                "train_mean": round(train_mean, 6) if train_mean is not None else None,
                "oos_sum": round(oos_sum, 6),
                "oos_mean": round(oos_mean, 6) if oos_mean is not None else None,
                "oos_sharpe": round(oos_sharpe, 6) if oos_sharpe is not None else None,
                "oos_positive": oos_sum > 0.0,
            }
        )

    cpcv_pbo = (
        _compute_cpcv_pbo(splits, candidate_matrix)
        if (cv_mode == "cpcv" and candidate_matrix is not None)
        else None
    )
    pos_count = sum(1 for val in oos_sums if val > 0.0)
    return {
        "schema": "alephtx_purged_cv_v1",
        "mode": cv_mode,
        "embargo_ms": int(cv_embargo_ms),
        "interval_source": interval_source,
        "n_samples": len(intervals),
        "n_splits": len(splits),
        "isolation_verified": True,
        "params": params,
        "summary": {
            "total_purged": sum(sp.purged_count for sp in splits),
            "total_embargoed": sum(sp.embargoed_count for sp in splits),
            "min_train_count": min((len(sp.train_indices) for sp in splits), default=0),
            "mean_oos_sum": round(math.fsum(oos_sums) / len(oos_sums), 6) if oos_sums else None,
            "mean_oos_mean": round(math.fsum(oos_means) / len(oos_means), 6) if oos_means else None,
            "positive_oos_fraction": round(pos_count / len(oos_sums), 6) if oos_sums else None,
        },
        "cpcv_pbo": cpcv_pbo,
        "folds": folds,
    }


def _check_family(
    family: str, reopen_reason: str | None, inventory: Path | str | None, record_inventory: Path | str | None,
) -> dict[str, Any]:
    try:
        for ref in (inventory or DEFAULT_INVENTORY_PATH, record_inventory):
            if ref is not None:
                path = Path(ref)
                assert_no_sealed_reference([path, path.resolve()])
        decision = assert_hypothesis_allowed(family, reopen_reason=reopen_reason, inventory_path=inventory)
        if record_inventory is not None and inventory != record_inventory:
            assert_hypothesis_allowed(family, reopen_reason=reopen_reason, inventory_path=record_inventory)
        return decision
    except DeadHypothesisError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc
    except ValueError as exc:
        raise RunnerGateBlockedError("invalid research inventory reference") from exc


def _check_declared_splits(block: Any, role: str) -> None:
    """A diagnostic series cannot be relabelled through a wrapper or the CLI default."""
    if isinstance(block, list):
        for row in block:
            _check_declared_splits(row, role)
        return
    if not isinstance(block, Mapping):
        return
    for key in ("split_role", "split"):
        if key not in block:
            continue
        declared = str(block[key]).strip().lower()
        holdout = declared in ("holdout", "sealed_holdout", "holdout_vault")
        if holdout != (role == "sealed_holdout") or (role == "selection_dev" and declared != role):
            raise RunnerGateBlockedError(f"payload declares split incompatible with split_role={role!r}")
    for key in ("rows", "windows", "by_window"):
        rows = block.get(key)
        if isinstance(rows, Mapping):
            for row in rows.values():
                _check_declared_splits(row, role)
        elif isinstance(rows, list):
            _check_declared_splits(rows, role)
    section = "holdout" if role == "sealed_holdout" else "selection_dev"
    if isinstance(block.get(section), Mapping):
        _check_declared_splits(block[section], role)


def _check_output_paths(
    source: Path, out: Path, inventory: Path | str | None, record: Path | None,
    *optional: Path | None, replay: tuple[str, dict[str, str]] | None,
) -> None:
    # Never overwrite a source or ledger while replacing reports, even via an alias.
    output_names = {"run_manifest.json", "breaker_report.json", "tearsheet.json", "tearsheet.html", "purged_cv.json"}
    inputs = {p.resolve() for p in optional if p is not None}
    if replay is None:
        inputs.add(source.resolve())
    else:
        output_names.add(source.name)
        inputs.add(Path(replay[1]["replay_suite_config"]).resolve())
    outputs = {(out / name).resolve() for name in output_names}
    books = {Path(inventory or DEFAULT_INVENTORY_PATH).resolve()}
    if record is not None:
        books.add(record.resolve())
    journals = {p.with_name(p.name + ".trials.ndjson").resolve() for p in books}
    if (books & journals) or ((inputs | outputs) & (books | journals)) or inputs & outputs:
        raise RunnerGateBlockedError("research evidence, outputs and inventory must use distinct paths")


def _publish_reports(files: Mapping[Path, Path]) -> None:
    # A diagnostic run and a recorded run can share the same output folder.
    directory = os.open(next(iter(files)).parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX)
        _replace_reports(files)
        os.fsync(directory)
    finally:
        os.close(directory)


def _replace_reports(files: Mapping[Path, Path]) -> None:
    """Replace the manifest last. Restore prior files on a failed rename; never rewind the inventory."""
    published: list[tuple[Path, Path | None]] = []
    try:
        for dest, staged in files.items():
            backup = None
            if os.path.lexists(dest):
                backup = staged.with_suffix(".previous")
                os.link(dest, backup, follow_symlinks=False)
            staged.replace(dest)
            published.append((dest, backup))
    except BaseException:
        for dest, backup in reversed(published):
            if backup is not None:
                backup.replace(dest)
            else:
                dest.unlink()
        raise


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
    cv_mode: str = "none",
    cv_splits: int = 5,
    cv_groups: int = 6,
    cv_test_groups: int = 2,
    cv_embargo_ms: int = 0,
    env: Mapping[str, str] | None = None,
    _replay: tuple[str, dict[str, str]] | None = None,
) -> dict[str, Any]:
    """Execute all 5 research runner stages and return the provenance manifest."""
    in_path = Path(input_path)
    out_path = Path(out_dir)
    mk_path = Path(markout_path) if markout_path is not None else None
    pg_path = Path(param_grid_path) if param_grid_path is not None else None
    dg_path = Path(degraded_path) if degraded_path is not None else None

    # Stage 1: Sealed holdout guard
    check_sealed_holdout_paths([in_path, mk_path, pg_path, dg_path], env=env)

    rec = Path(record_inventory_path) if record_inventory_path is not None else None
    inventory_path = _resolve_inventory_path(inventory_path)
    _check_output_paths(in_path, out_path, inventory_path, rec, mk_path, pg_path, dg_path, replay=_replay)
    # Stage 2: Dead-hypothesis firewall
    gate_decision = _check_family(family, reopen_reason, inventory_path, record_inventory_path)
    raw = in_path.read_bytes() if _replay is None else _replay[0].encode("utf-8")
    input_sha256 = hashlib.sha256(raw).hexdigest()
    text = raw.decode("utf-8")
    del raw
    payload = json.loads(text, object_pairs_hook=_unique_fields)
    del text
    if split_role not in SPLIT_ROLES:
        raise RunnerGateBlockedError("invalid split role")
    _check_declared_splits(payload, split_role)

    def optional(path: Path | None) -> Any:
        return None if path is None else json.loads(path.read_bytes(), object_pairs_hook=_unique_fields)

    markout_payload, param_payload, degraded_payload = map(optional, (mk_path, pg_path, dg_path))

    if cv_mode not in CV_MODES:
        raise RunnerGateBlockedError(f"invalid cv_mode {cv_mode!r}; expected one of {CV_MODES}")

    cfg = thresholds or BreakerThresholds()

    # Reserve the entire submitted comparison before CV or scoring. A different choice
    # within a frozen matrix is another observation of that batch, not a fresh budget.
    floor = _parse_positive_int_env(env=env)
    count = estimate_trial_count(payload, arm=arm, suite=suite)
    suite = resolve_trial_suite(payload, arm=arm, suite=suite)
    try:
        batch = fingerprint({
            "input_sha256": input_sha256, "family": family.strip().casefold(),
            "trial_count": count, "suite": suite, "track": track, "split_role": split_role,
            "arm": arm if count == 1 else None,
            "thresholds": asdict(cfg), "markout": markout_payload,
            "parameters": param_payload, "degraded": degraded_payload,
            "cv": [cv_mode, cv_splits, cv_groups, cv_test_groups, cv_embargo_ms],
            "statistics": [hac_max_lag, bootstrap_block_len, bootstrap_n, bootstrap_seed],
            "replay": _replay[1] if _replay is not None else None,
        })
    except (ValueError, OverflowError) as exc:
        raise RunnerGateBlockedError("non-finite research inputs") from exc
    selection = fingerprint([batch, arm])
    try:
        with trial_attempt(rec, batch=batch, count=count, floor=floor, selection=selection) as attempt:
            try:
                selected, siblings, _ = unwrap_v5b_suite(payload, suite=suite, arm=arm)
            except ValueError as exc:
                raise RunnerGateBlockedError(str(exc)) from exc
            if siblings is not None:
                for series in siblings.values():
                    _check_declared_splits(series, split_role)
            elif selected is not payload:
                _check_declared_splits(selected, split_role)
            scoring_env = dict(os.environ if env is None else env)
            if rec is not None or count > 1:
                scoring_env["ALEPH_MCUM_TRIALS"] = str(attempt.accounting["cumulative_trials"])
            purged_cv_report: dict[str, Any] | None = None
            if cv_mode != "none":
                try:
                    purged_cv_report = evaluate_purged_cv(
                        payload,
                        cv_mode=cv_mode,
                        cv_splits=cv_splits,
                        cv_groups=cv_groups,
                        cv_test_groups=cv_test_groups,
                        cv_embargo_ms=cv_embargo_ms,
                        arm=arm,
                        suite=suite,
                    )
                except (ValueError, AssertionError) as exc:
                    raise RunnerGateBlockedError(f"purged_cv failed: {exc}") from exc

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
                    env=scoring_env,
                )
            except ValueError as exc:
                raise RunnerGateBlockedError(str(exc)) from exc
            return _adjudicate_research(
                tearsheet, breaker_report, purged_cv_report, attempt, gate_decision,
                in_path=in_path, out_path=out_path, input_sha256=input_sha256,
                family=family, suite=suite, split_role=split_role, strict=cfg.strict,
                m_cum_env=_parse_positive_int_env(env=scoring_env),
                inventory_path=inventory_path, record_inventory_path=record_inventory_path,
                reopen_reason=reopen_reason, _replay=_replay,
            )
    except TrialLedgerError as exc:
        raise RunnerGateBlockedError(str(exc)) from exc


def _adjudicate_research(
    tearsheet: dict[str, Any],
    breaker_report: dict[str, Any],
    purged_cv_report: dict[str, Any] | None,
    attempt: TrialAttempt,
    gate_decision: dict[str, Any],
    *,
    in_path: Path,
    out_path: Path,
    input_sha256: str,
    family: str,
    suite: str | None,
    split_role: str,
    strict: bool,
    m_cum_env: int | None,
    inventory_path: Path | str | None,
    record_inventory_path: Path | str | None,
    reopen_reason: str | None,
    _replay: tuple[str, dict[str, str]] | None,
) -> dict[str, Any]:
    tearsheet["input_sha256"] = input_sha256

    # Stage 5: Provenance manifest + optional append-only inventory record
    observed_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    verdict = str(breaker_report["verdict"])
    cov_flag = tearsheet.get("coverage_sufficient_10h")
    coverage_ok = cov_flag is True
    terminal_ok = tearsheet["coverage_evidence"]["terminal_confirmed_all_windows"]
    capacity = breaker_report.get("capacity_evidence")
    rejection = _evidence_rejection(breaker_report) if verdict == "BREAKER_KILLED" else None
    if capacity and capacity["execution_feasible"] is False:
        recommended_status = "REJECTED_EXECUTION_CAPACITY"
    elif verdict == "BREAKER_KILLED":
        recommended_status = rejection[0] if rejection else "DEAD"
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
            kill_reason = ", ".join(rejection[1]) if rejection else "unverified_funding_settlement_slots"
    else:
        kill_reason = ""
    tearsheet["statistical_verdict"] = {
        "status": tearsheet["recommended_status"],
        "reasons": tearsheet["verdict_reasons"],
    }
    tearsheet["recommended_status"] = recommended_status
    tearsheet["verdict_reasons"] = [kill_reason] if kill_reason else []
    tearsheet["kill_reason"] = kill_reason
    tearsheet["capacity_evidence"] = capacity
    binding = tearsheet["selection_binding"]
    if binding["trial_count"] != attempt.accounting["trial_count"]:
        raise RunnerGateBlockedError("candidate count changed during evaluation")
    statistical = tearsheet["statistical_verdict"]
    review = "DIAGNOSTIC_ONLY"
    limits = []
    if split_role != "selection_dev":
        limits.append("non_selection_split")
    if record_inventory_path is None:
        limits.append("unrecorded")
    elif Path(inventory_path or DEFAULT_INVENTORY_PATH).resolve() != Path(record_inventory_path).resolve():
        limits.append("different_inventories")
    if not strict:
        limits.append("non_strict")
    if binding["status"] not in {"BOUND", "SINGLE"}:
        limits.append("unbound")
    if not limits:
        review = "REVIEW_REQUIRED" if (
            recommended_status == "CANDIDATE" and statistical["status"] == "ADMISSION_READY"
        ) else "NOT_READY"
    review_fields = {
        "trial_accounting": attempt.accounting,
        "selection_binding": binding,
        "research_review": review,
        "review_limits": limits,
        "live_authorized": False,
    }
    tearsheet.update(review_fields)
    ts_summary = tearsheet.get("summary") or {}
    m_cum_effective = ts_summary.get("dsr_effective_trials", max(1, m_cum_env) if m_cum_env else 1)

    manifest: dict[str, Any] = {
        "schema": "alephtx_quant_research_run_v1",
        **review_fields,
        "statistical_verdict": statistical,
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
            "input": {"path": str(in_path), "sha256": input_sha256},
        },
    }
    if purged_cv_report is not None:
        manifest["purged_cv"] = purged_cv_report
        manifest["summary"]["purged_cv_mode"] = purged_cv_report["mode"]
        manifest["summary"]["purged_cv_isolation_verified"] = purged_cv_report["isolation_verified"]
        manifest["summary"]["purged_cv_pbo"] = (
            purged_cv_report["cpcv_pbo"]["pbo"]
            if isinstance(purged_cv_report.get("cpcv_pbo"), Mapping)
            else None
        )
    return _publish_research_result(
        manifest, tearsheet, breaker_report, purged_cv_report, attempt,
        in_path=in_path, out_path=out_path, replay=_replay, family=family, reopen_reason=reopen_reason,
        inventory_path=inventory_path, record_inventory_path=record_inventory_path,
    )


def _publish_research_result(
    manifest: dict[str, Any],
    tearsheet: dict[str, Any],
    breaker_report: dict[str, Any],
    purged_cv_report: dict[str, Any] | None,
    attempt: TrialAttempt,
    *,
    in_path: Path,
    out_path: Path,
    replay: tuple[str, dict[str, str]] | None,
    family: str,
    reopen_reason: str | None,
    inventory_path: Path | str | None,
    record_inventory_path: Path | str | None,
) -> dict[str, Any]:
    # Render privately first. A rejected run must never appear as a candidate, even
    # to a consumer which imports only the JSON or HTML, or when reusing out_dir.
    out_path.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=out_path, prefix=".pending-") as tmp:
        def staged(name: str) -> Path:
            return Path(tmp) / f"{name}.pending"

        outputs = {
            "breaker_report_json": "breaker_report.json",
            "tearsheet_json": "tearsheet.json",
            "tearsheet_html": "tearsheet.html",
        }
        if replay is not None:
            manifest["closed_loop"] = replay[1]
            staged(in_path.name).write_bytes(replay[0].encode("utf-8"))
        staged("breaker_report.json").write_text(
            json.dumps(breaker_report, indent=2, sort_keys=True, allow_nan=False) + "\n", encoding="utf-8",
        )
        write_tearsheet(tearsheet, output_json=staged("tearsheet.json"), output_html=staged("tearsheet.html"))
        if purged_cv_report is not None:
            outputs["purged_cv_json"] = "purged_cv.json"
            staged("purged_cv.json").write_text(
                json.dumps(purged_cv_report, indent=2, sort_keys=True, allow_nan=False) + "\n", encoding="utf-8",
            )
        for key, name in outputs.items():
            manifest["artifacts"][key] = {"path": str(out_path / name), "sha256": _sha256_file(staged(name))}
        manifest["evidence_sha256"] = manifest["artifacts"]["tearsheet_json"]["sha256"]
        staged("run_manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True, allow_nan=False) + "\n", encoding="utf-8",
        )

        names = ([in_path.name] if replay else []) + [*outputs.values(), "run_manifest.json"]
        files = {out_path / name: staged(name) for name in names}
        if record_inventory_path is None:
            _publish_reports(files)
            return manifest
        rec_path = Path(record_inventory_path)
        rec_path.parent.mkdir(parents=True, exist_ok=True)
        review_keys = ("trial_accounting", "selection_binding", "research_review", "review_limits", "live_authorized")
        record = {
            **{key: manifest[key] for key in review_keys},
            "statistical_verdict": manifest["statistical_verdict"]["status"],
            "strategy_family": manifest["strategy_family"],
            "status": manifest["recommended_status"],
            "kill_reason": manifest["kill_reason"],
            "evidence_sha256": manifest["evidence_sha256"],
            "observed_utc": manifest["observed_utc"],
            "track": manifest["track"],
            "arm": manifest["arm"],
            "split_role": manifest["split_role"],
            "m_cum_effective": manifest["m_cum_effective"],
            "reopen_reason": (reopen_reason or "").strip(),
        }
        with rec_path.open("a+", encoding="utf-8") as handle:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
            try:
                _check_family(family, reopen_reason, inventory_path, rec_path)
                attempt.append("DISCLOSURE", evidence_sha256=manifest["evidence_sha256"],
                               manifest_sha256=_sha256_file(staged("run_manifest.json")),
                               record_sha256=fingerprint(record), status=record["status"],
                               statistical_verdict=record["statistical_verdict"])
                handle.write(json.dumps(record, sort_keys=True, allow_nan=False) + "\n")
                handle.flush()
                os.fsync(handle.fileno())
                _publish_reports(files)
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


def _path_fields(config_obj: Any) -> list[tuple[dict[str, Any], str]]:
    paths = []
    if isinstance(config_obj, dict):
        for key, val in config_obj.items():
            if key in ("tape_path", "config_path", "input_path", "path") and isinstance(val, str):
                paths.append((config_obj, key))
            else:
                paths.extend(_path_fields(val))
    elif isinstance(config_obj, list):
        for item in config_obj:
            paths.extend(_path_fields(item))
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
    cv_mode: str = "none",
    cv_splits: int = 5,
    cv_groups: int = 6,
    cv_test_groups: int = 2,
    cv_embargo_ms: int = 0,
    env: Mapping[str, str] | None = None,
) -> dict[str, Any]:
    """Invoke compiled Rust replay binary from config/tape inputs and run full 5-stage evaluation."""
    cfg_path = Path(replay_suite_config)
    out_path = Path(out_dir)
    inventory_path = _resolve_inventory_path(inventory_path)

    # Check outer paths BEFORE reading cfg_path, then validate nested references against cwd & cfg parent.
    outer_paths: list[Path | str | None] = [cfg_path, markout_path, param_grid_path, degraded_path]
    check_sealed_holdout_paths(outer_paths, env=env)
    source = cfg_path.read_bytes()
    try:
        cfg_obj = json.loads(source.decode("utf-8"), object_pairs_hook=_unique_fields)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise RunnerGateBlockedError("Unable to validate nested replay paths") from exc
    fields = _path_fields(cfg_obj)
    paths = []
    for obj, key in fields:
        ref = Path(obj[key])
        paths.append(ref)
        if not ref.is_absolute():
            paths.extend((cfg_path.parent / ref, Path.cwd() / ref))
    if paths:
        check_sealed_holdout_paths(paths, env=env)
    _check_family(family, reopen_reason, inventory_path, record_inventory_path)

    # Match resolve_manifest_path in basis_replay.rs, even when the original
    # manifest directory is read-only and the snapshot lives elsewhere.
    changed = False
    for obj, key in fields:
        ref = Path(obj[key])
        if not ref.is_absolute() and not ref.exists() and (cfg_path.parent / ref).exists():
            obj[key] = str((cfg_path.parent / ref).absolute())
            changed = True
    snapshot = json.dumps(cfg_obj, allow_nan=False).encode("utf-8") if changed else source
    bin_path = _resolve_cross_venue_bin(cross_venue_bin)
    provenance = {
        "replay_suite_config": str(cfg_path),
        "replay_suite_config_sha256": hashlib.sha256(source).hexdigest(),
        "executed_config_sha256": hashlib.sha256(snapshot).hexdigest(),
        "replay_subcommand": replay_subcommand,
        "binary_path": str(bin_path),
        "binary_sha256": _sha256_file(bin_path),
    }
    with TemporaryDirectory() as tmp:
        frozen = Path(tmp) / cfg_path.name
        frozen.write_bytes(snapshot)
        proc = subprocess.run(
            [str(bin_path), replay_subcommand, str(frozen)],
            capture_output=True,
            text=True,
            check=False,
        )
    if proc.returncode != 0:
        raise RuntimeError(
            f"{bin_path.name} {replay_subcommand} failed (rc={proc.returncode}): {proc.stderr.strip()}"
        )

    return run_research_pipeline(
        family=family,
        input_path=out_path / "rust_replay_raw.json",
        _replay=(proc.stdout, provenance),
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
        cv_mode=cv_mode,
        cv_splits=cv_splits,
        cv_groups=cv_groups,
        cv_test_groups=cv_test_groups,
        cv_embargo_ms=cv_embargo_ms,
        env=env,
    )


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
        "--cv-mode",
        choices=CV_MODES,
        default="none",
        help="Optional purged cross-validation mode (`none`, `purged_kfold`, or `cpcv`)",
    )
    parser.add_argument("--cv-splits", type=int, default=5, help="Fold count for `--cv-mode purged_kfold`")
    parser.add_argument("--cv-groups", type=int, default=6, help="Time group count N for `--cv-mode cpcv`")
    parser.add_argument("--cv-test-groups", type=int, default=2, help="Test group count k for `--cv-mode cpcv`")
    parser.add_argument("--cv-embargo-ms", type=int, default=0, help="Post-test embargo window in milliseconds")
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
                cv_mode=args.cv_mode,
                cv_splits=args.cv_splits,
                cv_groups=args.cv_groups,
                cv_test_groups=args.cv_test_groups,
                cv_embargo_ms=args.cv_embargo_ms,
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
                cv_mode=args.cv_mode,
                cv_splits=args.cv_splits,
                cv_groups=args.cv_groups,
                cv_test_groups=args.cv_test_groups,
                cv_embargo_ms=args.cv_embargo_ms,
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
