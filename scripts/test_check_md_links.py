#!/usr/bin/env python3
"""Unit tests for `scripts/check_md_links.py`."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from check_md_links import check_md_links, github_heading_slug, main  # noqa: E402


class TestCheckMdLinks(unittest.TestCase):
    def test_github_heading_slug_rules(self) -> None:
        self.assertEqual(github_heading_slug("Sensitive data and Git"), "sensitive-data-and-git")
        self.assertEqual(
            github_heading_slug("November 30 — Official venue-rule review"),
            "november-30--official-venue-rule-review",
        )
        self.assertEqual(
            github_heading_slug("`Step 1 & Step 2` (`2026-11-15`)"),
            "step-1--step-2-2026-11-15",
        )
        self.assertEqual(
            github_heading_slug("9. v9 新增业界实践与官方规则对照（2026-11-30）"),
            "9-v9-新增业界实践与官方规则对照2026-11-30",
        )

    def test_valid_links_anchors_html_and_external_uris(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src").mkdir()
            (root / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
            (root / "other.md").write_text(
                "# Overview\n\n## Details\n\n## Details\n\n<a id=\"custom-anchor\"></a>\n"
                "<a name='legacy-name'></a>\n",
                encoding="utf-8",
            )
            (root / "README.md").write_text(
                "# Top Heading\n\n"
                "- [Local self](#top-heading)\n"
                "- [Other heading](other.md#overview)\n"
                "- [Duplicate heading](other.md#details-1)\n"
                "- [Explicit id](other.md#custom-anchor)\n"
                "- <a href=\"other.md#legacy-name\">Legacy</a>\n"
                "- [Rust line](src/main.rs#L1-L2)\n"
                "- [Web](https://example.com/a#b)\n"
                "- [Mail](mailto:test@example.com)\n"
                "- Inline `[fake](missing.md)` and code block:\n"
                "```markdown\n[ignored](nonexistent.md#nope)\n```\n",
                encoding="utf-8",
            )
            errors, files_checked, links_checked = check_md_links(
                repo_root=root,
                files=[root / "README.md", root / "other.md"],
            )
            self.assertEqual(errors, [])
            self.assertEqual(files_checked, 2)
            self.assertEqual(links_checked, 6)

    def test_missing_file_and_broken_anchor_detected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "doc.md").write_text("# Real Heading\n", encoding="utf-8")
            (root / "index.md").write_text(
                "[Missing](nope.md)\n"
                "[Bad anchor](doc.md#missing-slug)\n"
                "<a href=\"doc.md#also-missing\">bad</a>\n",
                encoding="utf-8",
            )
            errors, _, _ = check_md_links(
                repo_root=root,
                files=[root / "index.md", root / "doc.md"],
            )
            self.assertEqual(len(errors), 3)
            self.assertIn("missing link target 'nope.md'", errors[0])
            self.assertIn("broken markdown anchor 'doc.md#missing-slug'", errors[1])
            self.assertIn("broken markdown anchor 'doc.md#also-missing'", errors[2])
            self.assertEqual(main(["--root", str(root)]), 1)

    def test_local_agent_state_reference_is_skipped(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / ".gitignore").write_text(".agent-state/\n", encoding="utf-8")
            (root / "README.md").write_text(
                "[Local state](.agent-state/report.md)\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "-C", str(root), "add", ".gitignore", "README.md"], check=True)
            errors, files_checked, links_checked = check_md_links(repo_root=root)
            self.assertEqual(errors, [])
            self.assertEqual(files_checked, 1)
            self.assertEqual(links_checked, 1)
            self.assertEqual(main(["--root", str(root)]), 0)

    def test_ignored_document_cannot_satisfy_a_tracked_link(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / ".gitignore").write_text("design.md\n", encoding="utf-8")
            (root / "README.md").write_text("[Design](design.md)\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(root), "add", ".gitignore", "README.md"], check=True)

            expected = ["README.md:1: missing link target 'design.md'"]
            self.assertEqual(check_md_links(repo_root=root)[0], expected)
            (root / "design.md").write_text("# Local design\n", encoding="utf-8")
            self.assertEqual(check_md_links(repo_root=root)[0], expected)
            subprocess.run(["git", "-C", str(root), "add", "-f", "design.md"], check=True)
            self.assertEqual(check_md_links(repo_root=root)[0], [])

    def test_archive_docs_skipped_by_default_but_zone1_links_into_archive_are_strict(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "docs" / "archive").mkdir(parents=True)
            (root / "docs" / "archive" / "old.md").write_text(
                "# Historical Snapshot\n\n[Deleted script](../../scripts/gone.py)\n",
                encoding="utf-8",
            )
            (root / "README.md").write_text(
                "[Good archive link](docs/archive/old.md#historical-snapshot)\n",
                encoding="utf-8",
            )
            subprocess.run(["git", "-C", str(root), "add", "README.md", "docs/archive/old.md"], check=True)

            # Default Zone 1 scan skips broken links originating inside docs/archive/.
            errors, files_checked, _ = check_md_links(repo_root=root)
            self.assertEqual(errors, [])
            self.assertEqual(files_checked, 1)
            self.assertEqual(main(["--root", str(root)]), 0)

            # Opt-in --include-archive catches the broken archive source link.
            arch_errors, arch_files, _ = check_md_links(repo_root=root, include_archive=True)
            self.assertEqual(arch_files, 2)
            self.assertEqual(len(arch_errors), 1)
            self.assertIn("docs/archive/old.md:3: missing link target '../../scripts/gone.py'", arch_errors[0])
            self.assertEqual(main(["--root", str(root), "--include-archive"]), 1)

            # Zone 1 link into docs/archive/ with a bad anchor MUST still fail default scan.
            (root / "README.md").write_text(
                "[Bad archive anchor](docs/archive/old.md#wrong-heading)\n",
                encoding="utf-8",
            )
            bad_errors, _, _ = check_md_links(repo_root=root)
            self.assertEqual(len(bad_errors), 1)
            self.assertIn("broken markdown anchor 'docs/archive/old.md#wrong-heading'", bad_errors[0])


if __name__ == "__main__":
    unittest.main()
