#!/usr/bin/env python3
"""Claude Code PreToolUse hook guarding sealed W41-W43 holdout market data.

Reads a PreToolUse JSON payload from stdin and blocks tools attempting to read
or query raw/Bronze/Silver W41, W42, or W43 market data paths unless
``ALEPH_ALLOW_SEALED_EVAL=1`` is explicitly set in the environment.

Preregistration manifests, documentation, metadata JSONs, and repository source
or test files mentioning W41-W43 remain allowed.
"""

from __future__ import annotations

import json
import os
import re
import sys
from pathlib import Path
from typing import Any

ENV_ALLOW_VAR = "ALEPH_ALLOW_SEALED_EVAL"
BLOCK_EXIT_CODE = 2

_SEALED_WINDOW_RE = re.compile(r"(?<![a-z0-9])w4[123](?![a-z0-9])", re.IGNORECASE)
_MARKET_EXT_RE = re.compile(
    r"\.(?:parquet|ndjson(?:\.(?:gz|zst|bz2|xz))?|parquet\.tar|tar(?:\.(?:gz|zst))?|duckdb|sqlite3?|db|zst|gz)$",
    re.IGNORECASE,
)
_MARKET_DIR_RE = re.compile(
    r"(?:^|[/\\])(?:10_bronze_raw|20_silver_normalized|tokyo_holdout_vault|"
    r"bbo_quotes|public_trades|funding_and_ctx|feed_lifecycle|parquet|bronze|silver)(?:[/\\]|$)|campaign_id=",
    re.IGNORECASE,
)
_CAMPAIGN_DATA_PREFIX_RE = re.compile(r"tokyo-(?:crypto|rwa|bulk)-", re.IGNORECASE)
_SAFE_CODE_OR_DOC_EXT_RE = re.compile(
    r"\.(?:md|rst|txt|py|rs|go|ts|tsx|js|toml|ya?ml|sh)$",
    re.IGNORECASE,
)
_SAFE_JSON_NAME_RE = re.compile(
    r"(?:prereg|metadata|manifest|readiness|schema|addendum|status|summary|inventory|config)",
    re.IGNORECASE,
)
_SAFE_REPO_DIR_RE = re.compile(
    r"(?:^|[/\\])(?:docs|scripts|\.claude|src|deploy|examples|campaigns)(?:[/\\]|$)",
    re.IGNORECASE,
)
_QUOTED_STR_RE = re.compile(r"""['"]([^'"]+)['"]""")


def _strip_token(raw: str) -> str:
    return raw.strip().strip("\"'`,;()[]{}")


def _is_token_blocked(raw_token: str) -> tuple[bool, str]:
    token = _strip_token(raw_token)
    if not token or not _SEALED_WINDOW_RE.search(token):
        return False, ""

    # Market data file extensions (e.g. .parquet, .ndjson.gz, .ndjson.zst, .duckdb)
    # containing sealed window tokens are always blocked unless override env is set.
    if _MARKET_EXT_RE.search(token):
        return True, f"sealed market data file path: {token}"

    # Explicitly allow repository docs/code/tests outside market-data directories.
    is_market_dir = bool(_MARKET_DIR_RE.search(token))
    if not is_market_dir and _SAFE_CODE_OR_DOC_EXT_RE.search(token):
        return False, ""

    # Allow preregistration / metadata / manifest JSON files outside market-data payloads.
    if token.lower().endswith(".json"):
        name = Path(token).name
        if _SAFE_JSON_NAME_RE.search(name) and not _MARKET_DIR_RE.search(token):
            return False, ""
        if _SAFE_REPO_DIR_RE.search(token) and not is_market_dir:
            return False, ""
        return True, f"non-metadata sealed JSON path: {token}"

    # Allow safe repo directories (docs/, scripts/, .claude/, campaigns/) for Glob/Grep
    # when not targeting market-data directories or extensions.
    if _SAFE_REPO_DIR_RE.search(token) and not is_market_dir:
        return False, ""

    if is_market_dir or _CAMPAIGN_DATA_PREFIX_RE.search(token):
        return True, f"sealed raw/Silver holdout path: {token}"

    # Fail closed on any remaining ambiguous path/token referencing w41/w42/w43.
    return True, f"sealed W41-W43 holdout reference: {token}"


def _inspect_command(command: str) -> tuple[bool, str]:
    if not _SEALED_WINDOW_RE.search(command):
        return False, ""

    candidates: list[str] = []
    for m in _QUOTED_STR_RE.finditer(command):
        candidates.append(m.group(1))
    candidates.extend(command.split())

    for cand in candidates:
        blocked, reason = _is_token_blocked(cand)
        if blocked:
            return True, reason

    # Catch inline SQL or python expressions like read_parquet('...w41...')
    # if quoted extraction missed a sub-expression.
    if _SEALED_WINDOW_RE.search(command) and (
        "read_parquet" in command.lower() or "parquet" in command.lower() or "ndjson" in command.lower()
    ):
        for piece in re.split(r"[\s()'\"=]+", command):
            blocked, reason = _is_token_blocked(piece)
            if blocked:
                return True, reason

    return False, ""


def _iter_strings(obj: Any) -> list[str]:
    out: list[str] = []
    if isinstance(obj, str):
        out.append(obj)
    elif isinstance(obj, dict):
        for v in obj.values():
            out.extend(_iter_strings(v))
    elif isinstance(obj, (list, tuple)):
        for v in obj:
            out.extend(_iter_strings(v))
    return out


def evaluate_hook_payload(payload: dict[str, Any], env: dict[str, str] | None = None) -> tuple[bool, str]:
    """Return ``(allowed, reason)`` for a Claude Code PreToolUse payload."""
    environ = os.environ if env is None else env
    if environ.get(ENV_ALLOW_VAR, "").strip() == "1":
        return True, f"allowed via {ENV_ALLOW_VAR}=1"

    tool_name = str(payload.get("tool_name") or "").strip()
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        tool_input = {
            k: v
            for k, v in payload.items()
            if k in ("file_path", "path", "command", "pattern", "glob")
        }

    if tool_name.lower() == "bash" or "command" in tool_input:
        cmd = str(tool_input.get("command") or "")
        blocked, reason = _inspect_command(cmd)
        if blocked:
            return False, reason

    if tool_name.lower() == "grep":
        for key in ("path", "glob"):
            val = tool_input.get(key)
            if isinstance(val, str):
                blocked, reason = _is_token_blocked(val)
                if blocked:
                    return False, reason
        return True, "allowed"

    if tool_name.lower() == "glob":
        base_path = str(tool_input.get("path") or "")
        pattern = str(tool_input.get("pattern") or "")
        combined = f"{base_path.rstrip('/')}/{pattern.lstrip('/')}" if base_path and pattern else (base_path or pattern)
        blocked, reason = _is_token_blocked(combined)
        if blocked:
            return False, reason
        return True, "allowed"

    for key in ("file_path", "path", "target_file", "notebook_path"):
        val = tool_input.get(key)
        if isinstance(val, str):
            blocked, reason = _is_token_blocked(val)
            if blocked:
                return False, reason

    # Inspect any remaining strings in tool_input (excluding search-only pattern strings).
    filtered_input = {k: v for k, v in tool_input.items() if k != "pattern"}
    for text in _iter_strings(filtered_input):
        if " " in text and ("/" in text or "w4" in text.lower()):
            blocked, reason = _inspect_command(text)
            if blocked:
                return False, reason
        blocked, reason = _is_token_blocked(text)
        if blocked:
            return False, reason

    return True, "allowed"


def main() -> int:
    raw = sys.stdin.read()
    if not raw.strip():
        return 0
    try:
        payload = json.loads(raw)
    except json.JSONDecodeError as exc:
        msg = f"guard_sealed_holdout: invalid PreToolUse JSON on stdin ({exc}); failing closed."
        print(json.dumps({"decision": "block", "reason": msg}), flush=True)
        print(msg, file=sys.stderr)
        return BLOCK_EXIT_CODE

    if not isinstance(payload, dict):
        msg = "guard_sealed_holdout: PreToolUse payload must be a JSON object; failing closed."
        print(json.dumps({"decision": "block", "reason": msg}), flush=True)
        print(msg, file=sys.stderr)
        return BLOCK_EXIT_CODE

    allowed, reason = evaluate_hook_payload(payload)
    if allowed:
        return 0

    full_reason = (
        f"Blocked access to sealed W41-W43 holdout market data ({reason}). "
        f"W41-W43 are reserved for frozen, preregistered OOS blind evaluation only. "
        f"Set {ENV_ALLOW_VAR}=1 only for an authorized blind evaluation run."
    )
    out = {
        "decision": "block",
        "reason": full_reason,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": full_reason,
        },
    }
    print(json.dumps(out), flush=True)
    print(full_reason, file=sys.stderr)
    return BLOCK_EXIT_CODE


if __name__ == "__main__":
    raise SystemExit(main())
