"""Run all stdin tools with synthetic evidence only. Print the four check results."""

import json
import subprocess
import sys
import tempfile
import unittest
from decimal import Decimal
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from pair_basis_evidence import digest
from test_pair_basis_attribution import capture
from test_pair_basis_diagnostics import drift_sample, risk_sample
from test_pair_basis_forward import comparison, experiment, pressure_input

HERE = Path(__file__).resolve().parent


def check_tools():
    cases = (
        ("live_attribution", capture(), "reconciled", ["--pair-basis"]),
        ("pair_basis_comparison", comparison(), "PAIRED_ONLY", []),
        ("pair_basis_forward", experiment(), "REVIEW_READY", []),
        ("pair_basis_diagnostics", risk_sample(), "EXPLANATORY_ONLY", []),
        ("pair_basis_diagnostics", drift_sample(), "INCOMPLETE_EVIDENCE", []),
    )
    results = []
    for name, payload, status, extra in cases:
        if name == "pair_basis_forward":
            # The replica sees the serialized report, including Breaker's JSON decimal metrics.
            replica = json.loads(json.dumps(payload["evidence"]), parse_float=Decimal)
            payload["replica_digest"] = digest(replica)
        run = subprocess.run(
            [sys.executable, "-B", "-S", str(HERE / f"{name}.py"), *extra],
            input=json.dumps(payload),
            capture_output=True,
            text=True,
            check=True,
            timeout=20,
        )
        output = json.loads(run.stdout)
        if output["status"] != status or output.get("live_authorized"):
            raise AssertionError(name)
        results.append({"entry": name, "synthetic_status": status})
    return {"synthetic": True, "live_authorized": False, "checks": results}


class OfflineCliTests(unittest.TestCase):
    def test_strict_producer_stdout_is_consumed_without_patching_report(self):
        bundle = experiment()
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "synthetic.json"
            for case in bundle["evidence"]["scenarios"].values():
                path.write_text(json.dumps(pressure_input(case["queue"])))
                proc = subprocess.run(
                    [
                        sys.executable,
                        "-B",
                        "-S",
                        str(HERE / "quant_breaker_suite.py"),
                        "--strict",
                        "--input",
                        str(path),
                    ],
                    capture_output=True,
                    text=True,
                    check=True,
                    timeout=20,
                )
                case["breaker"] = json.loads(proc.stdout)
        bundle["replica_digest"] = digest(json.loads(json.dumps(bundle["evidence"]), parse_float=Decimal))
        proc = subprocess.run(
            [sys.executable, "-B", "-S", str(HERE / "pair_basis_forward.py")],
            input=json.dumps(bundle),
            capture_output=True,
            text=True,
            check=True,
            timeout=20,
        )
        report = json.loads(proc.stdout)
        self.assertEqual(report["status"], "REVIEW_READY")
        self.assertFalse(report["live_authorized"])

    def test_stdin_and_stdout(self):
        self.assertEqual(len(check_tools()["checks"]), 5)


if __name__ == "__main__":
    print(json.dumps(check_tools(), indent=2))
