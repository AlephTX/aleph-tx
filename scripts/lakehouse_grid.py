#!/usr/bin/env python3
"""Shared read-only lakehouse helpers: receipt-causal fixed-step BBO grids and trades.

Grid semantics (causal, conservative): value at index ``i`` is the last tradable quote
whose ``available_at_ms`` is strictly before ``t0 + (i + 1) * step_ms``. A decision made
"at index i" therefore happens at wall time ``t0 + (i + 1) * step_ms`` and can only see
quotes that had already arrived. ``age_steps[i]`` counts steps since the last update so
callers can refuse to act on stale books.

Never opens ``lakehouse.duckdb`` (background pipelines may hold its lock); reads Hive
parquet partitions with an in-memory DuckDB capped at 2 GB / 2 threads.
"""

from __future__ import annotations

import glob
import heapq
import math
import os
import re
import stat
from bisect import bisect_left
from collections.abc import Collection, Iterator, Mapping, Sequence
from dataclasses import dataclass
from datetime import date, timedelta
from decimal import Decimal, InvalidOperation
from itertools import groupby
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    import numpy as np  # type: ignore[import-not-found]

TEN_HOURS_MS = 36_000_000

# Windows: W19 = selection_dev, W24 = holdout (untouched by these new strategies before
# parameter freeze), W23 = second holdout. Campaign ids verified on aleph 2026-11-26.
WINDOWS: dict[str, dict[str, str]] = {
    "w19": {
        "crypto": "tokyo-crypto-20261123T061504Z-w19",
        "rwa": "tokyo-rwa-20261123T061452Z-w19",
        "split": "selection_dev",
    },
    "w23": {
        "crypto": "tokyo-crypto-20261124T231506Z-w23",
        "rwa": "tokyo-rwa-20261124T231453Z-w23",
        "split": "holdout_2",
    },
    "w24": {
        "crypto": "tokyo-crypto-20261125T093007Z-w24",
        "rwa": "tokyo-rwa-20261125T092953Z-w24",
        "split": "holdout",
    },
}


@dataclass
class Grid:
    t0_ms: int
    step_ms: int
    bid: Any  # numpy arrays
    ask: Any
    bid_sz: Any
    ask_sz: Any
    age_steps: Any
    raw_events: int
    max_gap_ms: int
    cadence: dict | None = None
    book_capacity_id: Any = None

    @property
    def n(self) -> int:
        return int(len(self.bid))

    def mid(self):
        return 0.5 * (self.bid + self.ask)


def campaign_files(lakehouse: Path, dataset: str, venue: str, campaign_id: str) -> list[str]:
    pattern = (
        Path(lakehouse)
        / "parquet"
        / dataset
        / "collector_region=tokyo"
        / f"venue={venue}"
        / "utc_date=*"
        / f"campaign_id={campaign_id}"
        / "*.parquet"
    )
    return sorted(glob.glob(str(pattern)))


_WINDOW_SUFFIX_RE = re.compile(r"(?:^|[-_])(w\d+)$", re.IGNORECASE)
SEALED_WINDOWS: tuple[str, ...] = ("w41", "w42", "w43")
SEALED_WINDOW_NUMS: frozenset[int] = frozenset({41, 42, 43})
_SEALED_TOKEN_RE = re.compile(r"(?<![a-z0-9])w0*(41|42|43)(?![0-9])", re.IGNORECASE)
_STRICT_WINDOW_RE = re.compile(r"^w0*([1-9]\d*)$", re.IGNORECASE)


def _is_sealed_campaign(campaign_id: str, sealed_windows: Sequence[str]) -> bool:
    for win in sealed_windows:
        token = str(win).strip()
        if not token:
            continue
        if re.search(rf"(?<![a-z0-9]){re.escape(token)}(?![a-z0-9])", campaign_id, re.IGNORECASE):
            return True
    return False


def window_range(start: int, end: int) -> tuple[str, ...]:
    """Return canonical sorted window identifiers ``('w01', ..., 'wNN')`` inclusive."""
    return tuple(f"w{n:02d}" for n in range(start, end + 1))


def window_number(win_id: str) -> int:
    """Return positive integer index of a canonical ``wNN`` identifier."""
    m = _STRICT_WINDOW_RE.match(win_id)
    if not m:
        raise ValueError(f"Invalid canonical window identifier: {win_id!r}")
    return int(m.group(1))


def assert_no_sealed_reference(value: Any, *, field: str = "value") -> None:
    """Recursively reject sealed holdout identifiers (W41-W43) in any case, zero-padding, or suffix."""
    if isinstance(value, str):
        if _SEALED_TOKEN_RE.search(value) or _is_sealed_campaign(value, SEALED_WINDOWS):
            raise ValueError(f"Sealed holdout window reference forbidden in {field}: {value!r}")
        return
    if isinstance(value, Path):
        assert_no_sealed_reference(str(value), field=field)
        return
    if isinstance(value, Mapping):
        for k, v in value.items():
            assert_no_sealed_reference(k, field=f"{field}.key")
            assert_no_sealed_reference(v, field=f"{field}[{k!r}]")
        return
    if isinstance(value, (list, tuple, set, frozenset)):
        for idx, item in enumerate(value):
            assert_no_sealed_reference(item, field=f"{field}[{idx}]")


def parse_strict_window_id(raw: Any, *, field: str = "window") -> str:
    """Parse one explicit window token into canonical ``wNN`` form, rejecting blanks, sealed IDs, and junk."""
    if not isinstance(raw, str):
        raise ValueError(f"Invalid {field} (expected string): {raw!r}")
    if not raw or not raw.strip() or raw != raw.strip():
        raise ValueError(f"Invalid {field} (empty or padded with whitespace): {raw!r}")
    assert_no_sealed_reference(raw, field=field)
    m = _STRICT_WINDOW_RE.match(raw)
    if not m:
        raise ValueError(f"Invalid {field} format (expected wNN): {raw!r}")
    num = int(m.group(1))
    if num in SEALED_WINDOW_NUMS:
        raise ValueError(f"Sealed holdout window forbidden in {field}: {raw!r}")
    return f"w{num:02d}"


def parse_cli_windows_arg(raw: str | None) -> list[str] | None:
    """Parse CLI ``--windows`` strictly: only ``None`` selects split default; blanks/empty items/dupes error."""
    if raw is None:
        return None
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError("--windows must be a non-empty comma-separated list (omit flag to use split default)")
    out: list[str] = []
    seen: set[str] = set()
    for part in raw.split(","):
        cleaned = part.strip()
        if not cleaned:
            raise ValueError(f"--windows contains empty comma-separated item: {raw!r}")
        norm = parse_strict_window_id(cleaned, field="--windows")
        if norm in seen:
            raise ValueError(f"--windows contains duplicate window after normalization: {norm!r}")
        seen.add(norm)
        out.append(norm)
    return out


def resolve_track03_windows(
    split: str,
    window_ids: Sequence[str] | None,
    *,
    split_windows: Mapping[str, Sequence[str]],
    max_window_num: int,
    forbidden_window_nums: Collection[int] = (),
) -> tuple[str, ...]:
    """Validate Track 03 ``(split, window_ids)`` strictly before any filesystem discovery or data load."""
    assert_no_sealed_reference(split, field="split")
    if split not in split_windows:
        raise ValueError(f"Unsupported split {split!r}; expected one of {sorted(split_windows)}")
    forbidden = frozenset(forbidden_window_nums) | SEALED_WINDOW_NUMS
    allowed_list: list[str] = []
    for raw_w in split_windows[split]:
        norm = parse_strict_window_id(raw_w, field=f"split_windows[{split!r}]")
        num = window_number(norm)
        if num > max_window_num or num in forbidden:
            raise ValueError(f"Split {split!r} contains disallowed window {norm!r}")
        allowed_list.append(norm)
    allowed_ordered = tuple(sorted(set(allowed_list), key=window_number))
    allowed_set = set(allowed_ordered)

    if window_ids is None:
        return allowed_ordered
    if isinstance(window_ids, (str, bytes)):
        raise ValueError(f"window_ids must be a sequence of window strings or None, got {window_ids!r}")
    if len(window_ids) == 0:
        raise ValueError("Explicit window_ids cannot be empty; pass None to use the split default")

    requested: list[str] = []
    seen: set[str] = set()
    for item in window_ids:
        norm = parse_strict_window_id(item, field="window_ids")
        num = window_number(norm)
        if num in forbidden:
            raise ValueError(f"Window {norm!r} is forbidden (sealed or excluded)")
        if num > max_window_num:
            raise ValueError(f"Window {norm!r} exceeds hard upper bound w{max_window_num:02d}")
        if norm in seen:
            raise ValueError(f"Duplicate window after normalization: {norm!r}")
        if norm not in allowed_set:
            raise ValueError(
                f"Requested window {norm!r} is outside split {split!r} "
                f"(allowed: {allowed_ordered[0]}..{allowed_ordered[-1]})"
            )
        seen.add(norm)
        requested.append(norm)
    return tuple(sorted(requested, key=window_number))


def _validate_hive_dir(
    path: Path,
    *,
    root_resolved: Path,
    expected_parts: tuple[str, ...],
    field: str,
) -> Path | None:
    """Validate one Hive directory level BEFORE calling os.scandir/glob on it.

    Returns the canonical directory Path when ``path`` exists as a valid in-partition directory,
    ``None`` when it does not exist (or is a regular non-directory inside the partition), and
    raises ``ValueError`` on ANY sealed reference, symlink escape, or foreign partition alias.
    """
    assert_no_sealed_reference(str(path), field=field)
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return None
    except OSError as exc:
        raise ValueError(f"Hive directory {str(path)!r} could not be stat'd") from exc
    resolved = path.resolve(strict=False)
    assert_no_sealed_reference(str(resolved), field=f"{field}.resolved")
    try:
        rel = resolved.relative_to(root_resolved)
    except ValueError as exc:
        raise ValueError(
            f"Hive directory {str(path)!r} resolves outside lakehouse_dir ({resolved})"
        ) from exc
    if rel.parts != expected_parts:
        raise ValueError(
            f"Hive directory {str(path)!r} resolves outside its declared partition "
            f"{'/'.join(expected_parts)!r} ({resolved})"
        )
    if stat.S_ISLNK(st.st_mode):
        try:
            st = os.stat(resolved)
        except FileNotFoundError:
            return None
        except OSError as exc:
            raise ValueError(f"Hive directory {str(path)!r} could not be stat'd ({resolved})") from exc
    if not stat.S_ISDIR(st.st_mode):
        return None
    return resolved


def discover_track03_campaigns(
    lakehouse_dir: Path,
    split: str,
    window_ids: Sequence[str] | None,
    *,
    split_windows: Mapping[str, Sequence[str]],
    max_window_num: int,
    campaign_re: re.Pattern[str],
    forbidden_window_nums: Collection[int] = (),
    required_streams: Collection[str] = (),
) -> dict[str, dict[str, dict[str, str]]]:
    """Validate split/window bounds and every Hive directory level BEFORE any os.scandir."""
    allowed = resolve_track03_windows(
        split,
        window_ids,
        split_windows=split_windows,
        max_window_num=max_window_num,
        forbidden_window_nums=forbidden_window_nums,
    )
    root_base = validate_track03_input_path(lakehouse_dir, field="lakehouse_dir")
    root_resolved = root_base.resolve(strict=False)
    allowed_set = set(allowed)
    forbidden = frozenset(forbidden_window_nums) | SEALED_WINDOW_NUMS

    target_suffixes: dict[str, tuple[str, int]] = {}
    for target_win in allowed:
        target_num = window_number(target_win)
        target_suffixes[target_win] = (target_win, target_num)
        short_suffix = f"w{target_num}"
        if short_suffix != target_win:
            target_suffixes[short_suffix] = (target_win, target_num)

    prefix_parts = ("parquet", "bbo_quotes", "collector_region=tokyo")
    cur_dir: Path | None = root_base
    for idx, part in enumerate(prefix_parts):
        assert cur_dir is not None
        cur_dir = _validate_hive_dir(
            cur_dir / part,
            root_resolved=root_resolved,
            expected_parts=prefix_parts[: idx + 1],
            field="hive_dir",
        )
        if cur_dir is None:
            break

    discovered: dict[str, dict[str, dict[str, str]]] = {}
    if cur_dir is not None:
        with os.scandir(cur_dir) as venue_it:
            venue_names = sorted(e.name for e in venue_it if e.name.startswith("venue="))
        for venue_name in venue_names:
            venue_dir = _validate_hive_dir(
                cur_dir / venue_name,
                root_resolved=root_resolved,
                expected_parts=(*prefix_parts, venue_name),
                field="venue_dir",
            )
            if venue_dir is None:
                continue
            with os.scandir(venue_dir) as date_it:
                date_names = sorted(e.name for e in date_it if e.name.startswith("utc_date="))
            for date_name in date_names:
                date_dir = _validate_hive_dir(
                    venue_dir / date_name,
                    root_resolved=root_resolved,
                    expected_parts=(*prefix_parts, venue_name, date_name),
                    field="utc_date_dir",
                )
                if date_dir is None:
                    continue
                utc_date = date_name.split("utc_date=", 1)[-1]
                with os.scandir(date_dir) as camp_it:
                    camp_names = sorted(e.name for e in camp_it if e.name.startswith("campaign_id=tokyo-"))
                for camp_name in camp_names:
                    suffix = camp_name.rsplit("-", 1)[-1]
                    target_info = target_suffixes.get(suffix)
                    if target_info is None:
                        continue
                    target_win, target_num = target_info
                    camp_path = date_dir / camp_name
                    validate_track03_input_path(camp_path, field="campaign_path")
                    validated_camp = _validate_hive_dir(
                        camp_path,
                        root_resolved=root_resolved,
                        expected_parts=(*prefix_parts, venue_name, date_name, camp_name),
                        field="campaign_path",
                    )
                    if validated_camp is None:
                        continue
                    cid = camp_name.split("campaign_id=", 1)[-1]
                    assert_no_sealed_reference(cid, field="campaign_id")
                    m = campaign_re.match(cid)
                    if not m:
                        continue
                    stream_kind, win_num_str = m.group(1), m.group(2)
                    win_num = int(win_num_str)
                    if win_num != target_num or win_num < 1 or win_num > max_window_num or win_num in forbidden:
                        raise ValueError(f"Discovered campaign {cid!r} violated window bounds for {target_win!r}")
                    win_id = f"w{win_num:02d}"
                    if win_id not in allowed_set:
                        raise ValueError(f"Discovered window {win_id!r} outside allowed set for split={split!r}")
                    win_bucket = discovered.setdefault(win_id, {})
                    entry = win_bucket.get(stream_kind)
                    if entry is None or utc_date < entry["utc_date"]:
                        win_bucket[stream_kind] = {"campaign_id": cid, "utc_date": utc_date}

    out: dict[str, dict[str, dict[str, str]]] = {}
    for win_id in allowed:
        kinds = discovered.get(win_id)
        if not kinds:
            continue
        if required_streams and not all(req in kinds for req in required_streams):
            continue
        out[win_id] = kinds

    if window_ids is not None:
        missing = [w for w in allowed if w not in out]
        if missing:
            req_note = f" with streams {sorted(required_streams)}" if required_streams else ""
            raise ValueError(
                f"Requested window(s) {missing} not found under {lakehouse_dir} "
                f"for split={split!r}{req_note}"
            )
    return out


def classify_track03_evaluation(split: str, *, dev_splits: Collection[str]) -> str:
    """Explicitly separate independent evaluation from in-sample dev or mixed ``all`` diagnostics."""
    if split == "all":
        return "diagnostic_mixed_all"
    if split in dev_splits:
        return "diagnostic_in_sample"
    return "independent_evaluation"


def collect_campaign_ids(windows_map: Mapping[str, Mapping[str, Mapping[str, str]]]) -> list[str]:
    """Return sorted distinct campaign IDs from a ``{win_id: {stream: {'campaign_id': ...}}}`` map."""
    cids: set[str] = set()
    for streams in windows_map.values():
        for info in streams.values():
            cid = info.get("campaign_id")
            if isinstance(cid, str) and cid:
                cids.add(cid)
    return sorted(cids)


def validate_track03_input_path(path: Path | str, *, field: str = "input_path") -> Path:
    """Validate raw and resolved input paths against sealed holdout W41-W43 BEFORE any file read."""
    p = Path(path)
    assert_no_sealed_reference(str(p), field=field)
    assert_no_sealed_reference(str(p.resolve(strict=False)), field=f"{field}.resolved")
    return p


_HIVE_SEGMENT_FORBIDDEN = ("/", "\\", "..", "*", "?", "[", "]")
TRACK03_PROVENANCE_VERSION = 2


def campaign_parquet_files(
    lakehouse_dir: Path | str,
    dataset: str,
    venue: str,
    utc_date: str,
    campaign_id: str,
    *,
    expected_window: str | None = None,
    allowed_windows: Collection[str] | None = None,
) -> list[str]:
    """Glob cross-midnight Hive parquet files and fail-closed on ANY sealed or mismatched shard."""
    root = validate_track03_input_path(lakehouse_dir, field="lakehouse_dir")
    for name, val in (
        ("dataset", dataset),
        ("venue", venue),
        ("utc_date", utc_date),
        ("campaign_id", campaign_id),
    ):
        if not isinstance(val, str) or not val.strip():
            raise ValueError(f"{name} must be a non-empty string, got {val!r}")
        if any(tok in val for tok in _HIVE_SEGMENT_FORBIDDEN):
            raise ValueError(f"{name} contains forbidden path/glob characters: {val!r}")
        assert_no_sealed_reference(val, field=name)
    win_m = _WINDOW_SUFFIX_RE.search(campaign_id)
    if not win_m:
        raise ValueError(f"campaign_id {campaign_id!r} lacks canonical window suffix")
    cid_win = parse_strict_window_id(win_m.group(1), field="campaign_id")
    if expected_window is not None:
        norm_exp = parse_strict_window_id(expected_window, field="expected_window")
        if cid_win != norm_exp:
            raise ValueError(f"campaign_id {campaign_id!r} window {cid_win!r} != expected_window {norm_exp!r}")
    if allowed_windows is not None:
        allowed_set = {parse_strict_window_id(w, field="allowed_windows") for w in allowed_windows}
        if cid_win not in allowed_set:
            raise ValueError(f"campaign_id {campaign_id!r} window {cid_win!r} is outside allowed_windows")

    if len(utc_date) != 10:
        raise ValueError(f"utc_date must be YYYY-MM-DD, got {utc_date!r}")
    try:
        parsed_date = date.fromisoformat(utc_date)
    except ValueError as exc:
        raise ValueError(f"utc_date must be valid YYYY-MM-DD, got {utc_date!r}") from exc
    date_dirs = [utc_date, (parsed_date + timedelta(days=1)).isoformat()]
    allowed_date_parts = {f"utc_date={d}" for d in date_dirs}

    root_resolved = root.resolve(strict=False)
    root_exists = root.exists()
    expected_campaign_dir = f"campaign_id={campaign_id}"
    expected_venue_dir = f"venue={venue}"
    prefix_parts = ("parquet", dataset, "collector_region=tokyo", expected_venue_dir)
    venue_dir: Path | None = root
    for idx, part in enumerate(prefix_parts):
        assert venue_dir is not None
        venue_dir = _validate_hive_dir(
            venue_dir / part,
            root_resolved=root_resolved,
            expected_parts=prefix_parts[: idx + 1],
            field="hive_dir",
        )
        if venue_dir is None:
            return []
    assert venue_dir is not None

    validated: list[str] = []
    seen_inodes: dict[tuple[int, int], str] = {}
    for d in date_dirs:
        date_part = f"utc_date={d}"
        date_dir = _validate_hive_dir(
            venue_dir / date_part,
            root_resolved=root_resolved,
            expected_parts=(*prefix_parts, date_part),
            field="utc_date_dir",
        )
        if date_dir is None:
            continue
        camp_dir = _validate_hive_dir(
            date_dir / expected_campaign_dir,
            root_resolved=root_resolved,
            expected_parts=(*prefix_parts, date_part, expected_campaign_dir),
            field="campaign_dir",
        )
        if camp_dir is None:
            continue
        with os.scandir(camp_dir) as shard_it:
            shard_names = sorted(
                e.name
                for e in shard_it
                if not e.name.startswith(".") and e.name.endswith(".parquet")
            )
        for shard_name in shard_names:
            fp_path = camp_dir / shard_name
            fp = str(fp_path)
            assert_no_sealed_reference(fp, field="parquet_shard")
            fp_resolved = fp_path.resolve(strict=False)
            assert_no_sealed_reference(str(fp_resolved), field="parquet_shard.resolved")
            if fp_path.parent.name != expected_campaign_dir:
                raise ValueError(
                    f"Parquet shard {fp!r} does not belong to {expected_campaign_dir!r}"
                )
            try:
                rel = fp_resolved.relative_to(root_resolved)
            except ValueError as exc:
                raise ValueError(
                    f"Parquet shard {fp!r} resolves outside lakehouse_dir ({fp_resolved})"
                ) from exc
            if (
                len(rel.parts) != 7
                or rel.parts[0] != "parquet"
                or rel.parts[1] != dataset
                or rel.parts[2] != "collector_region=tokyo"
                or rel.parts[3] != expected_venue_dir
                or rel.parts[4] not in allowed_date_parts
                or rel.parts[5] != expected_campaign_dir
                or rel.parts[6].startswith(".")
                or not rel.parts[6].endswith(".parquet")
            ):
                raise ValueError(
                    f"Parquet shard {fp!r} resolves to foreign Hive partition {rel.as_posix()!r} "
                    f"(expected dataset={dataset!r}, venue={venue!r}, dates={date_dirs!r}, campaign={campaign_id!r})"
                )
            canonical = str(fp_resolved)
            if root_exists:
                try:
                    st = os.stat(fp_resolved)
                except OSError as exc:
                    raise ValueError(f"Parquet shard {fp!r} could not be stat'd ({fp_resolved})") from exc
                if not stat.S_ISREG(st.st_mode):
                    raise ValueError(f"Parquet shard {fp!r} does not resolve to a regular file ({fp_resolved})")
                if st.st_nlink != 1:
                    raise ValueError(
                        f"Parquet shard {fp!r} has ambiguous hardlink count st_nlink={st.st_nlink}; "
                        f"cannot prove single-partition provenance"
                    )
                file_id = (st.st_dev, st.st_ino)
                prev = seen_inodes.get(file_id)
                if prev is not None and prev != canonical:
                    raise ValueError(
                        f"Parquet shards {prev!r} and {canonical!r} share the same file identity {file_id}"
                    )
                seen_inodes[file_id] = canonical
            validated.append(canonical)
    return sorted(set(validated))


def validate_track03_training_provenance(
    provenance: Any,
    *,
    expected_schema: str,
    dev_splits: Collection[str],
    dev_split_windows: Mapping[str, Collection[str]] | None,
    allowed_dev_windows: Collection[str],
    eval_split: str,
    eval_windows: Sequence[str],
    artifact_label: str,
) -> dict[str, Any]:
    """Validate explicit dev-only training provenance, campaign-window bijectivity, and non-leakage."""
    if not isinstance(provenance, Mapping):
        raise ValueError(f"{artifact_label} missing explicit training provenance object")
    assert_no_sealed_reference(provenance, field=artifact_label)
    prov_ver = provenance.get("provenance_version")
    if type(prov_ver) is not int or prov_ver != TRACK03_PROVENANCE_VERSION:
        raise ValueError(
            f"{artifact_label}.provenance_version mismatch: got {prov_ver!r}, "
            f"expected {TRACK03_PROVENANCE_VERSION}; legacy unverified artifacts are diagnostic-only "
            f"and cannot be imported for independent evaluation"
        )
    prov_schema = provenance.get("source_schema")
    if prov_schema != expected_schema:
        raise ValueError(
            f"{artifact_label}.source_schema mismatch: got {prov_schema!r}, expected {expected_schema!r}"
        )
    train_split = provenance.get("training_split")
    raw_train_windows = provenance.get("training_windows")
    raw_train_campaigns = provenance.get("training_campaigns")
    config_source = provenance.get("config_source")

    if not isinstance(train_split, str) or train_split not in dev_splits:
        raise ValueError(
            f"{artifact_label} training_split {train_split!r} is not an eligible dev split "
            f"(expected one of {sorted(dev_splits)})"
        )
    if (
        not isinstance(raw_train_windows, Sequence)
        or isinstance(raw_train_windows, (str, bytes))
        or not raw_train_windows
    ):
        raise ValueError(f"{artifact_label} training_windows must be a non-empty list")

    allowed_dev_set = {parse_strict_window_id(w, field="allowed_dev_windows") for w in allowed_dev_windows}
    split_allowed_set: set[str] | None = None
    if dev_split_windows is not None:
        if train_split not in dev_split_windows:
            raise ValueError(f"{artifact_label} training_split {train_split!r} missing from dev_split_windows")
        split_allowed_set = {
            parse_strict_window_id(w, field=f"dev_split_windows[{train_split!r}]")
            for w in dev_split_windows[train_split]
        }

    train_windows: list[str] = []
    seen_tw: set[str] = set()
    for raw_w in raw_train_windows:
        norm_w = parse_strict_window_id(raw_w, field=f"{artifact_label}.training_windows")
        if norm_w in seen_tw:
            raise ValueError(f"{artifact_label} has duplicate training window {norm_w!r}")
        if norm_w not in allowed_dev_set:
            raise ValueError(
                f"{artifact_label} training window {norm_w!r} is outside allowed dev windows "
                f"(legacy W21 or OOS contamination is disallowed for independent evaluation)"
            )
        if split_allowed_set is not None and norm_w not in split_allowed_set:
            raise ValueError(
                f"{artifact_label} training window {norm_w!r} is outside declared training_split {train_split!r}"
            )
        seen_tw.add(norm_w)
        train_windows.append(norm_w)
    train_windows.sort(key=window_number)

    if (
        not isinstance(raw_train_campaigns, Sequence)
        or isinstance(raw_train_campaigns, (str, bytes))
        or not raw_train_campaigns
    ):
        raise ValueError(f"{artifact_label} missing non-empty training_campaigns provenance")
    train_campaigns: list[str] = []
    campaign_windows: set[str] = set()
    for cid in raw_train_campaigns:
        if not isinstance(cid, str) or not cid.strip():
            raise ValueError(f"{artifact_label} contains invalid campaign ID: {cid!r}")
        assert_no_sealed_reference(cid, field=f"{artifact_label}.training_campaigns")
        win_m = _WINDOW_SUFFIX_RE.search(cid)
        if not win_m:
            raise ValueError(f"{artifact_label} campaign ID lacks window suffix: {cid!r}")
        cid_win = parse_strict_window_id(win_m.group(1), field=f"{artifact_label}.training_campaigns")
        if cid_win not in allowed_dev_set:
            raise ValueError(f"{artifact_label} campaign {cid!r} belongs to non-dev window {cid_win!r}")
        if cid_win not in seen_tw:
            raise ValueError(
                f"{artifact_label} campaign {cid!r} window {cid_win!r} "
                f"is not listed in training_windows {train_windows}"
            )
        campaign_windows.add(cid_win)
        train_campaigns.append(cid)
    missing_camp_wins = sorted(seen_tw - campaign_windows, key=window_number)
    if missing_camp_wins:
        raise ValueError(
            f"{artifact_label} training_windows {missing_camp_wins} have no matching training_campaigns"
        )
    train_campaigns = sorted(set(train_campaigns))

    if not isinstance(config_source, str) or not config_source.strip():
        raise ValueError(f"{artifact_label} missing config_source provenance")
    assert_no_sealed_reference(config_source, field=f"{artifact_label}.config_source")

    norm_eval = [parse_strict_window_id(w, field="eval_windows") for w in eval_windows]
    if not norm_eval:
        raise ValueError("eval_windows must be non-empty")
    eval_class = classify_track03_evaluation(eval_split, dev_splits=dev_splits)
    if eval_class == "independent_evaluation":
        overlap = sorted(set(train_windows) & set(norm_eval), key=window_number)
        if overlap:
            raise ValueError(f"{artifact_label} training windows overlap evaluation windows: {overlap}")
        max_train = max(window_number(w) for w in train_windows)
        min_eval = min(window_number(w) for w in norm_eval)
        if max_train >= min_eval:
            raise ValueError(
                f"{artifact_label} training windows (max w{max_train:02d}) do not strictly precede "
                f"independent evaluation windows (min w{min_eval:02d})"
            )

    result: dict[str, Any] = {
        "provenance_version": TRACK03_PROVENANCE_VERSION,
        "source_schema": expected_schema,
        "training_split": train_split,
        "training_windows": train_windows,
        "training_campaigns": train_campaigns,
        "config_source": config_source,
    }
    raw_disc_windows = provenance.get("discovered_windows")
    seen_dw: set[str] | None = None
    if raw_disc_windows is not None:
        if (
            not isinstance(raw_disc_windows, Sequence)
            or isinstance(raw_disc_windows, (str, bytes))
            or not raw_disc_windows
        ):
            raise ValueError(f"{artifact_label} discovered_windows must be a non-empty list when present")
        disc_windows: list[str] = []
        seen_dw = set()
        for raw_w in raw_disc_windows:
            norm_w = parse_strict_window_id(raw_w, field=f"{artifact_label}.discovered_windows")
            if norm_w in seen_dw:
                raise ValueError(f"{artifact_label} has duplicate discovered window {norm_w!r}")
            if norm_w not in allowed_dev_set:
                raise ValueError(f"{artifact_label} discovered window {norm_w!r} is outside allowed dev windows")
            if split_allowed_set is not None and norm_w not in split_allowed_set:
                raise ValueError(
                    f"{artifact_label} discovered window {norm_w!r} is outside declared training_split {train_split!r}"
                )
            seen_dw.add(norm_w)
            disc_windows.append(norm_w)
        if not seen_tw.issubset(seen_dw):
            raise ValueError(
                f"{artifact_label} training_windows {train_windows} "
                f"must be a subset of discovered_windows {disc_windows}"
            )
        disc_windows.sort(key=window_number)
        result["discovered_windows"] = disc_windows
    raw_disc_campaigns = provenance.get("discovered_campaigns")
    if raw_disc_campaigns is not None:
        if (
            not isinstance(raw_disc_campaigns, Sequence)
            or isinstance(raw_disc_campaigns, (str, bytes))
            or not raw_disc_campaigns
        ):
            raise ValueError(f"{artifact_label} discovered_campaigns must be a non-empty list when present")
        disc_campaigns: list[str] = []
        disc_camp_windows: set[str] = set()
        for cid in raw_disc_campaigns:
            if not isinstance(cid, str) or not cid.strip():
                raise ValueError(f"{artifact_label} contains invalid discovered campaign ID: {cid!r}")
            assert_no_sealed_reference(cid, field=f"{artifact_label}.discovered_campaigns")
            win_m = _WINDOW_SUFFIX_RE.search(cid)
            if not win_m:
                raise ValueError(f"{artifact_label} discovered campaign ID lacks window suffix: {cid!r}")
            cid_win = parse_strict_window_id(win_m.group(1), field=f"{artifact_label}.discovered_campaigns")
            if cid_win not in allowed_dev_set:
                raise ValueError(
                    f"{artifact_label} discovered campaign {cid!r} belongs to non-dev window {cid_win!r}"
                )
            if split_allowed_set is not None and cid_win not in split_allowed_set:
                raise ValueError(
                    f"{artifact_label} discovered campaign {cid!r} window {cid_win!r} "
                    f"is outside declared training_split {train_split!r}"
                )
            if seen_dw is not None and cid_win not in seen_dw:
                raise ValueError(
                    f"{artifact_label} discovered campaign {cid!r} window {cid_win!r} "
                    f"is not listed in discovered_windows {sorted(seen_dw, key=window_number)}"
                )
            disc_camp_windows.add(cid_win)
            disc_campaigns.append(cid)
        disc_campaigns_sorted = sorted(set(disc_campaigns))
        if not set(train_campaigns).issubset(set(disc_campaigns_sorted)):
            raise ValueError(
                f"{artifact_label} training_campaigns {train_campaigns} must be a subset of "
                f"discovered_campaigns {disc_campaigns_sorted}"
            )
        if seen_dw is not None:
            missing_disc_wins = sorted(seen_dw - disc_camp_windows, key=window_number)
            if missing_disc_wins:
                raise ValueError(
                    f"{artifact_label} discovered_windows {missing_disc_wins} have no matching discovered_campaigns"
                )
        result["discovered_campaigns"] = disc_campaigns_sorted

    has_explicit_discovered = "discovered_windows" in result and "discovered_campaigns" in result
    raw_precision = provenance.get("fit_scope_precision")
    if raw_precision is not None:
        if raw_precision not in ("contributing_rows", "discovered_or_legacy_unspecified"):
            raise ValueError(
                f"{artifact_label} has invalid fit_scope_precision {raw_precision!r}"
            )
        if raw_precision == "contributing_rows" and not has_explicit_discovered:
            raise ValueError(
                f"{artifact_label} declares fit_scope_precision='contributing_rows' without "
                f"discovered_windows and discovered_campaigns"
            )
        result["fit_scope_precision"] = raw_precision
    else:
        result["fit_scope_precision"] = (
            "contributing_rows" if has_explicit_discovered else "discovered_or_legacy_unspecified"
        )
    return result


def validate_track03_external_input_provenance(
    *,
    has_external_input: bool,
    provenance: Any,
    expected_schema: str,
    dev_splits: Collection[str],
    dev_split_windows: Mapping[str, Collection[str]] | None,
    allowed_dev_windows: Collection[str],
    eval_split: str,
    eval_windows: Sequence[str],
    artifact_label: str,
) -> dict[str, Any] | None:
    """Enforce verified training provenance at shared Python/CLI evaluation entrypoints BEFORE data access."""
    if not has_external_input:
        if provenance is not None:
            raise ValueError(f"{artifact_label} provenance supplied without external input")
        return None
    if provenance is None:
        eval_class = classify_track03_evaluation(eval_split, dev_splits=dev_splits)
        if eval_class == "independent_evaluation":
            raise ValueError(
                f"External {artifact_label} without verified training provenance cannot be used for "
                f"independent evaluation (split={eval_split!r}); provide validated provenance or run diagnostically"
            )
        return None
    return validate_track03_training_provenance(
        provenance,
        expected_schema=expected_schema,
        dev_splits=dev_splits,
        dev_split_windows=dev_split_windows,
        allowed_dev_windows=allowed_dev_windows,
        eval_split=eval_split,
        eval_windows=eval_windows,
        artifact_label=artifact_label,
    )


def validate_imported_track03_artifact(
    src: Any,
    *,
    expected_schema: str,
    dev_splits: Collection[str],
    allowed_dev_windows: Collection[str],
    eval_split: str,
    eval_windows: Sequence[str],
    provenance_key: str,
    artifact_label: str,
    dev_split_windows: Mapping[str, Collection[str]] | None = None,
) -> dict[str, Any]:
    """Validate version and explicit dev-only training provenance; never infer training windows from eval windows."""
    if not isinstance(src, Mapping):
        raise ValueError(f"{artifact_label} must be a JSON object")
    assert_no_sealed_reference(src, field=artifact_label)
    schema = src.get("schema")
    if schema != expected_schema:
        raise ValueError(f"{artifact_label} schema mismatch: got {schema!r}, expected {expected_schema!r}")

    embedded = src.get(provenance_key)
    if embedded is None:
        raise ValueError(
            f"{artifact_label} missing explicit '{provenance_key}'; legacy or unattributed artifacts "
            f"cannot be imported as verified training provenance"
        )
    return validate_track03_training_provenance(
        embedded,
        expected_schema=expected_schema,
        dev_splits=dev_splits,
        dev_split_windows=dev_split_windows,
        allowed_dev_windows=allowed_dev_windows,
        eval_split=eval_split,
        eval_windows=eval_windows,
        artifact_label=f"{artifact_label}.{provenance_key}",
    )


def discover_campaigns(
    lakehouse: Path | str,
    dataset: str,
    venue: str,
    *,
    exclude_sealed: bool = True,
    sealed_windows: Sequence[str] = ("w41", "w42", "w43"),
) -> list[dict[str, Any]]:
    """Discover Hive-partitioned campaign parquet directories for ``(dataset, venue)``.

    Excludes sealed holdout windows (``w41``, ``w42``, ``w43``) by default; pass
    ``exclude_sealed=False`` only during authorized blind evaluation.
    """
    pattern = (
        Path(lakehouse)
        / "parquet"
        / dataset
        / "collector_region=*"
        / f"venue={venue}"
        / "utc_date=*"
        / "campaign_id=*"
    )
    by_cid: dict[str, dict[str, Any]] = {}
    for dir_str in sorted(glob.glob(str(pattern))):
        camp_dir = Path(dir_str)
        if not camp_dir.is_dir():
            continue
        parquet_files = sorted(str(p) for p in camp_dir.glob("*.parquet") if p.is_file())
        if not parquet_files:
            continue
        cid = camp_dir.name.split("campaign_id=", 1)[1]
        utc_date_dir = camp_dir.parent.name
        utc_date = utc_date_dir.split("utc_date=", 1)[1] if "utc_date=" in utc_date_dir else utc_date_dir
        sealed = _is_sealed_campaign(cid, sealed_windows)
        if exclude_sealed and sealed:
            continue
        win_match = _WINDOW_SUFFIX_RE.search(cid)
        window = win_match.group(1).lower() if win_match else None
        if cid not in by_cid:
            by_cid[cid] = {
                "campaign_id": cid,
                "dataset": dataset,
                "venue": venue,
                "utc_date": utc_date,
                "window": window,
                "sealed": sealed,
                "files": parquet_files,
            }
        else:
            by_cid[cid]["files"] = sorted(set(by_cid[cid]["files"]) | set(parquet_files))

    return sorted(by_cid.values(), key=lambda c: (c["utc_date"], c["campaign_id"]))


def connect():
    import duckdb  # type: ignore[import-not-found]

    con = duckdb.connect(":memory:")
    con.execute("SET preserve_insertion_order=false; SET threads=2; SET memory_limit='2GB';")
    return con


def _sql_list(files: Sequence[str]) -> str:
    return "[" + ", ".join("'" + f.replace("'", "''") + "'" for f in files) + "]"


DIRECT_BBO_MIN_EXCESS_PCT = 35
BARRIER_EVENTS: tuple[str, ...] = (
    "disconnect",
    "clock_refresh",
    "sequence_gap",
    "end",
    "segment_start",
    "segment_end",
)


def load_bucket_rows(
    con,
    files: Sequence[str],
    market: str,
    step_ms: int,
    *,
    with_capacity_id: bool = False,
    preserve_book_retirements: bool = False,
    lifecycle_files: Sequence[str] | None = None,
    lifecycle_venue: str | None = None,
):
    """Return (bucket, bid, ask, bid_sz, ask_sz) numpy columns plus raw stats.

    When ``lifecycle_files`` is provided, matching ``BARRIER_EVENTS`` rows
    (``disconnect``, ``clock_refresh``, ``sequence_gap``, ``end``,
    ``segment_start``, ``segment_end``) are injected as ``book_is_tradable = FALSE``
    so ``build_grid`` masks quotes across outages instead of forward-filling stale
    prices. Same-millisecond/same-sequence ties resolve conservatively to the
    barrier (``book_is_tradable ASC``).
    """
    if not files:
        return None, {"raw_events": 0, "max_gap_ms": 0}
    src = _sql_list(files)
    relation = f"read_parquet({src}, union_by_name=true)" if with_capacity_id else f"read_parquet({src})"
    selected_rows = f"""
        SELECT * FROM {relation}
        WHERE market = ? AND tradable AND bid_px_f64 > 0 AND ask_px_f64 > bid_px_f64
          AND isfinite(bid_px_f64) AND isfinite(ask_px_f64)
    """
    capacity_sql = ""
    direct_rows = None
    if with_capacity_id:
        names = {row[0] for row in con.execute(f"DESCRIBE SELECT * FROM {relation}").fetchall()}
        if {"raw_source", "raw_source_time", "venue_seq"} <= names:
            exact_price_checks = "".join(
                f" OR min({price}) IS DISTINCT FROM max({price}) OR count({price}) NOT IN (0, count(*))"
                for price in ("bid_px", "ask_px") if price in names
            )
            prices_sql = "".join(f", {price}" for price in ("bid_px", "ask_px") if price in names)
            ranked_rows = f"""
                SELECT available_at_ms, sequence, bid_px_f64, ask_px_f64, bid_sz, ask_sz,
                       raw_source, raw_source_time, venue_seq{prices_sql},
                       CASE WHEN raw_source IN ('lighter', 'lighter_robinhood')
                                 AND raw_source_time > 0 AND venue_seq > 0
                            THEN dense_rank() OVER (ORDER BY raw_source, raw_source_time, venue_seq)
                       END AS native_capacity_id
                FROM market_quotes
            """
            match_key = """
                ON r.available_at_ms IS NOT DISTINCT FROM d.available_at_ms
               AND r.sequence IS NOT DISTINCT FROM d.sequence
            """
            aggregate = f"""
                SELECT r.available_at_ms, r.sequence, min(bid_px_f64) AS bid_px_f64,
                       min(ask_px_f64) AS ask_px_f64, min(bid_sz) AS bid_sz, min(ask_sz) AS ask_sz,
                       max(native_capacity_id) AS capacity_id
                FROM ranked r {{join_clause}}
                GROUP BY r.available_at_ms, r.sequence
                HAVING CASE
                    WHEN min(bid_px_f64) IS DISTINCT FROM max(bid_px_f64)
                      OR min(ask_px_f64) IS DISTINCT FROM max(ask_px_f64)
                      OR min(bid_sz) IS DISTINCT FROM max(bid_sz) OR count(bid_sz) NOT IN (0, count(*))
                      OR min(ask_sz) IS DISTINCT FROM max(ask_sz) OR count(ask_sz) NOT IN (0, count(*))
                      {exact_price_checks}
                      OR min(raw_source) IS DISTINCT FROM max(raw_source) OR count(raw_source) NOT IN (0, count(*))
                      OR min(raw_source_time) IS DISTINCT FROM max(raw_source_time)
                      OR count(raw_source_time) NOT IN (0, count(*))
                      OR min(venue_seq) IS DISTINCT FROM max(venue_seq) OR count(venue_seq) NOT IN (0, count(*))
                      OR min(native_capacity_id) IS DISTINCT FROM max(native_capacity_id)
                      OR count(native_capacity_id) NOT IN (0, count(*))
                    THEN error('conflicting BBO on identical collector receipt')
                    ELSE true
                END
            """
            direct_rows = f"""
                WITH market_quotes AS NOT MATERIALIZED ({selected_rows}),
                ranked AS NOT MATERIALIZED ({ranked_rows})
                {aggregate.format(join_clause="")}
            """
            selected_rows = f"""
                WITH market_quotes AS NOT MATERIALIZED ({selected_rows}),
                repeated_keys AS MATERIALIZED (
                    SELECT available_at_ms, sequence FROM market_quotes
                    GROUP BY available_at_ms, sequence HAVING count(*) > 1
                ), ranked AS MATERIALIZED ({ranked_rows})
                SELECT r.available_at_ms, r.sequence, bid_px_f64, ask_px_f64, bid_sz, ask_sz,
                       native_capacity_id AS capacity_id
                FROM ranked r ANTI JOIN repeated_keys d {match_key}
                UNION ALL
                {aggregate.format(join_clause="SEMI JOIN repeated_keys d " + match_key)}
            """
            capacity_sql = ", capacity_id"
    receipt_order = "available_at_ms, sequence" if direct_rows is not None else "available_at_ms"
    key_lags = """
        , sequence, LAG(sequence) OVER arrivals AS prev_sequence,
        LAG(true, 1, false) OVER arrivals AS has_prev
    """ if direct_rows is not None else ""
    excess_count = """
        , count(*) FILTER (WHERE has_prev AND available_at_ms IS NOT DISTINCT FROM p
                           AND sequence IS NOT DISTINCT FROM prev_sequence)
    """ if direct_rows is not None else ""
    stats = con.execute(
        f"""
        WITH s AS (
          SELECT available_at_ms, LAG(available_at_ms) OVER arrivals AS p {key_lags}
          FROM {relation}
          WHERE market = ? AND tradable AND bid_px_f64 > 0 AND ask_px_f64 > bid_px_f64
            AND isfinite(bid_px_f64) AND isfinite(ask_px_f64)
          WINDOW arrivals AS (ORDER BY {receipt_order})
        )
        SELECT COUNT(*), COALESCE(MAX(available_at_ms - p), 0),
               COALESCE(quantile_cont(available_at_ms - p, 0.5), 0),
               COALESCE(quantile_cont(available_at_ms - p, 0.9), 0),
               (SELECT string_agg(DISTINCT transport, ',') FROM {relation} WHERE market = ?) {excess_count}
        FROM s
        """,
        [market, market],
    ).fetchone()
    if direct_rows is not None and stats[0] and stats[5] * 100 >= stats[0] * DIRECT_BBO_MIN_EXCESS_PCT:
        selected_rows = direct_rows
    source_args: list[Any] = [market]
    validity_column = validity_order = ""
    track_validity = preserve_book_retirements or bool(lifecycle_files)
    if track_validity:
        # Preserve observed empty/crossed books and feed_lifecycle barriers as NaN updates.
        quote_columns = f"available_at_ms, sequence, bid_px_f64, ask_px_f64, bid_sz, ask_sz{capacity_sql}"
        unions = [f"SELECT {quote_columns}, TRUE AS book_is_tradable FROM ({selected_rows}) valid_quotes"]
        if preserve_book_retirements:
            unions.append(
                f"SELECT available_at_ms, sequence, FALSE AS book_is_tradable "
                f"FROM {relation} WHERE market = ? AND tradable IS FALSE"
            )
            source_args.append(market)
        if lifecycle_files:
            lfc_src = _sql_list(lifecycle_files)
            lfc_rel = f"read_parquet({lfc_src}, union_by_name=true)"
            lfc_cols = {row[0] for row in con.execute(f"DESCRIBE SELECT * FROM {lfc_rel}").fetchall()}
            seq_expr = "COALESCE(sequence, 0)" if "sequence" in lfc_cols else "0::BIGINT"
            where_parts = [
                f"event IN ({_sql_list(BARRIER_EVENTS)})",
                "available_at_ms IS NOT NULL",
            ]
            if "market" in lfc_cols:
                where_parts.append("(market IS NULL OR market = '' OR market = ?)")
                source_args.append(market)
            if lifecycle_venue is not None:
                venue_preds = []
                if "venue" in lfc_cols:
                    venue_preds.append("venue = ?")
                    source_args.append(lifecycle_venue)
                if "raw_source" in lfc_cols:
                    venue_preds.append("raw_source = ?")
                    source_args.append(lifecycle_venue)
                if venue_preds:
                    where_parts.append("(" + " OR ".join(venue_preds) + ")")
            unions.append(
                f"SELECT available_at_ms, {seq_expr} AS sequence, FALSE AS book_is_tradable "
                f"FROM {lfc_rel} WHERE {' AND '.join(where_parts)}"
            )
        selected_rows = "\nUNION ALL BY NAME\n".join(unions)
        validity_column = ", book_is_tradable"
        validity_order = ", book_is_tradable ASC"
    cols = con.execute(
        f"""
        SELECT (available_at_ms // {int(step_ms)}) AS b,
               bid_px_f64 AS bid,
               ask_px_f64 AS ask,
               CAST(bid_sz AS DOUBLE) AS bsz,
               CAST(ask_sz AS DOUBLE) AS asz{capacity_sql}{validity_column}
        FROM ({selected_rows}) last_quotes
        QUALIFY ROW_NUMBER() OVER (
            PARTITION BY (available_at_ms // {int(step_ms)})
            ORDER BY available_at_ms DESC, sequence DESC{validity_order}
        ) = 1
        ORDER BY 1
        """,
        source_args,
    ).fetchnumpy()
    return cols, {
        "raw_events": int(stats[0] or 0),
        "max_gap_ms": int(stats[1] or 0),
        "p50_interarrival_ms": float(stats[2] or 0),
        "p90_interarrival_ms": float(stats[3] or 0),
        "transport": stats[4],
    }


def build_grid(cols, stats, t0_ms: int, t1_ms: int, step_ms: int) -> Grid | None:
    """Forward-fill bucketed last quotes onto [t0, t1) with causal age tracking."""
    import numpy as np  # type: ignore[import-not-found]

    if cols is None or len(cols["b"]) == 0:
        return None
    n = int((t1_ms - t0_ms) // step_ms)
    b0 = t0_ms // step_ms
    idx = np.asarray(cols["b"], dtype=np.int64) - b0
    keep = (idx >= 0) & (idx < n)
    # Quotes before t0 seed the first value (carry forward the last pre-window quote).
    pre = idx < 0
    updated = np.zeros(n, dtype=bool)
    updated[idx[keep]] = True
    preserve_book_retirements = "book_is_tradable" in cols
    out = {}
    for k in ("bid", "ask", "bsz", "asz"):
        arr = np.full(n, np.nan)
        src = np.asarray(cols[k], dtype=np.float64)
        if preserve_book_retirements:
            src = np.where(cols["book_is_tradable"], src, np.nan)
        arr[idx[keep]] = src[keep]
        if pre.any() and (not updated[0] if preserve_book_retirements else np.isnan(arr[0])):
            arr[0] = src[pre][-1]
        out[k] = arr
    # A retired publication masks the held quote until the next valid observation.
    valid = updated if preserve_book_retirements else ~np.isnan(out["bid"])
    pos = np.where(valid, np.arange(n), 0)
    np.maximum.accumulate(pos, out=pos)
    for k in out:
        out[k] = out[k][pos]  # leading entries map to index 0, which stays NaN if unseeded
    upos = np.where(updated, np.arange(n), -1)
    np.maximum.accumulate(upos, out=upos)
    age = np.where(upos >= 0, np.arange(n) - upos, n).astype(np.int64)
    if preserve_book_retirements:
        age = np.where(np.isfinite(out["bid"]), age, np.iinfo(np.int64).max)
    book_capacity_id = None
    if "capacity_id" in cols:
        native = np.ma.filled(cols["capacity_id"], 0).astype(np.int64, copy=False)
        if preserve_book_retirements:
            native = np.where(cols["book_is_tradable"], native, 0)
        ids = np.zeros(n, dtype=np.int64)
        ids[idx[keep]] = native[keep]
        if pre.any() and not updated[0]:
            ids[0] = native[pre][-1]
        book_capacity_id = ids[pos]
    return Grid(
        t0_ms=int(t0_ms),
        step_ms=int(step_ms),
        bid=out["bid"],
        ask=out["ask"],
        bid_sz=out["bsz"],
        ask_sz=out["asz"],
        age_steps=age,
        raw_events=stats["raw_events"],
        max_gap_ms=stats["max_gap_ms"],
        cadence={k: stats.get(k) for k in ("p50_interarrival_ms", "p90_interarrival_ms", "transport")},
        book_capacity_id=book_capacity_id,
    )


def warmup_tick(grid: Grid, warmup_ms: int) -> float:
    """Estimate the bid increment before the first quote, assuming 0.01 if no gap is observed."""
    import numpy as np  # type: ignore[import-not-found]

    # Slice by elapsed time first. Missing warmup bids never extend the window.
    bids = grid.bid[:max(0, warmup_ms // grid.step_ms)]
    gaps = np.diff(np.unique(np.round(bids[np.isfinite(bids)], 8)))
    gaps = gaps[gaps > 1e-9]
    return float(gaps.min()) if len(gaps) else 0.01


def campaign_span(con, files: Sequence[str], market: str) -> tuple[int, int] | None:
    if not files:
        return None
    r = con.execute(
        f"SELECT MIN(available_at_ms), MAX(available_at_ms) FROM read_parquet({_sql_list(files)}) WHERE market = ?",
        [market],
    ).fetchone()
    if r is None or r[0] is None:
        return None
    return int(r[0]), int(r[1])


def _opt_int(arr: Any, idx: int, *, np_mod: Any) -> int | None:
    if arr is None:
        return None
    val = arr[idx]
    if val is np_mod.ma.masked:
        return None
    if val is None or (isinstance(val, (float, np_mod.floating)) and not math.isfinite(float(val))):
        return None
    return int(val)


def _opt_decimal(arr: Any, idx: int, *, np_mod: Any) -> Decimal | None:
    if arr is None:
        return None
    val = arr[idx]
    if val is np_mod.ma.masked:
        return None
    if val is None or (isinstance(val, float) and math.isnan(val)):
        return None
    text = val.decode("utf-8", errors="replace") if isinstance(val, (bytes, bytearray)) else str(val)
    text = text.strip()
    if not text:
        return None
    try:
        return Decimal(text).normalize()
    except (InvalidOperation, ValueError):
        return None


def _opt_str_np(arr: Any, idx: int, *, np_mod: Any) -> str | None:
    if arr is None:
        return None
    val = arr[idx]
    if val is np_mod.ma.masked:
        return None
    if val is None or (isinstance(val, (float, np_mod.floating)) and not math.isfinite(float(val))):
        return None
    text = val.decode("utf-8", errors="replace") if isinstance(val, (bytes, bytearray)) else str(val)
    text = text.strip()
    return text if text else None


def _decimal_or_float_match(d1: Decimal | None, f1: float, d2: Decimal | None, f2: float) -> bool:
    if f1 != f2:
        return False
    if d1 is not None and d2 is not None:
        return d1 == d2
    if d1 is not None:
        try:
            return d1 == Decimal(str(f2)).normalize()
        except (InvalidOperation, ValueError):
            return False
    if d2 is not None:
        try:
            return d2 == Decimal(str(f1)).normalize()
        except (InvalidOperation, ValueError):
            return False
    return True


def _payloads_match(p1: tuple[Any, ...], p2: tuple[Any, ...]) -> bool:
    tx1, src1, sgn1, px1, sz1, px_d1, sz_d1 = p1
    tx2, src2, sgn2, px2, sz2, px_d2, sz_d2 = p2
    return (
        tx1 == tx2
        and src1 == src2
        and sgn1 == sgn2
        and _decimal_or_float_match(px_d1, px1, px_d2, px2)
        and _decimal_or_float_match(sz_d1, sz1, sz_d2, sz2)
    )


def _trade_key(tape: dict[str, Any], i: int) -> tuple[int, int] | None:
    """A masked, fractional or negative value cannot establish source order."""
    import numpy as np  # type: ignore[import-not-found]

    seq, idx = tape.get("sequence"), tape.get("trade_index")
    if seq is None or idx is None:
        return None
    if np.asanyarray(seq).dtype.kind not in "iu" or np.asanyarray(idx).dtype.kind not in "iu":
        return None
    a, b = seq[i], idx[i]
    if a is np.ma.masked or b is np.ma.masked or a < 0 or b < 0:
        return None
    return int(a), int(b)


def _overlap_times(files: list[str | None], ts: Any) -> dict[str | None, int]:
    """First receipt proving each shard overlaps another, in receipt order."""
    times: dict[str | None, list[int]] = {}
    for fn, t in zip(files, ts, strict=True):
        times.setdefault(fn, []).append(int(t))
    overlap: dict[str | None, int] = {}
    names = list(times)
    for i, a in enumerate(names):
        for b in names[i + 1:]:
            # A has the earlier start. The overlap becomes observable only when
            # A actually prints at or beyond B's first receipt.
            j = bisect_left(times[a], times[b][0])
            if a is None or b is None:
                at = times[b][0]  # Unknown shard cannot prove disjointness.
            elif j == len(times[a]):
                continue
            else:
                at = times[a][j]
            for fn in (a, b):
                overlap[fn] = min(at, overlap.get(fn, at))
    return overlap


def resolve_trade_identities(
    raw: dict[str, Any],
    *,
    market: str = "",
    duplicate_file_inputs: bool = False,
) -> dict[str, Any]:
    """Deduplicate identical multi-shard print copies and flag conflicted or unproven identities.

    Enforces the Track 02 source-identity contract across merged shards before time slicing:
      1. Identity scope: ``(venue, raw_source, market, trade_id)`` (plus ``source_time_ms`` when
         ``raw_source == 'hyperliquid_trades'`` and non-null).
      2. Identical duplicates: matching raw exchange timestamp, side, price, and size collapse to
         the earliest receipt record; later copies cannot become new volume.
      3. Conflicting payloads on the same identity scope record a conflict and mark the kept row
         ``identity_conflict`` / ``strict_excluded`` in the full archive. Live-time replay uses
         the first conflicting receipt time to determine when that evidence was available.
      4. Null IDs in overlapping shards and incomplete scopes colliding with canonical
         sources stay visible for audit. Exclusion starts when the ambiguity becomes known.
    """
    import numpy as np  # type: ignore[import-not-found]

    public_keys = [k for k in raw if not k.startswith("_") and raw[k] is not None]
    ts = np.asarray(raw["ts"])
    n = len(ts)
    # Sort canonically by receipt time and exact source keys before evaluating identities.
    seq_raw, idx_raw = raw.get("sequence"), raw.get("trade_index")
    if (
        seq_raw is not None
        and idx_raw is not None
        and all(np.asanyarray(k).dtype.kind in "iu" for k in (seq_raw, idx_raw))
    ):
        seq_mask = np.ma.getmaskarray(seq_raw)
        idx_mask = np.ma.getmaskarray(idx_raw)
        seq_data = np.ma.getdata(seq_raw)
        idx_data = np.ma.getdata(idx_raw)
        order = np.lexsort((idx_data, idx_mask, seq_data, seq_mask, ts))
    else:
        order = np.argsort(ts, kind="stable")
    if not np.all(order[:-1] < order[1:]):
        work = {k: (np.asanyarray(v)[order] if v is not None else None) for k, v in raw.items()}
    else:
        work = {k: (np.asanyarray(v) if v is not None else None) for k, v in raw.items()}

    ts_arr = work["ts"]
    sgn_arr = work["sgn"]
    px_arr = work["px"]
    sz_arr = work["sz"]
    fn_arr = work.get("_filename")
    tid_arr = work.get("_trade_id")
    venue_arr = work.get("_venue")
    raw_src_arr = work.get("_raw_source")
    mkt_arr = work.get("_market")
    recv_arr = work.get("_received_at_ms")
    src_ms_arr = work.get("_source_time_ms")
    tx_us_arr = work.get("_transaction_time_us")
    px_dec_arr = work.get("_price_dec")
    sz_dec_arr = work.get("_size_dec")

    assert ts_arr is not None and sgn_arr is not None and px_arr is not None and sz_arr is not None

    keep = np.ones(n, dtype=bool)
    no_conflict = np.iinfo(np.int64).max
    conflict_at = np.full(n, no_conflict, dtype=np.int64)
    side_conflict_at = conflict_at.copy()
    unproven_at = conflict_at.copy()
    same_receipt_copy = np.zeros(n, dtype=bool)
    overlap_at = conflict_at.copy()
    if duplicate_file_inputs:
        overlap_at[:] = ts_arr
    elif fn_arr is not None:
        files = [_opt_str_np(fn_arr, i, np_mod=np) for i in range(n)]
        overlaps = _overlap_times(files, ts_arr)
        overlap_at[:] = [overlaps.get(fn, no_conflict) for fn in files]

    if tid_arr is None:
        unproven_at = overlap_at
    else:
        seen: dict[tuple[Any, ...], tuple[int, tuple[Any, ...], tuple[Any, ...]]] = {}
        for i in range(n):
            tid = _opt_str_np(tid_arr, i, np_mod=np)
            if tid is None:
                unproven_at[i] = overlap_at[i]
                continue
            venue = _opt_str_np(venue_arr, i, np_mod=np) or ""
            raw_src = _opt_str_np(raw_src_arr, i, np_mod=np) or ""
            mkt = _opt_str_np(mkt_arr, i, np_mod=np) or market or ""
            src_ms = _opt_int(src_ms_arr, i, np_mod=np)
            tx_us = _opt_int(tx_us_arr, i, np_mod=np)
            scope_key: tuple[Any, ...] = (
                (venue, raw_src, mkt, tid, src_ms)
                if (raw_src == "hyperliquid_trades" and src_ms is not None)
                else (venue, raw_src, mkt, tid)
            )
            sgn_i = int(sgn_arr[i])
            px_i = float(px_arr[i])
            sz_i = float(sz_arr[i])
            payload = (
                tx_us,
                src_ms,
                sgn_i,
                px_i,
                sz_i,
                _opt_decimal(px_dec_arr, i, np_mod=np),
                _opt_decimal(sz_dec_arr, i, np_mod=np),
            )
            recv_val = _opt_int(recv_arr, i, np_mod=np)
            # On an equal available_at, do not let received_at select a later
            # source key and hide an earlier conflict. Retain unknown order as
            # unknown even when a second copy carries a usable key.
            source_key = _trade_key(work, i)
            rank = (int(ts_arr[i]), source_key or (-1, -1), recv_val is None, recv_val or 0, sgn_i, px_i, sz_i)
            prev = seen.get(scope_key)
            if prev is None:
                seen[scope_key] = (i, payload, rank)
                continue
            prev_idx, prev_payload, prev_rank = prev
            first_conflict = int(conflict_at[prev_idx])
            if not _payloads_match(prev_payload, payload):
                first_conflict = min(first_conflict, int(ts_arr[i]))
            side_at = int(side_conflict_at[prev_idx])
            if prev_payload[2] != sgn_i:
                side_at = min(side_at, int(ts_arr[i]))
            side_conflict_at[i if rank < prev_rank else prev_idx] = side_at
            if rank < prev_rank:
                keep[prev_idx] = False
                conflict_at[i] = first_conflict
                seen[scope_key] = (i, payload, rank)
            else:
                keep[i] = False
                conflict_at[prev_idx] = first_conflict

        # Compare only retained scopes. A missing discriminator can neither
        # create extra volume nor invalidate a match before the collision arrives.
        scopes: dict[tuple[str, str], list[tuple[Any, ...]]] = {}
        explicit_at = no_conflict
        for key, (i, _, _) in seen.items():
            _, source, mkt, tid = key[:4]
            scopes.setdefault((mkt, tid), []).append(key)
            if source:
                explicit_at = min(explicit_at, max(int(ts_arr[i]), int(overlap_at[i])))
        for keys in scopes.values():
            for key in keys:
                venue, source = key[:2]
                i, payload, rank = seen[key]
                if not source:
                    unproven_at[i] = min(unproven_at[i], max(explicit_at, int(overlap_at[i])))
                for other in keys:
                    v, src = other[:2]
                    if (venue and v and venue != v) or (source and src and source != src):
                        continue
                    missing = (not venue and bool(v)) or (not source and bool(src)) or (
                        source == "hyperliquid_trades" and len(key) == 4 and len(other) == 5
                    )
                    if not missing:
                        continue
                    j, other_payload, other_rank = seen[other]
                    at = max(int(ts_arr[i]), int(ts_arr[j]))
                    unproven_at[i] = min(unproven_at[i], at)
                    if ts_arr[j] > ts_arr[i]:
                        # A more complete, later copy is not a new trade.
                        unproven_at[j] = min(unproven_at[j], at)
                    elif (
                        ts_arr[i] == ts_arr[j] and (not venue or v == venue) and (not source or src == source)
                        and rank[1] != (-1, -1) and rank[1] == other_rank[1]
                        # A conflicting canonical row cannot prove equivalence at this receipt.
                        and conflict_at[j] > ts_arr[i]
                        and _payloads_match(payload, other_payload)
                    ):
                        # Same identity, receipt, exact source key and payload:
                        # retain the audit row but count the canonical copy only.
                        same_receipt_copy[i] = True

    out = {k: np.asanyarray(work[k])[keep] for k in public_keys}
    kept_conflict_at = conflict_at[keep]
    conf_kept = kept_conflict_at != no_conflict
    out["unproven_at_ms"] = unproven_at[keep]
    unpr_kept = out["unproven_at_ms"] != no_conflict
    out["side_conflict_at_ms"] = side_conflict_at[keep]
    out["same_receipt_copy"] = same_receipt_copy[keep]
    out["identity_conflict_at_ms"] = kept_conflict_at
    out["identity_conflict"] = conf_kept
    out["unproven_identity"] = unpr_kept
    out["strict_excluded"] = conf_kept | unpr_kept
    return out


def load_trades(con, files: Sequence[str], market: str, t0_ms: int, t1_ms: int) -> dict[str, np.ndarray] | None:
    """Return numpy columns for public prints ordered canonically; side_sign=+1 buy aggressor."""
    import numpy as np  # type: ignore[import-not-found]

    if not files:
        return None
    src = _sql_list(files)
    col_names = {
        str(r[0]) for r in con.execute(f"DESCRIBE SELECT * FROM read_parquet({src}, union_by_name=true)").fetchall()
    }
    duplicate_file_inputs = len(files) != len(set(files))
    use_filename = len(files) > 1 and "filename" not in col_names
    read_opts = "union_by_name=true, filename=true" if use_filename else "union_by_name=true"
    select_parts = [
        "available_at_ms AS ts",
        "CASE WHEN lower(aggressor_side) IN ('buy','b','bid') THEN 1 "
        "WHEN lower(aggressor_side) IN ('sell','s','ask') THEN -1 ELSE 0 END AS sgn",
        "price_f64 AS px",
        "size_f64 AS sz",
    ]
    order_parts = ["available_at_ms"]
    if "sequence" in col_names:
        select_parts.append("sequence")
        order_parts.append("sequence NULLS LAST")
    if "trade_index" in col_names:
        select_parts.append("trade_index")
        order_parts.append("trade_index NULLS LAST")
    if "received_at_ms" in col_names:
        select_parts.append("CAST(received_at_ms AS BIGINT) AS _received_at_ms")
        order_parts.append("received_at_ms NULLS LAST")
    if "trade_id" in col_names:
        select_parts.append("CAST(trade_id AS VARCHAR) AS _trade_id")
        order_parts.append("trade_id NULLS LAST")
    if "venue" in col_names:
        select_parts.append("CAST(venue AS VARCHAR) AS _venue")
        order_parts.append("venue NULLS LAST")
    if "raw_source" in col_names:
        select_parts.append("CAST(raw_source AS VARCHAR) AS _raw_source")
        order_parts.append("raw_source NULLS LAST")
    if "market" in col_names:
        select_parts.append("CAST(market AS VARCHAR) AS _market")
    if "source_time_ms" in col_names:
        select_parts.append("CAST(source_time_ms AS BIGINT) AS _source_time_ms")
    if "transaction_time_us" in col_names:
        select_parts.append("CAST(transaction_time_us AS BIGINT) AS _transaction_time_us")
    if "price" in col_names:
        select_parts.append("CAST(price AS VARCHAR) AS _price_dec")
    if "size" in col_names:
        select_parts.append("CAST(size AS VARCHAR) AS _size_dec")
    if use_filename:
        select_parts.append("CAST(filename AS VARCHAR) AS _filename")
    order_parts.extend(["aggressor_side", "price_f64", "size_f64"])
    # Merge shards and deduplicate identities BEFORE slicing [t0_ms, t1_ms) so a re-emitted
    # late shard copy cannot re-introduce an event whose earliest receipt predates t0_ms.
    cols = con.execute(
        f"""
        SELECT {", ".join(select_parts)}
        FROM read_parquet({src}, {read_opts})
        WHERE market = ? AND NOT is_zero_price_transfer AND price_f64 > 0 AND size_f64 > 0
          AND isfinite(price_f64) AND isfinite(size_f64)
        ORDER BY {", ".join(order_parts)}
        """,
        [market],
    ).fetchnumpy()
    resolved = resolve_trade_identities(
        {k: np.asanyarray(v) for k, v in cols.items()},
        market=market,
        duplicate_file_inputs=duplicate_file_inputs,
    )
    ts = resolved["ts"]
    mask = (ts >= int(t0_ms)) & (ts < int(t1_ms))
    # Keep nullable sequence masks. The backing integer of a NULL is not evidence.
    return {k: v[mask] for k, v in resolved.items()}


def normalize_sorted_prints(hp: dict[str, Any] | None) -> dict[str, Any] | None:
    """Use receipt time and exact integer source keys, never price as a tie-breaker."""
    import numpy as np  # type: ignore[import-not-found]

    if hp is None or len(hp["ts"]) == 0:
        return None
    ts = np.asarray(hp["ts"])
    if len(ts) == 1:
        return hp
    seq, idx = hp.get("sequence"), hp.get("trade_index")
    if seq is not None and idx is not None and all(np.asanyarray(k).dtype.kind in "iu" for k in (seq, idx)):
        seq_mask = np.ma.getmaskarray(seq)
        idx_mask = np.ma.getmaskarray(idx)
        seq_data = np.ma.getdata(seq)
        idx_data = np.ma.getdata(idx)
        order = np.lexsort((idx_data, idx_mask, seq_data, seq_mask, ts))
        if np.all(order[:-1] < order[1:]):
            return hp
    else:
        if np.all(ts[:-1] <= ts[1:]):
            return hp
        order = np.argsort(ts, kind="stable")
    return {k: (np.asanyarray(v)[order] if v is not None else None) for k, v in hp.items()}


def _identity_excluded(tape: dict[str, Any], row: int, through_ms: int) -> bool:
    """Apply a known conflict once its contradictory receipt is available."""
    excluded = tape.get("strict_excluded")
    if excluded is None or not bool(excluded[row]):
        return False
    conflict_at = tape.get("identity_conflict_at_ms")
    unproven = tape.get("unproven_identity")
    if conflict_at is None or unproven is None:
        return True
    unproven_at = tape.get("unproven_at_ms")
    return int(conflict_at[row]) <= through_ms or (
        bool(unproven[row]) if unproven_at is None else int(unproven_at[row]) <= through_ms
    )


def _is_audit_copy(tape: dict[str, Any], row: int, through_ms: int) -> bool:
    """A matching copy adds no volume until a contradiction is visible."""
    copies = tape.get("same_receipt_copy")
    conflicts = tape.get("identity_conflict_at_ms")
    return (copies is not None and bool(copies[row]) and conflicts is not None
            and int(conflicts[row]) > through_ms)


def _trade_keys(tape: dict[str, Any], rows: list[int]) -> dict[int, tuple[int, int]] | None:
    keys = {}
    for i in rows:
        key = _trade_key(tape, i)
        if key is None:
            return None
        keys[i] = key
    return keys


def _distinct_keys(tape: dict[str, Any], rows: list[int]) -> bool:
    keys = _trade_keys(tape, rows)
    return keys is not None and len(set(keys.values())) == len(rows)


def _interchangeable(tape: dict[str, Any], rows: list[int]) -> bool:
    return len({(tape["px"][i], tape["sz"][i]) for i in rows}) == 1


class MakerInventory:
    """Separate executed maker exposure from inventory visible when pricing a quote.

    Receipt buckets are replayed one side at a time, so the two sides can
    enqueue out of time order. Decisions advance monotonically. A receipt
    exactly on a grid edge becomes visible only at the following decision.
    """

    def __init__(self) -> None:
        self.total = 0.0
        self._visible = 0.0
        self._pending: list[tuple[int, float]] = []

    def fill(self, receipt_ms: int, signed_qty: float) -> None:
        self.total += signed_qty
        heapq.heappush(self._pending, (receipt_ms, signed_qty))

    def before(self, decision_ms: int) -> float:
        while self._pending and self._pending[0][0] < decision_ms:
            _, delta = heapq.heappop(self._pending)
            self._visible += delta
        return self._visible


def maker_buckets(
    tape: dict[str, Any], t0_ms: int, t_end_ms: int, delay_ms: int, step_ms: int,
) -> Iterator[tuple[int, int, int]]:
    """Index a receipt-sorted tape, cutting off actual arrivals before undoing maker delay."""
    import numpy as np  # type: ignore[import-not-found]

    stop = int(np.searchsorted(tape["ts"], t_end_ms, side="left"))
    ks = (tape["ts"][:stop] - delay_ms - t0_ms) // step_ms - 1
    buckets, starts, counts = np.unique(ks, return_index=True, return_counts=True)
    return zip(buckets, starts, starts + counts, strict=True)


def maker_quote_fills(
    tape: dict[str, Any], start: int, stop: int, side: int, quote: float, clip_usd: float,
) -> Iterator[tuple[int, float, bool]]:
    """Yield receipt time, notional and hedge eligibility for each maker fill."""
    for row, value, ordered, _, _ in maker_quote_rows(tape, start, stop, side, quote, clip_usd):
        yield int(tape["ts"][row]), value, ordered


def maker_quote_rows(
    tape: dict[str, Any], start: int, stop: int, side: int, quote: float, clip_usd: float,
) -> Iterator[tuple[int, float, bool, bool, float | None]]:
    """Yield row, notional, hedge eligibility, key validity and minimum first fill for aggregates."""
    import numpy as np  # type: ignore[import-not-found]

    prices = tape["px"][start:stop]
    through = (tape["sgn"][start:stop] == -side) & (prices < quote if side == 1 else prices > quote)
    rows = np.flatnonzero(through) + start
    # Compensate the running sum so splitting the clip into many small prints
    # cannot leave a rounding residual that creates a phantom hedge.
    spent = correction = 0.0
    tol = 8 * math.ulp(clip_usd)
    pos = 0
    while pos < len(rows) and clip_usd - spent > tol:
        ts = int(tape["ts"][rows[pos]])
        end = pos + 1
        while end < len(rows) and tape["ts"][rows[end]] == ts:
            end += 1
        group = []
        has_excluded = False
        for i in rows[pos:end].tolist():
            if _identity_excluded(tape, i, ts):
                if _is_audit_copy(tape, i, ts):
                    continue
                has_excluded = True
            group.append(i)
        pos = end
        if not group:
            continue
        # Check the entire group before clipping. Economically identical prints
        # are interchangeable for hedging but not on either side of an opposite fill.
        keyed = not has_excluded and (len(group) == 1 or _distinct_keys(tape, group))
        ordered = keyed or (not has_excluded and _interchangeable(tape, group))
        amounts = [float(tape["px"][i] * tape["sz"][i]) for i in group]
        # Without a causal order only the combined maker notional is known.
        # Retain its exposure for BBO diagnostics but never certify its hedge.
        first = min(amounts) if not ordered and len(amounts) > 1 else None
        if not ordered:
            group, amounts = group[:1], [math.fsum(amounts)]
        for row, value in zip(group, amounts, strict=True):
            remaining = clip_usd - spent
            if remaining <= tol:
                return
            if math.isfinite(value) and value > 0:
                filled = min(remaining, value)
                adjusted = filled - correction
                updated = spent + adjusted
                correction = (updated - spent) - adjusted
                spent = updated
                yield row, filled, ordered, keyed, None if first is None else min(first, filled)


def maker_bucket_peak(
    tape: dict[str, Any], position: float, fills: list[tuple[int, float, bool, float | None]],
) -> tuple[float, bool]:
    """Peak absolute base quantity after executions, starting from the prior quote's inventory.

    Source row order is chronological on the normalized tape. For an unorderable
    two-sided receipt either side can execute first, so report a labeled upper bound.
    """
    if len(fills) == 1 and fills[0][3] is None:
        return abs(position + fills[0][1]), False
    peak, ambiguous = 0.0, False
    for _, events in groupby(sorted(fills), key=lambda f: tape["ts"][f[0]]):
        group = list(events)
        if len(group) > 1 and len({q > 0 for _, q, _, _ in group}) > 1:
            if not all(ok for _, _, ok, _ in group) or not _distinct_keys(tape, [f[0] for f in group]):
                ambiguous = True
                buys = math.fsum(q for _, q, _, _ in group if q > 0)
                sells = math.fsum(q for _, q, _, _ in group if q < 0)
                peak = max(peak, abs(position + buys), abs(position + sells))
                position += buys + sells
                continue
        for _, qty, _, first in group:
            if first is not None:
                # A same-side aggregate moves monotonically. After a change of
                # mark the first partial reduction may be the new peak.
                ambiguous = True
                peak = max(peak, abs(position + first))
            position += qty
            peak = max(peak, abs(position))
    return peak, ambiguous


def hedge_print_coverage(hp: dict[str, Any] | None, executions: int, checked: int, missed: int) -> str:
    if hp is None:
        return "absent"
    if executions == 0 and missed == 0:
        return "no_fills"
    if checked == 0:
        return "unmatched"
    return "full" if not missed and checked == executions else "partial_bbo_fallback"


def match_exclusive_hedge_prints(
    hp: dict[str, Any],
    used: Any,
    *,
    t_start_ms: int,
    t_end_ms: int,
    aggressor_sgn: int,
    qty: float,
) -> float | None:
    """Match unconsumed same-side public prints covering ``qty`` within ``[t_start_ms, t_end_ms)``.

    Enforces print-row exclusivity (one public print row cannot verify multiple simulated
    hedge orders), volume conservation across finite positive ``hp['sz']`` rows, and
    permutation invariance across same-timestamp ties: partial consumption within a
    multi-row timestamp bucket is permitted only when rows are identical in ``(px, sz)`` or
    carry distinct canonical ``(sequence, trade_index)`` keys. A same-side identity
    conflict blocks every later print, unless the proven prefix already covers the order.
    """
    import numpy as np  # type: ignore[import-not-found]

    if t_end_ms <= t_start_ms or not (math.isfinite(qty) and qty > 0.0):
        return None
    lo = int(np.searchsorted(hp["ts"], t_start_ms, side="left"))
    hi = int(np.searchsorted(hp["ts"], t_end_ms, side="left"))
    if hi <= lo:
        return None
    if hp.get("sz") is None:
        return None
    allocated: list[tuple[int, float, float]] = []
    need = float(qty)
    tol = 8 * math.ulp(qty)  # Only absorb arithmetic rounding, never a fixed minimum size.
    evidence_through_ms = t_end_ms - 1
    pos = lo
    while pos < hi and need > tol:
        cur_ts = int(hp["ts"][pos])
        grp: list[tuple[int, float, float]] = []
        blocked: list[int] = []
        while pos < hi and int(hp["ts"][pos]) == cur_ts:
            i = pos
            pos += 1
            if used[i]:
                continue
            if int(hp["sgn"][i]) != aggressor_sgn:
                sides = hp.get("side_conflict_at_ms")
                if sides is None or int(sides[i]) > evidence_through_ms:
                    continue
            if _identity_excluded(hp, i, evidence_through_ms):
                if not _is_audit_copy(hp, i, evidence_through_ms):
                    blocked.append(i)
                continue
            sz = float(hp["sz"][i])
            px = float(hp["px"][i])
            if math.isfinite(sz) and sz > 0.0 and math.isfinite(px) and px > 0.0:
                grp.append((i, sz, px))
        if blocked:
            # Never step over uncertain volume to pick a later price. Only an
            # exactly ordered clean prefix can complete this hedge.
            keys = _trade_keys(hp, blocked + [i for i, _, _ in grp])
            if keys is None:
                return None
            barrier = min(keys[i] for i in blocked)
            # Ignore ties behind the barrier, never a tie at the boundary.
            prefix = [(keys[row[0]], row) for row in grp if keys[row[0]] < barrier]
            grp = [row for _, row in sorted(prefix)]
            need = qty - math.fsum(sz for _, sz, _ in allocated)
            if math.fsum(sz for _, sz, _ in grp) + tol < need:
                return None
        if not grp:
            continue
        # A whole receipt bucket has a known VWAP even without sequence keys.
        # Sum it once: per-row subtraction can turn a complete bucket into a miss.
        volume = math.fsum(sz for _, sz, _ in grp)
        if volume <= need + tol:
            allocated.extend(grp)
            need -= volume
            continue
        need = qty - math.fsum(sz for _, sz, _ in allocated)
        if need <= tol:
            break
        if len(grp) > 1:
            rows = [i for i, _, _ in grp]
            if not _interchangeable(hp, rows) and not _distinct_keys(hp, rows):
                return None
        for idx, sz, px in grp:
            take = min(need, sz)
            allocated.append((idx, take, px))
            need -= take
            if need <= tol:
                break
    total = math.fsum(sz for _, sz, _ in allocated)
    if total <= 0 or abs(total - qty) > tol:
        return None
    for idx, _, _ in allocated:
        used[idx] = True
    return math.fsum(sz * px for _, sz, px in allocated) / total


def ema_causal(x, alpha: float):
    """ema[i] uses x[0..i-1] only (strictly causal); ema[0] = x[0]."""
    import numpy as np  # type: ignore[import-not-found]

    out = np.empty_like(x)
    acc = x[0]
    for i in range(len(x)):
        out[i] = acc
        xi = x[i]
        if xi == xi:  # not NaN
            acc = acc + alpha * (xi - acc) if acc == acc else xi
    return out
