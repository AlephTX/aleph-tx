#!/usr/bin/env python3
"""Offline selection diagnostics for paired net cash. CLI uses only synthetic data."""

from __future__ import annotations

import argparse
import json
import math
import random
from collections import Counter, defaultdict
from collections.abc import Mapping
from itertools import combinations
from typing import Any

if __package__:
    from .audit_multiple_testing_overfitting import deflated_sharpe_report, newey_west_t_stat
else:
    from audit_multiple_testing_overfitting import deflated_sharpe_report, newey_west_t_stat


def _finite(x: float) -> float:
    if isinstance(x, bool) or not isinstance(x, (float, int)) or not math.isfinite(x):
        raise ValueError("numeric inputs and statistics must be finite")
    return float(x)


def _aligned_differences(
    candidates: Mapping[str, Mapping[int, float]], baseline: Mapping[int, float], block: float
) -> dict[str, tuple[float, ...]]:
    if not isinstance(candidates, Mapping) or not candidates or any(
        not isinstance(k, str) or not k.strip() for k in candidates
    ):
        raise ValueError("provide a nonempty family of named candidates")
    if not isinstance(baseline, Mapping) or any(type(t) is not int for t in baseline):
        raise ValueError("baseline needs integer window starts")
    times = sorted(baseline)
    if block < 1 or len(times) < max(16, 4 * block):
        raise ValueError("require mean block length >= 1, at least 16 windows and four mean block lengths")
    step = times[1] - times[0]
    if any(t != times[0] + i * step for i, t in enumerate(times)):
        raise ValueError("baseline requires a regular grid without gaps")
    ref = [_finite(baseline[t]) for t in times]
    result = {}
    for name in sorted(candidates):
        col = candidates[name]
        if not isinstance(col, Mapping) or any(type(t) is not int for t in col) or col.keys() != baseline.keys():
            raise ValueError("every candidate must cover the exact baseline time grid")
        diff = tuple(_finite(_finite(col[t]) - ref[i]) for i, t in enumerate(times))
        if min(diff) == max(diff):
            raise ValueError("constant paired difference, including an all-zero arm")
        result[name] = diff
    return result


def _joint_p_values(
    normalized: dict[str, list[float]], scores: dict[str, float], block: float, n_boot: int, seed: int
) -> tuple[float, dict[str, float]]:
    """Hansen consistent recentering and Romano-Wolf Algorithm 4.1 with fixed HAC scales."""
    order = sorted(scores, key=scores.__getitem__, reverse=True)
    n = len(normalized[order[0]])
    cutoff = -math.sqrt(2.0 * math.log(math.log(n)))
    shifts = {k: scores[k] if scores[k] < cutoff else 0.0 for k in order}
    observed = max(0.0, scores[order[0]])
    rng = random.Random(seed)
    restart = 1.0 / block
    global_hits = 0
    hits = dict.fromkeys(order, 0)
    for _ in range(n_boot):
        # The same circular stationary-bootstrap time indices drive every arm.
        idx = rng.randrange(n)
        indices = [idx]
        for _ in range(1, n):
            idx = rng.randrange(n) if rng.random() < restart else (idx + 1) % n
            indices.append(idx)
        spa_max = 0.0
        suffix_max = -math.inf
        for k in reversed(order):
            col = normalized[k]
            draw = math.fsum(col[i] for i in indices)
            spa_max = max(spa_max, draw + shifts[k])
            suffix_max = max(suffix_max, draw)
            hits[k] += int(suffix_max >= scores[k])
        global_hits += int(spa_max >= observed)
    adjusted = {}
    running = 0
    for k in order:
        running = max(running, hits[k])
        adjusted[k] = (running + 1) / (n_boot + 1)
    return (global_hits + 1) / (n_boot + 1), adjusted


def compare_net_cash(
    candidates: Mapping[str, Mapping[int, float]],
    baseline: Mapping[int, float],
    *,
    avg_block_len: float = 4.0,
    n_boot: int = 1999,
    seed: int = 42,
) -> dict[str, Any]:
    """Compare a frozen family against one benchmark on identical, regular windows.

    Supply realized net USD per window, keyed by integer start. Explicitly include
    both directions if both were searched. Invalid or degenerate panels raise ValueError.
    """
    if type(seed) is not int or type(n_boot) is not int or n_boot < 1:
        raise ValueError("seed must be an integer and n_boot a positive integer")
    try:
        block = _finite(avg_block_len)
        panel = _aligned_differences(candidates, baseline, block)
        n = len(baseline)
        trials = {}
        scores = {}
        normalized = {}
        groups = defaultdict(list)
        for name, delta in panel.items():
            groups[delta].append(name)
            stats = newey_west_t_stat(delta)
            se = _finite(stats["hac_se"])
            if se <= 0 or stats["gamma_0"] <= 0:
                raise ValueError("degenerate long-run or sample variance")
            scores[name] = _finite(stats["hac_t_stat"])
            centered = [v - stats["mean"] for v in delta]
            normalized[name] = [_finite(v / (n * se)) for v in centered]
            lag1 = math.fsum(centered[i] * centered[i - 1] for i in range(1, n)) / (n * stats["gamma_0"])
            trials[name] = {
                "mean_delta_usd": _finite(stats["mean"]),
                "hac_t": scores[name],
                "naive_t": _finite(stats["naive_t_stat"]),
                "hac_lag": stats["max_lag"],
                "lag1_autocorrelation": _finite(lag1),
            }
        # Opposite directions can have different fixed costs. Compare centered,
        # scaled profiles and retain both signs, even when effective rank is one.
        mirrors = [
            [a, b] for a, b in combinations(panel, 2)
            if all(math.isclose(x, -y, abs_tol=1e-12) for x, y in zip(normalized[a], normalized[b], strict=True))
        ]
        dsr = deflated_sharpe_report(panel)
        summary = {k: dsr[k] for k in (
            "best_trial", "num_trials_raw", "effective_independent_trials", "sr_threshold_raw",
            "sr_threshold_effective", "dsr_raw", "dsr_effective",
        )}
        for k, value in summary.items():
            if k != "best_trial":
                _finite(value)
        spa, stepdown = _joint_p_values(normalized, scores, block, n_boot, seed)
    except ArithmeticError as exc:
        raise ValueError("unsupported numeric scale in paired panel") from exc
    return {
        "diagnostic_only": True,
        "method": "one_sided_spa_consistent_and_romano_wolf_fixed_hac_stationary_bootstrap",
        "windows": n,
        "avg_block_len": block,
        "n_boot": n_boot,
        "seed": seed,
        "spa_p_value": spa,
        "stepdown_p_values": stepdown,
        "trials": trials,
        "duplicate_groups": [group for group in groups.values() if len(group) > 1],
        "mirror_pairs": mirrors,
        "dsr": summary,
    }


def synthetic_calibration(
    *, repetitions: int = 100, n_boot: int = 399, seed: int = 42, avg_block_len: float = 8.0
) -> dict[str, Any]:
    """Paired synthetic screens under IID noise, persistent noise and a planted edge."""
    if type(repetitions) is not int or repetitions < 1 or type(seed) is not int:
        raise ValueError("repetitions must be positive and seed must be an integer")
    n = 128
    baseline = dict.fromkeys(range(n), 0.0)
    rng = random.Random(seed)
    cases = {"iid_null": (0.0, 0.0), "serial_null": (0.65, 0.0), "serial_edge": (0.65, 0.8)}
    counts = {case: Counter() for case in cases}
    for _ in range(repetitions):
        shocks = [[rng.gauss(0, 1) for _ in range(n)] for _ in range(3)]
        boot_seed = rng.getrandbits(64)
        for case, (rho, edge) in cases.items():
            family = {}
            for j, noise in enumerate(shocks):
                values = [noise[0]]
                for z in noise[1:]:
                    values.append(rho * values[-1] + math.sqrt(1 - rho * rho) * z)
                pos = {t: x + (edge if j == 0 else 0.0) for t, x in enumerate(values)}
                family[f"long_{j}"] = pos
                family[f"short_{j}"] = {t: -x for t, x in pos.items()}
            family["copy"] = family["long_1"]
            report = compare_net_cash(family, baseline, avg_block_len=avg_block_len, n_boot=n_boot, seed=boot_seed)
            rw = report["stepdown_p_values"]
            counts[case].update({
                "dsr_raw_gt_095": int(report["dsr"]["dsr_raw"] > 0.95),
                "dsr_effective_gt_095": int(report["dsr"]["dsr_effective"] > 0.95),
                "spa_le_005": int(report["spa_p_value"] <= 0.05),
                "stepdown_any_le_005": int(min(rw.values()) <= 0.05),
                "stepdown_false_positive": int(any(p <= 0.05 for k, p in rw.items() if not edge or k != "long_0")),
                "stepdown_long_0_le_005": int(rw["long_0"] <= 0.05),
            })
    return {
        "diagnostic_only": True,
        "synthetic_only": True,
        "repetitions": repetitions,
        "windows": n,
        "avg_block_len": avg_block_len,
        "n_boot": n_boot,
        "seed": seed,
        "cases": {
            case: {"ar1": rho, "long_0_mean": edge, "counts": dict(counts[case])}
            for case, (rho, edge) in cases.items()
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repetitions", type=int, default=100)
    parser.add_argument("--n-boot", type=int, default=399)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--avg-block-len", type=float, default=8.0)
    args = parser.parse_args()
    try:
        result = synthetic_calibration(**vars(args))
    except ValueError as exc:
        parser.error(str(exc))
    print(json.dumps(result, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
