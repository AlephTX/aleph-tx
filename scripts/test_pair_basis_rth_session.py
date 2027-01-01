"""Offline diagnostic tests with synthetic dates, clocks and short policy texts."""

import json
import tempfile
import unittest
from collections import Counter
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import pair_basis_arcus_release as arc
    from . import pair_basis_rth_session as rth
else:
    import pair_basis_arcus_release as arc
    import pair_basis_rth_session as rth


class Grid:
    def __init__(self):
        self.grid: Counter = Counter()
        self.ok = True

    def tick(self, at):
        self.grid["polls"] += 1
        self.grid["all_joint"] += int(self.ok)


class RTH(unittest.TestCase):
    def test_exact_date(self):
        self.assertEqual(rth.time_check(rth.START - 21 * 60000), "NOT_DUE")
        self.assertEqual(rth.time_check(rth.START - 10000), "WARMUP")
        self.assertEqual(rth.time_check(rth.START), "IN_SESSION")
        self.assertEqual(rth.time_check(rth.STOP), "CLOSED")
        self.assertEqual(rth.time_check(rth.receiver.OPEN), "CLOSED")

    def test_other_dates_cannot_capture(self):
        for at in [rth.START - 86400000, rth.STOP, rth.receiver.OPEN]:
            with (
                patch.object(rth.time, "time_ns", return_value=at * rth.MS),
                patch.object(rth.receiver, "capture") as cap,
            ):
                with self.assertRaises(ValueError):
                    rth.capture()
                cap.assert_not_called()

    def test_right_open_and_equal_time(self):
        state = Grid()
        grid = rth.Coverage(1000, 1400)
        grid.before(1100, state, True, False)
        self.assertEqual(state.grid["polls"], 1)
        state.ok = False
        grid.before(1301, state, True, False)
        self.assertEqual(grid.seal(state)["longest_uncovered_ms"], 300)

    def test_late_start_and_early_end(self):
        state = Grid()
        grid = rth.Coverage(1000, 2000)
        grid.before(1250, state, False, False)
        grid.before(1800, state, True, False)
        s = grid.seal(state)
        self.assertEqual((s["polls"], s["joint_ok"], s["before_start"], s["after_stop"]), (10, 5, 3, 2))
        self.assertEqual(s["joint_percent_of_session"], 50)

    def test_no_capture_is_not_measured_zero(self):
        with self.assertRaises(ValueError):
            rth.Coverage(100, 200).seal(Grid())

    def test_book_depth_independent_of_fx(self):
        full = {"bids": [["10", "1"]] * 5, "asks": [["11", "1"]] * 5}
        thin = dict(full, asks=[["11", "1"]] * 4)
        state = rth.SessionMarkets()
        with (
            patch.object(state.primary, "book_at", return_value=(thin, None)),
            patch.object(state, "book", return_value=(full, "regular")),
        ):
            state.tick(1000)
        self.assertEqual(state.grid["all_pairs"], 1)
        self.assertEqual(state.grid["all_five"], 0)
        with (
            patch.object(state.primary, "book_at", return_value=(full, None)),
            patch.object(state, "book", return_value=(full, "regular")),
        ):
            state.tick(1100)
        self.assertEqual(state.grid["all_five"], 1)
        self.assertEqual(state.grid["all_five_with_fx"], 0)
        self.assertEqual(state.grid["all_joint"], 0)

    def test_only_rth_buckets_are_sized(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            for i, at in enumerate([rth.START - 900000, rth.START, rth.STOP - 900000, rth.STOP], 1):
                rth.chain.store(folder / f"{i:08d}.json", dict(utc_bucket_ns=at * rth.MS))
                (folder / f"{i:08d}.gz").write_bytes(b"x" * i)
            r = rth.volume_sizes(folder, 4)
            self.assertEqual((r["rth_volumes"], r["rth_compressed_bytes"], r["largest_volume_bytes"]), (2, 5, 3))

    def test_best_route_does_not_imply_dual_subscription(self):
        state = rth.SessionMarkets()
        full = {"bids": [["10", "1"]] * 5, "asks": [["11", "1"]] * 5}
        for s in (state.primary, *state.hedge.values()):
            s.online = True
            s.acks.update({(str(i), "mock"): i for i in range(20)})
        with (
            patch.object(state.primary, "book_at", return_value=(full, None)),
            patch.object(state, "book", return_value=(full, "regular")),
            patch.object(rth.receiver.fx, "_calculate", return_value={"status": "ok"}),
        ):
            state.tick(1000)
            state.hedge["fast"].acks.popitem()
            state.tick(1100)
            state.hedge["fast"].acks[("missing", "mock")] = 1200
            state.hedge["fast"].online = False
            state.tick(1200)
        self.assertEqual(state.grid["all_joint"], 3)
        self.assertEqual(state.grid["all_five_with_fx"], 3)
        self.assertEqual(state.grid["all_subscriptions"], 1)
        self.assertEqual(state.grid["all_five_with_fx_and_acks"], 1)

    def test_longest_outage_crosses_partition(self):
        grid = rth.Coverage(0, rth.BLOCK + 1000)
        state = Grid()
        grid.before(rth.BLOCK - 100, state, True, False)
        state.ok = False
        grid.before(rth.BLOCK + 300, state, True, False)
        state.ok = True
        grid.before(rth.BLOCK + 1000, state, True, False)
        self.assertEqual(grid.seal(state)["longest_uncovered_ms"], 400)

    def test_full_regular_session(self):
        grid = rth.Coverage()
        state = Grid()
        grid.before(rth.STOP, state, True, False)
        s = grid.seal(state)
        self.assertEqual(len(s["by_half_hour"]), 13)
        self.assertEqual(s["joint_ok"], 234000)
        self.assertEqual(s["longest_covered_ms"], 23400000)

    def test_never_release_on_unofficial_tape(self):
        with tempfile.TemporaryDirectory() as d:
            tape = Path(d) / "tape"
            tape.mkdir()
            rth.chain.store(tape / "header.json", dict(registration=rth.receiver.REGISTRATION, scope="receiver"))
            with self.assertRaises(ValueError):
                rth.verify(Path(d))

    def test_cannot_reuse_existing_diagnostics(self):
        with (
            tempfile.TemporaryDirectory() as d,
            patch.object(rth, "OUTPUT", Path(d)),
            patch.object(rth.time, "time_ns", return_value=rth.START * rth.MS),
            patch.object(rth.receiver, "tooling", return_value=rth.TOOLING),
            patch.object(rth.receiver, "capture") as cap,
        ):
            with self.assertRaises((ValueError, FileExistsError)):
                rth.capture()
            cap.assert_not_called()


def root(version):
    return json.dumps(dict(version=version, status="running")).encode()


def doc(version, rules):
    return f"Mainnet runs `{version}`\n\n{version}\n\n{rules}".encode()


class Arcus(unittest.TestCase):
    def setUp(self):
        self.rules = (
            "Non-ALO orders match before in-flight cancels apply. "
            "IOC and FOK orders are no longer cancelable. Acknowledged but has no effect."
        )
        self.msg = dict(
            begin=root(arc.BASELINE),
            end=root(arc.BASELINE),
            mainnet=doc(arc.BASELINE, "unrelated"),
            upcoming=f"Planned for `{arc.TARGET}` not yet live on mainnet {self.rules}".encode(),
            testnet=f"## testnet-v1.23.7\n{self.rules}".encode(),
        )

    def test_planned_not_live_even_after_date(self):
        with patch.object(arc.time, "time_ns", return_value=(arc.PLANNED_MS + 100000) * 1000000):
            s = arc.classify(self.msg)
        self.assertEqual(s["status"], "PLANNED_NOT_LIVE")
        self.assertTrue(s["testnet_1_23_7"])

    def test_rollover_during_read(self):
        self.msg["end"] = root(arc.TARGET)
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")

    def test_build_identifier_cannot_attest_a_tagged_mainnet_release(self):
        changed = self.rules.replace("Non-ALO orders match", "`IOC`, `FOK` and `GTT` orders now match")
        self.msg.update(mainnet=doc(arc.TARGET, changed), upcoming=b"", begin=root("12abcde"))
        for after in ("12abcde", "12abced", arc.TARGET):
            with self.subTest(after=after):
                self.msg["end"] = root(after)
                result = arc.classify(self.msg)
                self.assertEqual(result["status"], "UNRESOLVED")
                self.assertEqual(result["same_runtime_build"], after == "12abcde")
                self.assertTrue(result["mainnet_doc_engine_rules"])
                for key in (
                    "runtime_and_changelog_match",
                    "build_to_release_verified",
                    "live_authorized",
                    "scorable",
                    "cancellation_ack_proves_terminal",
                ):
                    self.assertFalse(result[key])
        self.msg["begin"] = root(arc.TARGET)
        self.assertEqual(arc.classify(self.msg)["status"], "DOCUMENTED_AS_LIVE")
        self.msg["upcoming"] = f"Planned for `{arc.TARGET}`".encode()
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")
        self.msg["begin"] = root("other-label")
        with self.assertRaises(ValueError):
            arc.classify(self.msg)

    def test_stale_or_mixed_docs(self):
        self.msg["mainnet"] = doc(arc.TARGET, self.rules)
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")
        self.msg["begin"] = self.msg["end"] = root(arc.TARGET)
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")

    def test_only_prior_release_mentions_new_rules(self):
        self.msg.update(
            begin=root(arc.TARGET),
            end=root(arc.TARGET),
            upcoming=b"",
            mainnet=doc(arc.TARGET, "unrelated\nproduction-v1.22.2\n" + self.rules),
        )
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")

    def test_live_requires_both_clauses(self):
        self.msg.update(
            begin=root(arc.TARGET),
            end=root(arc.TARGET),
            upcoming=b"",
            mainnet=doc(arc.TARGET, self.rules.split(".")[0]),
        )
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")
        self.msg["mainnet"] = doc(arc.TARGET, self.rules)
        report = arc.classify(self.msg)
        self.assertEqual(report["status"], "DOCUMENTED_AS_LIVE")
        self.assertFalse(report["cancellation_ack_proves_terminal"])
        self.assertIsNone(report["experimentally_observed_cancel_effect"])
        self.assertIsNone(report["deployment_time_verified"])

    def test_missing_end(self):
        self.msg["end"] = b""
        self.assertEqual(arc.classify(self.msg)["status"], "UNRESOLVED")

    def test_denied_other_endpoint(self):
        with self.assertRaises(ValueError):
            arc.fetch("https://example.invalid/")

    def test_tamper_rejected(self):
        with (
            tempfile.TemporaryDirectory() as d,
            patch.object(arc, "fetch", side_effect=[self.msg[x] for x in arc.SOURCES]),
        ):
            folder = Path(d) / "evidence"
            self.assertEqual(arc.capture(folder), arc.verify(folder))
            (folder / "end.bin").write_bytes(root(arc.TARGET))
            with self.assertRaises(ValueError):
                arc.verify(folder)


if __name__ == "__main__":
    unittest.main()
