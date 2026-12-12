import unittest
from decimal import Decimal, localcontext

try:
    from scripts import audit_account_fees, audit_venue_specs, screen_cross_venue_pairs
except ModuleNotFoundError:
    import audit_account_fees
    import audit_venue_specs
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
