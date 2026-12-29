#!/usr/bin/env python3
"""Claude Code PreToolUse hook guarding sealed W41-W43 holdout market data.

Reads a PreToolUse JSON payload from stdin and blocks tools attempting to read,
enumerate, wildcard-scan, script-scan, or inline-unlock sealed Bronze/Silver W41-W43
holdout market data paths unless ``ALEPH_ALLOW_SEALED_EVAL=1`` is already set by
an authorized outer environment (inline shell assignment is always blocked).

Preregistration manifests, documentation, metadata JSONs, and repository source
or test files mentioning W41-W43 remain allowed when not targeting vault/data paths.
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

_SEALED_WINDOW_RE = re.compile(
    r"(?:^|(?<![a-z0-9])|(?<=[a-z])(?=[A-Z]))(?:w|window[_-]?|win[_-]?)0*4[123](?![0-9])",
    re.IGNORECASE,
)
_EXPLICIT_NON_SEALED_WINDOW_RE = re.compile(
    r"(?<![a-z0-9])w0*(?:[1-9]|[123][0-9]|40|4[4-9]|[5-9][0-9])(?![a-z0-9])",
    re.IGNORECASE,
)
_SEALED_WILDCARD_RE = re.compile(r"(?:w0*4[*?\[].*|tokyo-(?:crypto|rwa|bulk)-w0*4[*?\[])", re.IGNORECASE)
_MARKET_EXT_RE = re.compile(
    r"\.(?:parquet|ndjson(?:\.(?:gz|zst|bz2|xz))?|parquet\.tar|tar(?:\.(?:gz|zst))?|duckdb|sqlite3?|db|zst|gz)$",
    re.IGNORECASE,
)
_MARKET_DIR_RE = re.compile(
    r"(?:^|[/\\])(?:10_bronze_raw|20_silver_normalized|tokyo_holdout_vault|sealed_holdout|"
    r"bbo_quotes|public_trades|funding_and_ctx|feed_lifecycle|parquet|bronze|silver)(?:[/\\]|$)|campaign_id=",
    re.IGNORECASE,
)
_VAULT_DIR_RE = re.compile(r"(?:tokyo_holdout_vault|deploy[/\\]sealed_holdout)", re.IGNORECASE)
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
_INLINE_SELF_UNLOCK_RE = re.compile(
    r"(?:^|[\s;|&])(?:export\s+|env\s+)?ALEPH_ALLOW_SEALED_EVAL\s*=",
    re.IGNORECASE,
)
_DIR_ENUM_CMD_RE = re.compile(
    r"(?:^|[;&|]\s*)(?:ls|find|tree|du|fd|stat|glob|walk)\b",
    re.IGNORECASE,
)
_LAKEHOUSE_SCAN_GLOB_RE = re.compile(
    r"(?:10_bronze_raw|20_silver_normalized|tokyo_holdout_vault|deploy[/\\]sealed_holdout)[^'\"\s]*[*?\[]",
    re.IGNORECASE,
)


def _strip_token(raw: str) -> str:
    return raw.strip().strip("\"'`,;()[]{}")


def _has_wildcard_for_market_dir(token: str) -> bool:
    if _SEALED_WILDCARD_RE.search(token):
        return True
    return bool(_MARKET_DIR_RE.search(token) and any(ch in token for ch in ("*", "?", "[")))


def _is_token_blocked(raw_token: str) -> tuple[bool, str]:
    token = _strip_token(raw_token)
    if not token:
        return False, ""

    is_market_dir = bool(_MARKET_DIR_RE.search(token))
    is_safe_code_or_doc = bool(_SAFE_CODE_OR_DOC_EXT_RE.search(token)) and not is_market_dir
    is_safe_repo_dir = bool(_SAFE_REPO_DIR_RE.search(token)) and not is_market_dir

    # Always block raw holdout vault paths regardless of literal w41/w42/w43 presence.
    if _VAULT_DIR_RE.search(token) and not is_safe_repo_dir and not is_safe_code_or_doc:
        return True, f"sealed holdout vault path: {token}"

    # Block wildcard globs targeting sealed windows or market data lakehouse directories.
    if _has_wildcard_for_market_dir(token):
        return True, f"wildcard market-data scan: {token}"

    if not _SEALED_WINDOW_RE.search(token):
        return False, ""

    # Market data file extensions (e.g. .parquet, .ndjson.gz, .ndjson.zst, .duckdb)
    # containing sealed window tokens are always blocked unless override env is set.
    if _MARKET_EXT_RE.search(token):
        return True, f"sealed market data file path: {token}"

    # Explicitly allow repository docs/code/tests outside market-data directories.
    if is_safe_code_or_doc:
        return False, ""

    # Allow preregistration / metadata / manifest JSON files outside market-data payloads.
    if token.lower().endswith(".json"):
        name = Path(token).name
        if _SAFE_JSON_NAME_RE.search(name) and not is_market_dir:
            return False, ""
        if is_safe_repo_dir:
            return False, ""
        return True, f"non-metadata sealed JSON path: {token}"

    # Allow safe repo directories (docs/, scripts/, .claude/, campaigns/) for Glob/Grep
    # when not targeting market-data directories or extensions.
    if is_safe_repo_dir:
        return False, ""

    if is_market_dir or _CAMPAIGN_DATA_PREFIX_RE.search(token):
        return True, f"sealed raw/Silver holdout path: {token}"

    # Fail closed on any remaining ambiguous path/token referencing w41/w42/w43.
    return True, f"sealed W41-W43 holdout reference: {token}"


def _inspect_command(command: str) -> tuple[bool, str]:
    if _INLINE_SELF_UNLOCK_RE.search(command):
        return True, "inline self-unlock of ALEPH_ALLOW_SEALED_EVAL is forbidden"

    if _VAULT_DIR_RE.search(command) and not re.search(r"setup_aleph_vault\.sh|guard_sealed_holdout\.py", command):
        return True, "direct access to tokyo_holdout_vault is forbidden"

    if _LAKEHOUSE_SCAN_GLOB_RE.search(command) or _SEALED_WILDCARD_RE.search(command):
        return True, "wildcard enumeration/query against market-data lakehouse or w4* is forbidden"

    # Block listing/enumerating shared bronze/silver dirs unless scoped to an explicit w01-w40 window.
    if _DIR_ENUM_CMD_RE.search(command) and _MARKET_DIR_RE.search(command):
        if not _EXPLICIT_NON_SEALED_WINDOW_RE.search(command):
            return True, "unscoped directory enumeration of bronze/silver market-data directories is forbidden"

    # Catch wildcard SQL read_parquet / read_ndjson / COPY queries over lakehouse dirs.
    lowered = command.lower()
    if any(k in lowered for k in ("read_parquet", "read_ndjson", "read_csv")) and _MARKET_DIR_RE.search(command):
        if not _EXPLICIT_NON_SEALED_WINDOW_RE.search(command) or "*" in command or "?" in command:
            return True, "wildcard or unscoped lakehouse SQL scan is forbidden"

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
        "read_parquet" in lowered or "parquet" in lowered or "ndjson" in lowered
    ):
        for piece in re.split(r"[\s()'\"=]+", command):
            blocked, reason = _is_token_blocked(piece)
            if blocked:
                return True, reason

    return False, ""


def _inspect_written_payload(target_path: str, content: str) -> tuple[bool, str]:
    if not content:
        return False, ""
    norm = target_path.replace("\\", "/")
    # Allow repository documentation, tests, and hook/harness sources to mention patterns cleanly.
    if re.search(r"(?:^|/)(?:docs/|\.claude/|scripts/test_|deploy/)", norm) or norm.endswith(".md"):
        return False, ""

    if _INLINE_SELF_UNLOCK_RE.search(content):
        return True, f"script embeds inline {ENV_ALLOW_VAR}= self-unlock"
    if _VAULT_DIR_RE.search(content) and _MARKET_DIR_RE.search(content):
        return True, "script references sealed tokyo_holdout_vault data"
    if _LAKEHOUSE_SCAN_GLOB_RE.search(content) or _SEALED_WILDCARD_RE.search(content):
        return True, "script embeds wildcard scan over sealed market-data directory"
    if _MARKET_DIR_RE.search(content) and _SEALED_WINDOW_RE.search(content):
        return True, "script embeds literal sealed W41-W43 market-data path"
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

    tool_name = str(payload.get("tool_name") or "").strip()
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        tool_input = {
            k: v
            for k, v in payload.items()
            if k in ("file_path", "path", "command", "pattern", "glob", "content", "new_string")
        }

    # Always block inline shell self-unlock even when evaluating env overrides.
    if tool_name.lower() == "bash" or "command" in tool_input:
        cmd = str(tool_input.get("command") or "")
        if _INLINE_SELF_UNLOCK_RE.search(cmd):
            return False, "inline self-unlock of ALEPH_ALLOW_SEALED_EVAL is forbidden"

    if environ.get(ENV_ALLOW_VAR, "").strip() == "1":
        return True, f"allowed via {ENV_ALLOW_VAR}=1"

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

    target_path = ""
    for key in ("file_path", "path", "target_file", "notebook_path"):
        val = tool_input.get(key)
        if isinstance(val, str) and val:
            target_path = target_path or val
            blocked, reason = _is_token_blocked(val)
            if blocked:
                return False, reason

    if tool_name.lower() in ("write", "edit", "multiedit"):
        for body_key in ("content", "new_string"):
            body = tool_input.get(body_key)
            if isinstance(body, str):
                blocked, reason = _inspect_written_payload(target_path, body)
                if blocked:
                    return False, reason
        edits = tool_input.get("edits")
        if isinstance(edits, list):
            for entry in edits:
                if isinstance(entry, dict) and isinstance(entry.get("new_string"), str):
                    blocked, reason = _inspect_written_payload(target_path, entry["new_string"])
                    if blocked:
                        return False, reason

    # Inspect any remaining non-pattern string fields (skipping raw write bodies already checked above).
    filtered_input = {
        k: v
        for k, v in tool_input.items()
        if k not in ("pattern", "content", "new_string", "old_string", "edits")
    }
    for text in _iter_strings(filtered_input):
        if " " in text and ("/" in text or "w4" in text.lower() or "vault" in text.lower()):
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
        f"Run via the OS-isolated blind-eval gateway (scripts/aleph_sealed_eval_gateway.py)."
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
