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
DEFAULT_INVENTORY_REL = Path(".agent-state/research/methodology_inventory.ndjson")
CLEAN_CHILD_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
ALLOWED_EVALUATORS: dict[str, tuple[str, ...]] = {
    "cross_venue": ("/opt/aleph-tx/current/bin/cross_venue", "basis-portfolio-replay"),
    "track01_track02_shadow": ("/opt/aleph-tx/current/bin/track01_track02_shadow",),
}

_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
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


def _resolve_manifest_in_repo(prereg_manifest: Path, repo_root: Path) -> Path:
    resolved_repo = repo_root.resolve(strict=True)
    candidate = prereg_manifest if prereg_manifest.is_absolute() else (resolved_repo / prereg_manifest)
    resolved_manifest = candidate.resolve(strict=True)
    if not resolved_manifest.is_relative_to(resolved_repo):
        raise ValueError(
            f"prereg-manifest escapes repository root {resolved_repo}: {prereg_manifest}"
        )
    if not resolved_manifest.is_file():
        raise FileNotFoundError(f"prereg manifest not found: {prereg_manifest}")
    return resolved_manifest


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
) -> dict[str, Any]:
    """Verify integrity/single-shot gates, execute blind eval, and emit sanitized verdict."""
    expected = expected_manifest_sha256.strip().lower()
    if not _HEX64_RE.match(expected):
        raise ValueError("expected-manifest-sha256 must be 64 lowercase hex chars")

    effective_repo = _default_repo_root() if repo_root is None else repo_root
    resolved_manifest = _resolve_manifest_in_repo(prereg_manifest, effective_repo)

    if eval_command is None:
        base_cmd = ALLOWED_EVALUATORS.get(evaluator)
        if base_cmd is None:
            raise ValueError(f"unsupported evaluator: {evaluator!r}")
        cmd = [*base_cmd, str(resolved_manifest)]
    else:
        cmd = list(eval_command)
        if not cmd:
            raise ValueError("eval command must not be empty")

    if not skip_git_clean_check:
        _verify_git_clean(effective_repo)

    actual_sha = _sha256_file(resolved_manifest)
    if actual_sha != expected:
        raise RuntimeError(
            f"manifest SHA-256 mismatch: expected={expected} actual={actual_sha}"
        )

    effective_inventory = (
        effective_repo.resolve(strict=True) / DEFAULT_INVENTORY_REL
        if inventory_path is None
        else inventory_path
    )
    m_cum = _count_methodology_trials(effective_inventory)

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

        receipt = {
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
