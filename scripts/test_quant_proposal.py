"""Exercise the stdin boundary with synthetic operator files only."""

import hashlib
import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

SCRIPT = Path(__file__).resolve().with_name("quant_proposal.py")


def encode(value):
    return (json.dumps(value, ensure_ascii=False) + "\n").encode()


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def idea(arm):
    return {
        "arm": arm,
        "counterparty_motive": "被动一侧希望快速降低库存。",
        "persistence": "Recurring inventory pressure at the closing auction.",
        "competition": "Liquidity providers face adverse selection.",
        "falsifier": "Reject if the paired net improvement is zero after costs.",
    }


class ProposalTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.inventory = self.root / "history.ndjson"
        self.inventory.write_bytes(b"")
        self.menu_path = self.root / "approved.json"
        self.menu = {
            "schema": "alephtx_quant_menu_v1",
            "family": "synthetic_demo",
            "track": "track02",
            "baseline": "control",
            "arms": ["alpha", "beta", "gamma", "delta"],
            "endpoint": "portfolio_net_delta_bp",
            "code_sha256": "a" * 64,
            "config_sha256": "b" * 64,
        }
        self.menu_path.write_bytes(encode(self.menu))

    def request(self, *arms):
        return {
            "schema": "alephtx_quant_proposal_v1",
            "menu_sha256": sha(self.menu_path.read_bytes()),
            "ideas": [idea(arm) for arm in arms],
        }

    def submit(self, req, expected="INVALID", *, extra=()):
        raw = req if isinstance(req, bytes) else encode(req)
        proc = subprocess.run(
            [
                sys.executable,
                "-I",
                "-B",
                "-S",
                str(SCRIPT),
                "--menu",
                str(self.menu_path),
                "--inventory",
                str(self.inventory),
                *extra,
            ],
            cwd=self.root,
            input=raw,
            capture_output=True,
            timeout=10,
        )
        self.assertEqual(proc.stderr, b"")
        ok = expected in {"NO_IDEAS", "PROPOSED"}
        self.assertEqual(proc.returncode, 0 if ok else 2)
        receipt = json.loads(proc.stdout)
        expected_fields = {
            "schema": "alephtx_quant_proposal_receipt_v1",
            "status": expected,
            "live_authorized": False,
        }
        if ok:
            expected_fields.update(
                menu_sha256=sha(self.menu_path.read_bytes()),
                proposal_sha256=sha(raw),
                selected_arms=[entry["arm"] for entry in json.loads(raw)["ideas"]],
            )
        self.assertEqual(receipt, expected_fields)

    def test_receipt_binds_exact_bytes_without_writing_or_echoing_reasons(self):
        raw = encode(self.request("gamma", "alpha", "beta"))
        original = self.root / "review.json"
        original.write_bytes(raw)
        before = {p.name: p.read_bytes() for p in self.root.iterdir()}
        self.submit(original.read_bytes(), "PROPOSED")
        self.submit(self.request(), "NO_IDEAS")
        self.assertEqual(before, {p.name: p.read_bytes() for p in self.root.iterdir()})

    def test_rejects_changed_menu_and_unapproved_arms(self):
        req = self.request("alpha")
        self.menu_path.write_bytes(encode(self.menu) + b"\n")
        self.submit(req)
        for arms in (("alpha", "alpha"), ("ALPHA",), ("control",), ("invented",), tuple(self.menu["arms"])):
            with self.subTest(arms=arms):
                self.submit(self.request(*arms))

    def test_risk_and_session_identifiers_are_not_key_prefixes(self):
        self.menu.update(arms=["risk_adjusted_cost", "asia_session_hedge"])
        self.menu_path.write_bytes(encode(self.menu))
        self.submit(self.request(*self.menu["arms"]), "PROPOSED")

    def test_no_extra_fields_overrides_or_duplicate_json_keys(self):
        req = self.request("alpha")
        self.submit(dict(req, menu="override"))
        self.submit(dict(req, schema="unknown"))
        self.submit(req, extra=("--reopen-reason", "override"))
        self.submit(req, extra=("--inventory", str(self.inventory)))
        for name in ("quantity", "code", "reopen_reason", "live_authorized"):
            with self.subTest(name=name):
                self.submit(dict(req, ideas=[dict(idea("alpha"), **{name: "override"})]))
        self.submit(encode(req).replace(b'"arm":', b'"arm":"beta", "a\\u0072m":'))
        self.menu_path.write_bytes(encode(self.menu).replace(b'"arms":', b'"arms":[], "arms":'))
        self.submit(self.request("alpha"))

    def test_bad_operator_menu(self):
        for bad in (
            dict(arms=["control"]),
            dict(arms=["AA", "aa"]),
            dict(arms=[]),
            dict(arms=["../bad"]),
            dict(arms=[f"a{i}" for i in range(65)]),
            dict(track="other"),
            dict(extra=True),
            dict(endpoint="W0042"),
            dict(code_sha256="short"),
            dict(family="x" * 65),
        ):
            with self.subTest(field=next(iter(bad))):
                self.menu_path.write_bytes(encode(dict(self.menu, **bad)))
                self.submit(self.request())

    def test_text_bounds_secrets_and_sealed_references(self):
        for text in (
            "",
            " ",
            "x" * 513,
            "hello\nworld",
            "W00041",
            "Ｗ４２",
            "holdout",
            "sealed-vault",
            "w\u200b43",
            "private_key: synthetic",
            "Bearer " + "sample" * 5,
            "sk-" + "x" * 30,
            "0x" + "a" * 64,
            "密钥为测试占位符",
            {"size": "untrusted"},
            None,
        ):
            req = self.request("beta")
            req["ideas"][0]["competition"] = text
            self.submit(req)
        self.submit(b" " * 65537)
        self.submit(b'{"x":NaN}')
        self.submit(b"\xff")

    def test_killed_frozen_or_malformed_history_never_leaks(self):
        self.menu_path.write_bytes(encode(dict(self.menu, family="B0_simultaneous_taker")))
        self.submit(self.request("alpha"), "BLOCKED")
        self.menu_path.write_bytes(encode(self.menu))
        for status in ("FROZEN", "DEAD", "FALSIFIED"):
            self.inventory.write_bytes(
                encode(
                    {
                        "payload": {
                            "family": self.menu["family"].upper(),
                            "status": status,
                            "kill_reason": "private fixture",
                        }
                    }
                )
            )
            self.submit(self.request("beta"), "BLOCKED")
        for invalid in (b'{"a":1,"a":2}\n', b'{"family":', b"null\n"):
            self.inventory.write_bytes(invalid)
            self.submit(self.request("beta"))
        self.inventory.unlink()
        self.submit(self.request("beta"))
        self.inventory.symlink_to(self.menu_path)
        self.submit(self.request("beta"))
        self.inventory = self.menu_path
        self.submit(self.request("beta"))

    def test_operator_path_guard(self):
        raw = self.request("alpha")
        self.inventory = self.inventory.rename(self.root / "sealed.ndjson")
        self.submit(raw)


if __name__ == "__main__":
    unittest.main()
