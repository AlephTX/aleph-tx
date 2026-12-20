#!/usr/bin/env python3
"""Fail-closed gate blocking killed/frozen strategy families without a reopen reason.

Reads ``.agent-state/research/methodology_inventory.ndjson`` in strictly read-only
mode across both legacy 18-key envelopes and newer compact 4-key envelopes, merged
with built-in canonical killed strategy families.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

if __package__:
    from .lakehouse_grid import assert_no_sealed_reference
else:
    from lakehouse_grid import assert_no_sealed_reference

_SEALED_QUERY_RE = re.compile(r"(?<![a-z0-9])(?:sealed|vault)(?![a-z0-9])", re.IGNORECASE)

DEFAULT_INVENTORY_REL = Path(".agent-state/research/methodology_inventory.ndjson")

BLOCKED_STATUSES = frozenset(
    {
        "DEAD",
        "KILLED",
        "FROZEN",
        "REJECTED",
        "FALSIFIED",
        "DISQUALIFIED",
        "BANNED",
        "RETIRED",
    }
)

ALLOWED_STATUSES = frozenset(
    {
        "ACTIVE",
        "CANDIDATE",
        "OPEN",
        "REOPENED",
        "ALLOWED",
        "PASSED",
        "PROVISIONAL",
    }
)

CANONICAL_KILLED_FAMILIES: dict[str, dict[str, Any]] = {
    "b0_simultaneous_taker": {
        "family": "B0_simultaneous_taker",
        "status": "DEAD",
        "execution_mode": "taker",
        "kill_reason": "Simultaneous taker cross-venue execution fails fee and settling breakeven hurdle.",
        "source": "builtin",
    },
    "t50_iso0": {
        "family": "t50_iso0",
        "status": "DEAD",
        "kill_reason": "t50_iso0 isolated zero-inventory timeout arm falsified in replay validation.",
        "source": "builtin",
    },
    "paired_breakeven_exit": {
        "family": "paired_breakeven_exit",
        "status": "DEAD",
        "kill_reason": "Paired breakeven exit suffers asymmetric fill drag and adverse selection.",
        "source": "builtin",
    },
    "four_coin_cross_sectional": {
        "family": "four_coin_cross_sectional",
        "status": "DEAD",
        "kill_reason": "Four-coin cross-sectional stat-arb exhibits negative OOS IC under correlated regimes.",
        "source": "builtin",
    },
    "track01_lead_lag_defense_exp_c": {
        "family": "track01_lead_lag_defense_exp_c",
        "status": "DEAD",
        "track": "01",
        "kill_reason": "Track 01 lead-lag defense Experiment C falsified in continuous 10h validation.",
        "source": "builtin",
    },
    "track01_lead_lag_eth_sol_ioc330_w45_w48_zero_incentive": {
        "family": "track01_lead_lag_eth_sol_ioc330_w45_w48_zero_incentive",
        "status": "FALSIFIED",
        "track": "01",
        "execution_mode": "ioc",
        "kill_reason": (
            "Frozen ETH/SOL IOC entry at 330 ms with zero incentive failed after latency and L1 "
            "spread in both development pairs of windows and both registered exits. No exit search."
        ),
        "evidence_sha256": "3250a9d6929be709d20b128fbb809e8720079915be078673ea34da64b8e0b3cb",
        "source": "builtin",
    },
    "track02_arcus_x_lighter": {
        "family": "track02_arcus_x_lighter",
        "status": "DEAD",
        "track": "02",
        "venues": ["arcus", "lighter"],
        "kill_reason": "Track 02 Arcus x Lighter arbitrage falsified by fee, latency, and liquidity bounds.",
        "source": "builtin",
    },
    "track03_g4_high_freq_250rpm": {
        "family": "track03_g4_high_freq_250rpm",
        "status": "DEAD",
        "track": "03",
        "kill_reason": "Track 03 G4 high-frequency 250+ rpm turnover regime breaches L1 quota and queue bounds.",
        "source": "builtin",
    },
    "unconditional_vvv_static_hedge": {
        "family": "unconditional_vvv_static_hedge",
        "status": "DEAD",
        "kill_reason": "Unconditional VVV static hedge fails negative carry and directional squeeze stress.",
        "source": "builtin",
    },
}


class DeadHypothesisError(ValueError):
    """Raised when a killed or invalid hypothesis family is invoked without reopening justification."""


def _resolve_inventory_path(inventory_path: Path | str | None) -> Path:
    if inventory_path is not None:
        return Path(inventory_path)
    cwd_candidate = Path.cwd() / DEFAULT_INVENTORY_REL
    if cwd_candidate.exists():
        return cwd_candidate
    repo_candidate = Path(__file__).resolve().parent.parent / DEFAULT_INVENTORY_REL
    return repo_candidate


def _first_non_empty(mapping: dict[str, Any], keys: tuple[str, ...]) -> str:
    for key in keys:
        val = mapping.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    return ""


def _label(value: Any) -> str | None:
    """Bounded categorical labels only. Do not expose freeform ledger text."""
    if not isinstance(value, str):
        return None
    value = value.strip().casefold().replace("-", "_")
    if re.fullmatch(r"[\w.]{1,96}", value) and not re.search(r"[0-9a-f]{32,}", value):
        return value
    return None


def _labels(values: Any) -> list[str]:
    if isinstance(values, str):
        values = [values]
    if not isinstance(values, list) or len(values) > 32:
        return []
    tags = [_label(item) for item in values]
    if None in tags:
        return []
    return sorted({tag for tag in tags if tag})


def _track(value: Any) -> str | None:
    token = _label(str(value) if type(value) is int else value)
    known = re.fullmatch(r"(?:track_?)?0?([123])(?:_\w+)?", token or "")
    return f"0{known[1]}" if known else token


def _failure_tags(fields: dict[str, Any]) -> list[str]:
    explicit = fields.get("failure_tags") or fields.get("failure_mechanism")
    if explicit:
        return _labels(explicit)
    # Parse only the runner's machine fields. Do not infer causes from legacy prose.
    reason = _first_non_empty(fields, ("kill_reason", "failure_reason"))
    match = re.fullmatch(r"killed=(attack_[\w,]+)(?:; first_ce=(\w+))?", reason)
    if match:
        return _labels(match[1].split(",") + ([match[2]] if match[2] else []))
    return []


def _contains_sealed_reference(value: Any) -> bool:
    try:
        assert_no_sealed_reference(value, field="research_memory")
    except ValueError:
        return True
    if isinstance(value, str):
        return bool(_SEALED_QUERY_RE.search(value))
    if isinstance(value, dict):
        return any(_contains_sealed_reference(k) or _contains_sealed_reference(v) for k, v in value.items())
    if isinstance(value, (list, tuple, set, frozenset)):
        return any(_contains_sealed_reference(item) for item in value)
    return False


def _signature(record: dict[str, Any]) -> dict[str, Any]:
    nested = record.get("structural_signature")
    fields = {**record, **nested} if isinstance(nested, dict) else record
    venues = fields.get("venues") or fields.get("venue")
    if not venues:
        venues = [
            v
            for v in (fields.get("primary_venue"), fields.get("hedge_venue"))
            if v is not None and (not isinstance(v, str) or v.strip())
        ]
    return {
        "track": _track(fields.get("track")),
        "venues": _labels(venues),
        "regime": _label(fields.get("session_regime") or fields.get("regime")),
        "execution_mode": _label(fields.get("execution_mode") or fields.get("execution")),
        "cost_model": _label(fields.get("cost_model") or fields.get("cost_assumption")),
        "failure_tags": _failure_tags(fields),
        "evidence_version": _label(fields.get("evidence_version")),
    }


def _normalize_record(raw: dict[str, Any], line_no: int) -> dict[str, Any] | None:
    merged: dict[str, Any] = {}
    payload = raw.get("payload")
    if isinstance(payload, dict):
        merged.update(payload)
    merged.update(raw)

    family = _first_non_empty(
        merged,
        (
            "strategy_family",
            "family",
            "hypothesis_family",
            "hypothesis",
            "strategy",
            "name",
            "arm_id",
        ),
    )
    if not family:
        return None

    status_raw = _first_non_empty(merged, ("status", "verdict", "state", "outcome", "decision"))
    status = status_raw.upper() if status_raw else ""

    explicit_kill_reason = _first_non_empty(
        merged,
        ("kill_reason", "failure_reason"),
    )
    kill_reason = explicit_kill_reason or _first_non_empty(
        merged,
        ("reason", "summary", "notes", "message"),
    )
    if not status:
        if explicit_kill_reason:
            status = "DEAD"
        else:
            return None

    evidence_sha256 = _first_non_empty(
        merged,
        ("evidence_sha256", "sha256", "manifest_sha256", "report_sha256"),
    )
    observed_utc = _first_non_empty(
        merged,
        ("observed_utc", "recorded_at_utc", "ts_utc", "timestamp_utc", "timestamp"),
    )
    reopen_reason = _first_non_empty(merged, ("reopen_reason",))

    return {
        "family": family,
        "key": family.lower(),
        "status": status,
        "kill_reason": kill_reason,
        "evidence_sha256": evidence_sha256,
        "observed_utc": observed_utc,
        "reopen_reason": reopen_reason,
        "line_no": line_no,
        "envelope_keys": len(raw),
        "signature": _signature(merged),
        "_holdout_blocked": _contains_sealed_reference(merged),
    }


def load_inventory_records(inventory_path: Path | str | None = None) -> list[dict[str, Any]]:
    """Read and normalize strategy records from methodology_inventory.ndjson (read-only).

    Missing files are handled gracefully by returning an empty list.
    """
    path = _resolve_inventory_path(inventory_path)
    if not path.is_file():
        return []

    records: list[dict[str, Any]] = []
    with path.open("r", encoding="utf-8") as handle:
        for line_no, line in enumerate(handle, start=1):
            stripped = line.strip()
            if not stripped:
                continue
            try:
                obj = json.loads(stripped)
            except json.JSONDecodeError:
                continue
            if not isinstance(obj, dict):
                continue
            norm = _normalize_record(obj, line_no)
            if norm is not None:
                records.append(norm)
    return records


def build_family_registry(inventory_path: Path | str | None = None) -> dict[str, dict[str, Any]]:
    """Merge built-in canonical killed families with dynamic NDJSON inventory entries."""
    return _merge_family_registry(load_inventory_records(inventory_path))


def _merge_family_registry(records: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    registry: dict[str, dict[str, Any]] = {
        key: dict(entry) for key, entry in CANONICAL_KILLED_FAMILIES.items()
    }

    for rec in records:
        key = rec["key"]
        existing = registry.get(key)
        is_builtin = existing is not None and "builtin" in str(existing.get("source", ""))
        source = "builtin+ndjson" if is_builtin else "ndjson"

        # A run with incomplete evidence does not reopen a family or replace its kill evidence.
        if existing and existing["status"] in BLOCKED_STATUSES and rec["status"] not in BLOCKED_STATUSES:
            if rec["status"] not in ALLOWED_STATUSES or not rec["reopen_reason"]:
                continue

        merged_entry: dict[str, Any] = {
            "family": existing["family"] if existing else rec["family"],
            "status": rec["status"],
            "kill_reason": rec["kill_reason"] or (existing.get("kill_reason", "") if existing else ""),
            "evidence_sha256": rec["evidence_sha256"],
            "observed_utc": rec["observed_utc"],
            "reopen_reason": rec["reopen_reason"],
            "line_no": rec["line_no"],
            "source": source,
            "builtin_killed": is_builtin,
        }
        if is_builtin and rec["status"] not in ALLOWED_STATUSES:
            merged_entry["status"] = "DEAD"
        registry[key] = merged_entry

    return registry


def query_research_memory(
    repo_root: Path, /, *, track: str | None = None, venues: list[str] | None = None,
    regime: str | None = None, execution_mode: str | None = None, cost_model: str | None = None,
    failure_tags: list[str] | None = None, keywords: list[str] | None = None,
    evidence_version: str | None = None, limit: int = 20,
) -> dict[str, Any]:
    """Find related historical failures, independent of family name. Never authorize a hypothesis."""
    if type(limit) is not int or not 1 <= limit <= 50:
        raise ValueError("limit must be an integer from 1 to 50")
    fields = {"track": track, "regime": regime, "execution_mode": execution_mode,
              "cost_model": cost_model, "evidence_version": evidence_version}
    if _contains_sealed_reference(
        {"fields": fields, "venues": venues, "failure_tags": failure_tags, "keywords": keywords}
    ):
        raise ValueError("Sealed holdout references are forbidden in query_research_memory")
    selectors = {key: _label(value) for key, value in fields.items() if value is not None}
    if None in selectors.values():
        raise ValueError("Invalid research label")
    if track is not None:
        selectors["track"] = _track(track)
    for values in (venues, failure_tags, keywords):
        if values is not None and (not isinstance(values, list) or not 1 <= len(values) <= 16
                                   or not all(_label(v) for v in values)):
            raise ValueError("Expected 1 to 16 categorical labels")
    if not (selectors or venues or failure_tags or keywords):
        raise ValueError("Provide at least one research filter")
    wanted_venues = _labels(venues)
    wanted_tags = set(_labels(failure_tags))
    terms = _labels(keywords)

    # MCP exposes no path parameter. Never follow an inventory link or read referenced artifacts.
    path = repo_root
    try:
        for component in DEFAULT_INVENTORY_REL.parts:
            path = path / component
            if path.is_symlink():
                raise ValueError("Inventory links are unsupported")
        available = path.is_file()
        if available and path.stat().st_nlink != 1:
            raise ValueError("Inventory links are unsupported")
        records = load_inventory_records(path) if available else []
    except (OSError, UnicodeError) as exc:
        raise ValueError("Research inventory unavailable") from exc
    visible_records = [r for r in records if not r.get("_holdout_blocked")]
    current = _merge_family_registry(visible_records)
    history = [*reversed(visible_records), *CANONICAL_KILLED_FAMILIES.values()]
    matches: list[dict[str, Any]] = []
    total = 0
    for item in history:
        if item["status"] not in BLOCKED_STATUSES:
            continue
        if item.get("_holdout_blocked") or ("_holdout_blocked" not in item and _contains_sealed_reference(item)):
            continue
        sig = item.get("signature") or _signature(item)
        if any(sig[k] != v for k, v in selectors.items()):
            continue
        if wanted_venues and wanted_venues != sig["venues"]:
            continue
        if not wanted_tags.issubset(sig["failure_tags"]):
            continue
        family = _label(item["family"])
        # Keywords only inspect already-public categorical fields, never raw notes or kill reasons.
        labels = [family, *sig["venues"], *sig["failure_tags"], *(sig[k] for k in fields)]
        if not all(any(label and term in label for label in labels) for term in terms):
            continue
        total += 1
        if len(matches) < limit:
            evidence = item.get("evidence_sha256", "")
            current_status = current[item["family"].lower()]["status"]
            matches.append({
                "family": family, "status": item["status"],
                "current_status": current_status if current_status in ALLOWED_STATUSES | BLOCKED_STATUSES else None,
                "signature": sig, "source": item.get("source", "ndjson"),
                "unknown_fields": sorted(k for k, v in sig.items() if not v),
                "line_no": item.get("line_no"),
                "evidence_sha256": evidence if re.fullmatch("[0-9a-fA-F]{64}", evidence) else None,
            })
    return {
        "advisory_only": True, "inventory_available": available, "match_count": total,
        "truncated": total > limit, "matches": matches,
        "review_question": "Which verifiable condition changed since the earlier failure?",
    }


def assert_hypothesis_allowed(
    family: str,
    *,
    reopen_reason: str | None = None,
    inventory_path: Path | str | None = None,
) -> dict[str, Any]:
    """Fail closed if ``family`` is killed/frozen unless non-empty ``reopen_reason`` is given."""
    if not isinstance(family, str) or not family.strip():
        raise DeadHypothesisError("Strategy family must be a non-empty string.")

    clean_family = family.strip()
    clean_reopen = reopen_reason.strip() if isinstance(reopen_reason, str) else ""

    registry = build_family_registry(inventory_path)
    entry = registry.get(clean_family.lower())

    if entry is None:
        return {
            "allowed": True,
            "family": clean_family,
            "status": "UNREGISTERED",
            "reopened": False,
            "source": "none",
        }

    status = str(entry.get("status", "")).upper()
    is_blocked = status in BLOCKED_STATUSES or bool(entry.get("builtin_killed") and status not in ALLOWED_STATUSES)

    if not is_blocked:
        return {
            "allowed": True,
            "family": entry["family"],
            "status": status,
            "reopened": False,
            "source": entry.get("source", "ndjson"),
            "evidence_sha256": entry.get("evidence_sha256", ""),
            "observed_utc": entry.get("observed_utc", ""),
        }

    if clean_reopen:
        return {
            "allowed": True,
            "family": entry["family"],
            "status": status,
            "reopened": True,
            "reopen_reason": clean_reopen,
            "kill_reason": entry.get("kill_reason", ""),
            "source": entry.get("source", "builtin"),
            "evidence_sha256": entry.get("evidence_sha256", ""),
            "observed_utc": entry.get("observed_utc", ""),
        }

    details = [
        (
            f"Blocked killed/frozen hypothesis family '{entry['family']}' "
            f"(status={status}, source={entry.get('source', 'unknown')})."
        )
    ]
    if entry.get("kill_reason"):
        details.append(f"kill_reason={entry['kill_reason']}")
    if entry.get("evidence_sha256"):
        details.append(f"evidence_sha256={entry['evidence_sha256']}")
    if entry.get("line_no"):
        details.append(f"inventory_line={entry['line_no']}")
    details.append("Provide explicit non-empty --reopen-reason '<structural change>' to override.")
    raise DeadHypothesisError(" ".join(details))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--family", required=True, help="Strategy hypothesis family identifier")
    parser.add_argument(
        "--reopen-reason",
        default=None,
        help="Explicit non-empty structural reason required to reopen a killed/frozen family",
    )
    parser.add_argument(
        "--inventory",
        type=Path,
        default=None,
        help="Optional path to methodology_inventory.ndjson (read-only)",
    )
    args = parser.parse_args(argv)

    try:
        result = assert_hypothesis_allowed(
            args.family,
            reopen_reason=args.reopen_reason,
            inventory_path=args.inventory,
        )
    except DeadHypothesisError as exc:
        err_payload = {
            "allowed": False,
            "family": args.family,
            "error": str(exc),
        }
        print(json.dumps(err_payload, sort_keys=True), flush=True)
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    print(json.dumps(result, sort_keys=True), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
