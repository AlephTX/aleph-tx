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
PRODUCTION_RELEASE_JSON = Path("/opt/aleph-tx/current/release.json")
PRODUCTION_LIB_DIR = "/opt/aleph-tx/current/lib"
DEFAULT_INVENTORY_REL = Path(".agent-state/research/methodology_inventory.ndjson")
CLEAN_CHILD_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
ALLOWED_EVALUATORS: dict[str, tuple[str, ...]] = {
    "cross_venue": ("/opt/aleph-tx/current/bin/cross_venue", "basis-portfolio-replay"),
    "track01_track02_shadow": ("/opt/aleph-tx/current/bin/track01_track02_shadow",),
}

_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
_COMMIT_HEX_RE = re.compile(r"^[0-9a-fA-F]{7,}$")
_STRIPPED_KEYS = frozenset(
    {
        "frames",
        "ticks",
        "quotes",
        "trades",
        "rows",
        "raw_fills",
        "fills",
        "windows_raw",
        "orderbook_snapshots",
    }
)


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
        return {
            str(k): _sanitize_summary(v)
            for k, v in obj.items()
            if str(k) not in _STRIPPED_KEYS
        }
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
            t_track = manifest_obj.get("track")
            t_cfg = manifest_obj.get("config_path")
            t_tape = manifest_obj.get("tape_path")
            for k_name, v_val in (("track", t_track), ("config_path", t_cfg), ("tape_path", t_tape)):
                if not isinstance(v_val, str) or not v_val.strip():
                    raise ValueError(
                        f"track01_track02_shadow prereg manifest missing non-empty {k_name!r}"
                    )
            track_aliases = {
                "1": "1",
                "track01": "1",
                "2": "2",
                "track02": "2",
                "3": "3",
                "track03": "3",
            }
            norm_track = track_aliases.get(str(t_track).strip().lower())
            if norm_track is None:
                raise ValueError(
                    f"track01_track02_shadow prereg manifest has invalid track {t_track!r}"
                )
            cmd = [
                *base_cmd,
                "--track",
                norm_track,
                "--config",
                str(t_cfg).strip(),
                "--replay",
                str(t_tape).strip(),
            ]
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
            proc = subprocess.run(
                cmd,
                cwd=str(run_dir),
                env=child_env,
                capture_output=True,
                text=True,
                check=False,
            )
        finally:
            shutil.rmtree(run_dir, ignore_errors=True)

        sanitized_verdict: Any
        try:
            parsed_out = json.loads(proc.stdout) if proc.stdout.strip() else {}
            sanitized_verdict = _sanitize_summary(parsed_out)
        except json.JSONDecodeError:
            sanitized_verdict = {
                "stdout_lines": len(proc.stdout.splitlines()),
                "raw_stdout_redacted": True,
            }

        receipt: dict[str, Any] = {
            "schema": "alephtx_sealed_eval_receipt_v1",
            "executed_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "evaluator": evaluator if eval_command is None else "custom_test",
            "manifest_path": str(resolved_manifest),
            "manifest_sha256": actual_sha,
            "m_cum": m_cum,
            "dsr_eff_trial_count": m_cum,
            "returncode": proc.returncode,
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
