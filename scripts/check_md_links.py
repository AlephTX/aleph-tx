#!/usr/bin/env python3
"""Offline Markdown link and anchor gate (pure Python stdlib, `python3 -S` safe).

Scans tracked `.md` files (`git ls-files '*.md'`) for Markdown links `[text](target)`
and HTML `<a href="...">` links:
  - Ignores `http://`, `https://`, `mailto:`, and other non-file URI schemes.
  - Verifies relative file targets exist on disk (skipping missing paths matched by
    `.gitignore` via `git check-ignore`, e.g., local-only `.agent-state/` artifacts).
  - For `.md` targets with `#anchor`, verifies the fragment matches a GitHub-style
    heading slug or an explicit `<a id="...">` / `<a name="...">` / `id="..."` anchor.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import unicodedata
from pathlib import Path
from urllib.parse import unquote

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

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


def list_tracked_markdown_files(repo_root: Path) -> list[Path]:
    """List tracked `.md` files via `git ls-files`, falling back to globbing if not a git repo."""
    if (repo_root / ".git").exists():
        proc = subprocess.run(
            ["git", "-C", str(repo_root), "ls-files", "-z", "--", "*.md"],
            capture_output=True,
            check=False,
        )
        if proc.returncode == 0:
            entries = [entry.decode("utf-8") for entry in proc.stdout.split(b"\0") if entry]
            return [repo_root / rel for rel in sorted(entries)]
    return sorted(repo_root.rglob("*.md"))


def _git_ignored_paths(repo_root: Path, rel_paths: list[str]) -> set[str]:
    """Return the subset of `rel_paths` matched by `.gitignore`."""
    if not rel_paths or not (repo_root / ".git").exists():
        return set()
    payload = "\0".join(rel_paths).encode("utf-8") + b"\0"
    proc = subprocess.run(
        ["git", "-C", str(repo_root), "check-ignore", "--stdin", "-z"],
        input=payload,
        capture_output=True,
        check=False,
    )
    if proc.returncode not in (0, 1):
        return set()
    return {item.decode("utf-8") for item in proc.stdout.split(b"\0") if item}


def check_md_links(
    repo_root: Path = REPO_ROOT,
    files: list[Path] | None = None,
) -> tuple[list[str], int, int]:
    """Validate all local file and `#anchor` links across markdown files.

    Returns `(errors, files_checked, links_checked)`.
    """
    resolved_root = repo_root.resolve()
    md_files = list(files) if files is not None else list_tracked_markdown_files(resolved_root)
    anchor_cache: dict[Path, set[str]] = {}
    missing_candidates: list[tuple[str, int, str, str | None]] = []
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

            if not path_part:
                target = abs_md
            else:
                target = (abs_md.parent / path_part).resolve()

            if not target.exists():
                rel_target: str | None = None
                try:
                    rel_target = target.relative_to(resolved_root).as_posix()
                except ValueError:
                    rel_target = None
                missing_candidates.append((src_rel, lineno, raw_target, rel_target))
                continue

            if has_hash and frag and target.suffix.lower() == ".md":
                known_anchors = anchor_cache.get(target)
                if known_anchors is None:
                    known_anchors = extract_md_anchors(target)
                    anchor_cache[target] = known_anchors
                if frag not in known_anchors:
                    errors.append(f"{src_rel}:{lineno}: broken markdown anchor '{raw_target}' (missing #{frag})")

    check_rels = [rel for _, _, _, rel in missing_candidates if rel is not None]
    ignored_rels = _git_ignored_paths(resolved_root, check_rels)
    for src_rel, lineno, raw_target, rel_target in missing_candidates:
        if rel_target is not None and rel_target in ignored_rels:
            continue
        errors.append(f"{src_rel}:{lineno}: missing link target '{raw_target}'")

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
    args = parser.parse_args(argv)
    errors, files_checked, links_checked = check_md_links(repo_root=args.root)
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
