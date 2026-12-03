#!/usr/bin/env python3
"""Unit tests for Claude PreToolUse security hooks and sealed blind-eval gateway."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from aleph_sealed_eval_gateway import (  # noqa: E402
    ALLOWED_EVALUATORS,
    PRODUCTION_LEDGER_PATH,
    PRODUCTION_LIB_DIR,
    PRODUCTION_PREREG_DIR,
    PRODUCTION_RELEASE_JSON,
    PRODUCTION_RUNS_ROOT,
    run_blind_eval_gateway,
)
from aleph_sealed_eval_gateway import (  # noqa: E402
    main as gateway_main,
)


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


HOLDOUT_HOOK = _load_module(
    "test_guard_sealed_holdout",
    REPO_ROOT / ".claude" / "hooks" / "guard_sealed_holdout.py",
)
SECRETS_HOOK = _load_module(
    "test_guard_secrets_and_live",
    REPO_ROOT / ".claude" / "hooks" / "guard_secrets_and_live.py",
)


class GuardSealedHoldoutBypassTests(unittest.TestCase):
    def test_blocks_wildcard_and_directory_enumeration_bypasses(self) -> None:
        cases = [
            "duckdb -c \"SELECT * FROM read_parquet('/lakehouse/20_silver_normalized/*/*.parquet')\"",
            "ls -la /mnt/e/AlephTX-Lakehouse/20_silver_normalized/",
            "find /lakehouse/10_bronze_raw -name 'w4*.parquet'",
            "cat /mnt/e/AlephTX-Lakehouse/tokyo_holdout_vault/summary.json",
        ]
        for cmd in cases:
            allowed, _ = HOLDOUT_HOOK.evaluate_hook_payload(
                {"tool_name": "Bash", "tool_input": {"command": cmd}},
                env={},
            )
            self.assertFalse(allowed, f"expected bypass command to be blocked: {cmd}")

    def test_blocks_indirect_script_write_and_inline_self_unlock(self) -> None:
        allowed_write, _ = HOLDOUT_HOOK.evaluate_hook_payload(
            {
                "tool_name": "Write",
                "tool_input": {
                    "file_path": "/tmp/scan.py",
                    "content": "import glob\nfiles = glob.glob('/lakehouse/20_silver_normalized/*')\n",
                },
            },
            env={},
        )
        self.assertFalse(allowed_write)

        allowed_self_unlock, _ = HOLDOUT_HOOK.evaluate_hook_payload(
            {
                "tool_name": "Bash",
                "tool_input": {
                    "command": "ALEPH_ALLOW_SEALED_EVAL=1 python3 scripts/quant_research_runner.py --input w41.json"
                },
            },
            env={"ALEPH_ALLOW_SEALED_EVAL": "1"},
        )
        self.assertFalse(allowed_self_unlock)

    def test_allows_safe_docs_and_explicit_non_sealed_windows(self) -> None:
        ok_prereg, _ = HOLDOUT_HOOK.evaluate_hook_payload(
            {
                "tool_name": "Read",
                "tool_input": {
                    "file_path": ".agent-state/research/cap500/w41_w43_track2_portfolio_prereg_20261202.json"
                },
            },
            env={},
        )
        self.assertTrue(ok_prereg)

        ok_w39_ls, _ = HOLDOUT_HOOK.evaluate_hook_payload(
            {
                "tool_name": "Bash",
                "tool_input": {"command": "ls -la /lakehouse/20_silver_normalized/w39"},
            },
            env={},
        )
        self.assertTrue(ok_w39_ls)


class GuardSecretsAndLiveTests(unittest.TestCase):
    def test_blocks_env_reads_live_commands_and_unsafe_git_add(self) -> None:
        bad_payloads = [
            {"tool_name": "Read", "tool_input": {"file_path": ".env.lighter"}},
            {"tool_name": "Edit", "tool_input": {"file_path": "/tmp/id_ed25519"}},
            {"tool_name": "Bash", "tool_input": {"command": "make lighter-up"}},
            {"tool_name": "Bash", "tool_input": {"command": "make trade MODE=live CONFIG=config.toml"}},
            {"tool_name": "Bash", "tool_input": {"command": "git add AGENT_HANDOFF.md"}},
            {"tool_name": "Bash", "tool_input": {"command": "git add -A"}},
            {"tool_name": "Bash", "tool_input": {"command": "rm -rf target/"}},
        ]
        for payload in bad_payloads:
            allowed, _ = SECRETS_HOOK.evaluate_hook_payload(payload)
            self.assertFalse(allowed, f"expected violation blocked: {payload}")

    def test_allows_offline_commands_and_env_examples(self) -> None:
        good_payloads = [
            {"tool_name": "Read", "tool_input": {"file_path": ".env.example"}},
            {"tool_name": "Bash", "tool_input": {"command": "make fmt-check && make check && make test"}},
            {"tool_name": "Bash", "tool_input": {"command": "make trade MODE=check CONFIG=config.example.toml"}},
        ]
        for payload in good_payloads:
            allowed, reason = SECRETS_HOOK.evaluate_hook_payload(payload)
            self.assertTrue(allowed, f"unexpected block ({reason}): {payload}")


class SealedEvalGatewayTests(unittest.TestCase):
    def test_production_constants_and_allowlist(self) -> None:
        self.assertEqual(PRODUCTION_LEDGER_PATH, Path("/var/lib/aleph-vault/sealed_eval_ledger.jsonl"))
        self.assertEqual(PRODUCTION_RUNS_ROOT, Path("/var/lib/aleph-vault/runs"))
        self.assertEqual(PRODUCTION_PREREG_DIR, Path("/etc/aleph-tx/prereg"))
        self.assertEqual(PRODUCTION_RELEASE_JSON, Path("/opt/aleph-tx/current/release.json"))
        self.assertEqual(PRODUCTION_LIB_DIR, "/opt/aleph-tx/current/lib")
        self.assertEqual(
            ALLOWED_EVALUATORS["cross_venue"],
            ("/opt/aleph-tx/current/bin/cross_venue", "basis-portfolio-replay"),
        )
        self.assertEqual(
            ALLOWED_EVALUATORS["track01_track02_shadow"],
            ("/opt/aleph-tx/current/bin/track01_track02_shadow",),
        )
        for cmd in ALLOWED_EVALUATORS.values():
            self.assertTrue(cmd[0].startswith("/opt/aleph-tx/current/bin/"))

    def test_cli_rejects_removed_flags_trailing_commands_and_unknown_evaluators(self) -> None:
        base = ["--prereg-manifest", "prereg.json", "--expected-manifest-sha256", "a" * 64]
        bad_argvs = [
            [*base, "--ledger", "/tmp/evil.jsonl"],
            [*base, "--skip-git-clean-check"],
            [*base, "--", "python3", "-c", "print(1)"],
            [*base, "python3"],
            [*base, "--evaluator", "bash"],
        ]
        for argv in bad_argvs:
            with self.subTest(argv=argv):
                proc = subprocess.run(
                    [sys.executable, "-S", str(SCRIPT_DIR / "aleph_sealed_eval_gateway.py"), *argv],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 2)

        with self.assertRaises(ValueError):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                manifest = root / "prereg.json"
                manifest.write_text('{"arm":"v5b"}\n', encoding="utf-8")
                run_blind_eval_gateway(
                    prereg_manifest=manifest,
                    expected_manifest_sha256=hashlib.sha256(manifest.read_bytes()).hexdigest(),
                    evaluator="arbitrary_bin",
                    ledger_path=root / "ledger.jsonl",
                    runs_root=root / "runs",
                    repo_root=root,
                    skip_git_clean_check=True,
                )

    def test_cli_accepts_only_hardened_flags_and_calls_production_gateway(self) -> None:
        with mock.patch("aleph_sealed_eval_gateway.run_blind_eval_gateway") as mocked:
            mocked.return_value = {"returncode": 0, "verdict": {"verdict": "PASS"}}
            rc = gateway_main(
                [
                    "--prereg-manifest",
                    "manifests/w42.json",
                    "--expected-manifest-sha256",
                    "b" * 64,
                    "--evaluator",
                    "track01_track02_shadow",
                ]
            )
            self.assertEqual(rc, 0)
            mocked.assert_called_once_with(
                prereg_manifest=Path("manifests/w42.json"),
                expected_manifest_sha256="b" * 64,
                evaluator="track01_track02_shadow",
            )

    def test_rejects_symlink_escape_outside_repo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as outside_tmp:
            root = Path(tmp)
            outside = Path(outside_tmp) / "secret.json"
            outside.write_text('{"secret": 1}\n', encoding="utf-8")
            sha = hashlib.sha256(outside.read_bytes()).hexdigest()
            escaped_link = root / "escaped.json"
            escaped_link.symlink_to(outside)

            with self.assertRaises(ValueError):
                run_blind_eval_gateway(
                    prereg_manifest=escaped_link,
                    expected_manifest_sha256=sha,
                    ledger_path=root / "ledger.jsonl",
                    runs_root=root / "runs",
                    eval_command=[sys.executable, "-c", "print('{}')"],
                    repo_root=root,
                    skip_git_clean_check=True,
                )

    def test_enforces_hash_single_shot_strips_env_and_cleans_sandbox(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "prereg.json"
            manifest.write_text('{"arm":"v5b","seed":42}\n', encoding="utf-8")
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"

            probe_script = (
                "import json, os, pathlib, stat; "
                "cwd = pathlib.Path.cwd(); "
                "mode = stat.S_IMODE(cwd.stat().st_mode); "
                "(cwd / 'scratch.txt').write_text('leaky'); "
                "print(json.dumps({"
                "'verdict': 'PASS', "
                "'allow': os.environ['ALEPH_ALLOW_SEALED_EVAL'], "
                "'run_dir': os.environ['ALEPH_SEALED_RUN_DIR'], "
                "'cwd': str(cwd), "
                "'cwd_mode': mode, "
                "'tmpdir': os.environ['TMPDIR'], "
                "'temp': os.environ['TEMP'], "
                "'tmp': os.environ['TMP'], "
                "'mcum': os.environ['ALEPH_MCUM_TRIALS'], "
                "'has_pythonpath': 'PYTHONPATH' in os.environ, "
                "'has_pythonhome': 'PYTHONHOME' in os.environ, "
                "'has_ld_preload': 'LD_PRELOAD' in os.environ, "
                "'ld_library_path': os.environ.get('LD_LIBRARY_PATH'), "
                "'frames': [{'px': 100}]"
                "}))"
            )
            fake_eval = [sys.executable, "-c", probe_script]

            with mock.patch.dict(
                os.environ,
                {
                    "PYTHONPATH": "/tmp/attacker",
                    "PYTHONHOME": "/tmp/attacker_home",
                    "LD_PRELOAD": "/tmp/evil.so",
                    "LD_LIBRARY_PATH": "/tmp/evil_lib",
                },
            ):
                with self.assertRaises(RuntimeError):
                    run_blind_eval_gateway(
                        prereg_manifest=manifest,
                        expected_manifest_sha256="0" * 64,
                        ledger_path=ledger,
                        runs_root=runs_root,
                        eval_command=fake_eval,
                        repo_root=root,
                        skip_git_clean_check=True,
                    )

                receipt = run_blind_eval_gateway(
                    prereg_manifest=manifest,
                    expected_manifest_sha256=sha,
                    ledger_path=ledger,
                    runs_root=runs_root,
                    eval_command=fake_eval,
                    repo_root=root,
                    skip_git_clean_check=True,
                )

            self.assertEqual(receipt["returncode"], 0)
            verdict = receipt["verdict"]
            self.assertEqual(verdict["verdict"], "PASS")
            self.assertEqual(verdict["allow"], "1")
            self.assertEqual(verdict["cwd_mode"], 0o700)
            self.assertEqual(verdict["cwd"], verdict["run_dir"])
            self.assertEqual(verdict["tmpdir"], verdict["run_dir"])
            self.assertEqual(verdict["temp"], verdict["run_dir"])
            self.assertEqual(verdict["tmp"], verdict["run_dir"])
            self.assertEqual(verdict["mcum"], "0")
            self.assertFalse(verdict["has_pythonpath"])
            self.assertFalse(verdict["has_pythonhome"])
            self.assertFalse(verdict["has_ld_preload"])
            self.assertEqual(verdict["ld_library_path"], "/opt/aleph-tx/current/lib")
            self.assertNotIn("frames", verdict)
            self.assertEqual(stat.S_IMODE(ledger.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(runs_root.stat().st_mode), 0o700)
            self.assertEqual(list(runs_root.iterdir()), [])

            # Failure run must also clean up its sandbox and record single-shot receipt.
            manifest_fail = root / "prereg_fail.json"
            manifest_fail.write_text('{"arm":"v5b","seed":99}\n', encoding="utf-8")
            sha_fail = hashlib.sha256(manifest_fail.read_bytes()).hexdigest()
            fail_eval = [
                sys.executable,
                "-c",
                "import pathlib, sys; (pathlib.Path.cwd() / 'tmp.dat').write_text('x'); sys.exit(3)",
            ]
            fail_receipt = run_blind_eval_gateway(
                prereg_manifest=manifest_fail,
                expected_manifest_sha256=sha_fail,
                ledger_path=ledger,
                runs_root=runs_root,
                eval_command=fail_eval,
                repo_root=root,
                skip_git_clean_check=True,
            )
            self.assertEqual(fail_receipt["returncode"], 3)
            self.assertEqual(list(runs_root.iterdir()), [])

            # Second attempt with same frozen manifest must fail closed.
            with self.assertRaises(RuntimeError):
                run_blind_eval_gateway(
                    prereg_manifest=manifest,
                    expected_manifest_sha256=sha,
                    ledger_path=ledger,
                    runs_root=runs_root,
                    eval_command=fake_eval,
                    repo_root=root,
                    skip_git_clean_check=True,
                )

    def test_autocounts_mcum_from_methodology_inventory(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inv = root / ".agent-state" / "research" / "methodology_inventory.ndjson"
            inv.parent.mkdir(parents=True, exist_ok=True)
            inv.write_text(
                "\n".join(
                    [
                        json.dumps({"trial": 1, "family": "track02"}),
                        "",
                        "not-json-skip-me",
                        "[1, 2, 3]",
                        json.dumps({"trial": 2, "family": "track03"}),
                        json.dumps({"trial": 3, "family": "track01"}),
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            manifest = root / "prereg.json"
            manifest.write_text('{"arm":"v6"}\n', encoding="utf-8")
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"

            receipt = run_blind_eval_gateway(
                prereg_manifest=manifest,
                expected_manifest_sha256=sha,
                ledger_path=ledger,
                runs_root=runs_root,
                eval_command=[
                    sys.executable,
                    "-c",
                    "import json, os; print(json.dumps({'mcum': os.environ['ALEPH_MCUM_TRIALS']}))",
                ],
                repo_root=root,
                skip_git_clean_check=True,
            )
            self.assertEqual(receipt["m_cum"], 3)
            self.assertEqual(receipt["dsr_eff_trial_count"], 3)
            self.assertEqual(receipt["verdict"]["mcum"], "3")

    def test_concurrent_flock_serializes_and_blocks_duplicate_single_shot(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "prereg.json"
            manifest.write_text('{"arm":"concurrent"}\n', encoding="utf-8")
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"
            marker_log = root / "exec_events.log"

            slow_cmd = [
                sys.executable,
                "-c",
                (
                    "import json, pathlib, time; "
                    f"p = pathlib.Path({str(marker_log)!r}); "
                    "p.open('a').write('start\\n'); "
                    "time.sleep(0.2); "
                    "p.open('a').write('end\\n'); "
                    "print(json.dumps({'verdict': 'PASS'}))"
                ),
            ]

            results: list[object] = []
            errors: list[Exception] = []
            barrier = threading.Barrier(2)

            def worker() -> None:
                barrier.wait()
                try:
                    results.append(
                        run_blind_eval_gateway(
                            prereg_manifest=manifest,
                            expected_manifest_sha256=sha,
                            ledger_path=ledger,
                            runs_root=runs_root,
                            eval_command=slow_cmd,
                            repo_root=root,
                            skip_git_clean_check=True,
                        )
                    )
                except Exception as exc:  # noqa: BLE001
                    errors.append(exc)

            t1 = threading.Thread(target=worker)
            t2 = threading.Thread(target=worker)
            t1.start()
            t2.start()
            t1.join(timeout=10)
            t2.join(timeout=10)

            self.assertEqual(len(results), 1)
            self.assertEqual(len(errors), 1)
            self.assertIn("single-shot violation", str(errors[0]))
            self.assertEqual(marker_log.read_text(encoding="utf-8").splitlines(), ["start", "end"])
            self.assertEqual(len(ledger.read_text(encoding="utf-8").splitlines()), 1)

            # Two distinct manifests must execute strictly sequentially without overlap.
            m2 = root / "m2.json"
            m3 = root / "m3.json"
            m2.write_text('{"arm":"m2"}\n', encoding="utf-8")
            m3.write_text('{"arm":"m3"}\n', encoding="utf-8")
            overlap_log = root / "overlap.log"
            seq_cmd = [
                sys.executable,
                "-c",
                (
                    "import json, pathlib, time; "
                    f"p = pathlib.Path({str(overlap_log)!r}); "
                    "p.open('a').write(f'enter {time.monotonic():.6f}\\n'); "
                    "time.sleep(0.15); "
                    "p.open('a').write(f'exit {time.monotonic():.6f}\\n'); "
                    "print(json.dumps({'verdict': 'PASS'}))"
                ),
            ]
            barrier2 = threading.Barrier(2)
            seq_errors: list[Exception] = []

            def run_other(mpath: Path) -> None:
                barrier2.wait()
                try:
                    run_blind_eval_gateway(
                        prereg_manifest=mpath,
                        expected_manifest_sha256=hashlib.sha256(mpath.read_bytes()).hexdigest(),
                        ledger_path=ledger,
                        runs_root=runs_root,
                        eval_command=seq_cmd,
                        repo_root=root,
                        skip_git_clean_check=True,
                    )
                except Exception as exc:  # noqa: BLE001
                    seq_errors.append(exc)

            ta = threading.Thread(target=run_other, args=(m2,))
            tb = threading.Thread(target=run_other, args=(m3,))
            ta.start()
            tb.start()
            ta.join(timeout=10)
            tb.join(timeout=10)
            self.assertEqual(seq_errors, [])
            events = [ln.split()[0] for ln in overlap_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(events, ["enter", "exit", "enter", "exit"])

    def test_setup_aleph_vault_hardening_invariants(self) -> None:
        setup_path = REPO_ROOT / "deploy" / "sealed_holdout" / "setup_aleph_vault.sh"
        text = setup_path.read_text(encoding="utf-8")
        self.assertIn("/etc/aleph-tx/prereg", text)
        self.assertIn("/usr/local/libexec/aleph-sealed-eval.py", text)
        self.assertIn("install -o root -g root -m 0755", text)
        self.assertIn("/var/lib/aleph-vault", text)
        self.assertIn("runs", text)
        self.assertIn("-m 0700", text)
        self.assertIn("exec /usr/bin/python3 -I /usr/local/libexec/aleph-sealed-eval.py \"$@\"", text)
        self.assertIn("chmod 0440", text)
        self.assertIn("visudo -cf", text)
        env_reset_idx = text.find("Defaults!${GATEWAY_WRAPPER} env_reset")
        nopasswd_idx = text.find("NOPASSWD: ${GATEWAY_WRAPPER}")
        self.assertGreater(env_reset_idx, 0)
        self.assertGreater(nopasswd_idx, env_reset_idx)

    def test_production_mode_validates_release_json_and_prereg_without_git(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            opt_root = root / "opt" / "aleph-tx"
            current_dir = opt_root / "current"
            current_dir.mkdir(parents=True)
            prereg_dir = root / "etc" / "aleph-tx" / "prereg"
            prereg_dir.mkdir(parents=True)

            manifest = prereg_dir / "w41_prereg.json"
            manifest.write_text('{"arm":"prod_v1","min_m_cum_trials":1094}\n', encoding="utf-8")
            manifest.chmod(0o644)
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()

            release_json = current_dir / "release.json"
            release_obj = {
                "id": "20261203-abcdef012345",
                "source_sha256": "c" * 64,
                "base_commit": "deadbeef1234",
            }
            release_json.write_text(json.dumps(release_obj) + "\n", encoding="utf-8")

            ledger = root / "vault" / "ledger.jsonl"
            runs_root = root / "vault" / "runs"
            probe = [
                sys.executable,
                "-c",
                "import json, os; print(json.dumps({'ld': os.environ.get('LD_LIBRARY_PATH')}))",
            ]

            with (
                mock.patch("aleph_sealed_eval_gateway._default_repo_root", return_value=opt_root),
                mock.patch("aleph_sealed_eval_gateway.PRODUCTION_RELEASE_JSON", release_json),
                mock.patch("aleph_sealed_eval_gateway.PRODUCTION_PREREG_DIR", prereg_dir),
                mock.patch(
                    "aleph_sealed_eval_gateway._verify_git_clean",
                    side_effect=AssertionError("_verify_git_clean must not run in production mode"),
                ),
            ):
                receipt = run_blind_eval_gateway(
                    prereg_manifest=Path("w41_prereg.json"),
                    expected_manifest_sha256=sha,
                    ledger_path=ledger,
                    runs_root=runs_root,
                    eval_command=probe,
                )

            self.assertEqual(receipt["returncode"], 0)
            self.assertEqual(receipt["release_id"], "20261203-abcdef012345")
            self.assertEqual(receipt["release_source_sha256"], "c" * 64)
            self.assertEqual(receipt["base_commit"], "deadbeef1234")
            self.assertEqual(receipt["m_cum"], 1094)
            self.assertEqual(receipt["dsr_eff_trial_count"], 1094)
            self.assertEqual(receipt["verdict"]["ld"], "/opt/aleph-tx/current/lib")

            # Verify max(min_m_cum_trials, file_count) floor cannot be lowered by truncated inventory.
            m_small = prereg_dir / "w41_floor.json"
            m_small.write_text('{"arm":"prod_v2","min_m_cum_trials":50}\n', encoding="utf-8")
            m_small.chmod(0o644)
            sha_small = hashlib.sha256(m_small.read_bytes()).hexdigest()
            inv = root / "truncated_inv.ndjson"
            inv.write_text('{"strategy_family":"one","status":"CANDIDATE"}\n', encoding="utf-8")
            r_floor = run_blind_eval_gateway(
                prereg_manifest=Path("w41_floor.json"),
                expected_manifest_sha256=sha_small,
                ledger_path=ledger,
                runs_root=runs_root,
                eval_command=probe,
                release_json_path=release_json,
                prereg_dir=prereg_dir,
                inventory_path=inv,
            )
            self.assertEqual(r_floor["m_cum"], 50)

            m_larger = prereg_dir / "w41_larger.json"
            m_larger.write_text('{"arm":"prod_v3","min_m_cum_trials":50}\n', encoding="utf-8")
            m_larger.chmod(0o644)
            sha_larger = hashlib.sha256(m_larger.read_bytes()).hexdigest()
            inv.write_text(
                "".join(json.dumps({"strategy_family": f"f{i}"}) + "\n" for i in range(60)),
                encoding="utf-8",
            )
            r_larger = run_blind_eval_gateway(
                prereg_manifest=Path("w41_larger.json"),
                expected_manifest_sha256=sha_larger,
                ledger_path=ledger,
                runs_root=runs_root,
                eval_command=probe,
                release_json_path=release_json,
                prereg_dir=prereg_dir,
                inventory_path=inv,
            )
            self.assertEqual(r_larger["m_cum"], 60)

    def test_production_mode_rejects_bad_release_json_writable_manifest_and_symlink_escape(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as outside_tmp:
            root = Path(tmp)
            prereg_dir = root / "prereg"
            prereg_dir.mkdir(parents=True)
            manifest = prereg_dir / "w42.json"
            manifest.write_text('{"arm":"prod","min_m_cum_trials":42}\n', encoding="utf-8")
            manifest.chmod(0o644)
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()

            release_json = root / "release.json"
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"
            noop_eval = [sys.executable, "-c", "print('{}')"]

            # 1. Missing release.json
            with self.assertRaises(FileNotFoundError):
                run_blind_eval_gateway(
                    prereg_manifest=Path("w42.json"),
                    expected_manifest_sha256=sha,
                    ledger_path=ledger,
                    runs_root=runs_root,
                    eval_command=noop_eval,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                )

            # 2. Malformed or invalid release.json variants
            bad_payloads = [
                "{not-json",
                "[]",
                json.dumps({"id": "", "source_sha256": "a" * 64, "base_commit": "abcdef1"}),
                json.dumps({"id": "rel1", "source_sha256": "A" * 64, "base_commit": "abcdef1"}),
                json.dumps({"id": "rel1", "source_sha256": "a" * 63, "base_commit": "abcdef1"}),
                json.dumps({"id": "rel1", "source_sha256": "a" * 64, "base_commit": "abc123"}),
                json.dumps({"id": "rel1", "source_sha256": "a" * 64, "base_commit": "zzzzzzz"}),
            ]
            for raw in bad_payloads:
                release_json.write_text(raw, encoding="utf-8")
                with self.subTest(raw=raw):
                    with self.assertRaises(ValueError):
                        run_blind_eval_gateway(
                            prereg_manifest=Path("w42.json"),
                            expected_manifest_sha256=sha,
                            ledger_path=ledger,
                            runs_root=runs_root,
                            eval_command=noop_eval,
                            release_json_path=release_json,
                            prereg_dir=prereg_dir,
                        )

            # Restore valid release.json
            release_json.write_text(
                json.dumps({"id": "20261203-0123456789ab", "source_sha256": "d" * 64, "base_commit": "1234567"}),
                encoding="utf-8",
            )

            # 2b. Missing or non-positive min_m_cum_trials rejected in production mode
            for bad_manifest in (
                {"arm": "missing"},
                {"arm": "zero", "min_m_cum_trials": 0},
                {"arm": "neg", "min_m_cum_trials": -5},
                {"arm": "bool", "min_m_cum_trials": True},
                {"arm": "str", "min_m_cum_trials": "42"},
            ):
                bad_m = prereg_dir / "bad_mcum.json"
                bad_m.write_text(json.dumps(bad_manifest) + "\n", encoding="utf-8")
                bad_m.chmod(0o644)
                bad_sha = hashlib.sha256(bad_m.read_bytes()).hexdigest()
                with self.subTest(bad_manifest=bad_manifest):
                    with self.assertRaises(ValueError):
                        run_blind_eval_gateway(
                            prereg_manifest=Path("bad_mcum.json"),
                            expected_manifest_sha256=bad_sha,
                            ledger_path=ledger,
                            runs_root=runs_root,
                            eval_command=noop_eval,
                            release_json_path=release_json,
                            prereg_dir=prereg_dir,
                        )

            # 3. Group/world-writable prereg manifest rejected
            for bad_mode in (0o664, 0o646, 0o666):
                manifest.chmod(bad_mode)
                with self.subTest(mode=oct(bad_mode)):
                    with self.assertRaises(PermissionError):
                        run_blind_eval_gateway(
                            prereg_manifest=Path("w42.json"),
                            expected_manifest_sha256=sha,
                            ledger_path=ledger,
                            runs_root=runs_root,
                            eval_command=noop_eval,
                            release_json_path=release_json,
                            prereg_dir=prereg_dir,
                        )
            manifest.chmod(0o644)

            # 4. Symlink escape outside prereg_dir rejected
            outside = Path(outside_tmp) / "outside.json"
            outside.write_text('{"arm":"escape","min_m_cum_trials":42}\n', encoding="utf-8")
            outside.chmod(0o644)
            outside_sha = hashlib.sha256(outside.read_bytes()).hexdigest()
            escaped = prereg_dir / "escape.json"
            escaped.symlink_to(outside)
            with self.assertRaises(ValueError):
                run_blind_eval_gateway(
                    prereg_manifest=Path("escape.json"),
                    expected_manifest_sha256=outside_sha,
                    ledger_path=ledger,
                    runs_root=runs_root,
                    eval_command=noop_eval,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                )

            # 5. track01_track02_shadow evaluator unpacks manifest fields cleanly
            shadow_manifest = prereg_dir / "shadow.json"
            shadow_manifest.write_text(
                json.dumps({
                    "track": "track03",
                    "config_path": "/tmp/c.toml",
                    "tape_path": "/tmp/t.jsonl",
                    "min_m_cum_trials": 42,
                }),
                encoding="utf-8",
            )
            shadow_manifest.chmod(0o644)
            s_sha = hashlib.sha256(shadow_manifest.read_bytes()).hexdigest()
            seen_cmds: list[list[str]] = []

            def _fake_run(cmd, **_kw):
                seen_cmds.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, stdout='{"ok":true}\n', stderr="")

            with mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_run):
                run_blind_eval_gateway(
                    prereg_manifest=Path("shadow.json"),
                    expected_manifest_sha256=s_sha,
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                )
            self.assertEqual(
                seen_cmds[0],
                [
                    "/opt/aleph-tx/current/bin/track01_track02_shadow",
                    "--track",
                    "3",
                    "--config",
                    "/tmp/c.toml",
                    "--replay",
                    "/tmp/t.jsonl",
                ],
            )

            bad_shadow = prereg_dir / "shadow_bad_track.json"
            bad_shadow.write_text(
                json.dumps({
                    "track": "track99",
                    "config_path": "/tmp/c.toml",
                    "tape_path": "/tmp/t.jsonl",
                    "min_m_cum_trials": 42,
                }),
                encoding="utf-8",
            )
            bad_shadow.chmod(0o644)
            with self.assertRaises(ValueError):
                run_blind_eval_gateway(
                    prereg_manifest=Path("shadow_bad_track.json"),
                    expected_manifest_sha256=hashlib.sha256(bad_shadow.read_bytes()).hexdigest(),
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                )


if __name__ == "__main__":
    unittest.main()
