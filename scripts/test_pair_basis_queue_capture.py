"""Only synthetic pipe frames, ephemeral keys and disposable local files."""

from __future__ import annotations

import importlib.util
import io
import json
import os
import subprocess
import sys
import threading
import unittest
from contextlib import contextmanager
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_queue_capture as capture
import pair_basis_queue_sample as sample
import pair_basis_queue_sources as sources
from test_pair_basis_queue_sources import END, SPLIT, T0, Synthetic, encoded, write


class PipeFixture(Synthetic):
    registration: Path


@contextmanager
def aligned_clock(stamps):
    """Advance the two synthetic receipt clocks together, without timing-sensitive sleeps."""
    current = T0
    timeline = iter(stamps)

    def wall():
        nonlocal current
        current = next(timeline)
        return current

    with patch.object(capture, "_now", wall), patch.object(capture, "_mono_ms", lambda: current - T0):
        yield


def native(record) -> dict:
    """Wrap the synthetic wire fields with their original channel, batch and surplus metadata."""
    data = record["data"]
    row = {k: record[k] for k in ("role", "collector", "observed_ms")}
    row["seqs"] = [record["seq"]]
    if row["role"] == "dispatch":
        return dict(row, data=data)
    row["venue"] = data["venue"]
    arc = row["venue"] == "arcus"
    raw: dict = {}
    raw.update(data["raw"], unused="SENSITIVE")
    if row["role"] == "orders":
        row["scope"] = data["scope"]
        if not arc:
            raw["order"] = dict(raw["order"], account="SENSITIVE")
        channel, payload = ("orders", raw) if arc else ("orderUpdates", [raw])
    elif row["role"] == "fills":
        row["scope"] = data["scope"]
        channel, payload = "userFills", dict(isSnapshot=False, fills=[raw], user="SENSITIVE")
        if arc:
            row["matches"] = [data["matches"]]
    elif data["kind"] == "trade":
        channel, payload = "trades", [dict(raw, users=["SENSITIVE"])]
    else:
        row.update(fx_ms=raw["fx_ms"], fx_usd=raw["fx_usd"])
        if arc:
            channel = "l2Orderbook"
            payload = dict(timestamp=raw["source_ms"] * 1000 + 9, bids=raw["bids"], asks=raw["asks"])
        else:
            channel = "l2Book"
            levels = [[dict(px=p, sz=q, n=1) for p, q in raw[k]] for k in ("bids", "asks")]
            payload = dict(time=raw["source_ms"], levels=levels, coin=data["market"])
    if arc:
        frame = dict(channel=channel, type="channel_data", id=data.get("market", "SENSITIVE"), contents=payload)
    else:
        frame = dict(channel=channel, data=payload)
    return dict(row, frame=frame)


def frames(s, role):
    common = dict(role=role, collector=s.plan["collectors"][role], plan_sha256=s.statement["plan_sha256"])
    rows = s.rows[role]
    result: list[dict] = []
    result.append(dict(common, type="begin", first_seq=rows[0]["seq"], begin_ms=T0))
    for record in rows:
        event = native(record)
        prev = result[-1]
        if prev.get("observed_ms") == event["observed_ms"] and event["frame"]["channel"] in ("trades", "userFills"):
            prev["seqs"].extend(event["seqs"])
            key = "contents" if event["venue"] == "arcus" else "data"
            if role == "fills":
                prev["frame"][key]["fills"].extend(event["frame"][key]["fills"])
                if "matches" in event:
                    prev["matches"].extend(event["matches"])
            else:
                prev["frame"][key].extend(event["frame"][key])
        else:
            result.append(event)
    result.append(dict(common, type="end", through_ms=END, count=len(rows), drops=0, disconnects=0))
    return result


def pack(rows):
    return b"".join(map(encoded, rows))


def sequenced_market(s):
    rows = frames(s, "market")
    for index, row in enumerate(rows[1:-1], 1):
        frame = row["frame"]
        if frame["channel"] == "l2Orderbook":
            frame["contents"].update(lastSequenceId=index * 3, globalSequenceId=index * 10)
        else:
            for item in frame["contents"]:
                item["sequenceNumber"] = index * 10
    return rows


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional external signature library")
class QueueCapture(unittest.TestCase):
    def fixture(self, arc=False, controlled=False, *, short=False):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        s = PipeFixture(Path(directory.name).resolve(), arc)
        s.plan["origin"] = "controlled" if controlled else "synthetic"
        if short:
            s.plan.update(start_ms=T0 + 60, split_ms=T0 + 90, end_ms=T0 + 120, max_delivery_ms=40)
        s.prepare()
        s.registration = s.folder.parent / "registration"
        assignment = sources.assignment(s.plan, s.statement)
        write(s.registration, encoded(dict(assignment=assignment, signature=s.signatures["authority"])))
        # Discard the fixture's preassembled projections, reviewer and source receipts.
        for role in sources.ROLES:
            (s.folder / (role + ".jsonl")).unlink()
            del s.signatures[role]
        s.statement["streams"].clear()
        del s.signatures["reviewer"]
        s.receipt.unlink()
        return s

    def pipe(self, s, role, data, extra=()):
        result = subprocess.run(
            [
                sys.executable,
                "-IB",
                *extra,
                capture.__file__,
                "--queue-sources",
                s.folder,
                "--queue-registration",
                s.registration,
                "--queue-authority",
                s.authority,
                "--role",
                role,
            ],
            input=data,
            capture_output=True,
            timeout=15,
        )
        self.assertEqual(result.stderr, b"")
        self.assertNotIn(b"SENSITIVE", result.stdout)
        self.assertFalse(json.loads(result.stdout)["live_authorized"])
        return result

    def test_two_native_families_to_sample_cli(self):
        for arc in (False, True):
            s = self.fixture(arc)
            if arc:
                # Add the exchange's intermediate update between resting and
                # explicit cancellation. The separate maker fill must back it.
                orders = s.rows["orders"]
                partial = deepcopy(orders[2])
                at = s.rows["fills"][0]["data"]["raw"]["createdAt"]
                partial["observed_ms"] = at // 1000 + 1
                partial["data"]["raw"].update(status="PARTIALLY_FILLED", updatedAt=at, remainingSize="1")
                orders.insert(3, partial)
                for seq, item in enumerate(orders, orders[0]["seq"]):
                    item["seq"] = seq
            for role in sources.ROLES:
                rows = frames(s, role)
                if arc and role == "orders":
                    rows[4]["frame"]["contents"].update(status="OPEN", state="PARTIALLY_FILLED")
                    rows[5]["frame"]["contents"].update(state="CANCELED", cancelReason="MARKET_HALTED")
                    rows[2]["frame"]["contents"].update(state="CANCELED", cancelReason=None)
                if role in ("fills", "market"):
                    self.assertTrue(any(len(row.get("seqs", [])) > 1 for row in rows))
                proc = self.pipe(s, role, pack(rows))
                self.assertEqual(proc.returncode, 0, role)
                self.assertEqual(json.loads(proc.stdout)["status"], "PENDING_EXTERNAL_SIGNATURE")
                data = s.folder / f"{role}.jsonl"
                statement = s.folder / f"{role}.unsigned.json"
                self.assertEqual(data.read_bytes(), pack(s.rows[role]))
                for file in (data, statement):
                    self.assertEqual(file.stat().st_mode & 0o777, 0o600)
                    self.assertEqual(file.stat().st_nlink, 1)
                    self.assertNotIn(b"SENSITIVE", file.read_bytes())
                s.statement["streams"][role] = json.loads(statement.read_bytes())["seal"]
                s.signatures[role] = s.keys[role].sign(statement.read_bytes()).hex()
            self.assertFalse(s.receipt.exists())
            s.signatures["reviewer"] = s.keys["reviewer"].sign(encoded(s.statement)).hex()
            s.store()
            result = subprocess.run(
                [
                    sys.executable,
                    "-IB",
                    sample.__file__,
                    "--journal-dir",
                    s.folder.parent,
                    "--portfolio",
                    s.portfolio,
                    "--queue-sources",
                    s.folder,
                    "--queue-receipt",
                    s.receipt,
                    "--queue-authority",
                    s.authority,
                    "--start-ms",
                    str(T0),
                    "--split-ms",
                    str(SPLIT),
                    "--end-ms",
                    str(END),
                ],
                capture_output=True,
                timeout=15,
            )
            self.assertEqual(result.stderr, b"")
            self.assertEqual(result.returncode, 0, result.stdout)
            out = json.loads(result.stdout)
            self.assertTrue(out["separate_streams_checked"])
            self.assertFalse(out["fitted"] or out["live_authorized"] or out["provenance_verified"])
            for phase in out["phases"].values():
                self.assertEqual(
                    [phase[k] for k in ("attempts", "evaluated", "zero", "partial", "full")], [4, 3, 1, 1, 1]
                )
            with (s.folder / "fills.jsonl").open("ab") as f:
                f.write(b"{}\n")
            self.assertEqual(s.run()["status"], "INCOMPLETE_EVIDENCE")

    def blocked(self, s, role, data):
        with self.assertRaises((ValueError, LookupError, OSError, TypeError)):
            capture.capture(s.folder, s.registration, s.authority, role, io.BytesIO(data))
        self.assertFalse((s.folder / f"{role}.jsonl").exists())
        self.assertFalse((s.folder / f"{role}.unsigned.json").exists())

    def test_hl_execution_contradictions_cannot_be_stripped_from_a_batch(self):
        for role, changes in (
            ("orders", dict(reduceOnly=False)),
            ("orders", dict(tif="Ioc")),
            ("orders", dict(isTrigger=True)),
            ("orders", dict(orderType="Market")),
            ("fills", dict(dir="Open Long")),
            ("fills", dict(dir="Close Long")),
            ("fills", dict(liquidation={"method": "market"})),
            ("fills", dict(twapId=3)),
            ("fills", dict(startPosition="0")),
            ("fills", dict(startPosition="1")),
            ("fills", dict(startPosition="-0.9999999999999999999999999999999999999")),
        ):
            with self.subTest(role=role, changes=changes):
                s = self.fixture()
                rows = frames(s, role)
                data = rows[1]["frame"]["data"]
                target = data[0]["order"] if role == "orders" else data["fills"][0]
                target.update(changes)
                self.blocked(s, role, pack(rows))
        for envelope in (False, True):
            s = self.fixture()
            rows = frames(s, "fills")
            frame = rows[1]["frame"]
            (frame if envelope else frame["data"])["crossed"] = True
            self.blocked(s, "fills", pack(rows))

    def test_hl_valid_reductions_preserve_no_position_or_surplus_fields(self):
        s = self.fixture()
        order = frames(s, "orders")[1]
        order["frame"]["data"][0]["order"].update(reduceOnly=True, tif="Alo", orderType="Limit")
        self.assertEqual(list(capture._project(order)), [s.rows["orders"][0]["data"]])
        row = frames(s, "fills")[1]
        first = row["frame"]["data"]["fills"][0]
        first.update(dir="Close Short", startPosition="-1", liquidation=None)
        self.assertEqual(list(capture._project(row)), [s.rows["fills"][0]["data"]])
        first.update(side="A", dir="Close Long", startPosition="1.00")
        (event,) = capture._project(row)
        self.assertEqual(event["raw"]["side"], "A")
        self.assertNotIn("startPosition", event["raw"])
        first.update(startPosition="-1")
        with self.assertRaises(ValueError):
            list(capture._project(row))

    def test_arcus_private_counters_survive_signing_and_are_checked_by_channel(self):
        with TemporaryDirectory() as d:
            fixture = Synthetic(Path(d).resolve(), arcus=True)
            for role, base in (("orders", 500), ("fills", 70)):
                for i, record in enumerate(fixture.rows[role]):
                    row = native(record)
                    frame = row["frame"]
                    payload = frame["contents"]
                    target = payload if role == "orders" else payload["fills"][0]
                    target["sequenceNumber"] = str(base + i * 2)
                    frame["sequenceNumber"] = base + 2 * (i // 2 + 1) * 2
                    (record["data"],) = capture._project(row)
                    self.assertEqual(record["data"]["native_seq"], base + i * 2)
                    self.assertEqual(record["data"]["batch_seq"], frame["sequenceNumber"])
            fixture.prepare()
            self.assertEqual(fixture.run()["status"], "FROZEN_DIAGNOSTICS_ONLY")
            for role, stage in (("orders", "terminal_source_gap"), ("fills", "fill_source_gap")):
                data = fixture.rows[role][2]["data"]
                for field in ("native_seq", "batch_seq"):
                    original = data.pop(field)
                    for change in (None, 1, True, 2**64):
                        with self.subTest(role=role, field=field, change=change):
                            if change is not None:
                                data[field] = change
                            fixture.prepare()
                            report = fixture.run()
                            self.assertFalse(report["phases"])
                            self.assertIn(stage, report["gaps"])
                    data[field] = original

    def test_arcus_private_counter_faults_never_get_a_proposal(self):
        for role in ("orders", "fills"):
            for fault in ("rollback", "missing", "bool", "overflow", "mixed", "invalid_batch"):
                with self.subTest(role=role, fault=fault):
                    s = self.fixture(arc=True)
                    rows = frames(s, role)
                    for n, row in enumerate(rows[1:-1], 10):
                        frame = row["frame"]
                        payload = frame["contents"]
                        group = [payload] if role == "orders" else payload["fills"]
                        for item in group:
                            item["sequenceNumber"] = n
                        frame["sequenceNumber"] = n
                    frame = rows[2]["frame"]
                    payload = frame["contents"]
                    item = payload if role == "orders" else payload["fills"][0]
                    if fault == "missing":
                        del item["sequenceNumber"]
                    elif fault == "mixed":
                        frame["lastSequenceId"] = 100
                    elif fault == "invalid_batch":
                        frame["sequenceNumber"] = 2
                    else:
                        item["sequenceNumber"] = {"rollback": "1", "bool": True, "overflow": 2**64}[fault]
                    self.blocked(s, role, pack(rows))

    def test_arcus_market_header_and_book_must_match_the_roster(self):
        with TemporaryDirectory() as d:
            fixture = Synthetic(Path(d).resolve(), arcus=True)
            record = fixture.rows["market"][0]
            event = native(record)
            frame = event["frame"]
            payload = frame["contents"]
            for mid in (42, 43):
                payload.update(marketId=mid, marketDisplayName="P0")
                (record["data"],) = capture._project(event)
                fixture.prepare()
                report = fixture.run()
                if mid == 42:
                    self.assertEqual(report["status"], "FROZEN_DIAGNOSTICS_ONLY")
                else:
                    self.assertIn("market_source_gap", report["gaps"])
                    self.assertFalse(report["phases"])
            for index in (0, 2):
                for changes in (
                    dict(market="P1"),
                    dict(marketDisplayName="P1"),
                    dict(marketId=43),
                    dict(marketId=True),
                ):
                    event = native(fixture.rows["market"][index])
                    frame = event["frame"]
                    if index == 0:
                        frame["contents"]["marketId"] = 42
                    frame.update(changes)
                    with self.assertRaises(ValueError):
                        list(capture._project(event))

    def test_arcus_private_market_must_agree_with_dispatch_after_signing(self):
        for role, stage in (("orders", "terminal_source_gap"), ("fills", "fill_source_gap")):
            for layer in ("row", "frame"):
                with self.subTest(role=role, layer=layer), TemporaryDirectory() as d:
                    fixture = Synthetic(Path(d).resolve(), arcus=True)
                    record = fixture.rows[role][0]
                    event = native(record)
                    frame = event["frame"]
                    payload = frame["contents"]
                    target = payload if role == "orders" else payload["fills"][0]
                    for name in ("P0", "P1"):
                        if layer == "row":
                            target["marketDisplayName"] = name
                        else:
                            frame["market"] = name
                        (record["data"],) = capture._project(event)
                        fixture.prepare()
                        report = fixture.run()
                        if name == "P0":
                            self.assertEqual(report["status"], "FROZEN_DIAGNOSTICS_ONLY")
                        else:
                            self.assertFalse(report["phases"])
                            self.assertIn(stage, report["gaps"])
                    frame["marketId"] = 43
                    with self.assertRaises(ValueError):
                        list(capture._project(event))

    def test_arcus_trade_cannot_relabel_a_dispatched_market_id(self):
        with TemporaryDirectory() as d:
            fixture = Synthetic(Path(d).resolve(), arcus=True)
            trade = next(r["data"] for r in fixture.rows["market"] if r["data"]["kind"] == "trade")
            trade["market"] = trade["raw"]["marketDisplayName"] = "P1"
            fixture.prepare()
            report = fixture.run()
            self.assertFalse(report["phases"])
            self.assertIn("market_source_gap", report["gaps"])

    def test_arcus_inconsistent_reductions_never_become_maker_labels(self):
        for fields in (
            dict(liquidation={"method": "ADL", "liquidatedUser": "SENSITIVE"}),
            dict(positionEffect="OPEN_LONG"),
            dict(positionEffect="CLOSE_LONG"),
            dict(reduceOnly=False),
            dict(timeInForce="IOC"),
            dict(rejectionReason="MODIFY_SIZE_ALREADY_FILLED"),
            dict(cancelReason="MODIFY_CANCELED"),
            dict(status="REJECTED"),
            dict(state="CANCELED"),
            dict(originalSize="0.5"),
            dict(originalSize="2", remainingSize="1.01"),
            dict(remainingSize="-0.1"),
        ):
            with self.subTest(fields=fields.keys()):
                s = self.fixture(arc=True)
                rows = frames(s, "fills")
                rows[1]["frame"]["contents"]["fills"][0].update(fields)
                self.blocked(s, "fills", pack(rows))

    def test_arcus_only_unambiguous_order_actions_can_label_admission(self):
        for index, fields in (
            (1, dict(positionEffect="CLOSE_SHORT")),
            (2, dict(rejectionReason="MODIFY_SIZE_ALREADY_FILLED")),
            (4, dict(positionEffect="OPEN_LONG")),
            (6, dict(liquidation={"method": "LIQUIDATION"})),
            (7, dict(rejectionReason="ORDER_NOT_FOUND_FOR_CANCEL")),
            (7, dict(rejectionReason="DUPLICATE_CLIENT_ID")),
        ):
            with self.subTest(index=index, fields=fields):
                s = self.fixture(arc=True)
                rows = frames(s, "orders")
                rows[index]["frame"]["contents"].update(fields)
                self.blocked(s, "orders", pack(rows))

    def test_arcus_private_metadata_cannot_be_hidden_by_a_wrapper(self):
        for role, field, value in (
            ("orders", "rejectionReason", "ORDER_NOT_FOUND_FOR_MODIFY"),
            ("orders", "status", "REJECTED"),
            ("orders", "clientId", "other-client"),
            ("fills", "role", "TAKER"),
            ("fills", "status", "REJECTED"),
            ("fills", "orderId", "other-order"),
            ("fills", "side", "SELL"),
            ("fills", "order", {"status": "REJECTED"}),
            ("fills", "liquidation", {"method": "ADL"}),
            ("fills", "remainingSize", "999"),
            ("fills", "positionEffect", "OPEN_LONG"),
        ):
            for envelope in (False, True):
                with self.subTest(role=role, field=field, envelope=envelope):
                    s = self.fixture(arc=True)
                    rows = frames(s, role)
                    frame = rows[1]["frame"]
                    if role == "orders":
                        frame["contents"] = dict(orders=[frame["contents"]])
                    (frame if envelope else frame["contents"])[field] = value
                    self.blocked(s, role, pack(rows))

    def test_arcus_batch_members_cannot_merge_order_and_fill_records(self):
        for role, fields in (
            ("orders", dict(tradeId="other-trade")),
            ("orders", dict(role="TAKER")),
            ("fills", dict(order={"status": "REJECTED"})),
            ("fills", dict(fills=[{"role": "TAKER"}])),
        ):
            with self.subTest(role=role, fields=fields.keys()):
                s = self.fixture(arc=True)
                rows = frames(s, role)
                frame = rows[1]["frame"]
                if role == "orders":
                    frame["contents"] = dict(orders=[frame["contents"]])
                frame["contents"][role][0].update(fields)
                self.blocked(s, role, pack(rows))

    def test_arcus_optional_fill_quantities_survive_projection_without_metadata(self):
        s = self.fixture(arc=True)
        rows = frames(s, "fills")
        first = rows[1]["frame"]["contents"]["fills"][0]
        first.update(originalSize="2", remainingSize="1", positionEffect="CLOSE_SHORT", liquidation=None)
        second, third = rows[2]["frame"]["contents"]["fills"]
        second.update(originalSize="2.00", remainingSize="1.5")
        third.update(remainingSize="0")
        self.assertEqual(self.pipe(s, "fills", pack(rows)).returncode, 0)
        saved = (s.folder / "fills.jsonl").read_bytes()
        self.assertNotIn(b"SENSITIVE", saved)
        self.assertNotIn(b"liquidation", saved)
        raw = [json.loads(line)["data"]["raw"] for line in saved.splitlines()]
        self.assertEqual(raw[0]["originalSize"], "2")
        self.assertEqual([r["remainingSize"] for r in raw[:3]], ["1", "1.5", "0"])
        self.assertNotIn("originalSize", raw[2])
        rows = frames(s, "orders")
        rows[6]["frame"]["contents"]["positionEffect"] = "CLOSE_SHORT"
        rows[7]["frame"]["contents"]["rejectionReason"] = "POST_ONLY_WOULD_CROSS"
        self.assertEqual(self.pipe(s, "orders", pack(rows)).returncode, 0)

    def test_interrupted_or_inconsistent_pipe(self):
        for field, value, index in [
            ("count", 1, -1),
            ("drops", 1, -1),
            ("disconnects", 1, -1),
            ("drops", False, -1),
            ("through_ms", END - 1, -1),
            ("collector", "0" * 64, 2),
            ("plan_sha256", "a" * 64, -1),
            ("role", "orders", 1),
            ("seqs", [31], 2),
            ("seqs", [33], 2),
            ("seqs", [31, 32], 1),
            ("observed_ms", T0, 2),
            ("begin_ms", T0 + 1, 0),
            ("begin_ms", T0 - 20, 0),
        ]:
            with self.subTest(field=field, value=value):
                s = self.fixture()
                rows = frames(s, "dispatch")
                rows[index][field] = value
                self.blocked(s, "dispatch", pack(rows))
        for mode in ("lost", "post", "truncated", "duplicate", "oversized"):
            s = self.fixture()
            rows = frames(s, "dispatch")
            contents = {
                "lost": pack(rows[:-1]),
                "post": pack(rows + [rows[-1]]),
                "truncated": pack(rows)[:-1],
                "duplicate": pack(rows).replace(b'{"begin_ms":', b'{"begin_ms":1,"begin_ms":'),
                "oversized": b" " * sources.LIMIT + pack(rows),
            }
            self.blocked(s, "dispatch", contents[mode])

    def test_arcus_delta_wrappers_and_numeric_fields(self):
        s = self.fixture(arc=True)
        for role, wrappers in (
            ("orders", ("order", "orders", "orderUpdates", "data", "updates")),
            ("fills", ("fill", "fills")),
        ):
            row = frames(s, role)[1]
            raw = s.rows[role][0]["data"]["raw"]
            for wrapper in wrappers:
                row["frame"]["contents"] = {wrapper: raw if wrapper in ("order", "fill") else [raw]}
                line = (
                    encoded(row)
                    .replace(b'"price":"10"', b'"price":10.0')
                    .replace(str(raw["createdAt"]).encode(), encoded(str(raw["createdAt"])).strip())
                )
                (out,) = capture._project(capture._read(io.BytesIO(line)))
                self.assertEqual(out["raw"]["price"], "10.0")
                self.assertEqual(out["raw"]["createdAt"], raw["createdAt"])

    def test_native_failures(self):
        for role, arc, change in [
            ("orders", True, lambda e: e["frame"].update(type="subscribed")),
            ("orders", False, lambda e: e["frame"].update(isSnapshot=True)),
            ("orders", False, lambda e: e["frame"].update(channel="userFills")),
            ("orders", True, lambda e: e["frame"]["contents"].pop("reduceOnly")),
            ("orders", True, lambda e: e["frame"]["contents"].update(updates=[])),
            ("fills", True, lambda e: e.pop("matches")),
            ("fills", True, lambda e: e.update(matches=[[]])),
            ("fills", False, lambda e: e["frame"]["data"].update(isSnapshot=True)),
            ("fills", False, lambda e: e["frame"]["data"]["fills"].append(e["frame"]["data"]["fills"][0])),
            ("market", True, lambda e: e["frame"].update(channel="l2OrderbookUpdates")),
            ("market", False, lambda e: e.pop("fx_usd")),
            ("dispatch", False, lambda e: e["data"].update(account="SENSITIVE")),
        ]:
            with self.subTest(role=role, arc=arc):
                s = self.fixture(arc)
                rows = frames(s, role)
                change(rows[1])
                self.blocked(s, role, pack(rows))

    def test_arcus_projection_rejects_transient_cancels_and_contradictory_states(self):
        for index, fields in (
            (2, dict(cancelReason="MODIFY_CANCELED")),
            (4, dict(cancelReason="MODIFY_CANCELED")),
            (2, dict(cancelReason="FUTURE_REASON")),
            (2, dict(cancelReason="")),
            (1, dict(cancelReason="MARKET_HALTED")),
            (6, dict(cancelReason="MARKET_HALTED")),
            (1, dict(state="PARTIALLY_FILLED")),
            (1, dict(state="PARTIALLY_FILLED", remainingSize="0")),
            (1, dict(state="PARTIALLY_FILLED", remainingSize="1", timeInForce="IOC")),
            (1, dict(state="OPEN", remainingSize="1")),
            (1, dict(remainingSize="1")),
            (4, dict(state="PARTIALLY_FILLED")),
            (6, dict(state="CANCELED")),
        ):
            with self.subTest(index=index, fields=fields):
                s = self.fixture(arc=True)
                rows = frames(s, "orders")
                rows[index]["frame"]["contents"].update(fields)
                self.blocked(s, "orders", pack(rows))

    def test_arcus_private_batch_has_one_market_even_without_an_explicit_filter(self):
        for role in ("orders", "fills"):
            s = self.fixture(arc=True)
            row = frames(s, role)[1]
            frame = row["frame"]
            frame["market"] = "SENSITIVE"
            if role == "orders":
                content = frame["contents"]
                frame["contents"] = {"orders": [content, deepcopy(content)]}
            else:
                row["matches"] *= 2
                frame["contents"]["fills"] *= 2
            records = frame["contents"][role]
            records[1] = dict(records[1], marketDisplayName="SENSITIVE")
            self.assertNotIn("SENSITIVE", str(list(capture._project(row))))
            for change in (dict(marketId=43), dict(marketDisplayName="DIFFERENT")):
                with self.subTest(role=role, change=change), self.assertRaises(ValueError):
                    records[1] = dict(records[0], **change)
                    list(capture._project(row))

    def test_no_silent_choice_of_a_second_feed_or_degraded_projection(self):
        for role, arc, change in (
            ("orders", True, lambda f: f["contents"].update(fills=[])),
            ("orders", True, lambda f: f.update(data=[])),
            ("orders", True, lambda f: f.update(cancelReason="MODIFY_CANCELED")),
            ("orders", True, lambda f: f.update(contents=dict(order=f["contents"], cancelReason="MODIFY_CANCELED"))),
            ("orders", False, lambda f: f.update(contents=[])),
            ("orders", False, lambda f: f.update(type="snapshot")),
            ("orders", False, lambda f: f["data"][0]["order"].update(sz="0", origSz="0")),
            ("fills", True, lambda f: f["contents"].update(orderUpdates=[])),
            ("fills", False, lambda f: f["data"].update(updates=[])),
            ("market", True, lambda f: f["contents"].update(roundStep=10)),
            ("market", False, lambda f: f["data"].update(nSigFigs=3)),
            ("market", False, lambda f: f["data"]["levels"][0][0].update(px="15")),
            ("market", False, lambda f: f["data"]["levels"][0][1].update(px="10")),
        ):
            with self.subTest(role=role, arc=arc):
                s = self.fixture(arc)
                rows = frames(s, role)
                change(rows[1]["frame"])
                self.blocked(s, role, pack(rows))

    def test_invalid_market_clock_prices_and_sizes_never_get_a_proposal(self):
        for arc in (True, False):
            key, ts, scale = ("contents", "timestamp", 1000) if arc else ("data", "time", 1)
            for row_index, field, value in (
                (1, ts, END * scale),
                (3, ts, END * scale),
                (3, "size" if arc else "sz", "0"),
                (3, "price" if arc else "px", "-1"),
                (3, "marketId" if arc else "tid", True),
            ):
                with self.subTest(arc=arc, field=field):
                    s = self.fixture(arc)
                    rows = frames(s, "market")
                    payload = rows[row_index]["frame"][key]
                    target = payload[0] if row_index == 3 else payload
                    target[field] = value
                    self.blocked(s, "market", pack(rows))

    def test_arcus_market_watermarks_survive_projection(self):
        s = self.fixture(arc=True)
        rows = sequenced_market(s)
        capture.capture(s.folder, s.registration, s.authority, "market", io.BytesIO(pack(rows)))
        raw = [json.loads(line)["data"]["raw"] for line in (s.folder / "market.jsonl").read_bytes().splitlines()]
        self.assertEqual((raw[0]["lastSequenceId"], raw[0]["globalSequenceId"]), (3, 10))
        self.assertEqual([r["sequenceNumber"] for r in raw[5:7]], [60, 60])

    def test_arcus_rollbacks_and_mixed_trade_batches_never_get_a_proposal(self):
        for fault in ("book", "global", "missing", "trade", "mixed", "bool", "overflow", "stale", "version"):
            with self.subTest(fault=fault):
                s = self.fixture(arc=True)
                rows = sequenced_market(s)
                a, b, trade, _, _, batch = [row["frame"]["contents"] for row in rows[1:7]]
                if fault == "book":
                    b["lastSequenceId"] = a["lastSequenceId"] - 1
                elif fault == "global":
                    b["globalSequenceId"] = a["globalSequenceId"] - 1
                elif fault == "missing":
                    del b["globalSequenceId"]
                elif fault == "trade":
                    trade[0]["sequenceNumber"] = 61
                elif fault == "mixed":
                    batch[1]["sequenceNumber"] = 61
                elif fault == "bool":
                    b["lastSequenceId"] = True
                elif fault == "stale":
                    trade[0]["timestamp"] = b["timestamp"] - 1_000
                elif fault == "version":
                    b["lastSequenceId"] = a["lastSequenceId"]
                else:
                    b["lastSequenceId"] = 2**64
                self.blocked(s, "market", pack(rows))

    def test_no_overwrite_no_resume_or_raw_errors(self):
        s = self.fixture()
        blob = pack(frames(s, "orders"))
        failed = self.pipe(s, "orders", blob[:-1] + b"SENSITIVE\n")
        self.assertEqual(failed.returncode, 2)
        partial = s.folder / "orders.partial"
        before = partial.read_bytes()
        self.assertNotIn(b"SENSITIVE", before)
        self.blocked(s, "orders", blob)
        self.assertEqual(before, partial.read_bytes())
        result = self.pipe(s, "dispatch", pack(frames(s, "dispatch")))
        self.assertEqual(result.returncode, 0)
        contents = {p: p.read_bytes() for p in s.folder.iterdir()}
        self.assertEqual(self.pipe(s, "dispatch", pack(frames(s, "dispatch"))).returncode, 2)
        self.assertEqual(contents, {p: p.read_bytes() for p in s.folder.iterdir()})

    def test_preregistration_and_access(self):
        s = self.fixture()
        blob = pack(frames(s, "orders"))
        self.assertEqual(self.pipe(s, "orders", blob, extra=("-S",)).returncode, 2)
        s.registration.chmod(0o644)
        self.blocked(s, "orders", blob)
        s.registration.chmod(0o600)
        s.folder.chmod(0o755)
        self.blocked(s, "orders", blob)
        s.folder.chmod(0o700)
        s.registration = s.folder.parent / "link"
        s.registration.symlink_to(s.folder.parent / "registration")
        self.blocked(s, "orders", blob)
        s.registration = s.folder.parent / "registration"
        envelope = json.loads(s.registration.read_bytes())
        write(s.registration, encoded(dict(envelope, signature="00" * 64)))
        self.blocked(s, "orders", blob)
        write(s.registration, encoded(envelope))
        write(s.folder / "plan.json", encoded(dict(s.plan, origin="controlled")))
        self.blocked(s, "orders", blob)
        self.assertFalse((s.folder / "orders.partial").exists())

    def test_no_historical_controlled_data_and_clock_guard(self):
        s = self.fixture(controlled=True)
        blob = pack(frames(s, "dispatch"))
        self.assertEqual(self.pipe(s, "dispatch", blob).returncode, 2)
        self.assertFalse((s.folder / "dispatch.partial").exists())
        for shift in (0, -1, 21):
            s = self.fixture(controlled=True)
            head, order, *_, end = frames(s, "dispatch")
            clock = [T0, T0, order["observed_ms"] + shift, END]
            reader, writer = os.pipe()
            with os.fdopen(writer, "wb") as upstream:
                upstream.write(pack([head, order, dict(end, count=1)]))
            with os.fdopen(reader, "rb") as stream, aligned_clock(clock):
                if shift:
                    with self.assertRaises(ValueError):
                        capture.capture(s.folder, s.registration, s.authority, "dispatch", stream)
                else:
                    result = capture.capture(s.folder, s.registration, s.authority, "dispatch", stream)
                    self.assertEqual(result["status"], "PENDING_EXTERNAL_SIGNATURE")
                self.assertTrue(os.get_blocking(reader))

    def test_stalled_header_incomplete_body_and_missing_eof_are_bounded(self):
        for phase in ("header", "body", "eof"):
            with self.subTest(phase=phase):
                s = self.fixture(controlled=True, short=True)
                head, order, *_, end = frames(s, "dispatch")
                order["observed_ms"] = T0 + 70
                end.update(through_ms=T0 + 120, count=1)
                raw = {"header": b"{", "body": encoded(head) + b"{", "eof": pack([head, order, end])}[phase]
                reader, writer = os.pipe()
                with os.fdopen(writer, "wb", buffering=0) as sender, os.fdopen(reader, "rb") as stream:
                    sender.write(raw)
                    # A blocking regression must not hang the test process.
                    guard = threading.Timer(2, sender.close)
                    guard.start()
                    try:
                        with aligned_clock([T0, T0, T0 + 70, T0 + 120]), self.assertRaises(TimeoutError):
                            capture.capture(s.folder, s.registration, s.authority, "dispatch", stream)
                        self.assertFalse(sender.closed)
                        self.assertTrue(os.get_blocking(reader))
                        self.assertFalse((s.folder / "dispatch.unsigned.json").exists())
                        self.assertFalse((s.folder / "dispatch.jsonl").exists())
                    finally:
                        guard.cancel()
                        guard.join()

    def test_wall_clock_jump_cannot_shorten_a_controlled_window(self):
        s = self.fixture(controlled=True)
        head, order, *_, end = frames(s, "dispatch")
        clock = [T0, T0, order["observed_ms"], END]
        reader, writer = os.pipe()
        with os.fdopen(writer, "wb") as sender:
            sender.write(pack([head, order, dict(end, count=1)]))
        with (
            os.fdopen(reader, "rb") as stream,
            patch.object(capture, "_now", side_effect=clock),
            patch.object(capture, "_mono_ms", return_value=0),
            self.assertRaises(ValueError),
        ):
            capture.capture(s.folder, s.registration, s.authority, "dispatch", stream)
        self.assertFalse((s.folder / "dispatch.unsigned.json").exists())

    def test_invalid_cli_never_echoes_arguments(self):
        s = self.fixture()
        result = self.pipe(s, "SENSITIVE", b"")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stdout)["status"], "CAPTURE_INCOMPLETE")

    def test_switched_root_cannot_receive_private_partial(self):
        s = self.fixture()
        kept = s.folder.parent / "original"

        class Replacement(io.BytesIO):
            def readline(self, size: int | None = -1) -> bytes:
                if not kept.exists():
                    s.folder.rename(kept)
                    s.folder.mkdir(mode=0o700)
                return super().readline(size)

        with self.assertRaises((ValueError, OSError)):
            capture.capture(s.folder, s.registration, s.authority, "dispatch", Replacement(pack(frames(s, "dispatch"))))
        self.assertEqual(list(s.folder.iterdir()), [])
        self.assertFalse((kept / "dispatch.unsigned.json").exists())

    def test_partial_that_lost_private_permissions_cannot_be_published(self):
        s = self.fixture()
        partial = s.folder / "fills.partial"

        class ChangingPipe(io.BytesIO):
            def read(self, size: int | None = -1) -> bytes:
                partial.chmod(0o644)
                return super().read(size)

        with self.assertRaises(ValueError):
            capture.capture(s.folder, s.registration, s.authority, "fills", ChangingPipe(pack(frames(s, "fills"))))
        self.assertTrue(partial.is_file())
        self.assertFalse((s.folder / "fills.jsonl").exists())
        self.assertFalse((s.folder / "fills.unsigned.json").exists())

    def test_changed_registration_during_capture(self):
        s = self.fixture()

        class ChangingPipe(io.BytesIO):
            def read(self, size: int | None = -1) -> bytes:
                # Replace the registrar's file with identical bytes while the stream is open.
                replacement = s.registration.with_suffix(".new")
                write(replacement, s.registration.read_bytes())
                replacement.replace(s.registration)
                return super().read(size)

        stream = ChangingPipe(pack(frames(s, "market")))
        with self.assertRaises(ValueError):
            capture.capture(s.folder, s.registration, s.authority, "market", stream)
        self.assertFalse((s.folder / "market.unsigned.json").exists())


if __name__ == "__main__":
    unittest.main()
