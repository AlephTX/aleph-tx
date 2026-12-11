#!/usr/bin/env python3
"""Repository engineering hygiene gate (pure Python stdlib, `python3 -S` safe).

Verifies:
  1. `src/native/lighter-signer-linux-amd64.so` matches the pinned SHA-256 digest.
  2. `src/strategy/inventory_neutral_mm.rs` matches the pinned SHA-256 digest.
  3. `.claude/settings.json` enforces non-empty deny rules and forbids wildcard make/rm/git-push allows.
  4. Tracked and non-ignored Rust files obey `<= 800 LOC` or grandfathered ratchet ceilings.
  5. The Git index excludes the local handoff and agent state, without inspecting their contents.
"""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

EXPECTED_SIGNER_SHA256 = "e4f0355e499c8608db4eae26824b81105b0d6a9fb91374661e61c1b4c70cc72c"
EXPECTED_INVENTORY_MM_SHA256 = "3723491d5b9e6fe0a3d33ed46d97c7ab1ab453c7f1311f243f8379a1e653cc60"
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


def _git_paths(repo_root: Path, *args: str) -> set[str]:
    result = subprocess.run(
        ["git", "-C", str(repo_root), "ls-files", "-z", *args], capture_output=True, check=True
    )
    return {os.fsdecode(path) for path in result.stdout.split(b"\0") if path}


def _is_local_agent_path(rel: str) -> bool:
    parts = rel.casefold().split("/")
    return parts[-1] == "agent_handoff.md" or ".agent-state" in parts


def run_hygiene_checks(
    repo_root: Path = REPO_ROOT,
    ratchet_path: Path | None = None,
) -> list[str]:
    """Return a list of hygiene violation strings (empty means all passed)."""
    errors: list[str] = []

    if (repo_root / ".git").exists():
        try:
            indexed = _git_paths(repo_root, "--cached")
            untracked_rs = _git_paths(repo_root, "--others", "--exclude-standard", "--", "*.rs")
        except (OSError, subprocess.CalledProcessError):
            errors.append("could not enumerate repository paths from Git")
            rust_paths: set[str] = set()
        else:
            denied = sorted(rel for rel in indexed if _is_local_agent_path(rel))
            errors.extend(f"local-only path in Git index: {rel!r}" for rel in denied)
            rust_paths = {rel for rel in indexed if rel.endswith(".rs")} | untracked_rs
    else:
        # Source archives lack a Git index. Keep the source tree ratchet available there.
        rust_paths = {
            path.relative_to(repo_root).as_posix()
            for directory in ("src", "crates", "tests", "examples", "benches")
            for path in (repo_root / directory).rglob("*.rs")
        }
        rust_paths.update(path.name for path in repo_root.glob("*.rs"))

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
            resolved_root = repo_root.resolve()
            for rel in sorted(rust_paths | ceilings.keys()):
                if _is_local_agent_path(rel):
                    continue
                rs_file = repo_root / rel
                if rs_file.is_symlink() or not rs_file.resolve().is_relative_to(resolved_root) or not rs_file.is_file():
                    if rel in ceilings:
                        errors.append(f"{rel}: grandfathered ratchet entry missing on disk")
                    continue
                line_count = len(rs_file.read_bytes().splitlines())
                ceiling = ceilings.get(rel, max_new)
                if line_count > ceiling:
                    kind = "ratchet ceiling" if rel in ceilings else f"new-file limit ({max_new})"
                    errors.append(f"{rel}: {line_count} LOC exceeds {kind} ({ceiling})")
                if ceiling > max_new and line_count < int(ceiling * 0.90):
                    errors.append(
                        f"{rel}: {line_count} LOC dropped >10% below ratchet ceiling ({ceiling}); "
                        f"tighten or remove entry in {effective_ratchet.name}"
                    )

    _check_raw_error_for_status_in_prod(repo_root, rust_paths, errors)

    return errors


def _is_test_only_rust_path(rel: str) -> bool:
    return "/tests/" in f"/{rel}" or rel.endswith("_tests.rs") or rel.endswith("/tests.rs")


def _check_raw_error_for_status_in_prod(repo_root: Path, rust_paths: set[str], errors: list[str]) -> None:
    """Enforce ARCH-03 / LBUG-029: disallow raw `.error_for_status(` in lighter/runner prod code."""
    resolved_root = repo_root.resolve()
    prefixes = ("src/exchanges/lighter/", "src/runtime/runners/")
    for rel in sorted(rust_paths):
        if not rel.startswith(prefixes) or _is_test_only_rust_path(rel):
            continue
        rs_file = repo_root / rel
        if rs_file.is_symlink() or not rs_file.resolve().is_relative_to(resolved_root) or not rs_file.is_file():
            continue
        for lineno, line in enumerate(rs_file.read_text(encoding="utf-8").splitlines(), start=1):
            stripped = line.strip()
            if stripped.startswith("#[cfg(test)]"):
                break
            if stripped.startswith("//"):
                continue
            if ".error_for_status(" in line:
                errors.append(
                    f"{rel}:{lineno}: raw `.error_for_status(` forbidden in Lighter/runner prod code; "
                    "use `rest_guard::{check_response_waf_and_json, get_json_waf_aware}` (ARCH-03 / LBUG-029)"
                )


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
