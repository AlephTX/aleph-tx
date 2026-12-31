#!/usr/bin/env python3
"""Controlled OS-level single-shot blind-eval gateway for sealed W41-W43 holdouts.

Pure Python stdlib only (verified under `python3 -I` and `python3 -S`). Enforces:
  1. Clean git working tree and manifest resolution strictly inside repo root.
  2. Exact SHA-256 verification of the frozen preregistration manifest file.
  3. Exclusive `fcntl.flock(LOCK_EX)` over the ledger check, durable attempt
     reservation, sandbox execution and final receipt append.
  4. Allowlisted compiled evaluator binaries only and raw payload redaction on return.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import stat
import subprocess
import sys
import tomllib
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Sequence

PRODUCTION_LEDGER_PATH = Path("/var/lib/aleph-vault/sealed_eval_ledger.jsonl")
PRODUCTION_RUNS_ROOT = Path("/var/lib/aleph-vault/runs")
PRODUCTION_PREREG_DIR = Path("/etc/aleph-tx/prereg")
PRODUCTION_VAULT_DIR = Path("/mnt/e/AlephTX-Lakehouse/tokyo_holdout_vault")
PRODUCTION_STATE_DIR = Path("/var/lib/aleph-vault")
PRODUCTION_RELEASE_JSON = Path("/opt/aleph-tx/current/release.json")
PRODUCTION_LIB_DIR = "/opt/aleph-tx/current/lib"
DEFAULT_INVENTORY_REL = Path(".agent-state/research/methodology_inventory.ndjson")
CLEAN_CHILD_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
ALLOWED_EVALUATORS: dict[str, tuple[str, ...]] = {
    "cross_venue": ("/opt/aleph-tx/current/bin/cross_venue", "basis-portfolio-replay"),
    "track01_track02_shadow": ("/opt/aleph-tx/current/bin/track01_track02_shadow",),
}
_TRACK_ALIASES: dict[str, str] = {
    "1": "1",
    "track01": "1",
    "2": "2",
    "track02": "2",
    "3": "3",
    "track03": "3",
}
_EXPECTED_REPORT_TRACK: dict[str, str] = {
    "1": "01_quant_profit",
    "2": "02_hedge_arbitrage",
    "3": "03_incentive_turnover",
}
_COST_SWEEP_BPS: tuple[float, ...] = (0.0, 0.25, 0.50, 1.00)

_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
_COMMIT_HEX_RE = re.compile(r"^[0-9a-fA-F]{7,}$")
_WINDOW_ID_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_ALWAYS_STRIPPED_KEYS = frozenset(
    {
        "frames",
        "ticks",
        "quotes",
        "rows",
        "raw_fills",
        "windows_raw",
        "orderbook_snapshots",
    }
)
_SCALAR_ALLOWED_STRIPPED_KEYS = frozenset({"fills", "trades"})
_STRIPPED_KEYS = _ALWAYS_STRIPPED_KEYS | _SCALAR_ALLOWED_STRIPPED_KEYS


def _default_repo_root() -> Path:
    script_dir = Path(__file__).resolve().parent
    if script_dir.name == "scripts" and (script_dir.parent / ".git").exists():
        return script_dir.parent
    return Path("/opt/aleph-tx")


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(65_536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _sanitize_summary(obj: Any) -> Any:
    if isinstance(obj, dict):
        out: dict[str, Any] = {}
        for k, v in obj.items():
            sk = str(k)
            if sk in _ALWAYS_STRIPPED_KEYS:
                continue
            if sk in _SCALAR_ALLOWED_STRIPPED_KEYS and not isinstance(v, (int, float, bool)):
                continue
            out[sk] = _sanitize_summary(v)
        return out
    if isinstance(obj, list):
        if len(obj) > 32 and all(isinstance(x, dict) for x in obj):
            return {"redacted_list_len": len(obj)}
        return [_sanitize_summary(x) for x in obj]
    return obj


def _verify_git_clean(repo_root: Path) -> None:
    proc = subprocess.run(
        ["git", "-C", str(repo_root), "status", "--porcelain"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"git status check failed (rc={proc.returncode}): {proc.stderr.strip()}")
    dirty = [ln for ln in proc.stdout.splitlines() if ln.strip()]
    if dirty:
        raise RuntimeError(f"git working tree is not clean ({len(dirty)} dirty paths)")


def _validate_release_json(release_json_path: Path) -> dict[str, str]:
    if not release_json_path.is_file():
        raise FileNotFoundError(f"release.json not found: {release_json_path}")
    try:
        raw = json.loads(release_json_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise ValueError(f"malformed release.json at {release_json_path}: {exc}") from exc
    if not isinstance(raw, dict):
        raise ValueError(f"release.json must be a JSON object: {release_json_path}")

    rel_id = raw.get("id")
    if not isinstance(rel_id, str) or not rel_id.strip():
        raise ValueError(f"release.json missing non-empty 'id': {release_json_path}")

    src_sha = raw.get("source_sha256")
    if not isinstance(src_sha, str) or not _HEX64_RE.match(src_sha):
        raise ValueError(
            f"release.json invalid 'source_sha256' (expected 64 lowercase hex chars): {release_json_path}"
        )

    base_commit = raw.get("base_commit")
    if not isinstance(base_commit, str) or not _COMMIT_HEX_RE.match(base_commit):
        raise ValueError(
            f"release.json invalid 'base_commit' (expected >=7 hex chars): {release_json_path}"
        )

    return {
        "release_id": rel_id.strip(),
        "release_source_sha256": src_sha,
        "base_commit": base_commit,
    }


def _resolve_allowed_file(
    raw_path: str,
    allowed_roots: Sequence[Path],
    *,
    base_dir: Path,
    label: str,
    reject_writable_roots: Sequence[Path] = (),
) -> Path:
    if not isinstance(raw_path, str) or not raw_path.strip():
        raise ValueError(f"missing non-empty path for {label}")
    raw = Path(raw_path.strip())
    candidate = raw if raw.is_absolute() else (base_dir.resolve(strict=False) / raw)
    try:
        resolved = candidate.resolve(strict=True)
    except FileNotFoundError as exc:
        raise FileNotFoundError(f"{label} not found: {raw_path}") from exc
    if not resolved.is_file():
        raise FileNotFoundError(f"{label} is not a file: {resolved}")
    resolved_roots = [r.resolve(strict=False) for r in allowed_roots]
    if not any(resolved.is_relative_to(r) for r in resolved_roots):
        raise ValueError(f"{label} escapes allowed roots {resolved_roots}: {raw_path}")
    resolved_writable = [r.resolve(strict=False) for r in reject_writable_roots]
    if any(resolved.is_relative_to(r) for r in resolved_writable):
        mode = os.stat(resolved).st_mode
        if (mode & 0o022) != 0:
            raise PermissionError(
                f"{label} must not be group/world-writable (mode={oct(mode & 0o777)}): {resolved}"
            )
    return resolved


def _extract_shadow_config_capital(config_path: Path, *, label: str) -> tuple[float, str]:
    raw_bytes = config_path.read_bytes()
    config_sha256 = hashlib.sha256(raw_bytes).hexdigest()
    try:
        parsed = tomllib.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        raise ValueError(f"{label} malformed TOML config ({config_path}): {exc}") from exc
    if not isinstance(parsed, dict) or "capital_usd" not in parsed:
        raise ValueError(f"{label} missing required 'capital_usd' in config: {config_path}")
    raw_cap = parsed.get("capital_usd")
    if (
        isinstance(raw_cap, bool)
        or not isinstance(raw_cap, (int, float))
        or not math.isfinite(float(raw_cap))
        or float(raw_cap) <= 0.0
    ):
        raise ValueError(f"{label} invalid 'capital_usd' in config ({config_path}): {raw_cap!r}")
    return (float(raw_cap), config_sha256)


def _inspect_shadow_tape(tape_path: Path, *, label: str) -> dict[str, Any]:
    h = hashlib.sha256()
    min_ms: int | None = None
    max_ms: int | None = None
    event_count = 0
    with tape_path.open("rb") as handle:
        for line_no, raw_line in enumerate(handle, start=1):
            h.update(raw_line)
            stripped = raw_line.strip()
            if not stripped:
                continue
            try:
                ev = json.loads(stripped.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ValueError(
                    f"{label} malformed JSONL event at {tape_path}:{line_no}: {exc}"
                ) from exc
            if not isinstance(ev, dict):
                raise ValueError(f"{label} event at {tape_path}:{line_no} must be a JSON object")
            now_ms = ev.get("now_ms")
            if isinstance(now_ms, bool) or not isinstance(now_ms, int) or now_ms < 0:
                raise ValueError(
                    f"{label} missing non-negative integer 'now_ms' at {tape_path}:{line_no}: {now_ms!r}"
                )
            event_count += 1
            min_ms = now_ms if min_ms is None else min(min_ms, now_ms)
            max_ms = now_ms if max_ms is None else max(max_ms, now_ms)
    if event_count == 0 or min_ms is None or max_ms is None:
        raise ValueError(f"{label} tape contains no verifiable events: {tape_path}")
    return {
        "tape_sha256": h.hexdigest(),
        "start_ms": min_ms,
        "end_ms": max_ms,
        "event_count": event_count,
    }


def _require_hex64_field(entry: dict[str, Any], field: str, *, label: str) -> str:
    raw = entry.get(field)
    if not isinstance(raw, str) or not _HEX64_RE.match(raw):
        raise ValueError(f"{label} missing or invalid {field!r} (expected 64 lowercase hex chars)")
    return raw


def _parse_shadow_window_spec(
    entry: dict[str, Any],
    wid_clean: str,
    norm_track: str,
    base_cmd: Sequence[str],
    *,
    prereg_root: Path,
    config_roots: Sequence[Path],
    tape_roots: Sequence[Path],
    reject_writable_roots: Sequence[Path],
    label_prefix: str,
) -> tuple[dict[str, Any], Path, dict[str, Any]]:
    cfg_raw = entry.get("config_path")
    tape_raw = entry.get("tape_path")
    if not isinstance(cfg_raw, str) or not cfg_raw.strip():
        raise ValueError(f"{label_prefix} missing non-empty 'config_path'")
    if not isinstance(tape_raw, str) or not tape_raw.strip():
        raise ValueError(f"{label_prefix} missing non-empty 'tape_path'")

    expected_cfg_sha = _require_hex64_field(entry, "config_sha256", label=label_prefix)
    expected_tape_sha = _require_hex64_field(entry, "tape_sha256", label=label_prefix)

    cfg_resolved = _resolve_allowed_file(
        cfg_raw,
        config_roots,
        base_dir=prereg_root,
        label=f"{label_prefix}.config_path",
        reject_writable_roots=reject_writable_roots,
    )
    tape_resolved = _resolve_allowed_file(
        tape_raw,
        tape_roots,
        base_dir=prereg_root,
        label=f"{label_prefix}.tape_path",
    )

    cfg_cap, cfg_sha = _extract_shadow_config_capital(
        cfg_resolved, label=f"{label_prefix}.config_path"
    )
    if cfg_sha != expected_cfg_sha:
        raise ValueError(
            f"{label_prefix} config_sha256 mismatch: expected={expected_cfg_sha} actual={cfg_sha}"
        )

    tape_meta = _inspect_shadow_tape(tape_resolved, label=f"{label_prefix}.tape_path")
    tape_sha = tape_meta["tape_sha256"]
    if tape_sha != expected_tape_sha:
        raise ValueError(
            f"{label_prefix} tape_sha256 mismatch: expected={expected_tape_sha} actual={tape_sha}"
        )

    spec = {
        "window_id": wid_clean,
        "track": norm_track,
        "cmd": [
            *base_cmd,
            "--track",
            norm_track,
            "--config",
            str(cfg_resolved),
            "--replay",
            str(tape_resolved),
        ],
        "config_sha256": cfg_sha,
        "config_capital_usd": cfg_cap,
        "tape_sha256": tape_sha,
        "tape_start_ms": tape_meta["start_ms"],
        "tape_end_ms": tape_meta["end_ms"],
        "tape_event_count": tape_meta["event_count"],
    }
    return spec, tape_resolved, tape_meta


def _canonical_symbol_key(entry: dict[str, Any]) -> str:
    raw_sym = entry.get("symbol")
    if isinstance(raw_sym, str) and raw_sym.strip():
        return raw_sym.strip()
    sid = entry.get("symbol_id")
    if isinstance(sid, int) and not isinstance(sid, bool):
        return f"sid:{sid}"
    return str(entry.get("label") or "").strip()


def _verify_manifest_evaluator_sha256(
    manifest_obj: dict[str, Any],
    resolved_manifest: Path,
    eval_bin: Path,
    *,
    require_evaluator_sha256: bool,
) -> None:
    if not require_evaluator_sha256 and "evaluator_sha256" not in manifest_obj:
        return
    if "evaluator_sha256" not in manifest_obj:
        raise ValueError(
            f"prereg manifest missing required 'evaluator_sha256': {resolved_manifest}"
        )
    expected_eval_sha = _require_hex64_field(
        manifest_obj, "evaluator_sha256", label="manifest"
    )
    if not eval_bin.is_file():
        raise FileNotFoundError(f"evaluator binary not found for digest verification: {eval_bin}")
    actual_eval_sha = _sha256_file(eval_bin)
    if actual_eval_sha != expected_eval_sha:
        raise ValueError(
            f"manifest evaluator_sha256 mismatch: expected={expected_eval_sha} actual={actual_eval_sha}"
        )


MAX_CROSS_VENUE_MANIFEST_DEPTH = 8
MAX_CROSS_VENUE_MANIFEST_BYTES = 16 * 1024 * 1024


def _reject_symlink_inside_roots(
    candidate: Path,
    allowed_roots: Sequence[Path],
    *,
    label: str,
) -> None:
    """Reject symlinks on a nested manifest path or any intermediate directory below allowed_roots
    so Python's resolved parent directory can never diverge from Rust's lexical `Path::parent()`."""
    resolved_roots = [r.resolve(strict=False) for r in allowed_roots]
    if candidate.is_symlink():
        raise ValueError(
            f"{label}: symlinked nested cross_venue manifest is forbidden: {candidate}"
        )
    cur = candidate.parent
    while True:
        cur_resolved = cur.resolve(strict=False)
        if not any(cur_resolved.is_relative_to(r) and cur_resolved != r for r in resolved_roots):
            break
        if cur.is_symlink():
            raise ValueError(
                f"{label}: symlinked directory component in nested cross_venue manifest path "
                f"is forbidden: {cur}"
            )
        if cur.parent == cur:
            break
        cur = cur.parent


def _verify_cross_venue_manifest(
    manifest_obj: dict[str, Any],
    resolved_manifest: Path,
    *,
    prereg_root: Path,
    config_roots: Sequence[Path],
    tape_roots: Sequence[Path],
    reject_writable_roots: Sequence[Path],
    require_hashes: bool,
) -> dict[str, Any]:
    """Enforce root containment and recursive SHA-256 verification for cross_venue manifests.

    Traverses nested JSON manifests/specs (`manifest_path`, `calibration_manifest_path`,
    `spec_path`, etc.) up to `MAX_CROSS_VENUE_MANIFEST_DEPTH`, resolving child relative paths
    against each child manifest's parent directory (matching Rust `resolve_manifest_path`),
    rejecting symlinks on nested manifest paths so parent directories cannot diverge, blocking
    cyclic references while permitting valid DAG reuse (e.g., `PriorWindow` sharing).

    Returns a portable cryptographic provenance summary (no host-specific paths) and, when
    `require_hashes=True` (production sealed mode), fails closed if zero tape files were verified.
    """
    combined_roots = tuple(dict.fromkeys([*config_roots, *tape_roots]))
    top_resolved = resolved_manifest.resolve(strict=False)
    active_stack: set[Path] = {top_resolved}
    verified_nested: set[Path] = set()
    provenance_records: list[tuple[str, str, int, str]] = []
    counts = {"manifests": 0, "configs": 0, "tapes": 0, "other": 0}

    def _walk_file(node: Any, current_file: Path, prefix: str, depth: int) -> None:
        if depth > MAX_CROSS_VENUE_MANIFEST_DEPTH:
            raise ValueError(
                f"{prefix}: nested cross_venue manifest recursion depth exceeded "
                f"({MAX_CROSS_VENUE_MANIFEST_DEPTH})"
            )
        if isinstance(node, list):
            for idx, item in enumerate(node):
                _walk_file(item, current_file, f"{prefix}[{idx}]", depth)
            return
        if not isinstance(node, dict):
            return
        base_dir = current_file.parent if current_file != top_resolved else (
            current_file.parent if current_file.parent.exists() else prereg_root
        )
        for key, val in sorted(node.items()):
            label = f"{prefix}.{key}"
            if isinstance(val, (dict, list)):
                _walk_file(val, current_file, label, depth)
                continue
            if not isinstance(val, str):
                continue
            key_lower = key.lower()
            is_path_field = key_lower == "path" or key_lower.endswith("_path")
            if not is_path_field:
                continue
            is_nested_manifest = "manifest" in key_lower or "spec" in key_lower
            if is_nested_manifest:
                role = "manifests"
                roots = config_roots
                no_write = reject_writable_roots
            elif "config" in key_lower:
                role = "configs"
                roots = config_roots
                no_write = reject_writable_roots
            elif "tape" in key_lower or "input" in key_lower or "data" in key_lower or "capture" in key_lower:
                role = "tapes"
                roots = tape_roots
                no_write = ()
            else:
                role = "other"
                roots = combined_roots
                no_write = reject_writable_roots
            sha_key = key[:-5] + "_sha256" if key_lower.endswith("_path") else "sha256"
            resolved = _resolve_allowed_file(
                val,
                roots,
                base_dir=base_dir,
                label=label,
                reject_writable_roots=no_write,
            )
            if is_nested_manifest:
                raw_p = Path(val.strip())
                lexical_candidate = (
                    raw_p if raw_p.is_absolute() else (base_dir.resolve(strict=False) / raw_p)
                )
                _reject_symlink_inside_roots(lexical_candidate, roots, label=label)
                if lexical_candidate.parent.resolve(strict=False) != resolved.parent:
                    raise ValueError(
                        f"{label}: nested cross_venue manifest parent diverges from resolved "
                        f"target parent: {val}"
                    )
            actual_sha: str | None = None
            if sha_key in node or require_hashes:
                expected_sha = _require_hex64_field(node, sha_key, label=prefix)
                actual_sha = _sha256_file(resolved)
                if actual_sha != expected_sha:
                    raise ValueError(
                        f"{prefix} {sha_key} mismatch for {current_file}: "
                        f"expected={expected_sha} actual={actual_sha}"
                    )
            else:
                actual_sha = _sha256_file(resolved)
            try:
                byte_len = resolved.stat().st_size
            except OSError as exc:
                raise ValueError(
                    f"{label}: unable to stat verified cross_venue input {resolved}: {exc}"
                ) from exc
            counts[role] += 1
            provenance_records.append((role, label, byte_len, actual_sha))
            if is_nested_manifest:
                if resolved in active_stack:
                    raise ValueError(
                        f"{label}: cyclic nested cross_venue manifest reference detected: {resolved}"
                    )
                if resolved in verified_nested:
                    continue
                if byte_len > MAX_CROSS_VENUE_MANIFEST_BYTES:
                    raise ValueError(
                        f"{label}: nested cross_venue manifest exceeds maximum size "
                        f"({byte_len} > {MAX_CROSS_VENUE_MANIFEST_BYTES} bytes): {resolved}"
                    )
                try:
                    child_obj = json.loads(resolved.read_text(encoding="utf-8"))
                except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
                    raise ValueError(
                        f"{label}: malformed or unreadable nested cross_venue JSON manifest "
                        f"{resolved}: {exc}"
                    ) from exc
                if not isinstance(child_obj, dict):
                    raise ValueError(
                        f"{label}: nested cross_venue manifest must be a JSON object: {resolved}"
                    )
                active_stack.add(resolved)
                try:
                    _walk_file(child_obj, resolved, label, depth + 1)
                finally:
                    active_stack.remove(resolved)
                verified_nested.add(resolved)

    _walk_file(manifest_obj, top_resolved, "manifest", 0)
    if require_hashes and counts["tapes"] == 0:
        raise ValueError(
            f"cross_venue prereg manifest verified 0 tape inputs in production mode: {resolved_manifest}"
        )

    bundle_hasher = hashlib.sha256()
    bundle_hasher.update(len(provenance_records).to_bytes(8, "little"))
    for role, rec_label, byte_len, rec_sha in provenance_records:
        for field in (role, rec_label, rec_sha):
            encoded = field.encode("utf-8")
            bundle_hasher.update(len(encoded).to_bytes(8, "little"))
            bundle_hasher.update(encoded)
        bundle_hasher.update(byte_len.to_bytes(8, "little"))
    return {
        "verified_manifests": counts["manifests"],
        "verified_configs": counts["configs"],
        "verified_tapes": counts["tapes"],
        "verified_other": counts["other"],
        "verified_total_inputs": len(provenance_records),
        "inputs_bundle_sha256": bundle_hasher.hexdigest(),
    }


def _parse_shadow_manifest(
    manifest_obj: dict[str, Any],
    resolved_manifest: Path,
    base_cmd: Sequence[str],
    *,
    prereg_root: Path,
    config_roots: Sequence[Path],
    tape_roots: Sequence[Path],
    reject_writable_roots: Sequence[Path],
    require_evaluator_sha256: bool = False,
) -> tuple[list[dict[str, Any]], bool, float]:
    t_track = manifest_obj.get("track")
    if not isinstance(t_track, str) or not t_track.strip():
        raise ValueError(f"track01_track02_shadow prereg manifest missing non-empty 'track': {resolved_manifest}")
    norm_track = _TRACK_ALIASES.get(t_track.strip().lower())
    if norm_track is None:
        raise ValueError(f"track01_track02_shadow prereg manifest has invalid track {t_track!r}")

    _verify_manifest_evaluator_sha256(
        manifest_obj,
        resolved_manifest,
        Path(base_cmd[0]),
        require_evaluator_sha256=require_evaluator_sha256,
    )

    raw_cap = manifest_obj.get("initial_capital_usd")
    manifest_cap: float | None = None
    if raw_cap is not None:
        if (
            isinstance(raw_cap, bool)
            or not isinstance(raw_cap, (int, float))
            or not math.isfinite(float(raw_cap))
            or float(raw_cap) <= 0.0
        ):
            raise ValueError(
                f"track01_track02_shadow prereg manifest invalid 'initial_capital_usd': {raw_cap!r}"
            )
        manifest_cap = float(raw_cap)

    if "windows" not in manifest_obj:
        spec, _, _ = _parse_shadow_window_spec(
            manifest_obj,
            "single",
            norm_track,
            base_cmd,
            prereg_root=prereg_root,
            config_roots=config_roots,
            tape_roots=tape_roots,
            reject_writable_roots=reject_writable_roots,
            label_prefix="manifest",
        )
        cfg_cap_val = float(spec["config_capital_usd"])
        if manifest_cap is not None and abs(manifest_cap - cfg_cap_val) > 1e-9:
            raise ValueError(
                f"manifest initial_capital_usd={manifest_cap} disagrees with config capital_usd={cfg_cap_val}"
            )
        return ([spec], False, cfg_cap_val)

    if "config_path" in manifest_obj or "tape_path" in manifest_obj:
        raise ValueError(
            "track01_track02_shadow prereg manifest must not combine 'windows' with top-level 'config_path'/'tape_path'"
        )
    raw_windows = manifest_obj.get("windows")
    if not isinstance(raw_windows, list) or not raw_windows:
        raise ValueError("track01_track02_shadow prereg manifest 'windows' must be a non-empty list")

    window_specs: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    seen_tape_paths: dict[Path, str] = {}
    seen_tape_hashes: dict[str, str] = {}
    time_intervals: list[tuple[int, int, str]] = []
    verified_capital: tuple[str, float] | None = None

    for idx, entry in enumerate(raw_windows):
        if not isinstance(entry, dict):
            raise ValueError(f"windows[{idx}] must be a JSON object")
        wid = entry.get("window_id")
        if not isinstance(wid, str) or not wid.strip() or not _WINDOW_ID_RE.match(wid.strip()):
            raise ValueError(f"windows[{idx}] invalid 'window_id': {wid!r}")
        wid_clean = wid.strip()
        wid_key = wid_clean.lower()
        if wid_key in seen_ids:
            raise ValueError(f"duplicate window_id in manifest: {wid_clean!r}")
        seen_ids.add(wid_key)

        spec, tape_resolved, tape_meta = _parse_shadow_window_spec(
            entry,
            wid_clean,
            norm_track,
            base_cmd,
            prereg_root=prereg_root,
            config_roots=config_roots,
            tape_roots=tape_roots,
            reject_writable_roots=reject_writable_roots,
            label_prefix=f"windows[{wid_clean}]",
        )
        if tape_resolved in seen_tape_paths:
            prior_wid = seen_tape_paths[tape_resolved]
            raise ValueError(
                f"duplicate tape_path across windows {prior_wid!r} and {wid_clean!r}: {tape_resolved}"
            )
        seen_tape_paths[tape_resolved] = wid_clean

        cfg_cap = float(spec["config_capital_usd"])
        if verified_capital is None:
            verified_capital = (wid_clean, cfg_cap)
        elif abs(cfg_cap - verified_capital[1]) > 1e-9:
            raise ValueError(
                f"inconsistent config capital_usd across windows: "
                f"{verified_capital[0]!r}={verified_capital[1]} vs {wid_clean!r}={cfg_cap}"
            )

        tape_sha = str(spec["tape_sha256"])
        if tape_sha in seen_tape_hashes:
            prior_wid = seen_tape_hashes[tape_sha]
            raise ValueError(
                f"duplicate tape content (sha256={tape_sha[:12]}) across windows {prior_wid!r} and {wid_clean!r}"
            )
        seen_tape_hashes[tape_sha] = wid_clean
        time_intervals.append((tape_meta["start_ms"], tape_meta["end_ms"], wid_clean))
        window_specs.append(spec)

    time_intervals.sort()
    for (p_start, p_end, p_wid), (c_start, c_end, c_wid) in zip(
        time_intervals, time_intervals[1:], strict=False
    ):
        if c_start <= p_end:
            raise ValueError(
                f"overlapping tape time range between windows {p_wid!r} [{p_start}, {p_end}] "
                f"and {c_wid!r} [{c_start}, {c_end}]"
            )

    assert verified_capital is not None
    cfg_cap_val = verified_capital[1]
    if manifest_cap is not None and abs(manifest_cap - cfg_cap_val) > 1e-9:
        raise ValueError(
            f"manifest initial_capital_usd={manifest_cap} disagrees with config capital_usd={cfg_cap_val}"
        )
    return (window_specs, True, cfg_cap_val)


def _num_or_zero(val: Any) -> float:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return 0.0
    f = float(val)
    return f if math.isfinite(f) else 0.0


def _int_or_zero(val: Any) -> int:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return 0
    return int(val)


_MULTI_WINDOW_BOUNDARY_NOTE = (
    "Independent per-window shadow sessions (inventory, equity, and budgets reset between windows); "
    "diagnostic aggregate only, not a continuous multi-window or continuous 10-hour session."
)


def _window_provenance(meta: dict[str, Any] | None) -> dict[str, Any]:
    if not meta:
        return {}
    return {
        k: meta[k]
        for k in (
            "config_sha256",
            "config_capital_usd",
            "tape_sha256",
            "tape_start_ms",
            "tape_end_ms",
            "tape_event_count",
        )
        if k in meta
    }


def _opt_finite_num(val: Any) -> float | None:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return None
    f = float(val)
    return f if math.isfinite(f) else None


def _normalize_report_track(raw_track: Any, *, expected_track: str) -> str:
    expected_full = _EXPECTED_REPORT_TRACK[expected_track]
    if raw_track is None:
        return expected_full
    if not isinstance(raw_track, str) or not raw_track.strip():
        raise ValueError(
            f"shadow report invalid 'track' {raw_track!r}; expected {expected_full!r}"
        )
    cleaned = raw_track.strip()
    lowered = cleaned.lower()
    if lowered == expected_full or _TRACK_ALIASES.get(lowered) == expected_track:
        return expected_full
    raise ValueError(
        f"shadow report track mismatch: manifest track={expected_track!r} ({expected_full}) vs report track={cleaned!r}"
    )


def funding_slot_evidence(report: dict[str, Any]) -> tuple[int, bool | None]:
    """Return a lower bound on missing settlements and whether the slot audit is complete."""
    attribution = report.get("funding_attribution")
    sources = [report, attribution] if isinstance(attribution, dict) else [report]
    counts = [source[key] for source in sources
              for key in ("portfolio_unverified_settlement_slots", "unverified_settlement_slots") if key in source]
    valid = [n for n in counts if type(n) is int and n >= 0]
    declared = [source["funding_evidence_complete"] for source in sources if "funding_evidence_complete" in source]
    symbols = report.get("symbols", report.get("by_symbol", report.get("pairs")))
    children = symbols.values() if isinstance(symbols, dict) else (symbols if isinstance(symbols, list) else [])
    audited = []
    for child in children:
        leaf = child.get("report", child) if isinstance(child, dict) else None
        audited.append(funding_slot_evidence(leaf) if isinstance(leaf, dict) else (0, None))
    missing = max([sum(n for n, _ in audited), *valid])
    if (missing or len(valid) != len(counts) or any(flag is not True for flag in declared)
            or any(ok is False for _, ok in audited)):
        return missing, False
    # Native portfolio totals defaulted to zero even when a traded child had no funding clock.
    # A shadow report may carry its audit at the top level and only economic breakdowns in pairs.
    native_portfolio = "portfolio_unverified_settlement_slots" in report or (
        (counts or declared)
        and any(isinstance(child, dict) and isinstance(child.get("report"), dict) for child in children)
    )
    if native_portfolio:
        symbol_count = report.get("symbol_count")
        if symbol_count is not None and (
            type(symbol_count) is not int or symbol_count <= 0 or symbol_count != len(audited)
        ):
            return missing, False
        if audited and any(ok is not True for _, ok in audited):
            # Scalar symbol P&L is a legacy economic breakdown without constituent audits.
            # Required Track 02 reports reject unknown, other tracks may omit this information.
            return missing, False if any(isinstance(child, dict) for child in children) else None
        if not audited and True not in declared:
            return missing, None
    if valid or True in declared or (audited and all(ok is True for _, ok in audited)):
        return missing, True
    # Earlier native reports omitted the audit when flat throughout. A flat terminal alone
    # leaves intrawindow settlement exposure unknown.
    flat_fields = ("traded_notional_usd", "peak_gross_notional_usd", "terminal_inv_primary", "terminal_inv_hedge")
    if all(type(report.get(key)) in (int, float) and report[key] == 0 for key in flat_fields):
        return missing, True
    return missing, None


def _extract_shadow_window_metrics(raw_rep: dict[str, Any], *, track: str) -> dict[str, Any]:
    report_track = _normalize_report_track(raw_rep.get("track"), expected_track=track)
    real = _num_or_zero(raw_rep.get("realized_pnl_usd"))
    unreal = _num_or_zero(raw_rep.get("unrealized_pnl_usd"))
    eq = real + unreal
    dd = _num_or_zero(raw_rep.get("max_drawdown_usd"))
    funding_pnl_usd = _opt_finite_num(raw_rep.get("funding_pnl_usd"))
    if funding_pnl_usd is None:
        funding_pnl_usd = _opt_finite_num(raw_rep.get("total_funding_pnl_usd"))
    if funding_pnl_usd is None:
        funding_pnl_usd = _opt_finite_num(raw_rep.get("portfolio_realized_funding_net_usd"))
    if funding_pnl_usd is None:
        funding_pnl_usd = _opt_finite_num(raw_rep.get("realized_funding_net_usd"))
    fa_top = raw_rep.get("funding_attribution")
    if funding_pnl_usd is None and isinstance(fa_top, dict):
        funding_pnl_usd = _opt_finite_num(fa_top.get("realized_funding_net_usd"))

    unverified_settlement_slots, funding_complete = funding_slot_evidence(raw_rep)
    if funding_pnl_usd is None:
        raw_syms = raw_rep.get("symbols") if "symbols" in raw_rep else raw_rep.get("by_symbol")
        sym_entries = (
            [s for s in raw_syms if isinstance(s, dict)]
            if isinstance(raw_syms, list)
            else ([s for s in raw_syms.values() if isinstance(s, dict)] if isinstance(raw_syms, dict) else [])
        )
        sym_rf_vals: list[float] = []
        for s_obj in sym_entries:
            raw_s_rep = s_obj.get("report")
            s_rep: dict[str, Any] = raw_s_rep if isinstance(raw_s_rep, dict) else s_obj
            s_fa = s_rep.get("funding_attribution")
            if isinstance(s_fa, dict):
                s_rf = _opt_finite_num(s_fa.get("realized_funding_net_usd"))
                if s_rf is not None:
                    sym_rf_vals.append(s_rf)
        if sym_rf_vals and len(sym_rf_vals) == len(sym_entries):
            funding_pnl_usd = sum(sym_rf_vals)

    units: list[dict[str, Any]] = []
    modeled_hedge_slip_usd = 0.0
    trades = 0
    fills = 0

    if track == "1":
        fees_usd = _num_or_zero(raw_rep.get("total_fees_usd"))
        raw_arms = raw_rep.get("arms")
        arms = raw_arms if isinstance(raw_arms, list) else []
        arm_dicts = [a for a in arms if isinstance(a, dict)]
        maker_volume_usd = 0.0
        traded_notional_usd = _num_or_zero(raw_rep.get("traded_notional_usd"))
        if traded_notional_usd <= 0.0 and arm_dicts:
            arm_vol = sum(_num_or_zero(a.get("traded_notional_usd")) for a in arm_dicts)
            traded_notional_usd = arm_vol if arm_vol > 0.0 else _num_or_zero(raw_rep.get("taker_volume_usd"))
        elif traded_notional_usd <= 0.0:
            traded_notional_usd = _num_or_zero(raw_rep.get("taker_volume_usd"))
        taker_volume_usd = traded_notional_usd
        top_pending = abs(_num_or_zero(raw_rep.get("pending_entry_notional_usd"))) + abs(
            _num_or_zero(raw_rep.get("pending_exit_notional_usd"))
        )
        arm_pending = sum(
            abs(_num_or_zero(a.get("pending_entry_notional_usd")))
            + abs(_num_or_zero(a.get("pending_exit_notional_usd")))
            for a in arm_dicts
        )
        if "open_notional_usd" in raw_rep:
            residual_notional_usd = abs(_num_or_zero(raw_rep.get("open_notional_usd")))
        else:
            residual_notional_usd = sum(abs(_num_or_zero(a.get("open_notional_usd"))) for a in arm_dicts)
        residual_notional_usd += top_pending if top_pending > 0.0 else arm_pending
        trades = _int_or_zero(raw_rep.get("trades"))
        for arm in arm_dicts:
            sym = _canonical_symbol_key(arm)
            if not sym:
                continue
            a_real = _num_or_zero(arm.get("realized_pnl_usd"))
            a_unreal = _num_or_zero(arm.get("unrealized_pnl_usd"))
            a_tvol = _num_or_zero(arm.get("traded_notional_usd"))
            a_res = (
                abs(_num_or_zero(arm.get("open_notional_usd")))
                + abs(_num_or_zero(arm.get("pending_entry_notional_usd")))
                + abs(_num_or_zero(arm.get("pending_exit_notional_usd")))
            )
            units.append(
                {
                    "symbol": sym,
                    "realized_pnl_usd": a_real,
                    "unrealized_pnl_usd": a_unreal,
                    "eq_usd": a_real + a_unreal,
                    "fees_usd": _num_or_zero(arm.get("total_fees_usd")),
                    "maker_volume_usd": 0.0,
                    "taker_volume_usd": a_tvol,
                    "traded_notional_usd": a_tvol,
                    "residual_notional_usd": a_res,
                    "trades": _int_or_zero(arm.get("trades")),
                }
            )
    elif track == "2":
        fees_usd = _num_or_zero(raw_rep.get("total_fees_usd"))
        modeled_hedge_slip_usd = _num_or_zero(raw_rep.get("total_modeled_hedge_slip_usd"))
        raw_pairs = raw_rep.get("pairs")
        pairs = raw_pairs if isinstance(raw_pairs, list) else []
        pair_dicts = [p for p in pairs if isinstance(p, dict)]
        maker_volume_usd = _num_or_zero(raw_rep.get("maker_volume_usd"))
        if maker_volume_usd <= 0.0 and pair_dicts:
            maker_volume_usd = sum(_num_or_zero(p.get("maker_volume_usd")) for p in pair_dicts)
        taker_volume_usd = _num_or_zero(raw_rep.get("taker_volume_usd"))
        if taker_volume_usd <= 0.0 and pair_dicts:
            taker_volume_usd = sum(_num_or_zero(p.get("taker_volume_usd")) for p in pair_dicts)
        traded_notional_usd = maker_volume_usd + taker_volume_usd
        if traded_notional_usd <= 0.0:
            traded_notional_usd = _num_or_zero(raw_rep.get("traded_notional_usd"))
        if "terminal_residual_notional_usd" in raw_rep:
            residual_notional_usd = abs(_num_or_zero(raw_rep.get("terminal_residual_notional_usd")))
        elif any("terminal_residual_notional_usd" in p for p in pair_dicts):
            residual_notional_usd = sum(
                abs(_num_or_zero(p.get("terminal_residual_notional_usd"))) for p in pair_dicts
            )
        else:
            residual_notional_usd = abs(_num_or_zero(raw_rep.get("unhedged_maker_notional_usd")))
        fills = _int_or_zero(raw_rep.get("fills"))
        for pair in pair_dicts:
            sym = _canonical_symbol_key(pair)
            if not sym:
                continue
            p_real = _num_or_zero(pair.get("realized_pnl_usd"))
            p_unreal = _num_or_zero(pair.get("unrealized_pnl_usd"))
            p_mvol = _num_or_zero(pair.get("maker_volume_usd"))
            p_tvol = _num_or_zero(pair.get("taker_volume_usd"))
            p_res = (
                abs(_num_or_zero(pair.get("terminal_residual_notional_usd")))
                if "terminal_residual_notional_usd" in pair
                else abs(_num_or_zero(pair.get("unhedged_maker_notional_usd")))
            )
            units.append(
                {
                    "symbol": sym,
                    "realized_pnl_usd": p_real,
                    "unrealized_pnl_usd": p_unreal,
                    "eq_usd": p_real + p_unreal,
                    "fees_usd": _num_or_zero(pair.get("total_fees_usd")),
                    "maker_volume_usd": p_mvol,
                    "taker_volume_usd": p_tvol,
                    "traded_notional_usd": p_mvol + p_tvol,
                    "residual_notional_usd": p_res,
                    "fills": _int_or_zero(pair.get("fills")),
                }
            )
    else:
        fees_usd = _num_or_zero(raw_rep.get("fees_usd"))
        raw_arms = raw_rep.get("arms")
        arms = raw_arms if isinstance(raw_arms, list) else []
        arm_dicts = [a for a in arms if isinstance(a, dict)]
        maker_volume_usd = _num_or_zero(raw_rep.get("maker_volume_usd"))
        taker_volume_usd = _num_or_zero(raw_rep.get("taker_volume_usd"))
        traded_notional_usd = maker_volume_usd + taker_volume_usd
        if "terminal_residual_notional_usd" in raw_rep:
            residual_notional_usd = abs(_num_or_zero(raw_rep.get("terminal_residual_notional_usd")))
        else:
            residual_notional_usd = sum(
                abs(
                    _num_or_zero(
                        a.get("terminal_residual_notional_usd")
                        if "terminal_residual_notional_usd" in a
                        else a.get("position_notional_usd")
                    )
                )
                for a in arm_dicts
            )
        fills = _int_or_zero(raw_rep.get("fills"))
        for arm in arm_dicts:
            sym = _canonical_symbol_key(arm)
            if not sym:
                continue
            a_real = _num_or_zero(arm.get("realized_pnl_usd"))
            a_unreal = _num_or_zero(arm.get("unrealized_pnl_usd"))
            a_mvol = _num_or_zero(arm.get("maker_volume_usd"))
            a_tvol = _num_or_zero(arm.get("taker_volume_usd"))
            a_res = abs(
                _num_or_zero(
                    arm.get("terminal_residual_notional_usd")
                    if "terminal_residual_notional_usd" in arm
                    else arm.get("position_notional_usd")
                )
            )
            units.append(
                {
                    "symbol": sym,
                    "realized_pnl_usd": a_real,
                    "unrealized_pnl_usd": a_unreal,
                    "eq_usd": a_real + a_unreal,
                    "fees_usd": _num_or_zero(arm.get("fees_usd")),
                    "maker_volume_usd": a_mvol,
                    "taker_volume_usd": a_tvol,
                    "traded_notional_usd": a_mvol + a_tvol,
                    "residual_notional_usd": a_res,
                    "fills": _int_or_zero(arm.get("fills")),
                    "shield_cancels": _int_or_zero(arm.get("lead_shield_cancels")),
                    "toxic_in_flight": _int_or_zero(arm.get("cancel_in_flight_toxic_fills")),
                    "defense_transitions": _int_or_zero(arm.get("defense_transitions")),
                    "defense_blocked_entries": _int_or_zero(arm.get("defense_blocked_entries")),
                }
            )

    terminal_drain_verified = raw_rep.get("terminal_drain_verified")
    flat = raw_rep.get("terminal_state_flat")
    if flat is False:
        terminal_drain_verified = False
    elif flat is True and terminal_drain_verified is None:
        terminal_drain_verified = True
    executable_close_cost_usd = _opt_finite_num(raw_rep.get("executable_close_cost_usd"))
    if (
        executable_close_cost_usd is None
        and residual_notional_usd <= 1e-12
        and terminal_drain_verified is True
    ):
        executable_close_cost_usd = 0.0

    return {
        "report_track": report_track,
        "realized_pnl_usd": real,
        "unrealized_pnl_usd": unreal,
        "eq_usd": eq,
        "max_drawdown_usd": dd,
        "fees_usd": fees_usd,
        "funding_pnl_usd": funding_pnl_usd,
        "modeled_hedge_slip_usd": modeled_hedge_slip_usd,
        "maker_volume_usd": maker_volume_usd,
        "taker_volume_usd": taker_volume_usd,
        "traded_notional_usd": traded_notional_usd,
        "residual_notional_usd": residual_notional_usd,
        "executable_close_cost_usd": executable_close_cost_usd,
        "terminal_drain_verified": terminal_drain_verified,
        "unverified_settlement_slots": unverified_settlement_slots,
        "funding_evidence_complete": funding_complete,
        "fills": fills,
        "trades": trades,
        "cancels": _int_or_zero(raw_rep.get("cancels")),
        "cancel_in_flight_toxic_fills": _int_or_zero(raw_rep.get("cancel_in_flight_toxic_fills")),
        "lead_shield_cancels": _int_or_zero(raw_rep.get("lead_shield_cancels")),
        "defense_blocked_entries": _int_or_zero(raw_rep.get("defense_blocked_entries")),
        "units": units,
    }


def track03_capacity_evidence(report: dict[str, Any]) -> dict[str, Any]:
    """Combine portfolio-window quota evidence without crediting unqualified maker turnover."""
    raw_windows = report.get("windows")
    by_window = report.get("by_window")
    if isinstance(raw_windows, list) and raw_windows:
        rows = raw_windows
    elif isinstance(by_window, dict) and by_window:
        rows = list(by_window.values())
    else:
        rows = [report]
    summary = report.get("capacity_summary")
    summary = summary if isinstance(summary, dict) else {}
    capacities = [
        w["capacity"] if isinstance(w, dict) and isinstance(w.get("capacity"), dict) else {}
        for w in rows
    ]
    # An aggregate without per-window detail can carry a verified producer summary.
    explicit_windows = bool(raw_windows) or bool(by_window)
    evidence = capacities if explicit_windows or any(capacities) or not summary else [summary]
    infeasible = False
    quota_verified = True
    prestart_clean = True
    prestart_verified = True
    qualified: list[float] = []
    unverified: list[float] = []
    for cap in evidence:
        flag = cap.get("quota_feasible", cap.get("quota_feasible_all_windows"))
        limit = _opt_finite_num(cap.get("budget_max_weight_per_window"))
        peak = _opt_finite_num(cap.get("peak_1m_budget_weight"))
        minute_budget = cap.get("budget_window_ms", 60_000) == 60_000
        violation = minute_budget and limit is not None and peak is not None and peak > limit
        overflow = _opt_finite_num(cap.get("budget_overflow_dispatches"))
        infeasible |= flag is False or violation or (overflow is not None and overflow > 0)
        quota_verified &= flag is True
        for key in ("orders_before_declared_start", "fills_before_declared_start"):
            count = _opt_finite_num(cap.get(key))
            prestart_verified &= count is not None and count >= 0
            prestart_clean &= count is None or count == 0
        for field, values in (("qualified_maker_volume_usd", qualified), ("unverified_maker_volume_usd", unverified)):
            volume = _opt_finite_num(cap.get(field))
            if volume is not None and volume >= 0:
                values.append(volume)
    # Per-window facts and aggregate contradictions must both survive aggregation.
    if summary:
        infeasible |= (summary.get("quota_feasible_all_windows") is False
                       or bool(summary.get("quota_infeasible_windows"))
                       or (_opt_finite_num(summary.get("budget_overflow_dispatches")) or 0) > 0)
        prestart_clean &= all(
            (_opt_finite_num(summary.get(k)) or 0) == 0
            for k in ("orders_before_declared_start", "fills_before_declared_start")
        )
    quota = False if infeasible else (True if quota_verified else None)
    clean = False if not prestart_clean else (True if prestart_verified else None)
    caps = [c for c in [*evidence, summary] if c.get("portfolio_cap_usd") is not None]
    exposure: bool | None = (
        None if explicit_windows and caps and any(c.get("portfolio_cap_usd") is None for c in evidence)
        else True
    )
    for cap in caps:
        limit = _opt_finite_num(cap["portfolio_cap_usd"])
        admitted = _opt_finite_num(cap.get("peak_admitted_entry_exposure_usd"))
        if limit is None or limit <= 0 or admitted is None or admitted < 0:
            exposure = None
        elif admitted > limit + 1e-9:  # Same tolerance as Track03CapacityTracker::admit.
            exposure = False
            break
    requirements = (quota, clean, exposure)
    return {
        "quota_feasible": quota,
        "prestart_clean": clean,
        "portfolio_cap_feasible": exposure if caps else None,
        "execution_feasible": False if False in requirements else (None if None in requirements else True),
        "qualified_maker_volume_usd": sum(qualified) if len(qualified) == len(evidence) else None,
        "unverified_maker_volume_usd": sum(unverified) if len(unverified) == len(evidence) else None,
    }


def _aggregate_shadow_windows(
    window_reports: list[tuple[str, dict[str, Any]]],
    *,
    initial_capital_usd: float,
    m_cum: int,
    window_meta_by_id: dict[str, dict[str, Any]] | None = None,
    track: str = "3",
) -> dict[str, Any]:
    tot_real = tot_unreal = tot_eq = tot_fees = tot_mvol = tot_tvol = 0.0
    tot_traded = tot_residual = tot_hedge_slip = max_intrawindow_dd = 0.0
    tot_fills = tot_trades = tot_cancels = tot_toxic = tot_shield = tot_def_blk = pos_wins = 0
    tot_unverified_settlement_slots = 0
    unverified_terminal_windows = 0
    unknown_funding_windows = 0
    funding_incomplete = False
    funding_values: list[float | None] = []
    close_cost_values: list[float | None] = []
    by_sym: dict[str, dict[str, Any]] = {}
    by_window_eq: dict[str, float] = {}
    by_window_realized: dict[str, float] = {}
    sanitized_windows: list[dict[str, Any]] = []

    peak_eq = cum_eq = curve_max_dd = 0.0
    worst_win_id = ""
    worst_win_net = float("inf")

    for wid, raw_rep in window_reports:
        rep = _sanitize_summary(raw_rep)
        wm = _extract_shadow_window_metrics(raw_rep, track=track)
        real = wm["realized_pnl_usd"]
        unreal = wm["unrealized_pnl_usd"]
        eq = wm["eq_usd"]
        dd = wm["max_drawdown_usd"]
        tot_real += real
        tot_unreal += unreal
        tot_eq += eq
        tot_fees += wm["fees_usd"]
        tot_hedge_slip += wm["modeled_hedge_slip_usd"]
        tot_mvol += wm["maker_volume_usd"]
        tot_tvol += wm["taker_volume_usd"]
        tot_traded += wm["traded_notional_usd"]
        tot_residual += wm["residual_notional_usd"]
        tot_unverified_settlement_slots += int(wm["unverified_settlement_slots"])
        funding_values.append(wm["funding_pnl_usd"])
        close_cost_values.append(wm["executable_close_cost_usd"])
        funding_incomplete |= wm["funding_evidence_complete"] is False
        if wm["funding_evidence_complete"] is not True:
            unknown_funding_windows += 1
        if wm["terminal_drain_verified"] is False:
            unverified_terminal_windows += 1
        if eq > 0.0:
            pos_wins += 1
        by_window_eq[wid] = round(eq, 4)
        by_window_realized[wid] = round(real, 4)

        win_close_cost = wm["executable_close_cost_usd"]
        win_liq_eq = (eq - win_close_cost) if win_close_cost is not None else eq
        win_funding = wm["funding_pnl_usd"]
        win_funding_drag = min(0.0, win_funding) if win_funding is not None else 0.0
        win_conservative = min(real, eq, win_liq_eq) + win_funding_drag
        cum_eq += win_conservative
        if cum_eq > peak_eq:
            peak_eq = cum_eq
        curve_max_dd = max(curve_max_dd, peak_eq - cum_eq)
        max_intrawindow_dd = max(max_intrawindow_dd, dd)
        if win_conservative < worst_win_net:
            worst_win_net = win_conservative
            worst_win_id = wid

        tot_fills += wm["fills"]
        tot_trades += wm["trades"]
        tot_cancels += wm["cancels"]
        tot_toxic += wm["cancel_in_flight_toxic_fills"]
        tot_shield += wm["lead_shield_cancels"]
        tot_def_blk += wm["defense_blocked_entries"]

        for unit in wm["units"]:
            sym = unit["symbol"]
            sd = by_sym.setdefault(
                sym,
                {
                    "realized_pnl_usd": 0.0,
                    "unrealized_pnl_usd": 0.0,
                    "eq_usd": 0.0,
                    "fees_usd": 0.0,
                    "maker_volume_usd": 0.0,
                    "taker_volume_usd": 0.0,
                    "traded_notional_usd": 0.0,
                    "residual_notional_usd": 0.0,
                    "fills": 0,
                    "trades": 0,
                    "shield_cancels": 0,
                    "toxic_in_flight": 0,
                    "defense_transitions": 0,
                    "defense_blocked_entries": 0,
                },
            )
            sd["realized_pnl_usd"] += unit["realized_pnl_usd"]
            sd["unrealized_pnl_usd"] += unit["unrealized_pnl_usd"]
            sd["eq_usd"] += unit["eq_usd"]
            sd["fees_usd"] += unit["fees_usd"]
            sd["maker_volume_usd"] += unit["maker_volume_usd"]
            sd["taker_volume_usd"] += unit["taker_volume_usd"]
            sd["traded_notional_usd"] += unit["traded_notional_usd"]
            sd["residual_notional_usd"] += unit["residual_notional_usd"]
            sd["fills"] += unit.get("fills", 0)
            sd["trades"] += unit.get("trades", 0)
            sd["shield_cancels"] += unit.get("shield_cancels", 0)
            sd["toxic_in_flight"] += unit.get("toxic_in_flight", 0)
            sd["defense_transitions"] += unit.get("defense_transitions", 0)
            sd["defense_blocked_entries"] += unit.get("defense_blocked_entries", 0)

        prov = _window_provenance(window_meta_by_id.get(wid) if window_meta_by_id else None)
        if isinstance(rep, dict):
            sanitized_windows.append({"window_id": wid, **rep, **prov})
        else:
            sanitized_windows.append({"window_id": wid, "report": rep, **prov})

    funding_required_but_missing = track == "2" and unknown_funding_windows > 0
    funding_coverage = False if funding_incomplete or funding_required_but_missing else (
        None if unknown_funding_windows else True
    )
    tot_funding: float | None = (
        round(sum(v for v in funding_values if v is not None), 6)
        if (funding_values and not unknown_funding_windows and not tot_unverified_settlement_slots
            and all(v is not None for v in funding_values))
        else None
    )
    known_close_cost_usd = round(sum(v for v in close_cost_values if v is not None), 6)
    unknown_close_cost_windows = sum(1 for v in close_cost_values if v is None)
    tot_close_cost: float | None = (
        known_close_cost_usd
        if (close_cost_values and unknown_close_cost_windows == 0)
        else None
    )
    tot_liq_eq: float | None = (
        round(tot_eq - tot_close_cost, 6) if tot_close_cost is not None else None
    )
    tot_liq_upper_bound = round(tot_eq - known_close_cost_usd, 6)
    liq_upper_bound_be_bps = (
        (tot_liq_upper_bound * 1e4 / tot_traded) if tot_traded > 0.0 else 0.0
    )

    known_funding_net_usd = round(sum(v for v in funding_values if v is not None), 6)
    funding_drag_usd = min(0.0, known_funding_net_usd)
    real_025 = tot_real + funding_drag_usd - tot_traded * 0.25e-4
    eq_025 = tot_eq + funding_drag_usd - tot_traded * 0.25e-4
    liq_025: float | None = (
        (tot_liq_eq + funding_drag_usd - tot_traded * 0.25e-4) if tot_liq_eq is not None else None
    )
    wear_usd_per_m = (-(tot_real + funding_drag_usd) / (tot_traded / 1e6)) if tot_traded > 0.0 else 0.0
    realized_be_bps = ((tot_real + funding_drag_usd) * 1e4 / tot_traded) if tot_traded > 0.0 else 0.0
    equity_be_bps = ((tot_eq + funding_drag_usd) * 1e4 / tot_traded) if tot_traded > 0.0 else 0.0
    liquidatable_be_bps: float | None = (
        ((tot_liq_eq + funding_drag_usd) * 1e4 / tot_traded)
        if (tot_liq_eq is not None and tot_traded > 0.0)
        else None
    )
    liq_upper_bound_be_bps_after_funding = (
        ((tot_liq_upper_bound + funding_drag_usd) * 1e4 / tot_traded) if tot_traded > 0.0 else 0.0
    )
    be_candidates = [realized_be_bps, equity_be_bps, liq_upper_bound_be_bps, liq_upper_bound_be_bps_after_funding]
    if liquidatable_be_bps is not None:
        be_candidates.append(liquidatable_be_bps)
    be_bps = min(be_candidates)
    effective_max_dd = max(curve_max_dd, max_intrawindow_dd)

    sorted_syms = sorted(by_sym.items(), key=lambda kv: kv[1]["eq_usd"], reverse=True)
    top1_sym, top1_eq = (sorted_syms[0][0], float(sorted_syms[0][1]["eq_usd"])) if sorted_syms else ("", 0.0)
    top1_share = (top1_eq / tot_eq) if (tot_eq > 0.0 and sorted_syms) else (1.0 if sorted_syms else 0.0)
    ex_top1_net = tot_eq - top1_eq if sorted_syms else tot_eq
    top2_eq = float(sorted_syms[1][1]["eq_usd"]) if len(sorted_syms) >= 2 else 0.0
    ex_top2_net = tot_eq - top1_eq - top2_eq

    sorted_real_syms = sorted(by_sym.items(), key=lambda kv: kv[1]["realized_pnl_usd"], reverse=True)
    real_top1 = float(sorted_real_syms[0][1]["realized_pnl_usd"]) if sorted_real_syms else 0.0
    real_top1_share = (
        (real_top1 / tot_real)
        if (tot_real > 0.0 and sorted_real_syms)
        else (1.0 if sorted_real_syms else 0.0)
    )
    real_ex_top1_net = tot_real - real_top1 if sorted_real_syms else tot_real
    real_top2 = float(sorted_real_syms[1][1]["realized_pnl_usd"]) if len(sorted_real_syms) >= 2 else 0.0
    real_ex_top2_net = tot_real - real_top1 - real_top2

    if len(by_sym) < 2:
        loso_evaluated = False
        loso_passed: bool | None = None
        loso_status = "NOT_EVALUATED"
        loso_reason: str | None = "insufficient_symbols_for_loso (need >= 2)"
    else:
        loso_evaluated = True
        loso_reason = None
        eq_ok = (tot_eq > 0.0) and (top1_share <= 0.50 + 1e-12) and (ex_top1_net > 0.0)
        real_ok = (tot_real > 0.0) and (real_top1_share <= 0.50 + 1e-12) and (real_ex_top1_net > 0.0)
        if len(by_sym) >= 3:
            eq_ok = eq_ok and (ex_top2_net > 0.0)
            real_ok = real_ok and (real_ex_top2_net > 0.0)
        loso_passed = eq_ok and real_ok
        loso_status = "SURVIVED" if loso_passed else "BREAKER_KILLED"

    max_window_loss = 0.15 * float(initial_capital_usd)
    max_drawdown = 0.25 * float(initial_capital_usd)
    worst_passed = (worst_win_net >= -max_window_loss) and (effective_max_dd <= max_drawdown)
    cost_killed = (
        (tot_traded <= 0.0)
        or (realized_be_bps < 0.25 - 1e-12)
        or (equity_be_bps < 0.25 - 1e-12)
        or (liquidatable_be_bps is not None and liquidatable_be_bps < 0.25 - 1e-12)
        or (unknown_close_cost_windows > 0 and liq_upper_bound_be_bps_after_funding < 0.25 - 1e-12)
    )
    if cost_killed:
        cost_passed: bool | None = False
        cost_status = "BREAKER_KILLED"
    elif unknown_close_cost_windows > 0 or funding_coverage is False:
        cost_passed = None
        cost_status = "NOT_EVALUATED"
    else:
        cost_passed = True
        cost_status = "SURVIVED"

    sweep_rows = []
    for bps in _COST_SWEEP_BPS:
        extra_cost = tot_traded * (bps * 1e-4)
        real_after = tot_real - extra_cost
        eq_after = tot_eq - extra_cost
        liq_after = (tot_liq_eq - extra_cost) if tot_liq_eq is not None else None
        liq_upper_after = tot_liq_upper_bound - extra_cost
        sweep_rows.append(
            {
                "extra_bps": bps,
                "extra_cost_usd": round(extra_cost, 6),
                "net_cash_usd": round(real_after, 6),
                "net_terminal_equity_usd": round(eq_after, 6),
                "net_liquidatable_equity_usd": (
                    round(liq_after, 6) if liq_after is not None else None
                ),
                "net_liquidatable_equity_upper_bound_usd": round(liq_upper_after, 6),
                "positive": (real_after > 0.0)
                and (eq_after > 0.0)
                and (liq_upper_after > 0.0)
                and (liq_after > 0.0 if liq_after is not None else None),
            }
        )

    loso_metrics: dict[str, Any] = {
        "symbol_count": len(by_sym),
        "top1_symbol": top1_sym,
        "top1_share": round(top1_share, 6),
        "ex_top1_net_usd": round(ex_top1_net, 6),
        "ex_top2_net_usd": round(ex_top2_net, 6),
        "realized_top1_share": round(real_top1_share, 6),
        "realized_ex_top1_net_usd": round(real_ex_top1_net, 6),
        "realized_ex_top2_net_usd": round(real_ex_top2_net, 6),
    }
    if loso_reason is not None:
        loso_metrics["reason"] = loso_reason

    worst_metrics: dict[str, Any] = {
        "windows": len(window_reports),
        "worst_window_id": worst_win_id,
        "worst_window_net_usd": round(worst_win_net, 6),
        "curve_max_drawdown_usd": round(curve_max_dd, 6),
        "max_intrawindow_drawdown_usd": round(max_intrawindow_dd, 6),
        "effective_max_drawdown_usd": round(effective_max_dd, 6),
        "max_single_window_loss_limit_usd": round(max_window_loss, 6),
        "max_drawdown_limit_usd": round(max_drawdown, 6),
        "unverified_settlement_slots": tot_unverified_settlement_slots,
        "funding_evidence_complete": funding_coverage,
    }
    capacity = track03_capacity_evidence({"windows": [rep for _, rep in window_reports]}) if track == "3" else None
    if capacity is not None:
        worst_metrics["capacity_evidence"] = capacity
    if not worst_passed:
        worst_status = "BREAKER_KILLED"
        worst_evaluated = True
        worst_passed_flag: bool | None = False
    elif unverified_terminal_windows:
        worst_status = "NOT_EVALUATED"
        worst_evaluated = False
        worst_passed_flag = None
        worst_metrics["unverified_terminal_windows"] = unverified_terminal_windows
    elif capacity is not None and capacity["execution_feasible"] is not True:
        worst_status = "NOT_EVALUATED"
        worst_evaluated = False
        worst_passed_flag = None
        worst_metrics["reason"] = "execution_capacity_unverified_or_infeasible"
    elif funding_coverage is False:
        worst_status = "NOT_EVALUATED"
        worst_evaluated = False
        worst_passed_flag = None
        worst_metrics["reason"] = "unverified_funding_settlement_slots"
    else:
        worst_status = "SURVIVED"
        worst_evaluated = True
        worst_passed_flag = True

    attacks = {
        "attack_1_loso": {
            "status": loso_status,
            "evaluated": loso_evaluated,
            "passed": loso_passed,
            "metrics": loso_metrics,
        },
        "attack_3_worst_window": {
            "status": worst_status,
            "evaluated": worst_evaluated,
            "passed": worst_passed_flag,
            "metrics": worst_metrics,
        },
        "attack_4_cost_sweep": {
            "status": cost_status,
            "evaluated": cost_passed is not None,
            "passed": cost_passed,
            "metrics": {
                "total_realized_usd": round(tot_real, 6),
                "total_unrealized_usd": round(tot_unreal, 6),
                "total_net_usd": round(tot_eq, 6),
                "total_liquidatable_equity_usd": tot_liq_eq,
                "liquidatable_equity_upper_bound_usd": tot_liq_upper_bound,
                "total_fees_usd": round(tot_fees, 6),
                "total_funding_pnl_usd": tot_funding,
                "total_executable_close_cost_usd": tot_close_cost,
                "known_executable_close_cost_usd": known_close_cost_usd,
                "unknown_close_cost_windows": unknown_close_cost_windows,
                "total_residual_notional_usd": round(tot_residual, 4),
                "total_traded_notional_usd": round(tot_traded, 2),
                "realized_breakeven_extra_bps": round(realized_be_bps, 6),
                "equity_breakeven_extra_bps": round(equity_be_bps, 6),
                "liquidatable_breakeven_extra_bps": (
                    round(liquidatable_be_bps, 6) if liquidatable_be_bps is not None else None
                ),
                "liquidatable_upper_bound_breakeven_extra_bps": round(liq_upper_bound_be_bps, 6),
                "breakeven_extra_bps": round(be_bps, 6),
                "required_min_extra_bps": 0.25,
                "sweep": sweep_rows,
            },
        },
    }
    killed = [name for name, a in attacks.items() if a["status"] == "BREAKER_KILLED"]
    not_evaluated = [name for name, a in attacks.items() if a["status"] == "NOT_EVALUATED"]
    breaker_verdict = (
        "BREAKER_KILLED"
        if killed
        else ("INCOMPLETE_DIAGNOSTIC" if not_evaluated else "SURVIVED")
    )
    win_rate = round(pos_wins / len(window_reports), 6) if window_reports else 0.0
    out: dict[str, Any] = {
        "multi_window": True,
        "aggregation_kind": "independent_window_aggregate",
        "continuous_session": False,
        "track": track,
        "report_track": _EXPECTED_REPORT_TRACK[track],
        "evaluation_scope": "gateway_3check_diagnostic",
        "full_five_attack_breaker_run": False,
        "research_admission_verdict": "NOT_EVALUATED_BY_GATEWAY",
        "capital_source": "config_verified",
        "verified_capital_usd": initial_capital_usd,
        "boundary_note": _MULTI_WINDOW_BOUNDARY_NOTE,
        "window_count": len(window_reports),
        "positive_windows": pos_wins,
        "window_win_rate": win_rate,
        "m_cum": m_cum,
        "initial_capital_usd": initial_capital_usd,
        "total_realized_usd": round(tot_real, 4),
        "total_unrealized_usd": round(tot_unreal, 4),
        "total_eq_usd": round(tot_eq, 4),
        "total_liquidatable_equity_usd": (
            round(tot_liq_eq, 4) if tot_liq_eq is not None else None
        ),
        "liquidatable_equity_upper_bound_usd": round(tot_liq_upper_bound, 4),
        "total_fees_usd": round(tot_fees, 4),
        "total_funding_pnl_usd": tot_funding,
        "known_funding_subtotal_usd": known_funding_net_usd if any(v is not None for v in funding_values) else None,
        "unverified_funding_windows": unknown_funding_windows,
        "unverified_settlement_slots": tot_unverified_settlement_slots,
        "funding_evidence_complete": funding_coverage,
        "total_executable_close_cost_usd": tot_close_cost,
        "known_executable_close_cost_usd": round(known_close_cost_usd, 4),
        "unknown_close_cost_windows": unknown_close_cost_windows,
        "total_residual_notional_usd": round(tot_residual, 4),
        "liquidatable_upper_bound_breakeven_extra_bps": round(liq_upper_bound_be_bps, 4),
        "total_maker_volume_usd": round(tot_mvol, 2),
        "total_taker_volume_usd": round(tot_tvol, 2),
        "total_double_sided_volume_usd": round(tot_traded, 2),
        "total_traded_notional_usd": round(tot_traded, 2),
        "wear_usd_per_m": round(wear_usd_per_m, 4),
        "realized_breakeven_extra_bps": round(realized_be_bps, 4),
        "equity_breakeven_extra_bps": round(equity_be_bps, 4),
        "liquidatable_breakeven_extra_bps": (
            round(liquidatable_be_bps, 4) if liquidatable_be_bps is not None else None
        ),
        "breakeven_extra_bps": round(be_bps, 4),
        "realized_plus_025bp_usd": round(real_025, 4),
        "eq_plus_025bp_usd": round(eq_025, 4),
        "liquidatable_plus_025bp_usd": (
            round(liq_025, 4) if liq_025 is not None else None
        ),
        "fills": tot_fills,
        "cancels": tot_cancels,
        "lead_shield_cancels": tot_shield,
        "cancel_in_flight_toxic_fills": tot_toxic,
        "defense_blocked_entries": tot_def_blk,
        "max_window_drawdown_usd": round(max_intrawindow_dd, 4),
        "curve_max_drawdown_usd": round(curve_max_dd, 4),
        "top1_symbol": top1_sym,
        "top1_pnl_share": round(top1_share, 4),
        "by_window_eq_usd": by_window_eq,
        "by_window_realized_usd": by_window_realized,
        "by_symbol": {
            k: {sk: round(sv, 4) if isinstance(sv, float) else sv for sk, sv in sd.items()}
            for k, sd in sorted(by_sym.items())
        },
        "windows": sanitized_windows,
        "breaker": {
            "verdict": breaker_verdict,
            "scope": "gateway_3check_diagnostic",
            "checks_implemented": [
                "attack_1_loso",
                "attack_3_worst_window",
                "attack_4_cost_sweep",
            ],
            "checks_not_run_by_gateway": [
                "attack_2_param_neighborhood",
                "attack_5_latency_degradation",
            ],
            "killed_attacks": killed,
            "not_evaluated_attacks": not_evaluated,
            "attacks": attacks,
        },
    }
    if capacity is not None:
        out["capacity_evidence"] = capacity
    if track == "1":
        out["trades"] = tot_trades
    elif track == "2":
        out["total_modeled_hedge_slip_usd"] = round(tot_hedge_slip, 4)
    return out


def _resolve_manifest_in_root(
    prereg_manifest: Path,
    root: Path,
    *,
    reject_group_world_writable: bool = False,
) -> Path:
    resolved_root = root.resolve(strict=True)
    candidate = prereg_manifest if prereg_manifest.is_absolute() else (resolved_root / prereg_manifest)
    resolved_manifest = candidate.resolve(strict=True)
    if not resolved_manifest.is_relative_to(resolved_root):
        raise ValueError(
            f"prereg-manifest escapes allowed root {resolved_root}: {prereg_manifest}"
        )
    if not resolved_manifest.is_file():
        raise FileNotFoundError(f"prereg manifest not found: {prereg_manifest}")
    if reject_group_world_writable:
        mode = os.stat(resolved_manifest).st_mode
        if (mode & 0o022) != 0:
            raise PermissionError(
                f"prereg manifest must not be group/world-writable (mode={oct(mode & 0o777)}): {resolved_manifest}"
            )
    return resolved_manifest


def _resolve_manifest_in_repo(prereg_manifest: Path, repo_root: Path) -> Path:
    return _resolve_manifest_in_root(prereg_manifest, repo_root)


def _extract_manifest_min_m_cum(resolved_manifest: Path, *, required: bool) -> int | None:
    """Read signed prereg `min_m_cum_trials` floor so production eval never depends on `.agent-state`."""
    try:
        raw = json.loads(resolved_manifest.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        if required:
            raise ValueError(
                f"malformed prereg manifest JSON at {resolved_manifest}: {exc}"
            ) from exc
        return None
    if not isinstance(raw, dict):
        if required:
            raise ValueError(f"prereg manifest must be a JSON object: {resolved_manifest}")
        return None
    if "min_m_cum_trials" not in raw:
        if required:
            raise ValueError(
                f"prereg manifest missing positive integer 'min_m_cum_trials': {resolved_manifest}"
            )
        return None
    val = raw.get("min_m_cum_trials")
    if not isinstance(val, int) or isinstance(val, bool) or val <= 0:
        raise ValueError(
            f"prereg manifest 'min_m_cum_trials' must be positive int, got {val!r}"
        )
    return val


_MAX_INVENTORY_FILE_BYTES = 64 * 1024 * 1024


def _strict_json_object_pairs(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    out = dict(pairs)
    if len(out) != len(pairs):
        raise ValueError("duplicate JSON object key in trial history")
    return out


def _trial_record_fingerprint(value: Any) -> str:
    canonical = json.dumps(
        value,
        sort_keys=True,
        ensure_ascii=False,
        allow_nan=False,
        separators=(",", ":"),
    )
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def _iter_strict_ndjson_rows(handle: Any, label: str) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    handle.seek(0)
    for line_no, raw in enumerate(handle, start=1):
        if not raw.strip():
            continue
        if not raw.endswith("\n"):
            raise RuntimeError(f"truncated non-newline-terminated {label} at line {line_no}")
        try:
            item = json.loads(raw, object_pairs_hook=_strict_json_object_pairs)
        except ValueError as exc:
            raise RuntimeError(f"malformed {label} JSON at line {line_no}: {exc}") from exc
        if not isinstance(item, dict):
            raise RuntimeError(f"non-object {label} row at line {line_no}")
        rows.append(item)
    return rows


def _open_regular_nofollow(path: Path, label: str) -> tuple[int, os.stat_result]:
    try:
        linfo = os.lstat(path)
    except OSError as exc:
        raise RuntimeError(f"cannot stat {label} '{path.name}': {exc}") from exc
    if stat.S_ISLNK(linfo.st_mode):
        raise ValueError(f"refusing symlinked {label}: {path.name}")
    if not stat.S_ISREG(linfo.st_mode):
        raise ValueError(f"{label} is not a regular file: {path.name}")
    flags = (
        os.O_RDONLY
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
    )
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise RuntimeError(f"cannot open {label} '{path.name}': {exc}") from exc
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"{label} is not a regular file: {path.name}")
        if info.st_size > _MAX_INVENTORY_FILE_BYTES:
            raise ValueError(
                f"{label} '{path.name}' exceeds maximum size ({info.st_size} > {_MAX_INVENTORY_FILE_BYTES})"
            )
    except Exception:
        os.close(fd)
        raise
    return fd, info


def _audit_trial_journal(journal_path: Path, inventory_path: Path) -> dict[str, Any]:
    """Pure-stdlib crash-safe replay of `quant_trial_ledger.py` journal + inventory."""
    import fcntl

    j_fd, j_info = _open_regular_nofollow(journal_path, "trial journal")
    if j_info.st_nlink != 1:
        os.close(j_fd)
        raise RuntimeError(f"trial journal '{journal_path.name}' must not be hard-linked")

    def _require(cond: bool, msg: str) -> None:
        if not cond:
            raise RuntimeError(f"inconsistent trial ledger ({journal_path.name}): {msg}")

    with os.fdopen(j_fd, "r", encoding="utf-8") as j_handle:
        fcntl.flock(j_handle.fileno(), fcntl.LOCK_SH)
        batches: dict[str, int] = {}
        attempts: dict[str, dict[str, Any]] = {}
        last_event: dict[str, str] = {}
        disclosed: dict[str, dict[str, Any]] = {}
        total = 0
        historical = 0

        for row in _iter_strict_ndjson_rows(j_handle, "trial journal"):
            _require({"attempt_id", "event"} <= row.keys(), "missing attempt_id/event")
            key, event = row["attempt_id"], row["event"]
            _require(isinstance(key, str) and isinstance(event, str), "invalid attempt_id/event")
            if event == "RESERVED":
                _require(key not in attempts, f"duplicate RESERVED for {key}")
                _require(
                    {"batch_sha256", "trial_count", "legacy_rows", "declared_floor"} <= row.keys(),
                    "RESERVED missing required fields",
                )
                name = row["batch_sha256"]
                n = row["trial_count"]
                legacy = row["legacy_rows"]
                declared = row.get("declared_floor")
                _require(
                    isinstance(name, str) and bool(_HEX64_RE.match(name)),
                    "invalid batch_sha256 digest",
                )
                sel = row.get("selection_sha256")
                if sel is not None:
                    _require(
                        isinstance(sel, str) and bool(_HEX64_RE.match(sel)),
                        "invalid selection_sha256 digest",
                    )
                _require(type(n) is int and n > 0, "invalid trial_count")
                _require(type(legacy) is int and legacy >= historical, "legacy_rows regressed")
                _require(
                    declared is None or (type(declared) is int and declared > 0),
                    "invalid declared_floor",
                )
                extra = 0 if name in batches else n
                _require(
                    batches.setdefault(name, n) == n and row.get("new_trials") == extra,
                    "batch trial_count or new_trials mismatch",
                )
                legacy_floor = row.get("legacy_floor", 0)
                _require(type(legacy_floor) is int and legacy_floor >= 0, "invalid legacy_floor")
                total = max(max(total + legacy - historical, legacy_floor) + extra, declared or 0)
                _require(row.get("cumulative_trials") == total, "cumulative_trials mismatch")
                historical = legacy
                attempts[key] = row
            elif event == "DISCLOSURE":
                _require(last_event.get(key) == "RESERVED", "DISCLOSURE without RESERVED")
                _require(
                    all(
                        isinstance(row.get(k), str) and bool(_HEX64_RE.match(row[k]))
                        for k in ("manifest_sha256", "record_sha256", "evidence_sha256")
                    ),
                    "DISCLOSURE missing 64-char hex sha256 digests",
                )
                disclosed[key] = row
            elif event == "PUBLISHED":
                _require(last_event.get(key) == "DISCLOSURE", "PUBLISHED without DISCLOSURE")
            else:
                _require(
                    event == "FAILED" and last_event.get(key) in ("RESERVED", "DISCLOSURE"),
                    f"invalid transition to {event!r}",
                )
            last_event[key] = event

        legacy_count = 0
        historical_floor = 0
        total_inventory_rows = 0
        recorded: set[str] = set()
        if inventory_path.exists() or inventory_path.is_symlink():
            i_fd, _ = _open_regular_nofollow(inventory_path, "methodology inventory")
            with os.fdopen(i_fd, "r", encoding="utf-8") as i_handle:
                fcntl.flock(i_handle.fileno(), fcntl.LOCK_SH)
                for item in _iter_strict_ndjson_rows(i_handle, "methodology inventory"):
                    total_inventory_rows += 1
                    if "trial_accounting" not in item:
                        legacy_count += 1
                        prior_floor = item.get("m_cum_effective")
                        if prior_floor is not None:
                            _require(
                                type(prior_floor) in (int, float)
                                and math.isfinite(prior_floor)
                                and prior_floor >= 0,
                                "invalid m_cum_effective in legacy inventory row",
                            )
                            historical_floor = max(historical_floor, math.ceil(prior_floor))
                        continue
                    receipt = item["trial_accounting"]
                    _require(isinstance(receipt, dict) and "attempt_id" in receipt, "bad trial_accounting")
                    key = receipt["attempt_id"]
                    _require(
                        isinstance(key, str) and key in disclosed and key not in recorded,
                        "unknown or duplicate attempt_id in inventory",
                    )
                    _require(
                        item.get("evidence_sha256") == disclosed[key]["evidence_sha256"],
                        "evidence_sha256 mismatch against DISCLOSURE",
                    )
                    _require(
                        disclosed[key].get("record_sha256") == _trial_record_fingerprint(item),
                        "record_sha256 mismatch against DISCLOSURE",
                    )
                    expected_receipt = {
                        k: v for k, v in attempts[key].items() if k not in {"event", "time_utc"}
                    }
                    _require(receipt == expected_receipt, "trial_accounting differs from RESERVED")
                    recorded.add(key)

        _require(
            all(k in recorded for k, state in last_event.items() if state == "PUBLISHED"),
            "PUBLISHED attempt missing from inventory",
        )
        _require(legacy_count >= historical, "legacy inventory rows truncated")
        _require(bool(batches), "empty trial journal")
        prior = max(total + legacy_count - historical, historical_floor)
        published_count = sum(1 for state in last_event.values() if state == "PUBLISHED")
        unfinished_count = sum(1 for state in last_event.values() if state in ("RESERVED", "DISCLOSURE"))
        return {
            "source": "quant_trial_ledger",
            "min_m_cum_trials": prior,
            "distinct_batches": len(batches),
            "published_attempts": published_count,
            "unfinished_attempts": unfinished_count,
            "legacy_rows": legacy_count,
            "legacy_floor": historical_floor,
            "inventory_rows": total_inventory_rows,
        }


def _resolve_methodology_trial_budget(inventory_path: Path) -> tuple[int, dict[str, Any]]:
    """Compute cumulative research trial count honoring crash-safe `.trials.ndjson` journals and
    historical `m_cum_effective` floors."""
    import fcntl

    journal_path = inventory_path.with_name(inventory_path.name + ".trials.ndjson")
    if inventory_path.is_symlink():
        raise ValueError(f"refusing symlinked methodology inventory: {inventory_path.name}")
    if journal_path.is_symlink():
        raise ValueError(f"refusing symlinked trial journal: {journal_path.name}")

    if journal_path.exists():
        audit = _audit_trial_journal(journal_path, inventory_path)
        effective = max(int(audit["min_m_cum_trials"]), int(audit["inventory_rows"]))
        return effective, audit

    if not inventory_path.exists():
        return 0, {
            "source": "manifest_only",
            "inventory_rows": 0,
            "legacy_floor": 0,
        }

    i_fd, _ = _open_regular_nofollow(inventory_path, "methodology inventory")
    row_count = 0
    legacy_floor = 0
    with os.fdopen(i_fd, "r", encoding="utf-8") as handle:
        fcntl.flock(handle.fileno(), fcntl.LOCK_SH)
        for rec in _iter_strict_ndjson_rows(handle, "methodology inventory"):
            if "trial_accounting" in rec:
                raise RuntimeError(
                    f"methodology inventory '{inventory_path.name}' contains trial_accounting rows "
                    f"but companion trial journal '{journal_path.name}' is missing"
                )
            row_count += 1
            prior_floor = rec.get("m_cum_effective")
            if prior_floor is not None:
                if not (
                    type(prior_floor) in (int, float)
                    and math.isfinite(prior_floor)
                    and prior_floor >= 0
                ):
                    raise RuntimeError(
                        f"invalid m_cum_effective in methodology inventory '{inventory_path.name}': {prior_floor!r}"
                    )
                legacy_floor = max(legacy_floor, math.ceil(prior_floor))
    effective = max(row_count, legacy_floor)
    return effective, {
        "source": "inventory_ndjson",
        "inventory_rows": row_count,
        "legacy_floor": legacy_floor,
    }


def _count_methodology_trials(inventory_path: Path) -> int:
    effective, _ = _resolve_methodology_trial_budget(inventory_path)
    return effective


def _ledger_has_manifest(ledger_path: Path, manifest_sha256: str) -> bool:
    if not ledger_path.exists():
        return False
    for line_no, raw in enumerate(ledger_path.read_text(encoding="utf-8").splitlines(), start=1):
        stripped = raw.strip()
        if not stripped:
            continue
        try:
            rec = json.loads(stripped)
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"corrupt blind-eval ledger {ledger_path}:{line_no}: {exc}") from exc
        if rec.get("manifest_sha256") == manifest_sha256:
            return True
    return False


def _write_all(fd: int, payload: bytes) -> None:
    view = memoryview(payload)
    while view:
        written = os.write(fd, view)
        if written <= 0:
            raise OSError("short write to blind-eval ledger")
        view = view[written:]


def _reserve_attempt(ledger_path: Path, manifest_sha256: str) -> Path:
    """Keep an interrupted attempt consumed even when it has no final receipt."""
    pending = ledger_path.with_name(f"{ledger_path.name}.{manifest_sha256}.pending")
    try:
        fd = os.open(pending, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    except FileExistsError as exc:
        raise RuntimeError(f"single-shot violation: unfinished attempt for {manifest_sha256}") from exc
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
    directory = os.open(ledger_path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
    return pending


def run_blind_eval_gateway(
    *,
    prereg_manifest: Path,
    expected_manifest_sha256: str,
    evaluator: str = "cross_venue",
    ledger_path: Path = PRODUCTION_LEDGER_PATH,
    runs_root: Path = PRODUCTION_RUNS_ROOT,
    eval_command: Sequence[str] | None = None,
    repo_root: Path | None = None,
    inventory_path: Path | None = None,
    skip_git_clean_check: bool = False,
    release_json_path: Path | None = None,
    prereg_dir: Path | None = None,
    allowed_data_roots: Sequence[Path] | None = None,
) -> dict[str, Any]:
    """Verify integrity/single-shot gates, execute blind eval, and emit sanitized verdict."""
    import fcntl

    expected = expected_manifest_sha256.strip().lower()
    if not _HEX64_RE.match(expected):
        raise ValueError("expected-manifest-sha256 must be 64 lowercase hex chars")

    effective_repo = _default_repo_root() if repo_root is None else repo_root
    production_mode = (release_json_path is not None) or (
        repo_root is None and not (effective_repo / ".git").exists()
    )
    if prereg_dir is not None:
        prereg_root = prereg_dir
    elif production_mode:
        prereg_root = PRODUCTION_PREREG_DIR
    else:
        prereg_root = effective_repo

    resolved_manifest = _resolve_manifest_in_root(
        prereg_manifest,
        prereg_root,
        reject_group_world_writable=production_mode,
    )
    if allowed_data_roots is not None:
        cfg_roots: tuple[Path, ...] = (prereg_root, *allowed_data_roots)
        tape_roots: tuple[Path, ...] = tuple(allowed_data_roots)
    elif production_mode:
        cfg_roots = (prereg_root, PRODUCTION_VAULT_DIR)
        tape_roots = (PRODUCTION_VAULT_DIR, prereg_root)
    else:
        cfg_roots = (prereg_root, effective_repo)
        tape_roots = (effective_repo, prereg_root)
    reject_writable = (prereg_root,) if production_mode else ()

    multi_window_mode = False
    initial_capital_usd = 400.0
    window_specs: list[dict[str, Any]] = []
    cross_venue_provenance: dict[str, Any] | None = None
    if eval_command is None:
        base_cmd = ALLOWED_EVALUATORS.get(evaluator)
        if base_cmd is None:
            raise ValueError(f"unsupported evaluator: {evaluator!r}")
        if evaluator == "track01_track02_shadow":
            try:
                manifest_obj = json.loads(resolved_manifest.read_text(encoding="utf-8"))
            except json.JSONDecodeError as exc:
                raise ValueError(
                    f"malformed track01_track02_shadow prereg manifest {resolved_manifest}: {exc}"
                ) from exc
            if not isinstance(manifest_obj, dict):
                raise ValueError(
                    f"track01_track02_shadow prereg manifest must be a JSON object: {resolved_manifest}"
                )
            window_specs, multi_window_mode, initial_capital_usd = _parse_shadow_manifest(
                manifest_obj,
                resolved_manifest,
                base_cmd,
                prereg_root=prereg_root,
                config_roots=cfg_roots,
                tape_roots=tape_roots,
                reject_writable_roots=reject_writable,
                require_evaluator_sha256=production_mode,
            )
            cmd = window_specs[0]["cmd"]
        else:
            if production_mode or resolved_manifest.suffix.lower() == ".json":
                try:
                    manifest_obj = json.loads(resolved_manifest.read_text(encoding="utf-8"))
                except json.JSONDecodeError as exc:
                    if production_mode:
                        raise ValueError(
                            f"malformed {evaluator} prereg manifest {resolved_manifest}: {exc}"
                        ) from exc
                    manifest_obj = None
                if isinstance(manifest_obj, dict):
                    raw_bin = Path(base_cmd[0])
                    eval_bin = raw_bin if raw_bin.is_absolute() else (effective_repo / raw_bin)
                    _verify_manifest_evaluator_sha256(
                        manifest_obj,
                        resolved_manifest,
                        eval_bin,
                        require_evaluator_sha256=production_mode,
                    )
                    if evaluator == "cross_venue":
                        cross_venue_provenance = _verify_cross_venue_manifest(
                            manifest_obj,
                            resolved_manifest,
                            prereg_root=prereg_root,
                            config_roots=cfg_roots,
                            tape_roots=tape_roots,
                            reject_writable_roots=reject_writable,
                            require_hashes=production_mode,
                        )
            cmd = [*base_cmd, str(resolved_manifest)]
    else:
        cmd = list(eval_command)
        if not cmd:
            raise ValueError("eval command must not be empty")

    release_meta: dict[str, str] | None = None
    if production_mode:
        effective_release_json = (
            PRODUCTION_RELEASE_JSON if release_json_path is None else release_json_path
        )
        release_meta = _validate_release_json(effective_release_json)
    elif not skip_git_clean_check:
        _verify_git_clean(effective_repo)

    actual_sha = _sha256_file(resolved_manifest)
    if actual_sha != expected:
        raise RuntimeError(
            f"manifest SHA-256 mismatch: expected={expected} actual={actual_sha}"
        )

    manifest_min_m_cum = _extract_manifest_min_m_cum(resolved_manifest, required=production_mode)
    effective_inventory = (
        effective_repo.resolve(strict=False) / DEFAULT_INVENTORY_REL
        if inventory_path is None
        else inventory_path
    )
    file_m_cum, trial_budget_meta = _resolve_methodology_trial_budget(effective_inventory)
    m_cum = max(manifest_min_m_cum or 0, file_m_cum)
    if production_mode and m_cum <= 0:
        raise RuntimeError(
            f"methodology trial floor has m_cum={m_cum} (expected > 0) for {resolved_manifest}"
        )

    ledger_path.parent.mkdir(parents=True, exist_ok=True)
    lock_fd = os.open(ledger_path, os.O_CREAT | os.O_RDWR | os.O_APPEND, 0o600)
    try:
        os.fchmod(lock_fd, 0o600)
        fcntl.flock(lock_fd, fcntl.LOCK_EX)

        if _ledger_has_manifest(ledger_path, actual_sha):
            raise RuntimeError(
                f"single-shot violation: manifest {actual_sha} already executed in {ledger_path}"
            )

        runs_root.mkdir(parents=True, exist_ok=True)
        os.chmod(runs_root, 0o700)
        run_dir = runs_root.resolve(strict=True) / str(uuid.uuid4())
        os.mkdir(run_dir, 0o700)
        os.chmod(run_dir, 0o700)

        try:
            child_env = {
                "PATH": CLEAN_CHILD_PATH,
                "LD_LIBRARY_PATH": PRODUCTION_LIB_DIR,
                "ALEPH_ALLOW_SEALED_EVAL": "1",
                "TMPDIR": str(run_dir),
                "TEMP": str(run_dir),
                "TMP": str(run_dir),
                "ALEPH_SEALED_RUN_DIR": str(run_dir),
                "ALEPH_MCUM_TRIALS": str(m_cum),
            }
            pending = _reserve_attempt(ledger_path, actual_sha)
            if not multi_window_mode:
                proc = subprocess.run(
                    cmd,
                    cwd=str(run_dir),
                    env=child_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                overall_rc = proc.returncode
                try:
                    parsed_out = json.loads(proc.stdout)
                except json.JSONDecodeError:
                    parsed_out = None
                if isinstance(parsed_out, dict):
                    sanitized_verdict = _sanitize_summary(parsed_out)
                else:
                    overall_rc = overall_rc or 1
                    sanitized_verdict = {"invalid_report": True, "stdout_lines": len(proc.stdout.splitlines())}
                if window_specs:
                    track = window_specs[0]["track"]
                    if overall_rc == 0:
                        try:
                            _normalize_report_track(sanitized_verdict.get("track"), expected_track=track)
                        except ValueError:
                            overall_rc = 1
                            sanitized_verdict = {
                                "track_mismatch": True, "expected_track": _EXPECTED_REPORT_TRACK[track],
                            }
                    if track == "3" and overall_rc == 0:
                        sanitized_verdict["capacity_evidence"] = track03_capacity_evidence(sanitized_verdict)
                    sanitized_verdict = {
                        **sanitized_verdict,
                        "multi_window": False,
                        "research_admission_verdict": "NOT_EVALUATED_BY_GATEWAY",
                        "continuous_session": False,
                        "capital_source": "config_verified",
                        "verified_capital_usd": initial_capital_usd,
                        **_window_provenance(window_specs[0]),
                    }
            else:
                window_reports: list[tuple[str, dict[str, Any]]] = []
                window_meta_by_id = {spec["window_id"]: spec for spec in window_specs}
                overall_rc = 0
                failed_wid: str | None = None
                for spec in window_specs:
                    wid = spec["window_id"]
                    w_cmd = spec["cmd"]
                    proc = subprocess.run(
                        w_cmd,
                        cwd=str(run_dir),
                        env=child_env,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if proc.returncode != 0:
                        overall_rc = proc.returncode
                        failed_wid = wid
                        window_reports.append(
                            (
                                wid,
                                {
                                    "returncode": proc.returncode,
                                    "stdout_lines": len(proc.stdout.splitlines()),
                                },
                            )
                        )
                        break
                    try:
                        parsed_win = json.loads(proc.stdout) if proc.stdout.strip() else None
                    except json.JSONDecodeError:
                        parsed_win = None
                    if not isinstance(parsed_win, dict):
                        overall_rc = 1
                        failed_wid = wid
                        window_reports.append(
                            (
                                wid,
                                {
                                    "invalid_json_stdout": True,
                                    "stdout_lines": len(proc.stdout.splitlines()),
                                },
                            )
                        )
                        break
                    try:
                        _normalize_report_track(
                            parsed_win.get("track"), expected_track=spec["track"]
                        )
                    except ValueError:
                        overall_rc = 1
                        failed_wid = wid
                        window_reports.append(
                            (
                                wid,
                                {
                                    "track_mismatch": True,
                                    "expected_track": _EXPECTED_REPORT_TRACK[spec["track"]],
                                    "actual_track": parsed_win.get("track"),
                                },
                            )
                        )
                        break
                    window_reports.append((wid, parsed_win))
                if failed_wid is not None:
                    sanitized_verdict = {
                        "multi_window": True,
                        "aggregation_kind": "independent_window_aggregate",
                        "continuous_session": False,
                        "capital_source": "config_verified",
                        "verified_capital_usd": initial_capital_usd,
                        "boundary_note": _MULTI_WINDOW_BOUNDARY_NOTE,
                        "failed_window_id": failed_wid,
                        "completed_windows": len(window_reports) - 1,
                        "expected_windows": len(window_specs),
                        "windows": [
                            {
                                "window_id": w,
                                **(_sanitize_summary(r) if isinstance(r, dict) else {}),
                                **_window_provenance(window_meta_by_id.get(w)),
                            }
                            for w, r in window_reports
                        ],
                    }
                else:
                    sanitized_verdict = _aggregate_shadow_windows(
                        window_reports,
                        initial_capital_usd=initial_capital_usd,
                        m_cum=m_cum,
                        window_meta_by_id=window_meta_by_id,
                        track=window_specs[0]["track"] if window_specs else "3",
                    )
        finally:
            shutil.rmtree(run_dir, ignore_errors=True)

        receipt: dict[str, Any] = {
            "schema": "alephtx_sealed_eval_receipt_v1",
            "executed_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "evaluator": evaluator if eval_command is None else "custom_test",
            "manifest_path": str(resolved_manifest),
            "manifest_sha256": actual_sha,
            "m_cum": m_cum,
            "dsr_eff_trial_count": m_cum,
            "returncode": overall_rc,
            "verdict": sanitized_verdict,
        }
        if release_meta is not None:
            receipt.update(release_meta)
        if cross_venue_provenance is not None:
            receipt["cross_venue_verified_inputs"] = cross_venue_provenance
        receipt["trial_budget_audit"] = {
            **trial_budget_meta,
            "manifest_min_m_cum": manifest_min_m_cum,
            "effective_m_cum": m_cum,
        }
        payload = (json.dumps(receipt, sort_keys=True, allow_nan=False) + "\n").encode("utf-8")
        os.lseek(lock_fd, 0, os.SEEK_END)
        _write_all(lock_fd, payload)
        os.fsync(lock_fd)
        try:
            pending.unlink()
        except OSError:
            # The durable receipt already prevents a second evaluation.
            print("Receipt committed. Pending marker cleanup requires attention.", file=sys.stderr)
    finally:
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
        finally:
            os.close(lock_fd)

    return receipt


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prereg-manifest", type=Path, required=True)
    parser.add_argument("--expected-manifest-sha256", required=True)
    parser.add_argument(
        "--evaluator",
        choices=sorted(ALLOWED_EVALUATORS.keys()),
        default="cross_venue",
    )
    args = parser.parse_args(argv)

    try:
        receipt = run_blind_eval_gateway(
            prereg_manifest=args.prereg_manifest,
            expected_manifest_sha256=args.expected_manifest_sha256,
            evaluator=args.evaluator,
        )
    except Exception as exc:
        print(json.dumps({"passed": False, "error": str(exc)}, allow_nan=False), file=sys.stderr)
        return 2

    print(json.dumps(receipt, indent=2, sort_keys=True, allow_nan=False))
    return 0 if receipt["returncode"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
