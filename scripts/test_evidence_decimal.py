import unittest
from decimal import Decimal, localcontext
from typing import Any, cast

try:
    from scripts import (
        audit_account_fees,
        audit_venue_specs,
        evidence_decimal,
        screen_cross_venue_pairs,
    )
except ModuleNotFoundError:
    import audit_account_fees
    import audit_venue_specs
    import evidence_decimal
    import screen_cross_venue_pairs


class EvidenceDecimalTests(unittest.TestCase):
    def test_fee_market_spec_and_screen_preserve_all_published_digits(self) -> None:
        text = "0.1234567890123456789012345678901"
        with localcontext() as context:
            context.prec = 6
            for module in (audit_account_fees, audit_venue_specs, screen_cross_venue_pairs):
                with self.subTest(module=module.__name__):
                    self.assertEqual(module._format_decimal(Decimal(text + "00")), text)
                    self.assertEqual(module._format_decimal(Decimal("-0.000")), "0")
                    self.assertEqual(module._format_decimal(Decimal("1E+4")), "10000")
            self.assertEqual(audit_venue_specs._format_decimal_str(text, "tick"), text)
            for module in (audit_account_fees, audit_venue_specs):
                for invalid in (True, "NaN", "Infinity"):
                    with self.subTest(module=module.__name__, invalid=invalid):
                        with self.assertRaises(ValueError):
                            module._parse_decimal(invalid, "tick")

    def test_format_decimal_rejects_non_finite_bool_and_non_decimal(self) -> None:
        invalid_values: tuple[Any, ...] = (
            Decimal("NaN"),
            Decimal("sNaN"),
            Decimal("Infinity"),
            Decimal("-Infinity"),
            True,
            "1.23",
        )
        for invalid in invalid_values:
            raw = cast(Any, invalid)
            with self.subTest(fn="format_decimal", invalid=invalid):
                with self.assertRaises(ValueError):
                    evidence_decimal.format_decimal(raw)
            for module in (audit_account_fees, audit_venue_specs, screen_cross_venue_pairs):
                with self.subTest(module=module.__name__, invalid=invalid):
                    with self.assertRaises(ValueError):
                        module._format_decimal(raw)
