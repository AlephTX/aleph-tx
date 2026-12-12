#!/usr/bin/env python3
"""Hermetic unit tests for `deploy/oasis/preflight_node.py` (ARCH-05)."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import preflight_node  # noqa: E402


class PreflightNodeTest(unittest.TestCase):
    def _build_clean_fixture(self, root: Path) -> tuple[Path, Path, Path]:
        etc = root / "etc"
        sysd = root / "systemd"
        var_lib = root / "var_lib"
        mu_dir = var_lib / "arcus_core_mu"
        nvda_dir = var_lib / "xyz_lighter_nvda"
        quota_dir = var_lib / "shared_lighter_quota"
        port_dir = var_lib / "shared_portfolio"
        for d in (etc, sysd, mu_dir, nvda_dir, quota_dir, port_dir):
            d.mkdir(parents=True, exist_ok=True)

        (etc / "feeder.toml").write_text(
            """
[symbols]
MU = 1006
NVDA = 1003

[lighter]
feeder_enabled = true
feeder_symbols = { NVDA = "110" }
feeder_public_symbols = { MU = "164" }

[tradexyz]
feeder_enabled = true
feeder_fast_book = true
feeder_symbols = { NVDA = "xyz:NVDA" }

[arcus]
feeder_enabled = true
feeder_symbols = { MU = "MU-USD" }
""".lstrip(),
            encoding="utf-8",
        )

        (etc / "arcus_core_mu.env").write_text(
            "\n".join([
                "LIGHTER_ACCOUNT_INDEX=999001",
                "LIGHTER_API_KEY_INDEX=6",
                "LIGHTER_PRIVATE_KEY=0xSECRET_MU_KEY_DO_NOT_LEAK",
            ])
            + "\n",
            encoding="utf-8",
        )
        (etc / "xyz_lighter_nvda.env").write_text(
            "\n".join([
                "LIGHTER_ACCOUNT_INDEX=999001",
                "LIGHTER_API_KEY_INDEX=4",
                "LIGHTER_PRIVATE_KEY=0xSECRET_NVDA_MAKER_KEY",
                "LIGHTER_CANCEL_API_KEY_INDEX=5",
                "LIGHTER_CANCEL_PRIVATE_KEY=0xSECRET_NVDA_CANCEL_KEY",
            ])
            + "\n",
            encoding="utf-8",
        )

        (etc / "arcus_core_mu_20.toml").write_text(
            f"""
lighter_domain = "core"
symbol = "MU"
arcus_symbol = "MU-USD"
lighter_rh_market_id = 164
symbol_id = 1006
dry_run = false
live_enabled = true
shm_enabled = true
journal_path = "{mu_dir}/journal.ndjson"
daily_loss_state_path = "{mu_dir}/daily_loss.json"
rh_shared_quota_dir = "{quota_dir}"
""".lstrip(),
            encoding="utf-8",
        )
        (etc / "xyz_lighter_nvda_20.toml").write_text(
            f"""
hl_dex = "xyz"
hl_coin = "xyz:NVDA"
lighter_market_id = 110
lighter_symbol = "NVDA"
dry_run = true
live_enabled = false
journal_path = "{nvda_dir}/journal.ndjson"
daily_loss_state_path = "{nvda_dir}/daily_loss.json"
is_telemetry_path = "{nvda_dir}/is_telemetry.ndjson"

[lighter_budget]
shared_quota_dir = "{quota_dir}"

[portfolio_cap]
ledger_path = "{port_dir}/shared_portfolio_gross.json"

[shm_book_feed]
enabled = true
symbol_id = 1003
entropy_exchange_id = 10
lighter_exchange_id = 2
""".lstrip(),
            encoding="utf-8",
        )

        (sysd / "aleph-tx-arcus-core-mu.service").write_text(
            f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={mu_dir} {quota_dir}
ExecStartPre=/opt/aleph-tx/current/bin/arcus_rh_turnover --check {etc}/arcus_core_mu_20.toml
ExecStart=/opt/aleph-tx/current/bin/arcus_rh_turnover --canary {etc}/arcus_core_mu_20.toml --env {etc}/arcus_core_mu.env
""".lstrip(),
            encoding="utf-8",
        )
        (sysd / "aleph-tx-xyz-lighter.service").write_text(
            f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={nvda_dir} {quota_dir} {port_dir}
ExecStartPre=/opt/aleph-tx/current/bin/entropy_lighter_basis --check {etc}/xyz_lighter_nvda_20.toml
ExecStart=/opt/aleph-tx/current/bin/entropy_lighter_basis \\
  --canary {etc}/xyz_lighter_nvda_20.toml --env {etc}/xyz_lighter_nvda.env
""".lstrip(),
            encoding="utf-8",
        )
        return etc, sysd, var_lib

    def test_clean_fixture_passes_and_redacts_identifiers(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep["passed"], rep["violations"])
            serialized = json.dumps(rep)
            self.assertNotIn("999001", serialized)
            self.assertNotIn("SECRET_", serialized)

    def test_cross_file_slot_collision_caught_and_redacted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "xyz_lighter_nvda.env").write_text(
                "\n".join([
                    "LIGHTER_ACCOUNT_INDEX=999001",
                    "LIGHTER_API_KEY_INDEX=4",
                    "LIGHTER_TAKER_API_KEY_INDEX=6",
                    "LIGHTER_TAKER_PRIVATE_KEY=0xCOLLIDING_KEY",
                ])
                + "\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("cross_file_slot_collision", codes)
            serialized = json.dumps(rep)
            self.assertNotIn("999001", serialized)
            self.assertNotIn("0xCOLLIDING_KEY", serialized)

    def test_intra_file_duplicate_slot_caught(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "arcus_core_mu.env").write_text(
                "export LIGHTER_ACCOUNT_INDEX=999001 # acct\n"
                "LIGHTER_API_KEY_INDEX=6\n"
                "LIGHTER_CANCEL_API_KEY_INDEX=6 # duplicate\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("duplicate_slot_within_file", codes)
            self.assertNotIn("cross_file_slot_collision", codes)

    def test_unwritable_parent_dir_and_missing_readwrite_paths_detected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc, sysd, var_lib = self._build_clean_fixture(root)
            port_dir = var_lib / "shared_portfolio"
            # Replace ReadWritePaths on xyz-lighter to drop shared_portfolio and verify strict systemd catch.
            (sysd / "aleph-tx-xyz-lighter.service").write_text(
                f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={var_lib / "xyz_lighter_nvda"} {var_lib / "shared_lighter_quota"}
ExecStart=/opt/aleph-tx/current/bin/entropy_lighter_basis --canary {etc}/xyz_lighter_nvda_20.toml
""".lstrip(),
                encoding="utf-8",
            )
            # Also make port_dir read-only (non-root uid check via chmod 0555 when running as non-root).
            os.chmod(port_dir, stat.S_IRUSR | stat.S_IXUSR)
            try:
                rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            finally:
                os.chmod(port_dir, stat.S_IRWXU)
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("dir_outside_systemd_read_write_paths", codes)
            if os.geteuid() != 0:
                self.assertIn("dir_not_writable_by_service_user", codes)

    def test_feeder_alignment_and_mode_coherence_failures(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "feeder.toml").write_text(
                """
[symbols]
NVDA = 1003

[lighter]
feeder_enabled = true
feeder_symbols = { NVDA = "110" }

[tradexyz]
feeder_enabled = true
feeder_fast_book = false
feeder_symbols = { NVDA = "xyz:NVDA" }
""".lstrip(),
                encoding="utf-8",
            )
            mu_toml = etc / "arcus_core_mu_20.toml"
            mu_toml.write_text(
                mu_toml.read_text(encoding="utf-8").replace("dry_run = false", "dry_run = true"),
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("contradictory_dry_run_and_live_enabled", codes)
            self.assertIn("feeder_fast_book_not_enabled", codes)
            self.assertIn("symbol_id_mismatch", codes)
            self.assertIn("missing_lighter_feeder_market", codes)

    def test_multiline_systemd_continuations_unknown_user_and_missing_toml(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            # Verify multiline backslash continuation in ExecStart and `-` prefix in ReadWritePaths.
            info = preflight_node.parse_systemd_service(sysd / "aleph-tx-xyz-lighter.service")
            self.assertEqual(len(info["env_refs"]), 1)
            self.assertEqual(len(info["toml_refs"]), 1)

            # Inject `-` modifier on ReadWritePaths, unknown service user, and missing referenced TOML.
            (sysd / "aleph-tx-arcus-core-mu.service").write_text(
                f"""
[Service]
User=nonexistent_trader_99999
Group=nonexistent_group_99999
ProtectSystem=strict
ReadWritePaths=-{var_lib / "arcus_core_mu"} \\
  +{var_lib / "shared_lighter_quota"}
ExecStart=/opt/aleph-tx/current/bin/arcus_rh_turnover --canary \\
  {etc}/arcus_core_mu_20.toml \\
  --env {etc}/arcus_core_mu.env
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-ghost.service").write_text(
                f"[Service]\nExecStart=/opt/aleph-tx/current/bin/x --canary {etc}/missing.toml\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("unknown_service_user", codes)
            self.assertIn("missing_strategy_toml", codes)

    def test_dormant_condition_path_unit_skipped_while_half_configured_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (sysd / "aleph-tx-live.service").write_text(
                f"""
[Unit]
ConditionPathExists=|{etc}/live.toml
ConditionPathExists={etc}/live.env

[Service]
ExecStart=/opt/aleph-tx/current/bin/lighter_inventory_mm --live {etc}/live.toml
""".lstrip(),
                encoding="utf-8",
            )
            rep_dormant = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_dormant["passed"], rep_dormant["violations"])
            self.assertEqual(rep_dormant["scanned"]["dormant_units"], ["aleph-tx-live.service"])

            # Once one ConditionPathExists (.env) exists while .toml is missing, report missing_strategy_toml.
            (etc / "live.env").write_text("LIGHTER_ACCOUNT_INDEX=111222\n", encoding="utf-8")
            rep_half = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_half["passed"])
            self.assertIn("missing_strategy_toml", {v["code"] for v in rep_half["violations"]})

    def test_relative_etc_dir_normalization(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            rel_etc = Path(os.path.relpath(etc, Path.cwd()))
            rep = preflight_node.run_preflight_node(
                etc_dir=rel_etc, systemd_dir=sysd, var_lib_root=var_lib
            )
            self.assertTrue(rep["passed"], rep["violations"])

    def test_cli_isolated_stdlib_invocation(self) -> None:
        script = Path(__file__).resolve().parent / "preflight_node.py"
        proc_help = subprocess.run(
            [sys.executable, "-E", "-S", "-B", str(script), "--help"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc_help.returncode, 0, proc_help.stderr)

        with tempfile.TemporaryDirectory() as td:
            etc, sysd, _ = self._build_clean_fixture(Path(td))
            cmd = [
                sys.executable, "-E", "-S", "-B", str(script),
                "--check", "--etc-dir", str(etc), "--systemd-dir", str(sysd),
            ]
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            parsed = json.loads(proc.stdout)
            self.assertTrue(parsed["passed"])

    def test_advisory_warnings_cover_webhook_and_session_bands_without_leaking_url(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            rep_warn = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_warn["passed"])
            warn_codes = {w["code"] for w in rep_warn["warnings"]}
            self.assertEqual(warn_codes, {"monitor_webhook_unset", "session_bands_disabled_for_rwa"})

            secret_url = "https://hooks.example.invalid/services/SECRET_TOKEN_XYZ"
            (etc / "monitor.env").write_text(
                f"ALEPH_MONITOR_ALERT_WEBHOOK={secret_url}\n",
                encoding="utf-8",
            )
            nvda = etc / "xyz_lighter_nvda_20.toml"
            nvda.write_text(
                nvda.read_text(encoding="utf-8") + "\n[session_bands]\nenabled = true\n",
                encoding="utf-8",
            )
            rep_clean = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_clean["passed"])
            self.assertEqual(rep_clean["warnings"], [])
            self.assertEqual(rep_clean["warning_count"], 0)
            self.assertNotIn(secret_url, json.dumps(rep_clean))

    def test_cross_file_hl_agent_key_collision_caught_and_redacted(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            shared_key = "0xAbCdEf0123456789" * 4
            other_key = "0x9999888877776666" * 4
            # Colliding key without Lighter slots on second file & stripped 0x/case variant.
            (etc / "xyz_lighter_nvda.env").write_text(
                (etc / "xyz_lighter_nvda.env").read_text(encoding="utf-8")
                + f"HYPERLIQUID_AGENT_PRIVATE_KEY={shared_key}\n",
                encoding="utf-8",
            )
            (etc / "xyz_lighter_meta.env").write_text(
                f"HYPERLIQUID_AGENT_PRIVATE_KEY={shared_key[2:].upper()}\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("cross_file_hl_agent_collision", codes)
            serialized = json.dumps(rep)
            self.assertNotIn(shared_key[2:].lower(), serialized.lower())

            # Unique HL agent keys pass cleanly.
            (etc / "xyz_lighter_meta.env").write_text(
                f"HYPERLIQUID_AGENT_PRIVATE_KEY={other_key}\n",
                encoding="utf-8",
            )
            rep_ok = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_ok["passed"], rep_ok["violations"])

    def test_multi_arm_track3_feeder_alignment_passes_when_complete(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "feeder.toml").write_text(
                """
[symbols]
AMZN = 1007
MU = 1006
NVDA = 1003

[lighter]
feeder_enabled = true
feeder_symbols = { AMZN = "11", NVDA = "110" }
feeder_public_symbols = { MU = "164" }

[lighter_robinhood]
feeder_enabled = true
feeder_symbols = { AMZN = "11" }

[tradexyz]
feeder_enabled = true
feeder_fast_book = true
feeder_symbols = { AMZN = "xyz:AMZN", NVDA = "xyz:NVDA" }

[arcus]
feeder_enabled = true
feeder_symbols = { AMZN = "AMZN-USD", MU = "MU-USD" }
""".lstrip(),
                encoding="utf-8",
            )
            (etc / "track03_shadow.toml").write_text(
                f"""
dry_run = true
live_enabled = false
journal_path = "{var_lib}/track03/journal.ndjson"
daily_loss_state_path = "{var_lib}/track03/daily_loss.json"

[[arms]]
symbol = "AMZN"
symbol_id = 1007
target_exchange_id = 8
ref_exchange_ids = [2, 7, 10]
""".lstrip(),
                encoding="utf-8",
            )
            (var_lib / "track03").mkdir(parents=True, exist_ok=True)
            (sysd / "aleph-tx-track03-shadow.service").write_text(
                f"[Service]\nProtectSystem=strict\nReadWritePaths={var_lib}/track03\n"
                "ExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow --track 3 "
                f"--config {etc}/track03_shadow.toml\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep["passed"], rep["violations"])
            self.assertIn("track03_shadow.toml", rep["scanned"]["strategy_tomls"])

    def test_multi_arm_track3_feeder_alignment_catches_missing_ref_and_disabled_exch(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "feeder.toml").write_text(
                """
[symbols]
AMZN = 1007
MU = 1006
NVDA = 1003

[lighter]
feeder_enabled = true
feeder_symbols = { NVDA = "110" }
feeder_public_symbols = { MU = "164" }

[lighter_robinhood]
feeder_enabled = true
feeder_symbols = {}

[tradexyz]
feeder_enabled = false
feeder_fast_book = true
feeder_symbols = { AMZN = "xyz:AMZN", NVDA = "xyz:NVDA" }

[arcus]
feeder_enabled = true
feeder_symbols = { MU = "MU-USD" }
""".lstrip(),
                encoding="utf-8",
            )
            (etc / "track03_shadow.toml").write_text(
                """
dry_run = true
live_enabled = false

[[arms]]
symbol = "AMZN"
symbol_id = 9999
target_exchange_id = 8
ref_exchange_ids = [2, 7, 10, 99]
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-track03-shadow.service").write_text(
                "[Service]\nExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow "
                f"--track 3 --config {etc}/track03_shadow.toml\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("symbol_id_mismatch", codes)
            self.assertIn("missing_arm_feeder_symbol", codes)
            self.assertIn("arm_exchange_feeder_disabled", codes)
            self.assertIn("unknown_arm_exchange_id", codes)

    def test_multi_arm_malformed_fields_and_target_fast_book_enforced(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "feeder.toml").write_text(
                """
[symbols]
MU = 1006
NVDA = 1003

[lighter]
feeder_enabled = true
feeder_symbols = { NVDA = "110" }
feeder_public_symbols = { MU = "164" }

[tradexyz]
feeder_enabled = true
feeder_fast_book = false
feeder_symbols = { NVDA = "xyz:NVDA" }

[arcus]
feeder_enabled = true
feeder_symbols = { MU = "MU-USD" }
""".lstrip(),
                encoding="utf-8",
            )
            (etc / "track03_bad.toml").write_text(
                """
dry_run = true
live_enabled = false

[[arms]]
symbol = "NVDA"
symbol_id = true
target_exchange_id = 10
ref_exchange_ids = 2

[[arms]]
ref_exchange_ids = [2]
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-track03-bad.service").write_text(
                "[Service]\nExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow "
                f"--track 3 --config {etc}/track03_bad.toml\n",
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            codes = {v["code"] for v in rep["violations"]}
            self.assertIn("symbol_id_mismatch", codes)
            self.assertIn("malformed_arm_field", codes)
            self.assertIn("missing_arm_field", codes)
            fast_book_v = [
                v
                for v in rep["violations"]
                if v["code"] == "feeder_fast_book_not_enabled" and v.get("file") == "track03_bad.toml"
            ]
            self.assertEqual([v["symbol"] for v in fast_book_v], ["NVDA"])

    def test_systemd_dropin_overrides_merge_and_reset_readwrite_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            nvda_dir = var_lib / "xyz_lighter_nvda"
            quota_dir = var_lib / "shared_lighter_quota"
            port_dir = var_lib / "shared_portfolio"

            # Base unit omits shared_portfolio from ReadWritePaths, drop-in appends it.
            (sysd / "aleph-tx-xyz-lighter.service").write_text(
                f"[Service]\nProtectSystem=strict\nReadWritePaths={nvda_dir} {quota_dir}\n"
                f"ExecStart=/opt/aleph-tx/current/bin/entropy_lighter_basis --canary {etc}/xyz_lighter_nvda_20.toml\n",
                encoding="utf-8",
            )
            dropin_dir = sysd / "aleph-tx-xyz-lighter.service.d"
            dropin_dir.mkdir(parents=True, exist_ok=True)
            (dropin_dir / "10-portfolio.conf").write_text(
                f"[Service]\nReadWritePaths={port_dir}\n",
                encoding="utf-8",
            )
            rep_ok = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_ok["passed"], rep_ok["violations"])

            # Explicit empty reset (`ReadWritePaths=`) in a later drop-in clears inherited paths.
            (dropin_dir / "20-reset.conf").write_text(
                f"[Service]\nReadWritePaths=\nReadWritePaths={nvda_dir} {quota_dir}\n",
                encoding="utf-8",
            )
            rep_reset = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_reset["passed"])
            self.assertIn("dir_outside_systemd_read_write_paths", {v["code"] for v in rep_reset["violations"]})

    def test_masked_and_dangling_systemd_unit_symlinks_handled_safely(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            # Masked unit symlink to /dev/null with a leftover drop-in must stay dormant, never parsed.
            masked = sysd / "aleph-tx-masked.service"
            masked.symlink_to("/dev/null")
            masked_dropin = sysd / "aleph-tx-masked.service.d"
            masked_dropin.mkdir(parents=True, exist_ok=True)
            (masked_dropin / "99-override.conf").write_text(
                f"[Service]\nExecStart=/opt/aleph-tx/current/bin/x --canary {etc}/missing.toml\n",
                encoding="utf-8",
            )
            rep_masked = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_masked["passed"], rep_masked["violations"])
            self.assertIn("aleph-tx-masked.service", rep_masked["scanned"]["dormant_units"])

            # Dangling unit symlink reports structured violation rather than crashing.
            dangling = sysd / "aleph-tx-dangling.service"
            dangling.symlink_to(Path(td) / "nonexistent.service")
            rep_bad = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_bad["passed"])
            self.assertIn("broken_systemd_unit_symlink", {v["code"] for v in rep_bad["violations"]})

    def test_arcus_lighter_hl_dex_arcus_feeder_alignment(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            quota_dir = var_lib / "shared_lighter_quota"
            port_dir = var_lib / "shared_portfolio"
            arcus_lt_dir = var_lib / "arcus_lighter_mu"
            port_dir.mkdir(parents=True, exist_ok=True)
            arcus_lt_dir.mkdir(parents=True, exist_ok=True)
            cfg_path = etc / "arcus_lighter_mu_20.toml"
            cfg_path.write_text(
                f"""
hl_dex = "arcus"
hl_coin = "MU-USD"
lighter_market_id = 164
lighter_symbol = "MU"
dry_run = false
live_enabled = true
journal_path = "{arcus_lt_dir}/journal.ndjson"
daily_loss_state_path = "{arcus_lt_dir}/daily_loss.json"
is_telemetry_path = "{arcus_lt_dir}/is.ndjson"

[shm_book_feed]
enabled = true
symbol_id = 1006
entropy_exchange_id = 7
lighter_exchange_id = 2

[lighter_budget]
shared_quota_dir = "{quota_dir}"

[portfolio_cap]
ledger_path = "{port_dir}/shared.json"
max_gross_notional_usd = 500.0
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-arcus-core-mu.service").write_text(
                f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={arcus_lt_dir} {quota_dir} {port_dir}
ExecStartPre=/opt/aleph-tx/current/bin/arcus_lighter_basis --check {cfg_path}
ExecStart=/opt/aleph-tx/current/bin/arcus_lighter_basis --canary {cfg_path} --env {etc}/arcus_core_mu.env
""".lstrip(),
                encoding="utf-8",
            )
            rep_ok = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_ok["passed"], rep_ok["violations"])
            self.assertIn(
                ("session_bands_disabled_for_rwa", "arcus_lighter_mu_20.toml"),
                {(w["code"], w["file"]) for w in rep_ok["warnings"]},
            )

            # Wrong/default entropy_exchange_id (9), unhashable ([7]), and bool lighter_exchange_id (true) fail closed.
            cfg_path.write_text(
                cfg_path.read_text(encoding="utf-8").replace("entropy_exchange_id = 7", "entropy_exchange_id = 9"),
                encoding="utf-8",
            )
            rep_shm_num = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_shm_num["passed"])
            self.assertIn("shm_primary_exchange_mismatch", {v["code"] for v in rep_shm_num["violations"]})

            cfg_path.write_text(
                cfg_path.read_text(encoding="utf-8")
                .replace("entropy_exchange_id = 9", "entropy_exchange_id = [7]")
                .replace("lighter_exchange_id = 2", "lighter_exchange_id = true"),
                encoding="utf-8",
            )
            rep_shm_bad = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_shm_bad["passed"])
            shm_bad_codes = {v["code"] for v in rep_shm_bad["violations"]}
            self.assertIn("shm_primary_exchange_mismatch", shm_bad_codes)
            self.assertIn("shm_lighter_exchange_mismatch", shm_bad_codes)

            # Restore valid exchange IDs and mismatch [arcus] feeder symbol.
            cfg_path.write_text(
                cfg_path.read_text(encoding="utf-8")
                .replace("entropy_exchange_id = [7]", "entropy_exchange_id = 7")
                .replace("lighter_exchange_id = true", "lighter_exchange_id = 2"),
                encoding="utf-8",
            )
            (etc / "feeder.toml").write_text(
                (etc / "feeder.toml").read_text(encoding="utf-8").replace('MU = "MU-USD"', 'MU = "WRONG-USD"'),
                encoding="utf-8",
            )
            rep_bad = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_bad["passed"])
            self.assertIn("missing_arcus_feeder_symbol", {v["code"] for v in rep_bad["violations"]})

    def test_cross_runner_stp_overlap_detects_collision_and_redacts_accounts(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            quota_dir = var_lib / "shared_lighter_quota"
            port_dir = var_lib / "shared_portfolio"
            runner2_dir = var_lib / "arcus_lighter_mu"
            runner2_dir.mkdir(parents=True, exist_ok=True)

            shared_arcus_wallet = "0xAbCdEf0123456789AbCdEf0123456789AbCdEf01"
            shared_lighter_acct = "999001"
            (etc / "arcus_core_mu.env").write_text(
                "\n".join([
                    f"LIGHTER_ACCOUNT_INDEX={shared_lighter_acct}",
                    "LIGHTER_API_KEY_INDEX=6",
                    f"ARCUS_ACCOUNT_ADDRESS={shared_arcus_wallet}",
                    "ARCUS_ACCOUNT_INDEX=0",
                    "ARCUS_API_PRIVATE_KEY=0xSECRET_ARCUS_KEY_1",
                ])
                + "\n",
                encoding="utf-8",
            )
            # Second live runner targeting BOTH same Arcus MU-USD and Lighter Core market 164 on the same accounts
            # (with distinct API key slot 7 so key-slot audit passes and STP overlap is isolated).
            (etc / "arcus_lighter_mu.env").write_text(
                "\n".join([
                    f"LIGHTER_ACCOUNT_INDEX={shared_lighter_acct}",
                    "LIGHTER_API_KEY_INDEX=7",
                    f"ARCUS_ACCOUNT_ADDRESS={shared_arcus_wallet.lower()}",
                    "ARCUS_ACCOUNT_INDEX=0",
                    "ARCUS_API_PRIVATE_KEY=0xSECRET_ARCUS_KEY_2",
                ])
                + "\n",
                encoding="utf-8",
            )
            (etc / "arcus_lighter_mu_20.toml").write_text(
                f"""
hl_dex = "arcus"
hl_coin = "MU-USD"
lighter_market_id = 164
lighter_symbol = "MU"
dry_run = false
live_enabled = true
journal_path = "{runner2_dir}/journal.ndjson"
daily_loss_state_path = "{runner2_dir}/daily_loss.json"
is_telemetry_path = "{runner2_dir}/is.ndjson"

[shm_book_feed]
enabled = true
symbol_id = 1006
entropy_exchange_id = 7
lighter_exchange_id = 2

[lighter_budget]
shared_quota_dir = "{quota_dir}"

[portfolio_cap]
ledger_path = "{port_dir}/shared.json"
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-arcus-lighter-mu.service").write_text(
                f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={runner2_dir} {quota_dir} {port_dir}
ExecStartPre=/opt/aleph-tx/current/bin/arcus_lighter_basis --check {etc}/arcus_lighter_mu_20.toml
ExecStart=/opt/aleph-tx/current/bin/arcus_lighter_basis --canary \\
  {etc}/arcus_lighter_mu_20.toml --env {etc}/arcus_lighter_mu.env
""".lstrip(),
                encoding="utf-8",
            )

            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            stp_violations = [v for v in rep["violations"] if v["code"] == "cross_runner_stp_overlap"]
            self.assertEqual(
                {(v["venue"], v["market"]) for v in stp_violations},
                {("arcus", "MU-USD"), ("lighter:core", "market:164")},
            )
            for v in stp_violations:
                self.assertTrue(v["account_ref"].startswith("hmac:"))
                self.assertEqual(v["files"], ["arcus_core_mu_20.toml", "arcus_lighter_mu_20.toml"])
            serialized = json.dumps(rep).lower()
            self.assertNotIn(shared_lighter_acct, serialized)
            self.assertNotIn(shared_arcus_wallet.lower(), serialized)
            self.assertNotIn("secret_arcus_key", serialized)

            # Turning the second runner to dry_run=true / live_enabled=false clears the STP overlap.
            (etc / "arcus_lighter_mu_20.toml").write_text(
                (etc / "arcus_lighter_mu_20.toml")
                .read_text(encoding="utf-8")
                .replace("dry_run = false", "dry_run = true")
                .replace("live_enabled = true", "live_enabled = false"),
                encoding="utf-8",
            )
            rep_dry = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_dry["passed"], rep_dry["violations"])

    def test_cross_runner_stp_allows_distinct_accounts_domains_or_markets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            quota_dir = var_lib / "shared_lighter_quota"
            port_dir = var_lib / "shared_portfolio"
            runner2_dir = var_lib / "arcus_lighter_mu"
            runner2_dir.mkdir(parents=True, exist_ok=True)

            # Distinct accounts targeting the exact same (arcus, MU-USD) and (lighter:core, market:164) pass.
            (etc / "arcus_core_mu.env").write_text(
                "\n".join([
                    "LIGHTER_ACCOUNT_INDEX=999001",
                    "LIGHTER_API_KEY_INDEX=6",
                    "ARCUS_ACCOUNT_ADDRESS=0x1111111111111111111111111111111111111111",
                    "ARCUS_ACCOUNT_INDEX=0",
                ])
                + "\n",
                encoding="utf-8",
            )
            (etc / "arcus_lighter_mu.env").write_text(
                "\n".join([
                    "LIGHTER_ACCOUNT_INDEX=999002",
                    "LIGHTER_API_KEY_INDEX=6",
                    "ARCUS_ACCOUNT_ADDRESS=0x1111111111111111111111111111111111111111",
                    "ARCUS_ACCOUNT_INDEX=1",
                ])
                + "\n",
                encoding="utf-8",
            )
            (etc / "arcus_lighter_mu_20.toml").write_text(
                f"""
hl_dex = "arcus"
hl_coin = "MU-USD"
lighter_market_id = 164
lighter_symbol = "MU"
dry_run = false
live_enabled = true
journal_path = "{runner2_dir}/journal.ndjson"
daily_loss_state_path = "{runner2_dir}/daily_loss.json"
is_telemetry_path = "{runner2_dir}/is.ndjson"

[shm_book_feed]
enabled = true
symbol_id = 1006
entropy_exchange_id = 7
lighter_exchange_id = 2

[lighter_budget]
shared_quota_dir = "{quota_dir}"

[portfolio_cap]
ledger_path = "{port_dir}/shared.json"
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-arcus-lighter-mu.service").write_text(
                f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={runner2_dir} {quota_dir} {port_dir}
ExecStart=/opt/aleph-tx/current/bin/arcus_lighter_basis --canary \\
  {etc}/arcus_lighter_mu_20.toml --env {etc}/arcus_lighter_mu.env
""".lstrip(),
                encoding="utf-8",
            )

            # Also enable xyz_lighter_nvda_20.toml live on the SAME Lighter account 999001 but DISTINCT market 110.
            (etc / "xyz_lighter_nvda_20.toml").write_text(
                (etc / "xyz_lighter_nvda_20.toml")
                .read_text(encoding="utf-8")
                .replace("dry_run = true", "dry_run = false")
                .replace("live_enabled = false", "live_enabled = true"),
                encoding="utf-8",
            )

            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep["passed"], rep["violations"])

            # Distinct Lighter domain (robinhood vs core) on same market_id and account also passes.
            (etc / "feeder.toml").write_text(
                (etc / "feeder.toml").read_text(encoding="utf-8")
                + '\n[lighter_robinhood]\nfeeder_enabled = true\nfeeder_symbols = { MU = "164" }\n',
                encoding="utf-8",
            )
            (etc / "arcus_lighter_mu.env").write_text(
                "\n".join([
                    "LIGHTER_ACCOUNT_INDEX=999001",
                    "LIGHTER_API_KEY_INDEX=7",
                    "ARCUS_ACCOUNT_ADDRESS=0x2222222222222222222222222222222222222222",
                    "ARCUS_ACCOUNT_INDEX=0",
                ])
                + "\n",
                encoding="utf-8",
            )
            (etc / "arcus_lighter_mu_20.toml").write_text(
                'lighter_domain = "robinhood"\n'
                + (etc / "arcus_lighter_mu_20.toml").read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            rep_dom = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_dom["passed"], rep_dom["violations"])

    def test_cross_runner_stp_detects_hyperliquid_wallet_overlap_with_distinct_agents(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            quota_dir = var_lib / "shared_lighter_quota"
            port_dir = var_lib / "shared_portfolio"
            r2_dir = var_lib / "xyz_nvda_second"
            r2_dir.mkdir(parents=True, exist_ok=True)

            shared_hl_wallet = "0xDeAdBeEf00000000000000000000000000001234"
            # Enable xyz_lighter_nvda_20.toml live and add a second live TradeXYZ NVDA runner
            # with a DIFFERENT agent key and DIFFERENT Lighter account, but SAME HL master wallet.
            (etc / "xyz_lighter_nvda_20.toml").write_text(
                (etc / "xyz_lighter_nvda_20.toml")
                .read_text(encoding="utf-8")
                .replace("dry_run = true", "dry_run = false")
                .replace("live_enabled = false", "live_enabled = true"),
                encoding="utf-8",
            )
            (etc / "xyz_lighter_nvda.env").write_text(
                (etc / "xyz_lighter_nvda.env").read_text(encoding="utf-8")
                + f"HYPERLIQUID_ACCOUNT_ADDRESS={shared_hl_wallet}\n"
                + "HYPERLIQUID_AGENT_PRIVATE_KEY=0x" + "11" * 32 + "\n",
                encoding="utf-8",
            )
            (etc / "xyz_nvda_second.env").write_text(
                "\n".join([
                    "LIGHTER_ACCOUNT_INDEX=999099",
                    "LIGHTER_API_KEY_INDEX=2",
                    f"HYPERLIQUID_ACCOUNT_ADDRESS={shared_hl_wallet.lower()}",
                    "HYPERLIQUID_AGENT_PRIVATE_KEY=0x" + "22" * 32,
                ])
                + "\n",
                encoding="utf-8",
            )
            (etc / "xyz_nvda_second.toml").write_text(
                f"""
hl_dex = "xyz"
hl_coin = "xyz:NVDA"
lighter_market_id = 110
lighter_symbol = "NVDA"
dry_run = false
live_enabled = true
journal_path = "{r2_dir}/journal.ndjson"
daily_loss_state_path = "{r2_dir}/daily_loss.json"
is_telemetry_path = "{r2_dir}/is.ndjson"

[lighter_budget]
shared_quota_dir = "{quota_dir}"

[portfolio_cap]
ledger_path = "{port_dir}/shared_portfolio_gross.json"

[shm_book_feed]
enabled = true
symbol_id = 1003
entropy_exchange_id = 10
lighter_exchange_id = 2
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-xyz-nvda-second.service").write_text(
                f"""
[Service]
User=
ProtectSystem=strict
ReadWritePaths={r2_dir} {quota_dir} {port_dir}
ExecStart=/opt/aleph-tx/current/bin/entropy_lighter_basis --canary \\
  {etc}/xyz_nvda_second.toml --env {etc}/xyz_nvda_second.env
""".lstrip(),
                encoding="utf-8",
            )
            rep = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep["passed"])
            stp_violations = [v for v in rep["violations"] if v["code"] == "cross_runner_stp_overlap"]
            self.assertEqual(len(stp_violations), 1)
            self.assertEqual(stp_violations[0]["venue"], "tradexyz")
            self.assertEqual(stp_violations[0]["market"], "XYZ:NVDA")
            self.assertTrue(stp_violations[0]["account_ref"].startswith("hmac:"))
            serialized = json.dumps(rep).lower()
            self.assertNotIn(shared_hl_wallet.lower(), serialized)
            self.assertNotIn("11" * 16, serialized)
            self.assertNotIn("22" * 16, serialized)


if __name__ == "__main__":
    unittest.main()
