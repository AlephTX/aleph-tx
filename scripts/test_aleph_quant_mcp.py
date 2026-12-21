#!/usr/bin/env python3
"""Unit and live-stdio tests for `scripts/aleph_quant_mcp.py`."""

from __future__ import annotations

import io
import json
import math
import random
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from aleph_quant_mcp import build_tools, handle, serve  # noqa: E402


class AlephQuantMcpTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tools = build_tools()

    def test_protocol_handshake_tools_list_and_errors(self) -> None:
        init = handle(self.tools, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        assert init is not None
        self.assertEqual(init["result"]["serverInfo"]["name"], "aleph-quant-audit")
        self.assertIsNone(handle(self.tools, {"jsonrpc": "2.0", "method": "notifications/initialized"}))
        self.assertEqual(handle(self.tools, {"jsonrpc": "2.0", "id": 2, "method": "ping"})["result"], {})  # type: ignore[index]

        listed = handle(self.tools, {"jsonrpc": "2.0", "id": 3, "method": "tools/list"})
        assert listed is not None
        names = [t["name"] for t in listed["result"]["tools"]]
        self.assertEqual(
            names,
            [
                "audit_series_stats",
                "audit_multiple_testing",
                "audit_corr_and_shrinkage",
                "audit_portfolio_risk_budget",
                "audit_cointegration_screen",
                "calc_turnover_and_fee_economics",
                "calc_funding_rate_convert",
                "calc_sqrt_impact_capacity",
                "query_research_memory",
            ],
        )

        unknown_method = handle(self.tools, {"jsonrpc": "2.0", "id": 4, "method": "nope"})
        assert unknown_method is not None
        self.assertEqual(unknown_method["error"]["code"], -32601)

        unknown_tool = handle(
            self.tools,
            {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "missing", "arguments": {}}},
        )
        assert unknown_tool is not None
        self.assertTrue(unknown_tool["result"]["isError"])

        bad_json_in = io.StringIO("{not-json\n")
        bad_json_out = io.StringIO()
        serve(stdin=bad_json_in, stdout=bad_json_out)
        err_reply = json.loads(bad_json_out.getvalue().strip())
        self.assertEqual(err_reply["error"]["code"], -32700)

    def _call(self, name: str, arguments: dict) -> dict:
        reply = handle(
            self.tools,
            {"jsonrpc": "2.0", "id": 99, "method": "tools/call", "params": {"name": name, "arguments": arguments}},
        )
        assert reply is not None
        res = reply["result"]
        self.assertFalse(res["isError"], msg=f"{name} failed: {res}")
        return res["structuredContent"]

    def test_query_research_memory_is_anchored_and_read_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            inv = root / ".agent-state" / "research" / "methodology_inventory.ndjson"
            inv.parent.mkdir(parents=True)
            payload = {"family": "a_case", "status": "DEAD", "failure_tags": ["passive_drag"],
                       "kill_reason": "synthetic_internal_detail"}
            before = json.dumps(payload)
            inv.write_text(before)
            with mock.patch("aleph_quant_mcp.SCRIPT_DIR", root / "scripts"):
                self.tools = build_tools()
            name = "query_research_memory"
            result = self._call(name, {"failure_tags": ["PASSIVE-DRAG"]})
            self.assertTrue(result["advisory_only"])
            self.assertEqual(result["matches"][0]["family"], "a_case")
            self.assertNotIn("synthetic_internal_detail", json.dumps(result))
            self.assertFalse(self.tools[name]["tool"]["inputSchema"]["additionalProperties"])
            for bad_args in ({"inventory_path": "other"}, {"repo_root": "other"},
                             {"keywords": ["../other"]}, {}, {"failure_tags": True}):
                reply = handle(self.tools, {"jsonrpc": "2.0", "id": 98, "method": "tools/call",
                                            "params": {"name": name, "arguments": bad_args}})
                assert reply is not None
                self.assertTrue(reply["result"]["isError"])
            self.assertEqual(inv.read_text(), before)

    def test_eight_numeric_tools_and_error_handling(self) -> None:
        rng = random.Random(7)
        pnls = [4.0 + rng.gauss(0.0, 1.5) for _ in range(16)]
        s1 = self._call("audit_series_stats", {"window_pnls": pnls, "m_cum": 100})
        self.assertEqual(s1["moments"]["moments_estimator"], "plug_in_biased")
        self.assertIsNotNone(s1["dsr_mcum"])
        self.assertLess(s1["dsr_mcum"], s1["psr_zero"])

        trials = {
            "a": [3.0 + rng.gauss(0.0, 1.0) for _ in range(16)],
            "b": [-1.0 + rng.gauss(0.0, 1.0) for _ in range(16)],
        }
        s2 = self._call("audit_multiple_testing", {"trials": trials, "m_cum": 1132, "hypothesis_families": 2})
        self.assertEqual(s2["deflated_sharpe"]["m_cum"], 1132)
        self.assertGreaterEqual(s2["deflated_sharpe"]["effective_trials_floored"], 0.25 * 1132.0)
        self.assertIsNotNone(s2["cscv_pbo"])

        rets = [[rng.gauss(0.0, 0.01) for _ in range(4)] for _ in range(12)]
        s3 = self._call(
            "audit_corr_and_shrinkage",
            {"returns_matrix": rets, "target": "constant_corr", "stress_rho_floor": 0.70, "convex_delta": 0.50},
        )
        self.assertTrue(s3["input_diagnostics"]["is_psd"])
        self.assertTrue(s3["stressed_diagnostics"]["is_psd"])
        self.assertIsNotNone(s3["stressed_corr_convex"])

        s4 = self._call(
            "audit_portfolio_risk_budget",
            {
                "vols": [0.01, 0.02],
                "corr": [[1.0, 0.1], [0.1, 1.0]],
                "historical_portfolio_returns": [0.001] * 39 + [-0.12],
                "mean_return": 0.20,
                "variance": 0.01,
                "gross_notional_usd": 1000.0,
            },
        )
        self.assertAlmostEqual(sum(s4["weights"]), 1.0, places=12)
        self.assertAlmostEqual(s4["empirical_es_frac"], 0.12, places=12)
        self.assertAlmostEqual(s4["perp_stress"]["combined_crash_loss_usd"], 12.5, places=12)

        b_series = [100.0 * math.exp(0.01 * math.sin(i / 4.0) + i * 0.002) for i in range(60)]
        a_series = [bv * math.exp(0.005 * ((-1) ** i) * (0.8 ** (i % 5))) for i, bv in enumerate(b_series)]
        s5 = self._call("audit_cointegration_screen", {"series_a": a_series, "series_b": b_series})
        self.assertIn("cointegrated_5pct", s5)
        self.assertIn("crit", s5)

        s6 = self._call(
            "calc_turnover_and_fee_economics",
            {"net_pnl_usd": -42.50, "traded_notional_usd": 888_760.0, "taker_share": 0.03},
        )
        self.assertAlmostEqual(s6["wear_usd_per_m"], 42.50 / 0.888760, places=9)
        self.assertAlmostEqual(s6["blended_one_side_fee_bps"], 0.97 * 0.30 + 0.03 * 0.90, places=12)

        s7 = self._call("calc_funding_rate_convert", {"rate_decimal": 0.0001, "interval_ms": 3_600_000})
        self.assertAlmostEqual(s7["bps_per_hour"], 1.0, places=12)
        self.assertAlmostEqual(s7["apr_pct"], 87.6, places=12)

        s8 = self._call(
            "calc_sqrt_impact_capacity",
            {"sigma_daily": 0.02, "order_size_usd": 10_000.0, "daily_volume_usd": 1_000_000.0},
        )
        self.assertAlmostEqual(s8["impact_bps"], 20.0, places=12)
        self.assertAlmostEqual(s8["participation_pct"], 1.0, places=12)

        bad_call = handle(
            self.tools,
            {
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": {"name": "calc_funding_rate_convert", "arguments": {"rate_decimal": 0.01, "interval_ms": 0}},
            },
        )
        assert bad_call is not None
        self.assertTrue(bad_call["result"]["isError"])

        bad_arg_type = handle(
            self.tools,
            {
                "jsonrpc": "2.0",
                "id": 101,
                "method": "tools/call",
                "params": {"name": "calc_funding_rate_convert", "arguments": [1, 2]},
            },
        )
        assert bad_arg_type is not None
        self.assertTrue(bad_arg_type["result"]["isError"])

        bad_req = handle(self.tools, ["not", "an", "object"])
        assert bad_req is not None
        self.assertEqual(bad_req["error"]["code"], -32600)

        bad_params = handle(self.tools, {"jsonrpc": "2.0", "id": 102, "method": "tools/call", "params": ["bad"]})
        assert bad_params is not None
        self.assertEqual(bad_params["error"]["code"], -32602)

        bool_boot = handle(
            self.tools,
            {
                "jsonrpc": "2.0",
                "id": 103,
                "method": "tools/call",
                "params": {
                    "name": "audit_series_stats",
                    "arguments": {"window_pnls": [1.0, 2.0, 3.0], "bootstrap_n": True},
                },
            },
        )
        assert bool_boot is not None
        self.assertTrue(bool_boot["result"]["isError"])

        huge_blocks = handle(
            self.tools,
            {
                "jsonrpc": "2.0",
                "id": 104,
                "method": "tools/call",
                "params": {
                    "name": "audit_multiple_testing",
                    "arguments": {
                        "trials": {"a": [1.0, 2.0, 3.0, 4.0], "b": [0.5, 1.5, 2.5, 3.5]},
                        "num_blocks": 32,
                    },
                },
            },
        )
        assert huge_blocks is not None
        self.assertTrue(huge_blocks["result"]["isError"])

    def test_stdio_subprocess_under_python_dash_s(self) -> None:
        requests = "\n".join([
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json.dumps({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "calc_funding_rate_convert",
                    "arguments": {"rate_decimal": 0.0008, "interval_ms": 28_800_000},
                },
            }),
        ]) + "\n"
        proc = subprocess.run(
            [sys.executable, "-S", str(SCRIPT_DIR / "aleph_quant_mcp.py")],
            input=requests,
            capture_output=True,
            text=True,
            check=True,
        )
        replies = [json.loads(line) for line in proc.stdout.strip().splitlines()]
        self.assertEqual(len(replies), 3)
        self.assertEqual(len(replies[1]["result"]["tools"]), 9)
        self.assertAlmostEqual(replies[2]["result"]["structuredContent"]["bps_per_hour"], 1.0, places=12)


if __name__ == "__main__":
    unittest.main()
