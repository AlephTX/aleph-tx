"""Sample ten Arcus/TradeXYZ public rule pairs and the last completed hourly funding slot.

Strictly anonymous market data. Pin the file digest externally when registering an
experiment. A local checksum is not authentication or evidence of account costs.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
from decimal import Decimal
from pathlib import Path
from typing import Any

if __package__:
    from .pair_basis_evidence import HEX64, _unique, amount, canonical, digest, natural, require
else:
    if sys.flags.isolated:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
    from pair_basis_evidence import HEX64, _unique, amount, canonical, digest, natural, require

SYMS = tuple("AMZN COIN HOOD MSFT PLTR TSLA AMD GOOGL META MSTR".split())
SCHEMA = "pair_basis_public_fees_v1"
ARC = "https://api.arcus.xyz/v1/"
HL = "https://api.hyperliquid.xyz/info"
MAX_BYTES = 4 * 1024 * 1024
HOUR = 3_600_000
NS = 1_000_000
RULES = ("markets", "feeSchedules", "meta")
BAD = (ValueError, KeyError, IndexError, TypeError, AttributeError, ArithmeticError, RecursionError)


def requests_for(slot: int) -> dict[str, tuple[str, dict | None]]:
    """No caller-provided endpoints, owner, address, market, account or API key."""
    endpoints: dict[str, tuple[str, dict | None]] = {
        "markets": (ARC + "markets", None),
        "feeSchedules": (ARC + "markets/feeSchedules", None),
        "meta": (HL, {"type": "meta", "dex": "xyz"}),
    }
    for symbol in SYMS:
        endpoints[f"arcus_{symbol}"] = (ARC + f"fundingRates?market={symbol}-USD&limit=4", None)
        endpoints[f"xyz_{symbol}"] = (
            HL,
            {"type": "fundingHistory", "coin": f"xyz:{symbol}", "startTime": slot, "endTime": slot + 59_999},
        )
    return endpoints


def get_public(url: str, body: dict | None) -> bytes:
    args = [
        "curl",
        "-q",
        "--proto",
        "=https",
        "--noproxy",
        "*",
        "--connect-timeout",
        "4",
        "--max-time",
        "10",
        "--max-filesize",
        str(MAX_BYTES),
        "-fsS",
        "-H",
        "Cache-Control: no-cache",
    ]
    if body is not None:
        args.extend(["-H", "Content-Type: application/json", "--data-binary", canonical(body)])
    r = subprocess.run(
        [*args, url],
        capture_output=True,
        env={"PATH": os.defpath},
        timeout=12,
        check=True,
    )
    require(0 < len(r.stdout) <= MAX_BYTES)
    return r.stdout


def parse(raw: bytes) -> Any:
    def invalid(_: str) -> None:
        raise ValueError("nonfinite")

    return json.loads(raw, object_pairs_hook=_unique, parse_float=Decimal, parse_constant=invalid)


def dec(v: object, *, positive: bool = False) -> str:
    value = amount(v, positive=positive)
    parts = value.as_tuple()
    require(isinstance(parts.exponent, int) and parts.exponent >= -24)
    require(value.adjusted() <= 18 and len(parts.digits) <= 24)
    return format(value.normalize() if value else Decimal(0), "f")


def market_id(row: dict) -> int:
    num = natural(row["marketId"], zero=True)
    require(num <= 65535)
    return num


def ppm(v: Any) -> int:
    require(type(v) is int and -1_000_000 <= v <= 1_000_000)
    return v


def tiers(rows: list) -> list:
    require(isinstance(rows, list) and 0 < len(rows) <= 33)
    out = [
        {
            "level": natural(r["level"], zero=True),
            "makerFeePpm": ppm(r["makerFeePpm"]),
            "takerFeePpm": ppm(r["takerFeePpm"]),
        }
        for r in rows
    ]
    out.sort(key=lambda r: r["level"])
    require([t["level"] for t in out] == list(range(len(out))))
    return out


def grid(row: dict) -> list:
    bands = row["tickTiers"]
    require(isinstance(bands, list) and 0 < len(bands) <= 64)
    output = []
    last = Decimal(0)
    for i, band in enumerate(bands):
        tick = dec(band["tick"], positive=True)
        if i == len(bands) - 1:
            require("upToPrice" not in band)
            output.append({"tick": tick})
        else:
            high = dec(band["upToPrice"], positive=True)
            require(Decimal(high) > last)
            output.append({"tick": tick, "upToPrice": high})
            last = Decimal(high)
    require(output[0]["tick"] == dec(row["tickSize"], positive=True))
    return output


def contract(key: str, row: dict) -> dict:
    if key == "meta":
        scale = row.get("deployerFeeScale")
        scale = dec(scale) if scale is not None else None
        growth = row.get("growthMode")
        size = natural(row["szDecimals"], zero=True)
        require(growth in ("enabled", "disabled", None) and size <= 6)
        require(scale is None or 0 <= Decimal(scale) <= 3)
        require(row.get("isDelisted", False) is False)
        return dict(name=row["name"], szDecimals=size, deployerFeeScale=scale, growthMode=growth)
    common: dict[str, Any] = {"marketDisplayName": row["marketDisplayName"], "marketId": market_id(row)}
    if key == "feeSchedules":
        require(type(row["hasCustomSchedule"]) is bool)
        return dict(common, hasCustomSchedule=row["hasCustomSchedule"], tiers=tiers(row["tiers"]))
    require(row["status"] in ("ONLINE", "POST_ONLY", "OFFLINE") and type(row["hasCustomFeeSchedule"]) is bool)
    nums = {
        n: dec(row[n], positive=True)
        for n in ("tickSize", "stepSize", "minOrderNotional", "minOrderSize", "maxOrderSize")
    }
    require(Decimal(nums["maxOrderSize"]) >= Decimal(nums["minOrderSize"]))
    return {
        **common,
        **nums,
        "status": row["status"],
        "tickTiers": grid(row),
        "feeTiers": tiers(row["feeTiers"]),
        "hasCustomFeeSchedule": row["hasCustomFeeSchedule"],
        "effectiveMakerFeePpm": ppm(row["effectiveMakerFeePpm"]),
        "effectiveTakerFeePpm": ppm(row["effectiveTakerFeePpm"]),
    }


def project(key: str, reply: Any, slot: int, rx_ns: int) -> Any:
    """Project whitelisted public fields only. Reject duplicates before selecting the requested hour."""
    if isinstance(reply, dict):
        require(not ({"error", "errors", "err"} & reply.keys()))
    if key in RULES:
        xyz = key == "meta"
        name = "name" if xyz else "marketDisplayName"
        rows = reply["universe" if xyz else key]
        require(isinstance(rows, list))
        selected = {}
        for symbol in SYMS:
            target = "xyz:" + symbol if xyz else symbol + "-USD"
            (row,) = (r for r in rows if r[name] == target)
            selected[symbol] = contract(key, row)
        if not xyz:
            ids = [r["marketId"] for r in rows]
            require(all(ids.count(r["marketId"]) == 1 for r in selected.values()))
        return selected
    venue, symbol = key.split("_", 1)
    require(venue in ("arcus", "xyz") and symbol in SYMS)
    arcus = venue == "arcus"
    history = reply["fundingRates"] if arcus else reply
    require(isinstance(history, list) and len(history) <= 4)
    matches = []
    for row in history:
        raw_ts = natural(row["time"])
        ts_ns = raw_ts * (1000 if arcus else NS)
        require(ts_ns <= rx_ns and ts_ns >= (slot - 5 * HOUR) * NS)
        if arcus:
            require(row["marketDisplayName"] == symbol + "-USD")
            identity = {"marketDisplayName": row["marketDisplayName"], "marketId": market_id(row)}
        else:
            require(row["coin"] == "xyz:" + symbol)
            identity = {"coin": row["coin"]}
        if slot * NS <= ts_ns < (slot + 60_000) * NS:
            require(not arcus or ts_ns == slot * NS)
            rate = dec(row["fundingRate"])
            require(abs(Decimal(rate)) < 1)
            matches.append(dict(identity, time=raw_ts, fundingRate=rate))
    (match,) = matches
    return match


def capture() -> dict:
    start = time.time_ns()
    # Give exchanges five minutes after the hour to publish. Never guess a missing report.
    slot = (start // NS - 300_000) // HOUR * HOUR
    sources = {}
    for key, (url, body) in requests_for(slot).items():
        before = time.monotonic_ns()
        sent = time.time_ns()
        raw = None
        try:
            raw = get_public(url, body)
        except (subprocess.SubprocessError, OSError, ValueError):
            pass
        rx = time.time_ns()
        elapsed = time.monotonic_ns() - before
        item = dict(
            request_sha256=digest({"url": url, "body": body}),
            sent_ns=sent,
            received_ns=rx,
            elapsed_ns=elapsed,
            body_sha256=hashlib.sha256(raw).hexdigest() if raw else None,
            available_ms=(rx + NS - 1) // NS,
            projection=None,
            error="unavailable",
        )
        if raw:
            try:
                item.update(projection=project(key, parse(raw), slot, rx), error=None)
            except BAD:
                item["error"] = "invalid_or_incomplete"
        sources[key] = item
        time.sleep(0.2)
    return dict(schema=SCHEMA, started_ns=start, slot_ms=slot, sources=sources)


def check_record(data: dict) -> None:
    require(set(data) == {"schema", "started_ns", "slot_ms", "sources"} and data["schema"] == SCHEMA)
    prior = natural(data["started_ns"])
    slot = natural(data["slot_ms"])
    require(slot == (prior // NS - 300_000) // HOUR * HOUR)
    endpoints = requests_for(slot)
    require(set(data["sources"]) == set(endpoints))
    for key, (url, body) in endpoints.items():
        e = data["sources"][key]
        require(
            set(e)
            == {
                "request_sha256",
                "sent_ns",
                "received_ns",
                "elapsed_ns",
                "body_sha256",
                "available_ms",
                "projection",
                "error",
            }
        )
        sent = natural(e["sent_ns"])
        rx = natural(e["received_ns"])
        require(prior <= sent <= rx and natural(e["available_ms"]) == (rx + NS - 1) // NS)
        require(abs(natural(e["elapsed_ns"]) - (rx - sent)) <= 100 * NS and rx - sent <= 15_000 * NS)
        require(e["request_sha256"] == digest({"url": url, "body": body}))
        prior = rx
        projection = e["projection"]
        if e["error"] == "unavailable":
            require(projection is None and e["body_sha256"] is None)
            continue
        require(HEX64.fullmatch(e["body_sha256"]))
        if e["error"] == "invalid_or_incomplete":
            require(projection is None)
            continue
        require(e["error"] is None and isinstance(projection, dict))
        if key in RULES:
            source = {"universe" if key == "meta" else key: list(projection.values())}
        else:
            source = {"fundingRates": [projection]} if key.startswith("arcus_") else [projection]
        require(canonical(project(key, source, slot, rx)) == canonical(projection))


def evaluate(data: dict) -> dict:
    check_record(data)
    src = data["sources"]
    rules = {k: src[k]["projection"] for k in RULES}
    issues = [k for k, r in src.items() if r["error"]]
    agreed = []
    estimates = {}
    funding = {}
    for sym in SYMS:
        market = (rules["markets"] or {}).get(sym)
        schedule = (rules["feeSchedules"] or {}).get(sym)
        xyz = (rules["meta"] or {}).get(sym)
        est: dict[str, Any] = {"arcus_tier0_bp": None, "xyz_conditional_tier0_bp": None}
        if market and schedule:
            tier0 = schedule["tiers"][0]
            if (
                market["marketId"] == schedule["marketId"]
                and market["feeTiers"] == schedule["tiers"]
                and market["hasCustomFeeSchedule"] == schedule["hasCustomSchedule"]
                and all(market[f"effective{x}FeePpm"] == tier0[f"{x.lower()}FeePpm"] for x in ("Maker", "Taker"))
            ):
                agreed.append(sym)
                est["arcus_tier0_bp"] = {k: dec(Decimal(tier0[k + "FeePpm"]) / 100) for k in ("maker", "taker")}
            else:
                issues.append(f"arcus_conflict_{sym}")
            if market["status"] != "ONLINE":
                issues.append(f"arcus_status_{sym}")
        if xyz:
            growth = xyz["growthMode"]
            # Only model the documented unit-scale, no-discount case. No private tier inference.
            if growth is not None and xyz["deployerFeeScale"] == "1":
                boost = Decimal("0.2") if growth == "enabled" else Decimal("2")
                est["xyz_conditional_tier0_bp"] = {
                    "maker": dec(Decimal("1.5") * boost),
                    "taker": dec(Decimal("4.5") * boost),
                }
            else:
                issues.append(f"xyz_terms_unknown_{sym}")
        estimates[sym] = est
        for venue in ("arcus", "xyz"):
            leg = f"{venue}_{sym}"
            row = src[leg]["projection"]
            if row is not None and venue == "arcus" and (not market or market["marketId"] != row["marketId"]):
                issues.append(f"funding_identity_{leg}")
                row = None
            funding[leg] = row
    dates = [e["available_ms"] for e in src.values()]
    return dict(
        rules=rules,
        rule_inputs_available_ms=max(src[k]["available_ms"] for k in RULES),
        observations_through_ms=max(dates),
        public_estimates=estimates,
        issues=issues,
        arcus_verified=len(agreed),
        xyz_growth_known=sum(r["growthMode"] is not None for r in (rules["meta"] or {}).values()),
        mstr_growth=(rules["meta"] or {}).get("MSTR", {}).get("growthMode"),
        funding=funding,
    )


def summary(data: dict, previous: dict | None = None) -> dict:
    view = evaluate(data)
    changes = None
    paired = False
    if previous is not None:
        old = evaluate(previous)
        require(old["observations_through_ms"] * NS <= data["started_ns"])
        # Unchanged fields across unrelated hours or a gap do not provide an adjacent cross-check.
        paired = (
            not old["issues"]
            and previous["slot_ms"] == data["slot_ms"]
            and view["observations_through_ms"] * NS - previous["started_ns"] <= 300_000 * NS
        )
        changes = []
        for key in RULES:
            for sym in SYMS:
                a = (old["rules"][key] or {}).get(sym)
                b = (view["rules"][key] or {}).get(sym)
                if a != b:
                    changes.append(f"{key}_{sym}")
        if previous["slot_ms"] == data["slot_ms"]:
            for leg, row in view["funding"].items():
                prior = old["funding"][leg]
                if row != prior:
                    changes.append(leg)
                    if row and prior:
                        view["issues"].append(f"conflicting_history_{leg}")
                        view["funding"][leg] = None
    return {
        "status": "incomplete_evidence",
        "schema": SCHEMA,
        "snapshot_sha256": digest(data),
        "previous_sha256": digest(previous) if previous else None,
        "rules_sha256": digest(view["rules"]),
        "slot_ms": data["slot_ms"],
        "rule_inputs_available_ms": view["rule_inputs_available_ms"],
        "observations_through_ms": view["observations_through_ms"],
        "changes": changes,
        "issues": view["issues"],
        "arcus_verified": view["arcus_verified"],
        "xyz_growth_known": view["xyz_growth_known"],
        "mstr_growth": view["mstr_growth"],
        "published_funding_legs": sum(x is not None for x in view["funding"].values()),
        "public_terms_complete": paired and not view["issues"] and changes == [],
        "actual_fee_tier": None,
        "paid_fees_usd": None,
        "settlement_price": None,
        "funding_cash_usd": None,
        "scorable": False,
        "live_authorized": False,
    }


def save(path: Path, data: dict) -> None:
    check_record(data)
    require(path.parent.is_dir() and not path.is_symlink())
    sealed = canonical({"snapshot": data, "snapshot_sha256": digest(data)}) + "\n"
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as fp:
        temp = Path(fp.name)
        try:
            fp.write(sealed)
            fp.flush()
            os.fsync(fp.fileno())
            os.link(temp, path)
        finally:
            temp.unlink()


def read(path: Path) -> dict:
    require(not path.is_symlink() and path.is_file() and path.stat().st_size <= MAX_BYTES)
    doc = parse(path.read_bytes())
    require(set(doc) == {"snapshot", "snapshot_sha256"} and doc["snapshot_sha256"] == digest(doc["snapshot"]))
    check_record(doc["snapshot"])
    return doc["snapshot"]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--capture", action="store_true")
    mode.add_argument("--verify", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--previous", type=Path)
    args = parser.parse_args()
    try:
        require(args.capture == (args.output is not None))
        previous = read(args.previous) if args.previous else None
        if args.capture:
            require(not args.output.exists() and args.output.parent.is_dir())
            data = capture()
            save(args.output, data)
        else:
            data = read(args.verify)
        print(canonical(summary(data, previous)))
        return 0
    except (*BAD, OSError):
        print('{"status":"invalid_evidence","live_authorized":false,"scorable":false}')
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
