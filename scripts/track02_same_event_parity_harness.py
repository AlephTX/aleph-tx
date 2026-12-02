#!/usr/bin/env python3
"""Track 02 Same-Event Parity Harness & Deterministic Review Bundle Generator.

Pure Python stdlib only (verified under `python3 -S`). Invokes `cross_venue track02-parity`
twice in isolated determinism checks, verifies all 4 scenarios pass with zero divergence,
and emits `track02_parity_review_bundle.json`.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from typing import Any, Mapping, Sequence

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent


def _sha256_bytes(raw: bytes) -> str:
    return hashlib.sha256(raw).hexdigest()


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(65_536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def resolve_cross_venue_binary(explicit: Path | str | None = None) -> Path:
    """Resolve `cross_venue` binary path (explicit override, CARGO_TARGET_DIR, or release/debug)."""
    if explicit is not None:
        p = Path(explicit)
        if not p.is_file():
            raise FileNotFoundError(f"cross_venue binary not found at {p}")
        return p

    target_env = os.environ.get("CARGO_TARGET_DIR", "").strip()
    target_root = (
        Path(target_env) if Path(target_env).is_absolute() else REPO_ROOT / target_env
    ) if target_env else (REPO_ROOT / "target")

    for profile in ("release", "debug"):
        cand = target_root / profile / "cross_venue"
        if cand.is_file():
            return cand
    raise FileNotFoundError(
        f"cross_venue binary not found under {target_root}/{{release,debug}}/cross_venue"
    )


def _invoke_parity(bin_path: Path) -> tuple[dict[str, Any], str]:
    proc = subprocess.run(
        [str(bin_path), "track02-parity"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"cross_venue track02-parity failed (rc={proc.returncode}): {proc.stderr.strip()}"
        )
    payload = json.loads(proc.stdout)
    canonical = json.dumps(payload, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("utf-8")
    return payload, _sha256_bytes(canonical)


def build_parity_review_bundle(
    *,
    bin_path: Path | str | None = None,
) -> dict[str, Any]:
    """Run `cross_venue track02-parity` twice and verify deterministic 4/4 parity."""
    resolved = resolve_cross_venue_binary(bin_path)
    bin_sha = _sha256_file(resolved)
    rep1, sha1 = _invoke_parity(resolved)
    rep2, sha2 = _invoke_parity(resolved)

    deterministic_match = (sha1 == sha2) and (rep1 == rep2)
    all_passed = bool(rep1.get("all_passed"))
    scenarios_passed = int(rep1.get("scenarios_passed") or 0)
    scenarios_total = int(rep1.get("scenarios_total") or 0)

    bundle: dict[str, Any] = {
        "schema": "alephtx_track02_parity_review_bundle_v1",
        "generated_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "binary_path": str(resolved),
        "binary_sha256": bin_sha,
        "report_sha256_run1": sha1,
        "report_sha256_run2": sha2,
        "deterministic_match": deterministic_match,
        "all_passed": all_passed,
        "scenarios_passed": scenarios_passed,
        "scenarios_total": scenarios_total,
        "passed": deterministic_match and all_passed and scenarios_total >= 4,
        "report": rep1,
    }
    return bundle


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=None, help="Explicit path to cross_venue binary")
    parser.add_argument("--output", type=Path, default=None, help="Optional JSON output path")
    args = parser.parse_args(argv)

    try:
        bundle = build_parity_review_bundle(bin_path=args.bin)
    except Exception as exc:
        print(json.dumps({"passed": False, "error": str(exc)}, allow_nan=False), file=sys.stderr)
        return 1

    text = json.dumps(bundle, indent=2, sort_keys=True, allow_nan=False)
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(text + "\n", encoding="utf-8")
    else:
        print(text)
    return 0 if bundle["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
