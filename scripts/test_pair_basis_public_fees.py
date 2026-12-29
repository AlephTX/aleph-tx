"""Synthetic public data only. No network, recorded markets or private identifiers."""

from __future__ import annotations

import io
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from typing import Any
from unittest.mock import patch

if __package__:
    from . import pair_basis_public_fees as p
else:
    import pair_basis_public_fees as p

SLOT = 500_000 * p.HOUR
TIER = {"level": 0, "makerFeePpm": 0, "takerFeePpm": 225}


def sample(key: str, slot: int) -> Any:
    if key == "meta":
        return {
            "universe": [
                dict(name=f"xyz:{s}", szDecimals=3, deployerFeeScale="1.0", growthMode="enabled", ignored="untrusted")
                for s in p.SYMS
            ]
        }
    if key in p.RULES:
        rows = []
        for i, sym in enumerate(p.SYMS):
            r: dict[str, Any] = dict(marketDisplayName=sym + "-USD", marketId=i)
            if key == "markets":
                r.update(
                    status="ONLINE",
                    hasCustomFeeSchedule=True,
                    feeTiers=[TIER.copy()],
                    effectiveMakerFeePpm=0,
                    effectiveTakerFeePpm=225,
                    tickSize="0.01",
                    stepSize="0.0000001",
                    minOrderNotional="5",
                    minOrderSize="0.1",
                    maxOrderSize="100",
                    tickTiers=[dict(upToPrice="500", tick="0.01"), dict(tick="0.02")],
                )
            else:
                r.update(hasCustomSchedule=True, tiers=[TIER.copy()])
            rows.append(r)
        return {key: rows}
    venue, sym = key.split("_")
    if venue == "xyz":
        return [{"coin": "xyz:" + sym, "time": slot + 27, "fundingRate": "0.000001"}]
    return {
        "fundingRates": [
            dict(marketId=p.SYMS.index(sym), marketDisplayName=sym + "-USD", time=slot * 1000, fundingRate="-0.000001")
        ]
    }


def fixture(ms=400_000) -> dict:
    start = (SLOT + ms) * p.NS + 1
    src = {}
    for i, (k, (url, body)) in enumerate(p.requests_for(SLOT).items()):
        sent = start + i * 5 * p.NS
        rx = sent + p.NS
        src[k] = dict(
            sent_ns=sent,
            received_ns=rx,
            available_ms=rx // p.NS + 1,
            elapsed_ns=p.NS,
            request_sha256=p.digest({"url": url, "body": body}),
            body_sha256="1" * 64,
            error=None,
            projection=p.project(k, sample(k, SLOT), SLOT, rx),
        )
    return dict(schema=p.SCHEMA, started_ns=start, slot_ms=SLOT, sources=src)


class PublicFees(unittest.TestCase):
    def test_whitelist(self):
        calls = p.requests_for(SLOT)
        self.assertEqual(len(calls), 23)
        for url, body in calls.values():
            if body is not None:
                self.assertEqual(url, "https://api.hyperliquid.xyz/info")
                if body["type"] == "meta":
                    self.assertEqual(body, {"type": "meta", "dex": "xyz"})
                else:
                    self.assertEqual(body["type"], "fundingHistory")
                    self.assertEqual(set(body), {"type", "coin", "startTime", "endTime"})
                    self.assertIn(body["coin"], {"xyz:" + s for s in p.SYMS})
            else:
                self.assertRegex(
                    url,
                    r"^https://api\.arcus\.xyz/v1/(markets(/feeSchedules)?|fundingRates\?market=[A-Z]+-USD&limit=4)$",
                )

    def test_unknown_costs_even_with_consistent_public_data(self):
        a = fixture()
        v = p.evaluate(a)
        self.assertNotIn("untrusted", p.canonical(a))
        expected = {"maker": "0", "taker": "2.25"}
        self.assertEqual(v["public_estimates"]["META"]["arcus_tier0_bp"], expected)
        self.assertEqual(v["public_estimates"]["META"]["xyz_conditional_tier0_bp"], {"maker": "0.3", "taker": "0.9"})
        out = p.summary(a, fixture(360_000))
        self.assertEqual((out["arcus_verified"], out["published_funding_legs"]), (10, 20))
        for k in ("paid_fees_usd", "funding_cash_usd", "settlement_price", "actual_fee_tier"):
            self.assertIsNone(out[k])
        self.assertFalse(out["scorable"])
        self.assertFalse(out["live_authorized"])
        self.assertEqual(out["changes"], [])
        self.assertTrue(out["public_terms_complete"])

    def test_stale_baseline_does_not_prove_continuity(self):
        out = p.summary(fixture(800_000), fixture(350_000))
        self.assertEqual(out["changes"], [])
        self.assertFalse(out["public_terms_complete"])

    def test_missing_growth_not_disabled(self):
        x = sample("meta", SLOT)
        del x["universe"][-1]["growthMode"]
        doc = fixture()
        doc["sources"]["meta"]["projection"] = p.project("meta", x, SLOT, 0)
        self.assertIsNone(p.summary(doc)["mstr_growth"])
        self.assertEqual(p.summary(doc)["xyz_growth_known"], 9)
        self.assertIsNone(p.evaluate(doc)["public_estimates"]["MSTR"]["xyz_conditional_tier0_bp"])
        doc["sources"]["meta"]["projection"]["MSTR"]["growthMode"] = "disabled"
        self.assertEqual(
            p.evaluate(doc)["public_estimates"]["MSTR"]["xyz_conditional_tier0_bp"], {"maker": "3", "taker": "9"}
        )

    def test_rule_conflict(self):
        doc = fixture()
        doc["sources"]["feeSchedules"]["projection"]["AMD"]["tiers"][0]["takerFeePpm"] = 999
        out = p.summary(doc, fixture(350_000))
        self.assertEqual(out["changes"], ["feeSchedules_AMD"])
        self.assertEqual(out["arcus_verified"], 9)
        self.assertIn("arcus_conflict_AMD", out["issues"])
        self.assertIsNone(p.evaluate(doc)["public_estimates"]["AMD"]["arcus_tier0_bp"])

    def test_missing_leg_not_forward_filled(self):
        doc = fixture()
        doc["sources"]["xyz_AMD"].update(body_sha256=None, projection=None, error="unavailable")
        out = p.summary(doc, fixture(350_000))
        self.assertEqual(out["published_funding_legs"], 19)
        self.assertEqual(out["changes"], ["xyz_AMD"])
        self.assertIn("xyz_AMD", out["issues"])

    def test_funding_wrong_identity_and_edited_history(self):
        doc = fixture()
        doc["sources"]["xyz_AMD"]["projection"]["fundingRate"] = "0.1"
        doc["sources"]["arcus_META"]["projection"]["marketId"] = 255
        out = p.summary(doc, fixture(350_000))
        self.assertIn("conflicting_history_xyz_AMD", out["issues"])
        self.assertIn("funding_identity_arcus_META", out["issues"])
        self.assertEqual(out["published_funding_legs"], 18)

    def test_early_publication_and_wrong_time_units(self):
        for k in ("xyz_AMD", "arcus_AMD"):
            with self.assertRaises(ValueError):
                p.project(k, sample(k, SLOT), SLOT, SLOT * p.NS - 1)
        x = sample("arcus_AMD", SLOT)
        x["fundingRates"][0]["time"] = SLOT
        with self.assertRaises(ValueError):
            p.project("arcus_AMD", x, SLOT, (SLOT + 500) * p.NS)

    def test_duplicate_contract_and_tier(self):
        for key in p.RULES:
            x = sample(key, SLOT)
            rows = next(iter(x.values()))
            rows.append(rows[0].copy())
            with self.assertRaises(ValueError):
                p.project(key, x, SLOT, 0)
        with self.assertRaises(ValueError):
            p.tiers([TIER, TIER])

    def test_grid_bounds(self):
        r = sample("markets", SLOT)["markets"][0]
        r["tickTiers"][1]["upToPrice"] = "10"
        with self.assertRaises(ValueError):
            p.grid(r)
        r["tickTiers"] = [{"tick": "0.02"}]
        with self.assertRaises(ValueError):
            p.grid(r)

    def test_invalid_metadata(self):
        for field, value in (
            ("szDecimals", True),
            ("isDelisted", True),
            ("growthMode", "unknown"),
            ("deployerFeeScale", "-1"),
            ("deployerFeeScale", "NaN"),
        ):
            x = sample("meta", SLOT)
            x["universe"][-1][field] = value
            with self.assertRaises(ValueError):
                p.project("meta", x, SLOT, 0)

    def test_time_and_endpoint_integrity(self):
        for key in ("received_ns", "sent_ns", "elapsed_ns", "available_ms", "request_sha256"):
            doc = fixture()
            doc["sources"]["markets"][key] = 0
            with self.assertRaises(ValueError):
                p.summary(doc)
        with self.assertRaises(ValueError):
            p.summary(fixture(320_000), fixture(410_000))

    def test_invalid_response(self):
        for raw in (b'{"x":0,"x":1}', b'{"field":NaN}'):
            with self.assertRaises(ValueError):
                p.parse(raw)

    def test_atomic_no_replace_and_modified_input(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "sample.json"
            a = fixture()
            p.save(path, a)
            self.assertEqual(a, p.read(path))
            with self.assertRaises(FileExistsError):
                p.save(path, fixture(420_000))
            path.write_text(path.read_text().replace('"szDecimals":3', '"szDecimals":2'))
            with self.assertRaises(ValueError):
                p.read(path)

    def test_invalid_cli_suppresses_source_details(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "sample.json"
            path.write_text('{"snapshot":"untrusted"}')
            with patch.object(p.sys, "argv", ["fee", "--verify", str(path)]), redirect_stdout(io.StringIO()) as out:
                self.assertEqual(p.main(), 2)
            self.assertNotIn("untrusted", out.getvalue())


if __name__ == "__main__":
    unittest.main()
