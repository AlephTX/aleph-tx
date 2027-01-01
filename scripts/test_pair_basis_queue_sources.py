"""Only synthetic native projections, in-memory signing keys and ephemeral local fixtures."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import random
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


class ArcusSequenceTests(unittest.TestCase):
    def test_boundaries_match_an_all_pairs_clock_check(self):
        rng = random.Random(9167)
        outcomes = set()
        for trial in range(128):
            records = []
            for kind in ("book", "trade"):
                received = sequence = 0
                for stamp in range(10, 45):
                    for _ in range(rng.randrange(2 if kind == "book" else 4)):
                        received = max(received, stamp + rng.randrange(8))
                        sequence = max(sequence, stamp + (rng.randrange(-2, 3) if trial % 2 else 0))
                        records.append((received, kind, stamp, sequence))
            books = [(t, n) for _, k, t, n in records if k == "book"]
            prints = [(t, n) for _, k, t, n in records if k == "trade"]
            expected = all((b < p) == (i < j) for b, i in books for p, j in prints if b != p)
            outcomes.add(expected)
            watermarks = sources.ArcusWatermarks()
            try:
                for now, kind, stamp, sequence in sorted(records, key=lambda event: event[0]):
                    if kind == "book":
                        raw = dict(source_ms=stamp, globalSequenceId=sequence)
                    else:
                        raw = dict(timestamp=stamp * 1000, sequenceNumber=sequence)
                    watermarks.check_event("P0", kind, raw, now - 7)
                    self.assertLessEqual(len(watermarks.channels["P0", kind].pending), 8)
                accepted = True
            except ValueError:
                accepted = False
            self.assertEqual(accepted, expected, trial)
        self.assertEqual(outcomes, {False, True})

    def test_retired_predecessor_does_not_erase_a_source_clock(self):
        check = sources.ArcusWatermarks().check_event
        check("P0", "book", dict(source_ms=100, globalSequenceId=10), 90)
        check("P0", "trade", dict(timestamp=105_000, sequenceNumber=20), 95)
        with self.assertRaises(ValueError):
            check("P0", "book", dict(source_ms=99, globalSequenceId=11), 96)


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

    def test_entry_image_must_predate_creation_even_if_first_open_is_later(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            image = s.rows["market"][0]["data"]["raw"]["source_ms"]
            for offset in (-1, 0, 1):
                with self.subTest(arcus=arcus, offset=offset):
                    for event in s.rows["orders"][:2]:
                        raw = event["data"]["raw"]
                        if arcus:
                            raw["createdAt"] = (image + offset) * 1000 + 55
                        else:
                            raw["order"]["timestamp"] = image + offset
                    s.prepare()
                    if offset <= 0:
                        self.blocked(s, "market_source_gap")
                    else:
                        self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")

    def test_newly_delivered_image_can_still_include_the_prior_resting_order(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            s.plan["max_delivery_ms"] = 50
            cancel = s.rows["orders"][1]["data"]["raw"]
            end = cancel["updatedAt"] // 1000 if arcus else cancel["statusTimestamp"]
            entry = s.rows["market"][3]["data"]["raw"]
            for offset in (-1, 0, 1):
                with self.subTest(arcus=arcus, offset=offset):
                    entry["source_ms"] = end + offset
                    s.prepare()
                    if offset <= 0:
                        self.blocked(s, "overlapping_market_orders")
                    else:
                        self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")

    def test_pre_window_resting_order_cannot_disappear_from_the_queue(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            path = s.folder.parent / "synthetic_0.journal.jsonl"
            rows = [json.loads(line) for line in path.read_bytes().splitlines()]
            prior = deepcopy(rows[1:4])
            for record, offset in zip(prior, (-3, -2, -1), strict=True):
                record["client_id"] = record["client_id"][:-10] + "0000000009"
                record["journal_ns"] = (T0 + offset) * MS
                if "order_id" in record:
                    record["order_id"] = "1000"

            def review(prefix, gap=None, *, rows=rows, path=path, s=s):
                combined = sorted(rows + prefix, key=lambda row: row["journal_ns"])
                write(path, b"".join(map(encoded, combined)))
                s.statement["journals_sha256"] = digest(
                    {p.name.split(".")[0]: sha(p.read_bytes()) for p in path.parent.glob("*.journal.jsonl")}
                )
                s.prepare()
                if gap:
                    self.blocked(s, gap)
                else:
                    self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")

            pending, ack, terminal = prior
            local = dict(event="intent_cancelled_locally", client_id=pending["client_id"], journal_ns=(T0 - 1) * MS)
            review(prior)
            review([pending, local])
            review([pending, ack], "unverified_prior_maker")
            for release in (0, 27):
                review([pending, ack, dict(terminal, journal_ns=(T0 + release) * MS)], "unverified_prior_maker")

            # These contradictory records must not clear a potentially live
            # maker, even when the amended journal is correctly attested.
            for fault, prefix in {
                "local_after_ack": [pending, ack, local],
                "wrong_terminal": [pending, ack, dict(terminal, order_id="other")],
                "wrong_quantity": [pending, ack, dict(terminal, filled_qty="1.1")],
                "late_ack": [pending, terminal, dict(ack, journal_ns=T0 * MS)],
                "wrong_market": [dict(pending, kind=pending["kind"] + "x"), ack],
                "truncated_id": [dict(pending, client_id="truncated")],
                "reused_oid": [pending, dict(ack, order_id="41"), dict(terminal, order_id="41")],
            }.items():
                with self.subTest(arcus=arcus, fault=fault):
                    review(prefix, "journal_integrity")

    def test_delayed_pre_window_image_can_include_an_already_closed_order(self):
        for arcus in (True, False):
            s = self.setup(arcus)
            for offset in (-1, 0):
                s.rows["market"][0]["data"]["raw"]["source_ms"] = T0 + offset
                s.prepare()
                if offset < 0:
                    self.blocked(s, "market_window_gap")
                else:
                    self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")

    def test_arcus_optional_remaining_sizes_must_agree_at_every_fill(self):
        s = self.setup(arcus=True)
        fills = [row["data"]["raw"] for row in s.rows["fills"]]
        fills[0].update(originalSize="2", remainingSize="1")
        fills[1].update(originalSize="2", remainingSize="1.5")
        fills[2].update(remainingSize="0")
        s.prepare()
        self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")
        for i, field, wrong in (
            (0, "originalSize", "3"),
            (0, "remainingSize", "0"),
            (1, "remainingSize", "0.5"),
            (2, "remainingSize", "0.5"),
            (2, "remainingSize", True),
            (2, "remainingSize", "0.000000000000000000000000000001"),
        ):
            with self.subTest(i=i, field=field, wrong=wrong):
                correct = fills[i][field]
                fills[i][field] = wrong
                s.prepare()
                self.blocked(s, "fill_source_gap")
                fills[i][field] = correct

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

    def test_attested_bad_depth_is_rejected_before_queue_slicing(self):
        for arcus in (True, False):
            for discarded in (False, True):
                with self.subTest(arcus=arcus, discarded=discarded):
                    s = self.setup(arcus)
                    rows = s.rows["market"]
                    if discarded:
                        # The next valid image would hide this one at slice time.
                        image = deepcopy(rows[0])
                        image["observed_ms"] -= 1
                        image["data"]["raw"]["source_ms"] -= 1
                        image["data"]["raw"]["bids"][1] = "91"
                        rows.insert(0, image)
                        for i, row in enumerate(rows, 31):
                            row["seq"] = i
                        s.statement["streams"]["market"]["count"] += 1
                    else:
                        # Iterating the keys would read depth 2 instead of
                        # 0.5 and turn the model's partial fill into a miss.
                        rows[4]["data"]["raw"]["bids"][0] = {"10": "ignored", "2": "ignored"}
                    s.prepare()
                    self.blocked(s, "market_source_gap")

    def test_late_matches_must_each_respect_step_without_extending_prediction(self):
        s = self.setup(arcus=True)
        arrival = s.rows["orders"][2]["data"]["raw"]["updatedAt"] // 1000
        # A partial execution after the 40 ms horizon but before cancellation.
        # Its public prints arrive after the 20 ms late-delivery check, too.
        at = arrival + 45
        fill = s.rows["fills"][0]
        fill["observed_ms"] = at + 3
        fill["data"]["raw"]["createdAt"] = at * 1000 + 55
        fill["data"]["matches"] = ["20", "21"]
        for sizes in (("0.4", "0.6"), ("0.45", "0.55")):
            for event, size in zip(s.rows["market"][5:7], sizes, strict=True):
                event["data"]["raw"].update(timestamp=at * 1000 + 55, size=size)
                event["observed_ms"] = at + 19
            s.prepare()
            if sizes[0] == "0.4":
                out = s.run()
                self.assertEqual(out["status"], "FROZEN_DIAGNOSTICS_ONLY")
                self.assertEqual(sorted(p["zero"] for p in out["phases"].values()), [1, 2])
            else:
                self.blocked(s, "fill_source_gap")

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

    def sequenced_arcus(self):
        s = self.setup(True)
        records = s.rows["market"]
        for index, record in enumerate(records, 1):
            data = record["data"]
            raw = data["raw"]
            if data["kind"] == "book":
                raw.update(lastSequenceId=index * 2, globalSequenceId=index * 10)
            else:
                raw["sequenceNumber"] = index * 10
        return s

    def test_arcus_pre_entry_trade_received_after_new_image_does_not_spend_queue(self):
        s = self.sequenced_arcus()
        first, second, trade = s.rows["market"][:3]
        trade["observed_ms"] = second["observed_ms"] + 1
        before_entry = first["data"]["raw"]["source_ms"] - 1
        trade["data"]["raw"].update(timestamp=before_entry * 1000, sequenceNumber=9, size="4")
        s.prepare()
        out = s.run()
        self.assertEqual(out["status"], "FROZEN_DIAGNOSTICS_ONLY")
        scores = out["phases"]["calibration"]["scores"]
        self.assertTrue(all(row["false_positive"] == 0 for row in scores.values()))

    def test_arcus_sequences_are_scoped_by_market_and_cannot_disappear_on_one_channel(self):
        watermarks = sources.ArcusWatermarks()
        watermarks.observe("P0", "book", dict(lastSequenceId=4, globalSequenceId=20))
        watermarks.observe("P1", "book", dict(lastSequenceId=1, globalSequenceId=5))
        watermarks.observe("P1", "trade", dict(sequenceNumber=5))
        with self.assertRaises(ValueError):
            watermarks.observe("P0", "trade", {})
        s = self.sequenced_arcus()
        for row in s.rows["market"]:
            row["data"]["raw"].pop("sequenceNumber", None)
        s.prepare()
        self.blocked(s, "market_source_gap")

    def test_arcus_delayed_trade_cannot_spend_a_newer_queue_image(self):
        s = self.sequenced_arcus()
        records = s.rows["market"]
        first, second, trade = [row["data"]["raw"] for row in records[:3]]
        # Rolling snapshots can skip many changes. One global event can also
        # produce multiple updates, so repeated global IDs are legal.
        second["globalSequenceId"] = first["globalSequenceId"]
        s.prepare()
        self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")

        # The first order was never filled. A stale image or an already
        # reflected print must not turn it into a predicted fill.
        second["bids"][0][1] = "0.5"
        for sequence in (9, 10, 15, 20):
            with self.subTest(sequence=sequence):
                second["globalSequenceId"] = 20
                trade["sequenceNumber"] = sequence
                s.prepare()
                self.blocked(s, "market_source_gap")
        trade["sequenceNumber"] = 30
        second["globalSequenceId"] = 9
        s.prepare()
        self.blocked(s, "market_source_gap")

        # A book-first delivery for a print at the same venue timestamp is
        # valid. The queue kernel already defers the change until a later print.
        second["globalSequenceId"] = 30
        second["source_ms"] = trade["timestamp"] // 1000
        records[1]["observed_ms"] = second["source_ms"]
        s.prepare()
        out = s.run()
        self.assertEqual(out["status"], "FROZEN_DIAGNOSTICS_ONLY")
        self.assertEqual(out["phases"]["calibration"]["scores"]["risk_averse_v1"]["false_positive"], 0)

    def test_arcus_image_and_trade_order_must_agree_regardless_of_delivery_order(self):
        # A newer source timestamp must not turn a stale book into a queue reduction.
        # In the first order a reduction to 0.5 before the final print would invent a fill.
        for book_first in (False, True):
            for offset, sequence, valid in (
                (-1, 25, False),
                (-1, 20, True),  # A later image can include that same trade.
                (1, 15, False),
                (1, 20, False),  # An earlier image cannot already reflect the trade.
                (1, 25, True),
                (0, 20, True),  # The kernel defers a tied image.
            ):
                with self.subTest(book_first=book_first, offset=offset, sequence=sequence):
                    s = self.sequenced_arcus()
                    rows = s.rows["market"]
                    image, extra = rows[1], deepcopy(rows[2])
                    book = image["data"]["raw"]
                    book["bids"][0][1] = "0.5"
                    at = book["source_ms"]
                    extra["data"]["raw"].update(
                        tradeId="extra", timestamp=(at + offset) * 1000, sequenceNumber=sequence, size="0.5"
                    )
                    extra["observed_ms"] = at + (2 if book_first else 1)
                    image["observed_ms"] = at + (1 if book_first else 2)
                    rows.insert(2 if book_first else 1, extra)
                    for index, row in enumerate(rows, rows[0]["seq"]):
                        row["seq"] = index
                    s.statement["streams"]["market"]["count"] += 1
                    s.prepare()
                    if valid:
                        self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")
                    else:
                        self.blocked(s, "market_source_gap")

    def test_arcus_unchanged_market_version_cannot_replace_displayed_size(self):
        s = self.sequenced_arcus()
        first, second = [row["data"]["raw"] for row in s.rows["market"][:2]]
        second["lastSequenceId"] = first["lastSequenceId"]
        second["bids"][0][1] = "2.0"
        s.prepare()
        self.assertEqual(s.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")
        for side in ("bids", "asks"):
            with self.subTest(side=side):
                old = second[side][0][1]
                second[side][0][1] = "0.5"
                s.prepare()
                self.blocked(s, "market_source_gap")
                second[side][0][1] = old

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
