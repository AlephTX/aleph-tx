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
from unittest.mock import patch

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
                "ARCUS_ACCOUNT_ADDRESS=0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "ARCUS_ACCOUNT_INDEX=0",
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

    def test_account_locks_require_private_trader_directory_without_creating_or_changing_it(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            etc, sysd, var_lib = (root / name for name in ("etc", "systemd", "var_lib"))
            for d in (etc, sysd, var_lib):
                d.mkdir()
            (etc / "feeder.toml").touch()
            unit = sysd / "aleph-tx-pair-basis.service"
            unit.write_text(
                "[Service]\nUser=aleph-tx-trader\nProtectSystem=strict\n"
                "ReadWritePaths=/var/lib/aleph-tx/locks\nExecStart=/bin/pair_basis --portfolio-canary\n",
                encoding="utf-8",
            )
            locks = var_lib / "aleph-tx" / "locks"

            def codes(uid: int = os.getuid()) -> set[str]:
                with patch.object(preflight_node, "_resolve_user_ids", return_value=(uid, {os.getgid()})):
                    report = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
                return {v["code"] for v in report["violations"]}

            self.assertEqual(codes(), {"missing_account_lock_dir"})
            self.assertFalse(locks.parent.exists())
            locks.mkdir(mode=0o700, parents=True)
            self.assertEqual(codes(), set())
            self.assertEqual(codes(os.getuid() + 1), {"wrong_account_lock_owner"})
            for mode in (0o750, 0o777, 0o500, 0o1700):
                locks.chmod(mode)
                self.assertEqual(codes(), {"wrong_account_lock_mode"})
                self.assertEqual(stat.S_IMODE(locks.stat().st_mode), mode)
            locks.chmod(0o700)
            self.assertEqual(list(locks.iterdir()), [])

            target = root / "elsewhere"
            locks.rename(target)
            locks.symlink_to(target)
            self.assertEqual(codes(), {"invalid_account_lock_dir"})
            locks.unlink()
            locks.touch(mode=0o700)
            self.assertEqual(codes(), {"invalid_account_lock_dir"})
            locks.unlink()
            locks.parent.rmdir()
            (target / "locks").mkdir(mode=0o700)
            locks.parent.symlink_to(target)
            self.assertEqual(codes(), {"invalid_account_lock_dir"})

    def test_account_locks_require_trader_search_permission_on_parent(self) -> None:
        service = {
            "unit": "aleph-tx-pair-basis.service",
            "exec_starts": ["/bin/pair_basis --portfolio-canary"],
            "user": "aleph-tx-trader",
            "group": "trader",
            "supplementary_groups": ["shared"],
            "protect_system": "strict",
            "read_write_paths": ["/var/lib/aleph-tx/locks"],
        }

        def directory(mode: int, uid: int, gid: int) -> os.stat_result:
            return os.stat_result((stat.S_IFDIR | mode, 0, 0, 1, uid, gid, 0, 0, 0, 0))

        locks = directory(0o700, 101, 101)
        for uid, gid, mode, allowed in [
            (0, 0, 0o700, False),
            (0, 0, 0o755, True),
            (0, 202, 0o710, True),   # supplementary group, search without write
            (0, 202, 0o701, False),  # group bits take precedence over other
            (101, 202, 0o077, False),  # owner bits take precedence over group
            (101, 101, 0o700, True),
        ]:
            with (
                self.subTest(uid=uid, gid=gid, mode=oct(mode)),
                patch.object(Path, "lstat", side_effect=[directory(mode, uid, gid), locks]),
                patch.object(preflight_node, "_resolve_user_ids", return_value=(101, {101, 202})) as ids,
            ):
                findings = preflight_node.check_account_locks(service, Path("/var/lib"))
                self.assertEqual(
                    {v["code"] for v in findings},
                    set() if allowed else {"inaccessible_account_lock_parent"},
                )
                ids.assert_called_once_with("aleph-tx-trader", "trader", ["shared"])

    def test_account_locks_follow_live_units_and_merged_read_write_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            etc, sysd, var_lib = (root / name for name in ("etc", "systemd", "var_lib"))
            etc.mkdir()
            sysd.mkdir()
            (etc / "feeder.toml").touch()
            unit = sysd / "aleph-tx-custom.service"

            def codes() -> set[str]:
                with patch.object(preflight_node, "_resolve_user_ids", return_value=(os.getuid(), {os.getgid()})):
                    report = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
                return {v["code"] for v in report["violations"]}

            service = "[Service]\nUser=aleph-tx-trader\nProtectSystem=strict\n"
            unit.write_text(service + "ExecStart=/bin/arcus_xyz_basis --shadow\n", encoding="utf-8")
            self.assertEqual(codes(), set())
            (var_lib / "aleph-tx" / "locks").mkdir(mode=0o700, parents=True)
            unit.write_text(service + "ExecStart=/bin/arcus_xyz_basis --canary\n", encoding="utf-8")
            self.assertEqual(codes(), {"missing_account_lock_read_write_path"})
            dropin = sysd / f"{unit.name}.d" / "override.conf"
            dropin.parent.mkdir()
            dropin.write_text("[Service]\nReadWritePaths=/var/lib/aleph-tx/locks\n", encoding="utf-8")
            self.assertEqual(codes(), set())
            dropin.write_text("[Service]\nReadWritePaths=\n", encoding="utf-8")
            self.assertEqual(codes(), {"missing_account_lock_read_write_path"})
            dropin.write_text("[Service]\nReadWritePaths=/var/lib/aleph-tx/locks\nUser=aleph-tx\n", encoding="utf-8")
            self.assertEqual(codes(), {"wrong_account_lock_service_user"})

            # Verify release-lock-exec.sh mutex wrapper is unwrapped for both shadow & live units.
            dropin.unlink()
            unit.write_text(
                service + "ExecStart=/opt/aleph-tx/current/release-lock-exec.sh /bin/arcus_xyz_basis --shadow\n",
                encoding="utf-8",
            )
            self.assertEqual(codes(), set())
            unit.write_text(
                service + "ExecStart=/opt/aleph-tx/current/release-lock-exec.sh /bin/pair_basis --portfolio-canary\n",
                encoding="utf-8",
            )
            self.assertEqual(codes(), {"missing_account_lock_read_write_path"})
            unit.write_text(
                service + "ExecStart=/opt/aleph-tx/current/release-lock-exec.sh /bin/lighter_inventory_mm --live\n",
                encoding="utf-8",
            )
            self.assertEqual(codes(), {"missing_account_lock_read_write_path"})

            # Shipped live trading unit files must wrap ExecStartPre & ExecStart with release-lock-exec.sh.
            oasis_dir = Path(__file__).resolve().parent
            for shipped in ("aleph-tx-pair-basis.service", "aleph-tx-arcus-xyz.service", "aleph-tx-live.service"):
                parsed = preflight_node.parse_systemd_service(oasis_dir / shipped)
                self.assertTrue(parsed["exec_starts"], shipped)
                for cmd in parsed["exec_starts"]:
                    self.assertTrue(cmd.startswith("/opt/aleph-tx/current/release-lock-exec.sh "), (shipped, cmd))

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

            # Zero-byte regular file mask (systemd.unit(5)) with leftover drop-in must also stay dormant.
            zero_masked = sysd / "aleph-tx-zero-masked.service"
            zero_masked.write_bytes(b"")
            zero_dropin = sysd / "aleph-tx-zero-masked.service.d"
            zero_dropin.mkdir(parents=True, exist_ok=True)
            (zero_dropin / "99-override.conf").write_text(
                f"[Service]\nExecStart=/opt/aleph-tx/current/bin/x --canary {etc}/missing.toml\n",
                encoding="utf-8",
            )
            rep_zero = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_zero["passed"], rep_zero["violations"])
            self.assertIn("aleph-tx-zero-masked.service", rep_zero["scanned"]["dormant_units"])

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
            (etc / "xyz_lighter_nvda.env").write_text(
                (etc / "xyz_lighter_nvda.env").read_text(encoding="utf-8")
                + "HYPERLIQUID_ACCOUNT_ADDRESS=0x3333333333333333333333333333333333333333\n",
                encoding="utf-8",
            )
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
            self.assertEqual(stp_violations[0]["market"], "NVDA")
            self.assertTrue(stp_violations[0]["account_ref"].startswith("hmac:"))
            serialized = json.dumps(rep).lower()
            self.assertNotIn(shared_hl_wallet.lower(), serialized)
            self.assertNotIn("11" * 16, serialized)
            self.assertNotIn("22" * 16, serialized)

    def test_stp_leg_extraction_canonicalizes_hip3_arcus_public_symbols_lighter_and_skips_disabled(self) -> None:
        feeder_cfg = {
            "symbols": {"NVDA": 1003, "MU": 1006, "BTC": 1001},
            "tradexyz": {"feeder_public_symbols": {"NVDA": "xyz:NVDA"}},
            "entropy": {"feeder_public_symbols": {"TSLA": "io:TSLA"}},
            "arcus": {"feeder_public_symbols": {"MU": "MU-USD"}},
            "lighter": {"feeder_public_symbols": {"NVDA": "110"}},
        }
        # All TradeXYZ NVDA encodings collapse to ("tradexyz", "NVDA").
        self.assertEqual(
            preflight_node._extract_stp_legs({"hl_dex": "xyz", "hl_coin": "xyz:NVDA"}, feeder_cfg),
            [("tradexyz", "NVDA")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs({"hl_dex": "xyz", "hl_coin": "NVDA"}, feeder_cfg),
            [("tradexyz", "NVDA")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs({"hl_coin": "xyz:NVDA"}, feeder_cfg),
            [("tradexyz", "NVDA")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs(
                {"arms": [{"symbol": "NVDA", "target_exchange_id": 10}]},
                feeder_cfg,
            ),
            [("tradexyz", "NVDA")],
        )

        # Entropy io: inference works for top-level hl_coin and inventory_hedge.coin.
        self.assertEqual(
            preflight_node._extract_stp_legs({"hl_coin": "io:TSLA"}, feeder_cfg),
            [("entropy", "TSLA")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs({"inventory_hedge": {"coin": "io:TSLA"}}, feeder_cfg),
            [("entropy", "TSLA")],
        )

        # Arcus canonicalization matches MU vs MU-USD across feeder_public_symbols and fallback.
        self.assertEqual(
            preflight_node._extract_stp_legs({"arcus_symbol": "MU"}, feeder_cfg),
            [("arcus", "MU-USD")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs({"arcus_symbol": "MU"}, None),
            [("arcus", "MU-USD")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs(
                {"arms": [{"symbol": "MU", "target_exchange_id": 7}]},
                feeder_cfg,
            ),
            [("arcus", "MU-USD")],
        )

        # Independent lighter_rh_market_id and lighter_market_id are both extracted, plus fallbacks.
        self.assertEqual(
            preflight_node._extract_stp_legs({"lighter_rh_market_id": 15, "lighter_market_id": 110}, feeder_cfg),
            [("lighter:robinhood", "market:15"), ("lighter:core", "market:110")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs({"lighter": {"market_id": 77}}, feeder_cfg),
            [("lighter:core", "market:77")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs({"market_id": 88}, feeder_cfg),
            [("lighter:core", "market:88")],
        )

        # Disabled arms are skipped; active arms are kept.
        self.assertEqual(
            preflight_node._extract_stp_legs(
                {
                    "arms": [
                        {"symbol": "NVDA", "target_exchange_id": 10, "enabled": False},
                        {"symbol": "MU", "target_exchange_id": 7, "dry_run": True},
                        {"symbol": "TSLA", "target_exchange_id": 9, "live_enabled": False},
                        {"symbol": "NVDA", "target_exchange_id": 2},
                    ]
                },
                feeder_cfg,
            ),
            [("lighter:core", "market:110")],
        )

        # Rust `Option<HedgeLimits>` has no `enabled` field: presence activates hedge unless quant/enabled=false.
        self.assertEqual(
            preflight_node._extract_stp_legs(
                {
                    "strategy_mode": "inventory_hedge",
                    "symbols": {"BTC": 1001},
                    "inventory_neutral_mm": {"exchange_id": 2, "symbol_id": 1001, "market_id": 1},
                    "inventory_hedge": {"max_unhedged_base": "0.002"},
                },
                feeder_cfg,
            ),
            [("hyperliquid", "BTC"), ("lighter:core", "market:1")],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs(
                {
                    "symbol": "ETH",
                    "inventory_hedge": {"enabled": False, "coin": "ETH"},
                },
                feeder_cfg,
            ),
            [],
        )
        self.assertEqual(
            preflight_node._extract_stp_legs(
                {
                    "strategy_mode": "quant",
                    "symbol": "ETH",
                    "inventory_hedge": {"max_unhedged_base": "0.01"},
                },
                feeder_cfg,
            ),
            [],
        )

    def test_stp_asymmetric_identities_master_key_int_normalization_and_redaction(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # 1. HL: acct+agent vs agent-only collides on shared agent; master private key fallback also collides.
            a_toml = root / "hl_a.toml"
            b_toml = root / "hl_b.toml"
            c_toml = root / "hl_c.toml"
            d_toml = root / "hl_d.toml"
            shared_agent = "0x" + "aa" * 32
            shared_master = "0x" + "bb" * 32
            (root / "hl_a.env").write_text(
                f"HYPERLIQUID_ACCOUNT_ADDRESS=0xDeAdBeEf00000000000000000000000000000001\n"
                f"HYPERLIQUID_AGENT_PRIVATE_KEY={shared_agent}\n",
                encoding="utf-8",
            )
            (root / "hl_b.env").write_text(
                f"HYPERLIQUID_AGENT_PRIVATE_KEY={shared_agent[2:].upper()}\n",
                encoding="utf-8",
            )
            (root / "hl_c.env").write_text(
                f"HYPERLIQUID_PRIVATE_KEY={shared_master}\n",
                encoding="utf-8",
            )
            (root / "hl_d.env").write_text(
                f"HYPERLIQUID_PRIVATE_KEY={shared_master[2:]}\n",
                encoding="utf-8",
            )
            cfgs = {
                a_toml: {"hl_dex": "xyz", "hl_coin": "xyz:NVDA", "dry_run": False, "live_enabled": True},
                b_toml: {"hl_coin": "xyz:NVDA", "dry_run": False, "live_enabled": True},
                c_toml: {"hl_dex": "io", "hl_coin": "TSLA", "dry_run": False, "live_enabled": True},
                d_toml: {"hl_coin": "io:TSLA", "dry_run": False, "live_enabled": True},
            }
            violations = preflight_node.check_cross_runner_stp([a_toml, b_toml, c_toml, d_toml], cfgs, {})
            self.assertEqual(
                {(v["venue"], v["market"], tuple(v["files"])) for v in violations},
                {
                    ("tradexyz", "NVDA", ("hl_a.toml", "hl_b.toml")),
                    ("entropy", "TSLA", ("hl_c.toml", "hl_d.toml")),
                },
            )
            serialized = json.dumps(violations).lower()
            self.assertNotIn("aa" * 16, serialized)
            self.assertNotIn("bb" * 16, serialized)
            self.assertNotIn("deadbeef", serialized)

            # 2. Lighter int normalization ("999001" vs "0999001"), idx vs l1, and Arcus index ("0" vs "00").
            l1_toml = root / "lt_1.toml"
            l2_toml = root / "lt_2.toml"
            l3_toml = root / "lt_3.toml"
            (root / "lt_1.env").write_text(
                "LIGHTER_ACCOUNT_INDEX=999001\n"
                "LIGHTER_L1_ADDRESS=0x1234567890abcdef1234567890abcdef12345678\n"
                "ARCUS_ACCOUNT_ADDRESS=0x9999999999999999999999999999999999999999\n"
                "ARCUS_ACCOUNT_INDEX=0\n",
                encoding="utf-8",
            )
            (root / "lt_2.env").write_text(
                "LIGHTER_ACCOUNT_INDEX=0999001\n"
                "ARCUS_ACCOUNT_ADDRESS=0x9999999999999999999999999999999999999999\n"
                "ARCUS_ACCOUNT_INDEX=00\n",
                encoding="utf-8",
            )
            (root / "lt_3.env").write_text(
                "LIGHTER_L1_ADDRESS=0x1234567890ABCDEF1234567890ABCDEF12345678\n",
                encoding="utf-8",
            )
            lt_cfgs = {
                l1_toml: {"lighter_market_id": 164, "arcus_symbol": "MU-USD", "dry_run": False, "live_enabled": True},
                l2_toml: {"lighter_market_id": 164, "arcus_symbol": "MU", "dry_run": False, "live_enabled": True},
                l3_toml: {"lighter_market_id": 164, "dry_run": False, "live_enabled": True},
            }
            lt_v = preflight_node.check_cross_runner_stp([l1_toml, l2_toml, l3_toml], lt_cfgs, {})
            self.assertEqual(
                {(v["venue"], v["market"], tuple(v["files"])) for v in lt_v},
                {
                    ("lighter:core", "market:164", ("lt_1.toml", "lt_2.toml")),
                    ("arcus", "MU-USD", ("lt_1.toml", "lt_2.toml")),
                    ("lighter:core", "market:164", ("lt_1.toml", "lt_3.toml")),
                },
            )

    def test_stp_rebases_external_env_ref_into_staged_etc_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            etc, sysd, var_lib = self._build_clean_fixture(root)
            host_etc = root / "fake_host_etc"
            host_etc.mkdir()
            # Stale host .env has a DIFFERENT account; staged etc/.env has the colliding account 999001.
            (host_etc / "arcus_core_mu.env").write_text(
                "LIGHTER_ACCOUNT_INDEX=111111\n"
                "ARCUS_ACCOUNT_ADDRESS=0x7777777777777777777777777777777777777777\n",
                encoding="utf-8",
            )
            mu_dir = var_lib / "arcus_core_mu"
            quota_dir = var_lib / "shared_lighter_quota"
            # Unit references external path outside `etc` (simulating `/etc/aleph-tx/*.env` in staged audits).
            (sysd / "aleph-tx-arcus-core-mu.service").write_text(
                f"[Service]\nUser=\nProtectSystem=strict\nReadWritePaths={mu_dir} {quota_dir}\n"
                f"ExecStart=/opt/aleph-tx/current/bin/arcus_rh_turnover --canary {etc}/arcus_core_mu_20.toml "
                f"--env {host_etc}/arcus_core_mu.env\n",
                encoding="utf-8",
            )
            info = preflight_node.parse_systemd_service(sysd / "aleph-tx-arcus-core-mu.service")
            resolved = preflight_node._resolve_env_for_toml(etc / "arcus_core_mu_20.toml", info)
            self.assertEqual(resolved.get("LIGHTER_ACCOUNT_INDEX"), "999001")
            self.assertEqual(resolved.get("ARCUS_ACCOUNT_ADDRESS"), "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")

    def test_stp_flags_duplicate_units_for_live_toml_and_fails_closed_on_unresolved_env_or_identity(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            mu_dir = var_lib / "arcus_core_mu"
            quota_dir = var_lib / "shared_lighter_quota"

            # 1. Duplicate enabled systemd units referencing the same live TOML must fail closed.
            (sysd / "aleph-tx-arcus-core-mu-dup.service").write_text(
                f"[Service]\nUser=\nProtectSystem=strict\nReadWritePaths={mu_dir} {quota_dir}\n"
                f"ExecStart=/opt/aleph-tx/current/bin/arcus_rh_turnover --canary {etc}/arcus_core_mu_20.toml "
                f"--env {etc}/arcus_core_mu.env\n",
                encoding="utf-8",
            )
            rep_dup = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_dup["passed"])
            dup_v = [v for v in rep_dup["violations"] if v["code"] == "duplicate_systemd_units_for_live_toml"]
            self.assertEqual(len(dup_v), 1)
            self.assertEqual(dup_v[0]["file"], "arcus_core_mu_20.toml")
            self.assertEqual(
                dup_v[0]["units"],
                ["aleph-tx-arcus-core-mu-dup.service", "aleph-tx-arcus-core-mu.service"],
            )
            (sysd / "aleph-tx-arcus-core-mu-dup.service").unlink()

            # 2. Missing Arcus venue identity in .env for an active live Arcus+Lighter unit fails closed.
            (etc / "arcus_core_mu.env").write_text(
                "LIGHTER_ACCOUNT_INDEX=999001\nLIGHTER_API_KEY_INDEX=6\n",
                encoding="utf-8",
            )
            rep_no_id = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_no_id["passed"])
            id_v = [v for v in rep_no_id["violations"] if v["code"] == "unresolved_stp_account_identity"]
            self.assertEqual(len(id_v), 1)
            self.assertEqual(id_v[0]["venue"], "arcus")
            self.assertEqual(id_v[0]["market"], "MU-USD")

            # 3. Missing .env file for an active live unit fails closed.
            (etc / "arcus_core_mu.env").unlink()
            rep_no_env = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_no_env["passed"])
            env_v = [v for v in rep_no_env["violations"] if v["code"] == "unresolved_stp_env"]
            self.assertEqual(len(env_v), 1)
            self.assertEqual(env_v[0]["file"], "arcus_core_mu_20.toml")
            self.assertEqual(env_v[0]["unit"], "aleph-tx-arcus-core-mu.service")

    def test_stp_exempts_readonly_shadow_units_while_keeping_feeder_checks_and_live_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "track03_shadow.toml").write_text(
                'capital_usd = 400.0\n'
                '[[arms]]\n'
                'symbol = "MU"\n'
                'symbol_id = 1006\n'
                'target_exchange_id = 2\n',
                encoding="utf-8",
            )
            (sysd / "aleph-tx-track03-shadow.service").write_text(
                "[Service]\nType=oneshot\nUser=\nProtectSystem=strict\n"
                f"ExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow --track 3 "
                f"--config {etc}/track03_shadow.toml --duration-secs 300\n",
                encoding="utf-8",
            )
            rep_shadow = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertTrue(rep_shadow["passed"], rep_shadow["violations"])

            # Mixing a live flag onto a shadow unit still fails closed on missing STP env.
            (sysd / "aleph-tx-track03-shadow.service").write_text(
                "[Service]\nType=oneshot\nUser=\nProtectSystem=strict\n"
                f"ExecStart=/opt/aleph-tx/current/bin/arcus_rh_turnover --shadow --canary "
                f"{etc}/track03_shadow.toml\n",
                encoding="utf-8",
            )
            rep_mixed = preflight_node.run_preflight_node(etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib)
            self.assertFalse(rep_mixed["passed"])
            self.assertIn("unresolved_stp_env", {v["code"] for v in rep_mixed["violations"]})

    def test_single_arm_lighter_queue_mm_stp_and_feeder_alignment(self) -> None:
        feeder_cfg = {
            "symbols": {"META": 1009},
            "lighter_robinhood": {"feeder_enabled": True, "feeder_public_symbols": {"META": "13"}},
            "arcus": {"feeder_enabled": True, "feeder_symbols": {"META": "META-USD"}},
        }
        cfg = {
            "lighter_domain": "robinhood",
            "dry_run": False,
            "live_enabled": True,
            "arm": {
                "symbol": "META",
                "symbol_id": 1009,
                "market_id": 13,
                "target_exchange_id": 8,
                "ref_exchange_ids": [7],
            },
        }
        self.assertEqual(
            preflight_node._extract_stp_legs(cfg, feeder_cfg),
            [("lighter:robinhood", "market:13")],
        )
        self.assertEqual(
            preflight_node.check_feeder_alignment(Path("lqm.toml"), cfg, feeder_cfg),
            [],
        )
        bad_cfg = {**cfg, "arm": {**cfg["arm"], "symbol_id": 9999}}
        codes = {v["code"] for v in preflight_node.check_feeder_alignment(Path("lqm.toml"), bad_cfg, feeder_cfg)}
        self.assertIn("symbol_id_mismatch", codes)

        # P1-6: omitted target_exchange_id under [arm] must STILL extract STP leg via lighter_domain
        # AND fail feeder alignment with missing_arm_field!
        arm_no_exch = {k: v for k, v in cfg["arm"].items() if k != "target_exchange_id"}
        cfg_no_exch = {**cfg, "arm": arm_no_exch}
        self.assertEqual(
            preflight_node._extract_stp_legs(cfg_no_exch, feeder_cfg),
            [("lighter:robinhood", "market:13")],
        )
        missing_codes = {
            v["code"]
            for v in preflight_node.check_feeder_alignment(Path("lqm.toml"), cfg_no_exch, feeder_cfg)
        }
        self.assertIn("missing_arm_field", missing_codes)

    def test_p0_7_pair_basis_unit_stays_dormant_on_arcus_xyz_host_and_catches_portfolio_stp(self) -> None:
        oasis_dir = Path(__file__).resolve().parent
        # 1. Verify shipped systemd units include SupplementaryGroups=aleph-tx and needrestart covers all runners.
        for unit_name in (
            "aleph-tx-live.service",
            "aleph-tx-arcus-xyz.service",
            "aleph-tx-pair-basis.service",
        ):
            src = (oasis_dir / unit_name).read_text(encoding="utf-8")
            self.assertIn("SupplementaryGroups=aleph-tx", src, unit_name)
        needrestart_src = (oasis_dir / "50-aleph-tx-needrestart.conf").read_text(encoding="utf-8")
        for token in (
            "pair-basis",
            "arcus-core-mu",
            "xyz-lighter",
            "entropy-lighter",
            "arcus-rh",
            "lighter-queue-mm",
        ):
            self.assertIn(token, needrestart_src)

        # 2. On an existing arcus_xyz host with arcus_xyz_basis.env present but NO pair_basis_portfolio.toml,
        #    the shipped aleph-tx-pair-basis.service MUST be dormant (zero missing_strategy_toml rollback!).
        with tempfile.TemporaryDirectory() as td:
            etc, sysd, var_lib = self._build_clean_fixture(Path(td))
            (etc / "arcus_xyz_basis.env").write_text(
                "ARCUS_ACCOUNT_ADDRESS=0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"
                "HYPERLIQUID_ACCOUNT_ADDRESS=0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n",
                encoding="utf-8",
            )
            pair_unit_src = (oasis_dir / "aleph-tx-pair-basis.service").read_text(encoding="utf-8")
            (sysd / "aleph-tx-pair-basis.service").write_text(
                pair_unit_src.replace("/etc/aleph-tx", str(etc)),
                encoding="utf-8",
            )
            rep_dormant = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib
            )
            self.assertTrue(rep_dormant["passed"], rep_dormant["violations"])
            self.assertIn("aleph-tx-pair-basis.service", rep_dormant["scanned"]["dormant_units"])

            # 2b. Reverse migration: retiring arcus_xyz_basis.toml while keeping shared
            #     arcus_xyz_basis.env for pair_basis MUST keep shipped aleph-tx-arcus-xyz.service
            #     dormant (no false missing_strategy_toml auto-rollback during install.sh!).
            arcus_unit_src = (oasis_dir / "aleph-tx-arcus-xyz.service").read_text(encoding="utf-8")
            (sysd / "aleph-tx-arcus-xyz.service").write_text(
                arcus_unit_src.replace("/etc/aleph-tx", str(etc)),
                encoding="utf-8",
            )
            rep_migrated = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib
            )
            self.assertTrue(rep_migrated["passed"], rep_migrated["violations"])
            self.assertIn("aleph-tx-arcus-xyz.service", rep_migrated["scanned"]["dormant_units"])

            # 3. Once both arcus_xyz_portfolio AND pair_basis_portfolio are active on overlapping
            #    xyz:NVDA with the same Hyperliquid account, preflight MUST fail with cross_runner_stp_overlap!
            state_arc = var_lib / "aleph-tx-arcus-xyz"
            state_arc.mkdir(parents=True, exist_ok=True)
            (etc / "arcus_xyz_basis.toml").write_text(
                f"""
portfolio_max_notional_usd = 100.0
[base]
dry_run = false
hl_dex = "xyz"
journal_path = "{state_arc}/journal.jsonl"
[[symbols]]
arcus_symbol = "NVDA-USD"
hl_coin = "xyz:NVDA"
shm_symbol_id = 1001
""".lstrip(),
                encoding="utf-8",
            )
            (etc / "pair_basis_portfolio.toml").write_text(
                """
portfolio_id = "test_multi"
portfolio_max_notional_usd = 100.0
[base]
dry_run = false
[base.primary]
venue = "trade_xyz"
market = "xyz:NVDA"
[base.hedge]
venue = "entropy"
market = "io:NVDA"
[[pairs]]
pair_id = "xyz_io_nvda"
primary_market = "xyz:NVDA"
hedge_market = "io:NVDA"
""".lstrip(),
                encoding="utf-8",
            )
            (sysd / "aleph-tx-arcus-xyz.service").write_text(
                f"""
[Unit]
ConditionPathExists={etc}/arcus_xyz_basis.toml
[Service]
ProtectSystem=strict
StateDirectory=aleph-tx-arcus-xyz
ExecStart=/opt/aleph-tx/current/bin/arcus_xyz_basis --canary {etc}/arcus_xyz_basis.toml --env {etc}/arcus_xyz_basis.env
""".lstrip(),
                encoding="utf-8",
            )
            rep_stp = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib
            )
            self.assertFalse(rep_stp["passed"])
            stp_viols = [v for v in rep_stp["violations"] if v["code"] == "cross_runner_stp_overlap"]
            self.assertTrue(stp_viols, rep_stp["violations"])
            self.assertEqual(stp_viols[0]["venue"], "tradexyz")
            self.assertEqual(stp_viols[0]["market"], "NVDA")

            # 3b. When BOTH --env-optional files exist (arcus_xyz_basis.env + pair_basis_portfolio.env),
            #     later CLI --env-optional must override earlier keys while preserving inherited keys!
            (etc / "pair_basis_portfolio.env").write_text(
                "BULK_ACCOUNT_PUBKEY=J2xccRtuG43drESLYznHhLhQkLTdfepcKYbiQ9BsJVaf\n",
                encoding="utf-8",
            )
            rep_inherited = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib
            )
            self.assertIn(
                "cross_runner_stp_overlap",
                {v["code"] for v in rep_inherited["violations"]},
                "inherited HYPERLIQUID_ACCOUNT_ADDRESS from earlier --env-optional must still trigger STP",
            )
            # Overriding HYPERLIQUID_ACCOUNT_ADDRESS in the later --env-optional separates accounts -> STP clears!
            (etc / "pair_basis_portfolio.env").write_text(
                "HYPERLIQUID_ACCOUNT_ADDRESS=0xcccccccccccccccccccccccccccccccccccccccc\n"
                "BULK_ACCOUNT_PUBKEY=J2xccRtuG43drESLYznHhLhQkLTdfepcKYbiQ9BsJVaf\n",
                encoding="utf-8",
            )
            rep_overridden = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, var_lib_root=var_lib
            )
            self.assertNotIn(
                "cross_runner_stp_overlap",
                {v["code"] for v in rep_overridden["violations"]},
                rep_overridden["violations"],
            )

        # 4. Verify BULK account identity, --portfolio-canary/--portfolio-shadow, and slot dry_run overrides.
        self.assertTrue(
            preflight_node._resolve_venue_account_identity(
                "bulk", {"BULK_ACCOUNT_PUBKEY": "J2xccRtuG43drESLYznHhLhQkLTdfepcKYbiQ9BsJVaf"}
            )
        )
        self.assertFalse(
            preflight_node._is_non_live_shadow_service(
                {"exec_starts": ["/opt/aleph-tx/current/bin/pair_basis --portfolio-canary /etc/aleph-tx/p.toml"]}
            )
        )
        self.assertTrue(
            preflight_node._is_non_live_shadow_service(
                {"exec_starts": ["/opt/aleph-tx/current/bin/pair_basis --portfolio-shadow /etc/aleph-tx/p.toml"]}
            )
        )
        self.assertTrue(
            preflight_node._is_live_strategy_cfg(
                {"base": {"dry_run": True}, "pairs": [{"pair_id": "p1", "dry_run": False}]}
            )
        )
        self.assertFalse(
            preflight_node._is_live_strategy_cfg(
                {"base": {"dry_run": True}, "pairs": [{"pair_id": "p1"}]}
            )
        )

    def test_release_executables_guard_catches_missing_and_non_executable_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            etc = root / "etc"
            sysd = root / "systemd"
            rel = root / "opt" / "aleph-tx" / "releases" / "20261221-14f36f90027d"
            (rel / "bin").mkdir(parents=True)
            etc.mkdir()
            sysd.mkdir()
            (etc / "feeder.toml").write_text("[symbols]\n", encoding="utf-8")
            (etc / "track03_shadow.toml").write_text(
                "dry_run = true\nsymbol = \"NVDA\"\n", encoding="utf-8"
            )
            (sysd / "aleph-tx-track03-shadow.service").write_text(
                "[Service]\n"
                "ExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow --track 3 "
                f"--config {etc}/track03_shadow.toml\n",
                encoding="utf-8",
            )
            (sysd / "aleph-tx-monitor.service").write_text(
                "[Service]\n"
                "ExecStart=/usr/bin/python3 -E -S -B /opt/aleph-tx/current/monitor.py\n",
                encoding="utf-8",
            )
            (rel / "monitor.py").write_text("# monitor\n", encoding="utf-8")

            # Missing track01_track02_shadow binary must fail closed when release_dir is audited.
            rep_missing = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, release_dir=rel
            )
            self.assertFalse(rep_missing["passed"])
            self.assertIn(
                ("missing_release_binary", "aleph-tx-track03-shadow.service", "bin/track01_track02_shadow"),
                {(v["code"], v.get("unit"), v.get("path")) for v in rep_missing["violations"]},
            )

            # Non-executable file at bin/track01_track02_shadow must also fail closed.
            shadow_bin = rel / "bin" / "track01_track02_shadow"
            shadow_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            shadow_bin.chmod(0o644)
            rep_noexec = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, release_dir=rel
            )
            self.assertFalse(rep_noexec["passed"])
            self.assertIn(
                ("non_executable_release_binary", "aleph-tx-track03-shadow.service", "bin/track01_track02_shadow"),
                {(v["code"], v.get("unit"), v.get("path")) for v in rep_noexec["violations"]},
            )

            # Root-only 0700 binary must also fail closed (aleph-tx/aleph-tx-trader cannot execute it).
            shadow_bin.chmod(0o700)
            rep_root_only = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, release_dir=rel
            )
            self.assertFalse(rep_root_only["passed"])
            self.assertIn(
                ("non_executable_release_binary", "aleph-tx-track03-shadow.service", "bin/track01_track02_shadow"),
                {(v["code"], v.get("unit"), v.get("path")) for v in rep_root_only["violations"]},
            )

            # Once world-executable (0755), release_executables passes (Python script monitor.py does not require +x).
            shadow_bin.chmod(0o755)
            rep_ok = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, release_dir=rel
            )
            self.assertTrue(rep_ok["passed"], rep_ok["violations"])

            # Capture units (aleph-perp-capture-*.service) must also be audited by run_preflight_node,
            # and broken unit symlinks must not be misclassified as dormant_units.
            (sysd / "aleph-perp-capture-rwa.service").write_text(
                "[Service]\n"
                "ExecStart=/usr/bin/python3 /opt/aleph-tx/current/scripts/perp_rolling_runner.py --stream-name rwa\n",
                encoding="utf-8",
            )
            (sysd / "aleph-tx-broken.service").symlink_to(sysd / "missing.service")
            rep_capture = preflight_node.run_preflight_node(
                etc_dir=etc, systemd_dir=sysd, release_dir=rel
            )
            self.assertFalse(rep_capture["passed"])
            self.assertIn(
                ("missing_release_binary", "aleph-perp-capture-rwa.service", "scripts/perp_rolling_runner.py"),
                {(v["code"], v.get("unit"), v.get("path")) for v in rep_capture["violations"]},
            )
            self.assertIn(
                ("broken_systemd_unit_symlink", "aleph-tx-broken.service", None),
                {(v["code"], v.get("unit"), v.get("path")) for v in rep_capture["violations"]},
            )
            self.assertNotIn("aleph-tx-broken.service", rep_capture["scanned"]["dormant_units"])

    def test_working_directory_resolves_relative_writable_paths_and_rejects_escape(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            var_lib = root / "var_lib"
            state_dir = var_lib / "aleph-tx-pair-basis"
            state_dir.mkdir(parents=True)
            unit_path = root / "aleph-tx-pair-basis.service"
            unit_path.write_text(
                f"""
[Service]
User=
ProtectSystem=strict
StateDirectory=aleph-tx-pair-basis
WorkingDirectory=-"{state_dir}"
ExecStart=/opt/aleph-tx/current/bin/pair_basis --portfolio-canary /etc/aleph-tx/pair_basis_portfolio.toml
""".lstrip(),
                encoding="utf-8",
            )
            svc = preflight_node.parse_systemd_service(unit_path)
            self.assertEqual(svc["working_directory"], str(state_dir))

            ok_cfg = {"base": {"journal_path": "journal.jsonl", "daily_loss_state_path": "daily_loss.json"}}
            self.assertEqual(
                preflight_node.check_writable_paths(Path("p.toml"), ok_cfg, svc, var_lib_root=var_lib),
                [],
            )

            escape_cfg = {"base": {"journal_path": "../escape.jsonl"}}
            viols = preflight_node.check_writable_paths(Path("p.toml"), escape_cfg, svc, var_lib_root=var_lib)
            self.assertIn("dir_outside_systemd_read_write_paths", {v["code"] for v in viols})

    def test_pair_basis_and_arcus_xyz_portfolio_feeder_alignment(self) -> None:
        feeder_cfg = {
            "symbols": {"MU": 1006, "NVDA": 1003},
            "tradexyz": {"feeder_enabled": True, "feeder_fast_book": True, "feeder_symbols": {"MU": "xyz:MU"}},
            "entropy": {"feeder_enabled": True, "feeder_fast_book": True, "feeder_symbols": {"MU": "io:MU"}},
            "arcus": {"feeder_enabled": True, "feeder_symbols": {"NVDA": "NVDA-USD"}},
        }
        good_pb = {
            "base": {
                "shm_bbo_path": "/run/aleph-tx-market/aleph-matrix",
                "primary": {"venue": "trade_xyz", "market": "xyz:MU"},
                "hedge": {"venue": "entropy", "market": "io:MU"},
            },
            "pairs": [
                {"pair_id": "xyz_io_mu", "shm_symbol_id": 1006},
                # Non-SHM venue (bulk) on hedge leg is skipped without false positive.
                {
                    "pair_id": "arcus_bulk_nvda",
                    "primary_venue": "arcus",
                    "primary_market": "NVDA-USD",
                    "hedge_venue": "bulk",
                    "hedge_market": "NVDA-USD",
                    "shm_symbol_id": 1003,
                },
            ],
        }
        self.assertEqual(preflight_node.check_feeder_alignment(Path("pb.toml"), good_pb, feeder_cfg), [])

        bad_pb = {
            **good_pb,
            "pairs": [
                {"pair_id": "bad_sid", "shm_symbol_id": 9999},
                {
                    "pair_id": "missing_mkt",
                    "primary_venue": "arcus",
                    "primary_market": "MU-USD",
                    "hedge_venue": "trade_xyz",
                    "hedge_market": "xyz:MU",
                    "shm_symbol_id": 1006,
                },
            ],
        }
        bad_codes = {v["code"] for v in preflight_node.check_feeder_alignment(Path("pb.toml"), bad_pb, feeder_cfg)}
        self.assertIn("symbol_id_mismatch", bad_codes)
        self.assertIn("missing_pair_feeder_symbol", bad_codes)

        bad_arcus_port = {
            "base": {"hl_dex": "xyz", "shm_enabled": True},
            "symbols": [{"arcus_symbol": "NVDA-USD", "hl_coin": "xyz:NVDA", "shm_symbol_id": 1003}],
        }
        arc_codes = {
            v["code"] for v in preflight_node.check_feeder_alignment(Path("arc.toml"), bad_arcus_port, feeder_cfg)
        }
        self.assertIn("missing_pair_feeder_symbol", arc_codes)

        # Single-pair PairBasisConfig stores shm_symbol_id under [primary]/[hedge].
        single_pb_ok = {
            "pair_id": "xyz_io_mu",
            "shm_bbo_path": "/run/aleph-tx-market/aleph-matrix",
            "primary": {"venue": "trade_xyz", "market": "xyz:MU", "shm_symbol_id": 1006},
            "hedge": {"venue": "entropy", "market": "io:MU", "shm_symbol_id": 1006},
        }
        self.assertEqual(preflight_node.check_feeder_alignment(Path("single.toml"), single_pb_ok, feeder_cfg), [])

        single_pb_conflict = {
            **single_pb_ok,
            "hedge": {"venue": "entropy", "market": "io:MU", "shm_symbol_id": 1003},
        }
        conflict_viols = preflight_node.check_feeder_alignment(Path("single.toml"), single_pb_conflict, feeder_cfg)
        self.assertIn("symbol_id_mismatch", {v["code"] for v in conflict_viols})

        # REST-only portfolios (shm disabled / paths omitted) must not fail on required shm_symbol_id fields.
        rest_arcus_port = {
            "base": {"hl_dex": "xyz", "shm_book_feed": {"enabled": False}},
            "symbols": [{"arcus_symbol": "MISSING-USD", "hl_coin": "xyz:MISSING", "shm_symbol_id": 0}],
        }
        self.assertEqual(preflight_node.check_feeder_alignment(Path("rest_arc.toml"), rest_arcus_port, feeder_cfg), [])
        rest_pb_port = {
            "base": {
                "primary": {"venue": "trade_xyz", "market": "xyz:MISSING"},
                "hedge": {"venue": "entropy", "market": "io:MISSING"},
            },
            "pairs": [{"pair_id": "rest_only", "shm_symbol_id": 0}],
        }
        self.assertEqual(preflight_node.check_feeder_alignment(Path("rest_pb.toml"), rest_pb_port, feeder_cfg), [])

    def test_cpu_affinity_rejects_oob_on_2vcpu_and_accepts_dropin_override(self) -> None:
        oasis_dir = Path(__file__).resolve().parent
        # Verify polkit emergency-stop allowlist covers all 8 live trading units.
        polkit_src = (oasis_dir / "50-aleph-tx-monitor.rules").read_text(encoding="utf-8")
        for unit in (
            "aleph-tx-live.service",
            "aleph-tx-arcus-xyz.service",
            "aleph-tx-pair-basis.service",
            "aleph-tx-entropy-lighter.service",
            "aleph-tx-arcus-rh.service",
            "aleph-tx-arcus-core-mu.service",
            "aleph-tx-xyz-lighter.service",
            "aleph-tx-lighter-queue-mm.service",
        ):
            self.assertIn(unit, polkit_src)

        with tempfile.TemporaryDirectory() as td:
            root = Path(td).resolve()
            sysd = root / "systemd"
            sysd.mkdir()
            unit_path = sysd / "aleph-tx-pair-basis.service"
            unit_path.write_text(
                "[Service]\nUser=aleph-tx-trader\nCPUAffinity=2\nExecStart=/bin/pair_basis --portfolio-canary\n",
                encoding="utf-8",
            )
            parsed = preflight_node.parse_systemd_service(unit_path)
            self.assertEqual(preflight_node.check_cpu_affinity(parsed, cpu_count=4), [])
            viols = preflight_node.check_cpu_affinity(parsed, cpu_count=2)
            self.assertEqual([v["code"] for v in viols], ["cpu_affinity_out_of_range"])
            self.assertEqual(viols[0]["cpus"], [2])

            dropin_dir = sysd / "aleph-tx-pair-basis.service.d"
            dropin_dir.mkdir()
            (dropin_dir / "10-2vcpu-affinity.conf").write_text(
                "[Service]\nCPUAffinity=\nCPUAffinity=1\n",
                encoding="utf-8",
            )
            parsed_override = preflight_node.parse_systemd_service(unit_path)
            self.assertEqual(parsed_override["cpu_affinity"], ["1"])
            self.assertEqual(preflight_node.check_cpu_affinity(parsed_override, cpu_count=2), [])

    def test_session_bands_advisory_validates_pair_basis_portfolio_and_single_tomls(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            etc = Path(td)
            (etc / "monitor.env").write_text("ALEPH_MONITOR_ALERT_WEBHOOK=https://hooks.example.invalid/x\n",
                                             encoding="utf-8")
            pb_port = etc / "pair_basis_portfolio.toml"
            cfg_no_sb = {
                "portfolio_id": "multivenue_34sym",
                "base": {
                    "primary": {"venue": "trade_xyz", "market": "xyz:MU", "asset_class": "equity"},
                    "hedge": {"venue": "entropy", "market": "io:MU", "asset_class": "equity"},
                },
                "pairs": [
                    {"pair_id": "xyz_io_mu", "primary_market": "xyz:MU", "hedge_market": "io:MU"},
                    {"pair_id": "arcus_xyz_wdc", "primary_venue": "arcus", "primary_market": "WDC-USD",
                     "hedge_venue": "trade_xyz", "hedge_market": "xyz:WDC"},
                ],
            }
            warns = preflight_node.check_advisory_warnings(etc, [pb_port], {pb_port: cfg_no_sb})
            self.assertEqual(len(warns), 1)
            self.assertEqual(warns[0]["code"], "session_bands_disabled_for_rwa")
            self.assertEqual(warns[0]["file"], "pair_basis_portfolio.toml")
            self.assertEqual(warns[0]["disabled_pair_ids"], ["xyz_io_mu", "arcus_xyz_wdc"])

            # Enabling [base.session_bands] clears all RWA slots.
            cfg_enabled = {
                **cfg_no_sb,
                "base": {**cfg_no_sb["base"], "session_bands": {"enabled": True}},
            }
            self.assertEqual(preflight_node.check_advisory_warnings(etc, [pb_port], {pb_port: cfg_enabled}), [])

            # Per-slot override disabling session_bands flags only that offending pair_id.
            cfg_slot_disabled = {
                **cfg_enabled,
                "pairs": [
                    {"pair_id": "xyz_io_mu", "primary_market": "xyz:MU", "hedge_market": "io:MU"},
                    {"pair_id": "arcus_xyz_wdc", "primary_venue": "arcus", "primary_market": "WDC-USD",
                     "hedge_venue": "trade_xyz", "hedge_market": "xyz:WDC",
                     "session_bands": {"enabled": False}},
                ],
            }
            slot_warns = preflight_node.check_advisory_warnings(etc, [pb_port], {pb_port: cfg_slot_disabled})
            self.assertEqual(len(slot_warns), 1)
            self.assertEqual(slot_warns[0]["disabled_pair_ids"], ["arcus_xyz_wdc"])

            # Pure 24/7 crypto portfolio does not trigger RWA session_bands warning.
            cfg_crypto = {
                "portfolio_id": "crypto_port",
                "base": {
                    "primary": {"venue": "hyperliquid", "market": "BTC", "asset_class": "crypto"},
                    "hedge": {"venue": "bulk", "market": "BTC-USD", "asset_class": "crypto"},
                },
                "pairs": [{"pair_id": "hl_bulk_btc", "primary_market": "BTC", "hedge_market": "BTC-USD"}],
            }
            self.assertEqual(preflight_node.check_advisory_warnings(etc, [pb_port], {pb_port: cfg_crypto}), [])

            # Per-slot crypto asset_class overrides on multi-asset venues (arcus/entropy) suppress false warnings,
            # while a per-slot equity override on a crypto base still flags missing session_bands.
            cfg_mixed = {
                "portfolio_id": "mixed_port",
                "base": {
                    "primary": {"venue": "arcus", "market": "BTC-USD", "asset_class": "equity"},
                    "hedge": {"venue": "entropy", "market": "io:BTC", "asset_class": "equity"},
                },
                "pairs": [
                    {
                        "pair_id": "arcus_io_btc_flat_override",
                        "primary_asset_class": "crypto",
                        "hedge_asset_class": "crypto",
                    },
                    {
                        "pair_id": "arcus_io_eth_nested_override",
                        "primary": {"venue": "arcus", "asset_class": "crypto"},
                        "hedge": {"venue": "entropy", "asset_class": "crypto"},
                    },
                    {
                        "pair_id": "arcus_io_nvda_rwa",
                        "primary": {"venue": "arcus", "asset_class": "equity"},
                        "hedge": {"venue": "entropy", "asset_class": "equity"},
                    },
                ],
            }
            mixed_warns = preflight_node.check_advisory_warnings(etc, [pb_port], {pb_port: cfg_mixed})
            self.assertEqual(len(mixed_warns), 1)
            self.assertEqual(mixed_warns[0]["disabled_pair_ids"], ["arcus_io_nvda_rwa"])

            # Single-pair RWA pair_basis.toml also checked.
            single_pb = etc / "pair_basis_single.toml"
            cfg_single = {
                "pair_id": "xyz_io_nvda",
                "primary": {"venue": "trade_xyz", "market": "xyz:NVDA", "asset_class": "equity"},
                "hedge": {"venue": "entropy", "market": "io:NVDA", "asset_class": "equity"},
            }
            single_warns = preflight_node.check_advisory_warnings(etc, [single_pb], {single_pb: cfg_single})
            self.assertEqual([w["code"] for w in single_warns], ["session_bands_disabled_for_rwa"])
            cfg_single_ok = {**cfg_single, "session_bands": {"enabled": True}}
            self.assertEqual(preflight_node.check_advisory_warnings(etc, [single_pb], {single_pb: cfg_single_ok}), [])


if __name__ == "__main__":
    unittest.main()
