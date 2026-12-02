#!/usr/bin/env python3
"""Pure-Python Purged K-Fold and Combinatorial Purged Cross-Validation (CPCV).

Designed for overlapping-horizon microstructure ML (e.g. 5s / 30s markout
toxicity), operating directly on ``(event_start_ms, label_end_ms)`` intervals
with configurable post-test ``embargo_ms``. Zero external package dependencies.
"""

from __future__ import annotations

import itertools
import math
from dataclasses import dataclass
from typing import Iterator, Sequence


@dataclass(frozen=True)
class PurgedSplit:
    """Detailed split record with train/test indices and purge/embargo counts."""

    split_id: int
    test_groups: tuple[int, ...]
    train_indices: tuple[int, ...]
    test_indices: tuple[int, ...]
    purged_count: int
    embargoed_count: int


def _validate_intervals(intervals: Sequence[tuple[int, int]], min_samples: int) -> list[tuple[int, int]]:
    if len(intervals) < min_samples:
        raise ValueError(f"Need at least {min_samples} samples, got {len(intervals)}.")
    normalized: list[tuple[int, int]] = []
    for idx, item in enumerate(intervals):
        if len(item) != 2:
            raise ValueError(f"Interval at index {idx} must be a 2-tuple (event_start_ms, label_end_ms).")
        start_ms = int(item[0])
        end_ms = int(item[1])
        if end_ms < start_ms:
            raise ValueError(
                f"Invalid interval at index {idx}: label_end_ms ({end_ms}) < event_start_ms ({start_ms})."
            )
        normalized.append((start_ms, end_ms))
    return normalized


def _partition_ordered_groups(intervals: Sequence[tuple[int, int]], n_groups: int) -> list[list[int]]:
    """Sort samples chronologically by (event_start_ms, label_end_ms, orig_idx) and split into n_groups."""
    ordered = sorted(range(len(intervals)), key=lambda i: (intervals[i][0], intervals[i][1], i))
    base, rem = divmod(len(ordered), n_groups)
    groups: list[list[int]] = []
    cursor = 0
    for g in range(n_groups):
        size = base + (1 if g < rem else 0)
        groups.append(ordered[cursor : cursor + size])
        cursor += size
    return groups


def _contiguous_group_runs(group_ids: tuple[int, ...]) -> list[tuple[int, ...]]:
    runs: list[list[int]] = []
    for gid in sorted(group_ids):
        if not runs or gid != runs[-1][-1] + 1:
            runs.append([gid])
        else:
            runs[-1].append(gid)
    return [tuple(r) for r in runs]


def _build_split(
    split_id: int,
    intervals: Sequence[tuple[int, int]],
    groups: list[list[int]],
    test_group_ids: tuple[int, ...],
    embargo_ms: int,
) -> PurgedSplit:
    test_set: set[int] = set()
    for gid in test_group_ids:
        test_set.update(groups[gid])

    # Compute contiguous test block spans [min_event_start_ms, max_label_end_ms]
    test_blocks: list[tuple[int, int]] = []
    for run in _contiguous_group_runs(test_group_ids):
        run_indices = [idx for gid in run for idx in groups[gid]]
        b_start = min(intervals[idx][0] for idx in run_indices)
        b_end = max(intervals[idx][1] for idx in run_indices)
        test_blocks.append((b_start, b_end))

    train_indices: list[int] = []
    purged_count = 0
    embargoed_count = 0

    for idx, (s_i, e_i) in enumerate(intervals):
        if idx in test_set:
            continue

        is_purged = False
        is_embargoed = False
        for b_start, b_end in test_blocks:
            # Closed-interval overlap with the test block span.
            if s_i <= b_end and e_i >= b_start:
                is_purged = True
                break
            # Post-test embargo window immediately following b_end.
            if s_i >= b_start and s_i <= b_end + embargo_ms:
                is_embargoed = True

        if is_purged:
            purged_count += 1
        elif is_embargoed:
            embargoed_count += 1
        else:
            train_indices.append(idx)

    return PurgedSplit(
        split_id=split_id,
        test_groups=tuple(sorted(test_group_ids)),
        train_indices=tuple(sorted(train_indices)),
        test_indices=tuple(sorted(test_set)),
        purged_count=purged_count,
        embargoed_count=embargoed_count,
    )


def verify_split_isolation(
    intervals: Sequence[tuple[int, int]],
    train_indices: Sequence[int],
    test_indices: Sequence[int],
    embargo_ms: int = 0,
) -> None:
    """Assert disjointness, zero train/test label-interval overlap, and embargo enforcement."""
    if embargo_ms < 0:
        raise ValueError(f"embargo_ms must be >= 0, got {embargo_ms}")
    norm = _validate_intervals(intervals, min_samples=1)

    train_set = set(train_indices)
    test_set = set(test_indices)
    overlap_idx = train_set & test_set
    if overlap_idx:
        raise AssertionError(f"Train/test index overlap detected: {sorted(overlap_idx)[:5]}")

    for i in train_indices:
        s_i, e_i = norm[i]
        for j in test_indices:
            s_j, e_j = norm[j]
            if s_i <= e_j and e_i >= s_j:
                raise AssertionError(
                    f"Train sample {i} [{s_i}, {e_i}] overlaps test sample {j} [{s_j}, {e_j}]."
                )
            if s_i >= s_j and s_i <= e_j + embargo_ms:
                raise AssertionError(
                    f"Train sample {i} (start={s_i}) violates embargo_ms={embargo_ms} "
                    f"after test sample {j} (end={e_j})."
                )


class PurgedKFold:
    """Purged & Embargoed K-Fold cross-validator on (event_start_ms, label_end_ms) intervals."""

    def __init__(self, n_splits: int = 5, embargo_ms: int = 0) -> None:
        if n_splits < 2:
            raise ValueError(f"n_splits must be >= 2, got {n_splits}")
        if embargo_ms < 0:
            raise ValueError(f"embargo_ms must be >= 0, got {embargo_ms}")
        self.n_splits = int(n_splits)
        self.embargo_ms = int(embargo_ms)

    def get_n_splits(self) -> int:
        return self.n_splits

    def split_detailed(self, intervals: Sequence[tuple[int, int]]) -> Iterator[PurgedSplit]:
        norm = _validate_intervals(intervals, min_samples=self.n_splits)
        groups = _partition_ordered_groups(norm, self.n_splits)
        for fold_id in range(self.n_splits):
            yield _build_split(fold_id, norm, groups, (fold_id,), self.embargo_ms)

    def split(self, intervals: Sequence[tuple[int, int]]) -> Iterator[tuple[list[int], list[int]]]:
        for sp in self.split_detailed(intervals):
            yield list(sp.train_indices), list(sp.test_indices)


class CombinatorialPurgedCV:
    """Combinatorial Purged Cross-Validation (CPCV) across N contiguous time groups."""

    def __init__(self, n_groups: int = 6, n_test_groups: int = 2, embargo_ms: int = 0) -> None:
        if n_groups < 2:
            raise ValueError(f"n_groups must be >= 2, got {n_groups}")
        if n_test_groups < 1 or n_test_groups >= n_groups:
            raise ValueError(
                f"n_test_groups must satisfy 1 <= n_test_groups < n_groups ({n_groups}), got {n_test_groups}"
            )
        if embargo_ms < 0:
            raise ValueError(f"embargo_ms must be >= 0, got {embargo_ms}")
        self.n_groups = int(n_groups)
        self.n_test_groups = int(n_test_groups)
        self.embargo_ms = int(embargo_ms)

    @property
    def n_splits(self) -> int:
        return math.comb(self.n_groups, self.n_test_groups)

    @property
    def n_paths(self) -> int:
        return math.comb(self.n_groups - 1, self.n_test_groups - 1)

    def get_n_splits(self) -> int:
        return self.n_splits

    def split_detailed(self, intervals: Sequence[tuple[int, int]]) -> Iterator[PurgedSplit]:
        norm = _validate_intervals(intervals, min_samples=self.n_groups)
        groups = _partition_ordered_groups(norm, self.n_groups)
        for split_id, combo in enumerate(itertools.combinations(range(self.n_groups), self.n_test_groups)):
            yield _build_split(split_id, norm, groups, combo, self.embargo_ms)

    def split(self, intervals: Sequence[tuple[int, int]]) -> Iterator[tuple[list[int], list[int]]]:
        for sp in self.split_detailed(intervals):
            yield list(sp.train_indices), list(sp.test_indices)

    def backtest_paths(self) -> list[list[tuple[int, int]]]:
        """Map each group g in 0..n_groups-1 across the phi = C(N-1, k-1) backtest paths.

        Returns ``n_paths`` paths; each path is a list of ``(split_id, group_id)``
        assignments covering all ``n_groups`` exactly once.
        """
        combos = list(itertools.combinations(range(self.n_groups), self.n_test_groups))
        # Path matrix: for each group g, collect all split_ids where g is a test group.
        per_group_splits: list[list[int]] = [[] for _ in range(self.n_groups)]
        for split_id, combo in enumerate(combos):
            for gid in combo:
                per_group_splits[gid].append(split_id)

        paths: list[list[tuple[int, int]]] = []
        for path_idx in range(self.n_paths):
            paths.append([(per_group_splits[gid][path_idx], gid) for gid in range(self.n_groups)])
        return paths
