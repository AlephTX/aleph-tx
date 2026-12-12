#!/usr/bin/env python3
"""Manifest-based `selection_dev`-only lakehouse coverage summary tool.

Pure Python stdlib (zero DuckDB/Parquet/third-party dependencies; `python3 -S` safe).

Security invariant:
  - Strictly allowlists ONLY `selection_dev` directories and manifests.
  - NEVER wildcard-scans `10_bronze_raw/*` or `20_silver_normalized/*` blindly.
  - Hard-excludes any directory, filename, campaign, or window matching
    `holdout`, `sealed`, `vault`, or `w41`..`w46` BEFORE opening any file.
  - Rejects symlinks and non-regular files to prevent symlink traversal into
    sealed holdout paths.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import stat
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Mapping, Sequence

TEN_HOUR_MS = 10 * 3_600_000
MAX_MANIFEST_BYTES = 16 * 1024 * 1024
HEALTHY_MIN_COVERAGE_PCT = 99.0
DEGRADED_MIN_COVERAGE_PCT = 95.0
HEALTHY_MAX_GAP_MS = 60_000

# Hard-exclude holdout / sealed / vault / W41-W46 tokens anywhere in path, campaign, or window.
FORBIDDEN_SCOPE_RE = re.compile(
    r"(?i)(hold[-_]?out|sealed|vault|(?<![a-z0-9])w(?:indow)?[-_]?4[1-6](?![a-z0-9]))"
)
_WINDOW_TOKEN_RE = re.compile(r"(?i)(?:^|[-_])(w\d{1,6})(?:$|[-_])")

# Explicit allowlisted `selection_dev` manifest roots under a lakehouse directory.
ALLOWLISTED_DEV_SUBDIRS: tuple[Path, ...] = (
    Path("10_bronze_raw") / "tokyo_selection_dev",
    Path("10_bronze_raw") / "selection_dev",
    Path("20_silver_normalized") / "tokyo_selection_dev",
    Path("20_silver_normalized") / "selection_dev",
    Path("manifests") / "tokyo_selection_dev",
    Path("manifests") / "selection_dev",
    Path("tokyo_selection_dev"),
    Path("selection_dev"),
)


def is_forbidden_scope_text(text: str) -> bool:
    """Return True if a path segment, campaign, role, or window matches sealed/holdout rules."""
    return FORBIDDEN_SCOPE_RE.search(text) is not None


def _finite_float(value: Any) -> float | None:
    if isinstance(value, bool) or value is None:
        return None
    try:
        parsed = float(value)
    except (TypeError, ValueError):
        return None
    return parsed if math.isfinite(parsed) else None


def _nonneg_int(value: Any, default: int = 0) -> int:
    if isinstance(value, bool) or value is None:
        return default
    if isinstance(value, int):
        return max(0, value)
    if isinstance(value, float) and math.isfinite(value) and value.is_integer():
        return max(0, int(value))
    return default


def _classify_status(
    *,
    coverage_pct: float,
    max_gap_ms: int,
    row_count: int,
    explicit_status: Any = None,
) -> str:
    if isinstance(explicit_status, str):
        norm = explicit_status.strip().lower()
        if norm in ("healthy", "degraded", "missing"):
            return norm
    if row_count <= 0 or coverage_pct < DEGRADED_MIN_COVERAGE_PCT:
        return "missing"
    if coverage_pct >= HEALTHY_MIN_COVERAGE_PCT and max_gap_ms <= HEALTHY_MAX_GAP_MS:
        return "healthy"
    return "degraded"


def _extract_window_id(manifest: Mapping[str, Any], fallback_stem: str) -> str:
    for key in ("window", "window_id"):
        raw = manifest.get(key)
        if isinstance(raw, str) and raw.strip():
            return raw.strip().lower()
    campaign_id = str(manifest.get("campaign_id") or fallback_stem).strip()
    match = _WINDOW_TOKEN_RE.search(campaign_id)
    if match:
        return match.group(1).lower()
    return campaign_id.lower() or fallback_stem.lower()


def _infer_stream_name(raw_source: str) -> str:
    low = raw_source.strip().lower()
    if "trade" in low:
        return "public_trades"
    if "funding" in low or "ctx" in low or "ticker" in low:
        return "funding_and_ctx"
    if "lifecycle" in low or "disconnect" in low or "clock" in low:
        return "feed_lifecycle"
    return "bbo_quotes"


def _manifest_declares_selection_dev(manifest: Mapping[str, Any]) -> bool:
    for key in ("split_role", "split", "role"):
        raw = manifest.get(key)
        if isinstance(raw, str) and raw.strip():
            return raw.strip().lower() == "selection_dev"
    return False


def _iter_allowlisted_manifest_paths(lakehouse_root: Path) -> list[Path]:
    """Enumerate regular `.json` files strictly inside allowlisted `selection_dev` subdirs.

    Prunes symlinks and any path matching `FORBIDDEN_SCOPE_RE` BEFORE opening files.
    """
    if lakehouse_root.is_symlink() or not lakehouse_root.is_dir():
        return []
    resolved_root = lakehouse_root.resolve()
    discovered: list[Path] = []
    seen_realpaths: set[Path] = set()

    for rel_sub in ALLOWLISTED_DEV_SUBDIRS:
        candidate_dir = lakehouse_root / rel_sub
        # Walk each path component to refuse symlinks along intermediate directories.
        cur = lakehouse_root
        unsafe = False
        for part in rel_sub.parts:
            cur = cur / part
            if cur.is_symlink() or is_forbidden_scope_text(part):
                unsafe = True
                break
        if unsafe or not candidate_dir.is_dir():
            continue
        resolved_sub = candidate_dir.resolve()
        if not resolved_sub.is_relative_to(resolved_root) or resolved_sub in seen_realpaths:
            continue
        seen_realpaths.add(resolved_sub)

        stack: list[Path] = [candidate_dir]
        while stack:
            current_dir = stack.pop()
            try:
                with os.scandir(current_dir) as entries:
                    children = sorted(entries, key=lambda e: e.name)
            except OSError:
                continue
            for entry in children:
                name = entry.name
                if name.startswith(".") or is_forbidden_scope_text(name):
                    continue
                try:
                    st = entry.stat(follow_symlinks=False)
                except OSError:
                    continue
                if stat.S_ISLNK(st.st_mode):
                    continue
                child_path = current_dir / name
                if stat.S_ISDIR(st.st_mode):
                    stack.append(child_path)
                elif stat.S_ISREG(st.st_mode) and name.endswith(".json"):
                    rel_posix = child_path.relative_to(lakehouse_root).as_posix()
                    if not is_forbidden_scope_text(rel_posix):
                        discovered.append(child_path)
    return sorted(discovered)


def _read_bounded_json(path: Path) -> dict[str, Any] | None:
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except OSError:
        return None
    try:
        with os.fdopen(fd, "rb") as handle:
            st = os.fstat(handle.fileno())
            if not stat.S_ISREG(st.st_mode) or st.st_size > MAX_MANIFEST_BYTES:
                return None
            raw = handle.read(MAX_MANIFEST_BYTES + 1)
    except OSError:
        return None
    if len(raw) > MAX_MANIFEST_BYTES:
        return None
    try:
        parsed = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    return parsed if isinstance(parsed, dict) else None


def _rows_from_manifest(manifest: Mapping[str, Any], fallback_stem: str) -> list[dict[str, Any]]:
    if not _manifest_declares_selection_dev(manifest):
        return []

    # Check top-level identifiers against sealed/holdout exclusion rules.
    for key in ("campaign_id", "window", "window_id", "capture_filename", "split_role", "split", "role"):
        raw = manifest.get(key)
        if isinstance(raw, str) and is_forbidden_scope_text(raw):
            return []

    window = _extract_window_id(manifest, fallback_stem)
    if is_forbidden_scope_text(window):
        return []

    span_ms = _nonneg_int(manifest.get("span_ms"), default=0)
    default_cov = _finite_float(manifest.get("coverage_pct"))
    if default_cov is None:
        default_cov = min(100.0, (span_ms / float(TEN_HOUR_MS)) * 100.0) if span_ms > 0 else 0.0
    default_cov = round(max(0.0, min(100.0, default_cov)), 2)
    default_max_gap = _nonneg_int(manifest.get("max_gap_ms"), default=0)

    out: list[dict[str, Any]] = []

    # Format A: explicit per-stream coverage records (`streams` or `coverage` or `rows`).
    explicit_list = manifest.get("streams")
    if not isinstance(explicit_list, list):
        explicit_list = manifest.get("coverage")
    if not isinstance(explicit_list, list):
        explicit_list = manifest.get("rows")
    if isinstance(explicit_list, list):
        for item in explicit_list:
            if not isinstance(item, Mapping):
                continue
            item_win = str(item.get("window") or window).strip().lower()
            if not item_win or is_forbidden_scope_text(item_win):
                continue
            venue = str(item.get("venue") or "").strip().lower()
            stream = str(item.get("stream") or "").strip().lower()
            if not venue or not stream or is_forbidden_scope_text(venue) or is_forbidden_scope_text(stream):
                continue
            cov_raw = _finite_float(item.get("coverage_pct"))
            cov = round(max(0.0, min(100.0, cov_raw if cov_raw is not None else default_cov)), 2)
            gap_count = _nonneg_int(item.get("gap_count"), default=0)
            max_gap_ms = _nonneg_int(item.get("max_gap_ms"), default=default_max_gap)
            row_count = _nonneg_int(item.get("row_count"), default=_nonneg_int(item.get("rows"), default=0))
            out.append(
                {
                    "window": item_win,
                    "venue": venue,
                    "stream": stream,
                    "coverage_pct": cov,
                    "gap_count": gap_count,
                    "max_gap_ms": max_gap_ms,
                    "row_count": row_count,
                    "status": _classify_status(
                        coverage_pct=cov,
                        max_gap_ms=max_gap_ms,
                        row_count=row_count,
                        explicit_status=item.get("status"),
                    ),
                }
            )
        return out

    # Format B: `quant_lakehouse.py` Bronze capture / segment-chain manifests.
    stream_counts = manifest.get("stream_record_counts")
    if isinstance(stream_counts, Mapping) and stream_counts:
        disconnects = manifest.get("disconnect_counts")
        disc_map = disconnects if isinstance(disconnects, Mapping) else {}
        per_pair: dict[tuple[str, str], dict[str, int]] = {}
        for raw_key, raw_count in sorted(stream_counts.items()):
            parts = str(raw_key).split(":")
            venue = parts[0].strip().lower() if parts else ""
            raw_source = parts[-1].strip().lower() if parts else ""
            if (
                not venue
                or venue == "collector"
                or is_forbidden_scope_text(venue)
                or is_forbidden_scope_text(raw_source)
            ):
                continue
            stream = _infer_stream_name(raw_source)
            bucket = per_pair.setdefault((venue, stream), {"row_count": 0, "gap_count": 0})
            bucket["row_count"] += _nonneg_int(raw_count, default=0)
            bucket["gap_count"] += _nonneg_int(disc_map.get(raw_source, disc_map.get(venue, 0)), default=0)
        for (venue, stream), metrics in sorted(per_pair.items()):
            row_count = metrics["row_count"]
            gap_count = metrics["gap_count"]
            cov = default_cov if row_count > 0 else 0.0
            out.append(
                {
                    "window": window,
                    "venue": venue,
                    "stream": stream,
                    "coverage_pct": cov,
                    "gap_count": gap_count,
                    "max_gap_ms": default_max_gap,
                    "row_count": row_count,
                    "status": _classify_status(
                        coverage_pct=cov,
                        max_gap_ms=default_max_gap,
                        row_count=row_count,
                    ),
                }
            )
        return out

    # Format C: `quant_lakehouse.py` Silver normalized staging manifests (`tables`).
    tables = manifest.get("tables")
    if isinstance(tables, Mapping) and tables:
        venue = str(manifest.get("venue") or "all").strip().lower()
        if is_forbidden_scope_text(venue):
            return []
        gap_count = _nonneg_int(manifest.get("gap_count"), default=0)
        for stream_name, t_meta in sorted(tables.items()):
            if not isinstance(t_meta, Mapping):
                continue
            norm_stream = str(stream_name).strip().lower()
            if not norm_stream or is_forbidden_scope_text(norm_stream):
                continue
            row_count = _nonneg_int(t_meta.get("rows"), default=0)
            cov_raw = _finite_float(t_meta.get("coverage_pct"))
            cov = round(
                max(0.0, min(100.0, cov_raw if cov_raw is not None else (default_cov if row_count > 0 else 0.0))),
                2,
            )
            max_gap = _nonneg_int(t_meta.get("max_gap_ms"), default=default_max_gap)
            out.append(
                {
                    "window": window,
                    "venue": venue,
                    "stream": norm_stream,
                    "coverage_pct": cov,
                    "gap_count": _nonneg_int(t_meta.get("gap_count"), default=gap_count),
                    "max_gap_ms": max_gap,
                    "row_count": row_count,
                    "status": _classify_status(
                        coverage_pct=cov,
                        max_gap_ms=max_gap,
                        row_count=row_count,
                        explicit_status=t_meta.get("status"),
                    ),
                }
            )
    return out


def build_dev_coverage_summary(
    lakehouse_root: Path,
    allowed_windows: Sequence[str] | None = None,
) -> dict[str, Any]:
    """Build a `selection_dev`-only coverage summary JSON payload from lakehouse manifests."""
    root = Path(lakehouse_root)
    allowed_set: set[str] | None = None
    if allowed_windows is not None:
        allowed_set = set()
        for raw_win in allowed_windows:
            token = str(raw_win).strip().lower()
            if not token:
                continue
            if is_forbidden_scope_text(token):
                raise ValueError(f"forbidden sealed/holdout window requested in allowed_windows: {raw_win!r}")
            allowed_set.add(token)

    dedup: dict[tuple[str, str, str], dict[str, Any]] = {}
    for manifest_path in _iter_allowlisted_manifest_paths(root):
        manifest = _read_bounded_json(manifest_path)
        if manifest is None:
            continue
        for row in _rows_from_manifest(manifest, manifest_path.stem):
            win = row["window"]
            if is_forbidden_scope_text(win):
                continue
            if allowed_set is not None and win not in allowed_set:
                continue
            key = (win, row["venue"], row["stream"])
            existing = dedup.get(key)
            if existing is None:
                dedup[key] = row
            else:
                # Merge duplicate `(window, venue, stream)` observations conservatively.
                merged_rows = existing["row_count"] + row["row_count"]
                merged_gaps = existing["gap_count"] + row["gap_count"]
                merged_max_gap = max(existing["max_gap_ms"], row["max_gap_ms"])
                merged_cov = min(existing["coverage_pct"], row["coverage_pct"])
                dedup[key] = {
                    "window": win,
                    "venue": row["venue"],
                    "stream": row["stream"],
                    "coverage_pct": merged_cov,
                    "gap_count": merged_gaps,
                    "max_gap_ms": merged_max_gap,
                    "row_count": merged_rows,
                    "status": _classify_status(
                        coverage_pct=merged_cov,
                        max_gap_ms=merged_max_gap,
                        row_count=merged_rows,
                    ),
                }

    rows = [dedup[k] for k in sorted(dedup.keys())]
    return {
        "scope": "selection_dev_only",
        "sealed_holdout_excluded": True,
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "rows": rows,
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--lakehouse",
        type=Path,
        required=True,
        help="Path to the AlephTX lakehouse root directory",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Optional output JSON path (prints to stdout when omitted)",
    )
    parser.add_argument(
        "--allowed-windows",
        default=None,
        help="Optional comma-separated selection_dev window allowlist (e.g. w35,w36)",
    )
    args = parser.parse_args(argv)

    allowed_windows: list[str] | None = None
    if args.allowed_windows is not None:
        allowed_windows = [tok.strip() for tok in args.allowed_windows.split(",") if tok.strip()]

    try:
        summary = build_dev_coverage_summary(args.lakehouse, allowed_windows=allowed_windows)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    encoded = json.dumps(summary, indent=2, sort_keys=True, allow_nan=False) + "\n"
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(encoded, encoding="utf-8")
    else:
        sys.stdout.write(encoded)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
