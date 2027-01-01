"""Synthetic event chains only. No network, account, key or runner."""

import json
import unittest
from typing import Any

from lighter_stop_review import (
    _legacy_units,
    review_order_fills,
    review_stop_failure,
    review_stop_filtered_error,
    review_stop_nonce,
    review_stop_position_call,
    review_stop_trace,
)


def session() -> list[dict[str, Any]]:
    first = "l-0012-000000000001"
    last = "l-0012-000000000004"
    order = dict(event="intent_pending_create", venue="lighter", market_id=11, qty="2", price="10")
    return [
        dict(event="session_start", track="sequential_basis", session_epoch=18, journal_ns=1),
        dict(order, client_id=first, kind="sequential_ioc", side="BUY", journal_ns=2),
        dict(
            event="intent_accepted202",
            client_id=first,
            order_id="1b" * 40,
            status="signed_pre_send:coi=4;qty=2.0;price=10",
            journal_ns=3,
        ),
        dict(order, client_id=last, kind="reduce_only_ioc", side="SELL", journal_ns=6),
        dict(event="intent_terminal", client_id=last, status="pre_submit_failed", filled_qty="0", journal_ns=7),
        dict(
            event="shutdown_unverified",
            session_epoch=18,
            journal_ns=8,
            reason="Submission outcome is uncertain; reconcile before releasing exposure: "
            "socket disconnected before ACK: stream read error: synthetic reset (clean_flat=false)",
        ),
    ]


def legacy_tail() -> list[dict[str, Any]]:
    rows = session()
    cid = "0x" + "a" * 16 + "0000000000000002"
    post = dict(arc_pos="0", rh_pos="2.00", open_orders_arcus=1, open_orders_rh=0)
    for record, stamp in zip(rows[-3:], (800_000_006, 800_000_007, 1_200_000_007), strict=True):
        record["journal_ns"] = stamp
    for record in rows[-3:-1]:
        record["client_id"] = "l-0012-000000000003"
    rows[-2]["positions"] = dict(post)
    rows[-1].update(positions=dict(post), unresolved_count=2)
    rows[3:3] = [
        dict(
            event="intent_pending_create",
            client_id=cid,
            kind="reduce_only_ioc",
            venue="entropy",
            market_id=33,
            side="BUY",
            qty="3",
            price="14",
            journal_ns=800_000_003,
        ),
        dict(
            event="intent_accepted202",
            client_id=cid,
            order_id="synthetic",
            http_status=202,
            status="accepted",
            journal_ns=800_000_004,
        ),
        dict(
            event="intent_terminal",
            client_id=cid,
            order_id="synthetic",
            status="filled",
            filled_qty="3.00",
            avg_price="13",
            positions=dict(post, arc_pos="-3"),
            journal_ns=800_000_005,
        ),
    ]
    return rows


def owned_tail() -> list[dict[str, Any]]:
    rows = legacy_tail()
    for row in rows[1:-1]:
        cid = row["client_id"]
        row["client_id"] = cid[:-12] + f"{int(cid[-12:], 16) + 2:012x}"
    prior = []
    for seq, side, kind, qty, fill, status in (
        (1, "BUY", "sequential_ioc", "3", "3", "filled"),
        (2, "SELL", "reduce_only_ioc", "2", "1", "canceled-ioc"),
    ):
        client = f"l-0012-{seq:012x}"
        digest = f"{seq:02x}" * 40
        coi = seq + 1
        signed = dict(rows[2], client_id=client, order_id=digest, journal_ns=2)
        prior.extend(
            [
                dict(rows[1], client_id=client, side=side, kind=kind, qty=qty),
                dict(signed, status=f"signed_pre_send:coi={coi};qty={qty};price=10"),
                dict(signed, http_status=200, status=f"submitted:coi={coi}"),
                dict(signed, event="intent_terminal", status=status, filled_qty=fill, avg_price="10"),
            ]
        )
    rows[1:1] = prior
    return rows


def nonce_case() -> dict[str, Any]:
    rows = owned_tail()
    rows[0].update(
        venue="entropy_x_lighter",
        symbol="primary/hedge",
        context=dict(
            network="mainnet", dry_run=False, live_enabled=True, lighter_rh_market_id=11, arcus_symbol="primary"
        ),
    )
    start = 1_800_000_000_000_000_000
    for row in rows:
        row["journal_ns"] += start
    info = dict(
        AccountIndex=30,
        ApiKeyIndex=7,
        MarketIndex=11,
        ClientOrderIndex=3,
        Nonce=31,
        IsAsk=1,
        BaseAmount=2000,
        Price=1000,
        Type=0,
        TimeInForce=0,
        ReduceOnly=1,
        TriggerPrice=0,
        OrderExpiry=0,
    )
    query = dict(account_index=30, api_key_index=7, hash="02" * 40, info=json.dumps(info), type=14, status=3)
    a = rows[-1]["journal_ns"]
    return dict(
        records=rows,
        account=30,
        market=11,
        expected_key_slot=7,
        size_decimals=3,
        price_decimals=2,
        tx=dict(code=200, tx=query),
        before=dict(
            started_ns=a + 1, ended_ns=a + 2, account_index=30, api_key_index=7, reply=dict(code=200, nonce=32)
        ),
        position=dict(started_ns=a + 3, ended_ns=a + 4, account_index=30, market_id=11, net="2.000"),
        after=dict(started_ns=a + 5, ended_ns=a + 6, account_index=30, api_key_index=7, reply=dict(code=200, nonce=32)),
    )


class NonceTests(unittest.TestCase):
    def check(self, case, valid=False):
        result = review_stop_nonce(**case)
        self.assertEqual(result["status"], "diagnostic_only" if valid else "unverified")
        self.assertIs(result["control_matched"], valid)
        self.assertIs(result["nonce_stable"], valid)
        self.assertTrue(all(type(value) is bool for k, value in result.items() if k != "status"))
        self.assertFalse(
            any(
                result[k]
                for k in ("disputed_nonce_verified", "venue_delivery_verified", "terminal_verified", "live_authorized")
            )
        )
        if not valid:
            self.assertFalse(any(value for k, value in result.items() if k != "status"))
        return result

    def test_nonce_reads_only_bound_the_control_and_never_resolve_the_dispute(self):
        for nonce in (32, 33, 77):
            for net in ("-2", "2.00", "0", "4.00"):
                d = nonce_case()
                d["position"]["net"] = net
                for key in ("before", "after"):
                    d[key]["reply"]["nonce"] = nonce
                result = self.check(d, True)
                self.assertIs(result["net_matches_prior"], net == "2.00")
                self.assertIs(result["next_is_control_plus_one"], nonce == 32)
                self.assertIs(result["next_beyond_control_plus_one"], nonce > 32)
        d = nonce_case()
        d["tx"] = dict(code=200, **d["tx"]["tx"])
        self.check(d, True)

    def test_control_must_match_the_immediately_preceding_ioc(self):
        for field, value in (
            ("AccountIndex", 5),
            ("ApiKeyIndex", 8),
            ("MarketIndex", 12),
            ("ClientOrderIndex", 4),
            ("Nonce", True),
            ("Nonce", -1),
            ("IsAsk", 0),
            ("BaseAmount", 2001),
            ("Price", 999),
            ("Type", 1),
            ("TimeInForce", 2),
            ("ReduceOnly", False),
            ("TriggerPrice", 1),
            ("OrderExpiry", "0"),
            ("Orders", []),
            ("chain_id", 303),
            ("ChainId", 303),
            ("n", float("nan")),
        ):
            d = nonce_case()
            q = d["tx"]["tx"]
            q["info"] = json.dumps(dict(json.loads(q["info"]), **{field: value}))
            self.check(d)
        for field, value in (
            ("nonce", 33),
            ("hash", "01" * 40),
            ("hash", "1b" * 40),
            ("account_index", 31),
            ("api_key_index", True),
            ("market_id", 12),
            ("type", 15),
            ("code", 429),
            ("status", 2),
            ("client_order_index", 4),
            ("network", "testnet"),
            ("error", "unavailable"),
        ):
            d = nonce_case()
            d["tx"]["tx"][field] = value
            self.check(d)
        d = nonce_case()
        q = d["tx"]["tx"]
        q["info"] = '{"Nonce":31,' + q["info"][1:]
        self.check(d)
        for field, value in (("hash", "02" * 40), ("status", 3), ("code", 429), ("nonce", 2)):
            d = nonce_case()
            d["tx"][field] = value
            self.check(d)

    def test_nonce_bracket_rejects_reuse_clock_overlap_and_unstable_counters(self):
        for name in ("before", "after"):
            for nonce in (31, 30, True, 33, 2**63 - 1024):
                d = nonce_case()
                d[name]["reply"]["nonce"] = nonce
                self.check(d)
            for key, value in (
                ("account_index", 31),
                ("api_key_index", 8),
                ("market_id", 12),
                ("reply", {"nonce": 32}),
            ):
                d = nonce_case()
                d[name][key] = value
                self.check(d)
        d = nonce_case()
        d["after"]["reply"] = d["before"]["reply"]
        self.check(d)
        for first, second in (("before", "position"), ("position", "after")):
            d = nonce_case()
            d[first]["ended_ns"] = d[second]["started_ns"]
            self.check(d)
        d = nonce_case()
        d["before"]["started_ns"] = d["records"][-1]["journal_ns"]
        self.check(d)
        d = nonce_case()
        d["after"]["ended_ns"] = d["before"]["started_ns"] + 60_000_000_001
        self.check(d)
        for key, value in (
            ("net", "1e2"),
            ("net", "1.0002"),
            ("market_id", 12),
            ("account_index", 31),
            ("started_ns", True),
        ):
            d = nonce_case()
            d["position"][key] = value
            self.check(d)

    def test_nonce_review_fails_closed_on_incomplete_or_mixed_session(self):
        for field, value in (
            ("network", "testnet"),
            ("lighter_rh_market_id", 13),
            ("live_enabled", 1),
            ("dry_run", True),
            ("arcus_symbol", "other"),
        ):
            d = nonce_case()
            d["records"][0]["context"][field] = value
            self.check(d)
        for field, value in (
            ("records", []),
            ("price_decimals", 3),
            ("size_decimals", 4),
            ("expected_key_slot", 8),
            ("market", False),
            ("account", 31),
        ):
            d = nonce_case()
            d[field] = value
            self.check(d)
        d = nonce_case()
        d["records"][3]["account_index"] = 31
        self.check(d)
        d = nonce_case()
        d["records"][-8]["price"] = "10.001"
        d["records"][-7]["status"] = "signed_pre_send:coi=4;qty=2;price=10.001"
        self.check(d)
        d = nonce_case()
        d["records"][-1]["reason"] += " [lighter_stop_stage=position_read]"
        self.check(d)


class StopTraceTests(unittest.TestCase):
    def check(self, rows, branch="unknown"):
        verdict = review_stop_trace(rows)
        self.assertEqual(verdict["disconnect_branch"], branch)
        self.assertEqual(verdict["status"], "unverified" if branch == "unknown" else "diagnostic_only")
        self.assertEqual(verdict["later_reduction"], "unknown" if branch == "unknown" else "pre_submit_failed")
        self.assertFalse(
            verdict["live_authorized"] or verdict["terminal_verified"] or verdict["venue_delivery_verified"]
        )
        for fragment in ("l-0012", "1b" * 40, "synthetic reset", "coi=4"):
            self.assertNotIn(fragment, json.dumps(verdict))

    def test_distinct_pending_and_pre_submit_failures_are_not_terminal(self):
        self.check(session(), "stream_read")
        self.assertEqual(review_stop_trace(session())["reported_signing"], "unknown")

    def test_legacy_owned_net_predates_disputed_fill_and_cannot_attest_delivery(self):
        for side, qty, effect in (
            ("BUY", "2", "would_increase"),
            ("SELL", "2", "would_flatten"),
            ("SELL", "1", "would_reduce"),
            ("SELL", "3", "would_reverse"),
        ):
            rows = owned_tail()
            rows[-8].update(side=side, qty=qty)
            rows[-7]["status"] = f"signed_pre_send:coi=4;qty={qty};price=10"
            result = review_stop_trace(rows)
            self.assertEqual(result["e33be142_owned_replay"], "prior_net_matches_reduction")
            self.assertEqual(result["e33be142_disputed_effect"], effect)
            self.assertEqual(result["reported_stop_stage"], "unknown")
            self.check(rows, "stream_read")

    def test_legacy_owned_replay_rejects_conflicting_or_unbound_prefix(self):
        def unknown(rows):
            verdict = review_stop_trace(rows)
            self.assertEqual(verdict["e33be142_owned_replay"], "unknown")
            self.assertEqual(verdict["e33be142_disputed_effect"], "unknown")
            self.assertFalse(verdict["terminal_verified"] or verdict["live_authorized"])

        for index, key, value in (
            (1, "market_id", 12),
            (1, "kind", "reduce_only_ioc"),
            (2, "status", "signed_pre_send:coi=2;qty=3;price=11"),
            (3, "status", "submitted:coi=3"),
            (4, "filled_qty", "1"),
            (6, "order_id", "11" * 40),
            (7, "http_status", 202),
            (8, "status", "rejected"),
            (8, "avg_price", "9"),
            (8, "filled_qty", "0.5"),
            (-7, "status", "signed_pre_send:coi=5;qty=2;price=10"),
            (-7, "order_id", "02" * 40),
        ):
            rows = owned_tail()
            rows[index][key] = value
            unknown(rows)
        rows = owned_tail()
        rows[4], rows[5] = rows[5], rows[4]
        unknown(rows)
        for i in (2, 3, 4):
            rows = owned_tail()
            del rows[i]
            unknown(rows)
        rows = owned_tail()
        rows[-1]["reason"] += " [lighter_stop_stage=position_read]"
        unknown(rows)
        unknown(legacy_tail())

    def test_legacy_stop_path_tracks_engine_independently_of_poll_wall_clock(self):
        for index in (None, 3, -1):
            rows = legacy_tail()
            if index is not None:
                rows[index]["journal_ns"] -= 1
            verdict = review_stop_trace(rows)
            self.assertEqual(verdict["e33be142_stop_path"], "arcus_fill_lighter_engine_unchanged")
            expected = "compatible" if index is None else "shorter_than_poll_waits"
            self.assertEqual(verdict["e33be142_poll_clock"], expected)
            self.assertFalse(verdict["terminal_verified"] or verdict["live_authorized"])
            self.assertNotIn("synthetic", json.dumps(verdict))

    def test_legacy_timer_bounds_do_not_attest_failure_stage(self):
        for elapsed, expected in ((14_999_999_999, "below_full_timeout"), (15_000_000_000, "compatible")):
            rows = legacy_tail()
            rows[-2]["journal_ns"] = rows[-3]["journal_ns"] + elapsed
            rows[-1]["journal_ns"] = rows[-2]["journal_ns"] + 400_000_000
            result = review_stop_trace(rows)
            self.assertEqual(result["e33be142_read_timeout_clock"], expected)
            self.assertEqual(result["e33be142_same_client_candidates"], "position_read_or_tracker_reconciliation")
            self.assertEqual(result["reported_stop_stage"], "unknown")
            self.assertFalse(result["terminal_verified"] or result["live_authorized"])
        for rows in (session(), legacy_tail()):
            rows[-1]["reason"] += " [lighter_stop_stage=position_read]"
            result = review_stop_trace(rows)
            self.assertEqual(result["e33be142_same_client_candidates"], "unknown")
            self.assertEqual(result["reported_stop_stage"], "position_read")

    def test_legacy_stop_path_requires_matching_counters_positions_and_order_sequence(self):
        for index, changes in (
            (3, {"venue": "lighter"}),
            (3, {"kind": "sequential_ioc"}),
            (3, {"side": "SELL"}),
            (4, {"order_id": "different"}),
            (4, {"http_status": None}),
            (5, {"filled_qty": "2"}),
            (5, {"status": "rejected"}),
            (6, {"side": "BUY"}),
            (-1, {"unresolved_count": 1}),
            (-1, {"unresolved_count": True}),
        ):
            rows = legacy_tail()
            rows[index].update(changes)
            self.assertEqual(review_stop_trace(rows)["e33be142_stop_path"], "unknown")
        for index in (5, -2, -1):
            for field, value in (
                ("arc_pos", "5"),
                ("rh_pos", "4"),
                ("open_orders_arcus", True),
                ("open_orders_rh", -1),
            ):
                rows = legacy_tail()
                rows[index]["positions"][field] = value
                self.assertEqual(review_stop_trace(rows)["e33be142_stop_path"], "unknown")
        rows = legacy_tail()
        for record in rows[3:6]:
            record["client_id"] = record["client_id"][:-1] + "4"
        self.assertEqual(review_stop_trace(rows)["e33be142_stop_path"], "unknown")

    def test_reported_stop_stage_does_not_attest_delivery(self):
        for stage, signing in (
            ("position_read", None),
            ("order_pre_submit", None),
            ("order_pre_submit", "not_observed"),
            ("tracker_reconciliation", "signed_before_callback"),
            ("signed_journal", "append_failed"),
        ):
            rows = session()
            rows[-1]["reason"] += f" [lighter_stop_stage={stage}]"
            if signing:
                rows[-1]["reason"] += f" [lighter_stop_signing={signing}]"
            rows[-1]["reason"] += (
                " [lighter_history_before=ws_gap,rest_error,rest_blocked,rest_gap,skipped]"
                " [lighter_history_after=ws_gap,rest_error,rest_complete]"
            )
            self.check(rows, "stream_read")
            verdict = review_stop_trace(rows)
            self.assertEqual(verdict["reported_stop_stage"], stage)
            self.assertEqual(verdict["reported_signing"], signing or "unknown")
            self.assertEqual(verdict["e33be142_normalization"], "unknown")

    def test_immediate_stop_stage_must_match_exact_reduction_and_summary(self):
        for stage in ("position_read", "tracker_reconciliation", "order_pre_submit"):
            rows = session()
            rows[-2]["lighter_pre_submit_stage"] = stage
            self.check(rows)
            rows[-1]["reason"] += f" [lighter_stop_stage={stage}]"
            self.check(rows, "stream_read")
            self.assertEqual(review_stop_trace(rows)["reported_stop_stage"], stage)
            for other in rows[:-2] + rows[-1:]:
                other["lighter_pre_submit_stage"] = stage
                self.check(rows)
                del other["lighter_pre_submit_stage"]
            for bad in ("unknown", None, ["position_read"], "signed_journal"):
                rows[-2]["lighter_pre_submit_stage"] = bad
                self.check(rows)

    def test_conflicting_or_misplaced_stop_tags_fail_closed(self):
        tag = " [lighter_stop_stage=tracker_reconciliation]"
        for suffix in (
            tag * 2,
            " [lighter_stop_stage=signed_journal]",
            " [lighter_stop_stage=post_sign_error]",
            " [lighter_stop_stage=position_read] [lighter_stop_signing=not_observed]",
            tag + " [lighter_stop_signing=appended]",
            tag + " [lighter_stop_signing=append_failed]",
            tag + " [lighter_history_before=ws_gap,ws_gap,ws_gap,ws_gap,ws_gap,ws_gap]",
            tag + " [lighter_history_after=ws_gap,ws_gap,ws_gap,ws_gap]",
            tag + " [lighter_history_after=unknown]",
            tag + " [lighter_history_before=ws_gap,]",
        ):
            rows = session()
            rows[-1]["reason"] += suffix
            self.check(rows)
        rows = session()
        rows[-1]["reason"] = rows[-1]["reason"].replace("synthetic reset", tag)
        self.check(rows)

    def test_legacy_replay_checks_all_supported_client_precisions(self):
        rows = session()
        rows[1]["qty"] = "0.01"
        rows[2]["status"] = "signed_pre_send:coi=4;qty=0.01;price=10"
        rows[3]["qty"] = "0.01"
        verdict = review_stop_trace(rows)
        self.assertEqual(verdict["e33be142_normalization"], "all_compatible_scales_pass")
        self.assertFalse(verdict["terminal_verified"] or verdict["live_authorized"])
        for field, value in (("qty", "0.001"), ("price", "22"), ("price", "1.0000000000001")):
            with self.subTest(field=field, value=value):
                modified = [dict(r) for r in rows]
                modified[3][field] = value
                verdict = review_stop_trace(modified)
                self.assertEqual(verdict["e33be142_normalization"], "unknown")
                self.assertEqual(verdict["disconnect_branch"], "stream_read")
                self.assertFalse(verdict["live_authorized"])

    def test_empty_precision_set_and_fallback_only_cannot_explain_failure(self):
        for qty, price in (("2", "2147483648"), ("1000000000000000", "10")):
            rows = session()
            rows[1].update(qty=qty, price=price)
            rows[2]["status"] = f"signed_pre_send:coi=4;qty={qty};price={price}"
            self.assertEqual(review_stop_trace(rows)["e33be142_normalization"], "unknown")

    def test_legacy_rounding_and_order_bounds(self):
        self.assertEqual(_legacy_units("1.1", "BUY", True, 1), 1)
        self.assertEqual(_legacy_units("1.1", "SELL", True, 1), 2)
        self.assertEqual(_legacy_units("1.1", "SELL", False, 1), 1)
        self.assertEqual(_legacy_units("0.99999999", "BUY", True, 1), 1)
        self.assertIsNone(_legacy_units("0.9999998", "BUY", True, 1))
        self.assertIsNone(_legacy_units("2147483647.1", "SELL", True, 1))
        self.assertIsNone(_legacy_units("9223372036854775807", "SELL", False, 1))

    def test_write_and_close_have_distinct_branches(self):
        for reason, branch in (
            ("socket write error: synthetic reset", "socket_write"),
            ("remote close: synthetic reset", "peer_close"),
            ("stream EOF", "peer_close"),
        ):
            rows = session()
            rows[-1]["reason"] = rows[-1]["reason"].replace("stream read error: synthetic reset", reason)
            self.check(rows, branch)

    def test_unbound_reason_or_mixed_markers_do_not_prove_a_phase(self):
        value = session()[-1]["reason"]
        for reason in (
            None,
            "",
            "rejected " + value,
            value + value,
            value.replace("false", "true"),
            value.replace("stream read error: synthetic reset", "stream read error: "),
            value.replace("synthetic reset", "synthetic reset\nadditional error"),
        ):
            rows = session()
            rows[-1]["reason"] = reason
            self.check(rows)

    def test_other_session_replayed_identity_or_inverted_time_rejected(self):
        for index, field, value in (
            (0, "session_epoch", True),
            (1, "client_id", "l-0011-000000000001"),
            (2, "client_id", "l-0012-000000000004"),
            (3, "journal_ns", 3),
            (3, "market_id", 12),
            (3, "market_id", False),
            (3, "kind", "sequential_ioc"),
            (4, "journal_ns", 2),
            (5, "event", "clean_shutdown"),
            (5, "session_epoch", 17),
        ):
            rows = session()
            rows[index][field] = value
            self.check(rows)
        rows = session()
        rows[3]["client_id"] = rows[4]["client_id"] = "l-0012-000000000000"
        self.check(rows)

    def test_acknowledgement_late_terminal_or_second_signature_conflicts(self):
        for i in (2, 3, 4):
            rows = session()
            extra = dict(rows[2], client_id=rows[i]["client_id"], journal_ns=rows[i]["journal_ns"])
            rows.insert(i + 1, extra)
            self.check(rows)
        rows = session()
        rows.insert(-1, dict(rows[4], client_id=rows[1]["client_id"], status="filled", filled_qty="2"))
        self.check(rows)

    def test_missing_order_changed_amount_and_malformed_hash_fail_closed(self):
        for field, value in (
            ("status", "signed_pre_send:coi=4;qty=3;price=10"),
            ("order_id", "00" * 40),
            ("http_status", 200),
            ("order_id", None),
        ):
            rows = session()
            rows[2][field] = value
            self.check(rows)
        for field, value in (("filled_qty", "1"), ("order_id", "test"), ("status", "filled")):
            rows = session()
            rows[4][field] = value
            self.check(rows)
        for malformed in (None, {}, [None] * 6, session()[1:]):
            self.check(malformed)


def failure_case() -> dict[str, Any]:
    records = nonce_case()["records"]
    # Keep all four projected stderr timestamps strictly inside their bounds.
    for i, row in enumerate(records):
        row["journal_ns"] += i * 100_000
    src = dict(invocation_id="ab" * 16, boot_id="cd" * 16, pid=99)

    def stamp(idx):
        return records[idx]["journal_ns"] // 1000 + 5

    base = dict(
        src,
        message="track02_order_latency",
        venue="lighter_core",
        clock_domain="monotonic_delta",
        network="mainnet",
        tif="Ioc",
        terminal_proven=False,
        reduce_only=True,
        is_buy=True,
        risk_to_signed_ns=2,
        signed_to_submit_ns=None,
        submit_to_ack_ns=None,
        ack_to_terminal_ns=None,
        transport="lighter_ws",
    )
    events = [
        dict(base, emitted_us=stamp(-7), reduce_only=False, signed_to_submit_ns=5),
        dict(base, emitted_us=stamp(-4), venue="arcus", transport="rest", terminal_proven=True, ack_to_terminal_ns=3),
        dict(base, emitted_us=stamp(-3), risk_to_signed_ns=None, is_buy=False),
        dict(
            src,
            emitted_us=stamp(-2),
            message="shutdown flatten error",
            leg="Lighter",
            error="Order state requires reconciliation before unverified reduce-only order",
        ),
    ]
    return dict(records=records, invocation=src, events=events)


class FailureTests(unittest.TestCase):
    def check(self, case, stage="unknown"):
        answer = review_stop_failure(**case)
        self.assertEqual(answer["failure_branch"], stage)
        self.assertEqual(answer["local_trace_matched"], stage != "unknown")
        self.assertEqual(answer["status"], "unverified" if stage == "unknown" else "diagnostic_only")
        self.assertFalse(answer["live_authorized"] or answer["venue_delivery_verified"] or answer["terminal_verified"])
        self.assertNotIn("reconciliation before", str(answer))

    def test_previous_disconnect_and_distinct_reduction_failure_are_not_a_terminal(self):
        case = failure_case()
        self.check(case, "tracker_reconciliation")
        case["events"][2]["transport"] = "rest_fallback"
        self.check(case, "tracker_reconciliation")
        case["events"][3]["error"] = "get_position HTTP 429 Too Many Requests"
        self.check(case)
        case["events"][2]["transport"] = "rest"
        self.check(case, "position_read")
        case["events"][3]["error"] = "Invalid Lighter position snapshot"
        self.check(case, "position_read")

    def test_all_four_events_require_same_invocation_and_distinct_application_windows(self):
        for i in range(4):
            for field, value in (("pid", 42), ("invocation_id", "aa" * 16), ("boot_id", "cc" * 16)):
                case = failure_case()
                case["events"][i][field] = value
                self.check(case)
            case = failure_case()
            case["events"].pop(i)
            self.check(case)
            case = failure_case()
            case["events"][i]["emitted_us"] = case["events"][i - 1]["emitted_us"]
            self.check(case)
        case = failure_case()
        e = case["events"]
        e[2]["emitted_us"] = case["records"][-2]["journal_ns"] // 1000
        self.check(case)
        case = failure_case()
        case["events"].append(case["events"][-1])
        self.check(case)

    def test_unsupported_or_contradictory_stage_never_matches(self):
        for i, k, v in (
            (0, "signed_to_submit_ns", None),
            (0, "submit_to_ack_ns", 1),
            (0, "transport", "rest"),
            (1, "terminal_proven", 1),
            (1, "signed_to_submit_ns", 12),
            (1, "venue", "lighter_core"),
            (2, "transport", "rest"),
            (2, "risk_to_signed_ns", 2),
            (2, "clock_domain", "wall"),
            (2, "is_buy", True),
            (2, "tif", "Alo"),
            (2, "reduce_only", False),
            (2, "network", "testnet"),
            (3, "leg", "Entropy"),
            (3, "message", "shutdown flatten quantize error"),
            (3, "error", "simulated"),
            (3, "error", failure_case()["events"][3]["error"] + " extra"),
        ):
            case = failure_case()
            case["events"][i][k] = v
            self.check(case)
        case = failure_case()
        case["records"][0]["context"]["live_enabled"] = False
        self.check(case)

    def test_disjoint_stage_deltas_must_fit_the_process_monotonic_clock(self):
        case = failure_case()
        # The stages are individually representable, but together exceed u64.
        for event in case["events"][:2]:
            for key in ("risk_to_signed_ns", "signed_to_submit_ns", "ack_to_terminal_ns"):
                if event[key] is not None:
                    event[key] = 2**62
        self.check(case)

    def test_untrusted_source_metadata_and_missing_trace_cannot_identify_the_failure(self):
        for field, value in (("pid", True), ("pid", 0), ("invocation_id", "0" * 32), ("boot_id", "ab" * 16)):
            case = failure_case()
            case["invocation"][field] = value
            for event in case["events"]:
                event[field] = value
            self.check(case)
        for key in ("invocation", "events", "records"):
            case = failure_case()
            case[key] = None
            self.check(case)
        case = failure_case()
        del case["events"][2]["risk_to_signed_ns"]
        self.check(case)
        case = failure_case()
        case["records"][-2]["positions"]["rh_pos"] = "0"
        self.check(case)


def fill_case() -> dict[str, Any]:
    orders, trades, fills = [], [], []
    for i, ask in enumerate((True, False), 1):
        ts = 1_800_000_000_000 + i
        identity = dict(
            order_index=i, order_id=str(i), owner_account_index=42, market_index=3, client_order_index=i + 5
        )
        amount = dict(
            initial_base_amount="2", filled_base_amount="2", remaining_base_amount="0", filled_quote_amount="41"
        )
        orders.append(dict(**identity, **amount, status="filled", is_ask=ask))
        stamp = dict(timestamp=ts, market_id=3)
        role = dict(ask_account_id=42 if ask else 20, bid_account_id=20 if ask else 42)
        mine = dict(ask_id=i, ask_client_id=i + 5) if ask else dict(bid_id=i, bid_client_id=i + 5)
        for k in range(2):
            fragment = dict(type="trade", trade_id=i * 2 + k, size="1", price=str(20 + k))
            trades.append(dict(**stamp, **role, **mine, **fragment))
        entry = dict(order_id=str(i), type="order", trade_id="0", is_ask=ask)
        fills.append(dict(**stamp, **entry, base_amount="2.0", quote_amount="41.00"))
    return dict(account=42, market=3, orders=orders, trades=trades, fills=fills)


class FilteredErrorTests(unittest.TestCase):
    def test_exact_legacy_error_requires_independently_known_filter_and_complete_error_projection(self):
        case = failure_case()
        error = dict(
            case.pop("events")[-1], level="ERROR", target="aleph_tx::runtime::runners::arcus_lighter::live_exec"
        )
        for reason, branch in (
            (error["error"], "tracker_reconciliation"),
            ("get_position HTTP 405 Method Not Allowed", "position_read"),
        ):
            event = dict(error, error=reason)
            for level in ("warn", "error"):
                verdict = review_stop_filtered_error(**case, rust_log=level, errors=[event])
                self.assertEqual(verdict["failure_branch"], branch)
                self.assertFalse(
                    verdict["live_authorized"] or verdict["venue_delivery_verified"] or verdict["terminal_verified"]
                )
                self.assertNotIn(reason, str(verdict))
            for level, rows in (("info", [event]), (None, [event]), ("warn", []), ("error", [event, event])):
                self.assertEqual(
                    review_stop_filtered_error(**case, rust_log=level, errors=rows)["status"], "unverified"
                )
        for key, value in (
            ("leg", "Entropy"),
            ("level", "INFO"),
            ("target", "other"),
            ("pid", 100),
            ("message", "shutdown flatten quantize error"),
            ("error", error["error"] + " extra"),
            ("emitted_us", case["records"][-2]["journal_ns"] // 1000),
            ("emitted_us", case["records"][-1]["journal_ns"] // 1000),
        ):
            result = review_stop_filtered_error(**case, rust_log="error", errors=[dict(error, **{key: value})])
            self.assertEqual(result["failure_branch"], "unknown")


def position_case(status=200) -> dict[str, Any]:
    case = failure_case()
    close = case["records"][-3]
    start = close["journal_ns"]
    call = dict(
        case["invocation"],
        client_id=close["client_id"],
        caller="execute_lighter_leg/lighter_position_ws_or_rest/position_evidence",
        method="GET",
        url="https://mainnet.zklighter.elliot.ai/api/v1/account?by=index&value=30",
        started_ns=start + 1,
        headers_ns=start + 2,
        returned_ns=start + 3,
        http_status=status,
        error=None,
        position_evidence=dict(account_index=30, market_id=11, position="2", transaction_time=10),
    )
    if status != 200:
        error = "get_position HTTP 405 Method Not Allowed"
        call.update(error=error, position_evidence=None)
        case["events"][2]["transport"] = "rest"
        case["events"][3]["error"] = error
    return dict(case, account=30, market=11, calls=[call])


class PositionCallTests(unittest.TestCase):
    def check(self, case, branch="unknown"):
        result = review_stop_position_call(**case)
        self.assertEqual(result["failure_branch"], branch)
        self.assertEqual(result["status"], "unverified" if branch == "unknown" else "diagnostic_only")
        self.assertFalse(result["terminal_verified"] or result["venue_delivery_verified"] or result["live_authorized"])
        self.assertNotIn("account", str(result))

    def test_application_return_is_local_evidence_even_when_stderr_was_not_retained(self):
        for status, branch in ((200, "tracker_reconciliation"), (405, "position_read")):
            case = position_case(status)
            self.check(case, branch)
            del case["events"]
            self.check(case, branch)
        case = position_case()
        # A changed decoded balance does not turn a read into a terminal.
        case["calls"][0]["position_evidence"].update(position="-0.05", transaction_time=None)
        self.check(case, "tracker_reconciliation")

    def test_unbound_or_multiple_position_reads_never_match(self):
        for key, bad in (
            ("caller", "verify_round_once/lighter_position_ws_or_rest/position_evidence"),
            ("pid", 98),
            ("boot_id", "ba" * 16),
            ("invocation_id", "dc" * 16),
            ("client_id", position_case()["records"][-8]["client_id"]),
            ("method", "POST"),
            ("url", position_case()["calls"][0]["url"] + "0"),
            ("http_status", True),
            ("error", "get_position HTTP 405 Method Not Allowed"),
            ("position_evidence", None),
        ):
            case = position_case()
            case["calls"][0][key] = bad
            self.check(case)
        for count in (0, 2):
            case = position_case()
            case["calls"] *= count
            self.check(case)
        case = position_case(405)
        case["calls"][0]["error"] = "Lighter REST fallback disabled by WAF/405 circuit breaker"
        self.check(case)

    def test_final_account_decode_requires_a_typed_position_on_the_correct_venue(self):
        for key, bad in (
            ("account_index", 31),
            ("market_id", 99),
            ("transaction_time", True),
            ("transaction_time", 0),
            ("position", "+-1"),
            ("position", "1e9"),
            ("position", str(2**96)),
            ("position", "0." + "1" * 29),
        ):
            case = position_case()
            case["calls"][0]["position_evidence"][key] = bad
            self.check(case)
        case = position_case(405)
        case["calls"][0]["position_evidence"] = position_case()["calls"][0]["position_evidence"]
        self.check(case)

    def test_return_must_precede_failure_and_agree_with_any_retained_stderr(self):
        for status in (405, 200):
            case = position_case(status)
            case["events"] = position_case(200 if status == 405 else 405)["events"]
            self.check(case)
            for field, time in (
                ("started_ns", case["records"][-3]["journal_ns"]),
                ("headers_ns", case["calls"][0]["started_ns"]),
                ("returned_ns", case["events"][2]["emitted_us"] * 1000),
                ("returned_ns", case["records"][-2]["journal_ns"]),
            ):
                case = position_case(status)
                case["calls"][0][field] = time
                self.check(case)
        case = position_case(405)
        case["events"][3]["error"] = "get_position HTTP 429 Too Many Requests"
        self.check(case)


class OrderFillTests(unittest.TestCase):
    def test_order_status_must_agree_with_exact_filled_quantity(self):
        for status in ("canceled", "cancelled"):
            with self.subTest(status=status):
                case = fill_case()
                order = case["orders"][0]
                order.update(status=status, initial_base_amount="2.00")
                result = review_order_fills(**case, disputed_coi=6)
                self.assertEqual(result["status"], "unverified")
                self.assertFalse(result["orders_matched"] or result["disputed_coi_matched"])
                self.assertFalse(result["live_authorized"] or result["terminal_verified"])

                # The same executions can be consistent with a larger canceled order.
                order.update(initial_base_amount="3", remaining_base_amount="1")
                result = review_order_fills(**case, disputed_coi=6)
                self.assertEqual(result["status"], "diagnostic_only")
                self.assertTrue(result["amounts_matched"])
                self.assertFalse(result["live_authorized"] or result["terminal_verified"])
                order["status"] = "filled"
                self.assertEqual(review_order_fills(**case)["status"], "unverified")

    def test_order_fills_bind_both_sides_without_claiming_a_terminal(self):
        case = fill_case()
        for cid in (None, 6, 8):
            result = review_order_fills(**case, disputed_coi=cid)
            self.assertEqual(result["status"], "diagnostic_only")
            self.assertTrue(result["all_trade_clients_checked"])
            self.assertEqual(result["disputed_coi_checked"], cid is not None)
            self.assertEqual(result["disputed_coi_matched"], cid == 6)
            self.assertFalse(result["live_authorized"] or result["terminal_verified"])
        del case["trades"][0]["ask_client_id"]
        result = review_order_fills(**case)
        self.assertTrue(result["amounts_matched"])
        self.assertFalse(result["all_trade_clients_checked"])

    def test_order_fills_reject_aliases_missing_rows_and_other_types(self):
        for kind, key, value in (
            ("fills", "market_id", 4),
            ("fills", "type", "liquidation"),
            ("fills", "type", "settlement"),
            ("fills", "trade_id", 0),
            ("fills", "trade_id", "1"),
            ("fills", "order_id", "01"),
            ("fills", "is_ask", 1),
            ("fills", "quote_amount", "40"),
            ("fills", "base_amount", "3"),
            ("fills", "timestamp", 1_800_000_000_002),
            ("orders", "client_order_index", 7),
            ("orders", "owner_account_index", 41),
            ("orders", "order_id", "2"),
            ("trades", "ask_client_id", 7),
            ("trades", "trade_id", 3),
            ("trades", "bid_account_id", 42),
            ("trades", "timestamp", 1_800_000_000_002),
            ("trades", "size", "0.5"),
        ):
            case = fill_case()
            case[kind][0][key] = value
            self.assertEqual(review_order_fills(**case)["status"], "unverified", (kind, key))
        for k in ("trades", "fills", "orders"):
            case = fill_case()
            case[k].append(case[k][0])
            self.assertEqual(review_order_fills(**case)["status"], "unverified")
            case[k] = case[k][2:]
            self.assertEqual(review_order_fills(**case)["status"], "unverified")
