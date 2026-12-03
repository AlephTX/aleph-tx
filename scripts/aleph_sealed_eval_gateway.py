#!/usr/bin/env python3
"""Controlled OS-level single-shot blind-eval gateway for sealed W41-W43 holdouts.

Pure Python stdlib only (verified under `python3 -I` and `python3 -S`). Enforces:
  1. Clean git working tree and manifest resolution strictly inside repo root.
  2. Exact SHA-256 verification of the frozen preregistration manifest file.
  3. Exclusive `fcntl.flock(LOCK_EX)` over single-shot ledger check, `0o700` sandbox
     execution with minimal sanitized environment, and `0o600` receipt append.
  4. Allowlisted compiled evaluator binaries only and raw payload redaction on return.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import math
import os
import re
import shutil
import subprocess
import sys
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


def _parse_shadow_manifest(
    manifest_obj: dict[str, Any],
    resolved_manifest: Path,
    base_cmd: Sequence[str],
    *,
    prereg_root: Path,
    config_roots: Sequence[Path],
    tape_roots: Sequence[Path],
    reject_writable_roots: Sequence[Path],
) -> tuple[list[tuple[str, list[str]]], bool, float]:
    t_track = manifest_obj.get("track")
    if not isinstance(t_track, str) or not t_track.strip():
        raise ValueError(f"track01_track02_shadow prereg manifest missing non-empty 'track': {resolved_manifest}")
    norm_track = _TRACK_ALIASES.get(t_track.strip().lower())
    if norm_track is None:
        raise ValueError(f"track01_track02_shadow prereg manifest has invalid track {t_track!r}")

    default_cap = 400.0 if norm_track == "3" else 500.0
    raw_cap = manifest_obj.get("initial_capital_usd")
    if raw_cap is None:
        initial_capital_usd = default_cap
    elif (
        isinstance(raw_cap, bool)
        or not isinstance(raw_cap, (int, float))
        or not math.isfinite(float(raw_cap))
        or float(raw_cap) <= 0.0
    ):
        raise ValueError(
            f"track01_track02_shadow prereg manifest invalid 'initial_capital_usd': {raw_cap!r}"
        )
    else:
        initial_capital_usd = float(raw_cap)

    if "windows" not in manifest_obj:
        t_cfg = manifest_obj.get("config_path")
        t_tape = manifest_obj.get("tape_path")
        for k_name, v_val in (("config_path", t_cfg), ("tape_path", t_tape)):
            if not isinstance(v_val, str) or not v_val.strip():
                raise ValueError(f"track01_track02_shadow prereg manifest missing non-empty {k_name!r}")
        cmd = [
            *base_cmd,
            "--track",
            norm_track,
            "--config",
            str(t_cfg).strip(),
            "--replay",
            str(t_tape).strip(),
        ]
        return ([("single", cmd)], False, initial_capital_usd)

    if "config_path" in manifest_obj or "tape_path" in manifest_obj:
        raise ValueError(
            "track01_track02_shadow prereg manifest must not combine 'windows' with top-level 'config_path'/'tape_path'"
        )
    raw_windows = manifest_obj.get("windows")
    if not isinstance(raw_windows, list) or not raw_windows:
        raise ValueError("track01_track02_shadow prereg manifest 'windows' must be a non-empty list")

    window_cmds: list[tuple[str, list[str]]] = []
    seen_ids: set[str] = set()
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

        cfg_raw = entry.get("config_path")
        tape_raw = entry.get("tape_path")
        if not isinstance(cfg_raw, str) or not cfg_raw.strip():
            raise ValueError(f"windows[{idx}] missing non-empty 'config_path'")
        if not isinstance(tape_raw, str) or not tape_raw.strip():
            raise ValueError(f"windows[{idx}] missing non-empty 'tape_path'")
        cfg_resolved = _resolve_allowed_file(
            cfg_raw,
            config_roots,
            base_dir=prereg_root,
            label=f"windows[{wid_clean}].config_path",
            reject_writable_roots=reject_writable_roots,
        )
        tape_resolved = _resolve_allowed_file(
            tape_raw,
            tape_roots,
            base_dir=prereg_root,
            label=f"windows[{wid_clean}].tape_path",
        )
        window_cmds.append(
            (
                wid_clean,
                [
                    *base_cmd,
                    "--track",
                    norm_track,
                    "--config",
                    str(cfg_resolved),
                    "--replay",
                    str(tape_resolved),
                ],
            )
        )
    return (window_cmds, True, initial_capital_usd)


def _num_or_zero(val: Any) -> float:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return 0.0
    f = float(val)
    return f if math.isfinite(f) else 0.0


def _int_or_zero(val: Any) -> int:
    if isinstance(val, bool) or not isinstance(val, (int, float)):
        return 0
    return int(val)


def _aggregate_shadow_windows(
    window_reports: list[tuple[str, dict[str, Any]]],
    *,
    initial_capital_usd: float,
    m_cum: int,
) -> dict[str, Any]:
    tot_real = tot_unreal = tot_eq = tot_mvol = tot_tvol = max_intrawindow_dd = 0.0
    tot_fills = tot_cancels = tot_toxic = tot_shield = tot_def_blk = pos_wins = 0
    by_sym: dict[str, dict[str, Any]] = {}
    by_window_eq: dict[str, float] = {}
    sanitized_windows: list[dict[str, Any]] = []

    peak_eq = cum_eq = curve_max_dd = 0.0
    worst_win_id = ""
    worst_win_net = float("inf")

    for wid, raw_rep in window_reports:
        rep = _sanitize_summary(raw_rep)
        real = _num_or_zero(raw_rep.get("realized_pnl_usd"))
        unreal = _num_or_zero(raw_rep.get("unrealized_pnl_usd"))
        eq = real + unreal
        mvol = _num_or_zero(raw_rep.get("maker_volume_usd"))
        tvol = _num_or_zero(raw_rep.get("taker_volume_usd"))
        dd = _num_or_zero(raw_rep.get("max_drawdown_usd"))
        tot_real += real
        tot_unreal += unreal
        tot_eq += eq
        tot_mvol += mvol
        tot_tvol += tvol
        if eq > 0.0:
            pos_wins += 1
        by_window_eq[wid] = round(eq, 4)

        cum_eq += eq
        if cum_eq > peak_eq:
            peak_eq = cum_eq
        curve_max_dd = max(curve_max_dd, peak_eq - cum_eq)
        max_intrawindow_dd = max(max_intrawindow_dd, dd)
        if eq < worst_win_net:
            worst_win_net = eq
            worst_win_id = wid

        tot_fills += _int_or_zero(raw_rep.get("fills"))
        tot_cancels += _int_or_zero(raw_rep.get("cancels"))
        tot_toxic += _int_or_zero(raw_rep.get("cancel_in_flight_toxic_fills"))
        tot_shield += _int_or_zero(raw_rep.get("lead_shield_cancels"))
        tot_def_blk += _int_or_zero(raw_rep.get("defense_blocked_entries"))

        arms = raw_rep.get("arms")
        if isinstance(arms, list):
            for arm in arms:
                if not isinstance(arm, dict):
                    continue
                sym = str(arm.get("symbol") or "").strip()
                if not sym:
                    continue
                aeq = _num_or_zero(arm.get("realized_pnl_usd")) + _num_or_zero(arm.get("unrealized_pnl_usd"))
                sd = by_sym.setdefault(
                    sym,
                    {
                        "eq_usd": 0.0,
                        "maker_volume_usd": 0.0,
                        "fills": 0,
                        "shield_cancels": 0,
                        "toxic_in_flight": 0,
                        "defense_transitions": 0,
                        "defense_blocked_entries": 0,
                    },
                )
                sd["eq_usd"] += aeq
                sd["maker_volume_usd"] += _num_or_zero(arm.get("maker_volume_usd"))
                sd["fills"] += _int_or_zero(arm.get("fills"))
                sd["shield_cancels"] += _int_or_zero(arm.get("lead_shield_cancels"))
                sd["toxic_in_flight"] += _int_or_zero(arm.get("cancel_in_flight_toxic_fills"))
                sd["defense_transitions"] += _int_or_zero(arm.get("defense_transitions"))
                sd["defense_blocked_entries"] += _int_or_zero(arm.get("defense_blocked_entries"))

        sanitized_windows.append(
            {"window_id": wid, **rep} if isinstance(rep, dict) else {"window_id": wid, "report": rep}
        )

    total_double_sided = tot_mvol + tot_tvol
    eq_025 = tot_eq - total_double_sided * 0.25e-4
    wear_usd_per_m = (-tot_eq / (total_double_sided / 1e6)) if total_double_sided > 0.0 else 0.0
    be_bps = (tot_eq * 1e4 / total_double_sided) if total_double_sided > 0.0 else 0.0
    effective_max_dd = max(curve_max_dd, max_intrawindow_dd)

    sorted_syms = sorted(by_sym.items(), key=lambda kv: kv[1]["eq_usd"], reverse=True)
    top1_sym, top1_eq = (sorted_syms[0][0], float(sorted_syms[0][1]["eq_usd"])) if sorted_syms else ("", 0.0)
    top1_share = (top1_eq / tot_eq) if (tot_eq > 0.0 and sorted_syms) else (1.0 if sorted_syms else 0.0)
    ex_top1_net = tot_eq - top1_eq if sorted_syms else tot_eq
    top2_eq = float(sorted_syms[1][1]["eq_usd"]) if len(sorted_syms) >= 2 else 0.0
    ex_top2_net = tot_eq - top1_eq - top2_eq

    loso_passed = tot_eq > 0.0
    if len(by_sym) >= 2:
        loso_passed = loso_passed and (top1_share <= 0.50 + 1e-12) and (ex_top1_net > 0.0)
    if len(by_sym) >= 3:
        loso_passed = loso_passed and (ex_top2_net > 0.0)

    max_window_loss = 0.15 * float(initial_capital_usd)
    max_drawdown = 0.25 * float(initial_capital_usd)
    worst_passed = (worst_win_net >= -max_window_loss) and (effective_max_dd <= max_drawdown)
    cost_passed = (total_double_sided > 0.0) and (be_bps >= 0.25 - 1e-12)

    sweep_rows = []
    for bps in _COST_SWEEP_BPS:
        extra_cost = total_double_sided * (bps * 1e-4)
        net_after = tot_eq - extra_cost
        sweep_rows.append(
            {
                "extra_bps": bps,
                "extra_cost_usd": round(extra_cost, 6),
                "net_cash_usd": round(net_after, 6),
                "positive": net_after > 0.0,
            }
        )

    attacks = {
        "attack_1_loso": {
            "status": "SURVIVED" if loso_passed else "BREAKER_KILLED",
            "passed": loso_passed,
            "metrics": {
                "symbol_count": len(by_sym),
                "top1_symbol": top1_sym,
                "top1_share": round(top1_share, 6),
                "ex_top1_net_usd": round(ex_top1_net, 6),
                "ex_top2_net_usd": round(ex_top2_net, 6),
            },
        },
        "attack_3_worst_window": {
            "status": "SURVIVED" if worst_passed else "BREAKER_KILLED",
            "passed": worst_passed,
            "metrics": {
                "windows": len(window_reports),
                "worst_window_id": worst_win_id,
                "worst_window_net_usd": round(worst_win_net, 6),
                "curve_max_drawdown_usd": round(curve_max_dd, 6),
                "max_intrawindow_drawdown_usd": round(max_intrawindow_dd, 6),
                "effective_max_drawdown_usd": round(effective_max_dd, 6),
                "max_single_window_loss_limit_usd": round(max_window_loss, 6),
                "max_drawdown_limit_usd": round(max_drawdown, 6),
            },
        },
        "attack_4_cost_sweep": {
            "status": "SURVIVED" if cost_passed else "BREAKER_KILLED",
            "passed": cost_passed,
            "metrics": {
                "total_net_usd": round(tot_eq, 6),
                "total_traded_notional_usd": round(total_double_sided, 2),
                "breakeven_extra_bps": round(be_bps, 6),
                "required_min_extra_bps": 0.25,
                "sweep": sweep_rows,
            },
        },
    }
    killed = [name for name, a in attacks.items() if not a["passed"]]
    return {
        "multi_window": True,
        "window_count": len(window_reports),
        "positive_windows": pos_wins,
        "m_cum": m_cum,
        "initial_capital_usd": initial_capital_usd,
        "total_realized_usd": round(tot_real, 4),
        "total_unrealized_usd": round(tot_unreal, 4),
        "total_eq_usd": round(tot_eq, 4),
        "total_maker_volume_usd": round(tot_mvol, 2),
        "total_taker_volume_usd": round(tot_tvol, 2),
        "total_double_sided_volume_usd": round(total_double_sided, 2),
        "wear_usd_per_m": round(wear_usd_per_m, 4),
        "breakeven_extra_bps": round(be_bps, 4),
        "eq_plus_025bp_usd": round(eq_025, 4),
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
        "by_symbol": {
            k: {sk: round(sv, 4) if isinstance(sv, float) else sv for sk, sv in sd.items()}
            for k, sd in sorted(by_sym.items())
        },
        "windows": sanitized_windows,
        "breaker": {
            "verdict": "BREAKER_KILLED" if killed else "SURVIVED",
            "killed_attacks": killed,
            "attacks": attacks,
        },
    }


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


def _count_methodology_trials(inventory_path: Path) -> int:
    if not inventory_path.is_file():
        return 0
    count = 0
    with inventory_path.open("r", encoding="utf-8") as handle:
        for raw in handle:
            stripped = raw.strip()
            if not stripped:
                continue
            try:
                rec = json.loads(stripped)
            except json.JSONDecodeError:
                continue
            if isinstance(rec, dict):
                count += 1
    return count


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
    window_cmds: list[tuple[str, list[str]]] = []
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
            window_cmds, multi_window_mode, initial_capital_usd = _parse_shadow_manifest(
                manifest_obj,
                resolved_manifest,
                base_cmd,
                prereg_root=prereg_root,
                config_roots=cfg_roots,
                tape_roots=tape_roots,
                reject_writable_roots=reject_writable,
            )
            cmd = window_cmds[0][1]
        else:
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
    file_m_cum = _count_methodology_trials(effective_inventory)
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
                    parsed_out = json.loads(proc.stdout) if proc.stdout.strip() else {}
                    sanitized_verdict = _sanitize_summary(parsed_out)
                except json.JSONDecodeError:
                    sanitized_verdict = {
                        "stdout_lines": len(proc.stdout.splitlines()),
                        "raw_stdout_redacted": True,
                    }
            else:
                window_reports: list[tuple[str, dict[str, Any]]] = []
                overall_rc = 0
                failed_wid: str | None = None
                for wid, w_cmd in window_cmds:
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
                    window_reports.append((wid, parsed_win))
                if failed_wid is not None:
                    sanitized_verdict = {
                        "multi_window": True,
                        "failed_window_id": failed_wid,
                        "completed_windows": len(window_reports) - 1,
                        "expected_windows": len(window_cmds),
                        "windows": [
                            {"window_id": w, **(_sanitize_summary(r) if isinstance(r, dict) else {})}
                            for w, r in window_reports
                        ],
                    }
                else:
                    sanitized_verdict = _aggregate_shadow_windows(
                        window_reports,
                        initial_capital_usd=initial_capital_usd,
                        m_cum=m_cum,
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
        payload = (json.dumps(receipt, sort_keys=True, allow_nan=False) + "\n").encode("utf-8")
        os.lseek(lock_fd, 0, os.SEEK_END)
        _write_all(lock_fd, payload)
        os.fsync(lock_fd)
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
