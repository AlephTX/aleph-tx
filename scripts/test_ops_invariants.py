"""Cross-language operational invariants and negative-control regression suite.

Verifies code, shell scripts, Go feeder/capture sources, Rust capture timing,
Python tooling, and operational runbooks remain strictly consistent without
invoking systemctl or touching live hosts.
"""

from __future__ import annotations

import ast
import re
import sys
import unittest
from collections import Counter
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))


def _unique_units(items: Any, label: str) -> set[str]:
    if not isinstance(items, (list, tuple)) or not all(isinstance(x, str) for x in items):
        raise AssertionError(f"{label}: expected list/tuple of strings")
    cleaned = [x.removesuffix(".service") for x in items]
    if len(Counter(cleaned)) != len(cleaned):
        raise AssertionError(f"{label}: duplicate unit entries")
    return set(cleaned)


def _extract_py_bindings(rel_path: str, names: list[str]) -> list[set[str]]:
    tree = ast.parse((ROOT / rel_path).read_text(encoding="utf-8"))
    found: dict[str, set[str]] = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            key = node.targets[0].id
            if key in names:
                found[key] = _unique_units(ast.literal_eval(node.value), key)
    return [found[name] for name in names]


def _extract_shell_array(rel_path: str, var_name: str) -> set[str]:
    src = (ROOT / rel_path).read_text(encoding="utf-8")
    matches = re.findall(r"^\s*" + re.escape(var_name) + r"=\(\s*\n([^)]*)\)", src, flags=re.MULTILINE)
    if len(matches) != 1:
        raise AssertionError(f"{rel_path}:{var_name}: expected 1 array declaration, found {len(matches)}")
    return _unique_units(matches[0].split(), var_name)


def _check_roster_parity(
    live: set[str],
    services: set[str],
    watch: set[str],
    support: set[str],
    release: set[str],
    guards: set[str],
) -> None:
    if live != watch or services != (live | support) or (live & support):
        raise AssertionError("watch != monitor")
    if release != guards or not (live <= release):
        raise AssertionError("deploy roster split")
    if release - live:
        raise AssertionError(f"deploy-only roster drift: {sorted(release - live)}")


class TestOperationalInvariants(unittest.TestCase):
    def test_monitor_watch_and_deploy_rosters_match_with_negative_controls(self) -> None:
        live, services = _extract_py_bindings("deploy/oasis/monitor.py", ["LIVE_UNITS", "SERVICES"])
        watch, support = _extract_py_bindings("scripts/pair_basis_live_watch.py", ["TRADING", "SUPPORT"])
        release = _extract_shell_array("deploy/oasis/release-state.sh", "trading_units")
        guards = _extract_shell_array("deploy/oasis/check-stopped-units.sh", "units")
        core_units = _extract_shell_array("deploy/oasis/release-state.sh", "required_core_units")

        self.assertEqual(support, core_units)
        _check_roster_parity(live, services, watch, support, release, guards)

        # Negative controls: drifted watch roster, duplicate entry, narrowed deploy stop guard.
        with self.assertRaisesRegex(AssertionError, "watch != monitor"):
            _check_roster_parity(live, services, watch | {"synthetic"}, support, release, guards)
        with self.assertRaisesRegex(AssertionError, "duplicate"):
            _unique_units(["synthetic.service", "synthetic"], "dup")
        with self.assertRaisesRegex(AssertionError, "deploy roster split"):
            _check_roster_parity(live, services, watch, support, release, release - {"aleph-tx-live"})

    def test_e4_roster_and_runbook_parity_with_negative_controls(self) -> None:
        import pair_basis_e4_boundaries as bounds
        import pair_basis_e4_maintenance as maint
        from pair_basis_e4_collector import UNITS, _sources
        from pair_basis_stop_capacity import CASES, PRIMARY_BUCKETS, SLOTS

        _, support = _extract_py_bindings("scripts/pair_basis_live_watch.py", ["TRADING", "SUPPORT"])
        managed = _extract_shell_array("deploy/oasis/release-state.sh", "managed_units")
        parents = {u for u in UNITS if u.startswith("aleph-perp-capture-")}

        self.assertEqual(len(parents), 3)
        self.assertEqual(set(UNITS), parents | support | {"aleph-tx-pair-basis"})
        self.assertTrue(set(UNITS) <= managed)

        source_map = _sources([*UNITS, *(f"{u}/child-1" for u in parents)])
        self.assertEqual(source_map["aleph-tx-pair-basis"], 0)
        self.assertEqual(len(source_map), 9)
        self.assertEqual(set(maint.EXTERNAL), set(source_map) - {UNITS[0]})
        self.assertEqual(maint.MIN_OVERLAP, 300 * 10**9)
        self.assertEqual(SLOTS, set(range(38)))
        self.assertEqual(PRIMARY_BUCKETS, {"hl": 15, "arcus": 23})
        self.assertEqual(CASES, ("normal", "lost_receipt", "rate_limit", "timeout", "partial_fill"))

        bounds.check_observed_sources({"source_map": source_map, "window": {"frames": []}})
        with self.assertRaisesRegex(ValueError, "unexpected_roster"):
            bounds.check_observed_sources(
                {"source_map": {k: v for k, v in source_map.items() if v != 8}, "window": {"frames": []}}
            )
        with self.assertRaisesRegex(ValueError, "supervisor_request"):
            bounds.check_observed_sources(
                {"source_map": source_map, "window": {"frames": [{"source": source_map[sorted(parents)[0]]}]}}
            )

        runbook = " ".join((ROOT / "docs/LIVE_TRADING.md").read_text(encoding="utf-8").split())
        for phrase in (
            "exact nine producers",
            "three recording supervisors with one child each",
            "at least 300 seconds of common AE45",
        ):
            self.assertIn(phrase, runbook)

    def test_capture_multiplexed_worker_sources_match_rust_python_and_go(self) -> None:
        rust_raw = (
            (ROOT / "src/capture/timing.rs")
            .read_text(encoding="utf-8")
            .split("fn is_multiplexed_worker_source(", 1)[1]
            .split("\n}", 1)[0]
        )
        rust_sources = _unique_units(re.findall(r'"([a-z0-9_]+)"', rust_raw), "rust_sources")

        py_tree = ast.parse((ROOT / "scripts/capture_timing.py").read_text(encoding="utf-8"))
        py_var = next(
            n.value
            for n in py_tree.body
            if isinstance(n, ast.Assign)
            and len(n.targets) == 1
            and isinstance(n.targets[0], ast.Name)
            and n.targets[0].id == "MULTIPLEXED_WORKER_SOURCES"
        )
        assert isinstance(py_var, ast.Call) and isinstance(py_var.args[0], ast.Set)
        py_sources = _unique_units([ast.literal_eval(el) for el in py_var.args[0].elts], "py_sources")

        self.assertEqual(rust_sources, py_sources)
        self.assertEqual(len(py_sources), 8)

        # Verify every multiplexed source is actively declared in Go perp-capture non-test files.
        go_capture_dir = ROOT / "feeder/cmd/perp-capture"
        go_blob = "\n".join(
            p.read_text(encoding="utf-8")
            for p in sorted(go_capture_dir.glob("*.go"))
            if not p.name.endswith("_test.go")
        )
        missing_in_go = sorted(src for src in py_sources if f'"{src}"' not in go_blob)
        self.assertEqual(missing_in_go, [], f"multiplexed sources absent from Go perp-capture: {missing_in_go}")

    def test_feeder_publishes_depth_before_bbo_across_all_depth_exchanges(self) -> None:
        # Every Go exchange feeder publishing both L2 depth and BBO in the same frame handler
        # must commit WriteDepth BEFORE WriteBBOWithReceipt so SHM readers observing the new
        # BBO seqlock immediately see the matching depth snapshot.
        checked_files = (
            "feeder/exchanges/arcus.go",
            "feeder/exchanges/arcus_delta.go",
            "feeder/exchanges/lighter.go",
            "feeder/exchanges/hyperliquid.go",
        )
        for rel in checked_files:
            with self.subTest(file=rel):
                src = (ROOT / rel).read_text(encoding="utf-8")
                depth_pos = src.find(".WriteDepth(")
                self.assertGreater(depth_pos, 0, f"{rel} missing WriteDepth call")
                # Check the BBO write paired with this WriteDepth block (within next 25 lines).
                snippet = src[depth_pos : depth_pos + 600]
                self.assertIn(
                    ".WriteBBOWithReceipt(",
                    snippet,
                    f"{rel} does not publish WriteBBOWithReceipt after WriteDepth",
                )
                # Ensure no WriteBBOWithReceipt immediately precedes WriteDepth in the same publish block.
                pre_snippet = src[max(0, depth_pos - 350) : depth_pos]
                self.assertNotIn(
                    ".WriteBBOWithReceipt(",
                    pre_snippet,
                    f"{rel} publishes BBO before Depth (SHM seqlock skew hazard)",
                )


if __name__ == "__main__":
    unittest.main()
