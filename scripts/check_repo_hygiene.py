#!/usr/bin/env python3
"""Repository engineering hygiene gate (pure Python stdlib, `python3 -S` safe).

Verifies:
  1. `src/native/lighter-signer-linux-amd64.so` matches the pinned SHA-256 digest.
  2. `.claude/settings.json` enforces non-empty deny rules and forbids wildcard make/rm/git-push allows.
  3. Rust source files under `src/**/*.rs` obey the `<= 800 LOC` cap or grandfathered ratchet ceilings.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

EXPECTED_SIGNER_SHA256 = "e4f0355e499c8608db4eae26824b81105b0d6a9fb91374661e61c1b4c70cc72c"
FORBIDDEN_ALLOW_RULES = frozenset(
    {
        "Bash(make:*)",
        "Bash(rm:*)",
        "Bash(git push:*)",
        "Bash(git commit:*)",
        "Bash(git add:*)",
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


def run_hygiene_checks(
    repo_root: Path = REPO_ROOT,
    ratchet_path: Path | None = None,
) -> list[str]:
    """Return a list of hygiene violation strings (empty means all passed)."""
    errors: list[str] = []

    signer_path = repo_root / "src" / "native" / "lighter-signer-linux-amd64.so"
    if not signer_path.is_file():
        errors.append(f"missing bundled signer binary: {signer_path}")
    else:
        actual_sha = _sha256_file(signer_path)
        if actual_sha != EXPECTED_SIGNER_SHA256:
            errors.append(
                f"signer SHA-256 mismatch ({signer_path}): expected {EXPECTED_SIGNER_SHA256}, got {actual_sha}"
            )

    settings_path = repo_root / ".claude" / "settings.json"
    if not settings_path.is_file():
        errors.append(f"missing Claude settings: {settings_path}")
    else:
        try:
            settings: Any = json.loads(settings_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as exc:
            errors.append(f"invalid JSON in {settings_path}: {exc}")
            settings = {}
        perms = settings.get("permissions") if isinstance(settings, dict) else None
        if not isinstance(perms, dict):
            errors.append(f"{settings_path} missing permissions object")
        else:
            allow_list = perms.get("allow")
            deny_list = perms.get("deny")
            if not isinstance(deny_list, list) or len(deny_list) == 0:
                errors.append(f"{settings_path} permissions.deny must be non-empty")
            if isinstance(allow_list, list):
                bad = sorted(FORBIDDEN_ALLOW_RULES.intersection(str(x) for x in allow_list))
                if bad:
                    errors.append(f"{settings_path} contains forbidden wildcard allow rules: {bad}")

    effective_ratchet = ratchet_path or (repo_root / "scripts" / "file_size_ratchet.json")
    if not effective_ratchet.is_file():
        errors.append(f"missing file size ratchet manifest: {effective_ratchet}")
    else:
        ratchet = json.loads(effective_ratchet.read_text(encoding="utf-8"))
        max_new = int(ratchet.get("max_new_file_lines") or 800)
        ceilings = ratchet.get("grandfathered_ceilings") or {}
        src_root = repo_root / "src"
        if not src_root.is_dir():
            errors.append(f"missing Rust source root: {src_root}")
        else:
            for rs_file in sorted(src_root.rglob("*.rs")):
                rel = rs_file.relative_to(repo_root).as_posix()
                line_count = len(rs_file.read_bytes().splitlines())
                ceiling = int(ceilings.get(rel, max_new))
                if line_count > ceiling:
                    kind = "ratchet ceiling" if rel in ceilings else f"new-file limit ({max_new})"
                    errors.append(f"{rel}: {line_count} LOC exceeds {kind} ({ceiling})")

    return errors


def main() -> int:
    violations = run_hygiene_checks()
    if violations:
        for item in violations:
            print(f"HYGIENE_FAIL: {item}", file=sys.stderr)
        return 1
    print(json.dumps({"passed": True, "schema": "alephtx_repo_hygiene_v1"}, allow_nan=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
