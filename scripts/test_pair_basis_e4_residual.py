"""Synthetic 38-file tail sessions and separate failed receiver prefixes."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pair_basis_e4_residual as residual
from test_pair_basis_e4_fence import _cut
from test_pair_basis_e4_journal import sample
from test_pair_basis_e4_timing import timed_bundle


def _reason(tag):
    return (f"primary_cancel_failed:shutdown leg omitted from sweep (arcus_fenced_pair_{tag}); "
            "primary_account_query_failed:shutdown leg omitted from sweep; hedge_residual_position:0.001")


def _fixture() -> tuple[dict, list]:
    config, slots = sample()
    for i, (_, rows) in enumerate(slots):
        if i < 15:
            rows[:] = [rows[0], rows[3], rows[4], rows[7], rows[8], rows[-1]]
        elif i == 15:
            rows[:] = [rows[0], rows[1], dict(rows[-1], event="shutdown_unverified", unresolved_count=1,
                                              reason="uncertain_shutdown_dispatch; unresolved_journal_intents:1")]
        else:
            rows[:] = [rows[0], dict(rows[-1], event="shutdown_unverified", unresolved_count=0,
                                     reason=_reason("unchanged"))]
    return config, slots


class ResidualTests(unittest.TestCase):
    def setUp(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        self.directory = Path(td.name).resolve()
        self.config = self.directory / "example.toml"

    def write(self, config, slots):
        lines = [f"portfolio_id = {json.dumps(config['portfolio_id'])}", '[base.primary]', 'venue = "arcus"',
                 '[base.hedge]', 'venue = "trade_xyz"']
        for pair in config["pairs"]:
            lines.extend(["[[pairs]]", *(f"{k} = {json.dumps(v)}" for k, v in pair.items())])
        self.config.write_text("\n".join(lines) + "\n")
        for name, rows in slots:
            path = self.directory / (name + ".journal.jsonl")
            path.write_text("".join(json.dumps(row) + "\n" for row in rows))

    def check(self, archive=None):
        report = residual.review(self.directory, self.config, archive)
        self.assertEqual(report["status"], "INCOMPLETE_EVIDENCE")
        for key in ("live_authorized", "flat_verified", "provenance_verified", "sources_linked"):
            self.assertFalse(report[key])
        for secret in ("anon_", "xyz:", "pb-", "0.001", "journal_ns", "scope", str(self.directory)):
            self.assertNotIn(secret, json.dumps(report))
        return report

    def test_untouched_slots_are_never_counted_as_flat(self):
        self.write(*_fixture())
        out = self.check()["journals"]
        self.assertEqual(out["status"], "UNVERIFIED_JOURNAL_SUMMARY")
        self.assertEqual((out["clean_markers"], out["failed_markers"], out["reported_unresolved"]), (15, 23, 1))
        self.assertEqual(out["unverified_categories"]["unchanged"], 22)
        self.assertEqual(out["sessions_with_shutdown_intent"], 16)

    def test_each_reason_and_earlier_non_shutdown_work(self):
        cfg, slots = _fixture()
        for i, tag in enumerate(residual.TAGS):
            slots[16 + i][1][-1]["reason"] = _reason(tag)
        slots[17][1][-1]["reason"] = _reason("changed").split("; hedge_residual")[0]
        slots[19][1][-1]["reason"] = _reason("unknown").replace(
            "hedge_residual_position:0.001", "hedge_account_query_failed:private"
        )
        old = sample()[1][16][1][3:5]
        for event in old:
            event["client_id"] = event["client_id"].replace("ps", "px")
        slots[16][1][1:1] = old
        self.write(cfg, slots)
        self.assertEqual(self.check()["journals"]["unverified_categories"],
                         dict(unchanged=19, changed=1, imbalanced=1, unknown=1))

    def test_reject_bad_binding_epoch_duplicate_or_dispatched_slot(self):
        for mode in ("session", "venue", "epoch", "early", "duplicate", "pair", "written", "duplicate_tail",
                     "restart", "role", "malformed", "unresolved", "prefix", "unmatched", "clean"):
            with self.subTest(mode=mode):
                cfg, slots = _fixture()
                rows = slots[16][1]
                if mode == "session":
                    rows[0]["symbol"] = "different"
                if mode == "venue":
                    rows[0]["venue"] = slots[17][1][0]["venue"]
                if mode == "epoch":
                    rows[-1]["session_epoch"] -= 1
                if mode == "early":
                    rows[-1]["journal_ns"] = 1
                if mode == "duplicate":
                    cfg["pairs"][0] = cfg["pairs"][1]
                if mode == "pair":
                    cfg["pairs"][16]["hedge_market"] += "x"
                if mode == "written":
                    rows[1:1] = sample()[1][16][1][3:5]
                if mode == "duplicate_tail":
                    rows.append(dict(rows[-1]))
                if mode == "restart":
                    rows.append(dict(rows[0], session_epoch=30))
                if mode == "role":
                    rows[-1]["reason"] = _reason("unchanged").replace("primary_cancel", "hedge_cancel")
                if mode == "malformed":
                    rows[-1]["reason"] = _reason("unknown_else")
                if mode == "unresolved":
                    rows[-1]["unresolved_count"] = 1
                if mode == "prefix":
                    rows[-1]["reason"] = "unrelated " + _reason("unchanged")
                if mode == "unmatched":
                    rows[-1]["reason"] = _reason("unchanged").split("; hedge_residual")[0]
                if mode == "clean":
                    rows[-1]["event"] = "clean_shutdown"
                self.write(cfg, slots)
                self.assertEqual(self.check()["journals"], {"status": "unavailable"})

    def test_no_scope_does_not_grant_a_category(self):
        cfg, slots = _fixture()
        slots[15][1].pop(1)
        slots[15][1][-1].update(unresolved_count=0, reason="not observed")
        self.write(cfg, slots)
        report = self.check()["journals"]
        self.assertEqual(report["unbound_sessions"], 23)
        self.assertEqual(sum(report["unverified_categories"].values()), 0)

    def test_no_cross_source_attribution_even_when_counts_happen_to_match(self):
        self.write(*_fixture())
        raw = self.directory / "receiver"
        raw.mkdir(mode=0o700)
        for slot in (15, 18):
            failed = _cut(timed_bundle()["records"]["normal"], slot)
            for name, value in failed.items():
                path = raw / f"rate_limit.{name}.json"
                path.write_text(json.dumps(value))
                path.chmod(0o600)
            report = self.check(raw)
            self.assertEqual(report["receiver_prefix"]["other_arcus_slots_blocked"], 37 - slot)
            self.assertEqual(report["journals"]["unverified_categories"]["unchanged"], 22)
        (raw / "rate_limit.http.json").unlink()
        self.assertEqual(self.check(raw)["receiver_prefix"]["status"], "unavailable")

    def test_files_are_rechecked_and_missing_or_truncated_data_is_unavailable(self):
        self.write(*_fixture())
        original = residual._summarize
        target = self.directory / "anon_16.journal.jsonl"

        def change(*args):
            result = original(*args)
            target.write_bytes(target.read_bytes()[:-1])
            return result

        with patch.object(residual, "_summarize", side_effect=change):
            self.assertEqual(self.check()["journals"]["status"], "unavailable")
        self.assertEqual(self.check()["journals"]["status"], "unavailable")
        target.unlink()
        cmd = [sys.executable, "-BS", residual.__file__, "--journal-dir", str(self.directory),
               "--portfolio", str(self.config)]
        result = subprocess.run(cmd, text=True, capture_output=True)
        self.assertFalse(result.stderr)
        self.assertEqual(result.returncode, 2)
        self.assertNotIn(str(self.directory), result.stdout)
        self.assertEqual(json.loads(result.stdout)["journals"]["status"], "unavailable")


if __name__ == "__main__":
    unittest.main()
