#!/usr/bin/env python3
"""Race-safe lock, line/entry bound, and sensitive-data guard for AGENT_HANDOFF.md.

Stdlib-only (`python3 -E -S -B` safe). Prevents multi-agent concurrent edits from
overwriting newer commits/handoff entries, enforces Section 1 < 80 lines and
Section 2 <= 10 entries (archiving overflow verbatim), and blocks accidental
credential/IP leaks before atomic write or scp sync.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Sequence
from json import dumps as json_dumps
from pathlib import Path
from typing import Any

_PRIVATE_KEY_HEADER_RE = re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")
_BEARER_RE = re.compile(r"\bBearer\s+[A-Za-z0-9._\-]{12,}")
_ACCOUNT_INDEX_RE = re.compile(r"\b(?:account_index|LIGHTER_ACCOUNT_INDEX|ARCUS_ACCOUNT_INDEX)\s*[=:]\s*\d+\b")
_ENV_SECRET_RE = re.compile(
    r"\b(?:[A-Z0-9_]*(?:PRIVATE_KEY|SECRET|API_KEY|CONTROL_TOKEN|PASSWORD)[A-Z0-9_]*)\s*=\s*(?:0x)?[A-Za-z0-9+/_=\-]{16,}"
)
_IPV4_RE = re.compile(r"(?<![.\d])(\d{1,3}(?:\.\d{1,3}){3})(?![.\d])")


def _file_sha256(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def parse_handoff(text: str) -> tuple[int, list[str], str]:
    """Return (sec1_lines, sec2_entry_blocks, header_and_sec1_prefix_with_sec2_heading)."""
    lines = text.splitlines(keepends=True)
    sec2_idx = next((i for i, line in enumerate(lines) if line.startswith("## 2.")), None)
    if sec2_idx is None:
        raise ValueError("missing '## 2.' section heading in handoff file")

    body_lines = lines[sec2_idx + 1 :]
    entries: list[str] = []
    cur: list[str] = []
    for line in body_lines:
        if line.startswith("### "):
            if cur:
                entries.append("".join(cur).strip("\n"))
            cur = [line]
        elif cur:
            if line.strip() == "---" and any(ln.strip() for ln in cur[1:]):
                entries.append("".join(cur).rstrip("\n"))
                cur = []
            else:
                cur.append(line)
    if cur:
        entries.append("".join(cur).rstrip("\n"))

    # Strip trailing horizontal separators from each entry block cleanly.
    cleaned_entries: list[str] = []
    for entry in entries:
        entry_lines = entry.splitlines()
        while entry_lines and entry_lines[-1].strip() in ("", "---"):
            entry_lines.pop()
        while entry_lines and not entry_lines[0].strip():
            entry_lines.pop(0)
        if entry_lines:
            cleaned_entries.append("\n".join(entry_lines))

    prefix = "".join(lines[: sec2_idx + 1])
    return sec2_idx, cleaned_entries, prefix


def scan_sensitive(text: str) -> list[str]:
    """Return human-readable findings if private keys, tokens, indices, or non-loopback IPs appear."""
    findings: list[str] = []
    for idx, line in enumerate(text.splitlines(), start=1):
        if _PRIVATE_KEY_HEADER_RE.search(line):
            findings.append(f"line {idx}: PEM private key header")
        if _BEARER_RE.search(line):
            findings.append(f"line {idx}: Bearer token")
        if _ACCOUNT_INDEX_RE.search(line):
            findings.append(f"line {idx}: explicit numeric account_index assignment")
        if _ENV_SECRET_RE.search(line):
            findings.append(f"line {idx}: explicit secret/private-key assignment")
        for match in _IPV4_RE.finditer(line):
            ip = match.group(1)
            if ip in ("127.0.0.1", "0.0.0.0"):
                continue
            octets = [int(part) for part in ip.split(".")]
            if all(0 <= part <= 255 for part in octets):
                # Ignore semantic version strings like `1.100.0` (only 3 segments, won't match) or OID-like?
                findings.append(f"line {idx}: non-loopback IPv4 {ip}")
    return findings


def validate_handoff(
    text: str,
    *,
    max_sec1_lines: int = 80,
    max_sec2_entries: int = 10,
) -> dict[str, Any]:
    """Validate structure bounds and secret hygiene for AGENT_HANDOFF.md."""
    errors: list[str] = []
    sec1_lines = -1
    sec2_entries = -1
    try:
        sec1_lines, entries, _ = parse_handoff(text)
        sec2_entries = len(entries)
        if sec1_lines >= max_sec1_lines:
            errors.append(f"section 1 has {sec1_lines} lines (must be < {max_sec1_lines})")
        if sec2_entries > max_sec2_entries:
            errors.append(f"section 2 has {sec2_entries} entries (must be <= {max_sec2_entries})")
    except ValueError as exc:
        errors.append(str(exc))

    sensitive = scan_sensitive(text)
    errors.extend(sensitive)
    return {
        "passed": not errors,
        "sha256": _file_sha256(text),
        "sec1_lines": sec1_lines,
        "sec2_entries": sec2_entries,
        "errors": errors,
    }


def _atomic_write_text(path: Path, content: str) -> None:
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp_path, 0o644)
        os.replace(tmp_path, path)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _append_archive(archive_path: Path, overflow_entries: list[str]) -> None:
    if not overflow_entries:
        return
    archive_path.parent.mkdir(parents=True, exist_ok=True)
    existing = archive_path.read_text(encoding="utf-8") if archive_path.exists() else ""
    chunk = "\n\n".join(entry.strip() for entry in overflow_entries) + "\n"
    prefix = ""
    if existing and not existing.endswith("\n\n"):
        prefix = "\n" if existing.endswith("\n") else "\n\n"
    _atomic_write_text(archive_path, existing + prefix + chunk)


def prepend_handoff_entry(
    file_path: Path,
    archive_path: Path,
    new_entry_text: str,
    *,
    expect_sha256: str | None = None,
    max_sec1_lines: int = 80,
    max_sec2_entries: int = 10,
    sync_dest: str | None = None,
) -> tuple[int, dict[str, Any]]:
    """Atomically prepend one Section-2 entry under flock, archive overflow, validate, and optionally sync."""
    normalized_entry = new_entry_text.strip()
    if not normalized_entry.startswith("### "):
        return 1, {"passed": False, "errors": ["new entry must start with '### '"]}

    lock_path = file_path.with_name(f"{file_path.name}.lock")
    with lock_path.open("a+", encoding="utf-8") as lock_fh:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        current_text = file_path.read_text(encoding="utf-8")
        current_sha = _file_sha256(current_text)
        if expect_sha256 and current_sha != expect_sha256.strip().lower():
            return 2, {
                "passed": False,
                "conflict": True,
                "expected_sha256": expect_sha256.strip().lower(),
                "actual_sha256": current_sha,
                "errors": ["concurrent edit detected: sha256 mismatch"],
            }

        _, entries, prefix = parse_handoff(current_text)
        updated_entries = [normalized_entry, *entries]
        kept = updated_entries[:max_sec2_entries]
        overflow = updated_entries[max_sec2_entries:]

        new_text = prefix.rstrip("\n") + "\n\n" + "\n\n---\n\n".join(kept) + "\n\n---\n"
        report = validate_handoff(new_text, max_sec1_lines=max_sec1_lines, max_sec2_entries=max_sec2_entries)
        if not report["passed"]:
            return 1, report

        _append_archive(archive_path, overflow)
        _atomic_write_text(file_path, new_text)

        remote_sha = None
        if sync_dest:
            if ":" not in sync_dest:
                return 1, {**report, "passed": False, "errors": [f"invalid --sync-dest: {sync_dest}"]}
            host, remote_path = sync_dest.split(":", 1)
            subprocess.run(["scp", "-q", str(file_path), sync_dest], check=True)
            sha_proc = subprocess.run(
                ["ssh", host, "sha256sum", remote_path],
                capture_output=True,
                text=True,
                check=True,
            )
            remote_sha = sha_proc.stdout.strip().split()[0]
            if remote_sha != report["sha256"]:
                return 1, {
                    **report,
                    "passed": False,
                    "remote_sha256": remote_sha,
                    "errors": [f"remote sha256 mismatch after scp: {remote_sha} != {report['sha256']}"],
                }

        return 0, {
            **report,
            "archived_count": len(overflow),
            "remote_sha256": remote_sha,
        }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_check = sub.add_parser("check", help="Validate AGENT_HANDOFF.md line/entry bounds and secret hygiene")
    p_check.add_argument("--file", type=Path, required=True)
    p_check.add_argument("--max-sec1", type=int, default=80)
    p_check.add_argument("--max-sec2", type=int, default=10)

    p_pre = sub.add_parser("prepend", help="Atomically prepend a Section-2 entry and archive overflow")
    p_pre.add_argument("--file", type=Path, required=True)
    p_pre.add_argument("--archive", type=Path, required=True)
    p_pre.add_argument("--entry-file", type=Path, required=True)
    p_pre.add_argument("--expect-sha256", default=None)
    p_pre.add_argument("--max-sec1", type=int, default=80)
    p_pre.add_argument("--max-sec2", type=int, default=10)
    p_pre.add_argument("--sync-dest", default=None)

    args = parser.parse_args(argv)
    if args.cmd == "check":
        text = args.file.read_text(encoding="utf-8")
        res = validate_handoff(text, max_sec1_lines=args.max_sec1, max_sec2_entries=args.max_sec2)
        print(json_dumps(res, ensure_ascii=False))
        return 0 if res["passed"] else 1

    entry_text = args.entry_file.read_text(encoding="utf-8")
    code, res = prepend_handoff_entry(
        args.file,
        args.archive,
        entry_text,
        expect_sha256=args.expect_sha256,
        max_sec1_lines=args.max_sec1,
        max_sec2_entries=args.max_sec2,
        sync_dest=args.sync_dest,
    )
    print(json_dumps(res, ensure_ascii=False))
    return code


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
