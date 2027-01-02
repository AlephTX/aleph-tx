#!/usr/bin/env python3
"""Repository engineering hygiene gate (pure Python stdlib, `python3 -S` safe).

Verifies:
  1. `src/native/lighter-signer-linux-amd64.so` matches the pinned SHA-256 digest.
  2. `src/strategy/inventory_neutral_mm.rs` matches the pinned SHA-256 digest.
  3. `.claude/settings.json` enforces non-empty deny rules and forbids wildcard make/rm/git-push allows.
  4. Non-test Rust files obey `<= 1500` production LOC (excluding `#[cfg(test)]` items)
     or grandfathered ratchet ceilings, and introduce zero net-new production `#[path = "..."]`
     directives. Dedicated test files (`*_tests.rs`, `*/tests.rs`, `tests/**`) are exempt.
  5. The Git index excludes the local handoff and agent state, without inspecting their contents.
  6. Non-test Rust structs, tuple structs, and enums with `#[derive(..., Debug, ...)]`
     do not expose sensitive credential/secret fields.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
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
    return parts[-1] == "agent_handoff.md" or ".agent-state" in parts or ".trae" in parts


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
        max_new = int(ratchet.get("max_new_file_lines") or 1500)
        ceilings_raw = ratchet.get("grandfathered_ceilings") or {}
        ceilings: dict[str, int] = {str(k): int(v) for k, v in ceilings_raw.items()}
        path_ceilings_raw = ratchet.get("grandfathered_prod_path_counts") or {}
        path_ceilings: dict[str, int] = {str(k): int(v) for k, v in path_ceilings_raw.items()}
        src_root = repo_root / "src"
        if not src_root.is_dir():
            errors.append(f"missing Rust source root: {src_root}")
        else:
            resolved_root = repo_root.resolve()
            all_ratchet_paths = sorted(rust_paths | ceilings.keys() | path_ceilings.keys())
            for rel in all_ratchet_paths:
                if _is_local_agent_path(rel):
                    continue
                rs_file = repo_root / rel
                if rs_file.is_symlink() or not rs_file.resolve().is_relative_to(resolved_root) or not rs_file.is_file():
                    if rel in ceilings:
                        errors.append(f"{rel}: grandfathered ratchet entry missing on disk")
                    if rel in path_ceilings:
                        errors.append(f"{rel}: grandfathered prod #[path] entry missing on disk")
                    continue
                if _is_test_only_rust_path(rel):
                    continue
                raw_text = rs_file.read_text(encoding="utf-8")
                prod_lines, prod_paths = _count_prod_loc_and_path_attrs(raw_text)
                ceiling = ceilings.get(rel, max_new)
                if prod_lines > ceiling:
                    kind = "ratchet ceiling" if rel in ceilings else f"new-file limit ({max_new})"
                    errors.append(f"{rel}: {prod_lines} prod LOC exceeds {kind} ({ceiling})")
                if _is_workspace_crate_rust_path(rel):
                    allowed_paths = path_ceilings.get(rel, 0)
                    if prod_paths > allowed_paths:
                        errors.append(
                            f"{rel}: {prod_paths} production #[path] directive(s) exceed limit ({allowed_paths}); "
                            "use idiomatic module directories (foo/bar.rs) instead of flat #[path] siblings"
                        )

    _check_raw_error_for_status_in_prod(repo_root, rust_paths, errors)
    _check_debug_secret_fields(repo_root, rust_paths, errors)

    return errors


def _is_test_only_rust_path(rel: str) -> bool:
    return "/tests/" in f"/{rel}" or rel.endswith("_tests.rs") or rel.endswith("/tests.rs")


def _is_workspace_crate_rust_path(rel: str) -> bool:
    return rel.startswith(("src/", "crates/", "examples/", "benches/")) or "/" not in rel


_PATH_ATTR_RE = re.compile(r"^#\[\s*path\s*=", re.DOTALL)
_RAW_ERROR_FOR_STATUS_RE = re.compile(r"\.\s*error_for_status\s*\(")


def _collect_cfg_test_spans_and_prod_paths(cleaned: str) -> tuple[list[tuple[int, int]], int]:
    """Return `([(start, end), ...], prod_path_directives)` for `#[cfg(test)]` items in stripped Rust source."""
    n = len(cleaned)
    i = 0
    test_char_spans: list[tuple[int, int]] = []
    prod_paths = 0
    while i < n:
        if not cleaned.startswith("#[", i) or cleaned.startswith("#![", i):
            i += 1
            continue
        attrs: list[str] = []
        j = i
        while j < n:
            while j < n and cleaned[j].isspace():
                j += 1
            if cleaned.startswith("#[", j) and not cleaned.startswith("#![", j):
                end_attr = _find_matching_delim(cleaned, j + 1, "[", "]")
                if end_attr == -1:
                    break
                attrs.append(cleaned[j : end_attr + 1])
                j = end_attr + 1
            else:
                break
        if any(_CFG_TEST_RE.match(a) for a in attrs):
            end_item = _skip_item_body(cleaned, j)
            test_char_spans.append((i, end_item))
            i = end_item if end_item > i else i + 1
            continue
        for attr in attrs:
            if _PATH_ATTR_RE.match(attr):
                prod_paths += 1
        i = j if j > i else i + 1
    return test_char_spans, prod_paths


def _blank_cfg_test_items(cleaned: str) -> str:
    """Blank `#[cfg(test)]`-attributed spans with spaces while preserving newlines."""
    spans, _ = _collect_cfg_test_spans_and_prod_paths(cleaned)
    if not spans:
        return cleaned
    out: list[str] = []
    pos = 0
    for start, end in spans:
        if start > pos:
            out.append(cleaned[pos:start])
        out.append("".join("\n" if ch == "\n" else " " for ch in cleaned[start:end]))
        pos = max(pos, end)
    if pos < len(cleaned):
        out.append(cleaned[pos:])
    return "".join(out)


def _count_prod_loc_and_path_attrs(src: str) -> tuple[int, int]:
    """Return `(prod_loc, prod_path_directives)` excluding `#[cfg(test)]`-attributed items."""
    total_lines = len(src.splitlines())
    cleaned = _strip_rust_comments_and_literals(src)
    char_spans, prod_paths = _collect_cfg_test_spans_and_prod_paths(cleaned)
    if not char_spans:
        return total_lines, prod_paths
    test_lines: set[int] = set()
    for start, end_item in char_spans:
        end_nonws = end_item
        while end_nonws > start and cleaned[end_nonws - 1].isspace():
            end_nonws -= 1
        start_line = cleaned.count("\n", 0, start)
        end_line = cleaned.count("\n", 0, max(start, end_nonws - 1))
        test_lines.update(range(start_line, min(end_line + 1, total_lines)))
    return total_lines - len(test_lines), prod_paths


def _check_raw_error_for_status_in_prod(repo_root: Path, rust_paths: set[str], errors: list[str]) -> None:
    """Enforce ARCH-03 / LBUG-029: disallow raw `.error_for_status(` in lighter/runner/transport prod code."""
    resolved_root = repo_root.resolve()
    prefixes = (
        "src/exchanges/lighter/",
        "src/runtime/runners/",
        "src/runtime/pegs",
        "src/runtime/hl_private_ws",
    )
    exact_paths = frozenset(
        {
            "crates/aleph-transport/src/http_rest.rs",
            "src/runtime/venue_port_adapters.rs",
            "src/runtime/venue_port_live_lighter.rs",
        }
    )
    for rel in sorted(rust_paths):
        if (rel not in exact_paths and not rel.startswith(prefixes)) or _is_test_only_rust_path(rel):
            continue
        rs_file = repo_root / rel
        if rs_file.is_symlink() or not rs_file.resolve().is_relative_to(resolved_root) or not rs_file.is_file():
            continue
        cleaned = _strip_rust_comments_and_literals(rs_file.read_text(encoding="utf-8"))
        prod_only = _blank_cfg_test_items(cleaned)
        for match in _RAW_ERROR_FOR_STATUS_RE.finditer(prod_only):
            lineno = 1 + prod_only.count("\n", 0, match.start())
            errors.append(
                f"{rel}:{lineno}: raw `.error_for_status(` forbidden in Lighter/runner/transport prod code; "
                "use `aleph_transport::http_rest::check_bounded_response_waf_and_json` or "
                "`rest_guard::{check_response_waf_and_json, get_json_waf_aware}` (ARCH-03 / LBUG-029)"
            )


_CAMEL_BOUNDARY_RE = re.compile(r"([a-z0-9])([A-Z])")
_SENSITIVE_DEBUG_IDENT_RE = re.compile(
    r"(?:secret|private_key|privkey|api_key|apikey|passphrase|password|passwd|"
    r"mnemonic|signing_key|bearer|auth_token|access_token|secret_key)",
    re.IGNORECASE,
)
_BENIGN_DEBUG_FIELD_NAMES = frozenset({"api_key_index"})
_CFG_TEST_RE = re.compile(r"^#\[\s*cfg\s*\(\s*test\s*\)\s*\]$", re.DOTALL)
_CFG_ATTR_TEST_RE = re.compile(r"^cfg_attr\s*\(\s*test\s*,", re.DOTALL)
_ATTR_DERIVE_DEBUG_RE = re.compile(r"(?:^|::|\b)derive\s*\([^)]*\bDebug\b", re.DOTALL)
_TYPE_DECL_RE = re.compile(
    r"(?:(?:\$[A-Za-z_][A-Za-z0-9_]*|pub(?:\s*\([^)]*\))?)\s+)?(struct|enum)\s+(?:r#)?(\$?[A-Za-z_][A-Za-z0-9_]*)"
)
_NAMED_FIELD_RE = re.compile(
    r"^(?:(?:\$[A-Za-z_][A-Za-z0-9_]*|pub(?:\s*\([^)]*\))?)\s+)?(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*:"
)
_VARIANT_IDENT_RE = re.compile(r"^(?:r#)?([A-Za-z_][A-Za-z0-9_]*)")
_RUST_IDENT_TOKEN_RE = re.compile(r"(?:r#)?([A-Za-z_][A-Za-z0-9_]*)")
_TUPLE_SKIP_KEYWORDS = frozenset({"pub", "crate", "super", "self", "mut", "dyn", "impl", "const", "ref"})

# Explicit minimal allowlist of verified non-secret public fields on existing Debug-derived types.
# Format: `(repo_relative_path, type_name, field_name)`.
DEBUG_SECRET_FIELD_ALLOWLIST: frozenset[tuple[str, str, str]] = frozenset(
    {
        # Arcus `api_key` is the hex-encoded Ed25519 public verifying key
        # (`self.key.verifying_key().to_bytes()`), sent in public `X-API-Key` headers.
        ("src/exchanges/arcus/ws_codec.rs", "ArcusWsSignedPost", "api_key"),
    }
)


def _is_sensitive_debug_ident(ident: str) -> bool:
    normalized = _CAMEL_BOUNDARY_RE.sub(r"\1_\2", ident).lower()
    if normalized in _BENIGN_DEBUG_FIELD_NAMES:
        return False
    return _SENSITIVE_DEBUG_IDENT_RE.search(normalized) is not None


def _attr_derives_debug(attr: str) -> bool:
    if not (attr.startswith("#[") and attr.endswith("]")):
        return False
    inner = attr[2:-1].strip()
    if _CFG_ATTR_TEST_RE.match(inner):
        return False
    return _ATTR_DERIVE_DEBUG_RE.search(inner) is not None


def _check_tuple_payload_types(
    rel: str,
    owner_label: str,
    allow_owners: tuple[str, ...],
    cleaned: str,
    open_p: int,
    close_p: int,
    errors: list[str],
) -> None:
    for idx, (e_start, e_end) in enumerate(_split_top_level_commas(cleaned, open_p + 1, close_p)):
        p = _strip_leading_attributes(cleaned, e_start)
        if p >= e_end:
            continue
        snippet = cleaned[p:e_end]
        for tm in _RUST_IDENT_TOKEN_RE.finditer(snippet):
            tok = tm.group(1)
            if tok in _TUPLE_SKIP_KEYWORDS or not _is_sensitive_debug_ident(tok):
                continue
            if any(
                (rel, owner, str(idx)) in DEBUG_SECRET_FIELD_ALLOWLIST
                or (rel, owner, tok) in DEBUG_SECRET_FIELD_ALLOWLIST
                for owner in allow_owners
            ):
                continue
            lineno = 1 + cleaned.count("\n", 0, p + tm.start(1))
            errors.append(
                f"{rel}:{lineno}: `{owner_label}.{idx}` derives `Debug` wrapping sensitive type `{tok}`; "
                "implement manual redacted `fmt::Debug`"
            )
            break


def _strip_rust_comments_and_literals(src: str) -> str:
    """Replace Rust comments and string/char literals with spaces while preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(src)
    while i < n:
        ch = src[i]
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        # Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if ch in ("r", "b", "c") and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            j = i + 1 if ch == "r" else (i + 2 if i + 1 < n and src[i + 1] == "r" else -1)
            if j != -1:
                hashes = 0
                while j < n and src[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and src[j] == '"':
                    out.append(" " * (j - i + 1))
                    i = j + 1
                    closing = '"' + ("#" * hashes)
                    while i < n:
                        if src.startswith(closing, i):
                            out.append(" " * len(closing))
                            i += len(closing)
                            break
                        out.append("\n" if src[i] == "\n" else " ")
                        i += 1
                    continue
        if ch == '"':
            out.append(" ")
            i += 1
            while i < n:
                if src[i] == "\\" and i + 1 < n:
                    out.append("\n" if src[i + 1] == "\n" else "  ")
                    i += 2
                elif src[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        if ch == "'" and i + 1 < n:
            if src[i + 1] == "\\":
                end_q = src.find("'", i + 2, min(n, i + 18))
                if end_q != -1 and "\n" not in src[i:end_q]:
                    out.append(" " * (end_q - i + 1))
                    i = end_q + 1
                    continue
            elif i + 2 < n and src[i + 2] == "'" and src[i + 1] != "\n":
                out.append("   ")
                i += 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _find_matching_delim(text: str, open_pos: int, open_ch: str, close_ch: str) -> int:
    depth = 1
    i = open_pos + 1
    n = len(text)
    while i < n and depth > 0:
        if text[i] == open_ch:
            depth += 1
        elif text[i] == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return -1


def _strip_leading_attributes(text: str, pos: int) -> int:
    n = len(text)
    while pos < n:
        while pos < n and text[pos].isspace():
            pos += 1
        if text.startswith("#[", pos):
            end = _find_matching_delim(text, pos + 1, "[", "]")
            if end == -1:
                return pos
            pos = end + 1
        else:
            break
    return pos


def _split_top_level_commas(text: str, start: int, end: int) -> list[tuple[int, int]]:
    chunks: list[tuple[int, int]] = []
    cur = start
    paren = bracket = brace = angle = 0
    i = start
    while i < end:
        ch = text[i]
        if ch == "(":
            paren += 1
        elif ch == ")" and paren > 0:
            paren -= 1
        elif ch == "[":
            bracket += 1
        elif ch == "]" and bracket > 0:
            bracket -= 1
        elif ch == "{":
            brace += 1
        elif ch == "}" and brace > 0:
            brace -= 1
        elif ch == "<":
            angle += 1
        elif ch == ">" and angle > 0 and (i == start or text[i - 1] not in ("-", "=")):
            angle -= 1
        elif ch == "," and paren == 0 and bracket == 0 and brace == 0 and angle == 0:
            chunks.append((cur, i))
            cur = i + 1
        i += 1
    if cur < end:
        chunks.append((cur, end))
    return chunks


_ITEM_KEYWORDS = frozenset(
    {
        "fn",
        "struct",
        "enum",
        "trait",
        "impl",
        "mod",
        "use",
        "type",
        "const",
        "static",
        "union",
        "extern",
        "macro_rules",
    }
)
_ITEM_QUALIFIERS = frozenset({"default", "async", "unsafe"})
_IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def _is_rust_item_start(text: str, pos: int) -> bool:
    """Return True if comment/literal-stripped `text[pos:]` starts a Rust item declaration."""
    n = len(text)
    i = pos
    while i < n:
        while i < n and text[i].isspace():
            i += 1
        if i >= n:
            return False
        m = _IDENT_RE.match(text, i)
        if not m:
            return False
        word = m.group(0)
        i = m.end()
        if word == "pub":
            while i < n and text[i].isspace():
                i += 1
            if i < n and text[i] == "(":
                end_p = _find_matching_delim(text, i, "(", ")")
                if end_p == -1:
                    return False
                i = end_p + 1
            continue
        if word in _ITEM_QUALIFIERS:
            continue
        return word in _ITEM_KEYWORDS
    return False


def _skip_item_body(text: str, pos: int) -> int:
    """Skip one Rust item, struct field, enum variant, or statement following `#[cfg(test)]`.

    Item declarations (`fn`, `struct`, `enum`, `impl`, `mod`, `use`, ...) may contain commas in
    `where` clauses before their `{...}` body or `;`, so they terminate only on top-level `{...}`
    (plus trailing `;` for `use foo::{...};`), `;`, or an unexpected enclosing `}`.
    Non-item targets (struct fields, enum variants, match arms) also terminate at a top-level `,`
    (respecting balanced `<...>`) or before the enclosing `}` so they never swallow following
    production items.
    """
    n = len(text)
    is_item = _is_rust_item_start(text, pos)
    i = pos
    paren = 0
    bracket = 0
    angle = 0
    in_value_expr = False
    while i < n:
        ch = text[i]
        if ch == "(":
            paren += 1
        elif ch == ")":
            if paren == 0:
                return i
            paren -= 1
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            if bracket == 0:
                return i
            bracket -= 1
        elif paren == 0 and bracket == 0:
            if not is_item:
                if ch == "=" and i + 1 < n and text[i + 1] == ">":
                    # Reset any `<` from a match-arm `if a < b =>` guard before scanning the arm body.
                    angle = 0
                    in_value_expr = False
                    i += 2
                    continue
                if (
                    angle == 0
                    and ch == "="
                    and (i == pos or text[i - 1] not in ("=", "!", "<", ">"))
                    and (i + 1 >= n or text[i + 1] not in ("=", ">"))
                ):
                    # After `=` (e.g. enum discriminant `1 << 7,`), ignore `<`/`>` shifts/comparisons.
                    in_value_expr = True
                    i += 1
                    continue
                if not in_value_expr:
                    if ch == "<":
                        angle += 1
                        i += 1
                        continue
                    if ch == ">" and angle > 0 and (i == pos or text[i - 1] not in ("-", "=")):
                        angle -= 1
                        i += 1
                        continue
            if ch == "{":
                end = _find_matching_delim(text, i, "{", "}")
                if end == -1:
                    return n
                after = end + 1
                k = after
                while k < n and text[k].isspace():
                    k += 1
                if k < n and ((is_item and text[k] == ";") or (not is_item and text[k] in (",", ";"))):
                    return k + 1
                return after
            if ch == ";":
                return i + 1
            if ch == "}":
                # Do not consume the enclosing block/struct/enum's closing brace.
                return i
            if not is_item and angle == 0 and ch == ",":
                return i + 1
        i += 1
    return n


def _check_named_fields_block(
    rel: str,
    owner_label: str,
    allow_owners: tuple[str, ...],
    cleaned: str,
    body_start: int,
    body_end: int,
    errors: list[str],
) -> None:
    for c_start, c_end in _split_top_level_commas(cleaned, body_start, body_end):
        f_pos = _strip_leading_attributes(cleaned, c_start)
        if f_pos >= c_end:
            continue
        fm = _NAMED_FIELD_RE.match(cleaned[f_pos:c_end])
        if not fm:
            continue
        field_name = fm.group(1)
        if not _is_sensitive_debug_ident(field_name):
            continue
        if any((rel, owner, field_name) in DEBUG_SECRET_FIELD_ALLOWLIST for owner in allow_owners):
            continue
        lineno = 1 + cleaned.count("\n", 0, f_pos + fm.start(1))
        errors.append(
            f"{rel}:{lineno}: `{owner_label}.{field_name}` derives `Debug` on sensitive field; "
            "implement manual redacted `fmt::Debug`"
        )


def _check_debug_secret_fields(repo_root: Path, rust_paths: set[str], errors: list[str]) -> None:
    """Reject `#[derive(..., Debug, ...)]` on non-test Rust structs, tuple structs, and enums with secret fields."""
    resolved_root = repo_root.resolve()
    for rel in sorted(rust_paths):
        if _is_test_only_rust_path(rel) or _is_local_agent_path(rel):
            continue
        rs_file = repo_root / rel
        if rs_file.is_symlink() or not rs_file.resolve().is_relative_to(resolved_root) or not rs_file.is_file():
            continue
        cleaned = _strip_rust_comments_and_literals(rs_file.read_text(encoding="utf-8"))
        n = len(cleaned)
        i = 0
        while i < n:
            if not cleaned.startswith("#[", i) or cleaned.startswith("#![", i):
                i += 1
                continue
            attrs: list[str] = []
            j = i
            while j < n:
                while j < n and cleaned[j].isspace():
                    j += 1
                if cleaned.startswith("#[", j) and not cleaned.startswith("#![", j):
                    end_attr = _find_matching_delim(cleaned, j + 1, "[", "]")
                    if end_attr == -1:
                        break
                    attrs.append(cleaned[j : end_attr + 1])
                    j = end_attr + 1
                else:
                    break
            if any(_CFG_TEST_RE.match(a) for a in attrs):
                i = _skip_item_body(cleaned, j)
                continue
            if not any(_attr_derives_debug(a) for a in attrs):
                i = j
                continue
            decl = _TYPE_DECL_RE.match(cleaned, j)
            if not decl:
                i = j
                continue
            kind, type_name = decl.group(1), decl.group(2)
            # Advance past generics and optional `where` clause to `{`, `(`, or `;`.
            k = decl.end()
            angle = 0
            paren = 0
            bracket = 0
            in_where = False
            while k < n:
                ch = cleaned[k]
                if ch == "<":
                    angle += 1
                elif ch == ">" and angle > 0 and (k == decl.end() or cleaned[k - 1] not in ("-", "=")):
                    angle -= 1
                elif ch == "[":
                    bracket += 1
                elif ch == "]" and bracket > 0:
                    bracket -= 1
                elif angle == 0 and bracket == 0 and paren == 0:
                    if ch in "{;":
                        break
                    if ch == "(" and not in_where:
                        break
                    if ch == "(":
                        paren += 1
                    elif (
                        not in_where
                        and cleaned.startswith("where", k)
                        and (k == decl.end() or not (cleaned[k - 1].isalnum() or cleaned[k - 1] == "_"))
                        and (k + 5 == n or not (cleaned[k + 5].isalnum() or cleaned[k + 5] == "_"))
                    ):
                        in_where = True
                        k += 5
                        continue
                elif ch == "(":
                    paren += 1
                elif ch == ")" and paren > 0:
                    paren -= 1
                k += 1
            if k >= n or cleaned[k] == ";":
                i = k + 1
                continue
            if cleaned[k] == "(":
                end_p = _find_matching_delim(cleaned, k, "(", ")")
                if kind == "struct" and _is_sensitive_debug_ident(type_name):
                    if (rel, type_name, "0") not in DEBUG_SECRET_FIELD_ALLOWLIST:
                        lineno = 1 + cleaned.count("\n", 0, decl.start(2))
                        errors.append(
                            f"{rel}:{lineno}: tuple struct `{type_name}` derives `Debug` with sensitive name; "
                            "implement manual redacted `fmt::Debug`"
                        )
                elif kind == "struct" and end_p != -1:
                    _check_tuple_payload_types(rel, type_name, (type_name,), cleaned, k, end_p, errors)
                i = (end_p + 1) if end_p != -1 else n
                continue
            # Braced struct or enum body.
            end_b = _find_matching_delim(cleaned, k, "{", "}")
            if end_b == -1:
                break
            if kind == "struct":
                _check_named_fields_block(rel, type_name, (type_name,), cleaned, k + 1, end_b, errors)
            else:
                for v_start, v_end in _split_top_level_commas(cleaned, k + 1, end_b):
                    v_pos = _strip_leading_attributes(cleaned, v_start)
                    if v_pos >= v_end:
                        continue
                    vm = _VARIANT_IDENT_RE.match(cleaned[v_pos:v_end])
                    if not vm:
                        continue
                    variant_name = vm.group(1)
                    after_v = v_pos + vm.end()
                    while after_v < v_end and cleaned[after_v].isspace():
                        after_v += 1
                    if after_v >= v_end:
                        continue
                    if cleaned[after_v] == "{":
                        v_brace_end = _find_matching_delim(cleaned, after_v, "{", "}")
                        if v_brace_end != -1 and v_brace_end < v_end:
                            _check_named_fields_block(
                                rel,
                                f"{type_name}::{variant_name}",
                                (f"{type_name}::{variant_name}", type_name),
                                cleaned,
                                after_v + 1,
                                v_brace_end,
                                errors,
                            )
                    elif cleaned[after_v] == "(":
                        v_paren_end = _find_matching_delim(cleaned, after_v, "(", ")")
                        if _is_sensitive_debug_ident(variant_name) and (
                            (rel, type_name, variant_name) not in DEBUG_SECRET_FIELD_ALLOWLIST
                        ):
                            lineno = 1 + cleaned.count("\n", 0, v_pos + vm.start(1))
                            errors.append(
                                f"{rel}:{lineno}: enum tuple variant `{type_name}::{variant_name}` derives "
                                "`Debug` with sensitive name; implement manual redacted `fmt::Debug`"
                            )
                        elif v_paren_end != -1 and v_paren_end < v_end:
                            _check_tuple_payload_types(
                                rel,
                                f"{type_name}::{variant_name}",
                                (f"{type_name}::{variant_name}", type_name),
                                cleaned,
                                after_v,
                                v_paren_end,
                                errors,
                            )
            i = end_b + 1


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
