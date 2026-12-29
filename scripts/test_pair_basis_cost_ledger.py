"""Synthetic only. No recorded fills, no public clients and no private ledger."""

from __future__ import annotations

import copy
import unittest
from decimal import Decimal as D

if __package__:
    from . import pair_basis_cost_ledger as p
    from . import test_pair_basis_public_fees as samples
else:
    import pair_basis_cost_ledger as p
    import test_pair_basis_public_fees as samples

T = samples.SLOT - samples.SLOT % p.DAY
SLOT = next(iter(p.SLOTS))


def event(sent: int, trades: list[tuple[str, str, str, bool]], final: list[str]) -> dict:
    orders = []
    decision = sent
    for leg, size, px, reduce in trades:
        qty = str(abs(D(size)))
        orders.append(
            dict(
                leg=leg,
                buy=D(size) > 0,
                qty=qty,
                filled=qty,
                limit=px,
                avg_px=px,
                reduce_only=reduce,
                tif="ioc",
                sent_ms=sent,
                arrival_ms=sent + 250,
                terminal_ms=sent + 500,
                ack_ms=sent + 500,
                cancel_effective_ms=None,
                status="filled",
                fills=[[sent + 250, qty, px]],
                fill_source_ms=[sent + 250],
            )
        )
        sent += 500
    return dict(decision_ms=decision, end_ms=sent, pair_id=SLOT, orders=orders, positions=final)


def trace(epoch: int = T, close: bool = True) -> dict:
    events = [
        event(
            epoch - 5000,
            [
                ("primary", "1", "100", False),
                ("hedge", "-0.5", "100.20", False),
                ("primary", "-0.5", "99", True),
            ],
            ["0.5", "-0.5"],
        )
    ]
    if close:
        events.append(
            event(epoch + 1000, [("primary", "-0.5", "101", True), ("hedge", "0.5", "100.8", True)], ["0", "0"])
        )
    slots = [dict(pair_id=s, positions=events[-1]["positions"] if s == SLOT else ["0", "0"]) for s in p.SLOTS]
    events[0]["before"] = ["0", "0"]
    if close:
        events[1]["before"] = ["0.5", "-0.5"]
    for slot in slots:
        slot["simulated_native_gross_cash"] = ["0", "0"]
    slots[0]["simulated_native_gross_cash"] = ["0", "-0.3"] if close else ["-50.5", "50.1"]
    checkpoints = []
    for boundary in p.boundaries(epoch - 10000, epoch + 6000)[:-1]:
        prior = [e for e in events if e["decision_ms"] < boundary]
        poll = max(boundary, prior[-1]["end_ms"] if prior else boundary)
        checkpoints.append(
            dict(
                boundary_ms=boundary,
                first_poll_ms=poll,
                event_count=len(prior),
                risk_mark_available=True,
                open_slots=int(bool(prior) and any(map(D, prior[-1]["positions"]))),
            )
        )
    arm = dict(
        boundaries=checkpoints,
        scorable=False,
        disable_rth_passive_exit=False,
        events=events,
        slots=slots,
        orders=5 if close else 3,
        stop=None,
        end_ms=epoch + 5900,
    )
    return dict(
        start_ms=epoch - 10000,
        cutoff_ms=epoch + 6000,
        queue="zero",
        scorable=False,
        live_authorized=False,
        A=arm,
        B=dict(copy.deepcopy(arm), disable_rth_passive_exit=True),
    )


def quote(at: int = T - 6000) -> dict:
    pair = dict(available_ms=at, observed_ms=at - 2, valid_until_ms=at - 2 + 60_000, status="ok", worst_depeg_bps="10")
    for leg in p.LEGS:
        pair.update({leg + "_bid": "0.999", leg + "_ask": "1.001", leg + "_usd": "1"})
    return pair


def snapshot(epoch: int = T) -> dict:
    snap = samples.fixture()
    diff = epoch - samples.SLOT
    snap["slot_ms"] = epoch
    snap["started_ns"] += diff * p.rules.NS
    for k, (url, body) in p.rules.requests_for(epoch).items():
        row = snap["sources"][k]
        row["request_sha256"] = p.digest({"url": url, "body": body})
        for i in ("sent_ns", "received_ns"):
            row[i] += diff * p.rules.NS
        row["available_ms"] += diff
        row["projection"] = p.rules.project(k, samples.sample(k, epoch), epoch, row["received_ns"])
    return snap


def supplement(data: dict) -> dict:
    doc = p._empty(p.digest(data), data["cutoff_ms"])
    doc["asof_ms"] = T + 600_000
    for arm in "AB":
        info = doc["arms"][arm]
        seq = 0
        for e in data[arm]["events"]:
            for o in e["orders"]:
                t = o["arrival_ms"]
                currency = "USDG" if o["leg"] == "primary" else "USDC"
                info["fees"].append(
                    dict(
                        arm=arm,
                        slot=SLOT,
                        leg=o["leg"],
                        receipt_sha256=p.digest(dict(arm=arm, seq=seq)),
                        currency=currency,
                        fill_index=seq,
                        execution_ms=t,
                        posted_ms=t + 20,
                        available_ms=t + 50,
                        maker=False,
                        signed_qty=o["qty"] if o["buy"] else "-" + o["qty"],
                        price=o["avg_px"],
                        fee_native="0.01",
                    )
                )
                seq += 1
        for leg in p.LEGS:
            arc = leg == "primary"
            settle = T if arc else T + 27
            info["marks"].append(
                dict(
                    arm=arm,
                    slot=SLOT,
                    leg=leg,
                    close_ms=T,
                    source_ms=T - 30,
                    receipt_ms=T - 20,
                    available_ms=T - 10,
                    bid="100",
                    ask="102",
                )
            )
            info["funding"].append(
                dict(
                    arm=arm,
                    slot=SLOT,
                    leg=leg,
                    receipt_sha256=p.digest(dict(arm=arm, leg=leg)),
                    currency="USDG" if arc else "USDC",
                    slot_ms=T,
                    settlement_ms=settle,
                    settlement_price="100",
                    signed_qty="0.5" if arc else "-0.5",
                    rate="-0.000001" if arc else "0.000001",
                    posted_ms=T + 1250 if arc else T + 30,
                    available_ms=T + 410_000,
                    payment_native="0.00005",
                )
            )
    return doc


class Ledger(unittest.TestCase):
    def setUp(self) -> None:
        self.data = trace()
        self.doc = supplement(self.data)

    def run_case(self) -> dict:
        return p.reconcile(self.data, [quote()], [snapshot()], self.doc)

    def test_income_bridge_with_unwind_and_settlement(self):
        result = self.run_case()
        self.assertFalse(result["scorable"])
        self.assertIsNone(result["verified_net_delta_usd"])
        self.assertEqual(result["segments"], 2)
        for record in result["arms"].values():
            self.assertEqual(record["gaps"], {})
            self.assertEqual(record["counts"]["unwind_fills"], 1)
            self.assertEqual(record["counts"]["carried_leg_closes"], 2)
            self.assertEqual(record["observed_native_cash"]["primary_unwind"], D("49.5"))
            base = record["modeled_statements"]["mid"]
            self.assertEqual(base["gross_cash_usd"], D("-0.30"))
            self.assertEqual(base["fees_usd"], D("0.05"))
            self.assertEqual(base["funding_usd"], D("0.0001"))
            self.assertEqual(base["net_usd"], D("-0.3499"))
            self.assertIsNone(base["conditional_tier0_fee_usd"])
            stress = record["modeled_statements"]["fx_stress"]
            self.assertEqual(stress["net_usd"], D("150.1001") * D(".999") - D("150.45") * D("1.001"))
            self.assertIsNone(record["verified_net_usd"])
            self.assertIsNone(record["paid_fees_usd"])

    def test_negative_fee_uses_bid_for_stress(self):
        self.doc["arms"]["A"]["fees"][0]["fee_native"] = "-0.01"
        stress = self.run_case()["arms"]["A"]["modeled_statements"]["fx_stress"]
        self.assertEqual(stress["fees_usd"], D("0.04") * D("1.001") - D(".01") * D(".999"))

    def test_public_fee_is_only_a_condition(self):
        arm = p.reconcile(trace(T + 410_000), [quote(T + 404_000)], [snapshot()])["arms"]["A"]
        mid = arm["modeled_statements"]["mid"]
        self.assertEqual(mid["conditional_tier0_fee_usd"], (D("200") * 225 + D("100.5") * 90) / D("1000000"))
        self.assertIsNone(mid["fees_usd"])
        self.assertIsNone(mid["net_usd"])
        self.assertEqual(arm["gaps"]["missing_fee_statement"], 5)

    def test_future_or_stale_snapshot_is_not_carried(self):
        for when in (T + 390_000, T + 720_000):
            x = p.reconcile(trace(when), [quote(when - 6000)], [snapshot()])["arms"]["A"]
            self.assertIsNone(x["modeled_statements"]["mid"]["conditional_tier0_fee_usd"])

    def test_inventory_without_market_data_is_not_marked_at_par(self):
        data = trace(T + 100_000, False)
        arm = p.reconcile(data, [quote(T + 94_000)])["arms"]["A"]
        self.assertEqual(arm["gaps"]["missing_inventory_mark"], 2)
        self.assertIsNone(arm["modeled_statements"]["mid"]["inventory_change_usd"])
        self.assertEqual(arm["modeled_statements"]["mid"]["gross_cash_usd"], D("-0.40"))

    def test_valuation_of_open_both_legs(self):
        data = trace(T + 100_000, False)
        doc = supplement(data)
        for arm in "AB":
            doc["arms"][arm]["funding"] = []
            for mark in doc["arms"][arm]["marks"]:
                for key in ("source_ms", "receipt_ms", "available_ms", "close_ms"):
                    mark[key] += 106_000
                if mark["leg"] == "hedge":
                    mark.update(bid="99", ask="101")
        result = p.reconcile(data, [quote(T + 94_000)], [], doc)["arms"]["A"]
        self.assertEqual(result["modeled_statements"]["mid"]["inventory_change_usd"], D("0.5"))
        self.assertEqual(result["modeled_statements"]["mid"]["net_usd"], D("0.07"))

    def test_mark_gap_propagates_even_if_flat_at_cutoff(self):
        for bad in (dict(receipt_ms=T - 500, source_ms=T - 501), dict(available_ms=T)):
            self.doc = supplement(self.data)
            self.doc["arms"]["A"]["marks"][0].update(bad)
            result = self.run_case()["arms"]["A"]
            self.assertEqual(result["gaps"]["missing_inventory_mark"], 1)
            self.assertIsNone(result["modeled_statements"]["daily_digest"])
            self.assertIsNone(result["modeled_statements"]["mid"]["net_usd"])

    def test_published_rate_requires_price_and_posting(self):
        for arm in self.doc["arms"].values():
            arm["funding"] = []
        result = self.run_case()["arms"]["A"]
        self.assertEqual(result["gaps"]["missing_settlement_posting"], 2)
        self.assertIsNone(result["modeled_statements"]["mid"]["funding_usd"])

    def test_bad_statement_fails_closed(self):
        for group, bad in [
            ("fees", dict(price="101")),
            ("fees", dict(currency="USDC")),
            ("fees", dict(available_ms=T + 800_000)),
            ("fees", dict(arm="B")),
            ("fees", dict(signed_qty="-1")),
            ("funding", dict(posted_ms=T + 1)),
            ("funding", dict(payment_native="-0.00005")),
            ("funding", dict(rate="0")),
            ("funding", dict(settlement_ms=T + 1)),
            ("funding", dict(settlement_price="101")),
        ]:
            self.doc = supplement(self.data)
            self.doc["arms"]["A"][group][0].update(bad)
            with self.assertRaises(ValueError):
                self.run_case()

    def test_duplicate_statement_fails_closed(self):
        for group in ("marks", "fees", "funding"):
            self.doc = supplement(self.data)
            rows = self.doc["arms"]["A"][group]
            rows.append(rows[0])
            with self.assertRaises(ValueError):
                self.run_case()

    def test_missing_public_history_is_not_rounded_to_zero(self):
        result = p.reconcile(self.data, [quote()], [snapshot()])["arms"]["A"]
        self.assertEqual(result["gaps"]["missing_exposed_rate"], 2)
        self.assertIsNone(result["modeled_statements"]["mid"]["funding_usd"])

    def test_duplication_commitment_or_trace_inconsistency(self):
        for bad in (
            dict(fills=[]),
            dict(fill_source_ms=[T + 10]),
            dict(limit="99.99"),
            dict(filled="0.1"),
            dict(status="miss"),
            dict(avg_px="99"),
            dict(qty="2"),
            dict(reduce_only=True),
        ):
            data = trace()
            data["A"]["events"][0]["orders"][0].update(bad)
            with self.assertRaises(ValueError):
                p.reconcile(data)
        self.data["A"]["events"].append(self.data["A"]["events"][0])
        with self.assertRaises(ValueError):
            p.reconcile(self.data)
        self.data = trace()
        self.data["queue"] = "visible"
        with self.assertRaises(ValueError):
            self.run_case()

    def test_funding_fill_identity_tie(self):
        data = trace(T + 4750)
        doc = supplement(data)
        for arm in doc["arms"].values():
            arm["funding"] = []
            arm["marks"] = []
        result = p.reconcile(data, [quote()], [snapshot()], doc)["arms"]["A"]
        self.assertEqual(result["gaps"]["ambiguous_funding_time"], 1)
        self.assertIsNone(result["modeled_statements"]["mid"]["net_usd"])

    def test_no_future_or_fill_forward_across_fx_gap(self):
        for rows in ([quote(T + 100)], [quote(T - 70_000)], [quote(), dict(status="missing", available_ms=T - 5000)]):
            result = p.reconcile(self.data, rows, [snapshot()], self.doc)["arms"]["A"]
            self.assertIsNone(result["modeled_statements"]["mid"]["gross_cash_usd"])
            self.assertGreater(result["gaps"]["missing_fill_fx"], 0)
        with self.assertRaises(ValueError):
            p.reconcile(self.data, [quote(), quote()])

    def test_unknown_terminal_keeps_observed_cash_and_blocks_totals(self):
        self.data["A"]["events"][0]["orders"][0]["status"] = "unknown"
        self.data["A"]["stop"] = "halted"
        self.doc = supplement(self.data)
        result = self.run_case()["arms"]["A"]
        self.assertEqual(result["gaps"]["unknown_orders"], 1)
        self.assertIsNone(result["modeled_statements"]["mid"]["net_usd"])

    def test_midnight_checkpoints_and_truncated_trace(self):
        self.data["A"]["boundaries"] = []
        self.doc = supplement(self.data)
        rec = self.run_case()["arms"]["A"]
        self.assertEqual(rec["gaps"]["truncated_trace"], 1)
        self.assertIsNone(rec["modeled_statements"]["mid"]["net_usd"])
        self.data["B"]["boundaries"][0]["open_slots"] = 0
        with self.assertRaises(ValueError):
            p.reconcile(self.data)

    def test_native_bridge_and_before_state_required(self):
        for field in ("simulated_native_gross_cash", "positions", "before", "ack_ms"):
            data = trace()
            event0 = data["A"]["events"][0]
            if field == "ack_ms":
                event0["orders"][0][field] -= 1
            elif field == "before":
                event0[field][0] = "0.01"
            else:
                data["A"]["slots"][0][field][0] = "0.01"
            with self.assertRaises(ValueError):
                p.reconcile(data)

    def test_multilevel_ioc_and_partial_fill_are_costed_per_execution(self):
        order = self.data["A"]["events"][0]["orders"][0]
        arrival = order["arrival_ms"]
        order.update(
            limit="101",
            fills=[[arrival, "0.5", "99"], [arrival, "0.5", "101"]],
            fill_source_ms=[arrival, arrival],
            status="partial",
            qty="1.01",
        )
        item = p.reconcile(self.data, [quote()])["arms"]["A"]
        self.assertEqual(item["counts"]["partial_orders"], 1)
        self.assertEqual(item["counts"]["fills"], 6)
        self.assertEqual(item["gaps"]["missing_fee_statement"], 6)
        self.assertEqual(item["modeled_statements"]["mid"]["gross_cash_usd"], D("-0.3"))

    def test_passive_uses_execution_time_not_receipt(self):
        order = self.data["A"]["events"][1]["orders"][1]
        at = order["arrival_ms"]
        order.update(tif="post_only", fill_source_ms=[at + 25], fills=[[at + 100, "0.5", "100.8"]])
        # At the trade timestamp the last quote is still valid. A gap arrives before capture.
        q = [quote(), dict(status="missing", available_ms=at + 50)]
        rec = p.reconcile(self.data, q)["arms"]["A"]
        self.assertEqual(rec["modeled_statements"]["mid"]["gross_cash_usd"], D("-0.3"))
        order["fill_source_ms"] = [at]
        rec = p.reconcile(self.data, q)["arms"]["A"]
        self.assertEqual(rec["gaps"]["ambiguous_order_boundary"], 1)
        self.assertIsNone(rec["modeled_statements"]["mid"]["gross_cash_usd"])

    def test_risk_stop_retains_priority(self):
        self.data["A"]["stop"] = "risk_limit"
        item = p.reconcile(self.data)
        self.assertEqual(item["status"], "STOP_RISK")
        self.assertIsNone(item["verified_net_delta_usd"])

    def test_public_rate_collision_remains_unresolved(self):
        first, second = snapshot(), snapshot()
        second["started_ns"] += 1000 * p.rules.NS
        for row in second["sources"].values():
            row["received_ns"] += 1000 * p.rules.NS
            row["sent_ns"] += 1000 * p.rules.NS
            row["available_ms"] += 1000
        second["sources"]["arcus_AMZN"]["projection"]["fundingRate"] = "0.000002"
        view = p.PublicTerms([first, second], T + 500_000)
        self.assertEqual(len(view.conflicts), 1)
        self.assertEqual(len(view.rates), 19)
        with self.assertRaises(ValueError):
            p.PublicTerms([first, first], T + 500_000)

    def test_optional_null_hash_only_allowed_for_non_probe(self):
        self.data.update(source="dev", projection_sha256=None)
        self.assertIsNone(p.reconcile(self.data)["verified_net_delta_usd"])
        self.data["source"] = "probe"
        with self.assertRaises(ValueError):
            p.reconcile(self.data)
        self.data.update(source="dev", projection_sha256="1" * 64)
        with self.assertRaises(ValueError):
            p.reconcile(self.data)

    def test_probe_uses_its_exact_projection_including_raw_fx_and_fees(self):
        import hashlib
        import tempfile
        from pathlib import Path
        from unittest.mock import patch

        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / "fx").mkdir()
            files = {}
            names = ["dual.ndjson", "fx/events.ndjson", "fx/manifest.json", "fee_1.json"]
            names.extend(f"{i}.{s}" for i in range(6, 16) for s in ("0.bin", "1.bin", "tr"))
            for name in names:
                files[name] = hashlib.sha256(b"").hexdigest()
                (directory / name).write_bytes(b"")
            data = trace()
            manifest = p.canonical(
                dict(
                    scope="diagnostic",
                    scorable=False,
                    live_authorized=False,
                    files=files,
                    start_ms=data["start_ms"],
                    end_ms=data["cutoff_ms"],
                )
            ).encode()
            (directory / "projection.json").write_bytes(manifest)
            data.update(
                source="probe", books=[[0, 0] for _ in p.SLOTS], projection_sha256=hashlib.sha256(manifest).hexdigest()
            )
            with self.assertRaises(ValueError):
                p.reconcile(data)
            with (
                patch.object(p.projection, "checked_fx", return_value=[quote()]),
                patch.object(p.rules, "read", return_value=snapshot()),
            ):
                self.assertEqual(p.projected_reconciliation(data, directory)["projected_mark_rows"], 0)
                for name in ("6.0.bin", "6.tr", "dual.ndjson", "fx/events.ndjson", "fx/manifest.json", "fee_1.json"):
                    (directory / name).write_bytes(b"changed")
                    with self.assertRaises(ValueError):
                        p.projected_reconciliation(data, directory)
                    (directory / name).write_bytes(b"")
                (directory / "projection.json").write_bytes(manifest + b" ")
                with self.assertRaises(ValueError):
                    p.projected_reconciliation(data, directory)

    def test_fx_projection_requires_same_unrounded_event_sequence(self):
        import tempfile
        from pathlib import Path

        if __package__:
            from . import test_pair_basis_public_fx as tests
        else:
            import test_pair_basis_public_fx as tests

        fixture = tests.Prices()
        fixture.setUp()
        fixture.put("end")
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            saved = directory / "fx"
            saved.mkdir()
            (saved / "events.ndjson").write_text("".join(p.canonical(r) + "\n" for r in fixture.events))
            (saved / "manifest.json").write_text(p.canonical(p.fx._summarize(saved)))
            at = fixture.rows[-2]["available_ms"]
            doc = {"start_ms": at, "end_ms": at + 1}
            q = fixture.rows[-2]
            record = dict(
                available_ms=at,
                observed_ms=q["observed_ms"],
                primary_usd=float(q["primary_usd"]),
                hedge_usd=float(q["hedge_usd"]),
                worst_depeg_bps=float(q["worst_depeg_bps"]),
            )
            target = directory / "dual.ndjson"
            target.write_text(p.canonical(record) + "\n")
            self.assertEqual(list(p.projection.checked_fx(directory, doc)), [q])
            record["available_ms"] -= 1
            target.write_text(p.canonical(record) + "\n")
            with self.assertRaises(ValueError):
                list(p.projection.checked_fx(directory, doc))

    def test_inventory_mark_uses_last_row_before_close_and_resets(self):
        import tempfile
        from pathlib import Path

        def row(at: int, reset: bool = False) -> bytes:
            fields = [0] * 28
            fields[:6] = [at, at, 100, 1, 102, 1]
            fields[24] = at
            fields[26] = -1 if reset else 0
            return p.projection.WIDTH.pack(*fields)

        with tempfile.TemporaryDirectory() as tmp:
            file = Path(tmp) / "6.0.bin"
            file.write_bytes(row(T - 10) + row(T, True))
            marks = p.projection._book(file, T - 100, [T, T + 100], 2)
            self.assertEqual(marks[T]["source_ms"], T - 10)
            self.assertNotIn(T + 100, marks)
            file.write_bytes(row(T - 10) + row(T - 11))
            with self.assertRaises(ValueError):
                p.projection._book(file, T - 100, [T, T + 100], 2)

    def test_invalid_input_paths_return_only_aggregate_error(self):
        from contextlib import redirect_stdout
        from io import StringIO
        from unittest.mock import patch

        stream = StringIO()
        with patch.object(p.sys, "argv", ["test", "--trace", "/does/not/exist"]), redirect_stdout(stream):
            self.assertEqual(p.main(), 2)
        self.assertNotIn("does/not", stream.getvalue())


if __name__ == "__main__":
    unittest.main()
