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
    _aggregate_shadow_windows,
    _sanitize_summary,
    funding_slot_evidence,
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

        ok_w44_ls, _ = HOLDOUT_HOOK.evaluate_hook_payload(
            {
                "tool_name": "Bash",
                "tool_input": {"command": "ls -la /lakehouse/20_silver_normalized/w44"},
            },
            env={},
        )
        self.assertTrue(ok_w44_ls)

    def test_blocks_zero_padded_camel_window_aliases_and_deploy_sealed_holdout(self) -> None:
        blocked_payloads = [
            {"tool_name": "Read", "tool_input": {"file_path": "/lakehouse/10_bronze_raw/tokyo-rwa-w041.ndjson.gz"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/lakehouse/20_silver_normalized/window_42/bbo.parquet"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/lakehouse/20_silver_normalized/myWindow43.parquet"}},
            {"tool_name": "Read", "tool_input": {"file_path": "deploy/sealed_holdout/tape.jsonl"}},
            {"tool_name": "Bash", "tool_input": {"command": "cat deploy/sealed_holdout/w41.json"}},
        ]
        for payload in blocked_payloads:
            allowed, _ = HOLDOUT_HOOK.evaluate_hook_payload(payload, env={})
            self.assertFalse(allowed, f"expected sealed alias blocked: {payload}")

    def test_camel_case_boundary_does_not_false_match_lowercase_tempdirs_or_words(self) -> None:
        allowed_payloads = [
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/tmp3jw42czz/first.json"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/new41.json"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/raw43.json"}},
        ]
        for payload in allowed_payloads:
            allowed, reason = HOLDOUT_HOOK.evaluate_hook_payload(payload, env={})
            self.assertTrue(allowed, f"unexpected sealed false positive ({reason}): {payload}")

        blocked_payloads = [
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/fooW42.json"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/barWin_041.parquet"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/tmp_w42abc/first.json"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/export-w41/data.json"}},
            {"tool_name": "Read", "tool_input": {"file_path": "W43.json"}},
        ]
        for payload in blocked_payloads:
            allowed, _ = HOLDOUT_HOOK.evaluate_hook_payload(payload, env={})
            self.assertFalse(allowed, f"expected sealed path blocked: {payload}")

    def test_non_sealed_tempdir_retries_past_underscored_holdout_collision(self) -> None:
        import _test_tmp

        cleaned: list[str] = []

        class _FakeTmp:
            def __init__(self, name: str) -> None:
                self.name = name

            def cleanup(self) -> None:
                cleaned.append(self.name)

        seq = iter([_FakeTmp("/tmp/tmp_w42abc"), _FakeTmp("/tmp/tmp_clean123")])
        with mock.patch.object(_test_tmp, "TemporaryDirectory", side_effect=lambda **_kw: next(seq)):
            chosen = _test_tmp.non_sealed_tempdir()
        self.assertEqual(chosen.name, "/tmp/tmp_clean123")
        self.assertEqual(cleaned, ["/tmp/tmp_w42abc"])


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
            {"tool_name": "Read", "tool_input": {"file_path": "/home/user/.config/rclone/rclone.conf"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/cert.p12"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/vault.kdbx"}},
            {"tool_name": "Read", "tool_input": {"file_path": "/tmp/wallet_main.json"}},
            {"tool_name": "Bash", "tool_input": {"command": "cat ~/.config/rclone/rclone.conf"}},
            {"tool_name": "Bash", "tool_input": {"command": "cargo run --bin entropy_lighter_basis -- --canary"}},
            {"tool_name": "Bash", "tool_input": {"command": "cargo run --bin pair_basis -- --portfolio-canary"}},
            {"tool_name": "Bash", "tool_input": {"command": "cargo run --bin entropy_lighter_basis -- --flatten-once"}},
            {"tool_name": "Bash", "tool_input": {"command": "sudo systemctl restart aleph-tx-trader.service"}},
            {"tool_name": "Bash", "tool_input": {"command": "git commit -am 'wip'"}},
            {"tool_name": "Bash", "tool_input": {"command": "git commit --all -m 'wip'"}},
        ]
        for payload in bad_payloads:
            allowed, _ = SECRETS_HOOK.evaluate_hook_payload(payload)
            self.assertFalse(allowed, f"expected violation blocked: {payload}")

    def test_allows_offline_commands_and_env_examples(self) -> None:
        good_payloads = [
            {"tool_name": "Read", "tool_input": {"file_path": ".env.example"}},
            {"tool_name": "Bash", "tool_input": {"command": "make fmt-check && make check && make test"}},
            {"tool_name": "Bash", "tool_input": {"command": "make trade MODE=check CONFIG=config.example.toml"}},
            {
                "tool_name": "Bash",
                "tool_input": {
                    "command": "cargo run --bin entropy_lighter_basis -- --canary-preflight"
                },
            },
        ]
        for payload in good_payloads:
            allowed, reason = SECRETS_HOOK.evaluate_hook_payload(payload)
            self.assertTrue(allowed, f"unexpected block ({reason}): {payload}")


class SealedEvalGatewayTests(unittest.TestCase):
    def test_marker_cleanup_error_preserves_committed_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "synthetic.json"
            manifest.write_text("{}", encoding="utf-8")
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
            ledger = root / "ledger.jsonl"

            def evaluate():
                return run_blind_eval_gateway(
                    prereg_manifest=manifest, expected_manifest_sha256=sha, ledger_path=ledger,
                    runs_root=root / "runs", eval_command=[sys.executable, "-c", "print('{}')"],
                    repo_root=root, skip_git_clean_check=True,
                )

            with mock.patch.object(Path, "unlink", side_effect=PermissionError), mock.patch("sys.stderr"):
                receipt = evaluate()
            self.assertEqual(receipt, json.loads(ledger.read_text()))
            self.assertEqual(receipt["returncode"], 0)
            with self.assertRaisesRegex(RuntimeError, "already executed"):
                evaluate()

    def test_interruption_before_receipt_keeps_manifest_consumed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "synthetic.json"
            manifest.write_text("{}", encoding="utf-8")
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
            ledger = root / "ledger.jsonl"
            marker = root / f"ledger.jsonl.{sha}.pending"

            def evaluate() -> None:
                run_blind_eval_gateway(
                    prereg_manifest=manifest, expected_manifest_sha256=sha, ledger_path=ledger,
                    runs_root=root / "runs", eval_command=[sys.executable, "-c", "print('{}')"],
                    repo_root=root, skip_git_clean_check=True,
                )

            def interrupted(*args, **kwargs):
                self.assertTrue(marker.is_file())
                raise InterruptedError("synthetic evaluator interruption")

            with mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=interrupted) as child:
                with self.assertRaises(InterruptedError):
                    evaluate()
                with self.assertRaisesRegex(RuntimeError, "single-shot violation"):
                    evaluate()
                child.assert_called_once()
            self.assertEqual(ledger.read_bytes(), b"")
            self.assertEqual(list((root / "runs").iterdir()), [])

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

            # Malformed or non-object rows in methodology inventory MUST fail closed (never drop!).
            inv.write_text(
                json.dumps({"trial": 1}) + "\nnot-json-fail-closed\n",
                encoding="utf-8",
            )
            manifest2 = root / "prereg2.json"
            manifest2.write_text('{"arm":"v6_corrupt"}\n', encoding="utf-8")
            sha2 = hashlib.sha256(manifest2.read_bytes()).hexdigest()
            with self.assertRaisesRegex(RuntimeError, "malformed methodology inventory"):
                run_blind_eval_gateway(
                    prereg_manifest=manifest2,
                    expected_manifest_sha256=sha2,
                    ledger_path=ledger,
                    runs_root=runs_root,
                    eval_command=[sys.executable, "-c", "print('{}')"],
                    repo_root=root,
                    skip_git_clean_check=True,
                )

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

            # 5. track01_track02_shadow evaluator binds config/tape/evaluator digests cleanly in single-window mode
            fake_eval = root / "track01_track02_shadow"
            fake_eval.write_bytes(b"#!/bin/sh\nexit 0\n")
            fake_eval.chmod(0o755)
            fake_eval_sha = hashlib.sha256(fake_eval.read_bytes()).hexdigest()

            s_cfg = prereg_dir / "single.toml"
            s_cfg.write_text("capital_usd = 400.0\nmin_entry_edge_bps = 0.30\n", encoding="utf-8")
            s_cfg.chmod(0o644)
            s_cfg_sha = hashlib.sha256(s_cfg.read_bytes()).hexdigest()
            s_tape = prereg_dir / "single.jsonl"
            s_tape.write_text('{"now_ms":1000}\n{"now_ms":2000}\n', encoding="utf-8")
            s_tape.chmod(0o444)
            s_tape_sha = hashlib.sha256(s_tape.read_bytes()).hexdigest()

            shadow_manifest = prereg_dir / "shadow.json"
            shadow_manifest.write_text(
                json.dumps({
                    "track": "track03",
                    "evaluator_sha256": fake_eval_sha,
                    "config_path": "single.toml",
                    "config_sha256": s_cfg_sha,
                    "tape_path": "single.jsonl",
                    "tape_sha256": s_tape_sha,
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

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_run),
            ):
                r_single = run_blind_eval_gateway(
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
                    str(fake_eval),
                    "--track",
                    "3",
                    "--config",
                    str(s_cfg.resolve()),
                    "--replay",
                    str(s_tape.resolve()),
                ],
            )
            self.assertEqual(r_single["verdict"]["config_sha256"], s_cfg_sha)
            self.assertEqual(r_single["verdict"]["tape_sha256"], s_tape_sha)
            self.assertEqual(r_single["verdict"]["capital_source"], "config_verified")
            self.assertEqual(r_single["verdict"]["verified_capital_usd"], 400.0)

            self.assertIsNone(r_single["verdict"]["capacity_evidence"]["qualified_maker_volume_usd"])
            for i, bad_stdout in enumerate(('{"track":"02_hedge_arbitrage"}', "not a report")):
                bad_ledger = root / f"invalid-report-{i}.jsonl"
                with (
                    mock.patch.dict(
                        "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                        {"track01_track02_shadow": (str(fake_eval),)},
                    ),
                    mock.patch("aleph_sealed_eval_gateway.subprocess.run",
                               return_value=subprocess.CompletedProcess([], 0, stdout=bad_stdout, stderr="")),
                ):
                    invalid = run_blind_eval_gateway(
                        prereg_manifest=Path("shadow.json"), expected_manifest_sha256=s_sha,
                        evaluator="track01_track02_shadow", ledger_path=bad_ledger, runs_root=runs_root,
                        release_json_path=release_json, prereg_dir=prereg_dir,
                    )
                self.assertEqual(invalid["returncode"], 1)
                self.assertEqual(json.loads(bad_ledger.read_text())["returncode"], 1)

            bad_shadow = prereg_dir / "shadow_bad_track.json"
            bad_shadow.write_text(
                json.dumps({
                    "track": "track99",
                    "evaluator_sha256": fake_eval_sha,
                    "config_path": "single.toml",
                    "config_sha256": s_cfg_sha,
                    "tape_path": "single.jsonl",
                    "tape_sha256": s_tape_sha,
                    "min_m_cum_trials": 42,
                }),
                encoding="utf-8",
            )
            bad_shadow.chmod(0o644)
            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                self.assertRaises(ValueError),
            ):
                run_blind_eval_gateway(
                    prereg_manifest=Path("shadow_bad_track.json"),
                    expected_manifest_sha256=hashlib.sha256(bad_shadow.read_bytes()).hexdigest(),
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                )

    def test_sanitize_summary_preserves_scalar_fills_and_trades_only(self) -> None:
        raw = {
            "fills": 7277,
            "trades": 42,
            "nested_float": {"fills": 12.0, "trades": 3},
            "frames": [{"px": 100.0}],
            "raw_fills": [{"px": 100.0}],
            "arms": [
                {"symbol": "META", "fills": 2508, "raw_fills": [{"id": 1}], "ticks": [1, 2]},
                {"symbol": "LEAK", "fills": [{"id": 2}], "trades": {"count": 1}},
                {"symbol": "STR_LEAK", "fills": "2508", "trades": None},
            ],
        }
        san = _sanitize_summary(raw)
        self.assertEqual(san["fills"], 7277)
        self.assertEqual(san["trades"], 42)
        self.assertEqual(san["nested_float"], {"fills": 12.0, "trades": 3})
        self.assertNotIn("frames", san)
        self.assertNotIn("raw_fills", san)
        self.assertEqual(san["arms"][0], {"symbol": "META", "fills": 2508})
        self.assertEqual(san["arms"][1], {"symbol": "LEAK"})
        self.assertEqual(san["arms"][2], {"symbol": "STR_LEAK"})

    def test_shadow_multi_window_atomic_eval_breaker_and_fail_closed_paths(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp,
            tempfile.TemporaryDirectory() as outside_tmp,
        ):
            root = Path(tmp)
            prereg_dir = root / "prereg"
            vault_dir = root / "vault_data"
            prereg_dir.mkdir(parents=True)
            vault_dir.mkdir(parents=True)

            release_json = root / "release.json"
            release_json.write_text(
                json.dumps({"id": "20261203-abcdef012345", "source_sha256": "e" * 64, "base_commit": "abcdef1"}),
                encoding="utf-8",
            )
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"
            fake_eval = root / "track01_track02_shadow"
            fake_eval.write_bytes(b"#!/bin/sh\nexit 0\n")
            fake_eval.chmod(0o755)
            fake_eval_sha = hashlib.sha256(fake_eval.read_bytes()).hexdigest()

            win_entries = []
            ts_base = {"w41": 1000, "w42": 3000, "w43": 5000}
            for wid in ("w41", "w42", "w43"):
                cfg_p = prereg_dir / f"{wid}.toml"
                cfg_p.write_text("capital_usd = 400.0\n", encoding="utf-8")
                cfg_p.chmod(0o644)
                tape_p = vault_dir / f"{wid}.jsonl"
                t0 = ts_base[wid]
                tape_p.write_text(
                    "\n".join([
                        json.dumps({
                            "kind": "track3_ref",
                            "symbol_id": 1,
                            "exchange_id": 1,
                            "now_ms": t0,
                            "bid": 100.0,
                        }),
                        json.dumps({
                            "kind": "track3_ref",
                            "symbol_id": 1,
                            "exchange_id": 1,
                            "now_ms": t0 + 1000,
                            "bid": 100.0,
                        }),
                    ])
                    + "\n",
                    encoding="utf-8",
                )
                tape_p.chmod(0o444)
                win_entries.append({
                    "window_id": wid,
                    "config_path": f"{wid}.toml",
                    "config_sha256": hashlib.sha256(cfg_p.read_bytes()).hexdigest(),
                    "tape_path": str(tape_p),
                    "tape_sha256": hashlib.sha256(tape_p.read_bytes()).hexdigest(),
                })

            def _mk_manifest(name: str, obj: dict) -> tuple[Path, str]:
                p = prereg_dir / name
                payload = {"evaluator_sha256": fake_eval_sha, **obj}
                p.write_text(json.dumps(payload) + "\n", encoding="utf-8")
                p.chmod(0o644)
                return p, hashlib.sha256(p.read_bytes()).hexdigest()

            # 1. Pre-lock fail-closed checks (must never write to ledger)
            outside_tape = Path(outside_tmp) / "outside.jsonl"
            outside_tape.write_text("{}\n", encoding="utf-8")
            escaped_link = vault_dir / "escaped.jsonl"
            escaped_link.symlink_to(outside_tape)
            bad_specs: list[tuple[dict, type[Exception]]] = [
                ({"track": "3", "windows": [], "min_m_cum_trials": 1109}, ValueError),
                (
                    {
                        "track": "3",
                        "windows": [win_entries[0], {**win_entries[0], "window_id": "W41"}],
                        "min_m_cum_trials": 1109,
                    },
                    ValueError,
                ),
                (
                    {
                        "track": "3",
                        "config_path": "w41.toml",
                        "windows": [win_entries[0]],
                        "min_m_cum_trials": 1109,
                    },
                    ValueError,
                ),
                (
                    {
                        "track": "3",
                        "windows": [
                            {
                                **win_entries[0],
                                "window_id": "../w41",
                            }
                        ],
                        "min_m_cum_trials": 1109,
                    },
                    ValueError,
                ),
                (
                    {
                        "track": "3",
                        "windows": [
                            {
                                **win_entries[0],
                                "tape_path": str(escaped_link),
                                "tape_sha256": hashlib.sha256(outside_tape.read_bytes()).hexdigest(),
                            }
                        ],
                        "min_m_cum_trials": 1109,
                    },
                    ValueError,
                ),
                (
                    {
                        "track": "3",
                        "windows": [
                            {
                                "window_id": "w41",
                                "config_path": "w41.toml",
                                "config_sha256": win_entries[0]["config_sha256"],
                                "tape_path": str(vault_dir / "missing.jsonl"),
                                "tape_sha256": "0" * 64,
                            }
                        ],
                        "min_m_cum_trials": 1109,
                    },
                    FileNotFoundError,
                ),
            ]
            with mock.patch.dict(
                "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                {"track01_track02_shadow": (str(fake_eval),)},
            ):
                for idx, (spec, exc_cls) in enumerate(bad_specs):
                    m_p, m_sha = _mk_manifest(f"bad_{idx}.json", spec)
                    with self.subTest(idx=idx, exc=exc_cls.__name__):
                        with self.assertRaises(exc_cls):
                            run_blind_eval_gateway(
                                prereg_manifest=Path(m_p.name),
                                expected_manifest_sha256=m_sha,
                                evaluator="track01_track02_shadow",
                                ledger_path=ledger,
                                runs_root=runs_root,
                                release_json_path=release_json,
                                prereg_dir=prereg_dir,
                                allowed_data_roots=[vault_dir],
                            )
                (prereg_dir / "w41.toml").chmod(0o664)
                m_wr, m_wr_sha = _mk_manifest(
                    "bad_wr.json",
                    {"track": "3", "windows": [win_entries[0]], "min_m_cum_trials": 1109},
                )
                with self.assertRaises(PermissionError):
                    run_blind_eval_gateway(
                        prereg_manifest=Path(m_wr.name),
                        expected_manifest_sha256=m_wr_sha,
                        evaluator="track01_track02_shadow",
                        ledger_path=ledger,
                        runs_root=runs_root,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )
            (prereg_dir / "w41.toml").chmod(0o644)
            self.assertFalse(ledger.exists())

            # 2. Successful atomic 3-window SURVIVED run -> 1 ledger line, replay blocked, scalar fills kept
            ok_manifest, ok_sha = _mk_manifest(
                "core4_w41_w43.json",
                {"track": "track03", "initial_capital_usd": 400.0, "windows": win_entries, "min_m_cum_trials": 1109},
            )
            seen_cmds: list[list[str]] = []

            def _fake_shadow_ok(cmd, **_kw):
                seen_cmds.append(list(cmd))
                rep = {
                    "terminal_drain_verified": True,
                    "capacity": {
                        "quota_feasible": True, "budget_max_weight_per_window": 40,
                        "peak_1m_budget_weight": 20, "budget_overflow_dispatches": 0,
                        "orders_before_declared_start": 0, "fills_before_declared_start": 0,
                        "qualified_maker_volume_usd": None, "unverified_maker_volume_usd": 100000.0,
                    },
                    "realized_pnl_usd": 4.0,
                    "unrealized_pnl_usd": 0.0,
                    "maker_volume_usd": 100000.0,
                    "taker_volume_usd": 0.0,
                    "fills": 1000,
                    "cancels": 20000,
                    "cancel_in_flight_toxic_fills": 100,
                    "lead_shield_cancels": 50,
                    "defense_blocked_entries": 5000,
                    "max_drawdown_usd": 0.9,
                    "raw_fills": [{"px": 100.0}],
                    "arms": [
                        {
                            "symbol": "META",
                            "realized_pnl_usd": 1.6,
                            "unrealized_pnl_usd": 0.0,
                            "maker_volume_usd": 40000.0,
                            "fills": 400,
                            "lead_shield_cancels": 10,
                            "cancel_in_flight_toxic_fills": 30,
                            "defense_transitions": 100,
                            "defense_blocked_entries": 500,
                            "raw_fills": [{"id": 1}],
                        },
                        {
                            "symbol": "MU",
                            "realized_pnl_usd": 1.2,
                            "unrealized_pnl_usd": 0.0,
                            "maker_volume_usd": 20000.0,
                            "fills": 250,
                            "lead_shield_cancels": 25,
                            "cancel_in_flight_toxic_fills": 25,
                            "defense_transitions": 50,
                            "defense_blocked_entries": 200,
                            "ticks": [1],
                        },
                        {
                            "symbol": "MSFT",
                            "realized_pnl_usd": 1.0,
                            "unrealized_pnl_usd": 0.0,
                            "maker_volume_usd": 30000.0,
                            "fills": 250,
                            "lead_shield_cancels": 10,
                            "cancel_in_flight_toxic_fills": 25,
                            "defense_transitions": 80,
                            "defense_blocked_entries": 300,
                        },
                        {
                            "symbol": "AMZN",
                            "realized_pnl_usd": 0.2,
                            "unrealized_pnl_usd": 0.0,
                            "maker_volume_usd": 10000.0,
                            "fills": 100,
                            "lead_shield_cancels": 5,
                            "cancel_in_flight_toxic_fills": 20,
                            "defense_transitions": 120,
                            "defense_blocked_entries": 4000,
                        },
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_shadow_ok),
            ):
                r_ok = run_blind_eval_gateway(
                    prereg_manifest=Path(ok_manifest.name),
                    expected_manifest_sha256=ok_sha,
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            self.assertEqual(len(seen_cmds), 3)
            self.assertEqual(r_ok["returncode"], 0)
            v_ok = r_ok["verdict"]
            self.assertTrue(v_ok["multi_window"])
            self.assertEqual(v_ok["aggregation_kind"], "independent_window_aggregate")
            self.assertFalse(v_ok["continuous_session"])
            self.assertEqual(v_ok["capital_source"], "config_verified")
            self.assertEqual(v_ok["verified_capital_usd"], 400.0)
            self.assertEqual(v_ok["window_win_rate"], 1.0)
            self.assertIn("independent", v_ok["boundary_note"].lower())
            self.assertEqual(v_ok["window_count"], 3)
            self.assertEqual(v_ok["fills"], 3000)
            self.assertAlmostEqual(v_ok["total_eq_usd"], 12.0, places=4)
            self.assertAlmostEqual(v_ok["breakeven_extra_bps"], 0.4, places=4)
            self.assertEqual(v_ok["breaker"]["verdict"], "SURVIVED")
            self.assertEqual(v_ok["by_symbol"]["META"]["fills"], 1200)
            self.assertEqual(v_ok["windows"][0]["fills"], 1000)
            self.assertEqual(v_ok["windows"][0]["config_capital_usd"], 400.0)
            self.assertEqual(v_ok["windows"][0]["tape_start_ms"], 1000)
            self.assertEqual(v_ok["windows"][0]["tape_end_ms"], 2000)
            self.assertEqual(v_ok["windows"][0]["tape_event_count"], 2)
            self.assertEqual(len(v_ok["windows"][0]["tape_sha256"]), 64)
            self.assertEqual(len(v_ok["windows"][0]["config_sha256"]), 64)
            self.assertNotIn("raw_fills", v_ok["windows"][0])
            self.assertNotIn("raw_fills", v_ok["windows"][0]["arms"][0])
            self.assertEqual(v_ok["windows"][0]["arms"][0]["fills"], 400)
            self.assertEqual(len(ledger.read_text(encoding="utf-8").splitlines()), 1)

            # Second execution of same manifest must fail single-shot check.
            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_shadow_ok),
            ):
                with self.assertRaises(RuntimeError):
                    run_blind_eval_gateway(
                        prereg_manifest=Path(ok_manifest.name),
                        expected_manifest_sha256=ok_sha,
                        evaluator="track01_track02_shadow",
                        ledger_path=ledger,
                        runs_root=runs_root,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )

            # 3. Breaker killed variant (< 0.25 bps BE + >50% LOSO)
            kill_manifest, kill_sha = _mk_manifest(
                "core4_kill.json",
                {"track": "3", "windows": win_entries, "min_m_cum_trials": 1109},
            )

            def _fake_shadow_kill(cmd, **_kw):
                rep = {
                    "realized_pnl_usd": 1.0,
                    "unrealized_pnl_usd": 0.0,
                    "maker_volume_usd": 100000.0,
                    "taker_volume_usd": 0.0,
                    "fills": 500,
                    "max_drawdown_usd": 0.5,
                    "arms": [
                        {
                            "symbol": "META",
                            "realized_pnl_usd": 0.8,
                            "unrealized_pnl_usd": 0.0,
                            "maker_volume_usd": 50000.0,
                            "fills": 300,
                        },
                        {
                            "symbol": "MU",
                            "realized_pnl_usd": 0.2,
                            "unrealized_pnl_usd": 0.0,
                            "maker_volume_usd": 50000.0,
                            "fills": 200,
                        },
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_shadow_kill),
            ):
                r_kill = run_blind_eval_gateway(
                    prereg_manifest=Path(kill_manifest.name),
                    expected_manifest_sha256=kill_sha,
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            self.assertEqual(r_kill["verdict"]["breaker"]["verdict"], "BREAKER_KILLED")
            self.assertEqual(
                set(r_kill["verdict"]["breaker"]["killed_attacks"]),
                {"attack_1_loso", "attack_4_cost_sweep"},
            )

            # 4. Mid-batch failure stops atomically before w43 and still consumes single-shot ledger entry once.
            fail_manifest, fail_sha = _mk_manifest(
                "core4_fail_mid.json",
                {"track": "3", "initial_capital_usd": 400.0, "windows": win_entries, "min_m_cum_trials": 1110},
            )
            call_num = {"n": 0}

            def _fake_shadow_mid_fail(cmd, **_kw):
                call_num["n"] += 1
                if call_num["n"] == 2:
                    return subprocess.CompletedProcess(cmd, 3, stdout="", stderr="boom")
                return _fake_shadow_ok(cmd)

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_shadow_mid_fail),
            ):
                r_mid = run_blind_eval_gateway(
                    prereg_manifest=Path(fail_manifest.name),
                    expected_manifest_sha256=fail_sha,
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            self.assertEqual(call_num["n"], 2)
            self.assertEqual(r_mid["returncode"], 3)
            self.assertEqual(r_mid["verdict"]["failed_window_id"], "w42")
            self.assertEqual(r_mid["verdict"]["completed_windows"], 1)
            self.assertEqual(len(ledger.read_text(encoding="utf-8").splitlines()), 3)

    def test_shadow_multi_window_rejects_duplicate_overlapping_tapes_and_capital_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prereg_dir = root / "prereg"
            vault_dir = root / "vault_data"
            prereg_dir.mkdir(parents=True)
            vault_dir.mkdir(parents=True)
            release_json = root / "release.json"
            release_json.write_text(
                json.dumps({"id": "20261204-abcdef012345", "source_sha256": "e" * 64, "base_commit": "abcdef1"}),
                encoding="utf-8",
            )
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"
            fake_eval = root / "track01_track02_shadow"
            fake_eval.write_bytes(b"#!/bin/sh\nexit 0\n")
            fake_eval.chmod(0o755)
            fake_eval_sha = hashlib.sha256(fake_eval.read_bytes()).hexdigest()

            def _mk_cfg(name: str, cap_line: str) -> Path:
                p = prereg_dir / name
                p.write_text(cap_line, encoding="utf-8")
                p.chmod(0o644)
                return p

            def _mk_tape(name: str, lines: list[str]) -> Path:
                p = vault_dir / name
                p.write_text("\n".join(lines) + ("\n" if lines else ""), encoding="utf-8")
                p.chmod(0o444)
                return p

            def _mk_manifest(name: str, obj: dict) -> tuple[Path, str]:
                p = prereg_dir / name
                payload = {"evaluator_sha256": fake_eval_sha, **obj}
                p.write_text(json.dumps(payload) + "\n", encoding="utf-8")
                p.chmod(0o644)
                return p, hashlib.sha256(p.read_bytes()).hexdigest()

            c400a = _mk_cfg("c_400_a.toml", "capital_usd = 400.0\nmin_entry_edge_bps = 0.30\n")
            c400b = _mk_cfg("c_400_b.toml", "capital_usd = 400.0\nmin_entry_edge_bps = 0.30\n")
            c200 = _mk_cfg("c_200.toml", "capital_usd = 200.0\n")
            c250a = _mk_cfg("c_250_a.toml", "capital_usd = 250.0\n")
            c250b = _mk_cfg("c_250_b.toml", "capital_usd = 250.0\n")
            cmiss = _mk_cfg("c_missing.toml", "daily_loss_limit_pct = 0.05\n")
            czero = _mk_cfg("c_zero.toml", "capital_usd = 0.0\n")

            def _h(p: Path) -> str:
                return hashlib.sha256(p.read_bytes()).hexdigest()

            t_w1 = _mk_tape("t_w1.jsonl", ['{"now_ms":1000}', '{"now_ms":2000}'])
            t_w1_copy = _mk_tape("t_w1_copy.jsonl", ['{"now_ms":1000}', '{"now_ms":2000}'])
            t_overlap = _mk_tape("t_overlap.jsonl", ['{"now_ms":1500}', '{"now_ms":3000}'])
            t_touch = _mk_tape("t_touch.jsonl", ['{"now_ms":2000}', '{"now_ms":3000}'])
            t_empty = _mk_tape("t_empty.jsonl", [])
            t_no_ts = _mk_tape("t_no_ts.jsonl", ['{"px":100.0}'])
            t_bool_ts = _mk_tape("t_bool_ts.jsonl", ['{"now_ms":true}'])
            t_w2 = _mk_tape("t_w2.jsonl", ['{"now_ms":3000}', '{"now_ms":4000}'])

            def _ent(
                wid: str,
                cfg: Path,
                tape: Path,
                *,
                cfg_sha: str | None = None,
                tape_sha: str | None = None,
            ) -> dict:
                return {
                    "window_id": wid,
                    "config_path": cfg.name,
                    "config_sha256": _h(cfg) if cfg_sha is None else cfg_sha,
                    "tape_path": str(tape),
                    "tape_sha256": _h(tape) if tape_sha is None else tape_sha,
                }

            reject_cases = [
                # 1. Same tape path reused across two window IDs
                [_ent("w1", c400a, t_w1), _ent("w2", c400b, t_w1)],
                # 2. Different filenames with identical tape bytes
                [_ent("w1", c400a, t_w1), _ent("w2", c400b, t_w1_copy)],
                # 3. Overlapping time ranges ([1000, 2000] vs [1500, 3000])
                [_ent("w1", c400a, t_w1), _ent("w2", c400b, t_overlap)],
                # 4. Boundary-touching intervals ([1000, 2000] vs [2000, 3000])
                [_ent("w1", c400a, t_w1), _ent("w2", c400b, t_touch)],
                # 5. Empty or unverifiable timestamps
                [_ent("w1", c400a, t_empty)],
                [_ent("w1", c400a, t_no_ts)],
                [_ent("w1", c400a, t_bool_ts)],
                # 6. Cross-window config capital mismatch (400 vs 200)
                [_ent("w1", c400a, t_w1), _ent("w2", c200, t_w2)],
                # 7. Config missing or zero capital_usd
                [_ent("w1", cmiss, t_w1)],
                [_ent("w1", czero, t_w1)],
                # 8. Swapped config_sha256 or tape_sha256
                [_ent("w1", c400a, t_w1, cfg_sha="f" * 64)],
                [_ent("w1", c400a, t_w1, tape_sha="f" * 64)],
            ]
            with mock.patch.dict(
                "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                {"track01_track02_shadow": (str(fake_eval),)},
            ):
                for idx, windows in enumerate(reject_cases):
                    m_p, m_sha = _mk_manifest(
                        f"rej_{idx}.json",
                        {"track": "3", "windows": windows, "min_m_cum_trials": 1109},
                    )
                    with self.subTest(case=idx):
                        with self.assertRaises(ValueError):
                            run_blind_eval_gateway(
                                prereg_manifest=Path(m_p.name),
                                expected_manifest_sha256=m_sha,
                                evaluator="track01_track02_shadow",
                                ledger_path=ledger,
                                runs_root=runs_root,
                                release_json_path=release_json,
                                prereg_dir=prereg_dir,
                                allowed_data_roots=[vault_dir],
                            )

                # Manifest initial_capital_usd mismatch vs config capital_usd (1000 vs 400)
                m_cap, m_cap_sha = _mk_manifest(
                    "rej_manifest_cap.json",
                    {
                        "track": "3",
                        "initial_capital_usd": 1000.0,
                        "windows": [
                            _ent("w1", c400a, t_w1),
                            _ent("w2", c400b, t_w2),
                        ],
                        "min_m_cum_trials": 1109,
                    },
                )
                with self.assertRaises(ValueError):
                    run_blind_eval_gateway(
                        prereg_manifest=Path(m_cap.name),
                        expected_manifest_sha256=m_cap_sha,
                        evaluator="track01_track02_shadow",
                        ledger_path=ledger,
                        runs_root=runs_root,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )

                # Swapping one strategy param (same capital_usd=400.0) must fail both modes.
                m_single_swap, m_single_swap_sha = _mk_manifest(
                    "single_swap.json",
                    {
                        "track": "3",
                        "config_path": c400a.name,
                        "config_sha256": _h(c400a),
                        "tape_path": str(t_w1),
                        "tape_sha256": _h(t_w1),
                        "min_m_cum_trials": 1109,
                    },
                )
                m_multi_swap, m_multi_swap_sha = _mk_manifest(
                    "multi_swap.json",
                    {
                        "track": "3",
                        "windows": [_ent("w1", c400a, t_w1), _ent("w2", c400b, t_w2)],
                        "min_m_cum_trials": 1109,
                    },
                )
                c400a.write_text("capital_usd = 400.0\nmin_entry_edge_bps = 0.25\n", encoding="utf-8")
                for sw_name, sw_sha in (
                    (m_single_swap.name, m_single_swap_sha),
                    (m_multi_swap.name, m_multi_swap_sha),
                ):
                    with self.subTest(swapped=sw_name):
                        with self.assertRaises(ValueError):
                            run_blind_eval_gateway(
                                prereg_manifest=Path(sw_name),
                                expected_manifest_sha256=sw_sha,
                                evaluator="track01_track02_shadow",
                                ledger_path=ledger,
                                runs_root=runs_root,
                                release_json_path=release_json,
                                prereg_dir=prereg_dir,
                                allowed_data_roots=[vault_dir],
                            )
            self.assertFalse(ledger.exists())

            # Omitting manifest initial_capital_usd derives threshold from config capital_usd=250.0 (not 400.0).
            # A -40.0 loss passes a 400*0.15=60 limit, but MUST fail 250*0.15=37.5 -> attack_3 BREAKER_KILLED.
            m_ok, m_ok_sha = _mk_manifest(
                "derived_250.json",
                {
                    "track": "1",
                    "windows": [
                        _ent("w1", c250a, t_w1),
                        _ent("w2", c250b, t_w2),
                    ],
                    "min_m_cum_trials": 1109,
                },
            )
            win_num = {"n": 0}

            def _fake_loss_40(cmd, **_kw):
                win_num["n"] += 1
                pnl = -40.0 if win_num["n"] == 1 else 100.0
                rep = {
                    "track": "01_quant_profit",
                    "realized_pnl_usd": pnl,
                    "unrealized_pnl_usd": 0.0,
                    "total_fees_usd": 1.0,
                    "traded_notional_usd": 100000.0,
                    "open_notional_usd": 0.0,
                    "trades": 100,
                    "max_drawdown_usd": 10.0,
                    "arms": [
                        {
                            "symbol": "META",
                            "realized_pnl_usd": pnl * 0.4,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.5,
                            "traded_notional_usd": 50000.0,
                            "open_notional_usd": 0.0,
                            "trades": 50,
                        },
                        {
                            "symbol": "MU",
                            "realized_pnl_usd": pnl * 0.6,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.5,
                            "traded_notional_usd": 50000.0,
                            "open_notional_usd": 0.0,
                            "trades": 50,
                        },
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_loss_40),
            ):
                r_250 = run_blind_eval_gateway(
                    prereg_manifest=Path(m_ok.name),
                    expected_manifest_sha256=m_ok_sha,
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            v = r_250["verdict"]
            self.assertEqual(v["verified_capital_usd"], 250.0)
            self.assertEqual(v["window_win_rate"], 0.5)
            self.assertEqual(
                v["breaker"]["attacks"]["attack_3_worst_window"]["metrics"]["max_single_window_loss_limit_usd"],
                37.5,
            )
            self.assertIn("attack_3_worst_window", v["breaker"]["killed_attacks"])
            self.assertEqual(v["breaker"]["verdict"], "BREAKER_KILLED")

    def test_pending_terminal_order_stays_unverified_with_zero_position(self) -> None:
        report = {
            "track": "03_incentive_turnover", "maker_volume_usd": 1000,
            "realized_pnl_usd": 3, "terminal_residual_notional_usd": 0,
            "arms": [{"symbol": sym, "realized_pnl_usd": 1} for sym in ("A", "B", "C")],
            "capacity": {
                "quota_feasible": True, "orders_before_declared_start": 0, "fills_before_declared_start": 0,
            },
        }
        for flat in (True, False, None):
            summary = _aggregate_shadow_windows(
                [("window", {**report, "terminal_state_flat": flat})], initial_capital_usd=400, m_cum=1,
            )
            self.assertEqual(summary["unknown_close_cost_windows"], 0 if flat else 1)
            self.assertEqual(summary["breaker"]["verdict"], "SURVIVED" if flat else "INCOMPLETE_DIAGNOSTIC")
            sweep = summary["breaker"]["attacks"]["attack_4_cost_sweep"]["metrics"]["sweep"]
            self.assertIs(sweep[0]["positive"], True if flat else None)

    def test_partial_or_invalid_settlement_counters_do_not_certify_a_window(self) -> None:
        self.assertEqual(funding_slot_evidence({}), (0, None))
        self.assertEqual(funding_slot_evidence({"unverified_settlement_slots": -1}), (0, False))
        leaves = [{"report": {"unverified_settlement_slots": 0}}, {"report": {}}]
        self.assertEqual(funding_slot_evidence({"symbols": leaves}), (0, None))
        leaves[1]["report"]["unverified_settlement_slots"] = 3
        self.assertEqual(funding_slot_evidence({"symbols": leaves, "unverified_settlement_slots": 0}), (3, False))
        report = {"track": "02_hedge_arbitrage", "terminal_state_flat": True,
                  "realized_funding_net_usd": 1.25, "symbols": leaves}
        summary = _aggregate_shadow_windows([("W01", report)], initial_capital_usd=500, m_cum=1, track="2")
        self.assertIsNone(summary["total_funding_pnl_usd"])
        self.assertEqual(summary["known_funding_subtotal_usd"], 1.25)
        self.assertFalse(summary["funding_evidence_complete"])

    def test_shadow_multi_window_typed_track_adapters_and_honest_scoring(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prereg_dir = root / "prereg"
            vault_dir = root / "vault_data"
            prereg_dir.mkdir(parents=True)
            vault_dir.mkdir(parents=True)
            release_json = root / "release.json"
            release_json.write_text(
                json.dumps({"id": "20261204-abcdef012345", "source_sha256": "e" * 64, "base_commit": "abcdef1"}),
                encoding="utf-8",
            )
            ledger_t = root / "ledger.jsonl"
            runs_root_t = root / "runs"
            fake_eval_t = root / "track01_track02_shadow"
            fake_eval_t.write_bytes(b"#!/bin/sh\nexit 0\n")
            fake_eval_t.chmod(0o755)
            fake_eval_t_sha = hashlib.sha256(fake_eval_t.read_bytes()).hexdigest()

            cfg1 = prereg_dir / "cfg_w1.toml"
            cfg2 = prereg_dir / "cfg_w2.toml"
            for p in (cfg1, cfg2):
                p.write_text("capital_usd = 400.0\n", encoding="utf-8")
                p.chmod(0o644)

            t1 = vault_dir / "w1.jsonl"
            t2 = vault_dir / "w2.jsonl"
            t1.write_text('{"now_ms":1000}\n{"now_ms":2000}\n', encoding="utf-8")
            t2.write_text('{"now_ms":3000}\n{"now_ms":4000}\n', encoding="utf-8")
            t1.chmod(0o444)
            t2.chmod(0o444)

            def _h(p: Path) -> str:
                return hashlib.sha256(p.read_bytes()).hexdigest()

            def _mk_win(wid: str, cfg: Path, tape: Path) -> dict:
                return {
                    "window_id": wid,
                    "config_path": cfg.name,
                    "config_sha256": _h(cfg),
                    "tape_path": str(tape),
                    "tape_sha256": _h(tape),
                }

            def _run(name: str, manifest_obj: dict, fake_fn) -> dict:
                p = prereg_dir / name
                payload = {"evaluator_sha256": fake_eval_t_sha, **manifest_obj}
                p.write_text(json.dumps(payload) + "\n", encoding="utf-8")
                p.chmod(0o644)
                sha = _h(p)
                with (
                    mock.patch.dict(
                        "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                        {"track01_track02_shadow": (str(fake_eval_t),)},
                    ),
                    mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=fake_fn),
                ):
                    return run_blind_eval_gateway(
                        prereg_manifest=Path(p.name),
                        expected_manifest_sha256=sha,
                        evaluator="track01_track02_shadow",
                        ledger_path=ledger_t,
                        runs_root=runs_root_t,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )

            wins = [_mk_win("w1", cfg1, t1), _mk_win("w2", cfg2, t2)]

            # 1. Track 01 authentic report schema (no maker_volume_usd/taker_volume_usd)
            def _fake_t1(cmd, **_kw):
                rep = {
                    "terminal_drain_verified": True,
                    "track": "01_quant_profit",
                    "capital_usd": 400.0,
                    "equity_usd": 405.0,
                    "realized_pnl_usd": 5.0,
                    "unrealized_pnl_usd": 0.0,
                    "total_fees_usd": 1.5,
                    "traded_notional_usd": 100000.0,
                    "open_notional_usd": 0.0,
                    "max_drawdown_usd": 0.5,
                    "trades": 40,
                    "arms": [
                        {
                            "symbol": "ETH",
                            "realized_pnl_usd": 2.4,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.8,
                            "traded_notional_usd": 50000.0,
                            "open_notional_usd": 0.0,
                            "trades": 20,
                        },
                        {
                            "symbol": "SOL",
                            "realized_pnl_usd": 2.1,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.5,
                            "traded_notional_usd": 30000.0,
                            "open_notional_usd": 0.0,
                            "trades": 12,
                        },
                        {
                            "symbol": "AVAX",
                            "realized_pnl_usd": 0.5,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.2,
                            "traded_notional_usd": 20000.0,
                            "open_notional_usd": 0.0,
                            "trades": 8,
                        },
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            r_t1 = _run("t1.json", {"track": "1", "windows": wins, "min_m_cum_trials": 1109}, _fake_t1)
            v1 = r_t1["verdict"]
            self.assertEqual(v1["breaker"]["verdict"], "SURVIVED")
            self.assertEqual(v1["total_traded_notional_usd"], 200000.0)
            self.assertAlmostEqual(v1["total_fees_usd"], 3.0, places=4)
            self.assertIsNone(v1["total_funding_pnl_usd"])
            self.assertEqual(v1["total_executable_close_cost_usd"], 0.0)
            self.assertEqual(v1["trades"], 80)
            self.assertFalse(v1["full_five_attack_breaker_run"])
            self.assertEqual(v1["research_admission_verdict"], "NOT_EVALUATED_BY_GATEWAY")

            # 2. Track 02 authentic report schema (`pairs` keyed by `label`)
            def _fake_t2(cmd, **_kw):
                rep = {
                    "terminal_drain_verified": True,
                    "portfolio_unverified_settlement_slots": 0,
                    "portfolio_realized_funding_net_usd": 0.0,
                    "track": "02_hedge_arbitrage",
                    "realized_pnl_usd": 6.0,
                    "unrealized_pnl_usd": 0.0,
                    "total_fees_usd": 2.2,
                    "maker_volume_usd": 80000.0,
                    "taker_volume_usd": 80000.0,
                    "terminal_residual_notional_usd": 0.0,
                    "total_modeled_hedge_slip_usd": 0.7,
                    "max_drawdown_usd": 0.4,
                    "fills": 60,
                    "pairs": [
                        {
                            "label": "lighter>arcus ETH",
                            "realized_pnl_usd": 2.7,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 1.0,
                            "maker_volume_usd": 40000.0,
                            "taker_volume_usd": 40000.0,
                            "terminal_residual_notional_usd": 0.0,
                            "fills": 30,
                        },
                        {
                            "label": "lighter>arcus BTC",
                            "realized_pnl_usd": 2.3,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.8,
                            "maker_volume_usd": 25000.0,
                            "taker_volume_usd": 25000.0,
                            "terminal_residual_notional_usd": 0.0,
                            "fills": 20,
                        },
                        {
                            "label": "lighter>arcus SOL",
                            "realized_pnl_usd": 1.0,
                            "unrealized_pnl_usd": 0.0,
                            "total_fees_usd": 0.4,
                            "maker_volume_usd": 15000.0,
                            "taker_volume_usd": 15000.0,
                            "terminal_residual_notional_usd": 0.0,
                            "fills": 10,
                        },
                    ],
                }
                for pair in rep["pairs"]:
                    pair["funding_attribution"] = {"unverified_settlement_slots": 0, "realized_funding_net_usd": 0.0}
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            r_t2 = _run("t2.json", {"track": "2", "windows": wins, "min_m_cum_trials": 1109}, _fake_t2)
            v2 = r_t2["verdict"]
            self.assertEqual(v2["breaker"]["verdict"], "SURVIVED")
            self.assertEqual(v2["total_traded_notional_usd"], 320000.0)
            self.assertIn("lighter>arcus ETH", v2["by_symbol"])
            self.assertAlmostEqual(v2["total_modeled_hedge_slip_usd"], 1.4, places=4)

            # 3. Codex counterexample: Track 03 single-symbol real=0, unreal=2, residual=1000, vol=1000
            cx_iter = {"n": 0}

            def _fake_t3_counterexample(cmd, **_kw):
                cx_iter["n"] += 1
                first = cx_iter["n"] == 1
                rep = {
                    "track": "03_incentive_turnover",
                    "realized_pnl_usd": 0.0,
                    "unrealized_pnl_usd": 2.0 if first else 0.0,
                    "fees_usd": 0.0,
                    "maker_volume_usd": 1000.0 if first else 0.0,
                    "taker_volume_usd": 0.0,
                    "terminal_residual_notional_usd": 1000.0 if first else 0.0,
                    "max_drawdown_usd": 0.0,
                    "fills": 1 if first else 0,
                    "arms": [
                        {
                            "symbol": "META",
                            "realized_pnl_usd": 0.0,
                            "unrealized_pnl_usd": 2.0 if first else 0.0,
                            "fees_usd": 0.0,
                            "maker_volume_usd": 1000.0 if first else 0.0,
                            "taker_volume_usd": 0.0,
                            "terminal_residual_notional_usd": 1000.0 if first else 0.0,
                            "fills": 1 if first else 0,
                        }
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            r_cx = _run(
                "t3_cx.json",
                {"track": "3", "windows": wins, "min_m_cum_trials": 1109},
                _fake_t3_counterexample,
            )
            vcx = r_cx["verdict"]
            self.assertEqual(vcx["breaker"]["attacks"]["attack_1_loso"]["status"], "NOT_EVALUATED")
            self.assertIsNone(vcx["breaker"]["attacks"]["attack_1_loso"]["passed"])
            self.assertEqual(vcx["breaker"]["attacks"]["attack_4_cost_sweep"]["status"], "BREAKER_KILLED")
            sweep0 = vcx["breaker"]["attacks"]["attack_4_cost_sweep"]["metrics"]["sweep"][0]
            self.assertEqual(sweep0["net_cash_usd"], 0.0)
            self.assertEqual(sweep0["net_terminal_equity_usd"], 2.0)
            self.assertIsNone(vcx["total_executable_close_cost_usd"])
            self.assertEqual(vcx["breaker"]["verdict"], "BREAKER_KILLED")

            # 4. Track 03 single-symbol realized-profitable flat run -> INCOMPLETE_DIAGNOSTIC (NOT SURVIVED)
            def _fake_t3_single_flat(cmd, **_kw):
                rep = {
                    "terminal_drain_verified": True,
                    "capacity": {
                        "quota_feasible": True, "budget_max_weight_per_window": 40,
                        "peak_1m_budget_weight": 20, "budget_overflow_dispatches": 0,
                        "orders_before_declared_start": 0, "fills_before_declared_start": 0,
                        "qualified_maker_volume_usd": None, "unverified_maker_volume_usd": 100000.0,
                    },
                    "track": "03_incentive_turnover",
                    "realized_pnl_usd": 5.0,
                    "unrealized_pnl_usd": 0.0,
                    "fees_usd": 0.0,
                    "maker_volume_usd": 100000.0,
                    "taker_volume_usd": 0.0,
                    "terminal_residual_notional_usd": 0.0,
                    "max_drawdown_usd": 0.0,
                    "fills": 50,
                    "arms": [
                        {
                            "symbol": "META",
                            "realized_pnl_usd": 5.0,
                            "unrealized_pnl_usd": 0.0,
                            "fees_usd": 0.0,
                            "maker_volume_usd": 100000.0,
                            "taker_volume_usd": 0.0,
                            "terminal_residual_notional_usd": 0.0,
                            "fills": 50,
                        }
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            r_sf = _run(
                "t3_sf.json",
                {"track": "3", "windows": wins, "min_m_cum_trials": 1110},
                _fake_t3_single_flat,
            )
            vsf = r_sf["verdict"]
            self.assertEqual(vsf["breaker"]["attacks"]["attack_4_cost_sweep"]["status"], "SURVIVED")
            self.assertEqual(vsf["breaker"]["attacks"]["attack_1_loso"]["status"], "NOT_EVALUATED")
            self.assertEqual(vsf["breaker"]["not_evaluated_attacks"], ["attack_1_loso"])
            self.assertEqual(vsf["breaker"]["verdict"], "INCOMPLETE_DIAGNOSTIC")

            # 5. Track mismatch fails closed & consumes single-shot ledger entry
            def _fake_mismatch(cmd, **_kw):
                return subprocess.CompletedProcess(
                    cmd,
                    0,
                    stdout=json.dumps({"track": "03_incentive_turnover", "realized_pnl_usd": 1.0}),
                    stderr="",
                )

            r_mm = _run(
                "t2_mismatch.json",
                {"track": "2", "windows": wins, "min_m_cum_trials": 1111},
                _fake_mismatch,
            )
            self.assertEqual(r_mm["returncode"], 1)
            self.assertEqual(r_mm["verdict"]["failed_window_id"], "w1")
            self.assertTrue(r_mm["verdict"]["windows"][0]["track_mismatch"])
            self.assertEqual(len(ledger_t.read_text(encoding="utf-8").splitlines()), 5)

    def test_shadow_gateway_enforces_evaluator_sha256_liquidatable_equity_and_canonical_loso(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prereg_dir = root / "prereg"
            vault_dir = root / "vault_data"
            prereg_dir.mkdir(parents=True)
            vault_dir.mkdir(parents=True)
            release_json = root / "release.json"
            release_json.write_text(
                json.dumps({"id": "20261204-abcdef012345", "source_sha256": "e" * 64, "base_commit": "abcdef1"}),
                encoding="utf-8",
            )
            fake_eval = root / "track01_track02_shadow"
            fake_eval.write_bytes(b"#!/bin/sh\nexit 0\n")
            fake_eval.chmod(0o755)
            fake_eval_sha = hashlib.sha256(fake_eval.read_bytes()).hexdigest()

            cfg1 = prereg_dir / "cfg_w1.toml"
            cfg2 = prereg_dir / "cfg_w2.toml"
            for p in (cfg1, cfg2):
                p.write_text("capital_usd = 400.0\n", encoding="utf-8")
                p.chmod(0o644)
            t1 = vault_dir / "w1.jsonl"
            t2 = vault_dir / "w2.jsonl"
            t1.write_text('{"now_ms":1000}\n{"now_ms":2000}\n', encoding="utf-8")
            t2.write_text('{"now_ms":3000}\n{"now_ms":4000}\n', encoding="utf-8")
            t1.chmod(0o444)
            t2.chmod(0o444)

            def _h(p: Path) -> str:
                return hashlib.sha256(p.read_bytes()).hexdigest()

            wins = [
                {
                    "window_id": wid,
                    "config_path": cfg.name,
                    "config_sha256": _h(cfg),
                    "tape_path": str(tape),
                    "tape_sha256": _h(tape),
                }
                for wid, cfg, tape in (("w1", cfg1, t1), ("w2", cfg2, t2))
            ]
            ledger = root / "ledger.jsonl"
            runs_root = root / "runs"

            for label, extra in (("missing", {}), ("bad", {"evaluator_sha256": "0" * 64})):
                mp = prereg_dir / f"m_{label}.json"
                mp.write_text(json.dumps({"track": "3", "windows": wins, "min_m_cum_trials": 1112, **extra}) + "\n")
                mp.chmod(0o644)
                with (
                    mock.patch.dict(
                        "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                        {"track01_track02_shadow": (str(fake_eval),)},
                    ),
                    self.assertRaises(ValueError),
                ):
                    run_blind_eval_gateway(
                        prereg_manifest=Path(mp.name),
                        expected_manifest_sha256=_h(mp),
                        evaluator="track01_track02_shadow",
                        ledger_path=ledger,
                        runs_root=runs_root,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )
            self.assertFalse(ledger.exists())

            m_liq = prereg_dir / "m_liq.json"
            m_liq.write_text(
                json.dumps({
                    "track": "3",
                    "evaluator_sha256": fake_eval_sha,
                    "windows": wins,
                    "min_m_cum_trials": 1112,
                }) + "\n",
                encoding="utf-8",
            )
            m_liq.chmod(0o644)

            def _fake_liq_kill(cmd, **_kw):
                rep = {
                    "track": "03_incentive_turnover",
                    "realized_pnl_usd": 1.5,
                    "unrealized_pnl_usd": 0.0,
                    "fees_usd": 0.0,
                    "maker_volume_usd": 50000.0,
                    "taker_volume_usd": 0.0,
                    "terminal_residual_notional_usd": 1000.0,
                    "executable_close_cost_usd": 5.0,
                    "max_drawdown_usd": 0.2,
                    "fills": 30,
                    "arms": [
                        {
                            "symbol": s,
                            "realized_pnl_usd": 0.5,
                            "unrealized_pnl_usd": 0.0,
                            "fees_usd": 0.0,
                            "maker_volume_usd": 16000.0,
                            "taker_volume_usd": 0.0,
                            "terminal_residual_notional_usd": 333.0,
                            "fills": 10,
                        }
                        for s in ("META", "MU", "MSFT")
                    ],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_liq_kill),
            ):
                r_liq = run_blind_eval_gateway(
                    prereg_manifest=Path(m_liq.name),
                    expected_manifest_sha256=_h(m_liq),
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            v_liq = r_liq["verdict"]
            self.assertAlmostEqual(v_liq["total_eq_usd"], 3.0, places=4)
            self.assertAlmostEqual(v_liq["total_liquidatable_equity_usd"], -7.0, places=4)
            self.assertEqual(v_liq["breaker"]["attacks"]["attack_4_cost_sweep"]["status"], "BREAKER_KILLED")
            self.assertEqual(v_liq["breaker"]["verdict"], "BREAKER_KILLED")
            sweep0 = v_liq["breaker"]["attacks"]["attack_4_cost_sweep"]["metrics"]["sweep"][0]
            self.assertAlmostEqual(sweep0["net_liquidatable_equity_usd"], -7.0, places=4)
            self.assertFalse(sweep0["positive"])

            m_sid = prereg_dir / "m_sid.json"
            m_sid.write_text(
                json.dumps({
                    "track": "2",
                    "evaluator_sha256": fake_eval_sha,
                    "windows": wins,
                    "min_m_cum_trials": 1112,
                }) + "\n",
                encoding="utf-8",
            )
            m_sid.chmod(0o644)
            call_i = {"n": 0}

            def _fake_same_sid(cmd, **_kw):
                call_i["n"] += 1
                lbl = f"route_{call_i['n']}"
                rep = {
                    "track": "02_hedge_arbitrage",
                    "realized_pnl_usd": 3.0,
                    "unrealized_pnl_usd": 0.0,
                    "total_fees_usd": 0.5,
                    "maker_volume_usd": 40000.0,
                    "taker_volume_usd": 40000.0,
                    "terminal_residual_notional_usd": 0.0,
                    "max_drawdown_usd": 0.1,
                    "fills": 20,
                    "pairs": [{
                        "label": lbl,
                        "symbol_id": 42,
                        "realized_pnl_usd": 3.0,
                        "unrealized_pnl_usd": 0.0,
                        "total_fees_usd": 0.5,
                        "maker_volume_usd": 40000.0,
                        "taker_volume_usd": 40000.0,
                        "terminal_residual_notional_usd": 0.0,
                        "fills": 20,
                    }],
                }
                return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(rep), stderr="")

            with (
                mock.patch.dict(
                    "aleph_sealed_eval_gateway.ALLOWED_EVALUATORS",
                    {"track01_track02_shadow": (str(fake_eval),)},
                ),
                mock.patch("aleph_sealed_eval_gateway.subprocess.run", side_effect=_fake_same_sid),
            ):
                r_sid = run_blind_eval_gateway(
                    prereg_manifest=Path(m_sid.name),
                    expected_manifest_sha256=_h(m_sid),
                    evaluator="track01_track02_shadow",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            v_sid = r_sid["verdict"]
            self.assertEqual(list(v_sid["by_symbol"].keys()), ["sid:42"])
            self.assertEqual(v_sid["breaker"]["attacks"]["attack_1_loso"]["metrics"]["symbol_count"], 1)
            self.assertEqual(v_sid["breaker"]["attacks"]["attack_1_loso"]["status"], "NOT_EVALUATED")

    def test_cross_venue_manifest_enforces_root_containment_and_sha256(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prereg_dir = root / "prereg"
            vault_dir = root / "vault"
            outside_dir = root / "outside"
            runs_root = root / "runs"
            for d in (prereg_dir, vault_dir, outside_dir):
                d.mkdir()
            ledger = root / "ledger.jsonl"
            release_json = root / "release.json"
            fake_eval = root / "fake_cross_venue"
            fake_eval.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_eval.chmod(0o755)
            fake_eval_sha = hashlib.sha256(fake_eval.read_bytes()).hexdigest()
            release_json.write_text(
                json.dumps({
                    "id": "rel-cv-1",
                    "source_sha256": "a" * 64,
                    "base_commit": "1234567",
                }),
                encoding="utf-8",
            )
            tape = vault_dir / "w41.jsonl"
            tape.write_text('{"now_ms":1000}\n', encoding="utf-8")
            tape_sha = hashlib.sha256(tape.read_bytes()).hexdigest()
            outside_file = outside_dir / "secret.jsonl"
            outside_file.write_text("leaked\n", encoding="utf-8")
            outside_sha = hashlib.sha256(outside_file.read_bytes()).hexdigest()
            cfg = prereg_dir / "cfg.toml"
            cfg.write_text("capital_usd = 500.0\n", encoding="utf-8")
            cfg.chmod(0o644)
            cfg_sha = hashlib.sha256(cfg.read_bytes()).hexdigest()

            def _h(p: Path) -> str:
                return hashlib.sha256(p.read_bytes()).hexdigest()

            # 1. Escaping tape_path must be rejected before spawning evaluator.
            m_escape = prereg_dir / "cv_escape.json"
            m_escape.write_text(json.dumps({
                "evaluator_sha256": fake_eval_sha,
                "min_m_cum_trials": 100,
                "legs": [{"tape_path": str(outside_file), "tape_sha256": outside_sha}],
            }), encoding="utf-8")
            m_escape.chmod(0o644)
            with mock.patch.dict("aleph_sealed_eval_gateway.ALLOWED_EVALUATORS", {"cross_venue": (str(fake_eval),)}):
                with self.assertRaisesRegex(ValueError, "escapes allowed roots"):
                    run_blind_eval_gateway(
                        prereg_manifest=Path(m_escape.name),
                        expected_manifest_sha256=_h(m_escape),
                        evaluator="cross_venue",
                        ledger_path=ledger,
                        runs_root=runs_root,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )

            # 2. Mismatched tape_sha256 must be rejected.
            m_bad_sha = prereg_dir / "cv_bad_sha.json"
            m_bad_sha.write_text(json.dumps({
                "evaluator_sha256": fake_eval_sha,
                "min_m_cum_trials": 100,
                "legs": [{"tape_path": str(tape), "tape_sha256": "0" * 64}],
            }), encoding="utf-8")
            m_bad_sha.chmod(0o644)
            with mock.patch.dict("aleph_sealed_eval_gateway.ALLOWED_EVALUATORS", {"cross_venue": (str(fake_eval),)}):
                with self.assertRaisesRegex(ValueError, "tape_sha256 mismatch"):
                    run_blind_eval_gateway(
                        prereg_manifest=Path(m_bad_sha.name),
                        expected_manifest_sha256=_h(m_bad_sha),
                        evaluator="cross_venue",
                        ledger_path=ledger,
                        runs_root=runs_root,
                        release_json_path=release_json,
                        prereg_dir=prereg_dir,
                        allowed_data_roots=[vault_dir],
                    )

            # 3. Valid contained tape_path + config_path + exact SHA-256 succeeds.
            m_ok = prereg_dir / "cv_ok.json"
            m_ok.write_text(json.dumps({
                "evaluator_sha256": fake_eval_sha,
                "min_m_cum_trials": 100,
                "config_path": cfg.name,
                "config_sha256": cfg_sha,
                "legs": [{"tape_path": str(tape), "tape_sha256": tape_sha}],
            }), encoding="utf-8")
            m_ok.chmod(0o644)
            with (
                mock.patch.dict("aleph_sealed_eval_gateway.ALLOWED_EVALUATORS", {"cross_venue": (str(fake_eval),)}),
                mock.patch(
                    "aleph_sealed_eval_gateway.subprocess.run",
                    return_value=subprocess.CompletedProcess([str(fake_eval)], 0, stdout='{"ok": true}', stderr=""),
                ),
            ):
                res = run_blind_eval_gateway(
                    prereg_manifest=Path(m_ok.name),
                    expected_manifest_sha256=_h(m_ok),
                    evaluator="cross_venue",
                    ledger_path=ledger,
                    runs_root=runs_root,
                    release_json_path=release_json,
                    prereg_dir=prereg_dir,
                    allowed_data_roots=[vault_dir],
                )
            self.assertEqual(res["returncode"], 0)


if __name__ == "__main__":
    unittest.main()
