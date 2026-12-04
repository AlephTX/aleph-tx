#!/usr/bin/env python3
"""Offline unit tests for `deploy/oasis/install.sh` and `deploy/oasis/rollback.sh`."""

from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import sys
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from _test_tmp import exec_safe_tempdir  # noqa: E402

REPO_ROOT = SCRIPT_DIR.parent
INSTALL_SH = REPO_ROOT / "deploy" / "oasis" / "install.sh"
ROLLBACK_SH = REPO_ROOT / "deploy" / "oasis" / "rollback.sh"


def _make_exe(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    os.chmod(path, stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)


class DeployInstallRollbackTest(unittest.TestCase):
    def _prepare_fixture(self, tmp_root: Path) -> dict[str, Path]:
        repo = tmp_root / "repo"
        (repo / "deploy" / "oasis").mkdir(parents=True)
        for sh in (
            "install.sh",
            "rollback.sh",
            "check-stopped-units.sh",
            "monitor.py",
            "telemetry_store.py",
            "alerts.py",
            "sync_monitor_env.py",
            "feeder.toml",
            "aleph-tx-telemetry.conf",
            "50-aleph-tx-monitor.rules",
            "50-aleph-tx-needrestart.conf",
        ):
            shutil.copy2(REPO_ROOT / "deploy" / "oasis" / sh, repo / "deploy" / "oasis" / sh)
        for p in (REPO_ROOT / "deploy" / "oasis").glob("*.service"):
            shutil.copy2(p, repo / "deploy" / "oasis" / p.name)
        for p in (REPO_ROOT / "deploy" / "oasis").glob("*.timer"):
            shutil.copy2(p, repo / "deploy" / "oasis" / p.name)

        (repo / "feeder").mkdir()
        (repo / "target" / "release").mkdir(parents=True)
        (repo / "src" / "native").mkdir(parents=True)
        (repo / "examples").mkdir()
        (repo / "scripts").mkdir()
        (repo / "dashboard" / "dist").mkdir(parents=True)
        (repo / "dashboard" / "dist" / "index.html").write_text("<html>ok</html>\n", encoding="utf-8")
        (repo / "src" / "native" / "lighter-signer-linux-amd64.so").write_bytes(b"ELF")
        (repo / "examples" / "crypto_funding_paper.json").write_text("{}\n", encoding="utf-8")
        (repo / "examples" / "equity_basis_paper.json").write_text("{}\n", encoding="utf-8")

        for b in ("feeder/feeder-app", "feeder/perp-capture"):
            _make_exe(repo / b, "#!/bin/sh\nexit 0\n")
        for b in (
            "arcus_xyz_basis",
            "entropy_lighter_basis",
            "arcus_rh_turnover",
            "cross_venue",
            "lighter_inventory_mm",
        ):
            _make_exe(repo / "target" / "release" / b, "#!/bin/sh\nexit 0\n")
        for s in (
            "capture_timing",
            "archive_public_capture",
            "inventory_public_sources",
            "quant_lakehouse",
            "flywheel_sync",
            "live_attribution",
            "perp_rolling_runner",
            "run_oos_validation_gate",
            "ant_rth_replay",
            "rth_ant_prereg_tool",
            "onboard_exchange_env",
            "verify_venue_readiness",
            "dead_hypothesis_gate",
        ):
            _make_exe(repo / "scripts" / f"{s}.py", f"#!{sys.executable}\nprint('ok')\n")
        shutil.copy2(
            REPO_ROOT / "scripts" / "aleph_sealed_eval_gateway.py",
            repo / "scripts" / "aleph_sealed_eval_gateway.py",
        )

        opt_root = tmp_root / "opt" / "aleph-tx"
        etc_dir = tmp_root / "etc" / "aleph-tx"
        systemd_dir = tmp_root / "etc" / "systemd" / "system"
        tmpfiles_dir = tmp_root / "etc" / "tmpfiles.d"
        polkit_dir = tmp_root / "etc" / "polkit-1" / "rules.d"
        needrestart_dir = tmp_root / "etc" / "needrestart" / "conf.d"
        fake_bin = tmp_root / "fake_bin"
        for d in (
            opt_root / "releases",
            etc_dir / "prereg",
            systemd_dir,
            tmpfiles_dir,
            polkit_dir,
            needrestart_dir,
            fake_bin,
        ):
            d.mkdir(parents=True, exist_ok=True)
        (etc_dir / "monitor.env").write_text("ALEPH_MONITOR_CONTROL_TOKEN=tok\n", encoding="utf-8")

        return {
            "repo": repo,
            "opt_root": opt_root,
            "etc_dir": etc_dir,
            "systemd_dir": systemd_dir,
            "tmpfiles_dir": tmpfiles_dir,
            "polkit_dir": polkit_dir,
            "needrestart_dir": needrestart_dir,
            "fake_bin": fake_bin,
        }

    def _base_env(self, p: dict[str, Path], mode_file: Path) -> dict[str, str]:
        env = os.environ.copy()
        env["PATH"] = f"{p['fake_bin']}:{env.get('PATH', '')}"
        env["ALEPH_ROOT"] = str(p["opt_root"])
        env["ALEPH_ETC_DIR"] = str(p["etc_dir"])
        env["ALEPH_PREREG_DIR"] = str(p["etc_dir"] / "prereg")
        env["ALEPH_SYSTEMD_DIR"] = str(p["systemd_dir"])
        env["ALEPH_TMPFILES_DIR"] = str(p["tmpfiles_dir"])
        env["ALEPH_POLKIT_DIR"] = str(p["polkit_dir"])
        env["ALEPH_NEEDRESTART_DIR"] = str(p["needrestart_dir"])
        env["ALEPH_NO_SUDO"] = "1"
        env["ALEPH_SKIP_USERADD"] = "1"
        env["ALEPH_VERIFY_PORTABLE_RPATH"] = "0"
        env["ALEPH_PYTHON_BIN"] = sys.executable
        env["FAKE_MODE_FILE"] = str(mode_file)
        env["ALEPH_OPT_ROOT"] = str(p["opt_root"])

        _make_exe(p["fake_bin"] / "systemd-tmpfiles", "#!/bin/sh\nexit 0\n")
        if sys.platform == "darwin":
            _make_exe(
                p["fake_bin"] / "cp",
                f"""#!{sys.executable}
import os, sys
args = [a for a in sys.argv[1:] if a != "--no-preserve=ownership"]
os.execv("/bin/cp", ["/bin/cp", *args])
""",
            )
            _make_exe(
                p["fake_bin"] / "mv",
                f"""#!{sys.executable}
import os, pathlib, sys
args = []
no_target_dir = False
for a in sys.argv[1:]:
    if a == "-Tf":
        no_target_dir = True
        args.append("-f")
    else:
        args.append(a)
if no_target_dir and len(args) >= 2:
    dst = pathlib.Path(args[-1])
    if dst.is_symlink() or dst.is_file():
        dst.unlink()
os.execv("/bin/mv", ["/bin/mv", *args])
""",
            )
        _make_exe(
            p["fake_bin"] / "systemctl",
            f"""#!{sys.executable}
import os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
current = pathlib.Path(os.environ["ALEPH_OPT_ROOT"]) / "current"
if args[:1] == ["show"]:
    print("LoadState=loaded")
    print("ActiveState=inactive")
    sys.exit(0)
if args[:1] == ["restart"]:
    target_name = current.resolve().name if current.exists() else ""
    if mode == "restart_fail_42" and target_name == "20261203-bbbbbbbbbbbb":
        sys.exit(42)
sys.exit(0)
""",
        )
        _make_exe(
            p["fake_bin"] / "curl",
            f"""#!{sys.executable}
import json, os, pathlib, sys
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
current = pathlib.Path(os.environ["ALEPH_OPT_ROOT"]) / "current"
target_name = current.resolve().name if current.exists() else ""
if mode == "stale_release_id" and target_name == "20261203-bbbbbbbbbbbb":
    print(json.dumps({{"release": {{"id": "20261202-aaaaaaaaaaaa"}}}}))
else:
    print(json.dumps({{"release": {{"id": target_name}}}}))
""",
        )
        return env

    def test_legacy_upgrade_restart_failure_rolls_back_and_preserves_units(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            legacy_rel = "20261202-aaaaaaaaaaaa"
            legacy_dir = p["opt_root"] / "releases" / legacy_rel
            legacy_dir.mkdir(parents=True)
            (legacy_dir / "release.json").write_text(json.dumps({"id": legacy_rel}) + "\n", encoding="utf-8")
            (p["opt_root"] / "current").symlink_to(legacy_dir)
            legacy_unit = p["systemd_dir"] / "aleph-tx-monitor.service"
            legacy_unit.write_text("# legacy unit marker\n", encoding="utf-8")

            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("restart_fail_42", encoding="utf-8")
            env = self._base_env(p, mode_file)

            proc = subprocess.run(
                [
                    "bash",
                    str(p["repo"] / "deploy" / "oasis" / "install.sh"),
                    "20261203-bbbbbbbbbbbb",
                    "b" * 64,
                    "c" * 12,
                ],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Auto-rolling back to 20261202-aaaaaaaaaaaa", proc.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve(), legacy_dir.resolve())
            self.assertTrue((legacy_dir / "systemd" / "aleph-tx-monitor.service").is_file())
            self.assertIn("# legacy unit marker", legacy_unit.read_text(encoding="utf-8"))
            self.assertTrue((p["opt_root"] / "releases" / "20261203-bbbbbbbbbbbb" / ".staging").exists())

    def test_stale_release_id_2xx_rolls_back_and_rollback_skips_staging(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            good_rel = "20261202-aaaaaaaaaaaa"
            good_dir = p["opt_root"] / "releases" / good_rel
            (good_dir / "systemd").mkdir(parents=True)
            (good_dir / "systemd" / "aleph-tx-monitor.service").write_text("# good\n", encoding="utf-8")
            (good_dir / ".verified").write_text(good_rel + "\n", encoding="utf-8")
            (good_dir / "release.json").write_text(json.dumps({"id": good_rel}) + "\n", encoding="utf-8")
            (p["opt_root"] / "current").symlink_to(good_dir)

            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("stale_release_id", encoding="utf-8")
            env = self._base_env(p, mode_file)

            proc = subprocess.run(
                [
                    "bash",
                    str(p["repo"] / "deploy" / "oasis" / "install.sh"),
                    "20261203-bbbbbbbbbbbb",
                    "b" * 64,
                    "c" * 12,
                ],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("stale status release.id=20261202-aaaaaaaaaaaa", proc.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve(), good_dir.resolve())

            # Install a valid newer release so we have two verified releases, plus a newer .staging dir.
            ok_rel = "20261203-cccccccccccc"
            mode_file.write_text("ok", encoding="utf-8")
            ok_proc = subprocess.run(
                [
                    "bash",
                    str(p["repo"] / "deploy" / "oasis" / "install.sh"),
                    ok_rel,
                    "d" * 64,
                    "e" * 12,
                ],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ok_proc.returncode, 0, msg=ok_proc.stderr)

            # Create an even newer .staging directory (must be skipped by no-arg rollback.sh).
            staging_newer = p["opt_root"] / "releases" / "20261204-dddddddddddd"
            (staging_newer / "systemd").mkdir(parents=True)
            (staging_newer / "systemd" / "aleph-tx-monitor.service").write_text("# incomplete\n", encoding="utf-8")
            (staging_newer / ".staging").touch()

            rb_dry = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run"],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_dry.returncode, 0, msg=rb_dry.stderr)
            self.assertIn(f"target={good_dir}", rb_dry.stdout)
            self.assertNotIn("20261204-dddddddddddd", rb_dry.stdout)

            # Removing .previous_verified_release and creating an unverified dir (even without .staging)
            # must still select the .verified good_dir and ignore unverified releases.
            prev_ptr = p["opt_root"] / ".previous_verified_release"
            if prev_ptr.exists():
                prev_ptr.unlink()
            unverified = p["opt_root"] / "releases" / "20261205-eeeeeeeeeeee"
            (unverified / "systemd").mkdir(parents=True)
            (unverified / "systemd" / "aleph-tx-monitor.service").write_text("# unverified\n", encoding="utf-8")
            rb_fallback = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run"],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_fallback.returncode, 0, msg=rb_fallback.stderr)
            self.assertIn(f"target={good_dir}", rb_fallback.stdout)
            self.assertNotIn("20261205-eeeeeeeeeeee", rb_fallback.stdout)

            # And if good_dir loses .verified too, both .previous_verified_release and explicit arg must fail closed.
            (good_dir / ".verified").unlink()
            prev_ptr.write_text(good_rel + "\n", encoding="utf-8")
            rb_fail = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run"],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_fail.returncode, 0)

            rb_explicit_unverified = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run", good_rel],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_explicit_unverified.returncode, 0)
            self.assertIn(".verified", rb_explicit_unverified.stderr)

            (good_dir / ".verified").write_text("wrong-release-id\n", encoding="utf-8")
            rb_wrong_id = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run", good_rel],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_wrong_id.returncode, 0)

            (good_dir / ".verified").write_text(good_rel + "\n", encoding="utf-8")
            rb_explicit_ok = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run", good_rel],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_explicit_ok.returncode, 0, msg=rb_explicit_ok.stderr)
            self.assertIn(f"target={good_dir}", rb_explicit_ok.stdout)

    def test_fresh_install_packages_sealed_gateway_and_passes_stdlib_smoke(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            proc = subprocess.run(
                [
                    "bash",
                    str(p["repo"] / "deploy" / "oasis" / "install.sh"),
                    "20261204-ffffffffffff",
                    "f" * 64,
                    "a" * 12,
                ],
                cwd=str(p["repo"]),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            gw_installed = p["opt_root"] / "current" / "scripts" / "aleph_sealed_eval_gateway.py"
            self.assertTrue(gw_installed.is_file())
            self.assertTrue(
                (p["opt_root"] / "current" / "scripts" / "dead_hypothesis_gate.py").is_file()
            )
            setup_sh = (REPO_ROOT / "deploy" / "sealed_holdout" / "setup_aleph_vault.sh").read_text(
                encoding="utf-8"
            )
            self.assertIn("current/scripts/aleph_sealed_eval_gateway.py", setup_sh)


if __name__ == "__main__":
    unittest.main()
