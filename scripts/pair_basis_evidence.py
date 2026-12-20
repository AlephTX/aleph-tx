"""Shared validation for private, offline Pair Basis evidence bundles. No path discovery."""

from __future__ import annotations

import hashlib
import json
import re
import sys
from collections.abc import Callable
from decimal import Decimal

HEX64 = re.compile(r"[0-9a-f]{64}")


def require(condition: object, reason: str = "invalid_evidence") -> None:
    if not condition:
        raise ValueError(reason)


def amount(raw: object, *, positive: bool = False) -> Decimal:
    """No defaults, floating-point inputs, boolean coercion or unbounded exponents."""
    require(type(raw) in (int, str, Decimal), "invalid_decimal")
    token = str(raw)
    require(len(token) <= 80 and re.fullmatch(r"-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d{1,3})?", token))
    value = Decimal(token)
    require(value.is_finite() and -40 <= value.adjusted() <= 40 and len(value.as_tuple().digits) <= 40)
    require(not positive or value > 0, "non_positive")
    return value


def natural(raw: object, *, zero: bool = False) -> int:
    require(type(raw) is int and (0 if zero else 1) <= raw <= 2**64 - 1, "invalid_counter")
    return int(str(raw))


def label(raw: object) -> str:
    require(isinstance(raw, str) and raw.strip() == raw and 0 < len(raw) <= 256, "invalid_label")
    return str(raw)


def _unique(pairs: list[tuple[str, object]]) -> dict:
    data = dict(pairs)
    require(len(data) == len(pairs), "duplicate_field")
    return data


def _encode(value: object) -> str:
    if isinstance(value, Decimal) and value.is_finite():
        return format(value, "f")
    raise ValueError("invalid_json_number")


def canonical(data: dict) -> str:
    return json.dumps(data, sort_keys=True, separators=(",", ":"), allow_nan=False, default=_encode)


def digest(data: dict) -> str:
    return hashlib.sha256(canonical(data).encode()).hexdigest()


def run_stdin(analyze: Callable[[dict], dict]) -> int:
    """Only aggregates cross stdout. Malformed records can contain account strings."""
    try:
        data = json.load(sys.stdin, object_pairs_hook=_unique, parse_float=Decimal, parse_constant=Decimal)
        require(isinstance(data, dict))
        result = canonical(analyze(data))
    except (ValueError, LookupError, ArithmeticError, TypeError, AttributeError, RecursionError, OSError):
        print('{"status":"invalid_evidence"}')
        return 2
    print(result)
    return 0
