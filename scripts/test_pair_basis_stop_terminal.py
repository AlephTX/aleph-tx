"""Synthetic failed prefixes and volatile test collectors. No account or live requests."""

from __future__ import annotations

import copy
import hashlib
import importlib.util
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pair_basis_stop_terminal as terminal
from pair_basis_capture_chain import encode
from test_pair_basis_e4_fence import _cut, timed_bundle
from test_pair_basis_e4_journal import sample
from test_pair_basis_e4_residual import _fixture


def _write(path, blob):
    path.write_bytes(blob)
    path.chmod(0o600)
    return hashlib.sha256(blob).hexdigest()


class Synthetic:
    """One unverified shutdown intent, one signed source per role, two fills."""

    def __init__(self, path, seed, **opts):
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
            Ed25519PrivateKey,
        )

        self.archive, self.journals = path / "archive", path / "journals"
        for directory in (self.archive, self.journals):
            directory.mkdir(mode=0o700)
        self.portfolio, self.authority = path / "portfolio.toml", path / "authority"
        self.passive = self.archive / "rate_limit.passive.json"
        self.keys = {r: Ed25519PrivateKey.generate() for r in ("authority", *terminal.ROLES)}
        public = {r: k.public_key().public_bytes_raw().hex() for r, k in self.keys.items()}
        _write(self.authority, (public.pop("authority") + "\n").encode())
        slot = 37 if opts.get("residual") else 15
        self.record = _cut(seed, slot, **opts)
        self.record["timing"] = copy.deepcopy(seed["timing"])
        meter = self.record["meter"]
        diag = meter["diagnostics"]
        diag["sources"][0]["process_unstable"] = False
        for error in ("producer_changed_or_exited", "checkpoint_failed"):
            meter["window"]["errors"] -= diag["errors"].pop(error)
        # The failed AE44 comes after the final journal writes in the runner.
        start = self.record["timing"]["before_ns"]
        self.failed_at(start + 36_000_000_000)
        cut = terminal._cut(self.record)
        parent, end, self.before = cut.parent, cut.end, cut.report
        self.at = parent.attempt_ns
        wall = 1_800_000_000_000_000_000
        config, slots = _fixture()
        docs = ['portfolio_id="synthetic"', "[base.primary]", 'venue="arcus"', "[base.hedge]", 'venue="trade_xyz"']
        for pair in config["pairs"]:
            docs.extend(["[[pairs]]", *(f"{k}={json.dumps(v)}" for k, v in pair.items())])
        portfolio_hash = _write(self.portfolio, ("\n".join(docs) + "\n").encode())
        name, self.session = slots[slot]
        _, base = sample()[1][slot]
        if opts.get("residual"):
            self.session = [base[0], base[1], dict(slots[15][1][-1], session_epoch=slot + 1)]
        self.journal = self.journals / (name + ".journal.jsonl")
        for row, ns in zip(
            self.session,
            (wall - 1_000_000, (wall + self.at - start) // terminal.MS * terminal.MS, wall + 35_000_000_000),
            strict=True,
        ):
            row["journal_ns"] = ns
        pending = self.session[1]
        if opts.get("residual"):
            ns = pending["journal_ns"]
            primary, ack, hedge, match = [dict(base[i], journal_ns=ns) for i in (1, 2, 7, 8)]
            primary["qty"], ack["filled_qty"] = "0.036", "0.018"
            hedge["qty"] = match["filled_qty"] = "0.018"
            pending["client_id"] = pending["client_id"][:-1] + "5"
            self.session[1:1] = [primary, ack, hedge, match]
        self.ctx: dict = dict(
            schema=terminal.SCHEMA,
            collectors=public,
            receivers={},
            portfolio_sha256=portfolio_hash,
            journal_sha256="",
            clock_evidence="3" * 64,
            coverage_evidence="4" * 64,
            sequence_evidence="5" * 64,
            sequence_domain="account_inclusive_terminal",
            invocation_digest=self.record["timing"]["invocation_digest"],
            position_evidence="6" * 64,
            initial_positions=dict(
                slot=slot,
                market_id=slot,
                scope="a" * 64,
                hedge_scope="b" * 64,
                observed_ns=start + 1000,
                primary_qty="0.036" if opts.get("residual") else "0.018",
                hedge_qty="-0.036" if opts.get("residual") else "-0.018",
            ),
            stop_wall_ns=wall,
        )
        self.dispatch = dict(
            slot=slot,
            parent_seq=parent.seq,
            attempt_ns=self.at,
            client_id=pending["client_id"],
            market_id=slot,
            hedge_scope="b" * 64,
            side="sell",
            price="102.14",
            qty="0.018",
            tif="ioc",
            reduce_only=True,
        )
        created = (wall + self.at - start) // 1000
        common = dict(
            clientId=pending["client_id"], orderId="synthetic_order", marketId=slot, side="SELL", originalSize="0.018"
        )
        self.order: dict = dict(
            common,
            createdAt=created,
            updatedAt=created + 2,
            status="FILLED",
            price="102.14",
            remainingSize="0",
            sequenceNumber=12,
            timeInForce="IOC",
            reduceOnly=True,
        )
        first = dict(
            common,
            tradeId="synthetic_1",
            size="0.010",
            remainingSize="0.008",
            createdAt=created + 1,
            price="103",
            role="TAKER",
            sequenceNumber=11,
        )
        second = dict(
            first, tradeId="synthetic_2", size="0.008", remainingSize="0", createdAt=created + 2, sequenceNumber=12
        )
        self.fills = [first, second]
        self.streams = {}
        for role, rows in (("dispatch", [self.dispatch]), ("orders", [self.order]), ("fills", self.fills)):
            events = [
                dict(seq=i + 9, scope="a" * 64, observed_ns=self.at + (0 if role == "dispatch" else 5000 + i), raw=row)
                for i, row in enumerate(rows)
            ]
            self.streams[role] = dict(
                begin_ns=start - 1, through_ns=end, first_seq=9, count=len(rows), drops=0, disconnects=0, events=events
            )

    def failed_at(self, at):
        last = self.record["orders"]["frames"][-1]
        last.update(frame_hex=terminal.fence.orders.MARK.pack(b"AE44", at, 3).hex(), received_ns=at + 1)

    def opened(self):
        stream = self.streams["orders"]
        last = stream["events"][0]
        raw = dict(
            self.order,
            status="OPEN",
            remainingSize=self.order["originalSize"],
            updatedAt=self.order["createdAt"],
            sequenceNumber=10,
        )
        stream["events"].insert(0, dict(last, raw=raw))
        last["seq"] += 1
        stream["count"] += 1
        return raw

    def acknowledgement(self) -> dict:
        wal = self.session[1]
        row = dict(
            event="intent_accepted202",
            client_id=wal["client_id"],
            order_id=self.order["orderId"],
            journal_ns=wal["journal_ns"],
            status="uncertain",
        )
        self.session.insert(2, row)
        return row

    def save(self):
        self.ctx["journal_sha256"] = _write(self.journal, b"".join(encode(row) for row in self.session))
        for part, component in self.record.items():
            self.ctx["receivers"][part] = _write(self.archive / f"rate_limit.{part}.json", encode(component))
        self.ctx["streams_sha256"] = terminal.digest(self.streams)
        signatures = dict(authority=self.keys["authority"].sign(encode(self.ctx)).hex())
        for role, stream in self.streams.items():
            message = terminal.attestation(self.ctx, role, stream)
            signatures[role] = self.keys[role].sign(encode(message)).hex()
        _write(self.passive, encode(dict(context=self.ctx, streams=self.streams, signatures=signatures)))

    def check(self):
        return terminal.review(self.archive, self.portfolio, self.journals, self.authority)


@unittest.skipUnless(importlib.util.find_spec("cryptography"), "optional external signature library")
class TerminalTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        records = timed_bundle()["records"]
        cls.seed, cls.partial = records["normal"], records["partial_fill"]

    def evidence(self, **opts):
        # A random temp suffix can itself match the archive exclusion pattern.
        for _ in range(4):
            tmp = tempfile.TemporaryDirectory()
            self.addCleanup(tmp.cleanup)
            root = Path(tmp.name).resolve()
            if not re.search(r"(?i)w4[1-3]|sealed|holdout", str(root)):
                return Synthetic(root, self.partial if opts.get("residual") else self.seed, **opts)
        self.fail("unsuitable synthetic directory")

    def reject(self, s):
        s.save()
        with self.assertRaises(terminal.residual.ERRORS):
            s.check()

    def test_each_bound_429_stage_joins_only_the_original_ioc(self):
        for opts in ({}, dict(receipt=True), dict(recovery=True)):
            s = self.evidence(**opts)
            self.assertNotIn("private_terminal", s.before)
            s.save()
            result = s.check()
            self.assertEqual(
                result,
                dict(
                    terminal.RESULT, private_terminal="full", trigger=s.before["trigger"], other_arcus_slots_blocked=22
                ),
            )
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")
            self.assertFalse(
                any(result[k] for k in ("flat_verified", "provenance_verified", "e4_credit", "live_authorized"))
            )

    def test_second_reduction_must_conserve_both_legs_and_preserve_lineage(self):
        s = self.evidence(residual=True)
        s.save()
        self.assertEqual(s.check()["private_terminal"], "full")
        self.assertEqual(s.check()["other_arcus_slots_blocked"], 0)
        for idx, field, value in (
            (1, "qty", "0.045"),
            (2, "order_id", "synthetic_order"),
            (3, "side", "sell"),
        ):
            s = self.evidence(residual=True)
            s.session[idx][field] = value
            self.reject(s)
        s = self.evidence(residual=True)
        s.session[3]["qty"] = s.session[4]["filled_qty"] = "0.017"
        self.reject(s)
        s = self.evidence(residual=True)
        s.session[1]["qty"] = "0.045"
        s.session[2]["filled_qty"] = s.session[3]["qty"] = s.session[4]["filled_qty"] = "0.027"
        self.reject(s)

    @staticmethod
    def late(s):
        return terminal.review(s.archive, s.portfolio, s.journals, s.authority, after_failure=True)

    @staticmethod
    def post_journal(s, **kwargs):
        return terminal.review(s.archive, s.portfolio, s.journals, s.authority, after_journal=True, **kwargs)

    def test_post_journal_terminal_is_independent_of_failed_mark(self):
        for opts in ({}, dict(receipt=True), dict(recovery=True)):
            s = self.evidence(**opts)
            start = s.record["timing"]["before_ns"]
            s.streams["fills"]["events"][-1]["observed_ns"] = start + 35_500_000_000
            self.reject(s)
            with self.assertRaises(terminal.residual.ERRORS):
                self.late(s)
            result = self.post_journal(s)
            self.assertEqual(
                result,
                dict(
                    terminal.RESULT,
                    post_journal_private_terminal="full",
                    trigger=s.before["trigger"],
                    other_arcus_slots_blocked=22,
                    available_at_journal=False,
                    retry_authorized=False,
                    fence_released=False,
                    hedge_authorized=False,
                ),
            )
            with self.assertRaises(terminal.residual.ERRORS):
                self.post_journal(s, after_failure=True)

    def test_post_journal_private_cancellation_requires_explicit_remaining_quantity(self):
        for outcome, parts, left, offset in (
            ("zero", 0, "0.018", 35_001_000_000),
            ("partial", 1, "0.008", 35_999_999_999),
        ):
            s = self.evidence()
            s.order.update(status="CANCELED", remainingSize=left)
            stream = s.streams["fills"]
            del stream["events"][parts:]
            stream["count"] = parts
            s.streams["orders"]["events"][0]["observed_ns"] = s.record["timing"]["before_ns"] + offset
            s.save()
            self.assertEqual(self.post_journal(s)["post_journal_private_terminal"], outcome)
            s.order.update(remainingSize="0.009")
            s.save()
            with self.assertRaises(terminal.residual.ERRORS):
                self.post_journal(s)

    def test_post_journal_clock_gap_requires_unambiguous_private_arrival(self):
        for offset in (34_999_999_999, 35_000_000_000, 35_000_999_999, 36_000_000_000, 36_000_000_001):
            s = self.evidence()
            s.streams["fills"]["events"][-1]["observed_ns"] = s.record["timing"]["before_ns"] + offset
            s.save()
            with self.assertRaises(terminal.residual.ERRORS):
                self.post_journal(s)

    def test_post_journal_terminal_rechecks_later_private_conflicts(self):
        for case in ("filled", "quantity", "identity", "drops", "prefix", "dispatch", "signature", "coverage"):
            with self.subTest(case=case):
                s = self.evidence()
                start = s.record["timing"]["before_ns"]
                stream = s.streams["fills"]
                first, last = stream["events"]
                first["observed_ns"] = start + 35_500_000_000
                last["observed_ns"] = start + 37_000_000_000
                if case == "quantity":
                    last["raw"]["size"] = "0.009"
                elif case == "identity":
                    last["raw"]["orderId"] = "changed"
                elif case == "drops":
                    stream["drops"] = 1
                elif case == "prefix":
                    s.streams["orders"]["events"][0]["observed_ns"] = start + 35_000_500_000
                elif case == "dispatch":
                    s.streams["dispatch"]["events"][0]["observed_ns"] = first["observed_ns"]
                elif case == "coverage":
                    stream["through_ns"] -= 1
                s.save()
                if case == "filled":
                    self.assertEqual(self.post_journal(s)["post_journal_private_terminal"], "full")
                    continue
                if case == "signature":
                    raw = json.loads(s.passive.read_bytes())
                    raw["streams"]["fills"]["events"][0]["observed_ns"] += 1
                    _write(s.passive, encode(raw))
                with self.assertRaises(terminal.residual.ERRORS):
                    self.post_journal(s)

    def test_late_private_evidence_never_releases_a_failed_stop(self):
        for opts in ({}, dict(receipt=True), dict(recovery=True)):
            s = self.evidence(**opts)
            s.streams["fills"]["events"][-1]["observed_ns"] = s.record["timing"]["before_ns"] + 37_000_000_000
            self.reject(s)
            result = self.late(s)
            self.assertEqual(result["late_private_terminal"], "full")
            self.assertNotIn("private_terminal", result)
            for key in (
                "available_at_failure",
                "retry_authorized",
                "fence_released",
                "hedge_authorized",
                "flat_verified",
                "provenance_verified",
                "e4_credit",
                "live_authorized",
            ):
                self.assertIs(result[key], False)

    def test_late_private_evidence_preserves_zero_and_partial(self):
        for outcome, parts, left in (("zero", 0, "0.018"), ("partial", 1, "0.008")):
            s = self.evidence()
            s.order.update(status="CANCELED", remainingSize=left)
            stream = s.streams["fills"]
            del stream["events"][parts:]
            stream["count"] = parts
            s.streams["orders"]["events"][0]["observed_ns"] = s.record["timing"]["before_ns"] + 37_000_000_000
            self.reject(s)
            self.assertEqual(self.late(s)["late_private_terminal"], outcome)

    def test_late_private_evidence_requires_real_gap_and_consistent_coverage(self):
        for case in ("early", "boundary", "outside", "drops", "size", "dispatch"):
            with self.subTest(case=case):
                s = self.evidence()
                stream = s.streams["fills"]
                last = stream["events"][-1]
                start = s.record["timing"]["before_ns"]
                if case != "early":
                    last["observed_ns"] = start + (36 if case == "boundary" else 37) * 1_000_000_000
                if case == "outside":
                    last["observed_ns"] = stream["through_ns"] + 1
                if case == "drops":
                    stream["drops"] = 1
                if case == "size":
                    stream["events"].pop(0)
                    stream["count"] = 1
                    stream["first_seq"] += 1
                if case == "dispatch":
                    s.streams["dispatch"]["events"][0]["observed_ns"] = last["observed_ns"]
                s.save()
                with self.assertRaises(terminal.residual.ERRORS):
                    self.late(s)

    def test_signed_explicit_cancel_separates_zero_and_partial(self):
        for outcome, parts, left in (("zero", 0, "0.018"), ("partial", 1, "0.008")):
            s = self.evidence()
            s.order.update(status="CANCELED", remainingSize=left)
            stream = s.streams["fills"]
            del stream["events"][parts:]
            stream["count"] = parts
            s.save()
            self.assertEqual(s.check()["private_terminal"], outcome)
            s.order["cancelReason"] = "MODIFY_CANCELED"
            self.reject(s)

    def test_implicit_ioc_remainder_is_terminal_only_with_a_matching_partial_fill(self):
        s = self.evidence()
        s.order.update(status="CANCELED", state="PARTIALLY_FILLED", remainingSize="0.008")
        s.streams["fills"]["events"].pop()
        s.streams["fills"]["count"] = 1
        s.save()
        self.assertEqual(s.check()["private_terminal"], "partial")
        s.order["positionEffect"] = "CLOSE_LONG"
        s.save()
        self.assertEqual(s.check()["private_terminal"], "partial")
        for change in (
            dict(status="OPEN"),
            dict(positionEffect="OPEN_SHORT"),
            dict(cancelReason="MARKET_HALTED"),
            dict(remainingSize="0.018"),
            dict(state="FILLED"),
            dict(timeInForce="GTT"),
        ):
            previous = s.order.copy()
            s.order.update(change)
            self.reject(s)
            s.order.clear()
            s.order.update(previous)
        s.order["remainingSize"] = "0.018"
        s.order.pop("positionEffect")
        s.streams["fills"].update(count=0, events=[])
        self.reject(s)

    def test_missing_independent_stream_or_early_termination_fails_closed(self):
        for role in terminal.ROLES:
            for bad in ("drops", "disconnects", "through_ns", "begin_ns", "count", "first_seq"):
                with self.subTest(role=role, field=bad):
                    s = self.evidence()
                    stream = s.streams[role]
                    stream[bad] += -1 if bad == "through_ns" else 2
                    self.reject(s)
        for role in ("orders", "fills"):
            s = self.evidence()
            s.streams[role].update(events=[], count=0)
            self.reject(s)

    def test_failed_receiver_without_runner_continuity_is_only_a_fence_diagnostic(self):
        s = self.evidence()
        s.record["meter"] = _cut(self.seed, 15)["meter"]
        self.assertTrue(terminal.fence.diagnose({k: s.record[k] for k in terminal.fence.PARTS})["runner_unstable"])
        self.reject(s)

    def test_independent_clocks_and_write_ahead_session_cannot_be_rebound(self):
        for change in (
            lambda s: s.record["timing"].update(delivered=False),
            lambda s: s.record["timing"].update(runner_epoch_digest="c" * 64),
            lambda s: s.record["timing"].update(before_ns=s.at + 1),
            lambda s: s.ctx.update(stop_wall_ns=s.ctx["stop_wall_ns"] + 1_000_000),
            lambda s: s.session[-1].update(unresolved_count=0),
            lambda s: s.session[1].update(journal_ns=s.session[-1]["journal_ns"] - 1),
            lambda s: s.session[1].update(qty="1.00"),
            lambda s: s.session[0].update(session_epoch=18),
            lambda s: s.streams["orders"]["events"][0].update(observed_ns=s.at + 1),
            lambda s: s.streams["fills"]["events"][0].update(observed_ns=s.at - 1),
            lambda s: s.streams["fills"]["events"][0].update(scope="f" * 64),
            lambda s: s.session.insert(
                2,
                dict(
                    event="intent_accepted202",
                    client_id=s.dispatch["client_id"],
                    journal_ns=s.session[1]["journal_ns"],
                    order_id="other",
                ),
            ),
        ):
            s = self.evidence()
            change(s)
            self.reject(s)

    def test_signed_wrong_order_or_fill_is_still_a_conflict(self):
        for role, changes in (
            (
                "dispatch",
                dict(
                    slot=16,
                    parent_seq=1,
                    attempt_ns=1,
                    market_id=16,
                    side="buy",
                    tif="post_only",
                    reduce_only=False,
                    qty="0.019",
                    hedge_scope="f" * 64,
                    client_id="wrong",
                ),
            ),
            (
                "orders",
                dict(
                    orderId="other",
                    clientId="wrong",
                    marketId=16,
                    price="102.15",
                    side="BUY",
                    originalSize="0.02",
                    remainingSize="0.01",
                    timeInForce="ALO",
                    reduceOnly=False,
                    status="OPEN",
                    state="PARTIALLY_FILLED",
                    cancelReason="MODIFY_CANCELED",
                    createdAt=1,
                    isSnapshot=True,
                    filledSize="0.1",
                ),
            ),
            (
                "fills",
                dict(
                    orderId="other",
                    clientId="wrong",
                    marketId=16,
                    side="BUY",
                    price="100",
                    originalSize="0.02",
                    size="0.00800000000000000000000000000001",
                    remainingSize="0.001",
                    role="MAKER",
                    createdAt=1,
                    tradeId="synthetic_1",
                    sequenceNumber=9,
                    liquidation={},
                    positionEffect="OPEN_SHORT",
                ),
            ),
        ):
            for key, value in changes.items():
                with self.subTest(role=role, field=key):
                    s = self.evidence(receipt=True)
                    s.streams[role]["events"][-1]["raw"][key] = value
                    self.reject(s)

    def test_role_alias_signature_substitution_and_file_changes(self):
        s = self.evidence()
        s.ctx["collectors"]["orders"] = s.ctx["collectors"]["dispatch"]
        self.reject(s)
        for change in ("signature", "journal", "prefix", "authority", "mixed_receipts"):
            s = self.evidence()
            s.save()
            if change in ("signature", "mixed_receipts"):
                obj = json.loads(s.passive.read_text())
                if change == "signature":
                    obj["signatures"]["fills"] = obj["signatures"]["dispatch"]
                else:
                    obj["streams"]["fills"]["events"][0]["raw"]["price"] = "104"
                    msg = terminal.attestation(s.ctx, "fills", obj["streams"]["fills"])
                    obj["signatures"]["fills"] = s.keys["fills"].sign(encode(msg)).hex()
                _write(s.passive, encode(obj))
            elif change == "journal":
                s.journal.write_bytes(s.journal.read_bytes() + b"\n")
            elif change == "prefix":
                p = s.archive / "rate_limit.meter.json"
                p.write_bytes(p.read_bytes() + b"\n")
            elif change == "authority":
                _write(s.authority, (s.ctx["collectors"]["orders"] + "\n").encode())

            with self.assertRaises(terminal.residual.ERRORS):
                s.check()

    def test_journal_changed_during_join_blocks_result(self):
        s = self.evidence()
        s.save()
        real_terminal = terminal._terminal

        def tamper(*args):
            result = real_terminal(*args)
            s.journal.write_bytes(s.journal.read_bytes() + b"\n")
            return result

        with patch.object(terminal, "_terminal", side_effect=tamper), self.assertRaises(terminal.residual.ERRORS):
            s.check()

    def test_an_extra_shutdown_order_cannot_borrow_the_original_attempt(self):
        s = self.evidence()
        first = s.session[1]
        cid = first["client_id"][:-1] + "2"
        s.session[2:2] = [
            dict(
                event="intent_terminal",
                client_id=first["client_id"],
                journal_ns=first["journal_ns"],
                status="filled",
                filled_qty=first["qty"],
                order_id="unrelated",
            ),
            dict(first, client_id=cid),
        ]
        s.dispatch["client_id"] = cid
        for row in (s.order, *s.fills):
            row["clientId"] = cid
        self.reject(s)

    def test_domain_and_watermarks_must_agree_even_when_resigned(self):
        s = self.evidence()
        s.opened()
        s.save()
        self.assertEqual(s.check()["private_terminal"], "full")
        # Independent trades may share a microsecond if sequence, trade ID
        # and exact cumulative balance still disambiguate them.
        s.fills[0]["createdAt"] = s.fills[1]["createdAt"]
        s.save()
        self.assertEqual(s.check()["private_terminal"], "full")
        for change in (
            lambda s: s.ctx.pop("sequence_evidence"),
            lambda s: s.ctx.update(sequence_domain="unknown"),
            lambda s: s.ctx.update(clock_evidence=s.ctx["collectors"]["orders"]),
            lambda s: s.order.update(sequenceNumber=1),
            lambda s: s.order.update(sequenceNumber=11),
            lambda s: s.opened().update(sequenceNumber=11),
            lambda s: s.opened().update(sequenceNumber=12),
            lambda s: s.opened().update(updatedAt=s.order["updatedAt"]),
            lambda s: s.fills[1].update(sequenceNumber=11),
            lambda s: s.fills[1].update(createdAt=s.fills[0]["createdAt"]),
            lambda s: s.fills[1].update(remainingSize=s.fills[0]["remainingSize"]),
            lambda s: s.fills[1].update(tradeId=s.fills[0]["tradeId"]),
            lambda s: s.fills[1].update(s.fills[0]),
        ):
            s = self.evidence()
            change(s)
            self.reject(s)

    def test_initial_pair_and_invocation_do_not_follow_a_rescaled_order(self):
        for field, value in (
            ("slot", 0),
            ("market_id", 0),
            ("observed_ns", 1),
            ("primary_qty", "-0.018"),
            ("hedge_qty", "0.018"),
            ("scope", "b" * 64),
            ("hedge_scope", "a" * 64),
        ):
            s = self.evidence()
            s.ctx["initial_positions"][field] = value
            self.reject(s)
        s = self.evidence()
        s.ctx["initial_positions"]["observed_ns"] = s.at
        self.reject(s)
        s = self.evidence()
        s.session[1]["qty"] = s.dispatch["qty"] = s.order["originalSize"] = "18"
        for i, fill in enumerate(s.fills):
            fill.update(originalSize="18", size=("10", "8")[i], remainingSize=("8", "0")[i])
        self.reject(s)
        s = self.evidence()
        s.record["timing"]["invocation_digest"] = "1" * 64
        self.reject(s)
        s = self.evidence()
        s.ctx["journals_sha256"] = "0" * 64
        self.reject(s)

    def test_unverified_marker_must_fit_all_receipts_and_measured_cut(self):
        for mutate in (
            lambda s: s.session[-1].update(journal_ns=s.session[1]["journal_ns"]),
            lambda s: s.session[-1].update(journal_ns=s.ctx["stop_wall_ns"] + 10**17),
            lambda s: s.session[-1].update(journal_ns=s.ctx["stop_wall_ns"] + terminal.timing.VERIFY_NS),
            lambda s: s.session[-1].update(journal_ns=s.session[-1]["journal_ns"] + 1),
            lambda s: s.session[-1].update(reason="ok"),
            lambda s: s.session[-1].update(reason="uncertain_shutdown_dispatch; unresolved_journal_intents:2"),
            lambda s: s.session[1].update(journal_ns=s.session[1]["journal_ns"] + 1),
            lambda s: s.failed_at(s.at + 10_000_000),
            lambda s: s.streams["fills"]["events"][-1].update(observed_ns=s.at + 34_000_000_000),
            lambda s: s.streams["dispatch"].update(through_ns=s.ctx["stop_wall_ns"]),
        ):
            s = self.evidence(recovery=True)
            mutate(s)
            self.reject(s)

    def test_bound_ack_is_single_uncertain_non_http_result(self):
        s = self.evidence(receipt=True)
        s.acknowledgement()
        s.save()
        self.assertEqual(s.check()["private_terminal"], "full")
        for kw in (
            dict(status="REJECTED", http_status=429),
            dict(http_status=202),
            dict(status="resting"),
            dict(status=None),
            dict(order_id=None),
            dict(order_id="different"),
            dict(journal_ns=1),
        ):
            s = self.evidence(receipt=True)
            s.acknowledgement().update(kw)
            self.reject(s)
        for receipt in (False, True):
            s = self.evidence(receipt=receipt)
            s.acknowledgement()
            if receipt:
                s.acknowledgement()
            self.reject(s)

    def test_rejected_modify_cancel_or_ambiguous_operation_never_means_zero(self):
        for opened in (False, True):
            for reason in (
                None,
                "MODIFY_SIZE_ALREADY_FILLED",
                "ORDER_NOT_FOUND_FOR_CANCEL",
                "UNKNOWN",
                "MARKET_HALTED",
            ):
                s = self.evidence()
                if opened:
                    s.opened()
                s.order.update(status="REJECTED", remainingSize=s.order["originalSize"], rejectionReason=reason)
                s.streams["fills"].update(events=[], count=0)
                self.reject(s)

    def test_control_characters_and_zero_placeholders_cannot_bind_ids(self):
        for field in ("tradeId", "orderId"):
            for value in ("0", "0x0000", "id\x00x", "x\ty", "x\u007fy", "x\u200by"):
                s = self.evidence()
                if field == "tradeId":
                    s.fills[0][field] = value
                else:
                    for row in (s.order, *s.fills):
                        row[field] = value
                self.reject(s)

    def test_exact_rust_decimal_range_and_scale(self):
        self.assertEqual(terminal._quantity(str(2**96 - 1)), 2**96 - 1)
        self.assertGreater(terminal._quantity("0." + "0" * 27 + "1"), 0)
        for token in (str(2**96), "9" * 40, "0." + "0" * 28 + "1", "1." + "0" * 29):
            s = self.evidence()
            for row in (s.dispatch, s.session[1], s.order, *s.fills):
                row["price"] = token
            self.reject(s)
        s = self.evidence()
        qty = "0.018" + "0" * 25 + "1"
        rem = "0.008" + "0" * 25 + "1"
        s.session[1]["qty"] = s.dispatch["qty"] = qty
        for row in (s.order, *s.fills):
            row["originalSize"] = qty
        s.fills[0]["remainingSize"] = s.fills[1]["size"] = rem
        self.reject(s)

    def test_all_38_slots_and_issued_venue_groups_are_checked(self):
        for old, new in (
            ('primary_market="P37"', 'ignored_market="P37"'),
            ('hedge_market="xyz:H37"', 'hedge_market=""'),
            ('primary_market="P37"', 'primary_market="p36"'),
            ('hedge_market="xyz:H37"', 'hedge_market="XYZ:H12"'),
            ('pair_id="anon_37"', 'pair_id="../anon"'),
            ('pair_id="anon_37"', 'pair_id="anon_0"'),
            ('pair_id="anon_37"', 'pair_id="anon_37"\nhedge_venue="arcus"'),
            ('primary_venue="entropy"', 'primary_venue="unknown"'),
            ("swap", ""),
        ):
            s = self.evidence()
            data = s.portfolio.read_text()
            if old == "swap":
                parts = data.split("[[pairs]]")
                parts[1], parts[-1] = parts[-1], parts[1]
                data = "[[pairs]]".join(parts)
            else:
                self.assertIn(old, data)
                data = data.replace(old, new, 1)
            s.ctx["portfolio_sha256"] = _write(s.portfolio, data.encode())
            self.reject(s)

    def test_forbidden_and_relative_inputs_are_rejected_before_any_file_open(self):
        s = self.evidence()
        paths = [s.archive, s.portfolio, s.journals, s.authority]
        for idx in range(len(paths)):
            for path in (
                Path("relative"),
                s.archive / ".." / "alias",
                s.archive / "W42",
                s.archive / "SEALED",
                s.archive / "holdout",
            ):
                args = paths.copy()
                args[idx] = path
                with (
                    patch.object(terminal.sources, "_private", side_effect=AssertionError),
                    self.assertRaises(ValueError),
                ):
                    terminal.review(*args)
        link = s.archive.parent / "symbolic"
        link.symlink_to(s.journals, target_is_directory=True)
        with patch.object(terminal.sources, "_private", side_effect=AssertionError), self.assertRaises(ValueError):
            terminal.review(s.archive, s.portfolio, link, s.authority)

    def test_command_never_prints_private_identifiers_or_grants_credit(self):
        s = self.evidence()
        args = [
            sys.executable,
            "-B",
            terminal.__file__,
            "--archive",
            str(s.archive),
            "--portfolio",
            str(s.portfolio),
            "--journal-dir",
            str(s.journals),
            "--authority",
            str(s.authority),
        ]
        for finding, code in (("missing", 2), ("full", 1), ("unavailable", 2)):
            if finding == "full":
                s.save()
            elif finding == "unavailable":
                s.passive.write_text('{"bad":"synthetic_private"}')
            run = subprocess.run(args, capture_output=True, text=True, timeout=10)
            self.assertEqual(run.returncode, code, run.stderr)
            self.assertFalse(run.stderr)
            data = json.loads(run.stdout)
            self.assertEqual(data["private_terminal"], finding)
            self.assertFalse(data["live_authorized"])
            for token in ("0.018", "anon_", "synthetic", "pb-", str(s.archive)):
                self.assertNotIn(token, run.stdout)
        s.streams["fills"]["events"][-1]["observed_ns"] = s.record["timing"]["before_ns"] + 35_500_000_000
        s.save()
        run = subprocess.run([*args, "--after-journal"], capture_output=True, text=True, timeout=10)
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertEqual(json.loads(run.stdout), self.post_journal(s))
        self.assertFalse(run.stderr)


if __name__ == "__main__":
    unittest.main()
