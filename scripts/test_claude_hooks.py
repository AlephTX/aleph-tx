#!/usr/bin/env python3
"""Unit tests for Claude PreToolUse security hooks and sealed blind-eval gateway."""

from __future__ import annotations

import hashlib
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from aleph_sealed_eval_gateway import run_blind_eval_gateway  # noqa: E402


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
    def test_enforces_hash_single_shot_and_strips_raw_frames(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "prereg.json"
            manifest.write_text('{"arm":"v5b","seed":42}\n', encoding="utf-8")
            sha = hashlib.sha256(manifest.read_bytes()).hexdigest()
            ledger = root / "ledger.jsonl"

            fake_eval = [
                sys.executable,
                "-c",
                (
                    "import json, os; "
                    'print(json.dumps({"verdict":"PASS",'
                    '"allow":os.environ["ALEPH_ALLOW_SEALED_EVAL"],'
                    '"frames":[{"px":100}]}))'
                ),
            ]
            with self.assertRaises(RuntimeError):
                run_blind_eval_gateway(
                    prereg_manifest=manifest,
                    expected_manifest_sha256="0" * 64,
                    ledger_path=ledger,
                    eval_command=fake_eval,
                    skip_git_clean_check=True,
                )

            receipt = run_blind_eval_gateway(
                prereg_manifest=manifest,
                expected_manifest_sha256=sha,
                ledger_path=ledger,
                eval_command=fake_eval,
                skip_git_clean_check=True,
            )
            self.assertEqual(receipt["returncode"], 0)
            self.assertEqual(receipt["verdict"]["verdict"], "PASS")
            self.assertNotIn("frames", receipt["verdict"])

            # Second attempt with same frozen manifest must fail closed.
            with self.assertRaises(RuntimeError):
                run_blind_eval_gateway(
                    prereg_manifest=manifest,
                    expected_manifest_sha256=sha,
                    ledger_path=ledger,
                    eval_command=fake_eval,
                    skip_git_clean_check=True,
                )


if __name__ == "__main__":
    unittest.main()
