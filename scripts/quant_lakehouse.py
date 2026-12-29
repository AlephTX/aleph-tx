#!/usr/bin/env python3
"""Quantitative Market Data Lakehouse pipeline for AlephTX.

Implements the Bronze -> Silver storage and normalization contract across:
  - Cloud collectors (e.g., oasis-tokyo): seal immutable public captures, emit
    cryptographic manifests, and safely evict multi-GB local files once remote
    Google Drive upload receipts match SHA-256 and byte length.
  - Local research workstations (e.g., WSL2 Ubuntu NVMe): normalize sealed
    public captures across Arcus, Entropy (io:*), TradeXYZ (xyz:*), Lighter
    Robinhood, Lighter Core, Binance USD-M, BULK, Extended, Hyperliquid Core,
    and Coinbase into four receipt-causal tables, bundle/unpack Parquet shards
    for Google Drive transport without small-file API throttling, and compile
    Zstd Parquet + DuckDB views.

Safety invariants:
  - Public market data only: symlinks, active .partial/.tmp/.next files, and
    filenames matching private/account/order/fill/telemetry/credential patterns
    are unconditionally rejected.
  - Causal ordering: rows are indexed and sorted by
    (venue, domain, market, available_at_ms, sequence). Missing source clocks
    remain NULL and are never substituted with local receipt timestamps.
"""

from __future__ import annotations

import argparse
import gzip
import json
import os
import re
import secrets
import shutil
import stat
import subprocess
import tarfile
from collections import Counter
from contextlib import ExitStack
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Callable

from archive_public_capture import (
    PUBLIC_EVENTS,
    SOURCES,
    _fsync_dir,
    capture_times_ms,
    open_capture,
    staged_output_dir,
    validate_clock_probe,
)
from archive_public_capture import (
    records as archive_records,
)
from archive_public_capture import (
    rows as stream_rows,
)
from capture_timing import ClockAudit
from inventory_public_sources import PRIVATE_NAME

TEN_HOUR_MS = 10 * 3_600_000
EPOCH_MS_MIN = 1_000_000_000_000
EPOCH_MS_MAX = 10_000_000_000_000
MAX_PRICE_DEC = Decimal("1000000000")
MAX_LIGHTER_LEVELS = 50_000
TABLES = ("bbo_quotes", "public_trades", "funding_and_ctx", "feed_lifecycle")
VALID_REGIONS = ("tokyo", "taiwan", "wsl", "local", "other")
VALID_ROLES = ("selection_dev", "holdout_vault", "legacy_diagnostic")


def reject_unsafe_path(
    path: Path,
    *,
    allow_directory: bool = False,
    must_be_directory: bool = False,
) -> Path:
    """Reject symlinks, incomplete captures, and private-indicating names."""
    raw = Path(path)
    if raw.is_symlink():
        raise ValueError(f"symlink rejected: {raw}")
    for part in (raw.name, raw.parent.name):
        if ".partial" in part or part.endswith((".tmp", ".next")):
            raise ValueError(f"active or incomplete artifact rejected: {raw}")
        if PRIVATE_NAME.search(part):
            raise ValueError(f"private-indicating path rejected: {raw}")
    resolved = raw.resolve(strict=True)
    if resolved != raw.absolute() and raw.is_symlink():
        raise ValueError(f"symlink rejected: {raw}")
    if must_be_directory:
        if not resolved.is_dir():
            raise ValueError(f"expected directory: {raw}")
    elif allow_directory:
        if not (resolved.is_dir() or resolved.is_file()):
            raise ValueError(f"expected directory or regular file: {raw}")
    elif not resolved.is_file():
        raise ValueError(f"not a regular file: {raw}")
    return resolved


def digest_unchanged(path: Path, *, progress: Callable[[int], None] | None = None) -> tuple[str, int]:
    """Compute SHA-256 while verifying the file did not mutate during reading."""
    if path.is_symlink():
        raise ValueError(f"symlink rejected: {path}")
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "rb") as handle:
        before = os.fstat(handle.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise ValueError(f"not a regular file: {path}")
        hasher = sha256()
        while chunk := handle.read(1024 * 1024):
            hasher.update(chunk)
            if progress is not None:
                progress(len(chunk))
        after = os.fstat(handle.fileno())
    current = path.lstat()
    def sig(st: os.stat_result) -> tuple[int, int, int, int]:
        return (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)
    if sig(before) != sig(after) or sig(after) != sig(current):
        raise ValueError(f"artifact mutated during hashing: {path}")
    return hasher.hexdigest(), after.st_size


def write_immutable_json(path: Path, payload: dict) -> None:
    """Write a new read-only JSON artifact without overwriting existing files."""
    if os.path.lexists(path):
        raise FileExistsError(f"refusing to overwrite immutable artifact: {path}")
    if PRIVATE_NAME.search(path.name):
        raise ValueError(f"private-indicating output name rejected: {path.name}")
    path.parent.mkdir(parents=True, exist_ok=True)
    encoded = (json.dumps(payload, indent=2, sort_keys=True, allow_nan=False) + "\n").encode("utf-8")
    tmp_path = path.with_name(f".{path.name}.tmp.{os.getpid()}.{secrets.token_hex(4)}")
    fd = os.open(tmp_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(encoded)
            handle.flush()
            os.fsync(handle.fileno())
        os.link(tmp_path, path)
        _fsync_dir(path.parent)
    finally:
        if os.path.lexists(tmp_path):
            tmp_path.unlink()


def utc_date_str(ms: int) -> str:
    return datetime.fromtimestamp(ms / 1000.0, tz=timezone.utc).strftime("%Y-%m-%d")


def classify_venue_domain(raw_source: str, market: str | None) -> tuple[str, str]:
    if raw_source not in SOURCES:
        raise ValueError(f"unsupported public source: {raw_source}")
    venue, domain = SOURCES[raw_source]
    if venue == "lighter" and domain == "robinhood":
        return "lighter_robinhood", domain
    if venue == "hyperliquid":
        if market and ":" in market:
            prefix = market.split(":", 1)[0]
            if not re.fullmatch(r"[A-Za-z0-9_-]{1,30}", prefix):
                raise ValueError(f"invalid Hyperliquid HIP-3 domain prefix: {market}")
            domain = f"hip3-{prefix}"
            if prefix == "io":
                venue = "entropy"
            elif prefix == "xyz":
                venue = "trade_xyz"
            else:
                venue = f"hyperliquid_{prefix}"
        elif not market:
            domain = "shared"
    return venue, domain


def parse_positive_dec(raw_val, *, allow_zero: bool = False) -> Decimal:
    text = str(raw_val)
    try:
        dec = Decimal(text)
    except InvalidOperation as exc:
        raise ValueError(f"invalid decimal {raw_val!r}") from exc
    if not dec.is_finite() or dec > MAX_PRICE_DEC:
        raise ValueError(f"out-of-range decimal {raw_val!r}")
    if dec < 0 or (dec == 0 and not allow_zero):
        raise ValueError(f"non-positive decimal {raw_val!r}")
    return dec


def format_dec(dec: Decimal) -> str:
    text = format(dec, "f")
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    return text or "0"


def parse_rfc3339_ms(value: str) -> int:
    normalized = value[:-1] + "+00:00" if value.endswith("Z") else value
    dt = datetime.fromisoformat(normalized)
    if dt.tzinfo is None:
        raise ValueError("Coinbase timestamp missing timezone")
    return int(dt.timestamp() * 1000)


def bulk_timestamp_ms(raw_ts: int) -> int:
    if EPOCH_MS_MIN <= raw_ts < EPOCH_MS_MAX:
        return raw_ts
    converted = raw_ts // 1_000_000
    if EPOCH_MS_MIN <= converted < EPOCH_MS_MAX:
        return converted
    raise ValueError(f"invalid BULK timestamp: {raw_ts}")


class StatefulOrderBook:
    """Maintains L2 price levels for delta-stream venues (Lighter, Extended)."""

    def __init__(self) -> None:
        self.nonce: int | None = None
        self.time_us: int = 0
        self.bids: dict[Decimal, Decimal] = {}
        self.asks: dict[Decimal, Decimal] = {}

    def reset(self) -> None:
        self.nonce = None
        self.time_us = 0
        self.bids.clear()
        self.asks.clear()

    def apply(
        self,
        *,
        nonce: int,
        begin_nonce: int,
        time_us: int,
        bids: list[tuple[str, str]],
        asks: list[tuple[str, str]],
        snapshot: bool,
    ) -> str:
        if nonce <= 0:
            raise ValueError("book sequence/nonce must be positive")
        if not snapshot:
            if self.nonce is None:
                return "ignored_pre_snapshot"
            if nonce <= self.nonce:
                return "ignored_stale_nonce"
            if begin_nonce != self.nonce or time_us < self.time_us:
                self.reset()
                return "gap"
        else:
            self.reset()

        for book_side, updates in ((self.bids, bids), (self.asks, asks)):
            for raw_px, raw_sz in updates:
                px = parse_positive_dec(raw_px, allow_zero=False)
                sz = parse_positive_dec(raw_sz, allow_zero=True)
                if sz == 0:
                    book_side.pop(px, None)
                else:
                    book_side[px] = sz
            if len(book_side) > MAX_LIGHTER_LEVELS:
                raise ValueError("reconstructed L2 depth exceeds safety bound")

        self.nonce = nonce
        self.time_us = time_us
        return "book"

    def top_of_book(self) -> tuple[Decimal | None, Decimal | None, Decimal | None, Decimal | None, int, int]:
        bid_px = max(self.bids) if self.bids else None
        ask_px = min(self.asks) if self.asks else None
        bid_sz = self.bids[bid_px] if bid_px is not None else None
        ask_sz = self.asks[ask_px] if ask_px is not None else None
        return bid_px, bid_sz, ask_px, ask_sz, len(self.bids), len(self.asks)


def _uses_precise_timing(row: dict, *, seen: int, timed: bool) -> bool:
    precise = "capture_timing" in row
    if seen and precise != timed:
        raise ValueError("mixed precise and legacy capture_timing rows")
    if precise and not isinstance(row["capture_timing"], dict):
        raise ValueError("invalid capture_timing record")
    return precise


def seal_bronze_capture(
    capture_path: Path,
    *,
    campaign_id: str,
    collector_region: str,
    split_role: str,
    manifest_out: Path | None = None,
    progress: Callable[[int], None] | None = None,
    _chain_clock: ClockAudit | None = None,
) -> dict:
    """Verify a completed raw capture and emit an immutable Bronze manifest."""
    if collector_region not in VALID_REGIONS:
        raise ValueError(f"invalid collector_region {collector_region!r}; expected {VALID_REGIONS}")
    if split_role not in VALID_ROLES:
        raise ValueError(f"invalid split_role {split_role!r}; expected {VALID_ROLES}")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{1,120}", campaign_id) or PRIVATE_NAME.search(campaign_id):
        raise ValueError(f"invalid or private-indicating campaign_id: {campaign_id!r}")

    resolved = reject_unsafe_path(capture_path)
    before_sha, before_bytes = digest_unchanged(resolved, progress=progress)

    stream_hash = sha256()
    record_count = 0
    previous_at = 0
    first_at: int | None = None
    last_at: int | None = None
    ended = False
    segment_index: int | None = None
    segment_continued: bool | None = None
    prev_segment_name: str | None = None
    precise_clock: ClockAudit | None = None
    first_sequence: int | None = None
    precise_records = 0
    parsed_bytes = 0
    source_counts: Counter[str] = Counter()
    disconnect_counts: Counter[str] = Counter()
    markets_seen: set[str] = set()

    with open_capture(resolved) as raw_stream:
        for raw_line in stream_rows(raw_stream):
            row = json.loads(raw_line)
            _, at = capture_times_ms(row)
            if at < previous_at or ended:
                raise ValueError("capture violated receipt/availability order or wrote past collector/end")
            raw_source = row.get("source", "")
            event = row.get("event", "")
            if event not in PUBLIC_EVENTS:
                raise ValueError(f"unsupported public event: {event!r}")
            if (raw_source == "collector") != (event in ("segment_start", "segment_end", "end")):
                raise ValueError("invalid collector lifecycle/footer record")
            if event == "clock_probe":
                validate_clock_probe(row)

            if event == "segment_start":
                payload = row.get("payload")
                if (
                    record_count != 0
                    or not isinstance(payload, dict)
                    or type(payload.get("segment_index")) is not int
                    or payload["segment_index"] < 0
                ):
                    raise ValueError("invalid collector/segment_start header")
                seg_idx = int(payload["segment_index"])
                segment_index = seg_idx
                prev_segment_name = payload.get("prev_segment")
                if (seg_idx > 0) != bool(prev_segment_name):
                    raise ValueError("segment_start prev_segment mismatch")
            elif event == "segment_end":
                payload = row.get("payload")
                if (
                    not isinstance(payload, dict)
                    or payload.get("segment_index") != segment_index
                    or type(payload.get("continued")) is not bool
                ):
                    raise ValueError("invalid collector/segment_end footer")
                segment_continued = payload["continued"]
                if segment_continued:
                    ended = True

            if _uses_precise_timing(row, seen=record_count, timed=bool(precise_records)):
                if precise_clock is None:
                    precise_clock = _chain_clock or ClockAudit(
                        allow_segment_offset=(segment_index is not None and segment_index > 0)
                    )
                    stamp = row["capture_timing"]
                    if precise_clock.run_id is not None:
                        if stamp.get("run_id") != precise_clock.run_id:
                            raise ValueError("run_id changed across segments")
                        if stamp.get("sequence") != precise_clock.sequence + 1:
                            raise ValueError(f"sequence gap before segment {segment_index}")
                precise_clock.observe(row)
                if first_sequence is None:
                    first_sequence = precise_clock.sequence
                precise_records += 1

            market = row.get("market")
            if not market and event == "message" and isinstance(row.get("payload"), dict):
                payload = row["payload"]
                if raw_source in ("hyperliquid", "hyperliquid_snapshot") and isinstance(payload.get("data"), dict):
                    market = payload["data"].get("coin")
                elif raw_source in ("arcus", "arcus_funding", "arcus_trades"):
                    market = payload.get("id")
                elif raw_source in ("arcus_snapshot", "bulk_snapshot"):
                    market = payload.get("market")
                elif raw_source == "bulk" and isinstance(payload.get("data"), dict):
                    market = payload["data"].get("book", {}).get("symbol")
                elif raw_source in ("lighter", "lighter_robinhood", "lighter_trades", "lighter_robinhood_trades"):
                    chan = str(payload.get("channel", ""))
                    if ":" in chan or "/" in chan:
                        market = re.split(r"[:/]", chan, maxsplit=1)[1]

            venue, domain = classify_venue_domain(raw_source, market)
            if venue != "collector":
                source_counts[f"{venue}:{domain}:{raw_source}"] += 1
                if market:
                    markets_seen.add(f"{venue}:{domain}:{market}")
            if event == "disconnect":
                disconnect_counts[raw_source] += 1

            if first_at is None:
                first_at = at
            last_at = at
            previous_at = at
            if event == "end":
                if segment_index is not None and segment_continued is not False:
                    raise ValueError("rolling terminal segment lacked segment_end(continued=false) before end")
                ended = True
            record_count += 1
            raw_bytes = raw_line if isinstance(raw_line, (bytes, bytearray)) else str(raw_line).encode("utf-8")
            stream_hash.update(raw_bytes)
            if progress is not None:
                parsed_bytes += len(raw_line)
                if parsed_bytes >= 1024 * 1024:
                    progress(parsed_bytes)
                    parsed_bytes = 0

    if progress is not None and parsed_bytes:
        progress(parsed_bytes)
    after_sha, after_bytes = digest_unchanged(resolved, progress=progress)
    if (before_sha, before_bytes) != (after_sha, after_bytes):
        raise ValueError("capture mutated while sealing")
    if not ended or record_count <= 1 or first_at is None or last_at is None:
        raise ValueError("capture missing valid publications or collector/end footer")

    is_rolling_segment = segment_index is not None
    span_ms = last_at - first_at
    # An individual rolling segment never certifies a 10h validation unit on its own;
    # contiguous chains are certified via seal_bronze_segment_chain.
    meets_ten_hour = (not is_rolling_segment) and (span_ms >= TEN_HOUR_MS)
    if is_rolling_segment:
        coverage_class = "rolling_segment"
    elif meets_ten_hour:
        coverage_class = "ten_hour_candidate"
    else:
        coverage_class = "diagnostic_short_window"

    manifest = {
        "schema_version": 1,
        "artifact_kind": "bronze_public_segment" if is_rolling_segment else "bronze_public_capture",
        "campaign_id": campaign_id,
        "collector_region": collector_region,
        "split_role": split_role,
        "capture_filename": resolved.name,
        "capture_sha256": before_sha,
        "capture_bytes": before_bytes,
        "stream_sha256": stream_hash.hexdigest(),
        "records": record_count,
        "precise_timing_records": precise_records,
        "capture_run_id": precise_clock.run_id if precise_clock is not None else None,
        "first_sequence": first_sequence,
        "last_sequence": precise_clock.sequence if precise_clock is not None else None,
        "segment_index": segment_index,
        "segment_continued": segment_continued,
        "prev_segment": prev_segment_name,
        "first_available_ms": first_at,
        "last_available_ms": last_at,
        "span_ms": span_ms,
        "meets_ten_hour_validation_unit": meets_ten_hour,
        "coverage_class": coverage_class,
        "stream_record_counts": dict(sorted(source_counts.items())),
        "disconnect_counts": dict(sorted(disconnect_counts.items())),
        "markets_observed": sorted(markets_seen),
    }
    if manifest_out is not None:
        write_immutable_json(manifest_out, manifest)
    return manifest


def seal_bronze_segment_chain(
    segment_paths: list[Path],
    *,
    campaign_id: str,
    collector_region: str,
    split_role: str,
    manifest_out: Path | None = None,
) -> dict:
    """Verify an unbroken in-process rolling segment chain (e.g. 10 x 1h -> 10h unit)."""
    if not segment_paths:
        raise ValueError("segment_paths must not be empty")
    if collector_region not in VALID_REGIONS:
        raise ValueError(f"invalid collector_region {collector_region!r}")
    if split_role not in VALID_ROLES:
        raise ValueError(f"invalid split_role {split_role!r}")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{1,120}", campaign_id) or PRIVATE_NAME.search(campaign_id):
        raise ValueError(f"invalid or private-indicating campaign_id: {campaign_id!r}")

    seg_manifests = []
    # Rotation does not reset the process clock or its per-worker reconnect epochs.
    chain_clock = ClockAudit()
    prev_last_at: int | None = None
    prev_filename: str | None = None
    total_records = 0
    total_bytes = 0
    source_counts: Counter[str] = Counter()
    disconnect_counts: Counter[str] = Counter()
    markets_seen: set[str] = set()

    for expected_idx, seg_path in enumerate(segment_paths):
        seg_meta = seal_bronze_capture(
            seg_path,
            campaign_id=campaign_id,
            collector_region=collector_region,
            split_role=split_role,
            _chain_clock=chain_clock,
        )
        if seg_meta["artifact_kind"] != "bronze_public_segment" or seg_meta["segment_index"] != expected_idx:
            raise ValueError(
                f"segment {seg_path} has segment_index={seg_meta.get('segment_index')}, expected {expected_idx}"
            )
        run_id = seg_meta["capture_run_id"]
        first_seq = seg_meta["first_sequence"]
        last_seq = seg_meta["last_sequence"]
        if not run_id or first_seq is None or last_seq is None:
            raise ValueError(f"segment {seg_path} lacks precise capture_timing run_id/sequence")
        if expected_idx:
            if seg_meta["prev_segment"] != prev_filename:
                raise ValueError(f"prev_segment pointer mismatch on segment {expected_idx}")
            if seg_meta["first_available_ms"] < (prev_last_at or 0):
                raise ValueError(f"available_at_ms regressed across segment boundary at {expected_idx}")
        is_last = expected_idx == len(segment_paths) - 1
        if not is_last and seg_meta["segment_continued"] is not True:
            raise ValueError(f"non-final segment {expected_idx} was already marked terminal")
        if is_last and seg_meta["segment_continued"] is not False:
            raise ValueError(f"final segment {expected_idx} lacks terminal collector/end")

        prev_last_at = seg_meta["last_available_ms"]
        prev_filename = seg_meta["capture_filename"]
        total_records += seg_meta["records"]
        total_bytes += seg_meta["capture_bytes"]
        source_counts.update(seg_meta["stream_record_counts"])
        disconnect_counts.update(seg_meta["disconnect_counts"])
        markets_seen.update(seg_meta["markets_observed"])
        seg_manifests.append({
            "segment_index": expected_idx,
            "capture_filename": seg_meta["capture_filename"],
            "capture_sha256": seg_meta["capture_sha256"],
            "capture_bytes": seg_meta["capture_bytes"],
            "records": seg_meta["records"],
            "first_sequence": first_seq,
            "last_sequence": last_seq,
            "first_available_ms": seg_meta["first_available_ms"],
            "last_available_ms": seg_meta["last_available_ms"],
        })

    first_ms = seg_manifests[0]["first_available_ms"]
    last_ms = seg_manifests[-1]["last_available_ms"]
    span_ms = last_ms - first_ms
    chain_manifest = {
        "schema_version": 1,
        "artifact_kind": "bronze_public_segment_chain",
        "campaign_id": campaign_id,
        "collector_region": collector_region,
        "split_role": split_role,
        "capture_run_id": chain_clock.run_id,
        "segment_count": len(seg_manifests),
        "segments": seg_manifests,
        "total_records": total_records,
        "total_capture_bytes": total_bytes,
        "first_sequence": seg_manifests[0]["first_sequence"],
        "last_sequence": seg_manifests[-1]["last_sequence"],
        "first_available_ms": first_ms,
        "last_available_ms": last_ms,
        "span_ms": span_ms,
        "meets_ten_hour_validation_unit": span_ms >= TEN_HOUR_MS,
        "coverage_class": "ten_hour_candidate" if span_ms >= TEN_HOUR_MS else "diagnostic_short_window",
        "stream_record_counts": dict(sorted(source_counts.items())),
        "disconnect_counts": dict(sorted(disconnect_counts.items())),
        "markets_observed": sorted(markets_seen),
    }
    if manifest_out is not None:
        write_immutable_json(manifest_out, chain_manifest)
    return chain_manifest


def verified_bronze_receipt_uri(receipt: object, expected_sha256: str, expected_bytes: int) -> str | None:
    """Return the recorded object URI when its receipt identifies the sealed bytes."""
    if (
        not isinstance(receipt, dict)
        or not isinstance(expected_sha256, str)
        or re.fullmatch(r"[0-9a-f]{64}", expected_sha256) is None
        or receipt.get("sha256") != expected_sha256
        or type(receipt.get("bytes")) is not int
        or receipt["bytes"] != expected_bytes
    ):
        return None
    uri = receipt.get("remote_uri")
    if isinstance(uri, str):
        scheme, separator, location = uri.partition("://")
        if separator and scheme in ("rclone", "gdrive") and location.strip():
            return uri
    return None


def evict_local_capture(
    capture_path: Path,
    *,
    manifest_path: Path,
    remote_receipt_path: Path,
    progress: Callable[[int], None] | None = None,
) -> dict:
    """Safely evict a multi-GB local capture only after Drive SHA-256 verification."""
    resolved_capture = reject_unsafe_path(capture_path)
    resolved_manifest = reject_unsafe_path(manifest_path)
    resolved_receipt = reject_unsafe_path(remote_receipt_path)

    manifest = json.loads(resolved_manifest.read_text(encoding="utf-8"))
    receipt = json.loads(resolved_receipt.read_text(encoding="utf-8"))

    local_sha, local_bytes = (
        digest_unchanged(resolved_capture)
        if progress is None
        else digest_unchanged(resolved_capture, progress=progress)
    )
    if local_sha != manifest.get("capture_sha256") or local_bytes != manifest.get("capture_bytes"):
        raise ValueError("local capture does not match sealed Bronze manifest; refusing eviction")

    remote_uri = verified_bronze_receipt_uri(receipt, local_sha, local_bytes)
    if remote_uri is None:
        raise ValueError("remote Drive receipt failed SHA-256, size, or URI verification; refusing eviction")

    tombstone_path = resolved_capture.with_name(f"{resolved_capture.name}.evicted.json")
    tombstone = {
        "schema_version": 1,
        "campaign_id": manifest["campaign_id"],
        "evicted_filename": resolved_capture.name,
        "capture_sha256": local_sha,
        "capture_bytes": local_bytes,
        "manifest_path": resolved_manifest.name,
        "remote_uri": remote_uri,
        "evicted_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    }
    try:
        write_immutable_json(tombstone_path, tombstone)
    except FileExistsError as exc:
        # A previous eviction may have recorded the tombstone before unlinking.
        existing = json.loads(reject_unsafe_path(tombstone_path).read_text(encoding="utf-8"))
        if not isinstance(existing, dict):
            raise ValueError("invalid eviction tombstone; refusing eviction") from exc
        recorded_at = existing.get("evicted_at_utc")
        if not isinstance(recorded_at, str) or not recorded_at:
            raise ValueError("invalid eviction tombstone timestamp; refusing eviction") from exc
        if existing != {**tombstone, "evicted_at_utc": recorded_at}:
            raise ValueError("conflicting eviction tombstone; refusing eviction") from exc
        tombstone = existing
    resolved_capture.unlink(missing_ok=True)
    return tombstone


def _iter_source_lines(input_path: Path):
    resolved = reject_unsafe_path(input_path, allow_directory=True)
    if resolved.is_dir():
        yield from archive_records(resolved)
        return
    if resolved.suffix == ".json":
        doc = json.loads(resolved.read_text(encoding="utf-8"))
        if doc.get("artifact_kind") != "bronze_public_segment_chain":
            raise ValueError(f"unsupported JSON input artifact_kind: {doc.get('artifact_kind')!r}")
        parent = resolved.parent
        for entry in doc["segments"]:
            seg_file = reject_unsafe_path(parent / entry["capture_filename"])
            sha, size = digest_unchanged(seg_file)
            if sha != entry["capture_sha256"] or size != entry["capture_bytes"]:
                raise ValueError(f"segment {seg_file} digest/size mismatch against chain manifest")
            with open_capture(seg_file) as handle:
                yield from stream_rows(handle)
        return
    with open_capture(resolved) as handle:
        yield from stream_rows(handle)


def _parse_bbo_side(side_obj: object, px_key: str, sz_key: str) -> tuple[Decimal | None, Decimal | None]:
    """Parse one side of a top-of-book quote, treating missing/null/zero-size as empty."""
    if side_obj is None:
        return None, None
    if not isinstance(side_obj, dict):
        raise ValueError(f"invalid BBO side object: {side_obj!r}")
    raw_px = side_obj.get(px_key)
    raw_sz = side_obj.get(sz_key)
    if raw_px is None or raw_sz is None:
        return None, None
    sz = parse_positive_dec(raw_sz, allow_zero=True)
    if sz == 0:
        return None, None
    return parse_positive_dec(raw_px), sz


def _emit_bbo_row(
    emit,
    *,
    campaign_id: str,
    collector_region: str,
    venue: str,
    domain: str,
    raw_source: str,
    market: str,
    transport: str,
    sequence: int,
    available_at_ms: int,
    received_at_ms: int,
    available_wall_ns: int | None,
    receipt_wall_ns: int | None,
    source_time_ms: int | None,
    raw_source_time: int | None,
    venue_seq: int | None,
    bid_px: Decimal | None,
    bid_sz: Decimal | None,
    ask_px: Decimal | None,
    ask_sz: Decimal | None,
    depth_levels_bid: int,
    depth_levels_ask: int,
) -> None:
    tradable = (
        bid_px is not None
        and ask_px is not None
        and bid_sz is not None
        and ask_sz is not None
        and bid_px > 0
        and ask_px > bid_px
        and bid_sz > 0
        and ask_sz > 0
    )
    bid_f = float(bid_px) if bid_px is not None else None
    ask_f = float(ask_px) if ask_px is not None else None
    mid_f = ((bid_f + ask_f) / 2.0) if (tradable and bid_f is not None and ask_f is not None) else None
    spread_bps = (
        ((ask_f - bid_f) / mid_f) * 10_000.0
        if (tradable and mid_f and bid_f is not None and ask_f is not None)
        else None
    )
    emit(
        "bbo_quotes",
        {
            "campaign_id": campaign_id,
            "collector_region": collector_region,
            "utc_date": utc_date_str(available_at_ms),
            "venue": venue,
            "domain": domain,
            "raw_source": raw_source,
            "market": market,
            "transport": transport,
            "sequence": sequence,
            "available_at_ms": available_at_ms,
            "received_at_ms": received_at_ms,
            "available_wall_ns": available_wall_ns,
            "receipt_wall_ns": receipt_wall_ns,
            "source_time_ms": source_time_ms,
            "raw_source_time": raw_source_time,
            "venue_seq": venue_seq,
            "bid_px": format_dec(bid_px) if bid_px is not None else None,
            "bid_sz": format_dec(bid_sz) if bid_sz is not None else None,
            "ask_px": format_dec(ask_px) if ask_px is not None else None,
            "ask_sz": format_dec(ask_sz) if ask_sz is not None else None,
            "bid_px_f64": bid_f,
            "ask_px_f64": ask_f,
            "mid_px_f64": mid_f,
            "spread_bps_f64": spread_bps,
            "tradable": tradable,
            "depth_levels_bid": depth_levels_bid,
            "depth_levels_ask": depth_levels_ask,
        },
    )


@dataclass(frozen=True)
class ZeroSizeTradeScope:
    source: str
    market: str
    observations: int

    def __post_init__(self) -> None:
        if self.source not in ("lighter_trades", "lighter_robinhood_trades"):
            raise ValueError("expected a Lighter Core or Robinhood public trade source")
        if not isinstance(self.market, str) or not re.fullmatch(r"0|[1-9][0-9]*", self.market):
            raise ValueError("expected a numeric Lighter market ID")
        if type(self.observations) is not int or self.observations <= 0:
            raise ValueError("expected a positive count of zero-size observations")


@dataclass(frozen=True)
class WithheldBookScope:
    source: str
    market: str
    invalid_nonces: int

    def __post_init__(self) -> None:
        if self.source not in ("lighter", "lighter_robinhood"):
            raise ValueError("expected a Lighter public book source")
        if not isinstance(self.market, str) or not re.fullmatch(r"0|[1-9][0-9]*", self.market):
            raise ValueError("expected a numeric Lighter book market ID")
        if type(self.invalid_nonces) is not int or self.invalid_nonces <= 0:
            raise ValueError("expected a positive count of nonpositive book nonces")


def normalize_capture(
    input_path: Path,
    output_dir: Path,
    *,
    campaign_id: str,
    collector_region: str,
    precise_times: bool = False,
    split_role: str | None = None,
    bronze_capture_sha256: str | None = None,
    withheld_arcus_trade_markets: frozenset[str] = frozenset(),
    zero_size_trade_scope: ZeroSizeTradeScope | None = None,
    withheld_book: WithheldBookScope | None = None,
) -> dict:
    """Normalize a sealed capture or partitioned archive into 4 receipt-causal Silver tables."""
    if collector_region not in VALID_REGIONS:
        raise ValueError(f"invalid collector_region: {collector_region!r}")
    if split_role is not None and split_role not in VALID_ROLES:
        raise ValueError(f"invalid split_role: {split_role!r}; expected {VALID_ROLES}")
    if bronze_capture_sha256 is not None and not re.fullmatch(r"[0-9a-f]{64}", bronze_capture_sha256):
        raise ValueError(f"invalid bronze_capture_sha256: {bronze_capture_sha256!r}")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{1,120}", campaign_id) or PRIVATE_NAME.search(campaign_id):
        raise ValueError(f"invalid or private-indicating campaign_id: {campaign_id!r}")
    if os.path.lexists(output_dir):
        raise FileExistsError(f"Silver staging directory already exists: {output_dir}")
    with staged_output_dir(output_dir, create_parents=True) as staging_dir:
        return _normalize_capture_into_staging(
            input_path,
            staging_dir,
            campaign_id=campaign_id,
            collector_region=collector_region,
            precise_times=precise_times,
            split_role=split_role,
            bronze_capture_sha256=bronze_capture_sha256,
            withheld_arcus_trade_markets=withheld_arcus_trade_markets,
            zero_size_trade_scope=zero_size_trade_scope,
            withheld_book=withheld_book,
        )


def _normalize_capture_into_staging(
    input_path: Path,
    output_dir: Path,
    *,
    campaign_id: str,
    collector_region: str,
    precise_times: bool = False,
    split_role: str | None = None,
    bronze_capture_sha256: str | None = None,
    withheld_arcus_trade_markets: frozenset[str] = frozenset(),
    zero_size_trade_scope: ZeroSizeTradeScope | None = None,
    withheld_book: WithheldBookScope | None = None,
) -> dict:
    table_counts = {name: 0 for name in TABLES}
    table_hashes = {name: sha256() for name in TABLES}
    books: dict[tuple[str, str], StatefulOrderBook] = {}
    trade_online_since: dict[tuple[str, str], int | None] = {}
    trade_seen: dict[tuple[str, str], dict] = {}
    withheld_messages = {market: 0 for market in sorted(withheld_arcus_trade_markets)}
    omitted_books = {"snapshots": 0, "updates": 0, "invalid_nonces": 0}
    zero_size_observations = 0
    ended = False
    previous_at = 0
    previous_raw_at = 0
    clock_audit = ClockAudit() if precise_times else None
    sync_on_close = False

    with ExitStack() as stack:
        writers = {}
        for name in TABLES:
            file_path = output_dir / f"{name}.ndjson.gz"
            raw_file = stack.enter_context(file_path.open("xb"))
            stack.callback(lambda f=raw_file: (f.flush(), os.fsync(f.fileno())) if sync_on_close else None)
            gz = stack.enter_context(
                gzip.GzipFile(filename="", fileobj=raw_file, mode="wb", mtime=0, compresslevel=3)
            )
            writers[name] = gz

        def emit(table: str, record: dict) -> None:
            line = json.dumps(record, separators=(",", ":"), sort_keys=True, allow_nan=False) + "\n"
            encoded = line.encode("utf-8")
            writers[table].write(encoded)
            table_counts[table] += 1
            table_hashes[table].update(encoded)

        for seq, raw_line in enumerate(_iter_source_lines(input_path)):
            row = json.loads(raw_line)
            raw_source = row["source"]
            event = row["event"]
            received_ms, raw_at = capture_times_ms(row)
            avail_ms = raw_at
            if clock_audit is not None and _uses_precise_timing(row, seen=seq, timed=clock_audit.run_id is not None):
                avail_ms = clock_audit.observe(row)
            if raw_at < previous_raw_at or avail_ms < previous_at or ended:
                raise ValueError("capture receipt/availability invariant violated during normalization")
            previous_raw_at = raw_at
            previous_at = avail_ms

            timing = row.get("capture_timing") or {}
            avail_wall_ns = timing.get("available_wall_ns")
            receipt_wall_ns = timing.get("receipt_wall_ns")
            conn_epoch = timing.get("connection_epoch")
            req_sent_ms = row.get("request_sent_at_ms")
            payload = row.get("payload")
            market = row.get("market")

            # Keep the original sequence and audit every receipt clock. A projected
            # market has neither an online trades subscription nor usable prints.
            if withheld_messages and raw_source == "arcus_trades" and event in ("subscribed", "message"):
                envelope_market = payload.get("id") if isinstance(payload, dict) else None
                if market in withheld_messages or envelope_market in withheld_messages:
                    if (not envelope_market or (market and market != envelope_market)
                            or payload.get("channel") != "trades"):
                        raise ValueError("ambiguous Arcus market in withheld trade stream")
                    withheld_messages[envelope_market] += 1
                    continue

            if raw_source == "collector" and event in ("segment_start", "segment_end"):
                emit(
                    "feed_lifecycle",
                    {
                        "campaign_id": campaign_id,
                        "collector_region": collector_region,
                        "utc_date": utc_date_str(avail_ms),
                        "venue": "collector",
                        "domain": "session",
                        "raw_source": "collector",
                        "market": None,
                        "sequence": seq,
                        "available_at_ms": avail_ms,
                        "received_at_ms": received_ms,
                        "request_sent_at_ms": None,
                        "connection_epoch": conn_epoch,
                        "event": event,
                        "detail": str(payload.get("segment_index")) if isinstance(payload, dict) else None,
                    },
                )
                continue

            if raw_source == "collector" and event == "end":
                ended = True
                emit(
                    "feed_lifecycle",
                    {
                        "campaign_id": campaign_id,
                        "collector_region": collector_region,
                        "utc_date": utc_date_str(avail_ms),
                        "venue": "collector",
                        "domain": "session",
                        "raw_source": "collector",
                        "market": None,
                        "sequence": seq,
                        "available_at_ms": avail_ms,
                        "received_at_ms": received_ms,
                        "request_sent_at_ms": None,
                        "connection_epoch": conn_epoch,
                        "event": "end",
                        "detail": None,
                    },
                )
                continue

            if event in ("connected", "disconnect", "clock_refresh", "clock_probe", "subscribed"):
                if event == "clock_probe":
                    validate_clock_probe(row)
                sub_market = market
                if event == "subscribed" and isinstance(payload, dict):
                    sub_market = sub_market or payload.get("coin") or payload.get("id")
                venue, domain = classify_venue_domain(raw_source, sub_market)
                if event in ("disconnect", "clock_refresh"):
                    for key in [k for k in books if k[0] == raw_source and (sub_market is None or k[1] == sub_market)]:
                        books[key].reset()
                    for key in [
                        k
                        for k in trade_online_since
                        if k[0] == raw_source and (sub_market is None or k[1] == sub_market)
                    ]:
                        trade_online_since[key] = None
                if raw_source == "hyperliquid_trades" and event == "subscribed" and isinstance(payload, dict):
                    if payload.get("type") == "trades" and sub_market:
                        trade_online_since[(raw_source, sub_market)] = received_ms
                if raw_source == "arcus_trades" and event == "subscribed" and isinstance(payload, dict):
                    if payload.get("channel") == "trades" and sub_market:
                        trade_online_since[(raw_source, sub_market)] = received_ms
                emit(
                    "feed_lifecycle",
                    {
                        "campaign_id": campaign_id,
                        "collector_region": collector_region,
                        "utc_date": utc_date_str(avail_ms),
                        "venue": venue,
                        "domain": domain,
                        "raw_source": raw_source,
                        "market": sub_market,
                        "sequence": seq,
                        "available_at_ms": avail_ms,
                        "received_at_ms": received_ms,
                        "request_sent_at_ms": req_sent_ms,
                        "connection_epoch": conn_epoch,
                        "event": event,
                        "detail": payload.get("type") if isinstance(payload, dict) else None,
                    },
                )
                continue

            if event != "message" or not isinstance(payload, dict):
                continue

            # 1. Binance USD-M BBO
            if raw_source == "binance":
                mkt = market or payload["s"]
                venue, domain = classify_venue_domain(raw_source, mkt)
                bid_px = parse_positive_dec(payload["b"])
                bid_sz = parse_positive_dec(payload["B"])
                ask_px = parse_positive_dec(payload["a"])
                ask_sz = parse_positive_dec(payload["A"])
                src_ms = payload.get("T") or payload.get("E")
                _emit_bbo_row(
                    emit,
                    campaign_id=campaign_id,
                    collector_region=collector_region,
                    venue=venue,
                    domain=domain,
                    raw_source=raw_source,
                    market=mkt,
                    transport="ws",
                    sequence=seq,
                    available_at_ms=avail_ms,
                    received_at_ms=received_ms,
                    available_wall_ns=avail_wall_ns,
                    receipt_wall_ns=receipt_wall_ns,
                    source_time_ms=int(src_ms) if src_ms is not None else None,
                    raw_source_time=int(payload["E"]) if payload.get("E") is not None else None,
                    venue_seq=int(payload["u"]) if payload.get("u") is not None else None,
                    bid_px=bid_px,
                    bid_sz=bid_sz,
                    ask_px=ask_px,
                    ask_sz=ask_sz,
                    depth_levels_bid=1,
                    depth_levels_ask=1,
                )

            # 2. Coinbase Spot Ticker
            elif raw_source == "coinbase":
                if payload.get("type") != "ticker":
                    continue
                mkt = payload["product_id"]
                venue, domain = classify_venue_domain(raw_source, mkt)
                bid_px = parse_positive_dec(payload["best_bid"])
                ask_px = parse_positive_dec(payload["best_ask"])
                bid_sz = parse_positive_dec(payload.get("best_bid_size", "1"))
                ask_sz = parse_positive_dec(payload.get("best_ask_size", "1"))
                src_ms = parse_rfc3339_ms(payload["time"]) if payload.get("time") else None
                _emit_bbo_row(
                    emit,
                    campaign_id=campaign_id,
                    collector_region=collector_region,
                    venue=venue,
                    domain=domain,
                    raw_source=raw_source,
                    market=mkt,
                    transport="ws",
                    sequence=seq,
                    available_at_ms=avail_ms,
                    received_at_ms=received_ms,
                    available_wall_ns=avail_wall_ns,
                    receipt_wall_ns=receipt_wall_ns,
                    source_time_ms=src_ms,
                    raw_source_time=src_ms,
                    venue_seq=int(payload["sequence"]) if payload.get("sequence") is not None else None,
                    bid_px=bid_px,
                    bid_sz=bid_sz,
                    ask_px=ask_px,
                    ask_sz=ask_sz,
                    depth_levels_bid=1,
                    depth_levels_ask=1,
                )

            # 3. Arcus & BULK (WebSocket + REST Snapshots)
            elif raw_source in ("arcus", "arcus_funding", "arcus_snapshot", "bulk", "bulk_snapshot"):
                is_snap = raw_source.endswith("_snapshot")
                transport = "rest_snapshot" if is_snap else "ws"
                arcus_chan = None
                if raw_source in ("arcus", "arcus_funding"):
                    arcus_chan = payload.get("channel")
                    if arcus_chan == "funding_and_ctx":
                        if payload.get("type") not in ("subscribed", "channel_data", "message"):
                            continue
                        contents = payload.get("contents")
                        mkt = payload.get("id") or market or ""
                        if not isinstance(contents, dict) or not mkt:
                            continue
                        venue, domain = classify_venue_domain(raw_source, mkt)
                        ctx_kind = contents.get("ctxKind")
                        if ctx_kind == "market_ctx":
                            raw_oracle = contents.get("oraclePrice") or contents.get("indexPrice")
                            raw_mark = contents.get("markPrice")
                            oracle_dec = parse_positive_dec(raw_oracle) if raw_oracle else None
                            mark_dec = parse_positive_dec(raw_mark) if raw_mark else None
                            raw_rate = (
                                contents.get("fundingRate")
                                if contents.get("fundingRate") not in (None, "")
                                else contents.get("nextFundingRate")
                            )
                            rate_dec = Decimal(str(raw_rate)) if raw_rate not in (None, "") else None
                            rate_bps = rate_dec * Decimal("10000") if rate_dec is not None else None
                            next_at = contents.get("nextFundingAt")
                            slot_ms = (
                                (int(next_at) // 1_000 if int(next_at) >= 10**14 else int(next_at))
                                if next_at is not None
                                else None
                            )
                            emit(
                                "funding_and_ctx",
                                {
                                    "campaign_id": campaign_id,
                                    "collector_region": collector_region,
                                    "utc_date": utc_date_str(avail_ms),
                                    "venue": venue,
                                    "domain": domain,
                                    "raw_source": raw_source,
                                    "market": mkt,
                                    "ctx_kind": "market_ctx",
                                    "sequence": seq,
                                    "available_at_ms": avail_ms,
                                    "received_at_ms": received_ms,
                                    "source_time_ms": None,
                                    "funding_slot_ms": slot_ms,
                                    "oracle_px": format_dec(oracle_dec) if oracle_dec is not None else None,
                                    "mark_px": format_dec(mark_dec) if mark_dec is not None else None,
                                    "funding_rate_raw": format_dec(rate_dec) if rate_dec is not None else None,
                                    "funding_rate_bps": format_dec(rate_bps) if rate_bps is not None else None,
                                    "oracle_px_f64": float(oracle_dec) if oracle_dec is not None else None,
                                    "mark_px_f64": float(mark_dec) if mark_dec is not None else None,
                                    "funding_rate_bps_f64": float(rate_bps) if rate_bps is not None else None,
                                },
                            )
                        elif ctx_kind == "hourly_funding_history":
                            raw_rates = contents.get("fundingRates")
                            if isinstance(raw_rates, dict):
                                raw_rates = raw_rates.get("fundingRates")
                            for point in raw_rates or []:
                                raw_t = int(point["time"])
                                stamp_ms = raw_t // 1_000 if raw_t >= 10**14 else raw_t
                                slot_ms = (stamp_ms // 3_600_000) * 3_600_000
                                rate_dec = Decimal(str(point["fundingRate"]))
                                rate_bps = rate_dec * Decimal("10000")
                                emit(
                                    "funding_and_ctx",
                                    {
                                        "campaign_id": campaign_id,
                                        "collector_region": collector_region,
                                        "utc_date": utc_date_str(avail_ms),
                                        "venue": venue,
                                        "domain": domain,
                                        "raw_source": raw_source,
                                        "market": mkt,
                                        "ctx_kind": "hourly_funding_history",
                                        "sequence": seq,
                                        "available_at_ms": avail_ms,
                                        "received_at_ms": received_ms,
                                        "source_time_ms": stamp_ms,
                                        "funding_slot_ms": slot_ms,
                                        "oracle_px": None,
                                        "mark_px": None,
                                        "funding_rate_raw": format_dec(rate_dec),
                                        "funding_rate_bps": format_dec(rate_bps),
                                        "oracle_px_f64": None,
                                        "mark_px_f64": None,
                                        "funding_rate_bps_f64": float(rate_bps),
                                    },
                                )
                        continue
                    if arcus_chan not in ("l2Orderbook", "bbo") or payload.get("type") not in (
                        "subscribed",
                        "channel_data",
                        "message",
                    ):
                        continue
                    book_body = payload.get("contents")
                    if not isinstance(book_body, dict) or not book_body:
                        continue
                    mkt = payload["id"]
                elif raw_source == "arcus_snapshot":
                    mkt = payload["market"]
                    book_body = payload["data"]
                elif raw_source == "bulk":
                    if payload.get("type") != "l2Snapshot":
                        continue
                    book_body = payload["data"]["book"]
                    mkt = book_body["symbol"]
                else:
                    mkt = payload["market"]
                    book_body = payload["data"]
                    if book_body.get("symbol") != mkt:
                        continue

                venue, domain = classify_venue_domain(raw_source, mkt)
                venue_seq = None
                if venue == "arcus":
                    raw_ts = int(book_body["timestamp"])
                    src_ms = raw_ts // 1_000
                    if arcus_chan == "bbo":
                        bid_px, bid_sz = _parse_bbo_side(book_body.get("bestBid"), "price", "size")
                        ask_px, ask_sz = _parse_bbo_side(book_body.get("bestAsk"), "price", "size")
                        depth_levels_bid = 1 if bid_px is not None else 0
                        depth_levels_ask = 1 if ask_px is not None else 0
                        if book_body.get("globalSequenceId") is not None:
                            venue_seq = int(book_body["globalSequenceId"])
                    else:
                        bids = [( parse_positive_dec(p), parse_positive_dec(s) ) for p, s in book_body.get("bids", [])]
                        asks = [( parse_positive_dec(p), parse_positive_dec(s) ) for p, s in book_body.get("asks", [])]
                        bid_px, bid_sz = bids[0] if bids else (None, None)
                        ask_px, ask_sz = asks[0] if asks else (None, None)
                        depth_levels_bid = len(bids)
                        depth_levels_ask = len(asks)
                else:
                    if book_body.get("updateType") != "snapshot":
                        continue
                    raw_ts = int(book_body["timestamp"])
                    src_ms = bulk_timestamp_ms(raw_ts)
                    lvls = book_body.get("levels", [[], []])
                    bids = [(parse_positive_dec(item["px"]), parse_positive_dec(item["sz"])) for item in lvls[0]]
                    asks = [(parse_positive_dec(item["px"]), parse_positive_dec(item["sz"])) for item in lvls[1]]
                    bid_px, bid_sz = bids[0] if bids else (None, None)
                    ask_px, ask_sz = asks[0] if asks else (None, None)
                    depth_levels_bid = len(bids)
                    depth_levels_ask = len(asks)

                _emit_bbo_row(
                    emit,
                    campaign_id=campaign_id,
                    collector_region=collector_region,
                    venue=venue,
                    domain=domain,
                    raw_source=raw_source,
                    market=mkt,
                    transport=transport,
                    sequence=seq,
                    available_at_ms=avail_ms,
                    received_at_ms=received_ms,
                    available_wall_ns=avail_wall_ns,
                    receipt_wall_ns=receipt_wall_ns,
                    source_time_ms=src_ms,
                    raw_source_time=raw_ts,
                    venue_seq=venue_seq,
                    bid_px=bid_px,
                    bid_sz=bid_sz,
                    ask_px=ask_px,
                    ask_sz=ask_sz,
                    depth_levels_bid=depth_levels_bid,
                    depth_levels_ask=depth_levels_ask,
                )

            # 4. Lighter Core & Lighter Robinhood Books + Market Stats
            elif raw_source in ("lighter", "lighter_robinhood"):
                chan = str(payload.get("channel", ""))
                if ":" not in chan and "/" not in chan:
                    continue
                _, mkt_id = re.split(r"[:/]", chan, maxsplit=1)
                venue, domain = classify_venue_domain(raw_source, mkt_id)
                msg_type = payload.get("type", "")
                if (withheld_book and raw_source == withheld_book.source and mkt_id == withheld_book.market
                        and msg_type in ("subscribed/order_book", "update/order_book")):
                    if chan not in (f"order_book:{mkt_id}", f"order_book/{mkt_id}"):
                        raise ValueError("ambiguous channel in withheld Lighter book")
                    nonce = payload["order_book"]["nonce"]
                    if type(nonce) is not int:
                        raise ValueError("expected an integer nonce in withheld Lighter book")
                    omitted_books["invalid_nonces"] += int(nonce <= 0)
                    omitted_books["snapshots" if msg_type == "subscribed/order_book" else "updates"] += 1
                    continue
                if req_sent_ms is not None and msg_type in ("subscribed/order_book", "subscribed/market_stats"):
                    emit(
                        "feed_lifecycle",
                        {
                            "campaign_id": campaign_id,
                            "collector_region": collector_region,
                            "utc_date": utc_date_str(avail_ms),
                            "venue": venue,
                            "domain": domain,
                            "raw_source": raw_source,
                            "market": mkt_id,
                            "sequence": seq,
                            "available_at_ms": avail_ms,
                            "received_at_ms": received_ms,
                            "request_sent_at_ms": req_sent_ms,
                            "connection_epoch": conn_epoch,
                            "event": "subscribed",
                            "detail": msg_type,
                        },
                    )
                if msg_type in ("subscribed/order_book", "update/order_book"):
                    ob = payload["order_book"]
                    raw_us = int(ob["last_updated_at"])
                    src_ms = raw_us // 1_000
                    state = books.setdefault((raw_source, mkt_id), StatefulOrderBook())
                    outcome = state.apply(
                        nonce=int(ob["nonce"]),
                        begin_nonce=int(ob.get("begin_nonce", 0)),
                        time_us=raw_us,
                        bids=[(lvl["price"], lvl["size"]) for lvl in ob.get("bids", [])],
                        asks=[(lvl["price"], lvl["size"]) for lvl in ob.get("asks", [])],
                        snapshot=(msg_type == "subscribed/order_book"),
                    )
                    if outcome == "gap":
                        emit(
                            "feed_lifecycle",
                            {
                                "campaign_id": campaign_id,
                                "collector_region": collector_region,
                                "utc_date": utc_date_str(avail_ms),
                                "venue": venue,
                                "domain": domain,
                                "raw_source": raw_source,
                                "market": mkt_id,
                                "sequence": seq,
                                "available_at_ms": avail_ms,
                                "received_at_ms": received_ms,
                                "request_sent_at_ms": None,
                                "connection_epoch": conn_epoch,
                                "event": "sequence_gap",
                                "detail": f"lighter_nonce:{ob.get('begin_nonce')}->{ob.get('nonce')}",
                            },
                        )
                    elif outcome == "book":
                        bid_px, bid_sz, ask_px, ask_sz, nb, na = state.top_of_book()
                        _emit_bbo_row(
                            emit,
                            campaign_id=campaign_id,
                            collector_region=collector_region,
                            venue=venue,
                            domain=domain,
                            raw_source=raw_source,
                            market=mkt_id,
                            transport="ws",
                            sequence=seq,
                            available_at_ms=avail_ms,
                            received_at_ms=received_ms,
                            available_wall_ns=avail_wall_ns,
                            receipt_wall_ns=receipt_wall_ns,
                            source_time_ms=src_ms,
                            raw_source_time=raw_us,
                            venue_seq=int(ob["nonce"]),
                            bid_px=bid_px,
                            bid_sz=bid_sz,
                            ask_px=ask_px,
                            ask_sz=ask_sz,
                            depth_levels_bid=nb,
                            depth_levels_ask=na,
                        )
                elif msg_type in ("subscribed/market_stats", "update/market_stats"):
                    stats = payload["market_stats"]
                    oracle_dec = parse_positive_dec(stats["index_price"])
                    mark_dec = parse_positive_dec(stats["mark_price"]) if stats.get("mark_price") else None
                    # Lighter current_funding_rate is reported in %/hour (e.g. "0.0012" = 0.0012%/h = 0.12 bps/h).
                    raw_cur_rate = stats.get("current_funding_rate")
                    rate_dec = Decimal(str(raw_cur_rate)) if raw_cur_rate is not None else None
                    rate_bps = rate_dec * Decimal("100") if rate_dec is not None else None
                    pub_ms = int(payload["timestamp"]) if payload.get("timestamp") is not None else None
                    emit(
                        "funding_and_ctx",
                        {
                            "campaign_id": campaign_id,
                            "collector_region": collector_region,
                            "utc_date": utc_date_str(avail_ms),
                            "venue": venue,
                            "domain": domain,
                            "raw_source": raw_source,
                            "market": stats.get("symbol") or mkt_id,
                            "ctx_kind": "market_stats",
                            "sequence": seq,
                            "available_at_ms": avail_ms,
                            "received_at_ms": received_ms,
                            "source_time_ms": pub_ms,
                            "funding_slot_ms": stats.get("funding_timestamp"),
                            "oracle_px": format_dec(oracle_dec),
                            "mark_px": format_dec(mark_dec) if mark_dec is not None else None,
                            "funding_rate_raw": format_dec(rate_dec) if rate_dec is not None else None,
                            "funding_rate_bps": format_dec(rate_bps) if rate_bps is not None else None,
                            "oracle_px_f64": float(oracle_dec),
                            "mark_px_f64": float(mark_dec) if mark_dec is not None else None,
                            "funding_rate_bps_f64": float(rate_bps) if rate_bps is not None else None,
                        },
                    )

            # 5. Hyperliquid Core, Entropy (io:*), and TradeXYZ (xyz:*) Books + Contexts + Hourly Funding
            elif raw_source in ("hyperliquid", "hyperliquid_snapshot"):
                is_snap = raw_source == "hyperliquid_snapshot"
                data = payload["data"]
                chan = payload.get("channel", "")
                mkt = str(data.get("coin") or market or "") if chan == "bbo" else data["coin"]
                venue, domain = classify_venue_domain(raw_source, mkt)
                if chan == "l2Book":
                    lvls = data["levels"]
                    bids = [(parse_positive_dec(item["px"]), parse_positive_dec(item["sz"])) for item in lvls[0]]
                    asks = [(parse_positive_dec(item["px"]), parse_positive_dec(item["sz"])) for item in lvls[1]]
                    bid_px, bid_sz = bids[0] if bids else (None, None)
                    ask_px, ask_sz = asks[0] if asks else (None, None)
                    src_ms = int(data["time"])
                    _emit_bbo_row(
                        emit,
                        campaign_id=campaign_id,
                        collector_region=collector_region,
                        venue=venue,
                        domain=domain,
                        raw_source=raw_source,
                        market=mkt,
                        transport="rest_snapshot" if is_snap else "ws",
                        sequence=seq,
                        available_at_ms=avail_ms,
                        received_at_ms=received_ms,
                        available_wall_ns=avail_wall_ns,
                        receipt_wall_ns=receipt_wall_ns,
                        source_time_ms=src_ms,
                        raw_source_time=src_ms,
                        venue_seq=None,
                        bid_px=bid_px,
                        bid_sz=bid_sz,
                        ask_px=ask_px,
                        ask_sz=ask_sz,
                        depth_levels_bid=len(bids),
                        depth_levels_ask=len(asks),
                    )
                elif chan == "bbo" and not is_snap:
                    bbo = data.get("bbo")
                    if not isinstance(bbo, (list, tuple)) or len(bbo) != 2:
                        raise ValueError("invalid Hyperliquid bbo payload")
                    bid_px, bid_sz = _parse_bbo_side(bbo[0], "px", "sz")
                    ask_px, ask_sz = _parse_bbo_side(bbo[1], "px", "sz")
                    src_ms = int(data["time"]) if data.get("time") is not None else None
                    _emit_bbo_row(
                        emit,
                        campaign_id=campaign_id,
                        collector_region=collector_region,
                        venue=venue,
                        domain=domain,
                        raw_source=raw_source,
                        market=mkt,
                        transport="ws",
                        sequence=seq,
                        available_at_ms=avail_ms,
                        received_at_ms=received_ms,
                        available_wall_ns=avail_wall_ns,
                        receipt_wall_ns=receipt_wall_ns,
                        source_time_ms=src_ms,
                        raw_source_time=src_ms,
                        venue_seq=None,
                        bid_px=bid_px,
                        bid_sz=bid_sz,
                        ask_px=ask_px,
                        ask_sz=ask_sz,
                        depth_levels_bid=1 if bid_px is not None else 0,
                        depth_levels_ask=1 if ask_px is not None else 0,
                    )
                elif chan == "activeAssetCtx" and not is_snap:
                    ctx = data["ctx"]
                    oracle_dec = parse_positive_dec(ctx["oraclePx"])
                    mark_dec = parse_positive_dec(ctx["markPx"]) if ctx.get("markPx") else None
                    rate_dec = Decimal(str(ctx["funding"])) if ctx.get("funding") is not None else None
                    rate_bps = rate_dec * Decimal("10000") if rate_dec is not None else None
                    emit(
                        "funding_and_ctx",
                        {
                            "campaign_id": campaign_id,
                            "collector_region": collector_region,
                            "utc_date": utc_date_str(avail_ms),
                            "venue": venue,
                            "domain": domain,
                            "raw_source": raw_source,
                            "market": mkt,
                            "ctx_kind": "active_asset_ctx",
                            "sequence": seq,
                            "available_at_ms": avail_ms,
                            "received_at_ms": received_ms,
                            "source_time_ms": None,
                            "funding_slot_ms": None,
                            "oracle_px": format_dec(oracle_dec),
                            "mark_px": format_dec(mark_dec) if mark_dec is not None else None,
                            "funding_rate_raw": format_dec(rate_dec) if rate_dec is not None else None,
                            "funding_rate_bps": format_dec(rate_bps) if rate_bps is not None else None,
                            "oracle_px_f64": float(oracle_dec),
                            "mark_px_f64": float(mark_dec) if mark_dec is not None else None,
                            "funding_rate_bps_f64": float(rate_bps) if rate_bps is not None else None,
                        },
                    )

            elif raw_source == "hyperliquid_funding":
                mkt = market or ""
                venue, domain = classify_venue_domain(raw_source, mkt)
                for point in payload.get("data", []):
                    stamp = int(point["time"])
                    slot = (stamp // 3_600_000) * 3_600_000
                    if point.get("coin") != mkt or not (0 <= stamp - slot <= 10_000) or stamp > received_ms:
                        raise ValueError("invalid Hyperliquid hourly funding record")
                    rate_dec = Decimal(str(point["fundingRate"]))
                    rate_bps = rate_dec * Decimal("10000")
                    emit(
                        "funding_and_ctx",
                        {
                            "campaign_id": campaign_id,
                            "collector_region": collector_region,
                            "utc_date": utc_date_str(avail_ms),
                            "venue": venue,
                            "domain": domain,
                            "raw_source": raw_source,
                            "market": mkt,
                            "ctx_kind": "hourly_funding_history",
                            "sequence": seq,
                            "available_at_ms": avail_ms,
                            "received_at_ms": received_ms,
                            "source_time_ms": stamp,
                            "funding_slot_ms": slot,
                            "oracle_px": None,
                            "mark_px": None,
                            "funding_rate_raw": format_dec(rate_dec),
                            "funding_rate_bps": format_dec(rate_bps),
                            "oracle_px_f64": None,
                            "mark_px_f64": None,
                            "funding_rate_bps_f64": float(rate_bps),
                        },
                    )

            # 6. Extended Orderbook & Index Stream
            elif raw_source == "extended":
                data = payload["data"]
                mkt = data["m"]
                venue, domain = classify_venue_domain(raw_source, mkt)
                ext_seq = int(payload["seq"])
                src_ms = int(payload["ts"])
                is_snap = payload.get("type") == "SNAPSHOT"
                qty_field = "q" if is_snap else "c"
                state = books.setdefault((raw_source, mkt), StatefulOrderBook())
                outcome = state.apply(
                    nonce=ext_seq,
                    begin_nonce=ext_seq - 1,
                    time_us=src_ms * 1_000,
                    bids=[(lvl["p"], lvl[qty_field]) for lvl in data.get("b", [])],
                    asks=[(lvl["p"], lvl[qty_field]) for lvl in data.get("a", [])],
                    snapshot=is_snap,
                )
                if outcome == "gap":
                    emit(
                        "feed_lifecycle",
                        {
                            "campaign_id": campaign_id,
                            "collector_region": collector_region,
                            "utc_date": utc_date_str(avail_ms),
                            "venue": venue,
                            "domain": domain,
                            "raw_source": raw_source,
                            "market": mkt,
                            "sequence": seq,
                            "available_at_ms": avail_ms,
                            "received_at_ms": received_ms,
                            "request_sent_at_ms": None,
                            "connection_epoch": conn_epoch,
                            "event": "sequence_gap",
                            "detail": f"extended_seq:{ext_seq}",
                        },
                    )
                elif outcome == "book":
                    bid_px, bid_sz, ask_px, ask_sz, nb, na = state.top_of_book()
                    _emit_bbo_row(
                        emit,
                        campaign_id=campaign_id,
                        collector_region=collector_region,
                        venue=venue,
                        domain=domain,
                        raw_source=raw_source,
                        market=mkt,
                        transport="ws",
                        sequence=seq,
                        available_at_ms=avail_ms,
                        received_at_ms=received_ms,
                        available_wall_ns=avail_wall_ns,
                        receipt_wall_ns=receipt_wall_ns,
                        source_time_ms=src_ms,
                        raw_source_time=src_ms,
                        venue_seq=ext_seq,
                        bid_px=bid_px,
                        bid_sz=bid_sz,
                        ask_px=ask_px,
                        ask_sz=ask_sz,
                        depth_levels_bid=nb,
                        depth_levels_ask=na,
                    )

            elif raw_source == "extended_index":
                data = payload["data"]
                mkt = data["m"]
                venue, domain = classify_venue_domain(raw_source, mkt)
                oracle_dec = parse_positive_dec(data["p"])
                emit(
                    "funding_and_ctx",
                    {
                        "campaign_id": campaign_id,
                        "collector_region": collector_region,
                        "utc_date": utc_date_str(avail_ms),
                        "venue": venue,
                        "domain": domain,
                        "raw_source": raw_source,
                        "market": mkt,
                        "ctx_kind": "index_price",
                        "sequence": seq,
                        "available_at_ms": avail_ms,
                        "received_at_ms": received_ms,
                        "source_time_ms": int(data["ts"]),
                        "funding_slot_ms": None,
                        "oracle_px": format_dec(oracle_dec),
                        "mark_px": None,
                        "funding_rate_raw": None,
                        "funding_rate_bps": None,
                        "oracle_px_f64": float(oracle_dec),
                        "mark_px_f64": None,
                        "funding_rate_bps_f64": None,
                    },
                )

            # 7. Public Trade Tapes (Arcus, Hyperliquid/Entropy/TradeXYZ, Lighter Core & Robinhood, Extended)
            elif raw_source in (
                "arcus_trades",
                "hyperliquid_trades",
                "lighter_trades",
                "lighter_robinhood_trades",
                "extended_trades",
            ):
                if raw_source == "arcus_trades":
                    mkt = market or payload.get("id") or ""
                    venue, domain = classify_venue_domain(raw_source, mkt)
                    online_since = trade_online_since.get((raw_source, mkt))
                    if online_since is None:
                        raise ValueError(f"Arcus trade batch received before subscription ack on {mkt}")
                    if payload.get("channel") != "trades" or payload.get("id") != mkt:
                        raise ValueError(f"invalid Arcus trade channel or market envelope on {mkt}")
                    seen = trade_seen.setdefault((raw_source, mkt), {})
                    for trade_idx, trd in enumerate(payload.get("contents") or []):
                        if trd.get("marketDisplayName") != mkt:
                            continue
                        tid = str(trd["tradeId"])
                        raw_us = int(trd["timestamp"])
                        if raw_us <= 0:
                            raise ValueError("non-positive Arcus trade timestamp")
                        stamp = raw_us // 1_000
                        side = {"BUY": "buy", "SELL": "sell"}[trd["side"]]
                        px_dec = parse_positive_dec(trd["price"])
                        sz_dec = parse_positive_dec(trd["size"])
                        dedup_val = (raw_us, format_dec(px_dec), format_dec(sz_dec), side)
                        if tid in seen:
                            if seen[tid] != dedup_val:
                                raise ValueError("conflicting duplicate Arcus trade")
                            continue
                        seen[tid] = dedup_val
                        explicit_idx = trd.get("tradeIndex")
                        emit(
                            "public_trades",
                            {
                                "campaign_id": campaign_id,
                                "collector_region": collector_region,
                                "utc_date": utc_date_str(avail_ms),
                                "venue": venue,
                                "domain": domain,
                                "raw_source": raw_source,
                                "market": mkt,
                                "sequence": seq,
                                "trade_index": int(explicit_idx) if explicit_idx is not None else trade_idx,
                                "available_at_ms": avail_ms,
                                "received_at_ms": received_ms,
                                "source_time_ms": stamp,
                                "trade_id": tid,
                                "aggressor_side": side,
                                "price": format_dec(px_dec),
                                "size": format_dec(sz_dec),
                                "price_f64": float(px_dec),
                                "size_f64": float(sz_dec),
                                "notional_f64": float(px_dec * sz_dec),
                                "is_zero_price_transfer": False,
                                "fee_fields_version": None,
                                "maker_fee_raw": None,
                                "taker_fee_raw": None,
                                "transaction_time_us": raw_us,
                                "block_height": None,
                            },
                        )

                elif raw_source == "hyperliquid_trades":
                    mkt = market or ""
                    venue, domain = classify_venue_domain(raw_source, mkt)
                    online_since = trade_online_since.get((raw_source, mkt))
                    if online_since is None:
                        raise ValueError(f"Hyperliquid trade batch received before subscription ack on {mkt}")
                    seen = trade_seen.setdefault((raw_source, mkt), {})
                    for trade_idx, trd in enumerate(payload.get("data", [])):
                        if trd.get("coin") != mkt:
                            continue
                        tid = str(trd["tid"])
                        stamp = int(trd["time"])
                        side = {"B": "buy", "A": "sell"}[trd["side"]]
                        px_dec = parse_positive_dec(trd["px"])
                        sz_dec = parse_positive_dec(trd["sz"])
                        dedup_key = (stamp, tid)
                        dedup_val = (stamp, format_dec(px_dec), format_dec(sz_dec), side)
                        if dedup_key in seen:
                            if seen[dedup_key] != dedup_val:
                                raise ValueError("conflicting duplicate Hyperliquid trade")
                            continue
                        seen[dedup_key] = dedup_val
                        if stamp < online_since:
                            continue
                        emit(
                            "public_trades",
                            {
                                "campaign_id": campaign_id,
                                "collector_region": collector_region,
                                "utc_date": utc_date_str(avail_ms),
                                "venue": venue,
                                "domain": domain,
                                "raw_source": raw_source,
                                "market": mkt,
                                "sequence": seq,
                                "trade_index": trade_idx,
                                "available_at_ms": avail_ms,
                                "received_at_ms": received_ms,
                                "source_time_ms": stamp,
                                "trade_id": tid,
                                "aggressor_side": side,
                                "price": format_dec(px_dec),
                                "size": format_dec(sz_dec),
                                "price_f64": float(px_dec),
                                "size_f64": float(sz_dec),
                                "notional_f64": float(px_dec * sz_dec),
                                "is_zero_price_transfer": False,
                                "fee_fields_version": None,
                                "maker_fee_raw": None,
                                "taker_fee_raw": None,
                                "transaction_time_us": None,
                                "block_height": None,
                            },
                        )

                elif raw_source == "extended_trades":
                    mkt = market or ""
                    venue, domain = classify_venue_domain(raw_source, mkt)
                    is_sub = int(payload["seq"]) == 1
                    if is_sub:
                        trade_online_since[(raw_source, mkt)] = received_ms
                    online_since = trade_online_since.get((raw_source, mkt))
                    if online_since is None:
                        raise ValueError(f"Extended trade received before subscription snapshot on {mkt}")
                    seen = trade_seen.setdefault((raw_source, mkt), {})
                    for trade_idx, trd in enumerate(payload.get("data", [])):
                        if trd.get("m") != mkt or trd.get("tT") != "TRADE":
                            continue
                        tid = str(trd["i"])
                        stamp = int(trd["T"])
                        side = str(trd["S"]).lower()
                        px_dec = parse_positive_dec(trd["p"])
                        sz_dec = parse_positive_dec(trd["q"])
                        dedup_val = (stamp, format_dec(px_dec), format_dec(sz_dec), side)
                        if tid in seen:
                            if seen[tid] != dedup_val:
                                raise ValueError("conflicting duplicate Extended trade")
                            continue
                        seen[tid] = dedup_val
                        if is_sub:
                            continue
                        emit(
                            "public_trades",
                            {
                                "campaign_id": campaign_id,
                                "collector_region": collector_region,
                                "utc_date": utc_date_str(avail_ms),
                                "venue": venue,
                                "domain": domain,
                                "raw_source": raw_source,
                                "market": mkt,
                                "sequence": seq,
                                "trade_index": trade_idx,
                                "available_at_ms": avail_ms,
                                "received_at_ms": received_ms,
                                "source_time_ms": stamp,
                                "trade_id": tid,
                                "aggressor_side": side,
                                "price": format_dec(px_dec),
                                "size": format_dec(sz_dec),
                                "price_f64": float(px_dec),
                                "size_f64": float(sz_dec),
                                "notional_f64": float(px_dec * sz_dec),
                                "is_zero_price_transfer": False,
                                "fee_fields_version": None,
                                "maker_fee_raw": None,
                                "taker_fee_raw": None,
                                "transaction_time_us": None,
                                "block_height": None,
                            },
                        )

                else:
                    chan = str(payload.get("channel", "")).replace("/", ":")
                    if not chan.startswith("trade:"):
                        continue
                    mkt = chan.split(":", 1)[1]
                    venue, domain = classify_venue_domain(raw_source, mkt)
                    is_sub = payload.get("type") == "subscribed/trade"
                    if is_sub:
                        trade_online_since[(raw_source, mkt)] = received_ms
                    online_since = trade_online_since.get((raw_source, mkt))
                    if online_since is None:
                        raise ValueError(f"Lighter trade received before subscribed/trade on {mkt}")
                    seen = trade_seen.setdefault((raw_source, mkt), {})
                    fee_ver = payload.get("fee_fields_version")
                    for trade_idx, trd in enumerate(payload.get("trades") or []):
                        if str(trd.get("market_id")) != mkt or type(trd.get("is_maker_ask")) is not bool:
                            continue
                        tid = str(trd["trade_id"])
                        stamp = int(trd["timestamp"])
                        side = "buy" if trd["is_maker_ask"] else "sell"
                        px_dec = parse_positive_dec(trd["price"], allow_zero=True)
                        allow_zero_size = (
                            zero_size_trade_scope is not None
                            and raw_source == zero_size_trade_scope.source
                            and mkt == zero_size_trade_scope.market
                            and payload.get("type") == "update/trade"
                            and px_dec > 0
                        )
                        sz_dec = parse_positive_dec(trd["size"], allow_zero=allow_zero_size)
                        if sz_dec == 0:
                            zero_size_observations += 1
                        dedup_val = (stamp, format_dec(px_dec), format_dec(sz_dec), side)
                        if tid in seen:
                            if seen[tid] != dedup_val:
                                raise ValueError("conflicting duplicate Lighter trade")
                            continue
                        seen[tid] = dedup_val
                        # Keep identities in the duplicate check even for omitted observations.
                        if is_sub or sz_dec == 0:
                            continue
                        explicit_idx = trd.get("trade_index")
                        emit(
                            "public_trades",
                            {
                                "campaign_id": campaign_id,
                                "collector_region": collector_region,
                                "utc_date": utc_date_str(avail_ms),
                                "venue": venue,
                                "domain": domain,
                                "raw_source": raw_source,
                                "market": mkt,
                                "sequence": seq,
                                "trade_index": int(explicit_idx) if explicit_idx is not None else trade_idx,
                                "available_at_ms": avail_ms,
                                "received_at_ms": received_ms,
                                "source_time_ms": stamp,
                                "trade_id": tid,
                                "aggressor_side": side,
                                "price": format_dec(px_dec),
                                "size": format_dec(sz_dec),
                                "price_f64": float(px_dec),
                                "size_f64": float(sz_dec),
                                "notional_f64": float(px_dec * sz_dec),
                                "is_zero_price_transfer": px_dec == 0,
                                "fee_fields_version": int(fee_ver) if fee_ver is not None else None,
                                "maker_fee_raw": int(trd["maker_fee"]) if trd.get("maker_fee") is not None else None,
                                "taker_fee_raw": int(trd["taker_fee"]) if trd.get("taker_fee") is not None else None,
                                "transaction_time_us": (
                                    int(trd["transaction_time"]) if trd.get("transaction_time") is not None else None
                                ),
                                "block_height": (
                                    int(trd["block_height"]) if trd.get("block_height") is not None else None
                                ),
                            },
                        )

        sync_on_close = True

    if not ended:
        raise ValueError("capture stream lacked terminal collector/end footer")

    if withheld_book and omitted_books["invalid_nonces"] != withheld_book.invalid_nonces:
        raise ValueError("nonpositive book nonce count differs from the audited scope")

    if zero_size_trade_scope is not None and zero_size_observations != zero_size_trade_scope.observations:
        raise ValueError("zero-size observation count differs from the audited scope")

    tables_meta = {}
    for name in TABLES:
        gz_path = output_dir / f"{name}.ndjson.gz"
        gz_sha, gz_bytes = digest_unchanged(gz_path)
        tables_meta[name] = {
            "file": gz_path.name,
            "rows": table_counts[name],
            "compressed_sha256": gz_sha,
            "compressed_bytes": gz_bytes,
            "uncompressed_sha256": table_hashes[name].hexdigest(),
        }

    summary = {
        "schema_version": 1,
        "artifact_kind": "silver_normalized_staging",
        "campaign_id": campaign_id,
        "collector_region": collector_region,
        "precise_times": precise_times,
        "causal_ordering_key": ["venue", "domain", "market", "available_at_ms", "sequence"],
        "tables": tables_meta,
    }
    if split_role is not None:
        summary["split_role"] = split_role
    if bronze_capture_sha256 is not None:
        summary["bronze_capture_sha256"] = bronze_capture_sha256
    if zero_size_trade_scope is not None:
        summary["artifact_kind"] = "silver_partial_market_projection"
        summary["quarantined_zero_quantity"] = asdict(zero_size_trade_scope)
    if withheld_book:
        summary["artifact_kind"] = "silver_partial_market_projection"
        summary["withheld_lighter_book"] = {**asdict(withheld_book), **omitted_books}
    if withheld_messages:
        summary["artifact_kind"] = "silver_partial_market_projection"
        summary["withheld_arcus_trade_messages"] = withheld_messages
    write_immutable_json(output_dir / "silver_manifest.json", summary)
    return summary


def generate_duckdb_sql(staging_dir: Path, parquet_root: Path) -> str:
    """Generate causal-sorted, Hive-partitioned Zstd Parquet compilation & view SQL."""
    s_dir = staging_dir.resolve()
    p_root = parquet_root.resolve()
    def esc(p: Path) -> str:
        return str(p).replace("'", "''")

    bbo_src = esc(s_dir / "bbo_quotes.ndjson.gz")
    trd_src = esc(s_dir / "public_trades.ndjson.gz")
    ctx_src = esc(s_dir / "funding_and_ctx.ndjson.gz")
    lfc_src = esc(s_dir / "feed_lifecycle.ndjson.gz")

    bbo_dst = esc(p_root / "bbo_quotes")
    trd_dst = esc(p_root / "public_trades")
    ctx_dst = esc(p_root / "funding_and_ctx")
    lfc_dst = esc(p_root / "feed_lifecycle")

    return f"""-- AlephTX Quantitative Market Data Lakehouse (DuckDB + Zstd Parquet)
-- Strictly ordered by receipt-causal availability: (venue, domain, market, available_at_ms, sequence)

COPY (
    SELECT
        CAST(campaign_id AS VARCHAR) AS campaign_id,
        CAST(collector_region AS VARCHAR) AS collector_region,
        CAST(utc_date AS VARCHAR) AS utc_date,
        CAST(venue AS VARCHAR) AS venue,
        CAST(domain AS VARCHAR) AS domain,
        CAST(raw_source AS VARCHAR) AS raw_source,
        CAST(market AS VARCHAR) AS market,
        CAST(transport AS VARCHAR) AS transport,
        CAST(sequence AS BIGINT) AS sequence,
        CAST(available_at_ms AS BIGINT) AS available_at_ms,
        CAST(received_at_ms AS BIGINT) AS received_at_ms,
        CAST(available_wall_ns AS BIGINT) AS available_wall_ns,
        CAST(receipt_wall_ns AS BIGINT) AS receipt_wall_ns,
        CAST(source_time_ms AS BIGINT) AS source_time_ms,
        CAST(raw_source_time AS BIGINT) AS raw_source_time,
        CAST(venue_seq AS UBIGINT) AS venue_seq,
        CAST(bid_px AS DECIMAL(38, 12)) AS bid_px,
        CAST(bid_sz AS DECIMAL(38, 12)) AS bid_sz,
        CAST(ask_px AS DECIMAL(38, 12)) AS ask_px,
        CAST(ask_sz AS DECIMAL(38, 12)) AS ask_sz,
        CAST(bid_px_f64 AS DOUBLE) AS bid_px_f64,
        CAST(ask_px_f64 AS DOUBLE) AS ask_px_f64,
        CAST(mid_px_f64 AS DOUBLE) AS mid_px_f64,
        CAST(spread_bps_f64 AS DOUBLE) AS spread_bps_f64,
        CAST(tradable AS BOOLEAN) AS tradable,
        CAST(depth_levels_bid AS INTEGER) AS depth_levels_bid,
        CAST(depth_levels_ask AS INTEGER) AS depth_levels_ask
    FROM read_json('{bbo_src}', format='newline_delimited', columns={{
        campaign_id: 'VARCHAR', collector_region: 'VARCHAR', utc_date: 'VARCHAR',
        venue: 'VARCHAR', domain: 'VARCHAR', raw_source: 'VARCHAR', market: 'VARCHAR',
        transport: 'VARCHAR', sequence: 'BIGINT', available_at_ms: 'BIGINT',
        received_at_ms: 'BIGINT', available_wall_ns: 'BIGINT', receipt_wall_ns: 'BIGINT',
        source_time_ms: 'BIGINT', raw_source_time: 'BIGINT', venue_seq: 'UBIGINT',
        bid_px: 'VARCHAR', bid_sz: 'VARCHAR', ask_px: 'VARCHAR', ask_sz: 'VARCHAR',
        bid_px_f64: 'DOUBLE', ask_px_f64: 'DOUBLE', mid_px_f64: 'DOUBLE',
        spread_bps_f64: 'DOUBLE', tradable: 'BOOLEAN',
        depth_levels_bid: 'INTEGER', depth_levels_ask: 'INTEGER'
    }})
    ORDER BY venue, domain, market, available_at_ms, sequence
) TO '{bbo_dst}' (
    FORMAT PARQUET,
    PARTITION_BY (collector_region, venue, utc_date, campaign_id),
    OVERWRITE_OR_IGNORE true,
    COMPRESSION ZSTD,
    ROW_GROUP_SIZE 250000
);

COPY (
    SELECT
        CAST(campaign_id AS VARCHAR) AS campaign_id,
        CAST(collector_region AS VARCHAR) AS collector_region,
        CAST(utc_date AS VARCHAR) AS utc_date,
        CAST(venue AS VARCHAR) AS venue,
        CAST(domain AS VARCHAR) AS domain,
        CAST(raw_source AS VARCHAR) AS raw_source,
        CAST(market AS VARCHAR) AS market,
        CAST(sequence AS BIGINT) AS sequence,
        CAST(trade_index AS BIGINT) AS trade_index,
        CAST(available_at_ms AS BIGINT) AS available_at_ms,
        CAST(received_at_ms AS BIGINT) AS received_at_ms,
        CAST(source_time_ms AS BIGINT) AS source_time_ms,
        CAST(trade_id AS VARCHAR) AS trade_id,
        CAST(aggressor_side AS VARCHAR) AS aggressor_side,
        CAST(price AS DECIMAL(38, 12)) AS price,
        CAST(size AS DECIMAL(38, 12)) AS size,
        CAST(price_f64 AS DOUBLE) AS price_f64,
        CAST(size_f64 AS DOUBLE) AS size_f64,
        CAST(notional_f64 AS DOUBLE) AS notional_f64,
        CAST(is_zero_price_transfer AS BOOLEAN) AS is_zero_price_transfer,
        CAST(fee_fields_version AS INTEGER) AS fee_fields_version,
        CAST(maker_fee_raw AS BIGINT) AS maker_fee_raw,
        CAST(taker_fee_raw AS BIGINT) AS taker_fee_raw,
        CAST(transaction_time_us AS BIGINT) AS transaction_time_us,
        CAST(block_height AS BIGINT) AS block_height
    FROM read_json('{trd_src}', format='newline_delimited', columns={{
        campaign_id: 'VARCHAR', collector_region: 'VARCHAR', utc_date: 'VARCHAR',
        venue: 'VARCHAR', domain: 'VARCHAR', raw_source: 'VARCHAR', market: 'VARCHAR',
        sequence: 'BIGINT', trade_index: 'BIGINT', available_at_ms: 'BIGINT', received_at_ms: 'BIGINT',
        source_time_ms: 'BIGINT', trade_id: 'VARCHAR', aggressor_side: 'VARCHAR',
        price: 'VARCHAR', size: 'VARCHAR', price_f64: 'DOUBLE', size_f64: 'DOUBLE',
        notional_f64: 'DOUBLE', is_zero_price_transfer: 'BOOLEAN',
        fee_fields_version: 'INTEGER', maker_fee_raw: 'BIGINT', taker_fee_raw: 'BIGINT',
        transaction_time_us: 'BIGINT', block_height: 'BIGINT'
    }})
    ORDER BY venue, domain, market, available_at_ms, sequence, trade_index
) TO '{trd_dst}' (
    FORMAT PARQUET,
    PARTITION_BY (collector_region, venue, utc_date, campaign_id),
    OVERWRITE_OR_IGNORE true,
    COMPRESSION ZSTD,
    ROW_GROUP_SIZE 250000
);

COPY (
    SELECT
        CAST(campaign_id AS VARCHAR) AS campaign_id,
        CAST(collector_region AS VARCHAR) AS collector_region,
        CAST(utc_date AS VARCHAR) AS utc_date,
        CAST(venue AS VARCHAR) AS venue,
        CAST(domain AS VARCHAR) AS domain,
        CAST(raw_source AS VARCHAR) AS raw_source,
        CAST(market AS VARCHAR) AS market,
        CAST(ctx_kind AS VARCHAR) AS ctx_kind,
        CAST(sequence AS BIGINT) AS sequence,
        CAST(available_at_ms AS BIGINT) AS available_at_ms,
        CAST(received_at_ms AS BIGINT) AS received_at_ms,
        CAST(source_time_ms AS BIGINT) AS source_time_ms,
        CAST(funding_slot_ms AS BIGINT) AS funding_slot_ms,
        CAST(oracle_px AS DECIMAL(38, 12)) AS oracle_px,
        CAST(mark_px AS DECIMAL(38, 12)) AS mark_px,
        CAST(funding_rate_raw AS DECIMAL(38, 12)) AS funding_rate_raw,
        CAST(funding_rate_bps AS DECIMAL(38, 12)) AS funding_rate_bps,
        CAST(oracle_px_f64 AS DOUBLE) AS oracle_px_f64,
        CAST(mark_px_f64 AS DOUBLE) AS mark_px_f64,
        CAST(funding_rate_bps_f64 AS DOUBLE) AS funding_rate_bps_f64
    FROM read_json('{ctx_src}', format='newline_delimited', columns={{
        campaign_id: 'VARCHAR', collector_region: 'VARCHAR', utc_date: 'VARCHAR',
        venue: 'VARCHAR', domain: 'VARCHAR', raw_source: 'VARCHAR', market: 'VARCHAR',
        ctx_kind: 'VARCHAR', sequence: 'BIGINT', available_at_ms: 'BIGINT',
        received_at_ms: 'BIGINT', source_time_ms: 'BIGINT', funding_slot_ms: 'BIGINT',
        oracle_px: 'VARCHAR', mark_px: 'VARCHAR', funding_rate_raw: 'VARCHAR',
        funding_rate_bps: 'VARCHAR', oracle_px_f64: 'DOUBLE', mark_px_f64: 'DOUBLE',
        funding_rate_bps_f64: 'DOUBLE'
    }})
    ORDER BY venue, domain, market, available_at_ms, sequence
) TO '{ctx_dst}' (
    FORMAT PARQUET,
    PARTITION_BY (collector_region, venue, utc_date, campaign_id),
    OVERWRITE_OR_IGNORE true,
    COMPRESSION ZSTD,
    ROW_GROUP_SIZE 250000
);

COPY (
    SELECT
        CAST(campaign_id AS VARCHAR) AS campaign_id,
        CAST(collector_region AS VARCHAR) AS collector_region,
        CAST(utc_date AS VARCHAR) AS utc_date,
        CAST(venue AS VARCHAR) AS venue,
        CAST(domain AS VARCHAR) AS domain,
        CAST(raw_source AS VARCHAR) AS raw_source,
        CAST(market AS VARCHAR) AS market,
        CAST(sequence AS BIGINT) AS sequence,
        CAST(available_at_ms AS BIGINT) AS available_at_ms,
        CAST(received_at_ms AS BIGINT) AS received_at_ms,
        CAST(request_sent_at_ms AS BIGINT) AS request_sent_at_ms,
        CAST(connection_epoch AS BIGINT) AS connection_epoch,
        CAST(event AS VARCHAR) AS event,
        CAST(detail AS VARCHAR) AS detail
    FROM read_json('{lfc_src}', format='newline_delimited', columns={{
        campaign_id: 'VARCHAR', collector_region: 'VARCHAR', utc_date: 'VARCHAR',
        venue: 'VARCHAR', domain: 'VARCHAR', raw_source: 'VARCHAR', market: 'VARCHAR',
        sequence: 'BIGINT', available_at_ms: 'BIGINT', received_at_ms: 'BIGINT',
        request_sent_at_ms: 'BIGINT', connection_epoch: 'BIGINT',
        event: 'VARCHAR', detail: 'VARCHAR'
    }})
    ORDER BY venue, domain, market, available_at_ms, sequence
) TO '{lfc_dst}' (
    FORMAT PARQUET,
    PARTITION_BY (collector_region, venue, utc_date, campaign_id),
    OVERWRITE_OR_IGNORE true,
    COMPRESSION ZSTD,
    ROW_GROUP_SIZE 250000
);

CREATE OR REPLACE VIEW v_bbo_quotes AS
SELECT * FROM read_parquet('{bbo_dst}/**/*.parquet', hive_partitioning=true);

CREATE OR REPLACE VIEW v_public_trades AS
SELECT * FROM read_parquet('{trd_dst}/**/*.parquet', hive_partitioning=true);

CREATE OR REPLACE VIEW v_funding_and_ctx AS
SELECT * FROM read_parquet('{ctx_dst}/**/*.parquet', hive_partitioning=true);

CREATE OR REPLACE VIEW v_feed_lifecycle AS
SELECT * FROM read_parquet('{lfc_dst}/**/*.parquet', hive_partitioning=true);

CREATE OR REPLACE VIEW v_stream_health AS
SELECT
    campaign_id,
    collector_region,
    venue,
    domain,
    market,
    COUNT(*) FILTER (WHERE event = 'disconnect') AS disconnects,
    COUNT(*) FILTER (WHERE event = 'sequence_gap') AS sequence_gaps,
    MIN(available_at_ms) AS first_lifecycle_ms,
    MAX(available_at_ms) AS last_lifecycle_ms,
    COUNT(*) FILTER (WHERE raw_source = 'arcus_trades' AND event = 'subscribed') AS arcus_trade_subscriptions
FROM v_feed_lifecycle
WHERE event <> 'clock_probe'
GROUP BY campaign_id, collector_region, venue, domain, market;
"""


_DUCKDB_MEM_LIMIT_RE = re.compile(r"^[1-9][0-9]*(?:[KMGT]i?B)$")
_SEALED_CAMPAIGN_RE = re.compile(r"(?i)(?:^|[-_])w0*4[1-3](?:$|[-_])")


def _collect_campaign_parquet_entries(parquet_root: Path, campaign_ids: list[str]) -> list[dict]:
    wanted = {f"campaign_id={cid}" for cid in campaign_ids}
    entries: list[dict] = []
    for table in TABLES:
        table_dir = parquet_root / table
        if not table_dir.is_dir():
            continue
        for pq_path in sorted(table_dir.rglob("*.parquet")):
            rel = pq_path.relative_to(parquet_root)
            if not any(part in wanted for part in rel.parts):
                continue
            sha, size = digest_unchanged(pq_path)
            entries.append({
                "path": rel.as_posix(),
                "table": table,
                "bytes": size,
                "sha256": sha,
            })
    entries.sort(key=lambda item: item["path"])
    return entries


def _dataset_digest(entries: list[dict]) -> str:
    h = sha256()
    for item in entries:
        h.update(f"{item['path']}\0{item['bytes']}\0{item['sha256']}\n".encode("utf-8"))
    return h.hexdigest()


def create_catalog_snapshot(
    parquet_root: Path,
    snapshot_id: str,
    *,
    campaign_ids: list[str],
    split_role: str,
    out_dir: Path | None = None,
) -> dict:
    """Write an immutable `00_catalog/snapshots/<snapshot_id>.json` cryptographic dataset lock."""
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{1,120}", snapshot_id) or PRIVATE_NAME.search(snapshot_id):
        raise ValueError(f"invalid snapshot_id: {snapshot_id!r}")
    if split_role not in VALID_ROLES:
        raise ValueError(f"invalid split_role: {split_role!r}; expected {VALID_ROLES}")
    cids = sorted(set(campaign_ids))
    if not cids:
        raise ValueError("catalog snapshot requires at least one campaign_id")
    if split_role != "sealed_holdout":
        for cid in cids:
            if _SEALED_CAMPAIGN_RE.search(cid):
                raise ValueError(f"refusing sealed holdout campaign {cid!r} in {split_role!r} snapshot")
    resolved_root = reject_unsafe_path(parquet_root, must_be_directory=True)
    entries = _collect_campaign_parquet_entries(resolved_root, cids)
    if not entries:
        raise ValueError(f"no Parquet shards found for campaigns {cids} under {resolved_root}")
    snap_dir = (out_dir or (resolved_root / "00_catalog" / "snapshots"))
    snap_dir.mkdir(parents=True, exist_ok=True)
    snap_path = snap_dir / f"{snapshot_id}.json"
    payload = {
        "schema_version": 1,
        "artifact_kind": "lakehouse_catalog_snapshot",
        "snapshot_id": snapshot_id,
        "split_role": split_role,
        "campaign_ids": cids,
        "file_count": len(entries),
        "total_bytes": sum(item["bytes"] for item in entries),
        "dataset_sha256": _dataset_digest(entries),
        "files": entries,
    }
    write_immutable_json(snap_path, payload)
    return {**payload, "snapshot_path": str(snap_path)}


def verify_catalog_snapshot(snapshot_path: Path, parquet_root: Path) -> dict:
    """Verify every Parquet shard against an immutable catalog snapshot manifest (fail-closed)."""
    resolved_snap = reject_unsafe_path(snapshot_path)
    resolved_root = reject_unsafe_path(parquet_root, must_be_directory=True)
    snap = json.loads(resolved_snap.read_text(encoding="utf-8"))
    if not isinstance(snap, dict) or snap.get("artifact_kind") != "lakehouse_catalog_snapshot":
        raise ValueError("unknown catalog snapshot artifact kind")
    files = snap.get("files")
    if not isinstance(files, list) or not files:
        raise ValueError("catalog snapshot contains no files")
    recomputed: list[dict] = []
    for entry in files:
        rel = entry.get("path")
        if not isinstance(rel, str) or ".." in Path(rel).parts or Path(rel).is_absolute():
            raise ValueError(f"unsafe relative path in snapshot: {rel!r}")
        target = resolved_root / rel
        if not target.is_file():
            raise FileNotFoundError(f"snapshot Parquet shard missing: {rel}")
        sha, size = digest_unchanged(target)
        if sha != entry.get("sha256") or size != entry.get("bytes"):
            raise ValueError(f"snapshot shard integrity mismatch for {rel}")
        recomputed.append({"path": rel, "table": entry.get("table"), "bytes": size, "sha256": sha})
    if _dataset_digest(recomputed) != snap.get("dataset_sha256"):
        raise ValueError("catalog snapshot dataset_sha256 mismatch")
    return {
        "verified": True,
        "snapshot_id": snap["snapshot_id"],
        "split_role": snap["split_role"],
        "file_count": len(recomputed),
        "dataset_sha256": snap["dataset_sha256"],
    }


def build_duckdb_lakehouse(
    staging_dir: Path,
    parquet_root: Path,
    db_path: Path,
    *,
    sql_out: Path | None = None,
    require_duckdb: bool = False,
    allow_partial_projection: bool = False,
    memory_limit: str = "4GB",
    threads: int = 2,
) -> dict:
    """Compile normalized Silver staging tables into Zstd Parquet + DuckDB catalog atomically."""
    if not _DUCKDB_MEM_LIMIT_RE.fullmatch(memory_limit):
        raise ValueError(f"invalid DuckDB memory_limit: {memory_limit!r}")
    if type(threads) is not int or threads < 1 or threads > 64:
        raise ValueError(f"invalid DuckDB threads: {threads!r}")
    resolved_staging = reject_unsafe_path(staging_dir, must_be_directory=True)
    manifest = json.loads((resolved_staging / "silver_manifest.json").read_text(encoding="utf-8"))
    if not isinstance(manifest, dict) or manifest.get("artifact_kind") not in (
        "silver_normalized_staging", "silver_partial_market_projection"
    ):
        raise ValueError("unknown Silver staging artifact kind")
    partial = manifest.get("artifact_kind") == "silver_partial_market_projection"
    if partial and not allow_partial_projection:
        raise ValueError(
            "partial Silver requires --allow-partial-projection and separate Parquet and DuckDB destinations"
        )
    zero_scope = manifest.get("quarantined_zero_quantity")
    if "quarantined_zero_quantity" in manifest:
        if not partial or not isinstance(zero_scope, dict) or set(zero_scope) != {"source", "market", "observations"}:
            raise ValueError("invalid partial Silver zero-size trade scope")
        ZeroSizeTradeScope(**zero_scope)
    omitted_book = manifest.get("withheld_lighter_book")
    if "withheld_lighter_book" in manifest:
        if (not partial or not isinstance(omitted_book, dict)
                or set(omitted_book) != {"source", "market", "invalid_nonces", "snapshots", "updates"}):
            raise ValueError("invalid partial Silver book scope")
        WithheldBookScope(omitted_book["source"], omitted_book["market"], omitted_book["invalid_nonces"])
        counts = (omitted_book["updates"], omitted_book["snapshots"])
        if any(type(n) is not int or n < 0 for n in counts) or sum(counts) < omitted_book["invalid_nonces"]:
            raise ValueError("invalid partial Silver book counts")
    if partial and not (manifest.get("withheld_arcus_trade_messages") or zero_scope or omitted_book):
        raise ValueError("partial Silver manifest must identify its omissions")
    tables = manifest.get("tables")
    if not isinstance(tables, dict) or set(tables) != set(TABLES):
        raise ValueError("Silver staging manifest must list all four normalized tables")
    for name in TABLES:
        info = tables[name]
        filename = f"{name}.ndjson.gz"
        if not isinstance(info, dict) or info.get("file") != filename:
            raise ValueError(f"Silver staging table {name} must identify {filename}")
        if type(info.get("rows")) is not int or info["rows"] < 0:
            raise ValueError(f"invalid row count for Silver staging table {name}")
        sha, size = digest_unchanged(resolved_staging / filename)
        if sha != info.get("compressed_sha256") or size != info.get("compressed_bytes"):
            raise ValueError(f"Silver staging table {name} failed hash check")

    parquet_root.mkdir(parents=True, exist_ok=True)
    db_path.parent.mkdir(parents=True, exist_ok=True)

    # Filter COPY blocks to non-empty tables so DuckDB never fails on 0-row files.
    full_sql = generate_duckdb_sql(resolved_staging, parquet_root)
    blocks = [blk.strip() for blk in full_sql.split(";\n") if blk.strip()]
    executable_blocks = [
        f"SET memory_limit = '{memory_limit}';",
        f"SET threads = {threads};",
    ]
    for blk in blocks:
        skip = False
        for name, info in tables.items():
            if info["rows"] == 0 and (
                f"{name}.ndjson.gz" in blk
                or f"v_{name}" in blk
                or (name == "feed_lifecycle" and "v_stream_health" in blk)
            ):
                skip = True
                break
        if not skip:
            executable_blocks.append(blk + ";")
    exec_sql = "\n\n".join(executable_blocks) + "\n"

    target_sql = sql_out or (parquet_root / f"build_{manifest['campaign_id']}.sql")
    if not target_sql.exists():
        target_sql.write_text(full_sql, encoding="utf-8")

    engine_used = None
    tmp_db = db_path.with_name(f".{db_path.name}.tmp.{os.getpid()}.{secrets.token_hex(4)}")
    cid = manifest["campaign_id"]
    cid_sql = cid.replace("'", "''")
    try:
        try:
            import duckdb  # type: ignore

            if db_path.exists():
                shutil.copy2(db_path, tmp_db)
            conn = duckdb.connect(str(tmp_db))
            try:
                conn.execute(exec_sql)
                for name, info in tables.items():
                    if info["rows"] > 0:
                        row = conn.execute(
                            f"SELECT count(*) FROM v_{name} WHERE campaign_id = '{cid_sql}'"
                        ).fetchone()
                        got_rows = int(row[0]) if row else -1
                        if got_rows != info["rows"]:
                            raise ValueError(
                                f"post-write row count mismatch for v_{name}: expected {info['rows']}, got {got_rows}"
                            )
            finally:
                conn.close()
            os.replace(tmp_db, db_path)
            _fsync_dir(db_path.parent)
            engine_used = "python_duckdb"
        except ImportError as exc:
            duckdb_bin = shutil.which("duckdb")
            if duckdb_bin:
                if db_path.exists():
                    shutil.copy2(db_path, tmp_db)
                subprocess.run([duckdb_bin, str(tmp_db)], input=exec_sql.encode("utf-8"), check=True)
                os.replace(tmp_db, db_path)
                _fsync_dir(db_path.parent)
                engine_used = "cli_duckdb"
            elif require_duckdb:
                raise RuntimeError(
                    "DuckDB is not installed (install `pip install duckdb` or `duckdb` CLI on WSL)"
                ) from exc
    finally:
        for leftover in (tmp_db, Path(f"{tmp_db}.wal")):
            try:
                if os.path.lexists(leftover):
                    leftover.unlink()
            except OSError:
                pass

    parquet_manifest_path: str | None = None
    if engine_used is not None:
        entries = _collect_campaign_parquet_entries(parquet_root, [cid])
        if entries:
            pm_path = parquet_root / f"parquet_manifest_{cid}.json"
            pm_payload = {
                "schema_version": 1,
                "artifact_kind": "silver_parquet_manifest",
                "campaign_id": cid,
                "file_count": len(entries),
                "total_bytes": sum(item["bytes"] for item in entries),
                "dataset_sha256": _dataset_digest(entries),
                "files": entries,
            }
            if "split_role" in manifest:
                pm_payload["split_role"] = manifest["split_role"]
            if "bronze_capture_sha256" in manifest:
                pm_payload["bronze_capture_sha256"] = manifest["bronze_capture_sha256"]
            tmp_pm = pm_path.with_name(f".{pm_path.name}.tmp.{os.getpid()}.{secrets.token_hex(4)}")
            tmp_pm.write_text(json.dumps(pm_payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
            os.replace(tmp_pm, pm_path)
            parquet_manifest_path = str(pm_path)

    result = {
        "campaign_id": cid,
        "sql_path": str(target_sql),
        "parquet_root": str(parquet_root),
        "db_path": str(db_path),
        "executed": engine_used is not None,
        "engine": engine_used,
        "memory_limit": memory_limit,
        "threads": threads,
        "parquet_manifest_path": parquet_manifest_path,
    }
    if partial:
        result["artifact_kind"] = manifest["artifact_kind"]
        for key in ("withheld_arcus_trade_messages", "quarantined_zero_quantity", "withheld_lighter_book"):
            if key in manifest:
                result[key] = manifest[key]
    return result


def deterministic_bbo_bucket_sql(
    src_expr: str,
    *,
    bucket_ms: int = 250,
    where_clause: str = "tradable = true AND bid_px_f64 > 0 AND ask_px_f64 > bid_px_f64",
    per_market: bool = True,
) -> str:
    """Build tear-free first-in-bucket BBO SQL ordered deterministically by (available_at_ms, sequence)."""
    part = (
        f"market, (available_at_ms // {int(bucket_ms)})"
        if per_market
        else f"(available_at_ms // {int(bucket_ms)})"
    )
    cols = "market, available_at_ms AS ts_ms" if per_market else "available_at_ms AS ts_ms"
    order = "market ASC, ts_ms ASC" if per_market else "ts_ms ASC"
    return f"""
        SELECT {cols},
               bid_px_f64 AS bid_px,
               CAST(bid_sz AS DOUBLE) AS bid_sz,
               ask_px_f64 AS ask_px,
               CAST(ask_sz AS DOUBLE) AS ask_sz
        FROM {src_expr}
        WHERE {where_clause}
        QUALIFY ROW_NUMBER() OVER (
            PARTITION BY {part}
            ORDER BY available_at_ms ASC, sequence ASC
        ) = 1
        ORDER BY {order}
    """


def audit_same_ms_bbo_collisions(bbo_ndjson_gz: Path, *, bucket_ms: int = 250) -> dict:
    """Count buckets where multiple tradable rows share the minimum available_at_ms (W29 tear vector)."""
    resolved = reject_unsafe_path(bbo_ndjson_gz)
    if bucket_ms <= 0:
        raise ValueError("bucket_ms must be positive")
    first_by_bucket: dict[tuple[str, str, str, int], tuple[int, int, str, str, str, str]] = {}
    same_ms_ties: dict[tuple[str, str, str, int], int] = {}
    divergent_ties: set[tuple[str, str, str, int]] = set()
    rows_scanned = 0
    with gzip.open(resolved, "rt", encoding="utf-8") as handle:
        for line in handle:
            if not line.strip():
                continue
            row = json.loads(line)
            if not row.get("tradable"):
                continue
            rows_scanned += 1
            avail_ms = int(row["available_at_ms"])
            seq = int(row["sequence"])
            key = (str(row["venue"]), str(row["domain"]), str(row["market"]), avail_ms // bucket_ms)
            quote_sig = (str(row.get("bid_px")), str(row.get("bid_sz")), str(row.get("ask_px")), str(row.get("ask_sz")))
            prev = first_by_bucket.get(key)
            if prev is None:
                first_by_bucket[key] = (avail_ms, seq, *quote_sig)
                continue
            prev_ms, prev_seq, *prev_sig = prev
            if avail_ms < prev_ms:
                first_by_bucket[key] = (avail_ms, seq, *quote_sig)
                same_ms_ties.pop(key, None)
                divergent_ties.discard(key)
            elif avail_ms == prev_ms:
                same_ms_ties[key] = same_ms_ties.get(key, 1) + 1
                if tuple(prev_sig) != quote_sig:
                    divergent_ties.add(key)
                if seq < prev_seq:
                    first_by_bucket[key] = (avail_ms, seq, *quote_sig)
    return {
        "bucket_ms": bucket_ms,
        "tradable_rows_scanned": rows_scanned,
        "total_buckets": len(first_by_bucket),
        "same_ms_collision_buckets": len(same_ms_ties),
        "same_ms_divergent_quote_buckets": len(divergent_ties),
        "deterministic_order_key": ["available_at_ms", "sequence"],
    }


def repair_window_lakehouse(
    capture_input: Path,
    *,
    staging_dir: Path,
    campaign_id: str,
    collector_region: str,
    precise_times: bool = True,
    bucket_ms: int = 250,
    parquet_root: Path | None = None,
    db_path: Path | None = None,
    require_duckdb: bool = False,
) -> dict:
    """Cleanly re-normalize a window (e.g. W29) with trade_index and tear-free (available_at_ms, sequence) audit."""
    silver = normalize_capture(
        capture_input,
        staging_dir,
        campaign_id=campaign_id,
        collector_region=collector_region,
        precise_times=precise_times,
    )
    collision_audit = audit_same_ms_bbo_collisions(
        staging_dir / "bbo_quotes.ndjson.gz",
        bucket_ms=bucket_ms,
    )
    duck_receipt = None
    if parquet_root is not None and db_path is not None:
        duck_receipt = build_duckdb_lakehouse(
            staging_dir,
            parquet_root,
            db_path,
            require_duckdb=require_duckdb,
        )
    receipt = {
        "schema_version": 1,
        "artifact_kind": "silver_window_repair_receipt",
        "campaign_id": campaign_id,
        "collector_region": collector_region,
        "trade_index_persisted": True,
        "silver_manifest_tables": silver["tables"],
        "same_ms_bbo_audit": collision_audit,
        "duckdb_build": duck_receipt,
    }
    write_immutable_json(staging_dir / "repair_manifest.json", receipt)
    return receipt


def bundle_directory_tar(source_dir: Path, bundle_out: Path, *, campaign_id: str) -> dict:
    """Pack a Silver Parquet or staging directory into one deterministic .tar for Drive upload."""
    resolved_dir = reject_unsafe_path(source_dir, must_be_directory=True)
    if bundle_out.exists() or bundle_out.is_symlink():
        raise FileExistsError(f"bundle already exists: {bundle_out}")
    if not bundle_out.name.endswith(".tar"):
        raise ValueError("bundle output must end in .tar")

    entries = []
    files = sorted(p for p in resolved_dir.rglob("*") if not p.is_dir())
    for item in files:
        if item.is_symlink():
            raise ValueError(f"symlink inside bundle directory rejected: {item}")
        rel = item.relative_to(resolved_dir).as_posix()
        if PRIVATE_NAME.search(rel):
            raise ValueError(f"private-indicating member rejected: {rel}")
        file_sha, file_bytes = digest_unchanged(item)
        entries.append({"path": rel, "sha256": file_sha, "bytes": file_bytes})

    bundle_out.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=bundle_out.parent) as tmp_dir:
        tmp_tar = Path(tmp_dir) / "bundle.tar"
        with tarfile.open(tmp_tar, "w", format=tarfile.PAX_FORMAT) as archive:
            for entry in entries:
                disk_path = resolved_dir / entry["path"]
                info = tarfile.TarInfo(name=entry["path"])
                info.size = entry["bytes"]
                info.mtime = 0
                info.mode = 0o600
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                with disk_path.open("rb") as handle:
                    archive.addfile(info, handle)
        os.link(tmp_tar, bundle_out)

    tar_sha, tar_bytes = digest_unchanged(bundle_out)
    manifest = {
        "schema_version": 1,
        "artifact_kind": "silver_tar_bundle",
        "campaign_id": campaign_id,
        "bundle_filename": bundle_out.name,
        "bundle_sha256": tar_sha,
        "bundle_bytes": tar_bytes,
        "files": entries,
    }
    write_immutable_json(bundle_out.with_suffix(".manifest.json"), manifest)
    return manifest


def unpack_bundle_tar(bundle_path: Path, manifest_path: Path, target_dir: Path) -> dict:
    """Verify and safely extract a Silver .tar bundle onto local WSL NVMe storage."""
    resolved_bundle = reject_unsafe_path(bundle_path)
    resolved_manifest = reject_unsafe_path(manifest_path)
    manifest = json.loads(resolved_manifest.read_text(encoding="utf-8"))

    tar_sha, tar_bytes = digest_unchanged(resolved_bundle)
    if tar_sha != manifest.get("bundle_sha256") or tar_bytes != manifest.get("bundle_bytes"):
        raise ValueError("bundle SHA-256 or byte size mismatch")

    expected = {item["path"]: (item["sha256"], item["bytes"]) for item in manifest["files"]}
    target_dir.mkdir(parents=True, exist_ok=True)
    target_resolved = target_dir.resolve()

    extracted = 0
    with tarfile.open(resolved_bundle, "r") as archive:
        for member in archive.getmembers():
            if not member.isfile() or member.issym() or member.islnk():
                raise ValueError(f"non-regular tar member rejected: {member.name}")
            if member.name not in expected:
                raise ValueError(f"unexpected tar member: {member.name}")
            dest = (target_resolved / member.name).resolve()
            if not dest.is_relative_to(target_resolved):
                raise ValueError(f"tar path traversal rejected: {member.name}")
            dest.parent.mkdir(parents=True, exist_ok=True)
            src = archive.extractfile(member)
            if src is None:
                raise ValueError(f"unable to read tar member: {member.name}")
            hasher = sha256()
            written = 0
            with dest.open("wb") as out_handle:
                while chunk := src.read(1024 * 1024):
                    hasher.update(chunk)
                    out_handle.write(chunk)
                    written += len(chunk)
            exp_sha, exp_bytes = expected[member.name]
            if hasher.hexdigest() != exp_sha or written != exp_bytes:
                dest.unlink(missing_ok=True)
                raise ValueError(f"extracted member hash mismatch: {member.name}")
            extracted += 1

    if extracted != len(expected):
        raise ValueError("bundle missing expected members")
    return {"campaign_id": manifest["campaign_id"], "files_verified": extracted, "target_dir": str(target_resolved)}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_seal = sub.add_parser("seal-bronze", help="Verify a completed capture and write its Bronze manifest")
    p_seal.add_argument("capture", type=Path)
    p_seal.add_argument("--campaign-id", required=True)
    p_seal.add_argument("--collector-region", choices=VALID_REGIONS, required=True)
    p_seal.add_argument("--split-role", choices=VALID_ROLES, required=True)
    p_seal.add_argument("--manifest-out", type=Path, required=True)

    p_evict = sub.add_parser("evict-local", help="Evict local capture after remote Drive SHA-256 verification")
    p_evict.add_argument("--capture", type=Path, required=True)
    p_evict.add_argument("--manifest", type=Path, required=True)
    p_evict.add_argument("--remote-receipt", type=Path, required=True)

    p_norm = sub.add_parser("normalize", help="Normalize sealed capture into 4 receipt-causal Silver tables")
    p_norm.add_argument("input", type=Path)
    p_norm.add_argument("--output-dir", type=Path, required=True)
    p_norm.add_argument("--campaign-id", required=True)
    p_norm.add_argument("--collector-region", choices=VALID_REGIONS, required=True)
    p_norm.add_argument("--precise-times", action="store_true")
    p_norm.add_argument("--split-role", choices=VALID_ROLES)
    p_norm.add_argument("--bronze-capture-sha256")
    p_norm.add_argument(
        "--withhold-arcus-trade-market", action="append", default=[],
        help="Produce a partial Silver projection without trade subscriptions or prints for this market",
    )

    p_norm.add_argument(
        "--withhold-lighter-book", nargs=3, metavar=("SOURCE", "MARKET_ID", "INVALID_NONCES"),
        help="Withhold all book snapshots and updates of one audited Lighter venue and market",
    )
    p_norm.add_argument(
        "--quarantine-zero-size-trade", nargs=3, metavar=("SOURCE", "MARKET_ID", "OBSERVATIONS"),
        help="Omit an audited number of positive-price, zero-size Lighter updates in a partial projection",
    )
    p_duck = sub.add_parser("build-duckdb", help="Compile Silver staging tables into Zstd Parquet + DuckDB views")
    p_duck.add_argument("--staging-dir", type=Path, required=True)
    p_duck.add_argument("--parquet-root", type=Path, required=True)
    p_duck.add_argument("--db-path", type=Path, required=True)
    p_duck.add_argument("--sql-out", type=Path)
    p_duck.add_argument("--require-duckdb", action="store_true")
    p_duck.add_argument("--memory-limit", default="4GB")
    p_duck.add_argument("--threads", type=int, default=2)
    p_duck.add_argument("--allow-partial-projection", action="store_true",
                        help="Build a partial market projection using dedicated Parquet and DuckDB destinations")

    p_snap = sub.add_parser(
        "create-snapshot",
        help="Lock multi-window Parquet shards into an immutable 00_catalog snapshot",
    )
    p_snap.add_argument("--parquet-root", type=Path, required=True)
    p_snap.add_argument("--snapshot-id", required=True)
    p_snap.add_argument("--campaign-id", dest="campaign_ids", action="append", required=True)
    p_snap.add_argument("--split-role", choices=VALID_ROLES, required=True)

    p_vsnap = sub.add_parser("verify-snapshot", help="Verify Parquet shards against a 00_catalog snapshot")
    p_vsnap.add_argument("--snapshot", type=Path, required=True)
    p_vsnap.add_argument("--parquet-root", type=Path, required=True)

    p_bundle = sub.add_parser("bundle-parquet", help="Bundle Parquet shards into one deterministic .tar for Drive")
    p_bundle.add_argument("--source-dir", type=Path, required=True)
    p_bundle.add_argument("--bundle-out", type=Path, required=True)
    p_bundle.add_argument("--campaign-id", required=True)

    p_unpack = sub.add_parser("unpack-bundle", help="Verify and unpack a Silver .tar bundle onto local storage")
    p_unpack.add_argument("--bundle", type=Path, required=True)
    p_unpack.add_argument("--manifest", type=Path, required=True)
    p_unpack.add_argument("--target-dir", type=Path, required=True)

    p_chain = sub.add_parser(
        "seal-segment-chain",
        help="Verify contiguous rolling segments into one unbroken Bronze chain manifest",
    )
    p_chain.add_argument("--segments", type=Path, nargs="+", required=True)
    p_chain.add_argument("--campaign-id", required=True)
    p_chain.add_argument("--collector-region", choices=VALID_REGIONS, required=True)
    p_chain.add_argument("--split-role", choices=VALID_ROLES, required=True)
    p_chain.add_argument("--manifest-out", type=Path, required=True)

    p_rep = sub.add_parser(
        "repair-window",
        help="Re-normalize a window (e.g. W29) with trade_index and tear-free ordering audit",
    )
    p_rep.add_argument("input", type=Path)
    p_rep.add_argument("--staging-dir", type=Path, required=True)
    p_rep.add_argument("--campaign-id", required=True)
    p_rep.add_argument("--collector-region", choices=VALID_REGIONS, required=True)
    p_rep.add_argument("--precise-times", action="store_true")
    p_rep.add_argument("--bucket-ms", type=int, default=250)
    p_rep.add_argument("--parquet-root", type=Path)
    p_rep.add_argument("--db-path", type=Path)
    p_rep.add_argument("--require-duckdb", action="store_true")

    args = parser.parse_args()
    if args.command == "seal-bronze":
        result = seal_bronze_capture(
            args.capture,
            campaign_id=args.campaign_id,
            collector_region=args.collector_region,
            split_role=args.split_role,
            manifest_out=args.manifest_out,
        )
    elif args.command == "seal-segment-chain":
        result = seal_bronze_segment_chain(
            args.segments,
            campaign_id=args.campaign_id,
            collector_region=args.collector_region,
            split_role=args.split_role,
            manifest_out=args.manifest_out,
        )
    elif args.command == "evict-local":
        result = evict_local_capture(
            args.capture,
            manifest_path=args.manifest,
            remote_receipt_path=args.remote_receipt,
        )
    elif args.command == "normalize":
        book_scope = None
        if args.withhold_lighter_book:
            source, market, count = args.withhold_lighter_book
            try:
                book_scope = WithheldBookScope(source, market, int(count))
            except ValueError as exc:
                parser.error(str(exc))
        zero_scope = None
        if args.quarantine_zero_size_trade:
            source, market, count = args.quarantine_zero_size_trade
            try:
                zero_scope = ZeroSizeTradeScope(source, market, int(count))
            except ValueError as exc:
                parser.error(str(exc))
        result = normalize_capture(
            args.input,
            args.output_dir,
            campaign_id=args.campaign_id,
            collector_region=args.collector_region,
            precise_times=args.precise_times,
            split_role=args.split_role,
            bronze_capture_sha256=args.bronze_capture_sha256,
            withheld_arcus_trade_markets=frozenset(args.withhold_arcus_trade_market),
            zero_size_trade_scope=zero_scope,
            withheld_book=book_scope,
        )
    elif args.command == "build-duckdb":
        result = build_duckdb_lakehouse(
            args.staging_dir,
            args.parquet_root,
            args.db_path,
            sql_out=args.sql_out,
            require_duckdb=args.require_duckdb,
            allow_partial_projection=args.allow_partial_projection,
            memory_limit=args.memory_limit,
            threads=args.threads,
        )
    elif args.command == "create-snapshot":
        result = create_catalog_snapshot(
            args.parquet_root,
            args.snapshot_id,
            campaign_ids=args.campaign_ids,
            split_role=args.split_role,
        )
    elif args.command == "verify-snapshot":
        result = verify_catalog_snapshot(args.snapshot, args.parquet_root)
    elif args.command == "bundle-parquet":
        result = bundle_directory_tar(args.source_dir, args.bundle_out, campaign_id=args.campaign_id)
    elif args.command == "repair-window":
        result = repair_window_lakehouse(
            args.input,
            staging_dir=args.staging_dir,
            campaign_id=args.campaign_id,
            collector_region=args.collector_region,
            precise_times=args.precise_times,
            bucket_ms=args.bucket_ms,
            parquet_root=args.parquet_root,
            db_path=args.db_path,
            require_duckdb=args.require_duckdb,
        )
    else:
        result = unpack_bundle_tar(args.bundle, args.manifest, args.target_dir)

    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
