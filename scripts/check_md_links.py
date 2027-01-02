#!/usr/bin/env python3
"""Offline Markdown link and anchor gate (pure Python stdlib, `python3 -S` safe).

Scans tracked `.md` files (`git ls-files '*.md'`) for Markdown links `[text](target)`
and HTML `<a href="...">` links:
  - Ignores `http://`, `https://`, `mailto:`, and other non-file URI schemes.
  - Verifies relative file targets are present in the Git index and on disk.
    Local agent-state references are exempt.
  - For `.md` targets with `#anchor`, verifies the fragment matches a GitHub-style
    heading slug or an explicit `<a id="...">` / `<a name="...">` / `id="..."` anchor.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import unicodedata
from pathlib import Path
from urllib.parse import unquote

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
ARCHIVE_DOC_PREFIX = "docs/archive/"

URI_SCHEME_RE = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")
FENCE_OPEN_RE = re.compile(r"^(`{3,}|~{3,})")
HEADING_RE = re.compile(r"^#{1,6}\s+(.*?)(?:\s+#+\s*)?$")
HTML_COMMENT_RE = re.compile(r"<!--.*?-->", re.DOTALL)
INLINE_CODE_RE = re.compile(r"(`+)([^`]|[^`].*?[^`])\1")
MD_LINK_RE = re.compile(r"!?\[[^\]]*\]\(([^)]+)\)")
HTML_HREF_RE = re.compile(r"""<a\b[^>]*\bhref\s*=\s*(?:"([^"]+)"|'([^']+)')""", re.IGNORECASE)
HTML_ANCHOR_RE = re.compile(
    r"""<(?:a|h[1-6]|div|span|p|section)\b[^>]*\b(?:id|name)\s*=\s*(?:"([^"]+)"|'([^']+)')""",
    re.IGNORECASE,
)


def github_heading_slug(heading_text: str) -> str:
    """Compute the GitHub Flavored Markdown anchor slug for a heading line."""
    text = re.sub(r"!\[([^\]]*)\]\([^)]+\)", r"\1", heading_text)
    text = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", text)
    text = text.replace("`", "")
    text = re.sub(r"<[^>]+>", "", text)
    text = text.strip().lower()
    chars: list[str] = []
    for ch in text:
        if ch == " ":
            chars.append("-")
        elif ch in ("-", "_"):
            chars.append(ch)
        elif unicodedata.category(ch)[0] in ("L", "N"):
            chars.append(ch)
    return "".join(chars)


def _strip_fenced_code_blocks(text: str) -> str:
    """Return text with fenced code blocks replaced by blank lines (preserving line numbers)."""
    out_lines: list[str] = []
    in_fence = False
    fence_char = ""
    fence_len = 0
    for line in text.splitlines():
        stripped = line.lstrip()
        if not in_fence:
            match = FENCE_OPEN_RE.match(stripped)
            if match:
                in_fence = True
                fence_char = match.group(1)[0]
                fence_len = len(match.group(1))
                out_lines.append("")
                continue
            out_lines.append(line)
        else:
            if re.match(rf"^{re.escape(fence_char)}{{{fence_len},}}\s*$", stripped):
                in_fence = False
            out_lines.append("")
    return "\n".join(out_lines)


def extract_md_anchors(md_path: Path) -> set[str]:
    """Extract all valid GitHub heading slugs and explicit HTML id/name anchors in `md_path`."""
    raw = md_path.read_text(encoding="utf-8", errors="replace")
    no_fences = _strip_fenced_code_blocks(raw)
    no_comments = HTML_COMMENT_RE.sub("", no_fences)

    anchors: set[str] = set()
    slug_counts: dict[str, int] = {}
    for line in no_comments.splitlines():
        for match in HTML_ANCHOR_RE.finditer(line):
            anchor = match.group(1) or match.group(2)
            if anchor:
                anchors.add(anchor)
        heading_match = HEADING_RE.match(line)
        if heading_match:
            slug = github_heading_slug(heading_match.group(1))
            if slug:
                count = slug_counts.get(slug, 0)
                slug_counts[slug] = count + 1
                anchors.add(slug if count == 0 else f"{slug}-{count}")
    return anchors


def _parse_md_target(raw_target: str) -> str:
    """Extract the URL/path portion from inside `(...)`, stripping optional `<...>` and title."""
    stripped = raw_target.strip()
    if not stripped:
        return ""
    if stripped.startswith("<"):
        end = stripped.find(">")
        if end != -1:
            return stripped[1:end].strip()
    parts = stripped.split(None, 1)
    return parts[0] if parts else ""


def extract_links_from_markdown(text: str) -> list[tuple[int, str]]:
    """Return `(1-based line_no, target)` pairs for markdown and HTML links outside code spans/blocks."""
    no_fences = _strip_fenced_code_blocks(text)
    no_comments = HTML_COMMENT_RE.sub(lambda m: "\n" * m.group(0).count("\n"), no_fences)

    links: list[tuple[int, str]] = []
    for lineno, line in enumerate(no_comments.splitlines(), start=1):
        clean_line = INLINE_CODE_RE.sub("", line)
        for match in MD_LINK_RE.finditer(clean_line):
            target = _parse_md_target(match.group(1))
            if target:
                links.append((lineno, target))
        for match in HTML_HREF_RE.finditer(clean_line):
            target = (match.group(1) or match.group(2) or "").strip()
            if target:
                links.append((lineno, target))
    return links


def _indexed_paths(repo_root: Path) -> set[Path] | None:
    if not (repo_root / ".git").exists():
        return None
    proc = subprocess.run(
        ["git", "-C", str(repo_root), "ls-files", "-z"],
        capture_output=True,
        check=True,
    )
    return {repo_root / os.fsdecode(item) for item in proc.stdout.split(b"\0") if item}


def _is_archive_md(md_path: Path, resolved_root: Path) -> bool:
    try:
        rel = md_path.resolve().relative_to(resolved_root).as_posix()
    except ValueError:
        return False
    return rel.startswith(ARCHIVE_DOC_PREFIX)


def check_md_links(
    repo_root: Path = REPO_ROOT,
    files: list[Path] | None = None,
    *,
    include_archive: bool = False,
) -> tuple[list[str], int, int]:
    """Validate local file and `#anchor` links across active (Zone 1) markdown files.

    Immutable historical documents under `docs/archive/` (Zone 2) are skipped as link
    sources by default (opt in via `include_archive=True`), while remaining indexed so
    links from Zone 1 docs into `docs/archive/` are strictly validated.

    Returns `(errors, files_checked, links_checked)`.
    """
    resolved_root = repo_root.resolve()
    indexed = _indexed_paths(resolved_root)
    indexed_dirs: set[Path] = set()
    if indexed is not None:
        for path in indexed:
            indexed_dirs.update(path.parents)
    if files is not None:
        md_files = list(files)
    else:
        candidates = indexed if indexed is not None else resolved_root.rglob("*.md")
        all_md = sorted(path for path in candidates if path.suffix == ".md" and path.is_file())
        md_files = all_md if include_archive else [p for p in all_md if not _is_archive_md(p, resolved_root)]
    anchor_cache: dict[Path, set[str]] = {}
    errors: list[str] = []
    links_checked = 0

    for md_file in md_files:
        abs_md = md_file.resolve()
        try:
            src_rel = abs_md.relative_to(resolved_root).as_posix()
        except ValueError:
            src_rel = abs_md.as_posix()

        text = abs_md.read_text(encoding="utf-8", errors="replace")
        for lineno, raw_target in extract_links_from_markdown(text):
            if URI_SCHEME_RE.match(raw_target):
                continue
            links_checked += 1
            path_part, has_hash, frag_raw = raw_target.partition("#")
            path_part = unquote(path_part.split("?", 1)[0])
            frag = unquote(frag_raw)

            target = Path(os.path.abspath(abs_md.parent / path_part)) if path_part else abs_md
            if target.is_relative_to(resolved_root):
                local = target.relative_to(resolved_root)
                if ".agent-state" in local.parts or local.name == "AGENT_HANDOFF.md":
                    continue
            if not target.exists() or (
                indexed is not None and target not in indexed and target not in indexed_dirs
            ):
                errors.append(f"{src_rel}:{lineno}: missing link target '{raw_target}'")
                continue

            if has_hash and frag and target.suffix.lower() == ".md":
                known_anchors = anchor_cache.get(target)
                if known_anchors is None:
                    known_anchors = extract_md_anchors(target)
                    anchor_cache[target] = known_anchors
                if frag not in known_anchors:
                    errors.append(f"{src_rel}:{lineno}: broken markdown anchor '{raw_target}' (missing #{frag})")

    errors.sort()
    return errors, len(md_files), links_checked


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Offline Markdown link & anchor verifier.")
    parser.add_argument(
        "--root",
        type=Path,
        default=REPO_ROOT,
        help="Repository root directory (default: repo root)",
    )
    parser.add_argument(
        "--include-archive",
        action="store_true",
        help="Also scan immutable historical documents under docs/archive/ as link sources",
    )
    args = parser.parse_args(argv)
    errors, files_checked, links_checked = check_md_links(
        repo_root=args.root,
        include_archive=args.include_archive,
    )
    if errors:
        for item in errors:
            print(f"MD_LINK_FAIL: {item}", file=sys.stderr)
        return 1
    print(
        json.dumps(
            {
                "passed": True,
                "schema": "alephtx_md_links_v1",
                "files_checked": files_checked,
                "links_checked": links_checked,
            },
            allow_nan=False,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
