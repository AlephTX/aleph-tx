"""Decimal values used by offline fee and market-spec evidence tools."""

from decimal import Decimal, InvalidOperation


def parse_decimal(raw: object, field_name: str) -> Decimal:
    if raw is None or isinstance(raw, bool):
        raise ValueError(f"missing or invalid decimal for {field_name}")
    try:
        value = Decimal(str(raw).strip())
    except (InvalidOperation, ValueError) as exc:
        raise ValueError(f"invalid decimal {raw!r} for {field_name}") from exc
    if not value.is_finite():
        raise ValueError(f"non-finite decimal {raw!r} for {field_name}")
    return value


def format_decimal(value: Decimal) -> str:
    """Write all input digits even when the active arithmetic precision is lower."""
    if isinstance(value, bool) or not isinstance(value, Decimal) or not value.is_finite():
        raise ValueError(f"non-finite or invalid decimal {value!r}")
    if value.is_zero():
        return "0"
    text = format(value, "f")
    return text.rstrip("0").rstrip(".") if "." in text else text
