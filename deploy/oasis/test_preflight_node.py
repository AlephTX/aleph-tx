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


if __name__ == "__main__":
    unittest.main()
