"""Typed stdlib-only research pipeline wrapper package for AlephTX."""

from __future__ import annotations

from alephtx_research.pipeline import (
    ResearchRunConfig,
    ResearchRunResult,
    RunnerGateBlockedError,
    evaluate_sealed_guard,
    run_closed_loop,
    run_metrics_pipeline,
)

__all__ = [
    "ResearchRunConfig",
    "ResearchRunResult",
    "RunnerGateBlockedError",
    "evaluate_sealed_guard",
    "run_closed_loop",
    "run_metrics_pipeline",
]
