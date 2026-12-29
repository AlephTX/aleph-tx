"""Read-only proposal intake. The operator fixes both paths and retains the original stdin file.

Use an isolated interpreter and a separate operator identity. Only the submitted JSON crosses
the untrusted boundary. A receipt describes a proposal and grants no rights to evaluate or trade.
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import os
import re
import stat
import sys
import unicodedata
from pathlib import Path
from typing import Any, BinaryIO, NoReturn

sys.path.insert(0, str(Path(__file__).resolve().parent))

from dead_hypothesis_gate import DeadHypothesisError, assert_hypothesis_allowed  # noqa: E402
from lakehouse_grid import assert_no_sealed_reference  # noqa: E402

MAX_BYTES = 65_536
MENU_FIELDS = {"schema", "family", "track", "baseline", "arms", "endpoint", "code_sha256", "config_sha256"}
REASONS = {"counterparty_motive", "persistence", "competition", "falsifier"}
IDENTIFIER = re.compile(r"[A-Za-z][A-Za-z0-9_-]{0,63}")
SHA256 = re.compile(r"[0-9a-f]{64}")
SEALED = re.compile(r"(?<![a-z0-9])(?:sealed|vault|holdout)(?![a-z0-9])|w[ ._0-]*4[ ._-]*[123](?!\d)|封存", re.I)
# Reject common secret markers, provider keys, addresses and long opaque tokens.
# This filter cannot identify arbitrary secrets embedded in prose.
SECRET = re.compile(
    r"api[ _-]*key|private[ _-]*key|access[ _-]*(?:key|token)|secret|password|passphrase|bearer\s+"
    r"|(?:token|signature|authorization)\s*[:=]|seed[ _-]*phrase|mnemonic|密钥|私钥|助记词|密码"
    r"|(?<![a-z0-9])(?:sk[-_]|gh[pousr]_|github_pat_|xox[baprs]-)[a-z0-9_-]{10,}"
    r"|(?:akia|asia)[a-z0-9]{16}"
    r"|[a-f0-9]{32,}|[a-z0-9+/]{40,}={0,2}|[a-z0-9]+://",
    re.I,
)


def _require(condition: object) -> None:
    if not condition:
        raise ValueError("invalid proposal input")


def _object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj = dict(pairs)
    _require(len(obj) == len(pairs))
    return obj


def _reject_constant(_: str) -> NoReturn:
    raise ValueError("non-finite number")


def _decode(raw: bytes) -> dict[str, Any]:
    result = json.loads(raw.decode("utf-8"), object_pairs_hook=_object, parse_constant=_reject_constant)
    _require(isinstance(result, dict))
    return result


def _unsealed(text: str) -> str:
    norm = unicodedata.normalize("NFKC", text)
    _require(not SEALED.search(norm))
    assert_no_sealed_reference(norm)
    return norm


def _text(value: Any, *, identifier: bool = False) -> None:
    _require(isinstance(value, str) and value.isprintable() and value == value.strip() and 1 <= len(value) <= 512)
    _require(not SECRET.search(_unsealed(value)))
    if identifier:
        _require(IDENTIFIER.fullmatch(value))


def _open(path: Path) -> BinaryIO:
    _unsealed(str(path))
    _unsealed(str(path.resolve(strict=True)))
    _require(stat.S_ISREG(path.lstat().st_mode))
    return os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW), "rb")


def _menu(path: Path) -> tuple[dict[str, Any], str]:
    with _open(path) as source:
        raw = source.read(MAX_BYTES + 1)
    _require(len(raw) <= MAX_BYTES)
    menu = _decode(raw)
    _require(menu.keys() == MENU_FIELDS and menu["schema"] == "alephtx_quant_menu_v1")
    _require(menu["track"] in {"track01", "track02", "track03"})
    _require(SHA256.fullmatch(menu["code_sha256"]) and SHA256.fullmatch(menu["config_sha256"]))
    arms = menu["arms"]
    _require(isinstance(arms, list) and 1 <= len(arms) <= 64)
    for label in (menu["family"], menu["endpoint"], menu["baseline"], *arms):
        _text(label, identifier=True)
    _require(len({arm.casefold() for arm in (menu["baseline"], *arms)}) == len(arms) + 1)
    return menu, hashlib.sha256(raw).hexdigest()


def _check_family(path: Path, family: str, menu_path: Path) -> None:
    # The shared gate permits missing inventory and skips malformed JSON. This
    # intake requires an explicit, readable inventory and a fully parsed snapshot.
    with _open(path) as source:
        fcntl.flock(source.fileno(), fcntl.LOCK_SH)
        before = os.fstat(source.fileno())
        _require(not os.path.samestat(before, menu_path.stat()))
        for line in source:
            if line.strip():
                _decode(line)
        assert_hypothesis_allowed(family, inventory_path=path)
        after = path.lstat()
        _require(os.path.samestat(before, after) and before.st_mtime_ns == after.st_mtime_ns)


def _receive(menu_path: Path, inventory: Path, raw: bytes) -> dict[str, Any]:
    _require(len(raw) <= MAX_BYTES)
    data = _decode(raw)
    _require(data.keys() == {"schema", "menu_sha256", "ideas"} and data["schema"] == "alephtx_quant_proposal_v1")
    menu, commitment = _menu(menu_path)
    _require(data["menu_sha256"] == commitment)
    ideas = data["ideas"]
    _require(isinstance(ideas, list) and len(ideas) <= 3)
    chosen: list[str] = []
    for idea in ideas:
        _require(isinstance(idea, dict) and idea.keys() == REASONS | {"arm"})
        arm = idea["arm"]
        _require(arm in menu["arms"] and arm not in chosen)
        for name in REASONS:
            _text(idea[name])
        chosen.append(arm)
    _check_family(inventory, menu["family"], menu_path)
    return {
        "status": "PROPOSED" if chosen else "NO_IDEAS",
        "selected_arms": chosen,
        "menu_sha256": commitment,
        "proposal_sha256": hashlib.sha256(raw).hexdigest(),
    }


class _Parser(argparse.ArgumentParser):
    def error(self, message: str) -> NoReturn:
        # argparse's default error contains arbitrary input arguments.
        raise ValueError("invalid operator arguments")


def main() -> int:
    parser = _Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--menu", type=Path, action="append", required=True, help="Operator-selected JSON menu")
    parser.add_argument(
        "--inventory", type=Path, action="append", required=True, help="Operator-selected NDJSON history"
    )
    try:
        args = parser.parse_args()
        _require(len(args.menu) == len(args.inventory) == 1)
        receipt = _receive(args.menu[0], args.inventory[0], sys.stdin.buffer.read(MAX_BYTES + 1))
    except DeadHypothesisError:
        receipt = {"status": "BLOCKED"}
    except (ValueError, TypeError, OSError, RecursionError, RuntimeError, OverflowError):
        receipt = {"status": "INVALID"}
    print(json.dumps(dict(receipt, schema="alephtx_quant_proposal_receipt_v1", live_authorized=False), sort_keys=True))
    return 0 if receipt["status"] in ("PROPOSED", "NO_IDEAS") else 2


if __name__ == "__main__":
    raise SystemExit(main())
