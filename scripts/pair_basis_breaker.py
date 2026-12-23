"""Bind a scored Pair Basis pressure run to its actual window tapes and base policy."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

if __package__:
    from .lakehouse_grid import assert_no_sealed_reference, parse_strict_window_id
    from .pair_basis_evidence import HEX64, digest, label, require
else:
    from lakehouse_grid import assert_no_sealed_reference, parse_strict_window_id
    from pair_basis_evidence import HEX64, digest, label, require


def tape_digest(tapes: dict) -> str:
    """Canonical, order-independent commitment to each window and its per-pair tapes."""
    require(isinstance(tapes, dict) and tapes, "missing_window_tapes")
    for window, value in tapes.items():
        require(window == parse_strict_window_id(window), "noncanonical_window")
        if isinstance(value, dict):
            require(value and all(HEX64.fullmatch(label(v)) and label(k) for k, v in value.items()))
        else:
            require(HEX64.fullmatch(label(value)))
    hashes = {w: digest(value) if isinstance(value, dict) else value for w, value in tapes.items()}
    require(len(set(hashes.values())) == len(hashes), "reused_window")
    return digest({"windows": hashes})


def bind_breaker(
    policy: Mapping[str, Any], center: Mapping[str, Any], variants: Sequence[tuple[Any, Any]]
) -> dict[str, Any]:
    """The producer never receives a forward registration or its expected identifiers."""
    assert_no_sealed_reference([policy, center, variants])
    require(isinstance(policy, dict) and set(policy) == {"family", "queue", "parameters"}, "invalid_policy")
    family, queue = label(policy["family"]), label(policy["queue"])
    require(queue in ("zero_ahead", "visible_ahead"), "invalid_queue")
    require(isinstance(policy["parameters"], dict) and policy["parameters"], "missing_parameters")
    fingerprint = digest(policy)
    tapes = {}
    for row in center["windows"]:
        window = parse_strict_window_id(row["window_id"])
        require(window not in tapes, "duplicate_window")
        require(row.get("policy_digest") == fingerprint, "center_policy_mismatch")
        tapes[window] = row["tape_sha256"]
    for _, variant in variants:
        require(isinstance(variant, dict) and isinstance(variant.get("windows"), list), "missing_variant")
        seen = set()
        for row in variant["windows"]:
            window = parse_strict_window_id(row["window_id"])
            require(window not in seen and window in tapes, "variant_window_mismatch")
            require(row.get("tape_sha256") == tapes[window], "variant_tape_mismatch")
            require(row.get("base_policy_digest") == fingerprint, "variant_policy_mismatch")
            seen.add(window)
        require(seen == tapes.keys(), "variant_window_mismatch")
    return {
        "family": family,
        "queue": queue,
        "policy_digest": fingerprint,
        "windows": sorted(tapes),
        "window_tapes": tapes,
        "tape_digest": tape_digest(tapes),
    }
