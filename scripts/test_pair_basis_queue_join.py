"""Synthetic host-side order, independent fill and public market join."""

import json
import subprocess
import sys
import unittest
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_queue_calibration as qc
import pair_basis_queue_join as join
import pair_basis_queue_sample as sample
from pair_basis_evidence import digest
from pair_basis_journal import identity
from test_pair_basis_queue_calibration import END, SPLIT, T0, _panel

MS = 1_000_000


def contract(market):
    return dict(
        market=market,
        tick_rule="fixed",
        contract="linear_unit",
        tick="0.1",
        step="0.1",
        min_qty="0.1",
        min_order_usd="1",
        maker_bp="0",
        taker_bp="2",
    )


def book(seq, at, qty):
    return dict(
        seq=seq,
        kind="book",
        available_ms=at,
        book=dict(source_ms=at - 1, fx_ms=at - 1, fx_usd="1", bids=[["10", qty], ["9", "1"]], asks=[["11", "1"]]),
    )


def fixture() -> tuple[list[list[dict]], dict, dict]:
    pairs = [dict(pair_id=f"synthetic_{i}", primary_market=f"P{i}", hedge_market=f"xyz:H{i}") for i in range(38)]
    config = dict(
        portfolio_id="synthetic", pairs=pairs, base=dict(primary={"venue": "arcus"}, hedge={"venue": "trade_xyz"})
    )
    journals, orders, fills, windows = [], [], [], []
    slot = dict(
        route="arcus_trade_xyz",
        equity=True,
        primary=contract("P0"),
        hedge=contract("xyz:H0"),
        opening_primary_qty="0",
        opened_ms=0,
        clip_qty="2",
        entry_bp="8",
        exit_bp="2",
        cancel_floor_bp="1",
        slippage_bp="2",
    )
    data = dict(
        schema="pair_basis_queue_join_v1",
        origin="synthetic",
        start_ms=T0,
        split_ms=SPLIT,
        end_ms=END,
        frozen_ms=T0 - 10,
        horizon_ms=40,
        max_book_age_ms=60,
        min_days=1,
        min_resting=3,
        proofs=dict.fromkeys(qc._PROOFS, True),
        slots={"synthetic_0": slot},
        orders=orders,
        fills=fills,
        windows=windows,
    )
    prefix = ""
    for pair in pairs:
        primary = dict(venue="arcus", market=pair["primary_market"], scope="a" * 64)
        hedge = dict(venue="trade_xyz", market=pair["hedge_market"], scope="b" * 64)
        ns, venue = identity("synthetic", dict(pair_id=pair["pair_id"], primary=primary, hedge=hedge))
        journals.append(
            [
                dict(
                    event="session_start",
                    track="track02_pair_basis_portfolio",
                    symbol=pair["pair_id"],
                    venue=venue,
                    session_epoch=1,
                    journal_ns=(T0 - 5) * MS,
                )
            ]
        )
        if pair is pairs[0]:
            prefix = f"pb-{ns}0001hp"
    for n in range(8):
        amount = n % 4
        admission = "rejected" if amount == 3 else "resting"
        filled = 0 if amount == 3 else amount
        cid = prefix + f"{n + 1:010x}"
        oid = f"order_{n}" if admission == "resting" else None
        at = (SPLIT if n >= 4 else T0) + 10 + 100 * amount
        arrival = at + 4
        terminal = arrival + (20 if amount == 2 else 50)
        local_ns = (at if amount == 3 else terminal + 5) * MS
        journals[0].append(
            dict(
                event="intent_pending_create",
                client_id=cid,
                price="10",
                qty="2",
                side="buy",
                kind="reduce_only:post_only:" + ("b" * 64) + ":xyz:H0",
                venue="trade_xyz",
                market_id=42,
                journal_ns=at * MS,
            )
        )
        if oid:
            journals[0].append(
                dict(event="intent_accepted202", client_id=cid, order_id=oid, status="resting", journal_ns=at * MS)
            )
        journals[0].append(
            dict(
                event="intent_terminal",
                client_id=cid,
                order_id=oid,
                filled_qty=str(filled),
                status=("rejected", "partial_fill", "filled")[filled],
                journal_ns=local_ns,
            )
        )
        obs = dict(
            client_id=cid,
            order_id=oid,
            symbol="synthetic_0",
            primary_scope="a" * 64,
            hedge_scope="b" * 64,
            venue="trade_xyz",
            market="xyz:H0",
            market_id=42,
            side="buy",
            qty="2",
            price="10",
            intent_ns=at * MS,
            terminal_ns=local_ns,
            admission=admission,
            arrival_ms=arrival,
            terminal_ms=terminal,
            observed_ms=terminal + 2,
            cancel_ms=terminal if amount in (0, 1) else None,
            filled_qty=str(filled),
            window_digest=None,
        )
        orders.append(obs)
        if not oid:
            continue
        for j, qty in enumerate(([], ["1"], ["0.5", "1.5"])[filled]):
            fills.append(
                dict(
                    client_id=cid,
                    order_id=oid,
                    venue="trade_xyz",
                    scope="b" * 64,
                    market="xyz:H0",
                    side="buy",
                    fill_id=f"f_{n}_{j}",
                    qty=qty,
                    price="10",
                    maker=True,
                    source_ms=arrival + 20,
                    observed_ms=arrival + 23,
                )
            )
        trade = dict(
            seq=3,
            kind="trade",
            source_ms=arrival + 20,
            available_ms=arrival + 22,
            trade_id=f"t_{n}",
            aggressor="sell",
            px="10",
            qty=["1", "1.5", "4"][filled],
        )
        events = [book(1, arrival - 1, "2"), book(2, arrival + 6, "0.5" if filled == 1 else "3"), trade]
        window = dict(
            client_id=cid,
            order_id=oid,
            market="xyz:H0",
            venue="trade_xyz",
            arrival_ms=arrival,
            horizon_ms=arrival + 40,
            complete_through_ms=arrival + 60,
            gap_free=True,
            events=events,
        )
        windows.append(window)
        obs["window_digest"] = digest(window)
    return journals, config, data


def score(inputs) -> dict:
    return join.evaluate_joined(*inputs, start_ms=T0, split_ms=SPLIT, end_ms=END)


def rebind(data, index=0):
    window = data["windows"][index]
    next(row for row in data["orders"] if row["client_id"] == window["client_id"])["window_digest"] = digest(window)


class JoinTests(unittest.TestCase):
    def blocked(self, inputs):
        out = score(inputs)
        self.assertEqual(out["status"], "INCOMPLETE_EVIDENCE")
        self.assertFalse(out["live_authorized"] or out["fitted"])
        self.assertTrue(all(row["scores"] is None for row in out["phases"].values()))
        self.assertNotIn("synthetic_", json.dumps(out))

    def test_controlled_legacy_aggregate_cannot_score(self):
        panel = _panel()
        panel["origin"] = "controlled_redacted"
        for _ in range(2):
            result = qc.evaluate_frozen(panel)
            self.assertIn("missing_keyed_order_evidence", result["gaps"])
            self.assertTrue(all(row["score"] is None for row in result["phases"].values()))
            a, b = panel["rows"][3:5]
            a["filled_qty"], b["filled_qty"] = b["filled_qty"], a["filled_qty"]

    def test_matching_recomputes_models_in_receipt_order(self):
        inputs = fixture()
        out = score(inputs)
        self.assertEqual(out["status"], "FROZEN_DIAGNOSTICS_ONLY")
        for phase in out["phases"].values():
            self.assertEqual(
                (phase["attempts"], phase["evaluated"], phase["full"], phase["partial"], phase["zero"]), (4, 3, 1, 1, 1)
            )
            scores = phase["scores"]
            self.assertEqual(scores["risk_averse_v1"]["fill_fraction_mae_bp"], 0)
            self.assertEqual(scores["visible_ahead"]["false_negative"], 1)
            self.assertEqual(scores["zero_ahead"]["false_positive"], 1)
        self.assertFalse(out["fitted"] or out["live_authorized"] or out["provenance_verified"])
        for name in ("orders", "fills", "windows"):
            inputs[2][name].reverse()
        self.assertEqual(score(inputs), out)

    def test_joins_reject_swaps_missing_and_duplicate_keys(self):
        for key in ("orders", "fills", "windows"):
            for action in ("missing", "duplicate", "reassign", "swap"):
                with self.subTest(key=key, action=action):
                    inputs = fixture()
                    rows = inputs[2][key]
                    if action == "missing":
                        rows.pop()
                    elif action == "duplicate":
                        rows.append(deepcopy(rows[0]))
                    elif action == "reassign":
                        rows[0]["client_id"] = "unbound"
                    else:
                        rows[0]["client_id"], rows[1]["client_id"] = rows[1]["client_id"], rows[0]["client_id"]
                    self.blocked(inputs)
        inputs = fixture()
        a, b = inputs[2]["orders"][4:6]
        a["filled_qty"], b["filled_qty"] = b["filled_qty"], a["filled_qty"]
        self.blocked(inputs)
        inputs = fixture()
        a, b = inputs[0][0][3], inputs[0][0][6]
        for key in ("filled_qty", "status"):
            a[key], b[key] = b[key], a[key]
        self.blocked(inputs)

    def test_scope_and_clock_must_match_per_order(self):
        for key, value in dict(
            symbol="synthetic_1",
            primary_scope="c" * 64,
            hedge_scope="c" * 64,
            venue="entropy",
            market_id=1,
            market="other",
            price="9",
            side="sell",
            qty="3",
            admission="rejected",
            order_id="bad",
            intent_ns=T0 * MS,
            terminal_ns=T0 * MS,
            observed_ms=SPLIT,
            arrival_ms=T0,
            terminal_ms=T0,
        ).items():
            with self.subTest(key=key):
                inputs = fixture()
                inputs[2]["orders"][0][key] = value
                self.blocked(inputs)
        inputs = fixture()
        inputs[2]["orders"][3]["terminal_ns"] += 50 * MS
        self.blocked(inputs)
        inputs = fixture()
        inputs[0][0].insert(3, deepcopy(inputs[0][0][2]))
        self.blocked(inputs)

    def test_fill_integrity_and_public_support(self):
        for key, value in dict(
            side="sell",
            order_id="order_0",
            maker=False,
            source_ms=T0,
            observed_ms=SPLIT,
            market="wrong",
            venue="wrong",
            scope="wrong",
            price="9",
            qty="0.9",
            fill_id="f_2_1",
        ).items():
            with self.subTest(key=key):
                inputs = fixture()
                inputs[2]["fills"][0][key] = value
                self.blocked(inputs)
        inputs = fixture()
        inputs[2]["windows"][1]["events"][2]["qty"] = "0.9"
        rebind(inputs[2], 1)
        self.blocked(inputs)

    def test_queue_replay_rejects_iterable_non_pair_depth(self):
        # Object keys and characters both unpack into plausible price/size
        # values. Even a recomputed window digest cannot make them levels.
        for side, level in (("bids", {"10": "ignored", "2": "ignored"}), ("asks", {"11": "x", "1": "x"})):
            with self.subTest(side=side):
                inputs = fixture()
                inputs[2]["windows"][1]["events"][1]["book"][side][0] = level
                rebind(inputs[2], 1)
                self.blocked(inputs)
        inputs = fixture()
        inputs[2]["windows"][0]["events"][0]["book"]["bids"][1] = "91"
        rebind(inputs[2])
        self.blocked(inputs)

    def test_boundary_gap_clock_and_reordered_market_stream(self):
        for fault in (
            "entry",
            "cancel",
            "late",
            "horizon",
            "early",
            "gap",
            "sequence",
            "duplicate",
            "lookahead",
            "stale",
            "crossed",
            "partial",
            "replaced",
            "wrong_time",
            "unfrozen",
            "coverage",
            "insufficient",
            "changed_market",
        ):
            with self.subTest(fault=fault):
                inputs = fixture()
                data = inputs[2]
                w = data["windows"][0]
                t = w["arrival_ms"]
                book0, book1, trade = w["events"]
                if fault == "entry":
                    trade["source_ms"] = t
                if fault == "cancel":
                    data["orders"][0]["terminal_ms"] = trade["source_ms"]
                if fault == "late":
                    trade["available_ms"] = w["horizon_ms"]
                if fault == "horizon":
                    trade["source_ms"] = trade["available_ms"] = w["horizon_ms"]
                if fault == "early":
                    book1["book"]["source_ms"] = t
                if fault == "gap":
                    w["gap_free"] = False
                if fault == "sequence":
                    trade["seq"] += 1
                if fault == "duplicate":
                    w["events"].append(dict(trade, seq=4))
                if fault == "lookahead":
                    book1["book"]["source_ms"] = trade["source_ms"]
                if fault == "stale":
                    data["max_book_age_ms"] = 20
                if fault == "crossed":
                    trade["px"] = "9"
                if fault == "partial":
                    w["complete_through_ms"] = t + 39
                if fault == "replaced":
                    trade["qty"] = "4"
                if fault == "wrong_time":
                    w["horizon_ms"] += 1
                if fault == "unfrozen":
                    data["frozen_ms"] = T0 + 1
                if fault == "coverage":
                    data["proofs"]["complete_submission_roster"] = False
                if fault == "insufficient":
                    data["min_days"] = 2
                if fault == "changed_market":
                    w["market"] = "changed"
                if fault != "replaced":
                    rebind(data)
                self.blocked(inputs)

    def test_resting_past_horizon_cannot_overlap_next_market_order(self):
        for offset in (0, 1, 25):
            with self.subTest(offset=offset):
                inputs = fixture()
                journals, _, data = inputs
                prior, following = data["orders"][:2]
                end = following["arrival_ms"] + offset
                prior.update(cancel_ms=end, terminal_ms=end, terminal_ns=(end + 5) * MS, observed_ms=end + 2)
                journals[0][3]["journal_ns"] = prior["terminal_ns"]
                journals[0].sort(key=lambda row: row["journal_ns"])
                self.assertEqual(score(inputs)["gaps"], ["overlapping_market_orders"])
                self.blocked(inputs)

    def test_only_the_selected_entry_image_must_postdate_the_previous_terminal(self):
        inputs = fixture()
        data = inputs[2]
        previous = data["orders"][0]["terminal_ms"]
        window = data["windows"][1]
        entry = window["events"][0]
        entry["book"]["source_ms"] = previous
        rebind(data, 1)
        self.assertEqual(score(inputs)["gaps"], ["overlapping_market_orders"])
        # A subsequent, unambiguous image supersedes the stale pre-entry view.
        window["events"].insert(1, book(2, entry["available_ms"], "2"))
        for seq, event in enumerate(window["events"], 1):
            event["seq"] = seq
        rebind(data, 1)
        self.assertEqual(score(inputs)["status"], "FROZEN_DIAGNOSTICS_ONLY")

    def test_measured_cancel_caps_horizon_but_completed_order_does_not(self):
        inputs = fixture()
        data = inputs[2]
        obs = data["orders"][0]
        obs["cancel_ms"] = obs["terminal_ms"] = obs["arrival_ms"] + 10
        data["windows"][0]["events"][-1]["qty"] = "4"
        rebind(data)
        out = score(inputs)
        self.assertEqual(out["phases"]["calibration"]["scores"]["risk_averse_v1"]["false_positive"], 0)
        obs["cancel_ms"] = None
        self.blocked(inputs)
        obs["terminal_ms"] += 10
        obs["cancel_ms"] = obs["terminal_ms"]
        self.blocked(inputs)
        inputs = fixture()
        # Actual full fill happens 20ms before the analysis horizon. The frozen
        # model still processes the final print, despite the private terminal.
        w = inputs[2]["windows"][2]
        first = w["events"][-1]
        first["qty"] = "2"
        w["events"].append(
            dict(
                first, trade_id="late", seq=4, source_ms=first["source_ms"] + 5, available_ms=first["available_ms"] + 5
            )
        )
        rebind(inputs[2], 2)
        out = score(inputs)
        self.assertEqual(out["phases"]["calibration"]["scores"]["risk_averse_v1"]["false_negative"], 0)
        inputs[2]["orders"][2]["cancel_ms"] = inputs[2]["orders"][2]["terminal_ms"]
        self.blocked(inputs)

    def test_holdout_is_never_used_to_fit_missing_calibration_buckets(self):
        inputs = fixture()
        original = score(inputs)["probability_check"]["risk_averse_v1"]
        self.assertEqual(original["holdout_brier"], 0)
        # New validation prediction, same independent outcomes. Training stays frozen.
        inputs[2]["windows"][3]["events"][2]["qty"] = "4"
        rebind(inputs[2], 3)
        changed = score(inputs)["probability_check"]["risk_averse_v1"]
        self.assertEqual(changed["calibration"], original["calibration"])
        self.assertAlmostEqual(changed["holdout_brier"], 1 / 3)
        # No training example of a partial prediction. Never drop just these
        # examples and publish a complete-case Brier on an easier population.
        inputs[2]["windows"][1]["events"][2]["qty"] = "4"
        rebind(inputs[2], 1)
        unseen = score(inputs)["probability_check"]["risk_averse_v1"]
        self.assertEqual(unseen["unseen_rows"], 1)
        self.assertIsNone(unseen["holdout_brier"])
        self.assertIsNone(unseen["holdout_bias_bp"])

    def test_clock_tie_does_not_use_same_stamp_depth_to_advance_queue(self):
        inputs = fixture()
        w = inputs[2]["windows"][1]
        depth, trade = w["events"][1:]
        depth["book"]["source_ms"] = depth["available_ms"] = trade["source_ms"]
        rebind(inputs[2], 1)
        out = score(inputs)
        self.assertEqual(out["phases"]["calibration"]["scores"]["risk_averse_v1"]["false_negative"], 1)
        depth["book"]["source_ms"] -= 1
        rebind(inputs[2], 1)
        out = score(inputs)
        self.assertEqual(out["phases"]["calibration"]["scores"]["risk_averse_v1"]["false_negative"], 0)

    def test_sell_side_uses_asks_and_does_not_spend_the_same_print_twice(self):
        inputs = fixture()
        journals, _, data = inputs
        for row in journals[0]:
            if row["event"] == "intent_pending_create":
                row.update(side="sell", price="11")
        for row in [*data["orders"], *data["fills"]]:
            row.update(side="sell", price="11")
        for i, window in enumerate(data["windows"]):
            for event in window["events"]:
                if event["kind"] == "book":
                    depth = event["book"]
                    depth["asks"][0][1] = depth["bids"][0][1]
                else:
                    event.update(aggressor="buy", px="11")
            rebind(data, i)
        out = score(inputs)
        self.assertEqual(out["phases"]["holdout"]["scores"]["risk_averse_v1"]["fill_fraction_mae_bp"], 0)
        data["windows"][-1]["events"][-1]["trade_id"] = data["windows"][0]["events"][-1]["trade_id"]
        rebind(data, -1)
        self.blocked(inputs)

    def test_fills_after_horizon_are_reconciled_but_do_not_label_earlier_window(self):
        inputs = fixture()
        data = inputs[2]
        window = data["windows"][1]
        trade = window["events"][-1]
        # Private partial label and its matching public trade arrive after
        # the frozen horizon but before the observed cancellation.
        at = window["horizon_ms"] + 2
        data["fills"][0].update(source_ms=at, observed_ms=at + 1)
        trade.update(source_ms=at, available_ms=at + 1)
        rebind(data, 1)
        out = score(inputs)
        self.assertEqual(out["phases"]["calibration"]["zero"], 2)
        self.assertEqual(out["phases"]["calibration"]["partial"], 0)
        data["fills"][0]["qty"] = "0.1"
        self.assertEqual(score(inputs)["gaps"], ["independent_fill_mismatch"])

    def test_in_place_cli_hides_private_keys_and_fails_on_changed_sources(self):
        with TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            journals, config, data = fixture()
            cfg = root / "config.toml"
            cfg.write_text(
                'portfolio_id="synthetic"\n[base.primary]\nvenue="arcus"\n[base.hedge]\nvenue="trade_xyz"\n'
                + "".join("[[pairs]]\n" + "".join(f'{k}="{v}"\n' for k, v in p.items()) for p in config["pairs"])
            )
            for rows in journals:
                (root / (rows[0]["symbol"] + ".journal.jsonl")).write_text("".join(json.dumps(r) + "\n" for r in rows))
            private = root / "local.private"
            private.write_text(json.dumps(data) + "\n")
            cmd = [
                sys.executable,
                "-BS",
                sample.__file__,
                "--journal-dir",
                str(root),
                "--portfolio",
                str(cfg),
                "--queue-evidence",
                str(private),
                "--start-ms",
                str(T0),
                "--split-ms",
                str(SPLIT),
                "--end-ms",
                str(END),
            ]

            def run(code):
                r = subprocess.run(cmd, text=True, capture_output=True)
                self.assertEqual((r.returncode, r.stderr), (code, ""))
                for token in ("order_0", "pb-", "synthetic_", "xyz:", str(T0), "b" * 64, str(root), "SENSITIVE"):
                    self.assertNotIn(token, r.stdout)
                return json.loads(r.stdout)

            self.assertEqual(run(0)["status"], "FROZEN_DIAGNOSTICS_ONLY")
            data["origin"] = "controlled"
            private.write_text(json.dumps(data) + "\n")
            self.assertEqual(run(1)["gaps"], ["missing_external_source_receipt"])
            data["origin"] = "synthetic"
            private.write_text(json.dumps(data) + "\n")
            read = sample._snapshot
            tracked = root / "synthetic_0.journal.jsonl"
            for source in (cfg, private, tracked):
                calls = 0

                def changed(path, budget, source=source):
                    nonlocal calls
                    key, blob = read(path, budget)
                    if path == source:
                        calls += 1
                        if calls == 2:
                            return key, blob[:-1] + b" "
                    return key, blob

                with patch.object(sample, "_snapshot", side_effect=changed), self.assertRaises(ValueError):
                    sample.sample(root, cfg, T0, SPLIT, END, evidence=private)
            data["windows"][1]["events"][0]["book"]["bids"][0][1] = "SENSITIVE"
            private.write_text(json.dumps(data) + "\n")
            self.assertEqual(run(1)["status"], "INCOMPLETE_EVIDENCE")
            private.write_text('{"SENSITIVE":1,"SENSITIVE":2}\n')
            self.assertEqual(run(2)["status"], "invalid_evidence")


if __name__ == "__main__":
    unittest.main()
