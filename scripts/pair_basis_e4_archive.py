"""Load explicit, host-local private receiver files and independent supervisor records.

Only fixed case names and part names are read. Never deserialize an instruction,
follow a symlink, write to the archive or infer a trial from successful files.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import stat
from contextlib import contextmanager
from decimal import Decimal
from pathlib import Path

if __package__:
    from .pair_basis_e4_chain import CASES, SCHEMA, SCHEMA_V2, SCHEMA_V3, audit
    from .pair_basis_evidence import _unique, canonical, require
else:
    from pair_basis_e4_chain import CASES, SCHEMA, SCHEMA_V2, SCHEMA_V3, audit
    from pair_basis_evidence import _unique, canonical, require

PARTS = ("meter", "orders", "journal", "faults")
MAX_PART = 64 * 1024 * 1024
MAX_TOTAL = 160 * 1024 * 1024


def _identity(st: os.stat_result) -> tuple:
    return (st.st_dev, st.st_ino, st.st_uid, st.st_mode, st.st_nlink, st.st_size, st.st_ctime_ns, st.st_mtime_ns)


def _part(directory: int, name: str, remaining: int) -> tuple[bytes, tuple]:
    with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory), "rb") as f:
        st = os.fstat(f.fileno())
        require(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_uid == os.geteuid())
        require(not st.st_mode & 0o077 and 0 < st.st_size <= min(MAX_PART, remaining))
        raw = f.read(st.st_size)
        after = os.fstat(f.fileno())
        require(st.st_size == len(raw) and _identity(st) == _identity(after))
    return raw, (_identity(st), hashlib.sha256(raw).digest())


@contextmanager
def _snapshot(path: Path):
    """Reject a mixed generation of files, including changes during audit.

    This is a consistency check on a closed archive, not authentication.
    Neither filenames nor content digests are returned to the operator.
    """
    require(path.is_absolute() and path.resolve() == path)
    directory = os.open(path, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        st = os.fstat(directory)
        require(st.st_uid == os.geteuid() and not st.st_mode & 0o077)
        stamps = {}
        left = MAX_TOTAL

        def read(name: str, *, expected_sha256: str | None = None):
            nonlocal left
            require(name not in stamps and Path(name).name == name)
            raw, stamps[name] = _part(directory, name, left)
            left -= len(raw)
            if expected_sha256 is not None:
                require(stamps[name][1].hex() == expected_sha256, "part_digest_mismatch")
            return json.loads(raw, object_pairs_hook=_unique, parse_float=Decimal, parse_constant=Decimal)

        yield read
        # A file that passed its own pre/post-fstat could have changed
        # while reading a different case or running the in-memory audit.
        remaining = MAX_TOTAL
        for name, expected in stamps.items():
            blob, found = _part(directory, name, remaining)
            require(found == expected)
            remaining -= len(blob)
            del blob
        for name, (identity, _) in stamps.items():
            require(_identity(os.stat(name, dir_fd=directory, follow_symlinks=False)) == identity)
        require(_identity(os.fstat(directory)) == _identity(st))
        require(path.resolve(strict=True) == path and _identity(path.lstat()) == _identity(st))
    finally:
        os.close(directory)


def review(path: Path, *, require_witness: bool = False, require_timing: bool = False) -> dict:
    require_witness = require_witness or require_timing
    with _snapshot(path) as read:
        capture = read("capture.json")
        require(set(capture["trials"]) <= set(CASES))
        records, missing = {}, {}
        for case in CASES:
            if case not in capture["trials"]:
                missing[case] = ["capture"]
                continue
            row, absent = {}, []
            for part in (*PARTS, "http", "witness", "timing"):
                try:
                    row[part] = read(f"{case}.{part}.json")
                except FileNotFoundError:
                    if part == "timing" and not require_timing:
                        continue
                    if part in PARTS or require_witness or (
                        part == "http" and case == "rate_limit" and capture["origin"] == "observed"
                    ):
                        absent.append(part)
            if absent:
                missing[case] = absent
            # Even a lone surviving journal can contradict another case.
            # Incomplete rows still fail the full join.
            records[case] = row
        schema = SCHEMA_V3 if require_timing else SCHEMA_V2 if require_witness else SCHEMA
        return dict(audit(dict(schema=schema, capture=capture, records=records)), missing_parts=missing)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--require-witness", action="store_true", help="require AE45, AE46 and AE47 for every case")
    parser.add_argument("--require-timing", action="store_true", help="also require independent sender times per case")
    args = parser.parse_args()
    try:
        result = review(args.archive, require_witness=args.require_witness, require_timing=args.require_timing)
        print(canonical(result))
    except (ValueError, LookupError, ArithmeticError, TypeError, AttributeError, RecursionError, OSError):
        print('{"status":"invalid_evidence","live_authorized":false}')
        return 2
    return 0 if result["status"] == "TRACES_CONSISTENT" else 1


if __name__ == "__main__":
    raise SystemExit(main())
