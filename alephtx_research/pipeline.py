"""Typed research pipeline facade delegating to deterministic offline gates."""

from __future__ import annotations

import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_REPO_ROOT = Path(__file__).resolve().parent.parent
_SCRIPTS_DIR = _REPO_ROOT / "scripts"
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

from quant_breaker_suite import BreakerThresholds  # noqa: E402
from quant_research_runner import (  # noqa: E402
    DEFAULT_INVENTORY_PATH,
    PORTFOLIO_REPLAY_SUBCOMMAND,
    RunnerGateBlockedError,
    check_sealed_holdout_paths,
    run_closed_loop_research_pipeline,
    run_research_pipeline,
)


@dataclass(frozen=True, slots=True)
class ResearchRunConfig:
    """Configuration for executing the deterministic 5-stage research runner."""

    family: str
    out_dir: Path
    track: str | None = None
    suite: str | None = None
    arm: str | None = None
    reopen_reason: str | None = None
    inventory_path: Path | None = None
    record_inventory_path: Path | None = None
    allow_unrecorded: bool = False
    split_role: str = "selection_dev"
    markout_path: Path | None = None
    param_grid_path: Path | None = None
    degraded_path: Path | None = None
    initial_capital_usd: float = 500.0
    max_single_symbol_share: float = 0.50
    min_neighbor_survival_fraction: float = 0.75
    min_breakeven_extra_bps: float = 0.25
    max_latency_drop_pct: float = 50.0
    strict: bool = False
    hac_max_lag: int | None = None
    bootstrap_block_len: float = 4.0
    bootstrap_n: int = 2000
    bootstrap_seed: int = 42
    cv_mode: str = "none"
    cv_splits: int = 5
    cv_groups: int = 6
    cv_test_groups: int = 2
    cv_embargo_ms: int = 0
    max_cpcv_pbo: float | None = 0.50

    def resolved_record_inventory_path(self) -> Path | None:
        """Default to recording every trial run unless ``allow_unrecorded=True``."""
        if self.record_inventory_path is not None:
            return self.record_inventory_path
        if self.allow_unrecorded:
            return None
        return self.inventory_path if self.inventory_path is not None else DEFAULT_INVENTORY_PATH

    def to_thresholds(self) -> BreakerThresholds:
        """Build typed BreakerThresholds from this run configuration."""
        return BreakerThresholds(
            initial_capital_usd=self.initial_capital_usd,
            max_single_symbol_share=self.max_single_symbol_share,
            min_neighbor_survival_fraction=self.min_neighbor_survival_fraction,
            min_breakeven_extra_bps=self.min_breakeven_extra_bps,
            max_latency_drop_pct=self.max_latency_drop_pct,
            strict=self.strict,
        )


@dataclass(frozen=True, slots=True)
class ResearchRunResult:
    """Structured summary extracted from a research runner provenance manifest."""

    strategy_family: str
    track: str
    breaker_verdict: str
    recommended_status: str
    kill_reason: str
    evidence_sha256: str
    total_pnl_usd: float
    window_count: int
    manifest: dict[str, Any]

    @classmethod
    def from_manifest(cls, manifest: Mapping[str, Any]) -> ResearchRunResult:
        """Construct a typed result from the raw runner manifest mapping."""
        summary = manifest.get("summary")
        summary_map: Mapping[str, Any] = summary if isinstance(summary, Mapping) else {}
        return cls(
            strategy_family=str(manifest["strategy_family"]),
            track=str(manifest["track"]),
            breaker_verdict=str(manifest["breaker_verdict"]),
            recommended_status=str(manifest["recommended_status"]),
            kill_reason=str(manifest.get("kill_reason", "")),
            evidence_sha256=str(manifest["evidence_sha256"]),
            total_pnl_usd=float(summary_map.get("total_pnl_usd", 0.0)),
            window_count=int(summary_map.get("window_count", 0)),
            manifest=dict(manifest),
        )


def evaluate_sealed_guard(
    paths: Sequence[Path | str | None],
    *,
    env: Mapping[str, str] | None = None,
) -> tuple[bool, str]:
    """Check whether paths pass the fail-closed W41-W43 sealed holdout guard."""
    try:
        check_sealed_holdout_paths(paths, env=env)
    except RunnerGateBlockedError as exc:
        return False, str(exc)
    return True, "allowed"


def _enforce_cpcv_pbo_gate(manifest: dict[str, Any], max_cpcv_pbo: float | None) -> dict[str, Any]:
    """Fail-closed veto if CPCV PBO exceeds ``max_cpcv_pbo``."""
    if max_cpcv_pbo is None:
        return manifest
    purged_cv = manifest.get("purged_cv")
    if not isinstance(purged_cv, Mapping):
        return manifest
    cpcv_pbo = purged_cv.get("cpcv_pbo")
    if not isinstance(cpcv_pbo, Mapping):
        return manifest
    pbo_val = cpcv_pbo.get("pbo")
    if isinstance(pbo_val, bool) or not isinstance(pbo_val, (int, float)):
        return manifest
    if float(pbo_val) > float(max_cpcv_pbo) and manifest.get("recommended_status") in {
        "CANDIDATE",
        "ADMISSION_READY",
    }:
        updated = dict(manifest)
        updated["recommended_status"] = "HOLD"
        reason = f"cpcv_pbo={float(pbo_val):.4f} exceeds max_cpcv_pbo={float(max_cpcv_pbo):.4f}"
        prior = str(updated.get("kill_reason") or "").strip()
        updated["kill_reason"] = f"{prior}; {reason}" if prior else reason
        return updated
    return manifest


def run_metrics_pipeline(
    config: ResearchRunConfig,
    *,
    input_path: Path | str,
    env: Mapping[str, str] | None = None,
) -> ResearchRunResult:
    """Run the 5-stage research runner over a precomputed metrics payload."""
    manifest = run_research_pipeline(
        family=config.family,
        input_path=input_path,
        out_dir=config.out_dir,
        reopen_reason=config.reopen_reason,
        inventory_path=config.inventory_path,
        record_inventory_path=config.resolved_record_inventory_path(),
        markout_path=config.markout_path,
        param_grid_path=config.param_grid_path,
        degraded_path=config.degraded_path,
        suite=config.suite,
        arm=config.arm,
        track=config.track,
        split_role=config.split_role,
        thresholds=config.to_thresholds(),
        hac_max_lag=config.hac_max_lag,
        bootstrap_block_len=config.bootstrap_block_len,
        bootstrap_n=config.bootstrap_n,
        bootstrap_seed=config.bootstrap_seed,
        cv_mode=config.cv_mode,
        cv_splits=config.cv_splits,
        cv_groups=config.cv_groups,
        cv_test_groups=config.cv_test_groups,
        cv_embargo_ms=config.cv_embargo_ms,
        env=env,
    )
    return ResearchRunResult.from_manifest(_enforce_cpcv_pbo_gate(manifest, config.max_cpcv_pbo))


def run_closed_loop(
    config: ResearchRunConfig,
    *,
    replay_suite_config: Path | str,
    cross_venue_bin: Path | str | None = None,
    replay_subcommand: str = PORTFOLIO_REPLAY_SUBCOMMAND,
    env: Mapping[str, str] | None = None,
) -> ResearchRunResult:
    """Run the compiled Rust replay binary followed by Breaker and TearSheet stages."""
    manifest = run_closed_loop_research_pipeline(
        family=config.family,
        replay_suite_config=replay_suite_config,
        out_dir=config.out_dir,
        cross_venue_bin=cross_venue_bin,
        replay_subcommand=replay_subcommand,
        reopen_reason=config.reopen_reason,
        inventory_path=config.inventory_path,
        record_inventory_path=config.resolved_record_inventory_path(),
        markout_path=config.markout_path,
        param_grid_path=config.param_grid_path,
        degraded_path=config.degraded_path,
        suite=config.suite,
        arm=config.arm,
        track=config.track,
        split_role=config.split_role,
        thresholds=config.to_thresholds(),
        hac_max_lag=config.hac_max_lag,
        bootstrap_block_len=config.bootstrap_block_len,
        bootstrap_n=config.bootstrap_n,
        bootstrap_seed=config.bootstrap_seed,
        cv_mode=config.cv_mode,
        cv_splits=config.cv_splits,
        cv_groups=config.cv_groups,
        cv_test_groups=config.cv_test_groups,
        cv_embargo_ms=config.cv_embargo_ms,
        env=env,
    )
    return ResearchRunResult.from_manifest(_enforce_cpcv_pbo_gate(manifest, config.max_cpcv_pbo))
