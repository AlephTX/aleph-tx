"""Only synthetic native projections, in-memory signing keys and ephemeral local fixtures."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import subprocess
import sys
import unittest
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_queue_sample as sample
import pair_basis_queue_sources as sources
from pair_basis_evidence import canonical, digest
from test_pair_basis_queue_join import END, MS, SPLIT, T0, fixture


def encoded(row):
    return (canonical(row) + "\n").encode()


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def write(path, content):
    path.write_bytes(content)
    path.chmod(0o600)
    return sha(content)


def streams(arcus):
    journals, config, template = fixture()
    result: dict[str, list[dict]] = {k: [] for k in sources.ROLES}
    venue, scope, market = ("arcus", "a" * 64, "P0") if arcus else ("trade_xyz", "b" * 64, "xyz:H0")

    def add(role, now, data):
        result[role].append(dict(role=role, seq=31 + len(result[role]), observed_ms=now, data=data))

    def private(role, now, raw, **extra):
        add(role, now, dict(venue=venue, scope=scope, raw=raw, **extra))

    def public(kind, now, raw):
        add("market", now, dict(venue=venue, market=market, kind=kind, raw=raw))

    for n, obs in enumerate(template["orders"]):
        admitted = obs["admission"] == "resting"
        oid = n + 41 if admitted else None
        cid = obs["client_id"]
        if arcus:
            cid = cid.replace("hp", "pp")
        for row in journals[0]:
            if row.get("client_id") != obs["client_id"]:
                continue
            row["client_id"] = cid
            if "order_id" in row:
                row["order_id"] = str(oid) if oid else None
            if "kind" in row:
                row.update(venue=venue, kind=f"reduce_only:post_only:{scope}:{market}")
        start, stop = obs["arrival_ms"], obs["terminal_ms"]
        total = int(obs["filled_qty"])
        send = dict(
            symbol=obs["symbol"],
            client_id=cid,
            primary_scope="a" * 64,
            hedge_scope="b" * 64,
            venue=venue,
            market=market,
            market_id=42,
            side="buy",
            qty="2",
            price="10",
            tif="post_only",
            reduce_only=True,
        )
        add("dispatch", obs["intent_ns"] // MS + 1, send)
        wire = "0x" + sha(cid.encode())[:32]
        for status, stamp, left in (
            [("open", start, 2), ("canceled" if total < 2 else "filled", stop, 2 - total)]
            if admitted
            else [("rejected", stop, 2)]
        ):
            if arcus:
                raw = dict(
                    clientId=cid,
                    marketId=42,
                    side="BUY",
                    price="10",
                    originalSize="2",
                    remainingSize=str(left),
                    orderId=str(oid) if oid else None,
                    createdAt=start * 1000 + 55,
                    updatedAt=stamp * 1000 + 55,
                    status=status.upper(),
                    timeInForce="ALO",
                    reduceOnly=True,
                )
            else:
                raw = dict(
                    order=dict(
                        coin=market,
                        side="B",
                        limitPx="10",
                        origSz="2",
                        sz=str(left),
                        cloid=wire,
                        timestamp=start,
                        oid=oid,
                    ),
                    status=status,
                    statusTimestamp=stamp,
                )
            private("orders", stamp + 2, raw)
        if not admitted:
            continue
        for event in next(w["events"] for w in template["windows"] if w["client_id"] == obs["client_id"])[:2]:
            public("book", event["available_ms"], event["book"])
        point = start + 20
        for j, (size, maker) in enumerate(
            (((1, False),), ((1, True), ("0.5", False)), (("0.5", True), ("1.5", True), (2, False)))[total]
        ):
            tid = (n + 1) * 10 + j
            if arcus:
                public(
                    "trade",
                    point + 2,
                    dict(
                        tradeId=str(tid),
                        marketId=42,
                        marketDisplayName=market,
                        side="SELL",
                        price="10",
                        size=str(size),
                        timestamp=point * 1000 + 55,
                    ),
                )
                if maker:
                    private(
                        "fills",
                        point + 3,
                        dict(
                            tradeId="private" + str(tid),
                            orderId=str(oid),
                            clientId=cid,
                            marketId=42,
                            side="BUY",
                            size=str(size),
                            price="10",
                            role="MAKER",
                            createdAt=point * 1000 + 55,
                        ),
                        matches=[str(tid)],
                    )
            else:
                public("trade", point + 2, dict(tid=tid, time=point, coin=market, side="A", px="10", sz=str(size)))
                if maker:
                    private(
                        "fills",
                        point + 3,
                        dict(
                            tid=tid,
                            time=point,
                            oid=oid,
                            cloid=wire,
                            coin=market,
                            side="B",
                            px="10",
                            sz=str(size),
                            crossed=False,
                        ),
                    )
    return journals, config, template, result


class Synthetic:
    def __init__(self, path, arcus=False):
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
            Ed25519PrivateKey,
        )

        self.folder = path / "streams"
        self.folder.mkdir(mode=0o700)
        self.authority = path / "anchor"
        self.receipt = path / "receipt"
        self.portfolio = path / "portfolio.toml"
        self.keys = {
            k: Ed25519PrivateKey.generate() for k in ("authority", "reviewer", "journal_collector", *sources.ROLES)
        }
        pub = {k: v.public_key().public_bytes_raw().hex() for k, v in self.keys.items()}
        write(self.authority, (pub["authority"] + "\n").encode())
        journals, config, template, self.rows = streams(arcus)
        portfolio = (
            'portfolio_id="synthetic"\n[base.primary]\nvenue="arcus"\n[base.hedge]\nvenue="trade_xyz"\n'
            + "".join("[[pairs]]\n" + "".join(f'{k}="{v}"\n' for k, v in pair.items()) for pair in config["pairs"])
        )
        refs = {}
        for rows in journals:
            symbol = rows[0]["symbol"]
            refs[symbol] = write(path / f"{symbol}.journal.jsonl", b"".join(map(encoded, rows)))
        self.plan = {k: v for k, v in template.items() if k not in ("schema", "orders", "fills", "windows", "proofs")}
        self.plan.update(
            schema="pair_basis_queue_plan_v1",
            origin="controlled",
            max_delivery_ms=20,
            collectors={role: pub[role] for role in sources.ROLES},
            tooling=sources.tooling(),
        )
        seals = {}
        self.statement: dict = dict(
            schema="pair_basis_queue_receipt_v1",
            portfolio_sha256=write(self.portfolio, portfolio.encode()),
            reviewed_ms=END + 100,
            journal_collector=pub["journal_collector"],
            reviewer=pub["reviewer"],
            clock_evidence=sha(b"clock"),
            coverage_evidence=sha(b"coverage"),
            proofs=template["proofs"],
            streams=seals,
            journals_sha256=digest(refs),
        )
        for role, records in self.rows.items():
            seals[role] = dict(
                collector=pub[role],
                first_seq=31,
                count=len(records),
                begin_ms=T0,
                through_ms=END,
                drops=0,
                disconnects=0,
            )
            for record in records:
                record["collector"] = pub[role]
        self.prepare()

    def prepare(self):
        review = self.statement
        review["plan_sha256"] = write(self.folder / "plan.json", encoded(self.plan))
        for role, records in self.rows.items():
            review["streams"][role]["sha256"] = write(self.folder / (role + ".jsonl"), b"".join(map(encoded, records)))
        statements: dict = {}
        statements.update(
            authority=dict(
                schema="pair_basis_queue_assignment_v1",
                plan_sha256=review["plan_sha256"],
                portfolio_sha256=review["portfolio_sha256"],
                journal_collector=review["journal_collector"],
                reviewer=review["reviewer"],
                frozen_ms=self.plan["frozen_ms"],
            ),
            reviewer=review,
        )
        for role, seal in dict(review["streams"], journal_collector=dict(sha256=review["journals_sha256"])).items():
            statements[role] = dict(
                schema="pair_basis_queue_attestation_v1", plan_sha256=review["plan_sha256"], role=role, seal=seal
            )
        self.signatures = {k: self.keys[k].sign(encoded(msg)).hex() for k, msg in statements.items()}
        self.store()

    def store(self):
        write(self.receipt, encoded(dict(statement=self.statement, signatures=self.signatures)))

    def run(self):
        return sample.sample(
            self.folder.parent,
            self.portfolio,
            T0,
            SPLIT,
            END,
            source_dir=self.folder,
            receipt=self.receipt,
            authority=self.authority,
        )


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional external signature library")
class QueueSources(unittest.TestCase):
    def setup(self, arcus=False):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        return Synthetic(Path(temp.name).resolve(), arcus)

    def blocked(self, s, stage=None):
        out = s.run()
        self.assertEqual(out["status"], "INCOMPLETE_EVIDENCE")
        if stage:
            self.assertIn(stage, out["gaps"])
        self.assertFalse(out["live_authorized"] or out["phases"] or out["provenance_verified"])

    def test_two_native_projections(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            out = s.run()
            self.assertEqual(out["status"], "FROZEN_DIAGNOSTICS_ONLY", out.get("gaps"))
            self.assertTrue(out["separate_streams_checked"])
            self.assertFalse(out["fitted"] or out["live_authorized"] or out["provenance_verified"])
            for phase in out["phases"].values():
                self.assertEqual(
                    tuple(phase[k] for k in ("attempts", "evaluated", "zero", "partial", "full")), (4, 3, 1, 1, 1)
                )
                self.assertEqual(phase["scores"]["risk_averse_v1"]["fill_fraction_mae_bp"], 0)

    def test_no_self_signed_retagged_or_replayed_stream(self):
        s = self.setup()
        for k in s.keys:
            old = s.signatures[k]
            s.signatures[k] = "00" * 64
            s.store()
            self.blocked(s, "missing_or_invalid_custody")
            s.signatures[k] = old
        s.store()
        second = self.setup()
        s.authority = second.authority
        self.blocked(s, "missing_or_invalid_custody")
        second.receipt = s.receipt
        self.blocked(second, "missing_or_invalid_custody")
        s = self.setup()
        s.keys["fills"] = s.keys["orders"]
        same = s.plan["collectors"]["orders"]
        s.plan["collectors"]["fills"] = s.statement["streams"]["fills"]["collector"] = same
        for r in s.rows["fills"]:
            r["collector"] = same
        s.prepare()
        self.blocked(s, "missing_or_invalid_custody")

    def test_bad_ranges_and_sequence_even_with_consistent_digest(self):
        s = self.setup()
        for role in sources.ROLES:
            seal = s.statement["streams"][role]
            for key in ("first_seq", "count", "begin_ms", "through_ms", "drops", "disconnects"):
                prior = seal[key]
                seal[key] += -1 if key == "through_ms" else 1
                s.prepare()
                expected = {"orders": "terminal", "fills": "fill"}.get(role, role)
                self.blocked(s, expected + "_source_gap")
                seal[key] = prior
            records = s.rows[role]
            for field, value in (("seq", 31), ("observed_ms", T0), ("role", "journal"), ("collector", "f" * 64)):
                prior = records[1][field]
                records[1][field] = value
                s.prepare()
                self.blocked(s)
                records[1][field] = prior

    def test_untrusted_order_and_private_fill_fields(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            for role in ("orders", "fills"):
                row = s.rows[role][0]["data"]
                native = row["raw"]["order"] if role == "orders" and not arcus else row["raw"]
                for key in list(native):
                    old = native[key]
                    native[key] = "" if key == "tradeId" else "PRIVATE"
                    s.prepare()
                    self.blocked(s)
                    native[key] = old
                row["scope"] = "e" * 64
                s.prepare()
                self.blocked(s)
                row["scope"] = "a" * 64 if arcus else "b" * 64
            s.rows["dispatch"][0]["data"]["price"] = "10.1"
            s.prepare()
            self.blocked(s, "terminal_source_gap")

    def test_missing_and_substituted_market_proof(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            hit = s.rows["market"][5]
            raw = hit["data"]["raw"]
            stamp_key = "timestamp" if arcus else "time"
            for key, val in (
                (stamp_key, raw[stamp_key] - 1),
                ("tradeId" if arcus else "tid", "unknown" if arcus else 499),
                ("size" if arcus else "sz", "9"),
            ):
                old = raw[key]
                raw[key] = val
                s.prepare()
                self.blocked(s, "fill_source_gap")
                raw[key] = old
            if arcus:
                s.rows["fills"][0]["data"]["matches"] = ["20", "20"]
                s.prepare()
                self.blocked(s, "fill_source_gap")
                s.rows["fills"][0]["data"]["matches"] = ["20"]
            s.rows["market"][-1]["observed_ms"] += 40
            s.prepare()
            self.blocked(s, "market_source_gap")

    def test_independent_partial_update_binds_cumulative_fill_and_clock(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            orders = s.rows["orders"]
            update = deepcopy(orders[2])
            at = s.rows["fills"][0]["observed_ms"] - 3
            update["observed_ms"] = at + 1
            raw = update["data"]["raw"]
            if arcus:
                raw.update(status="PARTIALLY_FILLED", remainingSize="1", updatedAt=at * 1000 + 55)
            else:
                raw["order"]["sz"] = "1"
                raw["statusTimestamp"] = at
            orders.insert(3, update)
            for i, r in enumerate(orders, 31):
                r["seq"] = i
            s.statement["streams"]["orders"]["count"] += 1
            s.prepare()
            self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")
            raw["updatedAt" if arcus else "statusTimestamp"] -= 1
            s.prepare()
            self.blocked(s, "fill_source_gap")

    def test_zero_fill_cannot_spend_another_market_and_tooling_is_bound(self):
        s = self.setup(True)
        s.rows["market"][2]["data"]["raw"]["marketId"] += 1
        s.prepare()
        self.blocked(s, "market_source_gap")
        s.plan["tooling"] = "d" * 64
        s.prepare()
        self.blocked(s, "missing_or_invalid_custody")

    def test_lost_terminal_and_replayed_fill(self):
        for role in ("orders", "fills", "dispatch", "market"):
            s = self.setup()
            rows = s.rows[role]
            rows[-1]["data"] = deepcopy(rows[-2]["data"])
            s.prepare()
            self.blocked(s)
        for role in ("orders", "fills", "dispatch"):
            s = self.setup()
            s.rows[role].pop()
            s.statement["streams"][role]["count"] -= 1
            s.prepare()
            self.blocked(s)

    def test_refuse_aliases_corruption_and_changes_after_first_read(self):
        s = self.setup()
        original = s.receipt
        s.receipt = s.folder / "local"
        s.store()
        self.blocked(s, "missing_or_invalid_custody")
        s.receipt = original
        signed = s.folder / "orders.jsonl"
        saved = signed.read_bytes()
        signed.chmod(0o644)
        self.blocked(s)
        write(signed, saved + b"{}\n")
        self.blocked(s)
        write(signed, saved)
        alias = s.folder.parent / "same"
        alias.symlink_to(s.receipt)
        s.receipt = alias
        self.blocked(s)
        s.receipt = original
        read = sources._snapshot
        count = 0

        def change(path, size):
            nonlocal count
            key, value = read(path, size)
            if path == signed:
                count += 1
                if count == 2:
                    return key, value[:-2] + b"!\n"
            return key, value

        with patch.object(sources, "_snapshot", side_effect=change), self.assertRaises(ValueError):
            s.run()

    def test_cli_aggregate_only(self):
        s = self.setup()
        cmd = [
            sys.executable,
            "-B",
            sample.__file__,
            "--journal-dir",
            str(s.folder.parent),
            "--portfolio",
            str(s.portfolio),
            "--queue-sources",
            str(s.folder),
            "--queue-receipt",
            str(s.receipt),
            "--queue-authority",
            str(s.authority),
            "--start-ms",
            str(T0),
            "--split-ms",
            str(SPLIT),
            "--end-ms",
            str(END),
        ]
        for code in (0, 1, 2):
            if code == 1:
                s.rows["fills"][0]["data"]["raw"]["cloid"] = "PRIVATE"
                s.prepare()
            if code == 2:
                cmd = cmd[:9] + cmd[11:]
            run = subprocess.run(cmd, capture_output=True, text=True)
            self.assertEqual((run.returncode, run.stderr), (code, ""))
            for token in (
                "pb-",
                "synthetic_",
                "PRIVATE",
                "xyz:",
                str(s.folder.parent),
                str(T0),
                s.plan["collectors"]["orders"],
            ):
                self.assertNotIn(token, run.stdout)
            self.assertFalse(json.loads(run.stdout)["live_authorized"])


if __name__ == "__main__":
    unittest.main()
