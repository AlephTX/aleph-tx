#!/usr/bin/env python3
"""Unit tests for repository hygiene, Claude settings policy, signer SHA-256, and LOC ratchet."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from check_repo_hygiene import (  # noqa: E402
    EXPECTED_INVENTORY_MM_SHA256,
    EXPECTED_SIGNER_SHA256,
    run_hygiene_checks,
)


def _seed_base_repo(
    root: Path,
    *,
    max_new_file_lines: int = 1500,
    extra_ceilings: dict[str, int] | None = None,
    extra_path_counts: dict[str, int] | None = None,
) -> None:
    (root / "src" / "native").mkdir(parents=True)
    shutil.copy2(
        REPO_ROOT / "src" / "native" / "lighter-signer-linux-amd64.so",
        root / "src" / "native" / "lighter-signer-linux-amd64.so",
    )
    (root / "src" / "strategy").mkdir(parents=True)
    mm_src = REPO_ROOT / "src" / "strategy" / "inventory_neutral_mm.rs"
    shutil.copy2(mm_src, root / "src" / "strategy" / "inventory_neutral_mm.rs")
    mm_lines = len(mm_src.read_bytes().splitlines())

    ceilings: dict[str, int] = {}
    if max_new_file_lines < mm_lines:
        ceilings["src/strategy/inventory_neutral_mm.rs"] = mm_lines
    if extra_ceilings:
        ceilings.update(extra_ceilings)

    (root / ".claude").mkdir(parents=True)
    (root / ".claude" / "settings.json").write_text(
        json.dumps({"permissions": {"allow": ["Bash(make test)"], "deny": ["Read(.env*)"]}}),
        encoding="utf-8",
    )
    (root / "scripts").mkdir(parents=True)
    manifest: dict[str, object] = {
        "max_new_file_lines": max_new_file_lines,
        "grandfathered_ceilings": ceilings,
    }
    if extra_path_counts is not None:
        manifest["grandfathered_prod_path_counts"] = extra_path_counts
    (root / "scripts" / "file_size_ratchet.json").write_text(
        json.dumps(manifest),
        encoding="utf-8",
    )


class RepoHygieneTests(unittest.TestCase):
    def test_real_repository_passes_hygiene_checks(self) -> None:
        violations = run_hygiene_checks(REPO_ROOT)
        self.assertEqual(violations, [])

    def test_ratchet_blocks_file_growth_and_oversized_new_file_in_src_and_crates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root, max_new_file_lines=5, extra_ceilings={"src/big.rs": 10})
            (root / "src" / "big.rs").write_text("fn a() {}\n" * 11, encoding="utf-8")
            (root / "src" / "new_huge.rs").write_text("fn b() {}\n" * 6, encoding="utf-8")
            (root / "crates" / "aleph-foo" / "src").mkdir(parents=True)
            (root / "crates" / "aleph-foo" / "src" / "lib.rs").write_text("fn c() {}\n" * 6, encoding="utf-8")

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), 3)
            joined = "\n".join(violations)
            self.assertIn("src/big.rs", joined)
            self.assertIn("src/new_huge.rs", joined)
            self.assertIn("crates/aleph-foo/src/lib.rs", joined)

    def test_git_ratchet_covers_examples_and_exempts_dedicated_tests(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root, max_new_file_lines=5)
            subprocess.run(["git", "init", "--quiet", str(root)], check=True)
            (root / ".gitignore").write_text("target/\n.agent-state/\n", encoding="utf-8")
            for rel in (
                "tests/future.rs",
                "src/sample_tests.rs",
                "examples/future.rs",
                "target/generated.rs",
                ".agent-state/local.rs",
            ):
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("fn a() {}\n" * 6, encoding="utf-8")

            violations = run_hygiene_checks(root)

            self.assertEqual(len(violations), 1)
            self.assertIn("examples/future.rs: 6 prod LOC exceeds", violations[0])

    def test_git_index_rejects_local_handoff_and_agent_state_without_reading_contents(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root)
            subprocess.run(["git", "init", "--quiet", str(root)], check=True)
            (root / ".gitignore").write_text("AGENT_HANDOFF.md\n.agent-state/\n", encoding="utf-8")
            forbidden_paths = ("AGENT_HANDOFF.md", ".agent-state/local.rs", "docs/.agent-state/archive.md")
            for rel in forbidden_paths:
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("synthetic local-only content\n", encoding="utf-8")

            self.assertEqual(run_hygiene_checks(root), [])

            subprocess.run(["git", "-C", str(root), "add", "-f", "--", *forbidden_paths], check=True)
            # The index still holds the entries when the files disappear from the worktree.
            for rel in forbidden_paths:
                (root / rel).unlink()

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), len(forbidden_paths))
            for rel in forbidden_paths:
                self.assertIn(f"local-only path in Git index: {rel!r}", violations)
            self.assertNotIn("synthetic local-only content", "\n".join(violations))

    def test_ratchet_enforces_deleted_entries_and_allows_shrinking_grandfathered_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(
                root,
                max_new_file_lines=10,
                extra_ceilings={
                    "src/deleted.rs": 20,
                    "src/shrunk.rs": 100,
                    "src/stable.rs": 100,
                },
            )
            # Shrinking a grandfathered file via dead-code cleanup must NOT fail CI.
            (root / "src" / "shrunk.rs").write_text("fn x() {}\n" * 40, encoding="utf-8")
            (root / "src" / "stable.rs").write_text("fn y() {}\n" * 90, encoding="utf-8")

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), 1)
            self.assertIn("src/deleted.rs: grandfathered ratchet entry missing", violations[0])

    def test_prod_loc_excludes_cfg_test_items_and_counts_subsequent_prod_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root, max_new_file_lines=5)
            # 3 prod lines + large trailing #[cfg(test)] mod -> passes
            (root / "src" / "with_tests.rs").write_text(
                "fn p1() {}\nfn p2() {}\nfn p3() {}\n"
                "#[cfg(test)]\nmod tests {\n" + ("    fn t() {}\n" * 20) + "}\n",
                encoding="utf-8",
            )
            # Mid-file #[cfg(test)] helper skips only that helper (even with [u8; 32] in signature);
            # 6 prod lines after it -> fails.
            (root / "src" / "mid_helper.rs").write_text(
                "#[cfg(test)]\nfn test_only(_k: [u8; 32]) {\n    let _x = 1;\n}\n" + ("fn prod() {}\n" * 6),
                encoding="utf-8",
            )

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), 1)
            self.assertIn("src/mid_helper.rs: 6 prod LOC exceeds", violations[0])

    def test_prod_path_ratchet_blocks_new_prod_path_and_allows_stacked_cfg_test_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(
                root,
                max_new_file_lines=100,
                extra_path_counts={"src/legacy_mod.rs": 1},
            )
            (root / "src" / "legacy_mod.rs").write_text(
                '#[path = "legacy_sub.rs"]\nmod legacy_sub;\n'
                '#[cfg(test)]\n#[path = "legacy_tests.rs"]\nmod tests;\n',
                encoding="utf-8",
            )
            (root / "src" / "new_bad.rs").write_text(
                '#[path = "sibling.rs"]\nmod sibling;\n',
                encoding="utf-8",
            )
            (root / "src" / "stacked_ok.rs").write_text(
                '#[cfg(test)]\n#[path = "stacked_ok_tests.rs"]\nmod tests;\n',
                encoding="utf-8",
            )

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), 1)
            self.assertIn("src/new_bad.rs: 1 production #[path] directive(s) exceed limit (0)", violations[0])

    def test_blocks_forbidden_claude_allow_rules_signer_and_mm_mismatch(self) -> None:
        self.assertEqual(len(EXPECTED_SIGNER_SHA256), 64)
        self.assertEqual(len(EXPECTED_INVENTORY_MM_SHA256), 64)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root)
            (root / "src" / "native" / "lighter-signer-linux-amd64.so").write_bytes(b"corrupted")
            (root / "src" / "strategy" / "inventory_neutral_mm.rs").write_text("// tampered\n", encoding="utf-8")
            (root / ".claude" / "settings.json").write_text(
                json.dumps({"permissions": {"allow": ["Bash(make:*)"], "deny": []}}),
                encoding="utf-8",
            )
            violations = run_hygiene_checks(root)
            joined = "\n".join(violations)
            self.assertIn("signer SHA-256 mismatch", joined)
            self.assertIn("inventory_neutral_mm.rs SHA-256 mismatch", joined)
            self.assertIn("permissions.deny must be non-empty", joined)
            self.assertIn("Bash(make:*)", joined)

    def test_hygiene_blocks_raw_error_for_status_in_lighter_and_runner_prod_code(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root)
            (root / "src" / "exchanges" / "lighter").mkdir(parents=True)
            (root / "src" / "runtime" / "runners" / "demo" / "tests").mkdir(parents=True)

            # Prod violations in both prefixes
            (root / "src" / "exchanges" / "lighter" / "bad.rs").write_text(
                "async fn f(r: reqwest::Response) { let _ = r.error_for_status(); }\n",
                encoding="utf-8",
            )
            (root / "src" / "runtime" / "runners" / "demo" / "bad_runner.rs").write_text(
                "// .error_for_status() in comment is fine\n"
                "async fn g(r: reqwest::Response) {\n"
                "    let _ = r.error_for_status();\n"
                "}\n",
                encoding="utf-8",
            )
            # Allowed: #[cfg(test)], *_tests.rs, tests/*.rs
            (root / "src" / "exchanges" / "lighter" / "ok_mod.rs").write_text(
                "fn prod() {}\n"
                "#[cfg(test)]\n"
                "mod tests { fn t(r: reqwest::Response) { let _ = r.error_for_status(); } }\n",
                encoding="utf-8",
            )
            (root / "src" / "exchanges" / "lighter" / "ok_tests.rs").write_text(
                "fn t(r: reqwest::Response) { let _ = r.error_for_status(); }\n",
                encoding="utf-8",
            )
            (root / "src" / "runtime" / "runners" / "demo" / "tests" / "fake.rs").write_text(
                "fn t(r: reqwest::Response) { let _ = r.error_for_status(); }\n",
                encoding="utf-8",
            )

            violations = run_hygiene_checks(root)
            self.assertEqual(len(violations), 2)
            joined = "\n".join(violations)
            self.assertIn("src/exchanges/lighter/bad.rs:1", joined)
            self.assertIn("src/runtime/runners/demo/bad_runner.rs:3", joined)
            self.assertNotIn("ok_mod.rs", joined)
            self.assertNotIn("ok_tests.rs", joined)
            self.assertNotIn("fake.rs", joined)

    def test_hygiene_mid_file_cfg_test_never_blinds_downstream_error_for_status(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root)
            (root / "src" / "exchanges" / "lighter").mkdir(parents=True)
            (root / "src" / "runtime").mkdir(parents=True)
            (root / "crates" / "aleph-transport" / "src").mkdir(parents=True)

            # Mid-file #[cfg(test)] helper + stacked #[cfg(test)]/#[cfg(feature = ...)] +
            # struct field #[cfg(test)] (no trailing comma) must NOT hide prod calls below them.
            (root / "src" / "exchanges" / "lighter" / "mid_test.rs").write_text(
                "pub struct Client {\n"
                "    #[cfg(test)]\n"
                "    pub mock: Option<Vec<u8>>\n"
                "}\n"
                "#[cfg(test)]\n"
                "fn test_only_helper(r: reqwest::Response) {\n"
                "    let _ = r.error_for_status();\n"
                "}\n"
                "#[cfg(test)]\n"
                '#[cfg(feature = "venue-lighter")]\n'
                "fn test_feature_helper(r: reqwest::Response) {\n"
                "    let _ = r.error_for_status();\n"
                "}\n"
                "pub async fn prod_after_test_helpers(r: reqwest::Response) {\n"
                '    let _comment_like = "r.error_for_status()";\n'
                "    /* r.error_for_status() */\n"
                "    let _ = r.error_for_status();\n"
                "}\n",
                encoding="utf-8",
            )
            # Newly covered paths: venue_port_live_lighter.rs and crates/aleph-transport/src/http_rest.rs
            (root / "src" / "runtime" / "venue_port_live_lighter.rs").write_text(
                "#[cfg(test)]\n"
                "mod early_tests { fn t(r: reqwest::Response) { let _ = r.error_for_status(); } }\n"
                "async fn fetch(r: reqwest::Response) { let _ = r.error_for_status(); }\n",
                encoding="utf-8",
            )
            (root / "crates" / "aleph-transport" / "src" / "http_rest.rs").write_text(
                "pub async fn send(r: reqwest::Response) {\n"
                "    let _ = r\n"
                "        .error_for_status();\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests { fn t(r: reqwest::Response) { let _ = r.error_for_status(); } }\n",
                encoding="utf-8",
            )

            violations = run_hygiene_checks(root)
            joined = "\n".join(violations)
            self.assertEqual(len(violations), 3, msg=joined)
            self.assertIn("src/exchanges/lighter/mid_test.rs:17", joined)
            self.assertIn("src/runtime/venue_port_live_lighter.rs:3", joined)
            self.assertIn("crates/aleph-transport/src/http_rest.rs:3", joined)

    def test_debug_secret_field_scanner_blocks_leaks_and_allows_manual_debug_and_benign_fields(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root)
            (root / "src" / "auth").mkdir(parents=True)

            # 1. Braced struct with sensitive field -> MUST FAIL
            (root / "src" / "auth" / "leak_struct.rs").write_text(
                "#[derive(Debug)]\n"
                "pub struct Leak {\n"
                "    pub api_secret: String,\n"
                "    pub seed: u64,\n"
                "    pub key_index: u32,\n"
                "    pub api_key_index: i64,\n"
                "    pub token_bucket: f64,\n"
                "    pub quote_token: String,\n"
                "}\n",
                encoding="utf-8",
            )

            # 2. Enum struct variant and tuple variant with sensitive names -> MUST FAIL
            (root / "src" / "auth" / "leak_enum.rs").write_text(
                "#[derive(Clone, Debug)]\n"
                "pub enum Bad {\n"
                "    Public { seed: u64 },\n"
                "    Auth { private_key: String, account: u64 },\n"
                "    AccessToken(String),\n"
                "}\n",
                encoding="utf-8",
            )

            # 3. Tuple struct with sensitive name -> MUST FAIL
            (root / "src" / "auth" / "leak_tuple.rs").write_text(
                "#[derive(Clone, std::fmt::Debug)]\n"
                "pub struct SigningKey(pub [u8; 32]);\n",
                encoding="utf-8",
            )

            # 4. Manual impl fmt::Debug without #[derive(Debug)] -> MUST PASS
            (root / "src" / "auth" / "manual_ok.rs").write_text(
                "use std::fmt;\n"
                "#[derive(Clone)]\n"
                "pub struct SafeCreds {\n"
                "    api_secret: String,\n"
                "    private_key: String,\n"
                "    passphrase: String,\n"
                "}\n"
                "impl fmt::Debug for SafeCreds {\n"
                "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n"
                "        f.write_str(\"SafeCreds(<redacted>)\")\n"
                "    }\n"
                "}\n",
                encoding="utf-8",
            )

            # 5. Benign fields + #[cfg(test)] block + *_tests.rs -> MUST PASS
            (root / "src" / "auth" / "benign_ok.rs").write_text(
                "#[derive(Debug, Clone)]\n"
                "pub struct PublicCfg {\n"
                "    pub seed: u64,\n"
                "    pub key_index: u32,\n"
                "    pub api_key_index: Option<i64>,\n"
                "    pub token_bucket: f64,\n"
                "    pub quote_token: String,\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    #[derive(Debug)]\n"
                "    struct TestOnly { api_secret: String }\n"
                "}\n",
                encoding="utf-8",
            )
            (root / "src" / "auth" / "leak_tests.rs").write_text(
                "#[derive(Debug)]\n"
                "struct IgnoredTestLeak { password: String }\n",
                encoding="utf-8",
            )

            # 6. Orbit P1-2 edge cases: where Fn(...), cfg_attr(..., derive(Debug)),
            #    tuple wrapper around secret type, enum tuple variant wrapping secret type, macro_rules!
            (root / "src" / "auth" / "edge_leaks.rs").write_text(
                "#[derive(Debug)]\n"
                "pub struct WithWhere<T> where T: Fn(u8) -> u8 {\n"
                "    pub signing_key: T,\n"
                "}\n"
                "#[cfg_attr(not(test), derive(Clone, Debug))]\n"
                "pub struct CfgAttrLeak {\n"
                "    pub private_key: String,\n"
                "}\n"
                "#[cfg_attr(test, derive(Debug))]\n"
                "pub struct TestOnlyCfgAttr {\n"
                "    pub private_key: String,\n"
                "}\n"
                "#[derive(Debug)]\n"
                "pub struct AuthCreds(pub SigningKey);\n"
                "#[derive(Debug)]\n"
                "pub enum AuthPayload {\n"
                "    Key(PrivateKey),\n"
                "}\n"
                "macro_rules! gen_secret {\n"
                "    ($vis:vis struct $name:ident) => {\n"
                "        #[derive(Debug)]\n"
                "        $vis struct $name {\n"
                "            pub api_secret: String,\n"
                "        }\n"
                "    };\n"
                "}\n",
                encoding="utf-8",
            )

            violations = run_hygiene_checks(root)
            joined = "\n".join(violations)
            self.assertEqual(len(violations), 9, msg=joined)
            self.assertIn("src/auth/leak_struct.rs:3: `Leak.api_secret`", joined)
            self.assertIn("src/auth/leak_enum.rs:4: `Bad::Auth.private_key`", joined)
            self.assertIn("src/auth/leak_enum.rs:5: enum tuple variant `Bad::AccessToken`", joined)
            self.assertIn("src/auth/leak_tuple.rs:2: tuple struct `SigningKey`", joined)
            self.assertIn("src/auth/edge_leaks.rs:3: `WithWhere.signing_key`", joined)
            self.assertIn("src/auth/edge_leaks.rs:7: `CfgAttrLeak.private_key`", joined)
            self.assertIn("src/auth/edge_leaks.rs:14: `AuthCreds.0`", joined)
            self.assertIn("src/auth/edge_leaks.rs:17: `AuthPayload::Key.0`", joined)
            self.assertIn("src/auth/edge_leaks.rs:23: `$name.api_secret`", joined)
            self.assertNotIn("TestOnlyCfgAttr", joined)
            self.assertNotIn("manual_ok.rs", joined)
            self.assertNotIn("benign_ok.rs", joined)
            self.assertNotIn("leak_tests.rs", joined)
            self.assertNotIn("api_key_index", joined)
            self.assertNotIn("quote_token", joined)
            self.assertNotIn("token_bucket", joined)

    def test_cfg_test_field_or_variant_never_swallows_next_prod_block_or_secret_struct(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _seed_base_repo(root, max_new_file_lines=12)
            (root / "src" / "auth").mkdir(parents=True)

            # A non-Debug struct with #[cfg(test)] generic field and trailing field (no comma),
            # followed immediately by a #[derive(Debug)] secret struct and prod impl block.
            (root / "src" / "auth" / "field_cfg_test.rs").write_text(
                "pub struct Client {\n"
                "    pub url: String,\n"
                "    #[cfg(test)]\n"
                "    pub mock_map: std::collections::HashMap<String, Vec<u8>>,\n"
                "    #[cfg(test)]\n"
                "    pub trailing_no_comma: Option<u64>\n"
                "}\n"
                "#[derive(Debug)]\n"
                "pub struct HiddenSecretAfterField {\n"
                "    pub api_secret: String,\n"
                "}\n"
                "impl Client {\n"
                "    pub fn p1(&self) {}\n"
                "    pub fn p2(&self) {}\n"
                "    pub fn p3(&self) {}\n"
                "    pub fn p4(&self) {}\n"
                "    pub fn p5(&self) {}\n"
                "}\n",
                encoding="utf-8",
            )

            # Enum with #[cfg(test)] tuple & struct variants followed by a secret Debug struct.
            (root / "src" / "auth" / "variant_cfg_test.rs").write_text(
                "pub enum Event {\n"
                "    Live,\n"
                "    #[cfg(test)]\n"
                "    Synthetic(u8, u16),\n"
                "    #[cfg(test)]\n"
                "    SyntheticStruct { a: u8, b: u16 }\n"
                "}\n"
                "#[derive(Debug)]\n"
                "pub struct HiddenSecretAfterEnum {\n"
                "    pub private_key: String,\n"
                "}\n",
                encoding="utf-8",
            )

            # Item with `where` clause commas under #[cfg(test)] MUST still be skipped in full.
            (root / "src" / "auth" / "where_cfg_test.rs").write_text(
                "pub fn ok() {}\n"
                "#[cfg(test)]\n"
                "fn helper<A, B>(_a: A, _b: B)\n"
                "where\n"
                "    A: Clone,\n"
                "    B: std::fmt::Debug,\n"
                "{\n"
                "    #[derive(Debug)]\n"
                "    struct LocalTestSecret { api_secret: String }\n"
                "    let _ = LocalTestSecret { api_secret: String::new() };\n"
                "}\n",
                encoding="utf-8",
            )

            # Trailing #[cfg(test)] fn param (no comma before `)`) must NOT swallow the fn body,
            # and bitshift `1 << 7,` in an enum discriminant must NOT swallow subsequent variants.
            (root / "src" / "auth" / "param_and_shift.rs").write_text(
                "pub fn connect(\n"
                "    url: &str,\n"
                "    #[cfg(test)]\n"
                "    mock_flag: bool\n"
                ") {\n"
                "    #[derive(Debug)]\n"
                "    struct InnerSecret { api_secret: String }\n"
                "    let _ = (url, InnerSecret { api_secret: String::new() });\n"
                "}\n"
                "#[repr(u8)]\n"
                "pub enum Flags {\n"
                "    Live = 1 << 0,\n"
                "    #[cfg(test)]\n"
                "    TestOnly = 1 << 7,\n"
                "    ProdA = 1 << 1,\n"
                "    ProdB = 1 << 2,\n"
                "    ProdC = 1 << 3,\n"
                "}\n",
                encoding="utf-8",
            )

            violations = run_hygiene_checks(root)
            joined = "\n".join(violations)
            self.assertIn("src/auth/field_cfg_test.rs: 14 prod LOC exceeds", joined)
            self.assertIn("src/auth/field_cfg_test.rs:10: `HiddenSecretAfterField.api_secret`", joined)
            self.assertIn("src/auth/variant_cfg_test.rs:10: `HiddenSecretAfterEnum.private_key`", joined)
            self.assertIn("src/auth/param_and_shift.rs: 14 prod LOC exceeds", joined)
            self.assertIn("src/auth/param_and_shift.rs:7: `InnerSecret.api_secret`", joined)
            self.assertNotIn("where_cfg_test.rs", joined)


if __name__ == "__main__":
    unittest.main()
