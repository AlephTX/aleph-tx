#!/usr/bin/env python3
"""Repository engineering hygiene gate (pure Python stdlib, `python3 -S` safe).

Verifies:
  1. `src/native/lighter-signer-linux-amd64.so` matches the pinned SHA-256 digest.
  2. `src/strategy/inventory_neutral_mm.rs` matches the pinned SHA-256 digest.
  3. `.claude/settings.json` enforces non-empty deny rules and forbids wildcard make/rm/git-push allows.
  4. Rust source files under `src/**/*.rs` and `crates/**/*.rs` obey `<= 800 LOC` or grandfathered ratchet ceilings,
     and listed grandfathered files still exist and have not shrunk >10% below their recorded ceiling.
"""

from __future__ import annotations

import hashlib
import json
import sys
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

EXPECTED_SIGNER_SHA256 = "e4f0355e499c8608db4eae26824b81105b0d6a9fb91374661e61c1b4c70cc72c"
EXPECTED_INVENTORY_MM_SHA256 = "ce0930d3a843ee4b8a15d27f3d9987ec1cea7d2c60bcd1c5a3a4064501fe1488"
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

    mm_path = repo_root / "src" / "strategy" / "inventory_neutral_mm.rs"
    if not mm_path.is_file():
        errors.append(f"missing protected strategy file: {mm_path}")
    else:
        actual_mm_sha = _sha256_file(mm_path)
        if actual_mm_sha != EXPECTED_INVENTORY_MM_SHA256:
            errors.append(
                f"inventory_neutral_mm.rs SHA-256 mismatch ({mm_path}): "
                f"expected {EXPECTED_INVENTORY_MM_SHA256}, got {actual_mm_sha}"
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
        ceilings_raw = ratchet.get("grandfathered_ceilings") or {}
        ceilings: dict[str, int] = {str(k): int(v) for k, v in ceilings_raw.items()}
        src_root = repo_root / "src"
        if not src_root.is_dir():
            errors.append(f"missing Rust source root: {src_root}")
        else:
            rs_roots = [src_root]
            crates_root = repo_root / "crates"
            if crates_root.is_dir():
                rs_roots.append(crates_root)

            observed_counts: dict[str, int] = {}
            for root_dir in rs_roots:
                for rs_file in sorted(root_dir.rglob("*.rs")):
                    rel = rs_file.relative_to(repo_root).as_posix()
                    line_count = len(rs_file.read_bytes().splitlines())
                    observed_counts[rel] = line_count
                    ceiling = ceilings.get(rel, max_new)
                    if line_count > ceiling:
                        kind = "ratchet ceiling" if rel in ceilings else f"new-file limit ({max_new})"
                        errors.append(f"{rel}: {line_count} LOC exceeds {kind} ({ceiling})")

            for rel, ceiling in sorted(ceilings.items()):
                if not (repo_root / rel).is_file():
                    errors.append(f"{rel}: grandfathered ratchet entry missing on disk")
                    continue
                actual = observed_counts.get(rel)
                if actual is None:
                    actual = len((repo_root / rel).read_bytes().splitlines())
                if ceiling > max_new and actual < int(ceiling * 0.90):
                    errors.append(
                        f"{rel}: {actual} LOC dropped >10% below ratchet ceiling ({ceiling}); "
                        f"tighten or remove entry in {effective_ratchet.name}"
                    )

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
