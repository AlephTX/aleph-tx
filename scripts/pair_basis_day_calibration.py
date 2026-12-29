"""Offline paired-day diagnostics. No promotion decision or access to market records.

Pass matched daily net liquidation totals in a fixed order. Each whole trading day
is one observation, including short sessions. The null randomization assumes
independent days with joint sign symmetry on the true-null columns. The power
study also needs exchangeable source days. Neither assumption is checked by
simulating additional days. NumPy is optional outside these numerical routines.
"""

from __future__ import annotations

import itertools
import math
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import date
from typing import Any

try:
    import numpy as np  # type: ignore[import-not-found]
except ImportError:
    np = None

NOISE_MODELS = ("symmetric", "empirical_skew", "repeat_pairs")
EXACT_MAX_DAYS = 10


@dataclass(frozen=True)
class DailyPanel:
    dates: tuple[date, ...]
    arms: tuple[str, ...]
    deltas: tuple[tuple[float, ...], ...]

    def __post_init__(self):
        if len(self.dates) < 2 or len(self.dates) != len(self.deltas):
            raise ValueError("require at least two complete days")
        if any(type(d) is not date for d in self.dates) or sorted(set(self.dates)) != list(self.dates):
            raise ValueError("dates must be unique and chronological")
        if (
            not self.arms
            or len(set(self.arms)) != len(self.arms)
            or any(not isinstance(a, str) or not a.strip() for a in self.arms)
        ):
            raise ValueError("invalid or duplicate arm names")
        for row in self.deltas:
            if len(row) != len(self.arms) or not all(_finite(x) for x in row):
                raise ValueError("incomplete or non-finite day vector")
        if any(len(set(col)) == 1 for col in zip(*self.deltas, strict=True)):
            raise ValueError("constant observed arm")


def _finite(x: object) -> bool:
    return isinstance(x, (float, int)) and not isinstance(x, bool) and math.isfinite(x)


def paired_days(records: Sequence[tuple[date, Mapping[str, tuple[float, float]]]], arms: Sequence[str]) -> DailyPanel:
    """Form B minus A, requiring each named (A, B) pair for every planned day."""
    rows = []
    for _, pairs in records:
        if set(pairs) != set(arms):
            raise ValueError("family must match every day")
        row = []
        for arm in arms:
            a, b = pairs[arm]
            if not _finite(a) or not _finite(b):
                raise ValueError("missing or invalid A/B valuation")
            row.append(b - a)
        rows.append(tuple(row))
    return DailyPanel(tuple(d for d, _ in records), tuple(arms), tuple(rows))


def _require_numpy() -> None:
    if np is None:
        raise RuntimeError("NumPy is required for the offline sign test and power study")


def _signs(rng: Any, batch: int, days: int, draws: int) -> tuple[Any, int]:
    """Last axis indexes sign vectors. Exact enumeration includes the identity."""
    assert np is not None
    if days <= EXACT_MAX_DAYS:
        return np.array(list(itertools.product((-1.0, 1.0), repeat=days))).T[None, :, :], 0
    if draws < 1:
        raise ValueError("positive Monte Carlo draw count required")
    signs = rng.integers(0, 2, size=(batch, days, draws), dtype=np.int8)
    return (signs * 2 - 1).astype(float), 1


def _stepdown(observed: Any, randomized: Any, add: int) -> Any:
    """One-sided maxT stepdown. Batches x arms x signs, counting ties conservatively."""
    assert np is not None
    rank = np.argsort(-observed, axis=1, kind="stable")
    rows = np.arange(len(rank))
    suffix = np.full((len(rows), randomized.shape[-1]), -np.inf)
    counts = np.empty_like(rank)
    for j in reversed(range(rank.shape[1])):
        k = rank[:, j]
        np.maximum(suffix, randomized[rows, k], out=suffix)
        counts[:, j] = np.count_nonzero(suffix >= observed[rows, k, None] - 1e-12, axis=1)
    p = (np.maximum.accumulate(counts, axis=1) + add) / (suffix.shape[-1] + add)
    adjusted = np.empty_like(p)
    np.put_along_axis(adjusted, rank, p, axis=1)
    return adjusted


def _scores(x: Any, signs: Any) -> tuple[Any, Any]:
    """sum(x) / ||x|| is monotone in t for common n. Zero-only draws never reject."""
    assert np is not None
    scales = np.abs(x).max(axis=1)
    scales[scales == 0] = 1.0
    x = x / scales[:, None, :]
    norms = np.linalg.norm(x, axis=1)
    norms[norms == 0] = 1.0
    return x.sum(axis=1) / norms, (x.transpose(0, 2, 1) @ signs) / norms[:, :, None]


def observed_test(panel: DailyPanel, *, both_directions: bool = False, draws: int = 9999, seed: int = 20261226) -> dict:
    """Test raw daily differences. No centering or resampling across overnight gaps."""
    _require_numpy()
    assert np is not None
    x = np.asarray(panel.deltas, dtype=float)[None, :, :]
    signs, add = _signs(np.random.default_rng(seed), 1, x.shape[1], draws)
    obs, perm = _scores(x, signs)
    if both_directions:
        # max(+T, -T) includes searching both sides for each arm.
        obs, perm = np.abs(obs), np.abs(perm)
    count = np.count_nonzero(perm >= obs[:, :, None] - 1e-12, axis=2)
    single = (count + add) / (perm.shape[-1] + add)
    adjusted = _stepdown(obs, perm, add)
    return {
        "diagnostic_only": True,
        "days": [d.isoformat() for d in panel.dates],
        "two_sided": both_directions,
        "exact_enumeration": add == 0,
        "sign_patterns": signs.shape[-1],
        "min_attainable_p_bound": (2 if both_directions and add == 0 else 1) / (perm.shape[-1] + add),
        "arms": {
            arm: {
                "sum_delta_usd": round(float(x[0, :, i].sum()), 9),
                "sd_per_day_usd": round(float(x[0, :, i].std(ddof=1)), 9),
                "p_single": float(single[0, i]),
                "p_stepdown": float(adjusted[0, i]),
            }
            for i, arm in enumerate(panel.arms)
        },
    }


def _wilson(hits: int, reps: int) -> dict:
    z = 1.959963984540054
    rate = hits / reps
    den = 1.0 + z * z / reps
    center = (rate + z * z / (2 * reps)) / den
    half = z * math.sqrt((rate * (1 - rate) + z * z / (4 * reps)) / reps) / den
    return {
        "hits": hits,
        "rate": rate,
        "mc_wilson95": [round(max(center - half, 0), 7), round(min(center + half, 1), 7)],
    }


def _draw_days(noise: Any, rng: Any, batch: int, days: int, model: str) -> Any:
    assert np is not None
    n = (days + 1) // 2 if model == "repeat_pairs" else days
    x = noise[rng.integers(len(noise), size=(batch, n))]
    if model != "empirical_skew":
        x *= rng.integers(0, 2, size=(batch, n, 1)) * 2 - 1
    if model == "repeat_pairs":
        x = np.repeat(x, 2, axis=1)[:, :days]
    return x


def power_study(
    panel: DailyPanel,
    target: str,
    *,
    days: int,
    effects_usd: Sequence[float] = (0.0, 0.05, 0.10, 0.20, 0.40),
    model: str = "symmetric",
    reps: int = 2000,
    draws: int = 999,
    seed: int = 20261229,
    alpha: float = 0.05,
) -> dict:
    """Conditional power and true-null error, with fixed USD gains only on the target.

    The scenario with duplicated consecutive days is a dependence stress, not an
    estimate of actual serial dependence. Intervals describe simulation error only.
    """
    _require_numpy()
    assert np is not None
    if model not in NOISE_MODELS or target not in panel.arms or len(panel.arms) < 2:
        raise ValueError("unknown noise model or invalid target family")
    if days < 2 or reps < 1 or draws < 1 or not 0 < alpha < 1:
        raise ValueError("invalid simulation parameters")
    effects = tuple(effects_usd)
    if (
        not effects
        or effects[0] != 0
        or any(not _finite(e) or e < 0 for e in effects)
        or len(set(effects)) != len(effects)
    ):
        raise ValueError("require the null followed by unique positive dollar effects")
    target_index = panel.arms.index(target)
    raw = np.asarray(panel.deltas, dtype=float)
    # Equal weight per day, including the shortened session. Match sample variance.
    noise = (raw - raw.mean(axis=0)) * math.sqrt(len(raw) / (len(raw) - 1))
    rng = np.random.default_rng([seed, days, NOISE_MODELS.index(model)])
    hits = np.zeros((len(effects), 3), dtype=np.int64)
    for start in range(0, reps, 64):
        batch = min(reps - start, 64)
        x = _draw_days(noise, rng, batch, days, model)
        signs, add = _signs(rng, batch, days, draws)
        obs, perm = _scores(x, signs)
        # Reuse all other columns and the same randomization for every effect.
        for j, gain in enumerate(effects):
            if gain:
                y = x[:, :, target_index : target_index + 1] + gain
                s, p = _scores(y, signs)
                obs[:, target_index] = s[:, 0]
                perm[:, target_index] = p[:, 0]
            rejected = _stepdown(obs, perm, add) <= alpha
            hits[j, 0] += rejected.any(axis=1).sum()
            hits[j, 1] += rejected[:, target_index].sum()
            if gain:
                rejected[:, target_index] = False
            hits[j, 2] += rejected.any(axis=1).sum()

    cells = []
    for j, gain in enumerate(effects):
        fwer = _wilson(int(hits[j, 2]), reps)
        cells.append(
            {
                "daily_effect_usd": gain,
                "any_rejection": _wilson(int(hits[j, 0]), reps),
                "target_rejection": _wilson(int(hits[j, 1]), reps),
                "true_null_fwer": fwer,
                "fwer_mc95_lower_above_alpha": fwer["mc_wilson95"][0] > alpha,
            }
        )
    return {
        "diagnostic_only": True,
        "target": target,
        "arms": list(panel.arms),
        "source_days": len(panel.dates),
        "synthetic_days": days,
        "noise": model,
        "alpha": alpha,
        "reps": reps,
        "sign_draws": (1 << days) if days <= EXACT_MAX_DAYS else draws,
        "exact_enumeration": days <= EXACT_MAX_DAYS,
        "seed": seed,
        "cells": cells,
    }


def v3_diagnostic_net(summary: Mapping[str, Any], start_ms: int, end_ms: int) -> float:
    """Check a v3 simulator mark for noise estimation only. Does not certify FX or safety."""
    if (
        summary.get("scorable") is not True
        or summary.get("stop_reason") != "cutoff"
        or summary.get("terminal_unpriced") is not False
        or summary.get("unresolved_residuals") != []
        or summary.get("missing_funding_rate_events") != 0
        or summary.get("missing_funding_mid_events") != 0
    ):
        raise ValueError("incomplete day or unresolved residual")
    bucket_ms = 900_000
    buckets = summary.get("buckets")
    if (
        start_ms >= end_ms
        or start_ms % bucket_ms
        or end_ms % bucket_ms
        or not isinstance(buckets, dict)
        or set(buckets) != {str(t) for t in range(start_ms, end_ms, bucket_ms)}
        or not all(_finite(x) for x in buckets.values())
    ):
        raise ValueError("incomplete or misaligned 15-minute sequence")
    fields = ("gross_cash_usd", "term_liq_mtm_usd", "fees_usd", "funding_usd", "net_liq_usd")
    if not all(_finite(summary.get(key)) for key in fields):
        raise ValueError("missing cash components")
    cash, liquidation, fees, funding, net = (summary[key] for key in fields)
    # Each reported component is rounded to 6 decimal places, each bucket to 8.
    if abs(cash + liquidation - fees + funding - net) > 2.51e-6:
        raise ValueError("cash identity mismatch")
    if abs(math.fsum(buckets.values()) - net) > 5.01e-7 + len(buckets) * 5e-9:
        raise ValueError("bucket identity mismatch")
    return net
