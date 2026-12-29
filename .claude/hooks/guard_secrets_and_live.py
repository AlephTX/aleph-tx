#!/usr/bin/env python3
"""Claude Code PreToolUse hook blocking secret access, forbidden staging, and live-trading cmds.

Pure Python stdlib only (verified under `python3 -S`). Reads PreToolUse JSON on stdin
and fails closed (exit 2) on malformed payloads or policy violations.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path
from typing import Any

BLOCK_EXIT_CODE = 2

_SECRET_BASENAME_RE = re.compile(
    r"^(?:\.env(?:\..+)?|id_(?:rsa|ed25519|ecdsa)|rclone\.conf|wallet[^/\\]*\.json|"
    r".*\.(?:pem|key|p12|kdbx)|secrets?\.(?:json|toml|ya?ml))$",
    re.IGNORECASE,
)
_SAFE_ENV_TEMPLATE_RE = re.compile(r"\.env(?:\.[^.]+)?\.example$", re.IGNORECASE)
_SECRET_PATH_TOKEN_RE = re.compile(
    r"(?:^|[\s'\"=/])(?:\.env(?:\.[A-Za-z0-9_.-]+)?|[^\s'\"]+\.(?:pem|key|p12|kdbx)|"
    r"[^\s'\"]*rclone\.conf|[^\s'\"]*wallet[^\s'\"/\\]*\.json|id_rsa|id_ed25519)\b",
    re.IGNORECASE,
)

_LIVE_CMD_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("make lighter-up (live default)", re.compile(r"\bmake\b[^;&|\n]*\blighter-up\b", re.IGNORECASE)),
    ("MODE=live execution", re.compile(r"\bMODE\s*=\s*(?:live|testnet)\b", re.IGNORECASE)),
    (
        "live CLI flag (--live/--canary/--portfolio-canary/--flatten-once/--confirm-live-canary)",
        re.compile(
            r"--(?:canary-live|confirm-live-canary|live|portfolio-canary|flatten-once)\b"
            r"|--canary(?!-preflight\b)\b",
            re.IGNORECASE,
        ),
    ),
    (
        "systemctl mutation of aleph-tx live unit",
        re.compile(r"\bsystemctl\b[^;&|\n]*\b(?:start|restart|reload)\b[^;&|\n]*\baleph-tx-", re.IGNORECASE),
    ),
    (
        "destructive rm -rf command",
        re.compile(r"\brm\s+-[a-zA-Z]*[rR][a-zA-Z]*[fF]|\brm\s+-[a-zA-Z]*[fF][a-zA-Z]*[rR]\b"),
    ),
    (
        "forbidden git staging of AGENT_HANDOFF.md or .agent-state/",
        re.compile(r"\bgit\s+add\b[^;&|\n]*(?:AGENT_HANDOFF|\.agent-state|\.env)"),
    ),
    ("wildcard git add (-A/--all/.)", re.compile(r"\bgit\s+add\b(?:\s+(?:-A|--all|\.(?:\s|$)|--force|-f\b))")),
    (
        "implicit-staging git commit (-a/--all)",
        re.compile(r"\bgit\s+commit\b[^;&|\n]*(?:\s-[a-zA-Z]*a[a-zA-Z]*\b|\s--all\b)"),
    ),
)


def _is_secret_path(raw_path: str) -> bool:
    cleaned = raw_path.strip().strip("\"'")
    if not cleaned:
        return False
    name = Path(cleaned).name
    if _SAFE_ENV_TEMPLATE_RE.search(name):
        return False
    if _SECRET_BASENAME_RE.match(name):
        return True
    return False


def evaluate_hook_payload(payload: dict[str, Any]) -> tuple[bool, str]:
    """Return ``(allowed, reason)`` for a PreToolUse JSON payload."""
    tool_name = str(payload.get("tool_name") or "").strip().lower()
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        tool_input = {
            k: v
            for k, v in payload.items()
            if k in ("file_path", "path", "target_file", "notebook_path", "command", "glob")
        }

    for key in ("file_path", "path", "target_file", "notebook_path", "glob"):
        val = tool_input.get(key)
        if isinstance(val, str) and _is_secret_path(val):
            return False, f"secret or credential file access is forbidden ({val})"

    if tool_name == "bash" or "command" in tool_input:
        cmd = str(tool_input.get("command") or "")
        for desc, pat in _LIVE_CMD_PATTERNS:
            if pat.search(cmd):
                return False, f"blocked {desc}"
        for m in _SECRET_PATH_TOKEN_RE.finditer(cmd):
            tok = m.group(0).strip().strip("\"'=")
            if _is_secret_path(tok):
                return False, f"secret file access in shell command is forbidden ({tok})"

    return True, "allowed"


def _block(reason: str) -> int:
    msg = f"Blocked by guard_secrets_and_live: {reason}."
    out = {
        "decision": "block",
        "reason": msg,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": msg,
        },
    }
    print(json.dumps(out), flush=True)
    print(msg, file=sys.stderr)
    return BLOCK_EXIT_CODE


def main() -> int:
    raw = sys.stdin.read()
    if not raw.strip():
        return 0
    try:
        payload = json.loads(raw)
    except json.JSONDecodeError as exc:
        return _block(f"invalid PreToolUse JSON ({exc})")

    if not isinstance(payload, dict):
        return _block("PreToolUse payload must be a JSON object")

    allowed, reason = evaluate_hook_payload(payload)
    if allowed:
        return 0
    return _block(reason)


if __name__ == "__main__":
    raise SystemExit(main())
