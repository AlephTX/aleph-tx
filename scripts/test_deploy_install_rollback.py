#!/usr/bin/env python3
"""Offline unit tests for Oasis bootstrap, installation and rollback."""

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
    def test_bootstrap_installs_missing_packages_without_upgrading_the_host(self) -> None:
        script = REPO_ROOT / "deploy" / "oasis" / "bootstrap.sh"
        # Run only the apt stanza. PATH has no real commands, including sudo.
        setup, separator, _ = script.read_text().partition('omz="$HOME/.oh-my-zsh"')
        self.assertTrue(separator)
        with exec_safe_tempdir() as tmp:
            run = subprocess.run(
                ["/bin/bash", "-c", 'sudo() { printf "%s\\n" "$*"; }\n' + setup],
                cwd=tmp,
                env={"HOME": str(tmp), "PATH": str(tmp)},
                text=True,
                capture_output=True,
                check=True,
                timeout=5,
            )
        calls = run.stdout.splitlines()
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0], "-n apt-get update")
        flags, install, packages = calls[1].partition(" install ")
        self.assertEqual(install, " install ")
        self.assertEqual(
            flags.split(),
            "-n env DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=l apt-get "
            "-o DPkg::Lock::Timeout=120 -y --no-remove --no-upgrade".split(),
        )
        self.assertTrue(packages.split())
        self.assertFalse(any(arg.startswith("-") for arg in packages.split()))

    def _prepare_fixture(self, tmp_root: Path) -> dict[str, Path]:
        repo = tmp_root / "repo"
        (repo / "deploy" / "oasis").mkdir(parents=True)
        for sh in (
            "install.sh",
            "rollback.sh",
            "release-lock-exec.sh",
            "release-state.sh",
            "check-stopped-units.sh",
            "monitor.py",
            "telemetry_store.py",
            "alerts.py",
            "quote_consumption.py",
            "archive_health.py",
            "sync_monitor_env.py",
            "preflight_node.py",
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
            "pair_basis",
            "entropy_lighter_basis",
            "arcus_lighter_basis",
            "arcus_rh_turnover",
            "cross_venue",
            "lighter_inventory_mm",
            "lighter_queue_mm",
        ):
            _make_exe(repo / "target" / "release" / b, "#!/bin/sh\nexit 0\n")
        for s in (
            "capture_timing",
            "archive_public_capture",
            "inventory_public_sources",
            "quant_lakehouse",
            "flywheel_sync",
            "perp_rolling_runner",
            "run_oos_validation_gate",
            "ant_rth_replay",
            "rth_ant_prereg_tool",
            "onboard_exchange_env",
            "verify_venue_readiness",
        ):
            _make_exe(repo / "scripts" / f"{s}.py", f"#!{sys.executable}\nprint('ok')\n")
        for real_script in (
            "aleph_sealed_eval_gateway.py",
            "dead_hypothesis_gate.py",
            "lakehouse_grid.py",
            "live_attribution.py",
            "pair_basis_attribution.py",
            "pair_basis_egress.py",
            "pair_basis_egress_checks.py",
            "pair_basis_egress_history.py",
            "pair_basis_egress_sample.py",
            "pair_basis_evidence.py",
            "pair_basis_journal.py",
            "pair_basis_stop_capacity.py",
            "pair_basis_stop_capture.py",
        ):
            shutil.copy2(
                REPO_ROOT / "scripts" / real_script,
                repo / "scripts" / real_script,
            )

        opt_root = tmp_root / "opt" / "aleph-tx"
        etc_dir = tmp_root / "etc" / "aleph-tx"
        systemd_dir = tmp_root / "etc" / "systemd" / "system"
        runtime_systemd_dir = tmp_root / "run" / "systemd" / "system"
        tmpfiles_dir = tmp_root / "etc" / "tmpfiles.d"
        polkit_dir = tmp_root / "etc" / "polkit-1" / "rules.d"
        needrestart_dir = tmp_root / "etc" / "needrestart" / "conf.d"
        fake_bin = tmp_root / "fake_bin"
        for d in (
            opt_root / "releases",
            etc_dir / "prereg",
            systemd_dir,
            runtime_systemd_dir,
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
            "runtime_systemd_dir": runtime_systemd_dir,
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
        env["ALEPH_RUNTIME_SYSTEMD_DIR"] = str(p["runtime_systemd_dir"])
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
if args[:1] == ["is-active"] and mode == "inactive_feeder" and args[-1] == "aleph-tx-feeder.service":
    sys.exit(3)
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
            self._seed_early_payload(legacy_dir)
            (legacy_dir / "release.json").write_text(json.dumps({"id": legacy_rel}) + "\n", encoding="utf-8")
            (p["opt_root"] / "current").symlink_to(legacy_dir)
            legacy_unit = p["systemd_dir"] / "aleph-tx-monitor.service"
            (p["systemd_dir"] / "aleph-tx-feeder.service").write_text("# legacy feeder\n")
            legacy_unit.write_text("# legacy unit marker\n", encoding="utf-8")
            unrelated_unit = p["systemd_dir"] / "aleph-tx-local.service"
            unrelated_unit.write_text("# local service\n")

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
            self.assertFalse((legacy_dir / "systemd" / unrelated_unit.name).exists())
            self.assertTrue(unrelated_unit.is_file())
            self.assertFalse((p["systemd_dir"] / "aleph-tx-flywheel.timer").exists())
            self.assertTrue((p["opt_root"] / "releases" / "20261203-bbbbbbbbbbbb" / ".staging").exists())

    def test_stale_release_id_2xx_rolls_back_and_rollback_skips_staging(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            good_rel = "20261202-aaaaaaaaaaaa"
            good_dir = p["opt_root"] / "releases" / good_rel
            (good_dir / "systemd").mkdir(parents=True)
            (good_dir / "systemd" / "aleph-tx-monitor.service").write_text("# good\n", encoding="utf-8")
            (good_dir / "systemd" / "aleph-tx-feeder.service").write_text("# feeder\n", encoding="utf-8")
            for legacy_trading in (
                "aleph-tx-live.service",
                "aleph-tx-arcus-xyz.service",
                "aleph-tx-pair-basis.service",
            ):
                (good_dir / "systemd" / legacy_trading).write_text(
                    f"[Unit]\nDescription=legacy {legacy_trading}\n"
                    "[Service]\nExecStart=/opt/aleph-tx/current/bin/lighter_inventory_mm\n",
                    encoding="utf-8",
                )
            (good_dir / ".verified").write_text(good_rel + "\n", encoding="utf-8")
            self._seed_early_payload(good_dir)
            # This pre-manifest archive retains the host's newer script consumers.
            self._seed_retained_scripts(good_dir)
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
            self.assertNotIn("missing_release_binary", proc.stderr)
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

    def _seed_retained_scripts(self, rel_dir: Path) -> None:
        (rel_dir / "scripts").mkdir()
        for name in ("alerts.py", "scripts/flywheel_sync.py", "scripts/perp_rolling_runner.py"):
            (rel_dir / name).write_text("# mock\n")

    def _seed_early_payload(self, rel_dir: Path) -> None:
        (rel_dir / "bin").mkdir(parents=True, exist_ok=True)
        for name in ("feeder-app", "perp-capture", "cross_venue", "lighter_inventory_mm"):
            _make_exe(rel_dir / "bin" / name, "#!/bin/sh\n")
        (rel_dir / "lib").mkdir(parents=True, exist_ok=True)
        (rel_dir / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"ELF")

    def _install(self, p, env, release, sha="b"):
        return subprocess.run(
            ["bash", str(p["repo"] / "deploy/oasis/install.sh"), release, sha * 64, "c" * 12],
            env=env, capture_output=True, text=True, check=False,
        )

    def test_markerless_current_requires_matching_healthy_services_and_archive(self) -> None:
        current_id, new_id = "20261203-bbbbbbbbbbbb", "20261204-ffffffffffff"
        cases = (
            "stale_release_id", "inactive_feeder", "partial_archive", "mismatched_unit", "staging",
            "archived_current", "healthy_archive",
        )
        for mode in cases:
            with self.subTest(mode=mode), exec_safe_tempdir() as tmp:
                p = self._prepare_fixture(Path(tmp))
                parent = "failed-releases" if mode == "archived_current" else "releases"
                current = p["opt_root"] / parent / current_id
                (current / "systemd").mkdir(parents=True)
                self._seed_early_payload(current)
                (current / "release.json").write_text(json.dumps({"id": current_id}))
                (p["opt_root"] / "current").symlink_to(current)
                for unit in ("aleph-tx-feeder.service", "aleph-tx-monitor.service"):
                    (current / "systemd" / unit).write_text("# previous\n")
                    (p["systemd_dir"] / unit).write_text("# previous\n")
                if mode == "partial_archive":
                    (current / "systemd/aleph-tx-feeder.service").unlink()
                if mode == "mismatched_unit":
                    (current / "systemd/aleph-tx-monitor.service").write_text("# interrupted copy\n")
                if mode == "staging":
                    (current / ".staging").touch()
                mode_file = Path(tmp) / "mode"
                mode_file.write_text(mode)
                proc = self._install(p, self._base_env(p, mode_file), new_id)
                if mode == "healthy_archive":
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual((current / ".verified").read_text().strip(), current_id)
                    self.assertEqual((p["opt_root"] / ".previous_verified_release").read_text().strip(), current_id)
                    continue
                self.assertNotEqual(proc.returncode, 0)
                self.assertFalse((current / ".verified").exists())
                self.assertFalse((p["opt_root"] / ".previous_verified_release").exists())
                self.assertEqual((p["opt_root"] / "current").resolve(), current)
                self.assertFalse((p["opt_root"] / "releases" / new_id).exists())

    def test_prepared_first_install_retry_and_active_release_identity(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode"
            mode_file.write_text("restart_fail_42")
            env = self._base_env(p, mode_file)
            release = "20261203-bbbbbbbbbbbb"
            dest = p["opt_root"] / "releases" / release
            self.assertNotEqual(self._install(p, env, release).returncode, 0)
            self.assertEqual((dest / ".staging").read_text().strip(), release)
            self.assertFalse((dest / ".verified").exists())
            mode_file.write_text("ok")
            self.assertNotEqual(self._install(p, env, release, sha="a").returncode, 0)
            self.assertFalse((dest / ".verified").exists())
            retry = self._install(p, env, release)
            self.assertEqual(retry.returncode, 0, retry.stderr)
            self.assertFalse((dest / ".staging").exists())
            self.assertEqual((dest / ".verified").read_text().strip(), release)
            self.assertEqual(self._install(p, env, release).returncode, 0)
            mode_file.write_text("stale_release_id")
            self.assertNotEqual(self._install(p, env, release).returncode, 0)

    def test_inactive_failed_attempt_is_archived_and_retry_is_eligible(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode"
            mode_file.write_text("ok")
            env = self._base_env(p, mode_file)
            good, new = "20261202-aaaaaaaaaaaa", "20261203-bbbbbbbbbbbb"
            self.assertEqual(self._install(p, env, good).returncode, 0)
            mode_file.write_text("restart_fail_42")
            self.assertNotEqual(self._install(p, env, new).returncode, 0)
            self.assertEqual((p["opt_root"] / "current").resolve().name, good)
            mode_file.write_text("ok")
            self.assertNotEqual(self._install(p, env, new, sha="f").returncode, 0)
            self.assertFalse((p["opt_root"] / "failed-releases").exists())
            retry = self._install(p, env, new)
            self.assertEqual(retry.returncode, 0, retry.stderr)
            archived = list((p["opt_root"] / "failed-releases").glob(f"*/{new}/.staging"))
            self.assertEqual(len(archived), 1)
            self.assertEqual((p["opt_root"] / ".previous_verified_release").read_text().strip(), good)
            rollback = subprocess.run(
                ["bash", str(p["opt_root"] / "current/rollback.sh"), "--dry-run"],
                env=env, text=True, capture_output=True, check=False,
            )
            self.assertEqual(rollback.returncode, 0, rollback.stderr)
            self.assertIn(f"/releases/{good}", rollback.stdout)

    def test_failed_rollback_retries_same_target_and_preserves_previous_pointer(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode"
            mode_file.write_text("ok")
            env = self._base_env(p, mode_file)
            older, latest = "20261203-bbbbbbbbbbbb", "20261204-ffffffffffff"
            for release in (older, latest):
                proc = self._install(p, env, release)
                self.assertEqual(proc.returncode, 0, proc.stderr)
            rollback = ["bash", str(p["repo"] / "deploy/oasis/rollback.sh")]
            mode_file.write_text("restart_fail_42")
            failure = subprocess.run(rollback, env=env, capture_output=True, text=True, check=False)
            self.assertNotEqual(failure.returncode, 0)
            self.assertEqual((p["opt_root"] / "current").resolve().name, older)
            self.assertTrue((p["opt_root"] / ".pending_rollback").is_file())
            self.assertNotEqual(self._install(p, env, latest).returncode, 0)
            mode_file.write_text("ok")
            retry = subprocess.run(rollback, env=env, capture_output=True, text=True, check=False)
            self.assertEqual(retry.returncode, 0, retry.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, older)
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())
            self.assertEqual((p["opt_root"] / ".previous_verified_release").read_text().strip(), latest)

    def test_concurrent_release_lock_precedes_mutations(self) -> None:
        import fcntl

        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode"
            mode_file.write_text("ok")
            env = self._base_env(p, mode_file)
            releases = p["opt_root"] / "releases"
            lock = os.open(releases, os.O_RDONLY)
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                proc = self._install(p, env, "20261204-ffffffffffff")
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("already in progress", proc.stderr)
                self.assertEqual(list(releases.iterdir()), [])
            finally:
                os.close(lock)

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
            self.assertTrue((p["opt_root"] / "current" / "quote_consumption.py").is_file())
            self.assertTrue(
                (p["opt_root"] / "current" / "scripts" / "dead_hypothesis_gate.py").is_file()
            )
            for dep in (
                "lakehouse_grid.py",
                "live_attribution.py",
                "pair_basis_attribution.py",
                "pair_basis_egress.py",
                "pair_basis_egress_checks.py",
                "pair_basis_egress_history.py",
                "pair_basis_egress_sample.py",
                "pair_basis_evidence.py",
                "pair_basis_journal.py",
                "pair_basis_stop_capacity.py",
                "pair_basis_stop_capture.py",
            ):
                self.assertTrue((p["opt_root"] / "current" / "scripts" / dep).is_file(), msg=dep)
            scripts_dir = p["opt_root"] / "current" / "scripts"
            for check_argv in (
                [sys.executable, "-E", "-S", "-B", str(scripts_dir / "dead_hypothesis_gate.py"), "--help"],
                [sys.executable, "-E", "-S", "-B", str(scripts_dir / "live_attribution.py"), "--help"],
                [sys.executable, "-E", "-S", "-B", str(scripts_dir / "pair_basis_egress.py"), "--help"],
                [
                    sys.executable,
                    "-E",
                    "-S",
                    "-B",
                    "-c",
                    (
                        f"import sys; sys.path.insert(0, {str(scripts_dir)!r}); "
                        "import pair_basis_attribution, pair_basis_egress"
                    ),
                ],
            ):
                smoke = subprocess.run(check_argv, capture_output=True, text=True, check=False)
                self.assertEqual(smoke.returncode, 0, msg=f"{check_argv}: {smoke.stderr}")
            setup_sh = (REPO_ROOT / "deploy" / "sealed_holdout" / "setup_aleph_vault.sh").read_text(
                encoding="utf-8"
            )
            self.assertIn("current/scripts/aleph_sealed_eval_gateway.py", setup_sh)

    def test_install_generates_sha256sums_and_rejects_tampered_binary_before_switching_current(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)

            good_rel = "20261202-aaaaaaaaaaaa"
            first = self._install(p, env, good_rel)
            self.assertEqual(first.returncode, 0, msg=first.stderr)
            good_dir = p["opt_root"] / "releases" / good_rel
            sums_path = good_dir / "SHA256SUMS"
            self.assertTrue(sums_path.is_file())
            sums_text = sums_path.read_text(encoding="utf-8")
            for expected_entry in (
                "bin/feeder-app",
                "bin/perp-capture",
                "bin/cross_venue",
                "bin/lighter_inventory_mm",
                "lib/lighter-signer-linux-amd64.so",
            ):
                self.assertIn(expected_entry, sums_text)

            # Tamper with a staged binary during the dry replay hook (after SHA256SUMS generation,
            # before activate_release switches `current`): install MUST fail closed without switching.
            _make_exe(
                p["repo"] / "target" / "release" / "cross_venue",
                "#!/bin/sh\n"
                "bin_dir=\"$(dirname -- \"$0\")\"\n"
                "printf '# tampered\\n' >> \"$bin_dir/lighter_inventory_mm\"\n"
                "exit 0\n",
            )
            tampered_rel = "20261204-cccccccccccc"
            tampered = self._install(p, env, tampered_rel, sha="d")
            self.assertNotEqual(tampered.returncode, 0)
            self.assertIn("SHA256SUMS verification failed", tampered.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve(), good_dir.resolve())
            self.assertFalse((p["opt_root"] / "releases" / tampered_rel / ".verified").exists())

            # Also verify resumed staging activation rejects an on-disk tamper before switching.
            _make_exe(p["repo"] / "target" / "release" / "cross_venue", "#!/bin/sh\nexit 0\n")
            retry_rel = "20261203-bbbbbbbbbbbb"
            mode_file.write_text("restart_fail_42", encoding="utf-8")
            first_try = self._install(p, env, retry_rel, sha="e")
            self.assertNotEqual(first_try.returncode, 0)
            # First-try rolled back to good_rel; simulate a staged release on current whose signer was tampered.
            retry_dir = p["opt_root"] / "releases" / retry_rel
            (retry_dir / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"TAMPERED")
            (p["opt_root"] / "current").unlink()
            (p["opt_root"] / "current").symlink_to(retry_dir)
            mode_file.write_text("ok", encoding="utf-8")
            resumed = self._install(p, env, retry_rel, sha="e")
            self.assertNotEqual(resumed.returncode, 0)
            self.assertIn("SHA256SUMS verification failed", resumed.stderr)
            self.assertFalse((retry_dir / ".verified").exists())

            # Truncated SHA256SUMS omitting a staged binary MUST fail closed on resumed activation.
            trunc_lines = [
                ln
                for ln in (retry_dir / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
                if "bin/lighter_inventory_mm" not in ln
            ]
            (retry_dir / "SHA256SUMS").write_text("\n".join(trunc_lines) + "\n", encoding="utf-8")
            resumed_trunc = self._install(p, env, retry_rel, sha="e")
            self.assertNotEqual(resumed_trunc.returncode, 0)
            self.assertIn("file manifest mismatch", resumed_trunc.stderr)
            self.assertFalse((retry_dir / ".verified").exists())

            # Symlinked SHA256SUMS MUST fail closed.
            sums_copy = Path(tmp) / "external_sums"
            sums_copy.write_text((good_dir / "SHA256SUMS").read_text(encoding="utf-8"), encoding="utf-8")
            (retry_dir / "SHA256SUMS").unlink()
            (retry_dir / "SHA256SUMS").symlink_to(sums_copy)
            resumed_sym = self._install(p, env, retry_rel, sha="e")
            self.assertNotEqual(resumed_sym.returncode, 0)
            self.assertIn("symlinked", resumed_sym.stderr)
            self.assertFalse((retry_dir / ".verified").exists())

    def test_archived_pre_pair_binaries_verify_against_their_own_manifest(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok")
            env = self._base_env(p, mode_file)
            rid = "20261201-aaaaaaaaaaaa"
            installed = self._install(p, env, rid)
            self.assertEqual(installed.returncode, 0, installed.stderr)
            release = p["opt_root"] / "releases" / rid
            (release / "release.json").write_text(json.dumps({"id": rid}))
            (release / "systemd-SHA256SUMS").unlink()
            manifest = release / "SHA256SUMS"
            for name in ("bin/pair_basis", "bin/lighter_queue_mm"):
                (release / name).unlink()
                lines = [line for line in manifest.read_text().splitlines() if not line.endswith("  " + name)]
                manifest.write_text("\n".join(lines) + "\n")
                verify = [
                    "bash", "-c", 'source "$1"; verify_release_sha256sums "$2" archive',
                    "_", str(release / "release-state.sh"), str(release),
                ]
                valid = subprocess.run(verify, env=env, capture_output=True, text=True)
                self.assertEqual(valid.returncode, 0, valid.stderr)
                feeder = release / "bin" / "feeder-app"
                original = feeder.read_bytes()
                feeder.write_bytes(original + b"!")
                bad = subprocess.run(verify, env=env, capture_output=True, text=True)
                self.assertNotEqual(bad.returncode, 0)
                self.assertIn("SHA256SUMS verification failed", bad.stderr)
                feeder.write_bytes(original)

    def test_install_ldd_gate_fails_closed_on_missing_shared_library_before_switching_current(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_INSTALL_CHECK_LDD"] = "1"
            env["LANG"] = "ja_JP.UTF-8"

            # Fake healthy `ldd` that verifies LC_ALL=C and LD_LIBRARY_PATH includes $release/lib.
            ldd_log = Path(tmp) / "ldd.log"
            _make_exe(
                p["fake_bin"] / "ldd",
                f"""#!{sys.executable}
import os, pathlib, sys
target = sys.argv[1]
ld_path = os.environ.get("LD_LIBRARY_PATH", "")
lc_all = os.environ.get("LC_ALL", "")
with open({str(ldd_log)!r}, "a", encoding="utf-8") as handle:
    handle.write(f"{{target}}|{{ld_path}}|{{lc_all}}\\n")
if pathlib.Path({str(mode_file)!r}).read_text(encoding="utf-8").strip() == "ldd_missing":
    print("\\tliblighter_missing.so => not found")
    sys.exit(0)
print("\\tlighter-signer-linux-amd64.so => /opt/aleph-tx/lib/lighter-signer-linux-amd64.so (0x00001000)")
sys.exit(0)
""",
            )

            good_rel = "20261202-aaaaaaaaaaaa"
            ok_proc = self._install(p, env, good_rel)
            self.assertEqual(ok_proc.returncode, 0, msg=ok_proc.stderr)
            good_dir = p["opt_root"] / "releases" / good_rel
            logged = ldd_log.read_text(encoding="utf-8")
            self.assertIn(str(good_dir / "lib"), logged)
            self.assertIn("|C\n", logged)
            self.assertIn(str(good_dir / "lib" / "lighter-signer-linux-amd64.so"), logged)

            # Now simulate a missing shared library reported by ldd -> MUST fail before switching current.
            mode_file.write_text("ldd_missing", encoding="utf-8")
            bad_rel = "20261203-bbbbbbbbbbbb"
            bad_proc = self._install(p, env, bad_rel, sha="d")
            self.assertNotEqual(bad_proc.returncode, 0)
            self.assertIn("Unresolved dynamic library dependency", bad_proc.stderr)
            self.assertIn("not found", bad_proc.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve(), good_dir.resolve())
            self.assertFalse((p["opt_root"] / "releases" / bad_rel / ".verified").exists())

    def test_install_auto_rollback_and_standalone_rollback_preserve_all_mask_forms(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"

            # Replace fake systemctl with a state-aware implementation covering all mask types and unknown masks.
            _make_exe(
                p["fake_bin"] / "systemctl",
                f"""#!{sys.executable}
import os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
current = pathlib.Path(os.environ["ALEPH_OPT_ROOT"]) / "current"
if args[:1] == ["show"]:
    unit = args[-1]
    if "@." in unit:
        sys.exit(1)
    if mode == "unknown_mask" and unit == "aleph-tx-live.service":
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked")
        sys.exit(0)
    if mode == "masked_active" and unit == "aleph-tx-live.service":
        print("LoadState=masked\\nActiveState=active\\nUnitFileState=masked")
        sys.exit(0)
    etc_dir = pathlib.Path(os.environ["ALEPH_SYSTEMD_DIR"])
    run_dir = pathlib.Path(os.environ["ALEPH_RUNTIME_SYSTEMD_DIR"])
    lookup = unit.replace("@aleph-mask-probe.", "@.")
    ep, rp = etc_dir / lookup, run_dir / lookup
    def is_mask(pth: pathlib.Path) -> bool:
        if pth.is_symlink():
            return os.readlink(pth) == "/dev/null" or str(pth.resolve(strict=False)) == "/dev/null"
        return pth.is_file() and pth.stat().st_size == 0
    if is_mask(ep):
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked")
    elif not ep.exists() and not ep.is_symlink() and is_mask(rp):
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked-runtime")
    else:
        print("LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled")
    sys.exit(0)
if args[:1] == ["restart"]:
    target_name = current.resolve().name if current.exists() else ""
    if mode == "restart_fail_42" and target_name == "20261203-bbbbbbbbbbbb":
        sys.exit(42)
sys.exit(0)
""",
            )

            sysd = p["systemd_dir"]
            run_sysd = p["runtime_systemd_dir"]
            (sysd / "aleph-tx-live.service").symlink_to("/dev/null")
            (sysd / "aleph-tx-arcus-xyz.service").write_bytes(b"")
            (run_sysd / "aleph-tx-flywheel.service").symlink_to("/dev/null")

            def assert_masks_intact() -> None:
                self.assertTrue((sysd / "aleph-tx-live.service").is_symlink())
                self.assertEqual(os.readlink(sysd / "aleph-tx-live.service"), "/dev/null")
                arcus = sysd / "aleph-tx-arcus-xyz.service"
                self.assertTrue(arcus.is_file() and not arcus.is_symlink())
                self.assertEqual(arcus.stat().st_size, 0)
                self.assertFalse(
                    (sysd / "aleph-tx-flywheel.service").exists()
                    or (sysd / "aleph-tx-flywheel.service").is_symlink()
                )
                self.assertTrue((run_sysd / "aleph-tx-flywheel.service").is_symlink())

            # 1) Initial install preserves all 3 mask forms.
            r1 = "20261202-aaaaaaaaaaaa"
            p1 = self._install(p, env, r1, sha="a")
            self.assertEqual(p1.returncode, 0, msg=p1.stderr)
            assert_masks_intact()

            # 2) Failed upgrade triggering auto-rollback preserves all 3 mask forms.
            r2 = "20261203-bbbbbbbbbbbb"
            mode_file.write_text("restart_fail_42", encoding="utf-8")
            p2 = self._install(p, env, r2, sha="b")
            self.assertNotEqual(p2.returncode, 0)
            self.assertIn(f"Auto-rolling back to {r1}", p2.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            assert_masks_intact()

            # 3) Successful upgrade + standalone rollback preserves all 3 mask forms.
            r3 = "20261204-cccccccccccc"
            mode_file.write_text("ok", encoding="utf-8")
            p3 = self._install(p, env, r3, sha="c")
            self.assertEqual(p3.returncode, 0, msg=p3.stderr)
            assert_masks_intact()

            rb = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r1],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb.returncode, 0, msg=rb.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            assert_masks_intact()

            # 4) Unknown mask source (removing /etc symlink while systemd still reports masked) MUST fail closed
            # BEFORE flipping current symlink!
            (sysd / "aleph-tx-live.service").unlink()
            mode_file.write_text("unknown_mask", encoding="utf-8")
            r4 = "20261205-dddddddddddd"
            p4 = self._install(p, env, r4, sha="d")
            self.assertNotEqual(p4.returncode, 0)
            self.assertIn("unverified mask source", p4.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertFalse((sysd / "aleph-tx-live.service").exists())

    def test_install_blocks_mid_flight_active_trading_toctou_mask_masked_core_and_broken_rollback(
        self,
    ) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
            state_file = Path(tmp) / "ctl_state.json"
            actions_log = Path(tmp) / "ctl_actions.log"
            state_file.write_text("{}", encoding="utf-8")

            _make_exe(
                p["fake_bin"] / "systemctl",
                f"""#!{sys.executable}
import json, os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
state_p = pathlib.Path({str(state_file)!r})
counts = json.loads(state_p.read_text(encoding="utf-8"))
if args[:1] in (["enable"], ["restart"], ["daemon-reload"]):
    with open({str(actions_log)!r}, "a", encoding="utf-8") as fh:
        fh.write(" ".join(args) + "\\n")
if args[:1] == ["show"]:
    unit = args[-1]
    counts[unit] = counts.get(unit, 0) + 1
    state_p.write_text(json.dumps(counts), encoding="utf-8")
    if "@." in unit:
        sys.exit(1)
    if mode == "trading_becomes_active" and unit == "aleph-tx-pair-basis.service" and counts[unit] >= 2:
        print("LoadState=loaded\\nActiveState=active\\nUnitFileState=enabled")
        sys.exit(0)
    if mode == "toctou_mask" and unit == "aleph-perp-capture-bulk.service":
        pb = pathlib.Path(os.environ["ALEPH_SYSTEMD_DIR"]) / "aleph-tx-pair-basis.service"
        if pb.exists() or pb.is_symlink():
            pb.unlink()
        pb.symlink_to("/dev/null")
    if mode == "monitor_fail_second" and unit == "aleph-tx-monitor.service" and counts[unit] >= 2:
        sys.exit(7)
    if mode == "restart_and_rollback_fail" and unit == "aleph-tx-monitor.service" and counts[unit] >= 3:
        sys.exit(7)
    etc_dir = pathlib.Path(os.environ["ALEPH_SYSTEMD_DIR"])
    run_dir = pathlib.Path(os.environ["ALEPH_RUNTIME_SYSTEMD_DIR"])
    lookup = unit.replace("@aleph-mask-probe.", "@.")
    ep, rp = etc_dir / lookup, run_dir / lookup
    def is_mask(pth: pathlib.Path) -> bool:
        if pth.is_symlink():
            return os.readlink(pth) == "/dev/null" or str(pth.resolve(strict=False)) == "/dev/null"
        return pth.is_file() and pth.stat().st_size == 0
    if is_mask(ep):
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked")
    elif not ep.exists() and not ep.is_symlink() and is_mask(rp):
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked-runtime")
    else:
        print("LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled")
    sys.exit(0)
if args[:1] == ["restart"] and mode == "restart_and_rollback_fail":
    sys.exit(42)
sys.exit(0)
""",
            )

            # Seed verified r1.
            r1 = "20261202-aaaaaaaaaaaa"
            self.assertEqual(self._install(p, env, r1, sha="a").returncode, 0)
            sysd = p["systemd_dir"]

            # R5-a: pair-basis returns inactive on initial check, then loaded/active inside lock -> MUST block switch!
            state_file.write_text("{}", encoding="utf-8")
            actions_log.write_text("", encoding="utf-8")
            mode_file.write_text("trading_becomes_active", encoding="utf-8")
            p_act = self._install(p, env, "20261203-bbbbbbbbbbbb", sha="b")
            self.assertNotEqual(p_act.returncode, 0)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertEqual(actions_log.read_text(encoding="utf-8").strip(), "")
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())

            # R5-b: /dev/null symlink created mid-scan for pair-basis -> MUST preserve mask, abort, no switch!
            state_file.write_text("{}", encoding="utf-8")
            actions_log.write_text("", encoding="utf-8")
            mode_file.write_text("toctou_mask", encoding="utf-8")
            p_toc = self._install(p, env, "20261204-cccccccccccc", sha="c")
            self.assertNotEqual(p_toc.returncode, 0)
            self.assertIn("Mask appeared for aleph-tx-pair-basis.service", p_toc.stderr)
            self.assertTrue((sysd / "aleph-tx-pair-basis.service").is_symlink())
            self.assertEqual(os.readlink(sysd / "aleph-tx-pair-basis.service"), "/dev/null")
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            # Clear pending rollback if auto-rollback ran cleanly; restore pair-basis for next checks.
            if (p["opt_root"] / ".pending_rollback").exists():
                (p["opt_root"] / ".pending_rollback").unlink()
            (sysd / "aleph-tx-pair-basis.service").unlink()
            (sysd / "aleph-tx-pair-basis.service").write_text("[Unit]\nDescription=r1\n", encoding="utf-8")

            # R6-2: pre-masked required core service (monitor) -> fail BEFORE mutating units or current!
            state_file.write_text("{}", encoding="utf-8")
            actions_log.write_text("", encoding="utf-8")
            mode_file.write_text("ok", encoding="utf-8")
            mon_unit = sysd / "aleph-tx-monitor.service"
            saved_mon = mon_unit.read_text(encoding="utf-8")
            mon_unit.unlink()
            mon_unit.symlink_to("/dev/null")
            p_mon_mask = self._install(p, env, "20261205-dddddddddddd", sha="d")
            self.assertNotEqual(p_mon_mask.returncode, 0)
            self.assertIn("Required core service aleph-tx-monitor.service is masked", p_mon_mask.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertEqual(actions_log.read_text(encoding="utf-8").strip(), "")
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())
            mon_unit.unlink()
            mon_unit.write_text(saved_mon, encoding="utf-8")

            # R6-1: monitor 1st query succeeds, 2nd+ returns rc=7 -> current stays on verified r1,
            #       .pending_rollback blocks new installs, and recovery succeeds once systemd recovers!
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("monitor_fail_second", encoding="utf-8")
            r6 = "20261206-eeeeeeeeeeee"
            p_m2 = self._install(p, env, r6, sha="e")
            self.assertNotEqual(p_m2.returncode, 0)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertTrue((p["opt_root"] / ".pending_rollback").is_file())
            self.assertEqual(
                (p["opt_root"] / ".pending_rollback").read_text(encoding="utf-8").splitlines(),
                [r1, r6],
            )
            # Subsequent install is blocked while .pending_rollback exists.
            mode_file.write_text("ok", encoding="utf-8")
            p_blocked = self._install(p, env, "20261207-ffffffffffff", sha="f")
            self.assertNotEqual(p_blocked.returncode, 0)
            self.assertIn("pending rollback", p_blocked.stderr)
            # R7: rollback --dry-run under rc=7 fails closed with zero [dry-run] plan!
            state_file.write_text(json.dumps({"aleph-tx-monitor.service": 5}), encoding="utf-8")
            mode_file.write_text("monitor_fail_second", encoding="utf-8")
            rb_dry_fail = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh"), "--dry-run"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_dry_fail.returncode, 0)
            self.assertNotIn("[dry-run]", rb_dry_fail.stdout)
            # Once healthy, rollback.sh recovers cleanly and clears .pending_rollback.
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("ok", encoding="utf-8")
            rb_ok = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh")],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_ok.returncode, 0, rb_ok.stderr)
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)

            # R6-3: failure AFTER current flips (restart fails + rollback fails) leaves durable .pending_rollback!
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("restart_and_rollback_fail", encoding="utf-8")
            r8 = "20261208-111111111111"
            p_rf = self._install(p, env, r8, sha="1")
            self.assertNotEqual(p_rf.returncode, 0)
            self.assertTrue((p["opt_root"] / ".pending_rollback").is_file())
            self.assertEqual(
                (p["opt_root"] / ".pending_rollback").read_text(encoding="utf-8").splitlines(),
                [r1, r8],
            )
            mode_file.write_text("ok", encoding="utf-8")
            rb_rec = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh")],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_rec.returncode, 0, rb_rec.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())

    def test_release_lock_exec_mutex_and_late_active_trading_cutover_guard(self) -> None:
        import fcntl
        import time

        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
            state_file = Path(tmp) / "ctl_state.json"
            actions_log = Path(tmp) / "ctl_actions.log"
            state_file.write_text("{}", encoding="utf-8")

            _make_exe(
                p["fake_bin"] / "systemctl",
                f"""#!{sys.executable}
import json, os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
state_p = pathlib.Path({str(state_file)!r})
counts = json.loads(state_p.read_text(encoding="utf-8"))
if args[:1] in (["enable"], ["restart"], ["daemon-reload"]):
    with open({str(actions_log)!r}, "a", encoding="utf-8") as fh:
        fh.write(" ".join(args) + "\\n")
if args[:1] == ["show"]:
    unit = args[-1]
    counts[unit] = counts.get(unit, 0) + 1
    state_p.write_text(json.dumps(counts), encoding="utf-8")
    if "@." in unit:
        sys.exit(1)
    if mode == "active_before_check" and unit == "aleph-tx-pair-basis.service":
        print("LoadState=loaded\\nActiveState=active\\nUnitFileState=enabled")
        sys.exit(0)
    # Late activation AFTER pair-basis's own per-unit write check completes (triggered on flywheel).
    if mode == "late_active_after_unit_write":
        if unit == "aleph-tx-flywheel.service" and counts[unit] >= 2:
            counts["late_armed"] = 1
            state_p.write_text(json.dumps(counts), encoding="utf-8")
        if unit == "aleph-tx-pair-basis.service" and counts.get("late_armed"):
            print("LoadState=loaded\\nActiveState=active\\nUnitFileState=enabled")
            sys.exit(0)
    print("LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled")
    sys.exit(0)
sys.exit(0)
""",
            )

            r1 = "20261202-aaaaaaaaaaaa"
            r2 = "20261203-bbbbbbbbbbbb"
            self.assertEqual(self._install(p, env, r1, sha="a").returncode, 0)
            self.assertEqual(self._install(p, env, r2, sha="b").returncode, 0)
            lock_exec = p["opt_root"] / "current" / "release-lock-exec.sh"
            self.assertTrue(lock_exec.is_file())

            # 1) Real kernel flock mutual exclusion: while LOCK_EX is held, release-lock-exec.sh refuses to start.
            releases = p["opt_root"] / "releases"
            ex_fd = os.open(releases, os.O_RDONLY)
            try:
                fcntl.flock(ex_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                blocked_start = subprocess.run(
                    ["bash", str(lock_exec), sys.executable, "-c", "print('SHOULD_NOT_RUN')"],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(blocked_start.returncode, 0)
                self.assertNotIn("SHOULD_NOT_RUN", blocked_start.stdout)
            finally:
                os.close(ex_fd)

            # 2) While two wrapped trading processes hold LOCK_SH, they coexist AND block install.sh & rollback.sh!
            ready1 = Path(tmp) / "ready1"
            ready2 = Path(tmp) / "ready2"
            hold_code = (
                "import os, pathlib, sys, time; "
                "pathlib.Path(sys.argv[1]).write_text(str(os.getpid()), encoding='utf-8'); "
                "time.sleep(15)"
            )
            child1 = subprocess.Popen(["bash", str(lock_exec), sys.executable, "-c", hold_code, str(ready1)], env=env)
            child2 = subprocess.Popen(["bash", str(lock_exec), sys.executable, "-c", hold_code, str(ready2)], env=env)
            try:
                for rf in (ready1, ready2):
                    for _ in range(100):
                        if rf.exists():
                            break
                        time.sleep(0.05)
                    self.assertTrue(rf.exists(), f"{rf} failed to start under LOCK_SH")
                # exec preserves MainPID (target python process IS the Popen PID).
                self.assertEqual(int(ready1.read_text(encoding="utf-8")), child1.pid)
                self.assertEqual(int(ready2.read_text(encoding="utf-8")), child2.pid)
                # Both install.sh and rollback.sh must immediately fail on LOCK_EX contention.
                ins_blocked = self._install(p, env, "20261204-cccccccccccc", sha="c")
                self.assertNotEqual(ins_blocked.returncode, 0)
                self.assertIn("already in progress", ins_blocked.stderr)
                rb_blocked = subprocess.run(
                    ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r1],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(rb_blocked.returncode, 0)
                self.assertIn("already in progress", rb_blocked.stderr)
            finally:
                child1.terminate()
                child2.terminate()
                child1.wait(timeout=5)
                child2.wait(timeout=5)

            # 3) Timing 1 (active before initial check): blocked cleanly with zero mutations.
            state_file.write_text("{}", encoding="utf-8")
            actions_log.write_text("", encoding="utf-8")
            mode_file.write_text("active_before_check", encoding="utf-8")
            p_pre = self._install(p, env, "20261204-cccccccccccc", sha="c")
            self.assertNotEqual(p_pre.returncode, 0)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r2)
            self.assertEqual(actions_log.read_text(encoding="utf-8").strip(), "")

            # 4) Timing 3 (late active AFTER pair-basis write check, before current flip):
            #    install.sh aborts BEFORE flipping current or calling daemon-reload/restart,
            #    preserving .pending_rollback for clean recovery once stopped.
            state_file.write_text("{}", encoding="utf-8")
            actions_log.write_text("", encoding="utf-8")
            mode_file.write_text("late_active_after_unit_write", encoding="utf-8")
            r3 = "20261205-dddddddddddd"
            p_late = self._install(p, env, r3, sha="d")
            self.assertNotEqual(p_late.returncode, 0)
            self.assertIn("aborting switch", p_late.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r2)
            self.assertEqual(actions_log.read_text(encoding="utf-8").strip(), "")
            self.assertTrue((p["opt_root"] / ".pending_rollback").is_file())
            # Standalone rollback under the SAME late-active timing ALSO aborts before flipping current!
            state_file.write_text("{}", encoding="utf-8")
            actions_log.write_text("", encoding="utf-8")
            rb_late = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh")],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_late.returncode, 0)
            self.assertIn("aborting rollback switch", rb_late.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r2)
            self.assertEqual(actions_log.read_text(encoding="utf-8").strip(), "")
            self.assertTrue((p["opt_root"] / ".pending_rollback").is_file())
            # Once trading unit is stopped, rollback completes cleanly and clears .pending_rollback.
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("ok", encoding="utf-8")
            rb_ok = subprocess.run(
                ["bash", str(p["repo"] / "deploy" / "oasis" / "rollback.sh")],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_ok.returncode, 0, rb_ok.stderr)
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())
            self.assertEqual((p["opt_root"] / "current").resolve().name, r2)

    def test_rollback_archive_integrity_blocks_corrupt_archive_and_preserves_legitimate_add_remove(
        self,
    ) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"

            r_a = "20261202-aaaaaaaaaaaa"
            r_b = "20261203-bbbbbbbbbbbb"
            self.assertEqual(self._install(p, env, r_a, sha="a").returncode, 0)
            # Tag release B feeder & pair-basis so any unintended write during failed rollback is detectable.
            (p["repo"] / "deploy" / "oasis" / "aleph-tx-feeder.service").write_text(
                (p["repo"] / "deploy" / "oasis" / "aleph-tx-feeder.service").read_text(encoding="utf-8")
                + "# marker-B\n",
                encoding="utf-8",
            )
            self.assertEqual(self._install(p, env, r_b, sha="b").returncode, 0)

            dir_a = p["opt_root"] / "releases" / r_a
            sysd = p["systemd_dir"]
            orig_a_pb = (dir_a / "systemd" / "aleph-tx-pair-basis.service").read_bytes()
            orig_a_sums = (dir_a / "systemd-SHA256SUMS").read_bytes()
            feeder_b = (sysd / "aleph-tx-feeder.service").read_bytes()
            pb_b = (sysd / "aleph-tx-pair-basis.service").read_bytes()
            self.assertIn(b"# marker-B", feeder_b)

            def assert_corrupt_rejected(label: str) -> None:
                dry = subprocess.run(
                    ["bash", str(p["opt_root"] / "current" / "rollback.sh"), "--dry-run", r_a],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(dry.returncode, 0, f"{label}: dry-run should fail")
                self.assertNotIn("[dry-run]", dry.stdout, f"{label}: dry-run leaked plan")
                run = subprocess.run(
                    ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r_a],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(run.returncode, 0, f"{label}: rollback should fail")
                self.assertEqual((p["opt_root"] / "current").resolve().name, r_b, label)
                self.assertEqual((sysd / "aleph-tx-feeder.service").read_bytes(), feeder_b, f"{label}: feeder mutated")
                self.assertTrue((sysd / "aleph-tx-pair-basis.service").is_file(), f"{label}: pair-basis deleted!")
                self.assertEqual((sysd / "aleph-tx-pair-basis.service").read_bytes(), pb_b, label)
                self.assertFalse((p["opt_root"] / ".pending_rollback").exists(), label)

            for name in ("bin/pair_basis", "lib/lighter-signer-linux-amd64.so"):
                binary = dir_a / name
                original = binary.read_bytes()
                binary.write_bytes(original + b"!")
                assert_corrupt_rejected(name)
                binary.write_bytes(original)

            manifest = dir_a / "SHA256SUMS"
            original_sums = manifest.read_bytes()
            manifest.unlink()
            assert_corrupt_rejected("missing binary manifest")
            manifest.symlink_to(p["opt_root"] / "current" / "SHA256SUMS")
            assert_corrupt_rejected("symlinked binary manifest")
            manifest.unlink()
            manifest.write_bytes(original_sums + original_sums)
            assert_corrupt_rejected("duplicate binary manifest entries")
            manifest.write_bytes(original_sums)

            pb_a = dir_a / "systemd" / "aleph-tx-pair-basis.service"
            # 1) Deleted archived unit
            pb_a.unlink()
            assert_corrupt_rejected("deleted_unit")
            # 2) Truncated (0-byte) archived unit
            pb_a.write_bytes(b"")
            assert_corrupt_rejected("truncated_unit")
            # 3) Symlinked archived unit
            ext = Path(tmp) / "ext.service"
            ext.write_text("[Unit]\nDescription=ext\n", encoding="utf-8")
            pb_a.unlink()
            pb_a.symlink_to(ext)
            assert_corrupt_rejected("symlink_unit")
            # 4) Missing systemd-SHA256SUMS on modern release
            pb_a.unlink()
            pb_a.write_bytes(orig_a_pb)
            (dir_a / "systemd-SHA256SUMS").unlink()
            assert_corrupt_rejected("deleted_manifest")

            # Restore A manifest -> rollback succeeds cleanly!
            (dir_a / "systemd-SHA256SUMS").write_bytes(orig_a_sums)
            rb_ok = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r_a],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_ok.returncode, 0, rb_ok.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_a)
            self.assertNotIn(b"# marker-B", (sysd / "aleph-tx-feeder.service").read_bytes())

            # 5) Pre-manifest 295741b3..40002c31 release WITH binary SHA256SUMS (no systemd-SHA256SUMS)
            #    and its own unwrapped trading units (omitting a newer non-wrapper capture unit)
            #    must support BOTH rollback TO it (without auto-deleting missing units) AND upgrade FROM it!
            r_leg = "20261201-000000000000"
            dir_leg = p["opt_root"] / "releases" / r_leg
            (dir_leg / "systemd").mkdir(parents=True)
            (dir_leg / "systemd" / "aleph-tx-feeder.service").write_text("# legacy feeder\n", encoding="utf-8")
            (dir_leg / "systemd" / "aleph-tx-monitor.service").write_text("# legacy monitor\n", encoding="utf-8")
            for legacy_trading in (
                "aleph-tx-live.service",
                "aleph-tx-arcus-xyz.service",
                "aleph-tx-pair-basis.service",
            ):
                (dir_leg / "systemd" / legacy_trading).write_text(
                    "[Service]\nExecStart=/opt/aleph-tx/current/bin/pair_basis\n",
                    encoding="utf-8",
                )
            # The retained capture unit still consumes the release's Python runner.
            for folder in ("bin", "lib", "scripts"):
                shutil.copytree(dir_a / folder, dir_leg / folder)
            shutil.copy2(dir_a / "alerts.py", dir_leg / "alerts.py")
            shutil.copy2(dir_a / "SHA256SUMS", dir_leg / "SHA256SUMS")
            (dir_leg / "release.json").write_text(json.dumps({"id": r_leg}) + "\n", encoding="utf-8")
            (dir_leg / ".verified").write_text(r_leg + "\n", encoding="utf-8")
            rb_leg = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r_leg],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_leg.returncode, 0, rb_leg.stderr)
            self.assertIn("Refusing to auto-delete aleph-perp-capture-bulk.service", rb_leg.stderr)
            self.assertTrue((sysd / "aleph-perp-capture-bulk.service").is_file())
            # Upgrading FROM that pre-manifest release WITH SHA256SUMS must NOT be bricked!
            r_next = "20261209-999999999999"
            up_from_leg = self._install(p, env, r_next, sha="9")
            self.assertEqual(up_from_leg.returncode, 0, up_from_leg.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_next)

            # 5b) Ancient manifestless release missing BOTH a wrapped trading unit AND release-lock-exec.sh
            #     would leave an installed unit referencing a nonexistent wrapper -> MUST fail closed!
            r_ancient = "20261201-111111111111"
            dir_anc = p["opt_root"] / "releases" / r_ancient
            (dir_anc / "systemd").mkdir(parents=True)
            (dir_anc / "systemd" / "aleph-tx-feeder.service").write_text("# ancient feeder\n", encoding="utf-8")
            (dir_anc / "systemd" / "aleph-tx-monitor.service").write_text("# ancient monitor\n", encoding="utf-8")
            (dir_anc / "release.json").write_text(json.dumps({"id": r_ancient}) + "\n", encoding="utf-8")
            self._seed_early_payload(dir_anc)
            (dir_anc / ".verified").write_text(r_ancient + "\n", encoding="utf-8")
            feeder_before_anc = (sysd / "aleph-tx-feeder.service").read_bytes()
            for args in (["--dry-run", r_ancient], [r_ancient]):
                rb_anc = subprocess.run(
                    ["bash", str(p["opt_root"] / "current" / "rollback.sh"), *args],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(rb_anc.returncode, 0)
                self.assertIn("release-lock-exec.sh", rb_anc.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_next)
            self.assertEqual((sysd / "aleph-tx-feeder.service").read_bytes(), feeder_before_anc)

            # 6) Corrupt (malformed JSON) or symlinked release.json must fail closed with zero writes!
            orig_a_rj = (dir_a / "release.json").read_bytes()
            feeder_next = (sysd / "aleph-tx-feeder.service").read_bytes()
            (dir_a / "release.json").write_text("{corrupt json", encoding="utf-8")
            for args in (["--dry-run", r_a], [r_a]):
                bad_rj = subprocess.run(
                    ["bash", str(p["opt_root"] / "current" / "rollback.sh"), *args],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(bad_rj.returncode, 0)
                self.assertNotIn("[dry-run]", bad_rj.stdout)
            ext_rj = Path(tmp) / "ext_release.json"
            ext_rj.write_text(json.dumps({"id": r_a}) + "\n", encoding="utf-8")
            (dir_a / "release.json").unlink()
            (dir_a / "release.json").symlink_to(ext_rj)
            for args in (["--dry-run", r_a], [r_a]):
                sym_rj = subprocess.run(
                    ["bash", str(p["opt_root"] / "current" / "rollback.sh"), *args],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(sym_rj.returncode, 0)
                self.assertNotIn("[dry-run]", sym_rj.stdout)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_next)
            self.assertEqual((sysd / "aleph-tx-feeder.service").read_bytes(), feeder_next)
            (dir_a / "release.json").unlink()
            (dir_a / "release.json").write_bytes(orig_a_rj)

    def test_first_install_mid_unit_failure_writes_pending_install_and_blocks_different_release(
        self,
    ) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("monitor_fail_second", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
            state_file = Path(tmp) / "ctl_state.json"
            state_file.write_text("{}", encoding="utf-8")

            _make_exe(
                p["fake_bin"] / "systemctl",
                f"""#!{sys.executable}
import json, os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
state_p = pathlib.Path({str(state_file)!r})
counts = json.loads(state_p.read_text(encoding="utf-8"))
if args[:1] == ["show"]:
    unit = args[-1]
    counts[unit] = counts.get(unit, 0) + 1
    state_p.write_text(json.dumps(counts), encoding="utf-8")
    if mode == "monitor_fail_second" and unit == "aleph-tx-monitor.service" and counts[unit] >= 2:
        sys.exit(7)
    print("LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled")
    sys.exit(0)
sys.exit(0)
""",
            )

            r1 = "20261203-bbbbbbbbbbbb"
            r2 = "20261204-cccccccccccc"
            first = self._install(p, env, r1, sha="b")
            self.assertNotEqual(first.returncode, 0)
            self.assertFalse((p["opt_root"] / "current").exists())
            self.assertTrue((p["systemd_dir"] / "aleph-tx-feeder.service").is_file())
            self.assertTrue((p["opt_root"] / ".pending_install").is_file())
            self.assertEqual((p["opt_root"] / ".pending_install").read_text(encoding="utf-8").strip(), r1)

            # Switching to a different release ID MUST be blocked until the incomplete first install is resolved.
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("ok", encoding="utf-8")
            other = self._install(p, env, r2, sha="c")
            self.assertNotEqual(other.returncode, 0)
            self.assertIn("Incomplete first install", other.stderr)
            self.assertFalse((p["opt_root"] / "releases" / r2).exists())

            # Retrying the same release with mismatched metadata is blocked.
            wrong_meta = self._install(p, env, r1, sha="f")
            self.assertNotEqual(wrong_meta.returncode, 0)

            # Retrying the same release with matching metadata completes cleanly and clears .pending_install.
            resumed = self._install(p, env, r1, sha="b")
            self.assertEqual(resumed.returncode, 0, resumed.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertFalse((p["opt_root"] / ".pending_install").exists())
            self.assertEqual((p["opt_root"] / "releases" / r1 / ".verified").read_text(encoding="utf-8").strip(), r1)

    def test_pre_upgrade_corrupt_rollback_candidate_and_wrapper_and_bash_n_fail_closed(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"

            r_a = "20261203-aaaaaaaaaaaa"
            r_b = "20261204-bbbbbbbbbbbb"
            self.assertEqual(self._install(p, env, r_a, sha="a").returncode, 0)
            dir_a = p["opt_root"] / "releases" / r_a
            sysd = p["systemd_dir"]
            rj_a = json.loads((dir_a / "release.json").read_text(encoding="utf-8"))
            self.assertEqual(rj_a.get("systemd_manifest_version"), 2)
            self.assertIn("  release-lock-exec.sh", (dir_a / "systemd-SHA256SUMS").read_text(encoding="utf-8"))

            orig_pb = (dir_a / "systemd" / "aleph-tx-pair-basis.service").read_bytes()
            orig_wrapper = (dir_a / "release-lock-exec.sh").read_bytes()
            orig_sums = (dir_a / "systemd-SHA256SUMS").read_bytes()
            orig_rj = (dir_a / "release.json").read_bytes()
            feeder_a = (sysd / "aleph-tx-feeder.service").read_bytes()

            binary = dir_a / "bin" / "pair_basis"
            original = binary.read_bytes()
            binary.write_bytes(original + b"!")
            for rel, sha in ((r_a, "a"), (r_b, "b")):
                failed = self._install(p, env, rel, sha=sha)
                self.assertNotEqual(failed.returncode, 0)
                self.assertIn("SHA256SUMS verification failed", failed.stderr)
                self.assertEqual((p["opt_root"] / "current").resolve(), dir_a.resolve())
                self.assertFalse((p["opt_root"] / "releases" / r_b).exists())
                self.assertFalse((p["opt_root"] / ".pending_rollback").exists())
                self.assertEqual((sysd / "aleph-tx-feeder.service").read_bytes(), feeder_a)
            binary.write_bytes(original)

            # P1-2: Corrupt active release A (deleted archived unit) MUST fail BOTH same-release re-verify
            # AND upgrade to B BEFORE staging B or mutating systemd/current!
            (dir_a / "systemd" / "aleph-tx-pair-basis.service").unlink()
            reverify_bad = self._install(p, env, r_a, sha="a")
            self.assertNotEqual(reverify_bad.returncode, 0)
            self.assertIn("systemd-SHA256SUMS verification failed", reverify_bad.stderr)
            upgrade_bad = self._install(p, env, r_b, sha="b")
            self.assertNotEqual(upgrade_bad.returncode, 0)
            self.assertIn("rollback-candidate archive verification", upgrade_bad.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_a)
            self.assertFalse((p["opt_root"] / "releases" / r_b).exists())
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())
            self.assertEqual((sysd / "aleph-tx-feeder.service").read_bytes(), feeder_a)
            (dir_a / "systemd" / "aleph-tx-pair-basis.service").write_bytes(orig_pb)

            # P1-4: Upgrade to healthy B so we can test rollback to A under every release-lock-exec.sh fault.
            self.assertEqual(self._install(p, env, r_b, sha="b").returncode, 0)
            feeder_b = (sysd / "aleph-tx-feeder.service").read_bytes()

            def assert_wrapper_rejected(label: str) -> None:
                for args in (["--dry-run", r_a], [r_a]):
                    rb = subprocess.run(
                        ["bash", str(p["opt_root"] / "current" / "rollback.sh"), *args],
                        env=env,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertNotEqual(rb.returncode, 0, f"{label} ({args}): expected non-zero")
                    self.assertNotIn("[dry-run]", rb.stdout, label)
                self.assertEqual((p["opt_root"] / "current").resolve().name, r_b, label)
                self.assertEqual((sysd / "aleph-tx-feeder.service").read_bytes(), feeder_b, label)
                self.assertFalse((p["opt_root"] / ".pending_rollback").exists(), label)

            wrapper_a = dir_a / "release-lock-exec.sh"
            # 1) Deleted wrapper
            wrapper_a.unlink()
            assert_wrapper_rejected("deleted_wrapper")
            # 2) Non-executable (0644) and owner-only (0700) wrapper
            wrapper_a.write_bytes(orig_wrapper)
            os.chmod(wrapper_a, 0o644)
            assert_wrapper_rejected("non_exec_0644")
            os.chmod(wrapper_a, 0o700)
            assert_wrapper_rejected("non_group_other_exec_0700")
            # 3) Symlinked wrapper
            ext_w = Path(tmp) / "ext_wrapper.sh"
            ext_w.write_bytes(orig_wrapper)
            os.chmod(ext_w, 0o755)
            wrapper_a.unlink()
            wrapper_a.symlink_to(ext_w)
            assert_wrapper_rejected("symlink_wrapper")
            # 4) Invalid bash syntax in wrapper
            wrapper_a.unlink()
            wrapper_a.write_text("#!/usr/bin/env bash\nif then fi\n", encoding="utf-8")
            os.chmod(wrapper_a, 0o755)
            assert_wrapper_rejected("syntax_error_wrapper")
            # 5) Valid-bash 1-byte tamper (digest mismatch in v2 systemd-SHA256SUMS!)
            wrapper_a.write_bytes(orig_wrapper + b"# tampered\n")
            os.chmod(wrapper_a, 0o755)
            assert_wrapper_rejected("tampered_digest_wrapper")
            # 6) v1 (c3327bbb-style) manifest without release-lock-exec.sh entry:
            #    healthy wrapper succeeds, deleted wrapper still fails closed!
            wrapper_a.write_bytes(orig_wrapper)
            os.chmod(wrapper_a, 0o755)
            v1_sums = "\n".join(
                ln for ln in orig_sums.decode("utf-8").splitlines() if not ln.endswith("  release-lock-exec.sh")
            ) + "\n"
            (dir_a / "systemd-SHA256SUMS").write_text(v1_sums, encoding="utf-8")
            v1_meta = dict(rj_a)
            v1_meta.pop("systemd_manifest_version", None)
            (dir_a / "release.json").write_text(json.dumps(v1_meta) + "\n", encoding="utf-8")
            rb_v1_dry = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), "--dry-run", r_a],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_v1_dry.returncode, 0, rb_v1_dry.stderr)
            wrapper_a.unlink()
            assert_wrapper_rejected("v1_deleted_wrapper")

            # Restore A completely
            wrapper_a.write_bytes(orig_wrapper)
            os.chmod(wrapper_a, 0o755)
            (dir_a / "systemd-SHA256SUMS").write_bytes(orig_sums)
            (dir_a / "release.json").write_bytes(orig_rj)

            # P2-1: bash -n must check EVERY staged script (not only the first argument)!
            orig_repo_rb = (p["repo"] / "deploy" / "oasis" / "rollback.sh").read_bytes()
            (p["repo"] / "deploy" / "oasis" / "rollback.sh").write_text(
                "#!/usr/bin/env bash\nif then fi\n", encoding="utf-8"
            )
            r_c = "20261205-cccccccccccc"
            bad_sh = self._install(p, env, r_c, sha="c")
            self.assertNotEqual(bad_sh.returncode, 0)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_b)
            (p["repo"] / "deploy" / "oasis" / "rollback.sh").write_bytes(orig_repo_rb)

    def test_zero_write_retries_preserve_existing_pending_install_and_pending_rollback(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("monitor_fail_second", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
            state_file = Path(tmp) / "ctl_state.json"
            state_file.write_text("{}", encoding="utf-8")

            _make_exe(
                p["fake_bin"] / "systemctl",
                f"""#!{sys.executable}
import json, os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
state_p = pathlib.Path({str(state_file)!r})
counts = json.loads(state_p.read_text(encoding="utf-8"))
if args[:1] == ["show"]:
    unit = args[-1]
    counts[unit] = counts.get(unit, 0) + 1
    state_p.write_text(json.dumps(counts), encoding="utf-8")
    if mode == "monitor_fail_second" and unit == "aleph-tx-monitor.service" and counts[unit] >= 2:
        sys.exit(7)
    if mode == "feeder_fail_second" and unit == "aleph-tx-feeder.service" and counts[unit] >= 2:
        sys.exit(9)
    print("LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled")
    sys.exit(0)
sys.exit(0)
""",
            )

            # Part A (P1-3a): First install fails mid-way (unit #2), leaving .pending_install.
            # Second retry fails on unit #1 with ZERO writes -> .pending_install MUST survive!
            r1 = "20261203-aaaaaaaaaaaa"
            r2 = "20261204-bbbbbbbbbbbb"
            r3 = "20261205-cccccccccccc"
            r4 = "20261206-dddddddddddd"
            self.assertNotEqual(self._install(p, env, r1, sha="a").returncode, 0)
            self.assertEqual((p["opt_root"] / ".pending_install").read_text(encoding="utf-8").strip(), r1)

            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("feeder_fail_second", encoding="utf-8")
            retry_zero = self._install(p, env, r1, sha="a")
            self.assertNotEqual(retry_zero.returncode, 0)
            self.assertTrue((p["opt_root"] / ".pending_install").is_file(), ".pending_install was erased!")
            self.assertEqual((p["opt_root"] / ".pending_install").read_text(encoding="utf-8").strip(), r1)

            # Different release r2 MUST still be blocked!
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("ok", encoding="utf-8")
            blocked_r2 = self._install(p, env, r2, sha="b")
            self.assertNotEqual(blocked_r2.returncode, 0)
            self.assertIn("Incomplete first install", blocked_r2.stderr)

            # Complete r1 cleanly, then install r2 and r3.
            self.assertEqual(self._install(p, env, r1, sha="a").returncode, 0)
            self.assertEqual(self._install(p, env, r2, sha="b").returncode, 0)
            self.assertEqual(self._install(p, env, r3, sha="c").returncode, 0)

            # Part B (P1-3b): Create real .pending_rollback (r1 <- r3) via mid-unit failure on monitor.
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("monitor_fail_second", encoding="utf-8")
            rb_half = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r1],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_half.returncode, 0)
            orig_intent = (p["opt_root"] / ".pending_rollback").read_text(encoding="utf-8")
            self.assertEqual(orig_intent.splitlines(), [r1, r3])

            # Switching rollback target to r2 when unit #1 fails (0 writes) MUST restore original .pending_rollback!
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("feeder_fail_second", encoding="utf-8")
            rb_switch_zero = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r2],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(rb_switch_zero.returncode, 0)
            self.assertTrue((p["opt_root"] / ".pending_rollback").is_file(), ".pending_rollback was erased!")
            self.assertEqual((p["opt_root"] / ".pending_rollback").read_text(encoding="utf-8"), orig_intent)

            # Installing r4 MUST still be blocked while .pending_rollback exists!
            state_file.write_text("{}", encoding="utf-8")
            mode_file.write_text("ok", encoding="utf-8")
            blocked_r4 = self._install(p, env, r4, sha="d")
            self.assertNotEqual(blocked_r4.returncode, 0)
            self.assertIn("pending rollback", blocked_r4.stderr)

            # Completing rollback to r2 succeeds cleanly and clears .pending_rollback.
            rb_done = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r2],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_done.returncode, 0, rb_done.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r2)
            self.assertFalse((p["opt_root"] / ".pending_rollback").exists())

    def test_pre_295741b3_verified_upgrade_backfills_manifest_and_masked_units_do_not_brick_upgrade(
        self,
    ) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
            sysd = p["systemd_dir"]

            # State-aware fake systemctl respecting /etc and /run masks + restart_fail_42.
            _make_exe(
                p["fake_bin"] / "systemctl",
                f"""#!{sys.executable}
import os, pathlib, sys
args = sys.argv[1:]
mode = pathlib.Path(os.environ["FAKE_MODE_FILE"]).read_text().strip()
current = pathlib.Path(os.environ["ALEPH_OPT_ROOT"]) / "current"
if args[:1] == ["show"]:
    unit = args[-1]
    etc_dir = pathlib.Path(os.environ["ALEPH_SYSTEMD_DIR"])
    run_dir = pathlib.Path(os.environ["ALEPH_RUNTIME_SYSTEMD_DIR"])
    lookup = unit.replace("@aleph-mask-probe.", "@.")
    ep, rp = etc_dir / lookup, run_dir / lookup
    def is_mask(pth: pathlib.Path) -> bool:
        if pth.is_symlink():
            return os.readlink(pth) == "/dev/null" or str(pth.resolve(strict=False)) == "/dev/null"
        return pth.is_file() and pth.stat().st_size == 0
    if is_mask(ep):
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked")
    elif not ep.exists() and not ep.is_symlink() and is_mask(rp):
        print("LoadState=masked\\nActiveState=inactive\\nUnitFileState=masked-runtime")
    else:
        print("LoadState=loaded\\nActiveState=inactive\\nUnitFileState=disabled")
    sys.exit(0)
if args[:1] == ["restart"]:
    target_name = current.resolve().name if current.exists() else ""
    if mode == "restart_fail_42" and target_name == "20261204-bbbbbbbbbbbb":
        sys.exit(42)
sys.exit(0)
""",
            )

            # Part A (Carbon Counterexample B): Pre-295741b3 verified release (10 units matching $systemd_dir,
            # NO aleph-tx-pair-basis.service, NO systemd-SHA256SUMS, NO release-lock-exec.sh).
            r_pre = "20261201-aaaaaaaaaaaa"
            dir_pre = p["opt_root"] / "releases" / r_pre
            (dir_pre / "systemd").mkdir(parents=True)
            pre_units = [
                "aleph-tx-feeder.service",
                "aleph-tx-monitor.service",
                "aleph-tx-live.service",
                "aleph-tx-arcus-xyz.service",
                "aleph-tx-flywheel.service",
                "aleph-tx-alert@.service",
                "aleph-tx-flywheel.timer",
                "aleph-perp-capture-crypto.service",
                "aleph-perp-capture-rwa.service",
                "aleph-perp-capture-bulk.service",
            ]
            for u in pre_units:
                body = (
                    f"[Unit]\nDescription=pre-295741b3 {u}\n"
                    "[Service]\nExecStart=/opt/aleph-tx/current/bin/feeder-app\n"
                )
                (dir_pre / "systemd" / u).write_text(body, encoding="utf-8")
                (sysd / u).write_text(body, encoding="utf-8")
            (dir_pre / "release.json").write_text(json.dumps({"id": r_pre}) + "\n", encoding="utf-8")
            self._seed_early_payload(dir_pre)
            (dir_pre / ".verified").write_text(r_pre + "\n", encoding="utf-8")
            (p["opt_root"] / "current").symlink_to(dir_pre)

            # Failed upgrades must restore the manifest and remove the newly added pair service.
            r_fail = "20261204-bbbbbbbbbbbb"
            mode_file.write_text("restart_fail_42", encoding="utf-8")
            up_fail = self._install(p, env, r_fail, sha="b")
            self.assertNotEqual(up_fail.returncode, 0)
            self.assertIn(f"Auto-rolling back to {r_pre}", up_fail.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_pre)
            self.assertTrue((dir_pre / "systemd-SHA256SUMS").is_file())
            self.assertFalse((sysd / "aleph-tx-pair-basis.service").exists())

            # A2: Healthy upgrade from pre-295741b3 succeeds cleanly!
            r_ok = "20261205-cccccccccccc"
            mode_file.write_text("ok", encoding="utf-8")
            up_ok = self._install(p, env, r_ok, sha="c")
            self.assertEqual(up_ok.returncode, 0, up_ok.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_ok)
            self.assertTrue((sysd / "aleph-tx-pair-basis.service").is_file())

            # Part B (Carbon Counterexample B-fail): Drifted manifestless release missing pair-basis + wrapper
            # MUST abort BEFORE staging $dest OR writing /etc/* files!
            with exec_safe_tempdir() as tmp_b:
                pb = self._prepare_fixture(Path(tmp_b))
                mb = Path(tmp_b) / "mode.txt"
                mb.write_text("ok", encoding="utf-8")
                env_b = self._base_env(pb, mb)
                env_b["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
                r_drift = "20261201-dddddddddddd"
                dir_d = pb["opt_root"] / "releases" / r_drift
                (dir_d / "systemd").mkdir(parents=True)
                (dir_d / "systemd" / "aleph-tx-feeder.service").write_text("# feeder archived\n", encoding="utf-8")
                (dir_d / "systemd" / "aleph-tx-monitor.service").write_text("# monitor archived\n", encoding="utf-8")
                # Drifted installed feeder prevents manifest backfill; pair-basis absent in archive + wrapper absent.
                (pb["systemd_dir"] / "aleph-tx-feeder.service").write_text("# feeder drifted\n", encoding="utf-8")
                (pb["systemd_dir"] / "aleph-tx-monitor.service").write_text("# monitor archived\n", encoding="utf-8")
                (dir_d / "release.json").write_text(json.dumps({"id": r_drift}) + "\n", encoding="utf-8")
                self._seed_early_payload(dir_d)
                (dir_d / ".verified").write_text(r_drift + "\n", encoding="utf-8")
                (pb["opt_root"] / "current").symlink_to(dir_d)
                (pb["etc_dir"] / "monitor.env").unlink()

                r_try = "20261206-eeeeeeeeeeee"
                fail_early = self._install(pb, env_b, r_try, sha="e")
                self.assertNotEqual(fail_early.returncode, 0)
                self.assertIn("release-lock-exec.sh", fail_early.stderr)
                self.assertFalse((pb["opt_root"] / "releases" / r_try).exists())
                self.assertFalse((pb["etc_dir"] / "monitor.env").exists())
                self.assertFalse((pb["etc_dir"] / "feeder.toml").exists())
                self.assertFalse((pb["tmpfiles_dir"] / "aleph-tx-telemetry.conf").exists())
                self.assertFalse((pb["polkit_dir"] / "50-aleph-tx-monitor.rules").exists())
                self.assertFalse((pb["needrestart_dir"] / "50-aleph-tx.conf").exists())

            # Part C (Carbon Counterexample A): Manifestless release omitting all 3 trading units while those
            # 3 trading units are masked on host (via /dev/null symlink, 0-byte /etc file, and runtime /run mask)
            # MUST NOT require release-lock-exec.sh on $prev_release and MUST preserve all 3 masks!
            with exec_safe_tempdir() as tmp_c:
                pc = self._prepare_fixture(Path(tmp_c))
                mc = Path(tmp_c) / "mode.txt"
                mc.write_text("ok", encoding="utf-8")
                env_c = self._base_env(pc, mc)
                env_c["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
                shutil.copy2(p["fake_bin"] / "systemctl", pc["fake_bin"] / "systemctl")

                r_masked = "20261201-ffffffffffff"
                dir_m = pc["opt_root"] / "releases" / r_masked
                (dir_m / "systemd").mkdir(parents=True)
                (dir_m / "systemd" / "aleph-tx-feeder.service").write_text("# feeder archived\n", encoding="utf-8")
                (dir_m / "systemd" / "aleph-tx-monitor.service").write_text("# monitor archived\n", encoding="utf-8")
                # Intentional drift on feeder keeps dir_m manifestless so validate_unit_archive inspects incoming_dir!
                (pc["systemd_dir"] / "aleph-tx-feeder.service").write_text("# feeder drifted\n", encoding="utf-8")
                (pc["systemd_dir"] / "aleph-tx-monitor.service").write_text("# monitor archived\n", encoding="utf-8")
                # Mask all 3 wrapped trading units across all 3 systemd mask forms:
                (pc["systemd_dir"] / "aleph-tx-live.service").symlink_to("/dev/null")
                (pc["systemd_dir"] / "aleph-tx-arcus-xyz.service").write_bytes(b"")
                (pc["runtime_systemd_dir"] / "aleph-tx-pair-basis.service").symlink_to("/dev/null")
                (dir_m / "release.json").write_text(json.dumps({"id": r_masked}) + "\n", encoding="utf-8")
                self._seed_early_payload(dir_m)
                (dir_m / ".verified").write_text(r_masked + "\n", encoding="utf-8")
                (pc["opt_root"] / "current").symlink_to(dir_m)

                r_new = "20261207-111111111111"
                # Trading masks leave the capture, alert and flywheel consumers active.
                missing = self._install(pc, env_c, r_new, sha="1")
                self.assertNotEqual(missing.returncode, 0)
                self.assertIn("missing_release_binary", missing.stderr)
                self.assertIn("scripts/perp_rolling_runner.py", missing.stderr)
                self.assertEqual((pc["opt_root"] / "current").resolve(), dir_m.resolve())
                self.assertFalse((pc["opt_root"] / ".pending_rollback").exists())
                self._seed_retained_scripts(dir_m)
                up_masked = self._install(pc, env_c, r_new, sha="1")
                self.assertEqual(up_masked.returncode, 0, up_masked.stderr)
                self.assertEqual((pc["opt_root"] / "current").resolve().name, r_new)
                self.assertEqual(os.readlink(pc["systemd_dir"] / "aleph-tx-live.service"), "/dev/null")
                self.assertEqual((pc["systemd_dir"] / "aleph-tx-arcus-xyz.service").stat().st_size, 0)
                self.assertFalse((pc["systemd_dir"] / "aleph-tx-pair-basis.service").exists())
                self.assertEqual(os.readlink(pc["runtime_systemd_dir"] / "aleph-tx-pair-basis.service"), "/dev/null")

    def test_first_install_crash_after_verified_and_staging_removal_recovers_on_same_release_only(
        self,
    ) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"

            r1 = "20261203-bbbbbbbbbbbb"
            r2 = "20261204-cccccccccccc"
            self.assertEqual(self._install(p, env, r1, sha="a").returncode, 0)
            dir1 = p["opt_root"] / "releases" / r1
            self.assertTrue((dir1 / ".verified").is_file())
            self.assertFalse((dir1 / ".staging").exists())
            self.assertFalse((p["opt_root"] / ".pending_install").exists())

            # Simulate crash right after writing .verified & removing .staging, leaving .pending_install behind.
            (p["opt_root"] / ".pending_install").write_text(r1 + "\n", encoding="utf-8")

            # 1) Different release MUST stay blocked and preserve .pending_install.
            diff_rel = self._install(p, env, r2, sha="b")
            self.assertNotEqual(diff_rel.returncode, 0)
            self.assertIn("Incomplete first install", diff_rel.stderr)
            self.assertTrue((p["opt_root"] / ".pending_install").is_file())

            # 2) Same release with mismatched metadata MUST fail and preserve .pending_install.
            bad_meta = self._install(p, env, r1, sha="f")
            self.assertNotEqual(bad_meta.returncode, 0)
            self.assertTrue((p["opt_root"] / ".pending_install").is_file())

            # 3) Same release while service status is stale MUST fail and preserve .pending_install.
            mode_file.write_text("stale_release_id", encoding="utf-8")
            bad_health = self._install(p, env, r1, sha="a")
            self.assertNotEqual(bad_health.returncode, 0)
            self.assertTrue((p["opt_root"] / ".pending_install").is_file())
            mode_file.write_text("ok", encoding="utf-8")

            # 4) Same release with corrupt archived unit MUST fail and preserve .pending_install.
            pb_unit = dir1 / "systemd" / "aleph-tx-pair-basis.service"
            orig_pb = pb_unit.read_bytes()
            pb_unit.unlink()
            bad_arch = self._install(p, env, r1, sha="a")
            self.assertNotEqual(bad_arch.returncode, 0)
            self.assertTrue((p["opt_root"] / ".pending_install").is_file())
            pb_unit.write_bytes(orig_pb)

            # 5) Same release with intact artifacts & healthy service completes cleanup and unlocks upgrades!
            rec = self._install(p, env, r1, sha="a")
            self.assertEqual(rec.returncode, 0, rec.stderr)
            self.assertFalse((p["opt_root"] / ".pending_install").exists())
            up = self._install(p, env, r2, sha="b")
            self.assertEqual(up.returncode, 0, up.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r2)

            # 6) Genuine incomplete first install without .staging or .verified/current STILL fails closed!
            with exec_safe_tempdir() as tmp2:
                p2 = self._prepare_fixture(Path(tmp2))
                m2 = Path(tmp2) / "mode.txt"
                m2.write_text("ok", encoding="utf-8")
                env2 = self._base_env(p2, m2)
                env2["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"
                d_inc = p2["opt_root"] / "releases" / r1
                d_inc.mkdir(parents=True)
                (d_inc / "release.json").write_text(
                    json.dumps({"id": r1, "source_sha256": "a" * 64, "base_commit": "c" * 12}) + "\n",
                    encoding="utf-8",
                )
                (p2["opt_root"] / ".pending_install").write_text(r1 + "\n", encoding="utf-8")
                inc_res = self._install(p2, env2, r1, sha="a")
                self.assertNotEqual(inc_res.returncode, 0)
                self.assertIn("cannot be resumed", inc_res.stderr)
                self.assertTrue((p2["opt_root"] / ".pending_install").is_file())

    def test_early_archive_payload_and_hidden_bin_dotfiles_fail_closed(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "0"

            r1 = "20261203-aaaaaaaaaaaa"
            self.assertEqual(self._install(p, env, r1, sha="a").returncode, 0)
            rel1 = p["opt_root"] / "releases" / r1

            # Hidden dotfile placed inside bin/ MUST fail verify_release_sha256sums on upgrade.
            hidden = rel1 / "bin" / ".evil"
            hidden.write_bytes(b"#!/bin/sh\n")
            up_hidden = self._install(p, env, "20261204-bbbbbbbbbbbb", sha="b")
            self.assertNotEqual(up_hidden.returncode, 0)
            self.assertIn("hidden, non-regular, or symlinked binary", up_hidden.stderr)
            hidden.unlink()

            # Pre-manifest early archive without SHA256SUMS MUST still verify bin/, lib/,
            # core binaries, signer, and absence of hidden dotfiles.
            r_early = "20261201-eeeeeeeeeeee"
            early_dir = p["opt_root"] / "releases" / r_early
            (early_dir / "systemd").mkdir(parents=True)
            (early_dir / "systemd" / "aleph-tx-feeder.service").write_text("# feeder\n", encoding="utf-8")
            (early_dir / "systemd" / "aleph-tx-monitor.service").write_text("# monitor\n", encoding="utf-8")
            (early_dir / "release.json").write_text(json.dumps({"id": r_early}) + "\n", encoding="utf-8")
            (early_dir / ".verified").write_text(r_early + "\n", encoding="utf-8")

            def run_verify() -> subprocess.CompletedProcess[str]:
                cmd = (
                    f'set -euo pipefail; python_bin="{sys.executable}"; '
                    f'source "{p["repo"] / "deploy/oasis/release-state.sh"}"; '
                    f'verify_release_sha256sums "{early_dir}" archive'
                )
                return subprocess.run(["bash", "-c", cmd], env=env, capture_output=True, text=True, check=False)

            self.assertNotEqual(run_verify().returncode, 0)  # missing bin/lib
            self._seed_early_payload(early_dir)
            self.assertEqual(run_verify().returncode, 0)
            (early_dir / "bin" / "feeder-app").unlink()
            self.assertNotEqual(run_verify().returncode, 0)
            _make_exe(early_dir / "bin" / "feeder-app", "#!/bin/sh\n")
            (early_dir / "lib" / "lighter-signer-linux-amd64.so").unlink()
            self.assertNotEqual(run_verify().returncode, 0)
            (early_dir / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"ELF")
            (early_dir / "bin" / ".hidden").write_bytes(b"#!/bin/sh\n")
            self.assertNotEqual(run_verify().returncode, 0)
            (early_dir / "bin" / ".hidden").unlink()
            # Embedded newline or space in bin/ entry MUST also fail closed (no find -print split bypass).
            nl_symlink = early_dir / "bin" / "feeder-app\n"
            nl_symlink.symlink_to("/dev/null")
            self.assertNotEqual(run_verify().returncode, 0)
            nl_symlink.unlink()
            space_bin = early_dir / "bin" / "foo bar"
            space_bin.write_bytes(b"#!/bin/sh\n")
            self.assertNotEqual(run_verify().returncode, 0)
            space_bin.unlink()
            self.assertEqual(run_verify().returncode, 0)

    def test_rollback_validates_effective_units_before_any_mutation(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode = Path(tmp) / "mode.txt"
            mode.write_text("ok")
            env = self._base_env(p, mode)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "1"
            (p["etc_dir"] / "feeder.toml").write_text("[symbols]\n")
            older, latest = "20261203-bbbbbbbbbbbb", "20261204-ffffffffffff"
            self.assertEqual(self._install(p, env, older).returncode, 0)
            _make_exe(p["repo"] / "target/release/track01_track02_shadow", "#!/bin/sh\nexit 0\n")
            root, units = p["opt_root"], p["systemd_dir"]
            target = root / "releases" / older
            retained = units / "aleph-tx-track03-shadow.service"
            command = "[Service]\nExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow\n"
            retained.write_text(command)
            # Same-version checks and new installations must both preserve the only
            # usable pointer if the fallback lacks a host consumer's executable.
            for release in (older, latest):
                result = self._install(p, env, release)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("missing_release_binary", result.stderr)
                self.assertEqual((root / "current").resolve(), target.resolve())
                self.assertFalse((root / ".pending_rollback").exists())
            retained.unlink()
            self.assertEqual(self._install(p, env, latest).returncode, 0)
            rollback = ["bash", str(root / "current" / "rollback.sh")]
            marker = root / ".pending_rollback"
            marker.write_text(f"{older}\n{latest}\n")
            log = Path(tmp) / "writes"
            ctl = p["fake_bin"] / "systemctl"
            _make_exe(ctl, ctl.read_text().replace(
                "args = sys.argv[1:]",
                "args = sys.argv[1:]\nif args[0] in ('daemon-reload', 'restart', 'enable'): "
                f"pathlib.Path({str(log)!r}).touch()",
            ))

            def snapshot():
                return (
                    os.readlink(root / "current"),
                    {f.name: f.read_bytes() for f in root.glob(".*") if f.is_file() and "lock" not in f.name},
                    {f.name: (f.read_bytes(), f.stat().st_ino) for f in units.glob("*") if f.is_file()},
                )

            def rejected(code):
                before = snapshot()
                for flags in (["--dry-run"], []):
                    result = subprocess.run(rollback + flags + [older], env=env, capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(code, result.stderr)
                    self.assertEqual(snapshot(), before)
                    self.assertFalse(log.exists())

            binary = target / "bin/pair_basis"
            binary.chmod(0o644)
            rejected("non_executable_release_binary")
            binary.chmod(0o755)
            retained.write_text(command)
            rejected("missing_release_binary")
            retained.write_text("[Unit]\nConditionPathExists=" + str(Path(tmp) / "absent") + "\n" + command)
            dropins = units / "aleph-tx-monitor.service.d"
            dropins.mkdir()
            override = dropins / "override.conf"
            override.write_text("[Service]\nExecStart=\n" + command)
            rejected("missing_release_binary")
            override.unlink()
            dry = subprocess.run(rollback + ["--dry-run", older], env=env, capture_output=True)
            self.assertEqual(dry.returncode, 0)
            self.assertFalse(log.exists())
            self.assertEqual(subprocess.run(rollback + [older], env=env, capture_output=True).returncode, 0)
            self.assertEqual((root / "current").resolve(), target.resolve())
            self.assertTrue(log.exists())

    def test_install_rolls_back_when_active_unit_missing_optional_release_binary(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            env["ALEPH_RUN_PREFLIGHT_CHECK"] = "1"
            (p["etc_dir"] / "feeder.toml").write_text("[symbols]\n", encoding="utf-8")
            (p["etc_dir"] / "track03_shadow.toml").write_text(
                "dry_run = true\nsymbol = \"NVDA\"\n", encoding="utf-8"
            )
            (p["systemd_dir"] / "aleph-tx-track03-shadow.service").write_text(
                "[Service]\n"
                "ExecStart=/opt/aleph-tx/current/bin/track01_track02_shadow --track 3 "
                f"--config {p['etc_dir']}/track03_shadow.toml\n",
                encoding="utf-8",
            )

            # Release 1 includes optional track01_track02_shadow and installs cleanly.
            shadow_bin = p["repo"] / "target" / "release" / "track01_track02_shadow"
            _make_exe(shadow_bin, "#!/bin/sh\nexit 0\n")
            r1 = "20261219-66550eb5d99d"
            res1 = self._install(p, env, r1, sha="a")
            self.assertEqual(res1.returncode, 0, res1.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertTrue((p["opt_root"] / "current" / "bin" / "track01_track02_shadow").is_file())

            # Release 2 omits track01_track02_shadow -> preflight catches missing_release_binary
            # and install.sh auto-rolls back to Release 1 instead of leaving 203/EXEC in prod.
            shadow_bin.unlink()
            r2 = "20261221-14f36f90027d"
            res2 = self._install(p, env, r2, sha="b")
            self.assertNotEqual(res2.returncode, 0)
            self.assertIn("missing_release_binary", res2.stderr)
            self.assertIn("track01_track02_shadow", res2.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r1)
            self.assertTrue((p["opt_root"] / "current" / "bin" / "track01_track02_shadow").is_file())

    def test_telemetry_prune_units_install_and_disable_timer_on_rollback(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)
            ctl_log = Path(tmp) / "systemctl.log"
            ctl = p["fake_bin"] / "systemctl"
            _make_exe(
                ctl,
                ctl.read_text(encoding="utf-8").replace(
                    "args = sys.argv[1:]",
                    f"args = sys.argv[1:]\nwith open({str(ctl_log)!r}, 'a', encoding='utf-8') as _f: "
                    "_f.write(' '.join(args) + '\\n')",
                ),
            )

            # Seed an older verified release (pre-PR-1, no telemetry-prune units in systemd/).
            r1 = "20270101-47d59d43bfee"
            res1 = self._install(p, env, r1, sha="a")
            self.assertEqual(res1.returncode, 0, res1.stderr)
            self.assertTrue((p["systemd_dir"] / "aleph-tx-telemetry-prune.service").is_file())
            self.assertTrue((p["systemd_dir"] / "aleph-tx-telemetry-prune.timer").is_file())

            # Simulate rolling back to an archived release that predated telemetry-prune units.
            r1_dir = p["opt_root"] / "releases" / r1
            for prune_u in ("aleph-tx-telemetry-prune.service", "aleph-tx-telemetry-prune.timer"):
                (r1_dir / "systemd" / prune_u).unlink()
            # Re-seal r1's systemd-SHA256SUMS without prune units to mimic 20270101-47d59d43bfee.
            subprocess.run(
                [
                    "bash",
                    "-c",
                    'run_priv() { "$@"; }; source "$1"; generate_systemd_sha256sums "$2"',
                    "_",
                    str(p["repo"] / "deploy" / "oasis" / "release-state.sh"),
                    str(r1_dir),
                ],
                env=env,
                check=True,
            )
            r2 = "20270102-6abc99890001"
            res2 = self._install(p, env, r2, sha="b")
            self.assertEqual(res2.returncode, 0, res2.stderr)
            self.assertTrue((p["systemd_dir"] / "aleph-tx-telemetry-prune.timer").is_file())

            ctl_log.write_text("", encoding="utf-8")
            rb = subprocess.run(
                ["bash", str(p["opt_root"] / "current" / "rollback.sh"), r1],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb.returncode, 0, rb.stderr)
            self.assertFalse((p["systemd_dir"] / "aleph-tx-telemetry-prune.service").exists())
            self.assertFalse((p["systemd_dir"] / "aleph-tx-telemetry-prune.timer").exists())
            ctl_lines = ctl_log.read_text(encoding="utf-8").splitlines()
            timer_idx = next(
                (i for i, line in enumerate(ctl_lines) if "disable --now aleph-tx-telemetry-prune.timer" in line),
                -1,
            )
            svc_idx = next(
                (i for i, line in enumerate(ctl_lines) if "disable --now aleph-tx-telemetry-prune.service" in line),
                -1,
            )
            self.assertGreaterEqual(timer_idx, 0, ctl_lines)
            self.assertGreater(svc_idx, timer_idx, ctl_lines)

    def test_lean_pair_basis_layout_upgrades_and_rolls_back_bidirectionally(self) -> None:
        with exec_safe_tempdir() as tmp:
            p = self._prepare_fixture(Path(tmp))
            mode_file = Path(tmp) / "mode.txt"
            mode_file.write_text("ok", encoding="utf-8")
            env = self._base_env(p, mode_file)

            # Reject unknown ALEPH_RELEASE_LAYOUT fail-closed.
            bad_env = dict(env)
            bad_env["ALEPH_RELEASE_LAYOUT"] = "bogus"
            bad_res = self._install(p, bad_env, "20270102-111111111111", sha="a")
            self.assertNotEqual(bad_res.returncode, 0)
            self.assertIn("Unsupported ALEPH_RELEASE_LAYOUT", bad_res.stderr)

            # Install full legacy `current` release (simulating existing 20270102-92c9915cbc22 without release_layout).
            r_full = "20270102-92c9915cbc22"
            res_full = self._install(p, env, r_full, sha="a")
            self.assertEqual(res_full.returncode, 0, res_full.stderr)
            full_meta_path = p["opt_root"] / "releases" / r_full / "release.json"
            full_meta = json.loads(full_meta_path.read_text(encoding="utf-8"))
            full_meta.pop("release_layout", None)
            full_meta_path.write_text(json.dumps(full_meta) + "\n", encoding="utf-8")
            self.assertTrue((p["systemd_dir"] / "aleph-tx-live.service").is_file())
            self.assertTrue((p["systemd_dir"] / "aleph-tx-arcus-xyz.service").is_file())

            # Remove non-pair_basis binaries, offline research scripts, and the 12.44 MiB native
            # Lighter signer from the source checkout to prove lean_pair_basis needs none of them.
            (p["repo"] / "src" / "native" / "lighter-signer-linux-amd64.so").unlink()
            for legacy_bin in (
                "arcus_xyz_basis",
                "entropy_lighter_basis",
                "arcus_lighter_basis",
                "arcus_rh_turnover",
                "cross_venue",
                "lighter_inventory_mm",
                "lighter_queue_mm",
            ):
                (p["repo"] / "target" / "release" / legacy_bin).unlink()
            smoke_ld_log = Path(tmp) / "smoke_ld.log"
            _make_exe(
                p["repo"] / "target" / "release" / "pair_basis",
                f"""#!{sys.executable}
import os, sys
with open({str(smoke_ld_log)!r}, "a", encoding="utf-8") as handle:
    handle.write(os.environ.get("LD_LIBRARY_PATH", "") + "\\n")
sys.exit(0)
""",
            )
            offline_research_scripts = (
                "live_attribution.py",
                "run_oos_validation_gate.py",
                "ant_rth_replay.py",
                "rth_ant_prereg_tool.py",
                "aleph_sealed_eval_gateway.py",
                "dead_hypothesis_gate.py",
                "lakehouse_grid.py",
            )
            full_dir = p["opt_root"] / "releases" / r_full
            self.assertTrue((full_dir / "lib" / "lighter-signer-linux-amd64.so").is_file())
            self.assertIn("lib/lighter-signer-linux-amd64.so", (full_dir / "SHA256SUMS").read_text(encoding="utf-8"))
            for script_name in offline_research_scripts:
                self.assertTrue((full_dir / "scripts" / script_name).is_file(), script_name)
                (p["repo"] / "scripts" / script_name).unlink()

            lean_env = dict(env)
            lean_env["ALEPH_RELEASE_LAYOUT"] = "lean_pair_basis"
            lean_env.pop("LD_LIBRARY_PATH", None)
            r_lean = "20270102-6abc99890002"
            res_lean = self._install(p, lean_env, r_lean, sha="b")
            self.assertEqual(res_lean.returncode, 0, res_lean.stderr)
            lean_dir = p["opt_root"] / "releases" / r_lean
            self.assertEqual((p["opt_root"] / "current").resolve(), lean_dir.resolve())
            lean_meta = json.loads((lean_dir / "release.json").read_text(encoding="utf-8"))
            self.assertEqual(lean_meta["release_layout"], "lean_pair_basis")
            self.assertEqual(
                sorted(f.name for f in (lean_dir / "bin").iterdir()),
                ["feeder-app", "pair_basis", "perp-capture"],
            )
            self.assertFalse((lean_dir / "lib").exists())
            lean_sums = (lean_dir / "SHA256SUMS").read_text(encoding="utf-8")
            self.assertNotIn("lighter-signer-linux-amd64.so", lean_sums)
            self.assertIn("  bin/pair_basis", lean_sums)
            smoke_ld_lines = smoke_ld_log.read_text(encoding="utf-8").splitlines()
            self.assertTrue(smoke_ld_lines)
            self.assertTrue(all(str(lean_dir / "lib") not in ln for ln in smoke_ld_lines), smoke_ld_lines)
            for script_name in offline_research_scripts:
                self.assertFalse((lean_dir / "scripts" / script_name).exists(), script_name)
            for kept_script in ("perp_rolling_runner.py", "flywheel_sync.py", "pair_basis_egress.py"):
                self.assertTrue((lean_dir / "scripts" / kept_script).is_file(), kept_script)
            self.assertFalse((p["systemd_dir"] / "aleph-tx-live.service").exists())
            self.assertFalse((p["systemd_dir"] / "aleph-tx-arcus-xyz.service").exists())
            pair_unit_path = p["systemd_dir"] / "aleph-tx-pair-basis.service"
            self.assertTrue(pair_unit_path.is_file())
            self.assertNotIn("LD_LIBRARY_PATH", pair_unit_path.read_text(encoding="utf-8"))

            # Roll back from lean_pair_basis -> legacy current release (no release_layout field, with .so).
            rb_back = subprocess.run(
                ["bash", str(lean_dir / "rollback.sh"), r_full],
                env=lean_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_back.returncode, 0, rb_back.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_full)
            self.assertTrue((p["systemd_dir"] / "aleph-tx-live.service").is_file())
            self.assertTrue((p["systemd_dir"] / "aleph-tx-arcus-xyz.service").is_file())

            # Roll forward from legacy current -> lean_pair_basis using lean release's rollback.sh.
            rb_fwd = subprocess.run(
                ["bash", str(lean_dir / "rollback.sh"), r_lean],
                env=lean_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(rb_fwd.returncode, 0, rb_fwd.stderr)
            self.assertEqual((p["opt_root"] / "current").resolve().name, r_lean)
            self.assertFalse((p["systemd_dir"] / "aleph-tx-live.service").exists())
            self.assertFalse((p["systemd_dir"] / "aleph-tx-arcus-xyz.service").exists())

            # Dropping an unexpected native signer into a zero-signer lean release MUST fail closed.
            (lean_dir / "lib").mkdir()
            (lean_dir / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"ROGUE")
            tamper_check = subprocess.run(
                [
                    "bash",
                    "-c",
                    'source "$1"; verify_release_sha256sums "$2" archive',
                    "--",
                    str(lean_dir / "release-state.sh"),
                    str(lean_dir),
                ],
                env=lean_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(tamper_check.returncode, 0)
            self.assertIn("SHA256SUMS verification failed", tamper_check.stderr)
            shutil.rmtree(lean_dir / "lib")

            # Legacy archived lean_pair_basis (created with lib/lighter-signer-linux-amd64.so in SHA256SUMS)
            # still verifies cleanly in archive mode, and rejects non-archive staging.
            legacy_lean = p["opt_root"] / "releases" / "20270102-6abc99890001"
            shutil.copytree(lean_dir, legacy_lean)
            (legacy_lean / "lib").mkdir()
            (legacy_lean / "lib" / "lighter-signer-linux-amd64.so").write_bytes(b"ELF")
            sha_out = subprocess.run(
                [
                    "bash",
                    "-c",
                    'source "$1"; cd "$2" && LC_ALL=C sha256_gen '
                    "bin/feeder-app bin/pair_basis bin/perp-capture lib/lighter-signer-linux-amd64.so",
                    "--",
                    str(lean_dir / "release-state.sh"),
                    str(legacy_lean),
                ],
                env=lean_env,
                capture_output=True,
                text=True,
                check=True,
            )
            (legacy_lean / "SHA256SUMS").write_text(sha_out.stdout, encoding="utf-8")
            legacy_ok = subprocess.run(
                [
                    "bash",
                    "-c",
                    'source "$1"; verify_release_sha256sums "$2" archive',
                    "--",
                    str(lean_dir / "release-state.sh"),
                    str(legacy_lean),
                ],
                env=lean_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(legacy_ok.returncode, 0, legacy_ok.stderr)
            legacy_stage_fail = subprocess.run(
                [
                    "bash",
                    "-c",
                    'source "$1"; verify_release_sha256sums "$2" "" lean_pair_basis',
                    "--",
                    str(lean_dir / "release-state.sh"),
                    str(legacy_lean),
                ],
                env=lean_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(legacy_stage_fail.returncode, 0)
            self.assertIn("unexpected native signer", legacy_stage_fail.stderr)

            # Lean ldd gate: must NOT inject $dest/lib into LD_LIBRARY_PATH and must fail closed
            # if a binary still dynamically links lighter-signer-linux-amd64.so.
            ldd_log = Path(tmp) / "lean_ldd.log"
            _make_exe(
                p["fake_bin"] / "ldd",
                f"""#!{sys.executable}
import os, pathlib, sys
target = sys.argv[1]
ld_path = os.environ.get("LD_LIBRARY_PATH", "")
with open({str(ldd_log)!r}, "a", encoding="utf-8") as handle:
    handle.write(f"{{target}}|{{ld_path}}\\n")
if pathlib.Path({str(mode_file)!r}).read_text(encoding="utf-8").strip() == "lean_links_signer":
    print("\\tlighter-signer-linux-amd64.so => /usr/lib/lighter-signer-linux-amd64.so (0x00001000)")
    sys.exit(0)
print("\\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00001000)")
sys.exit(0)
""",
            )
            lean_ldd_env = dict(lean_env)
            lean_ldd_env["ALEPH_INSTALL_CHECK_LDD"] = "1"
            r_lean_ldd = "20270102-6abc99890003"
            ok_ldd = self._install(p, lean_ldd_env, r_lean_ldd, sha="c")
            self.assertEqual(ok_ldd.returncode, 0, ok_ldd.stderr)
            ldd_lines = ldd_log.read_text(encoding="utf-8").splitlines()
            self.assertTrue(ldd_lines)
            self.assertTrue(
                all(str(p["opt_root"] / "releases" / r_lean_ldd / "lib") not in ln for ln in ldd_lines),
                ldd_lines,
            )

            mode_file.write_text("lean_links_signer", encoding="utf-8")
            bad_lean_ldd = self._install(p, lean_ldd_env, "20270102-6abc99890004", sha="d")
            self.assertNotEqual(bad_lean_ldd.returncode, 0)
            self.assertIn("unexpectedly links lighter-signer-linux-amd64.so", bad_lean_ldd.stderr)


if __name__ == "__main__":
    unittest.main()
