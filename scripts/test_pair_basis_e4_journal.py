"""Synthetic in-memory journals. No account, journal or configuration files."""

import json
import sys
import unittest
from collections import Counter, defaultdict
from copy import deepcopy
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_residual as residual
from pair_basis_e4_journal import _last_session, journal_proof
from pair_basis_journal import identity, read_journal


def sample():
    portfolio_id = "synthetic"
    pairs: list[dict[str, str]] = []
    config = dict(
        portfolio_id=portfolio_id, base=dict(primary={"venue": "arcus"}, hedge={"venue": "trade_xyz"}), pairs=pairs
    )
    slots = []
    for i in range(38):
        pair = f"anon_{i}"
        primary = dict(venue="arcus" if i >= 15 else "entropy", market=f"P{i}", scope="a" * 64)
        hedge = dict(venue="trade_xyz", market=f"xyz:H{i}", scope="b" * 64)
        slot = dict(pair_id=pair, primary=primary, hedge=hedge)
        cfg = dict(pair_id=pair, primary_market=primary["market"], hedge_market=hedge["market"])
        if i < 15:
            cfg["primary_venue"] = primary["venue"]
        pairs.append(cfg)
        ns, venue = identity(portfolio_id, slot)
        epoch = i + 1
        rows = [
            dict(
                event="session_start",
                session_epoch=epoch,
                symbol=pair,
                venue=venue,
                journal_ns=1_000_000,
                track="track02_pair_basis_portfolio",
            )
        ]
        for seq, (leg, qty, filled, status) in enumerate(
            (
                ("primary", "0.0180", "0.006", "partial_fill"),
                ("primary", "0.012", "0.0120", "filled"),
                ("hedge", "0.009", "0", "rejected"),
                ("hedge", "0.009", "0.009", "filled"),
            ),
            1,
        ):
            spec = primary if leg == "primary" else hedge
            cid = f"pb-{ns}{epoch:04x}{leg[0]}s{seq:010x}"
            rows += [
                dict(
                    event="intent_pending_create",
                    client_id=cid,
                    venue=spec["venue"],
                    market_id=i,
                    kind=f"reduce_only:ioc:{spec['scope']}:{spec['market']}",
                    side="buy" if leg == "hedge" else "sell",
                    price="102.14",
                    qty=qty,
                    journal_ns=seq * 2_000_000,
                ),
                dict(
                    event="intent_terminal",
                    client_id=cid,
                    status=status,
                    filled_qty=filled,
                    order_id=f"o{seq}",
                    journal_ns=seq * 2_000_000,
                ),
            ]
        rows.append(dict(event="clean_shutdown", session_epoch=epoch, journal_ns=10_000_000))
        slots.append((pair, rows))
    return config, slots


class JournalTests(unittest.TestCase):
    def test_bound_portfolio_per_leg_exact_scale_and_no_private_fields(self):
        config, slots = sample()
        encoded = ((name, (json.dumps(row).encode() for row in rows)) for name, rows in slots)
        result = journal_proof(encoded, portfolio=config)
        self.assertEqual(result.keys(), {"schema", "clean_slots", "orders", "config_verified"})
        self.assertEqual(result["clean_slots"], 38)
        self.assertTrue(result["config_verified"])
        self.assertEqual(len(result["orders"]), 152)
        self.assertEqual(
            result["orders"][:4],
            [
                dict(slot=0, leg=leg, requested_parts=req, filled_parts=filled)
                for leg, req, filled in (("primary", 3, 1), ("primary", 2, 2), ("hedge", 1, 0), ("hedge", 1, 1))
            ],
        )
        self.assertFalse(journal_proof(slots)["config_verified"])
        for token in ("anon_", "xyz:", "pb-", "0.018", "journal_ns", "scope"):
            self.assertNotIn(token, json.dumps(result))

    def test_no_fallback_to_previous_session_or_silent_tail_loss(self):
        config, slots = sample()
        first = slots[0][1]
        for tail in ([dict(first[0], session_epoch=2)], [dict(first[0])], [first[-1]], [b'{"bad":"do-not-echo"']):
            with self.assertRaisesRegex(ValueError, "^invalid_e4_journal$"):
                journal_proof([(slots[0][0], first + tail), *slots[1:]], portfolio=config)
        self.assertRaises(ValueError, journal_proof, slots[:-1])
        self.assertRaises(ValueError, journal_proof, [slots[0], *slots[:-1]])
        self.assertRaises(ValueError, journal_proof, slots[::-1], portfolio=config)
        self.assertRaises(ValueError, journal_proof, slots, portfolio=dict(config, portfolio_id="wrong"))

    def test_malformed_terminal_identity_binding_or_order_rejected(self):
        config, slots = sample()
        for change in (
            lambda r: r.pop(2),
            lambda r: r.insert(2, r[1]),
            lambda r: r[1].update(kind=r[1]["kind"].replace("ioc", "post_only")),
            lambda r: r[2].update(filled_qty="0"),
            lambda r: r[2].update(filled_qty="0.019"),
            lambda r: r[2].update(status="filled"),
            lambda r: r[2].update(event="intent_cancelled_locally"),
            lambda r: r[3].update(kind=r[3]["kind"] + "x"),
            lambda r: r[3].update(side="buy"),
            lambda r: r[4].update(order_id=r[2]["order_id"]),
            lambda r: r[-1].update(session_epoch=2),
            lambda r: r[0].update(venue="wrong"),
            lambda r: r[0].update(track="track02_pair_basis"),
            lambda r: r[0].update(symbol="another"),
            lambda r: r.insert(1, r.pop(3)),
            lambda r: r.__delitem__(slice(5, 9)),
            lambda r: r[2].update(journal_ns=1_000_000),
        ):
            bad = deepcopy(slots)
            change(bad[0][1])
            with self.assertRaisesRegex(ValueError, "^invalid_e4_journal$"):
                journal_proof(bad, portfolio=config)

    def test_confirmed_lookup_and_prior_clean_session(self):
        config, slots = sample()
        rows = slots[1][1]
        rows.insert(
            2,
            dict(
                event="intent_accepted202",
                client_id=rows[1]["client_id"],
                status="uncertain",
                journal_ns=rows[1]["journal_ns"],
                order_id=rows[2]["order_id"],
            ),
        )
        rows[:0] = [dict(rows[0], session_epoch=1), dict(rows[-1], session_epoch=1)]
        self.assertEqual(journal_proof(slots, portfolio=config)["clean_slots"], 38)
        rows[5].pop("order_id")
        self.assertRaises(ValueError, journal_proof, slots, portfolio=config)

    def test_prior_unresolved_needs_real_recovery_and_final_session_must_be_clean(self):
        config, slots = sample()
        rows = slots[1][1]
        prior = [dict(rows[0], session_epoch=1), dict(rows[1], client_id="older")]
        rows[:0] = prior
        self.assertRaises(ValueError, journal_proof, slots, portfolio=config)
        rows.insert(2, dict(rows[-1], session_epoch=1))
        self.assertRaises(ValueError, journal_proof, slots, portfolio=config)
        rows[2] = dict(event="recovery_reconciled", recovered_epoch=1, resolved_client_ids=["older"])
        self.assertTrue(journal_proof(slots, portfolio=config)["config_verified"])
        rows[-1] = dict(event="recovery_reconciled", recovered_epoch=2, resolved_client_ids=[])
        self.assertRaises(ValueError, journal_proof, slots, portfolio=config)

    def test_receipt_conflict_survives_terminal_recovery_and_restart(self):
        config, slots = sample()
        pairs, portfolio = config["pairs"], config["portfolio_id"]
        assert isinstance(pairs, list) and isinstance(portfolio, str)
        name, rows = slots[15]
        ack = dict(
            event="intent_accepted202",
            client_id=rows[1]["client_id"],
            journal_ns=rows[1]["journal_ns"],
            status="uncertain",
            order_id=rows[2]["order_id"],
        )
        rows.insert(2, ack)
        slot = residual._slot(config, pairs[15], rows, defaultdict(set))
        self.assertEqual(len(read_journal(slot, portfolio, 0, 10, Counter(), set())), 4)
        ack["status"] = "pair_basis_receipt_conflict_v1"
        for without_id in (False, True):
            if without_id:
                ack.pop("order_id")
            with self.assertRaisesRegex(ValueError, "^receipt_conflict$"):
                read_journal(slot, portfolio, 0, 10, Counter(), set())
            for ending in (
                rows[3:],
                [dict(event="recovery_reconciled", recovered_epoch=16, resolved_client_ids=[ack["client_id"]])],
            ):
                restarted = rows[:3] + ending + [dict(rows[0], session_epoch=17), dict(rows[-1], session_epoch=17)]
                blob = "\n".join(map(json.dumps, restarted)).encode()
                with self.assertRaisesRegex(ValueError, "^receipt_conflict$"):
                    residual._tail(blob, name)
                with self.assertRaisesRegex(ValueError, "^receipt_conflict$"):
                    _last_session(restarted)

    def test_mixed_session_cannot_close_before_last_other_slot_order(self):
        config, slots = sample()
        for row in slots[-1][1]:
            row["journal_ns"] += 3_000_000
        self.assertRaises(ValueError, journal_proof, slots, portfolio=config)


if __name__ == "__main__":
    unittest.main()
