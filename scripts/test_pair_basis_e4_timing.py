"""Synthetic stop sender records, receiver clocks and service exit bounds only."""

import copy
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_archive as archive
import pair_basis_e4_chain as chain
import pair_basis_e4_collector as meter
import pair_basis_e4_http as http
import pair_basis_e4_orders as orders
import pair_basis_e4_witness as witness
import pair_basis_egress as wire
from test_pair_basis_e4_reaudit import bundle as raw_bundle
from test_pair_basis_e4_witness import _both, _packet, bundle

SECOND = 1_000_000_000


def _final_reads(trial, record, weights):
    # The legacy fixture has one account-class GET. A coalesced Arcus
    # verification round also fetches positions and a fresh open-order list.
    runner = trial["streams"][0]
    last = runner["events"][-1]
    assert last["kind"] == "final_verify" and last["venue"] == "arcus"
    raw = record["meter"]
    for i, weight in enumerate(weights, 1):
        ns, seq = last["ns"], last["seq"] + i
        code = 5 if weight == 40 else 4
        runner["events"].append(dict(last, seq=seq, weight=weight))
        attempt = wire.FRAME.pack(b"AE41", seq, ns, code, weight)
        raw["window"]["frames"].append(dict(source=0, **_packet(attempt, ns)))
        header = http.HEADER.pack(b"AE46", seq, ns, ns + 1, code, 3, 200)
        record["http"]["frames"].append(_packet(header, ns + 7))
        stamp = witness.HEADER.pack(b"AE47", seq, ns, ns + 1, 0, code, 1, 3, 0, 255, 255, 200)
        record["witness"]["frames"].append(_packet(stamp, ns + 9))
    runner["count"] += len(weights)
    raw["diagnostics"]["sources"][0]["last_seq"] += len(weights)
    for frame in raw["boundaries"]:
        magic, phase, ns, seq, failures, pending = meter.BOUNDARY.unpack(bytes.fromhex(frame["frame_hex"]))
        if frame["source"] == 0 and phase == 2:
            frame["frame_hex"] = meter.BOUNDARY.pack(magic, phase, ns, seq + len(weights), failures, pending).hex()


def timed_bundle(extra_reads=(2, 40), *, pool_reads=True):
    def timed_raw():
        return raw_bundle(paired_partial=True, pool_reads=pool_reads)

    with patch("test_pair_basis_e4_boundaries.bundle", side_effect=timed_raw):
        data = bundle(observed=True)  # Synthetic inputs exercising the strict parser.
    data["schema"] = chain.SCHEMA_V3
    for index, (name, record) in enumerate(data["records"].items(), 1):
        trial = data["capture"]["trials"][name]
        rows = {r["seq"]: r for r in trial["streams"][0]["events"]}
        for i, frame in enumerate(record["http"]["frames"]):
            _, seq, *_ = http.HEADER.unpack(bytes.fromhex(frame["frame_hex"]))
            row = rows[seq]
            if row.pop("synthetic_pool", False):
                _both(record, i, endpoint=5)
            elif row["kind"] == "runner" and row["weight"] == 40:
                _both(record, i, kind=5)
        _final_reads(trial, record, extra_reads)
        start = data["capture"]["trials"][name]["stop_ns"]
        diag = record["meter"]["diagnostics"]
        record["timing"] = dict(
            schema="pair_basis_e4_timing_v1",
            clock="CLOCK_MONOTONIC",
            boot_domain=diag["boot_domain"],
            runner_epoch_digest=diag["runner_epoch_digest"],
            invocation_digest=f"{index:064x}",
            signal_name="SIGTERM",
            before_ns=start,
            after_ns=start + 1,
            delivered=True,
        )
    return data


def _clean_received(record, received):
    side = record["orders"]
    mark = side["frames"][-1]
    assert orders.MARK.unpack(bytes.fromhex(mark["frame_hex"]))[2] == 2
    mark["received_ns"] = received
    side["end_ns"] = received + 1


def _set_exit(record, exited):
    # Preserve the original microsecond resolution and move the producer's
    # final counter before process exit without changing its sequence.
    assert exited % 1000 == 0
    record["journal"]["exit_ns"] = exited
    record["meter"]["diagnostics"]["runner_exit_ns"] = exited
    for frame in record["meter"]["boundaries"]:
        magic, phase, _, seq, failures, pending = meter.BOUNDARY.unpack(bytes.fromhex(frame["frame_hex"]))
        if frame["source"] == 0 and phase == 2:
            blob = meter.BOUNDARY.pack(magic, phase, exited - 1000, seq, failures, pending)
            frame.update(frame_hex=blob.hex(), received_ns=exited - 900)
            break
    else:
        raise AssertionError("synthetic runner has no final counter")


class TimingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.seed = timed_bundle()
        cls.start = cls.seed["capture"]["trials"]["normal"]["stop_ns"]

    def check_normal(self, result, expected):
        self.assertEqual("normal" in result["consistent_cases"], expected, result["coverage_gaps"]["normal"])
        self.assertFalse(result["live_authorized"] or result["provenance_verified"])
        if not expected:
            self.assertEqual(result["status"], "INCOMPLETE_EVIDENCE")

    def test_arcus_final_read_cannot_be_a_lookup_or_pool_probe(self):
        for schema in (chain.SCHEMA, chain.SCHEMA_V2, chain.SCHEMA_V3):
            for endpoint in (2, 5):
                with self.subTest(schema=schema, endpoint=endpoint):
                    data = copy.deepcopy(self.seed)
                    data["schema"] = schema
                    record = data["records"]["normal"]
                    _both(record, -2, endpoint=endpoint)
                    if schema != chain.SCHEMA_V3:
                        del record["timing"]
                    if schema == chain.SCHEMA:
                        del record["witness"]
                    self.check_normal(chain.audit(data), False)

    def test_only_complete_get_can_establish_direct_fill_or_final_snapshot(self):
        # The first receipt, pre-cancel list, summary, positions and new list
        # each need a full JSON response. Both channels agree on status.
        for index in (2, -4, -3, -2, -1):
            for status in (201, 202, 203, 204, 205, 206, 207, 226, 299, 300, 302, 304, 308, 404):
                with self.subTest(index=index, status=status):
                    data = copy.deepcopy(self.seed)
                    _both(data["records"]["normal"], index, status=status)
                    report = chain.audit(data)
                    self.check_normal(report, False)
                    if index == 2:
                        self.assertIn("unverified_direct_arcus_terminal", report["coverage_gaps"]["normal"])
        # A 202 placement followed by a successful bound receipt is supported.
        data = copy.deepcopy(self.seed)
        _both(data["records"]["normal"], 1, status=202)
        self.check_normal(chain.audit(data), True)

    def test_legacy_partial_get_is_not_a_verification(self):
        for schema in (chain.SCHEMA, chain.SCHEMA_V2):
            with self.subTest(schema=schema):
                data = copy.deepcopy(self.seed)
                data["schema"] = schema
                record = data["records"]["normal"]
                del record["timing"]
                _both(record, -1, status=206)
                if schema == chain.SCHEMA:
                    del record["witness"]
                self.check_normal(chain.audit(data), False)

    def test_timed_arcus_final_reads_need_summary_positions_and_new_listing(self):
        for extras in ((), (2,), (40,), (2, 2), (40, 40)):
            with self.subTest(extras=extras):
                data = timed_bundle(extras)
                report = chain.audit(data)
                self.check_normal(report, False)
                self.assertIn("missing_arcus_final_reads", report["coverage_gaps"]["normal"])
                for schema in (chain.SCHEMA, chain.SCHEMA_V2):
                    legacy = copy.deepcopy(data)
                    legacy["schema"] = schema
                    for record in legacy["records"].values():
                        del record["timing"]
                    self.check_normal(chain.audit(legacy), True)
        for extras in ((40, 2), (2, 2, 40), (40, 40, 2)):
            self.check_normal(chain.audit(timed_bundle(extras)), True)

    def _final_cancel_action(self, code, units):
        data = copy.deepcopy(self.seed)
        trial = data["capture"]["trials"]["normal"]
        record = data["records"]["normal"]
        row, = (e for e in trial["streams"][0]["events"] if e["kind"] == "final_cancel" and e["venue"] == "arcus")
        row.update(weight=0, pool_units=units)
        trial["arcus_subaccount_pools"]["cancel"] = dict(
            trial["arcus_subaccount_pools"]["order"], limit=1_000, initial_available=1_000
        )
        seq, ns = row["seq"], row["ns"]
        attempt, = (f for f in record["meter"]["window"]["frames"]
                    if f["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(f["frame_hex"]))[1] == seq)
        attempt["frame_hex"] = wire.FRAME.pack(b"AE41", seq, ns, code, 0).hex()
        for channel, layout, values in (
            ("http", http.HEADER, (b"AE46", seq, ns, ns + 1, code, 4, 200)),
            ("witness", witness.HEADER, (b"AE47", seq, ns, ns + 1, 0, code, 2, 4, 0, 255, 255, 200)),
        ):
            stamp, = (f for f in record[channel]["frames"] if layout.unpack(bytes.fromhex(f["frame_hex"]))[1] == seq)
            stamp["frame_hex"] = layout.pack(*values).hex()
        return data

    def test_observed_final_cancel_all_cannot_assume_its_cancel_pool_cost(self):
        data = self._final_cancel_action(14, 1_000)
        for schema in (chain.SCHEMA_V3, chain.SCHEMA_V2, chain.SCHEMA):
            data["schema"] = schema
            report = chain.audit(data)
            self.check_normal(report, False)
            self.assertIn("unverified_arcus_cancel_all_charge", report["coverage_gaps"]["normal"])
            if schema == chain.SCHEMA_V3:
                self.assertIn("missing_arcus_final_reads", report["coverage_gaps"]["normal"])

    def test_final_cancel_action_cannot_stand_in_for_its_listing(self):
        data = self._final_cancel_action(13, 1)
        record = data["records"]["normal"]
        report = chain.audit(data)
        self.check_normal(report, False)
        self.assertEqual(report["coverage_gaps"]["normal"], ["missing_arcus_final_reads"])
        data["schema"] = chain.SCHEMA_V2
        for status in (200, 202, 206, 302):
            with self.subTest(status=status):
                _both(record, -4, status=status)
                self.check_normal(chain.audit(data), status in (200, 202))

    def test_legacy_supplied_http_requires_all_final_reads(self):
        data = copy.deepcopy(self.seed)
        data["schema"] = chain.SCHEMA
        record = data["records"]["normal"]
        del record["witness"], record["timing"]
        self.check_normal(chain.audit(data), True)
        record["http"]["frames"].pop()
        self.check_normal(chain.audit(data), False)

    def test_strict_final_reads_cannot_borrow_a_runner_read_or_missing_header(self):
        for change in ("mislabel", "missing_http", "missing_witness"):
            with self.subTest(change=change):
                data = copy.deepcopy(self.seed)
                if change == "mislabel":
                    row = data["capture"]["trials"]["normal"]["streams"][0]["events"][-2]
                    row["kind"] = "runner"
                else:
                    data["records"]["normal"][change.removeprefix("missing_")]["frames"].pop()
                self.check_normal(chain.audit(data), False)

    def test_first_handler_can_precede_sender_return(self):
        for signal, delay in (("SIGINT", 0), ("SIGTERM", 1), ("SIGINT", 250_000)):
            with self.subTest(signal=signal, delay=delay):
                data = copy.deepcopy(self.seed)
                rec = data["records"]["normal"]
                self.assertEqual(rec["orders"]["frames"][0]["received_ns"], self.start)
                rec["timing"].update(signal_name=signal, after_ns=self.start + delay)
                result = chain.audit(data)
                self.check_normal(result, True)
                self.assertNotIn("rate_limit", result["consistent_cases"])

    def test_missing_or_malformed_sender_record(self):
        end = self.seed["records"]["normal"]["orders"]["frames"][-1]["received_ns"]
        for change in (
            None, dict(schema="unknown"), dict(clock="CLOCK_REALTIME"), dict(boot_domain="b" * 64),
            dict(runner_epoch_digest="c" * 64), dict(invocation_digest="F" * 64),
            dict(invocation_digest="0" * 63), dict(invocation_digest=1), dict(signal_name="SIGUSR1"),
            dict(signal_name="SIGKILL"), dict(signal_name=15), dict(delivered=1), dict(delivered=False),
            dict(before_ns=self.start - 1), dict(before_ns=self.start + 1), dict(after_ns=self.start - 1),
            dict(after_ns=end + 1), dict(after_ns=True), dict(unrecognized=True),
        ):
            with self.subTest(change=change):
                data = copy.deepcopy(self.seed)
                rec = data["records"]["normal"]
                if change is None:
                    del rec["timing"]
                else:
                    rec["timing"].update(change)
                self.check_normal(chain.audit(data), False)
        for key in self.seed["records"]["normal"]["timing"]:
            with self.subTest(omitted=key):
                data = copy.deepcopy(self.seed)
                del data["records"]["normal"]["timing"][key]
                self.check_normal(chain.audit(data), False)

    def test_invocation_reuse_invalidates_both_cases(self):
        data = copy.deepcopy(self.seed)
        records = data["records"]
        records["timeout"]["timing"]["invocation_digest"] = records["normal"]["timing"]["invocation_digest"]
        result = chain.audit(data)
        self.check_normal(result, False)
        self.assertNotIn("timeout", result["consistent_cases"])
        self.assertIn("lost_receipt", result["consistent_cases"])
        del records["timeout"]["orders"]
        self.check_normal(chain.audit(data), False)

    def test_application_clock_cannot_shorten_the_independent_completion_bound(self):
        for schema in (chain.SCHEMA_V2, chain.SCHEMA_V3):
            for delta in (-1, 0, 500_000_000):
                with self.subTest(schema=schema, delta=delta):
                    data = copy.deepcopy(self.seed)
                    data["schema"] = schema
                    if schema == chain.SCHEMA_V2:
                        for rec in data["records"].values():
                            del rec["timing"]
                    _clean_received(data["records"]["normal"], self.start + 40 * SECOND + delta)
                    self.check_normal(chain.audit(data), delta < 0)

    def test_systemd_exit_upper_bound_accounts_for_truncated_microseconds(self):
        # The same physical microsecond ends 1 ns before the first deadline,
        # exactly on the second, and after the third. No new clock rounding.
        for earlier in (0, 1, 2):
            with self.subTest(earlier=earlier):
                data = copy.deepcopy(self.seed)
                rec = data["records"]["normal"]
                data["capture"]["trials"]["normal"]["stop_ns"] -= earlier
                rec["timing"]["before_ns"] -= earlier
                rec["orders"]["start_ns"] -= earlier
                _clean_received(rec, self.start + 40 * SECOND + 500_000_000)
                _set_exit(rec, self.start + 40 * SECOND - 1000)
                self.check_normal(chain.audit(data), earlier == 0)

    def test_write_budget_uses_ae41_receipt_and_sender_lower_bound(self):
        for delta in (-1, 0):
            data = copy.deepcopy(self.seed)
            rec = data["records"]["normal"]
            rec["timing"]["after_ns"] += SECOND
            frames = rec["meter"]["window"]["frames"]
            last_order = next(
                frame for frame in reversed(frames)
                if frame["source"] == 0 and wire.FRAME.unpack(bytes.fromhex(frame["frame_hex"]))[3] in (2, 12)
            )
            last_order["received_ns"] = self.start + 30 * SECOND + delta
            self.check_normal(chain.audit(data), delta < 0)

    def test_private_archive_requires_real_timing_part(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()

            def write(name, value):
                path = root / name
                path.write_text(json.dumps(value))
                path.chmod(0o600)

            write("capture.json", self.seed["capture"])
            for name, record in self.seed["records"].items():
                for part, value in record.items():
                    write(f"{name}.{part}.json", value)
            self.check_normal(archive.review(root, require_timing=True), True)
            path = root / "normal.timing.json"
            path.unlink()
            report = archive.review(root, require_timing=True)
            self.assertIn("timing", report["missing_parts"]["normal"])
            self.check_normal(report, False)
            timing = self.seed["records"]["normal"]["timing"]
            write(path.name, dict(timing, delivered=False))
            self.check_normal(archive.review(root, require_timing=True), False)
            duplicate = self.seed["records"]["timeout"]["timing"]["invocation_digest"]
            write(path.name, dict(timing, invocation_digest=duplicate))
            report = archive.review(root, require_timing=True)
            self.check_normal(report, False)
            self.assertNotIn("timeout", report["consistent_cases"])
            path.unlink()
            path.symlink_to(root / "timeout.timing.json")
            with self.assertRaises(OSError):
                archive.review(root, require_timing=True)


if __name__ == "__main__":
    unittest.main()
