#!/usr/bin/env python3
"""Controlled OS-level single-shot blind-eval gateway for sealed W41-W43 holdouts.

Pure Python stdlib only (verified under `python3 -S`). Enforces:
  1. Clean git working tree (unless `--skip-git-clean-check` is passed for isolated tests).
  2. Exact SHA-256 verification of the frozen preregistration manifest file.
  3. Zero-prior-run enforcement in an append-only JSONL execution ledger.
  4. Child-only `ALEPH_ALLOW_SEALED_EVAL=1` injection and raw payload redaction on return
     (returning only aggregate summary/verdict metrics, never per-frame market rows).
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Any, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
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


def run_blind_eval_gateway(
    *,
    prereg_manifest: Path,
    expected_manifest_sha256: str,
    ledger_path: Path,
    eval_command: Sequence[str],
    repo_root: Path = REPO_ROOT,
    skip_git_clean_check: bool = False,
) -> dict[str, Any]:
    """Verify integrity/single-shot gates, execute blind eval, and emit sanitized verdict."""
    expected = expected_manifest_sha256.strip().lower()
    if not _HEX64_RE.match(expected):
        raise ValueError("expected-manifest-sha256 must be 64 lowercase hex chars")
    if not prereg_manifest.is_file():
        raise FileNotFoundError(f"prereg manifest not found: {prereg_manifest}")
    if not eval_command:
        raise ValueError("eval command must not be empty")

    if not skip_git_clean_check:
        _verify_git_clean(repo_root)

    actual_sha = _sha256_file(prereg_manifest)
    if actual_sha != expected:
        raise RuntimeError(
            f"manifest SHA-256 mismatch: expected={expected} actual={actual_sha}"
        )

    if _ledger_has_manifest(ledger_path, actual_sha):
        raise RuntimeError(
            f"single-shot violation: manifest {actual_sha} already executed in {ledger_path}"
        )

    child_env = dict(os.environ)
    child_env["ALEPH_ALLOW_SEALED_EVAL"] = "1"
    proc = subprocess.run(
        list(eval_command),
        cwd=str(repo_root),
        env=child_env,
        capture_output=True,
        text=True,
        check=False,
    )

    sanitized_verdict: Any
    try:
        parsed_out = json.loads(proc.stdout) if proc.stdout.strip() else {}
        sanitized_verdict = _sanitize_summary(parsed_out)
    except json.JSONDecodeError:
        sanitized_verdict = {"stdout_lines": len(proc.stdout.splitlines()), "raw_stdout_redacted": True}

    receipt = {
        "schema": "alephtx_sealed_eval_receipt_v1",
        "executed_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "manifest_path": str(prereg_manifest),
        "manifest_sha256": actual_sha,
        "returncode": proc.returncode,
        "verdict": sanitized_verdict,
    }
    ledger_path.parent.mkdir(parents=True, exist_ok=True)
    with ledger_path.open("a", encoding="utf-8") as handle:
        handle.write(json.dumps(receipt, sort_keys=True, allow_nan=False) + "\n")

    return receipt


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prereg-manifest", type=Path, required=True)
    parser.add_argument("--expected-manifest-sha256", required=True)
    parser.add_argument(
        "--ledger",
        type=Path,
        default=REPO_ROOT / ".agent-state" / "research" / "sealed_eval_ledger.jsonl",
    )
    parser.add_argument("--skip-git-clean-check", action="store_true")
    parser.add_argument("eval_command", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)

    cmd = list(args.eval_command)
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]

    try:
        receipt = run_blind_eval_gateway(
            prereg_manifest=args.prereg_manifest,
            expected_manifest_sha256=args.expected_manifest_sha256,
            ledger_path=args.ledger,
            eval_command=cmd,
            skip_git_clean_check=args.skip_git_clean_check,
        )
    except Exception as exc:
        print(json.dumps({"passed": False, "error": str(exc)}, allow_nan=False), file=sys.stderr)
        return 2

    print(json.dumps(receipt, indent=2, sort_keys=True, allow_nan=False))
    return 0 if receipt["returncode"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
