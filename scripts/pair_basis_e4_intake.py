"""Offline strict intake from separately retained receiver and supervisor directories.

The supervisor keeps an independently reviewed index. Never reconstruct it
from the archive on review. No discovery, credentials, output files or live
actions. Matching digests do not authenticate the index or the sender.
"""

from __future__ import annotations

import argparse
import os
import re
from pathlib import Path

if __package__:
    from . import pair_basis_e4_archive as archive
    from . import pair_basis_e4_chain as chain
    from .pair_basis_evidence import HEX64, canonical, require
else:
    import pair_basis_e4_archive as archive
    import pair_basis_e4_chain as chain
    from pair_basis_evidence import HEX64, canonical, require

SCHEMA = "pair_basis_e4_intake_v1"
RECEIVER = ("meter", "orders", "journal", "http", "witness")
SENDER = ("timing", "faults")
PARTS = RECEIVER + SENDER
ERRORS = (ValueError, LookupError, ArithmeticError, TypeError, AttributeError, RecursionError, OSError)


def _report(status: str, reason: str, **fields) -> dict:
    return dict(schema=SCHEMA, status=status, reason=reason, expected_cases=len(chain.CASES),
                provenance_verified=False, live_authorized=False, **fields)


def _index(data: dict) -> dict:
    require(set(data) == {"schema", "origin", "capture_sha256", "cases"})
    require(data["schema"] == "pair_basis_e4_index_v1" and data["origin"] in ("observed", "exercise"))
    require(HEX64.fullmatch(data["capture_sha256"]))
    cases = data["cases"]
    require(isinstance(cases, dict) and set(cases) <= set(chain.CASES))
    seen = set()
    for entry in cases.values():
        require(set(entry) == {"trial", "sha256"})
        key = entry["trial"]
        require(re.fullmatch(r"[A-Za-z0-9_-]{1,96}", key) and key.lower() not in seen)
        seen.add(key.lower())
        hashes = entry["sha256"]
        require(isinstance(hashes, dict) and set(hashes) <= set(PARTS))
        require(all(HEX64.fullmatch(value) for value in hashes.values()))
    return cases


def _review(receiver, supervisor) -> dict:
    try:
        index = supervisor("e4-index.json")
    except FileNotFoundError:
        return _report("INCOMPLETE_EVIDENCE", "missing_index")
    entries = _index(index)
    try:
        capture = supervisor("capture.json", expected_sha256=index["capture_sha256"])
    except FileNotFoundError:
        return _report("INCOMPLETE_EVIDENCE", "missing_capture")
    require(capture["schema"] == "pair_basis_stop_capture_v2" and capture["origin"] == index["origin"])
    require(isinstance(capture["trials"], dict) and set(capture["trials"]) <= set(chain.CASES))
    missing, unbound, records = {}, {}, {}
    for name in chain.CASES:
        entry, absent, unsealed = entries.get(name), [], []
        if name not in capture["trials"]:
            absent.append("supervisor_trial")
        if not entry:
            absent.append("index_entry")
        else:
            record = {}
            for part in PARTS:
                if part not in entry["sha256"]:
                    unsealed.append(part)
                    continue
                read = supervisor if part in SENDER else receiver
                try:
                    record[part] = read(f"{entry['trial']}.{part}.json", expected_sha256=entry["sha256"][part])
                except FileNotFoundError:
                    absent.append(part)
            records[name] = record
        if absent:
            missing[name] = absent
        if unsealed:
            unbound[name] = unsealed
    # Do not credit a subset. A missing file could hide a cross-case collision.
    if missing or unbound:
        return _report("INCOMPLETE_EVIDENCE", "missing_inputs", missing_parts=missing, missing_digests=unbound)
    result = chain.audit(dict(schema=chain.SCHEMA_V3, capture=capture, records=records))
    gaps = {name: len(result["coverage_gaps"][name]) + len(result["results"][name]["gaps"])
            for name in chain.CASES}
    # Only fixed case names, counts, and closed diagnostic categories cross stdout.
    rate = result["coverage_gaps"]["rate_limit"]
    timeout = result["coverage_gaps"]["timeout"]
    return _report(result["status"], "strict_chain", origin=index["origin"], gaps_by_case=gaps,
                   placement_fenced="unreachable_post_429" in rate,
                   portfolio_deadline_unreachable="unreachable_portfolio_deadline" in timeout,
                   receipt_fenced="unreachable_receipt_429_terminal" in rate)


def review(receiver: Path, supervisor: Path) -> dict:
    try:
        require(receiver != supervisor and receiver not in supervisor.parents and supervisor not in receiver.parents)
        for path, missing in ((receiver, "missing_archive_directory"), (supervisor, "missing_supervisor_directory")):
            require(path.is_absolute() and path.resolve() == path)
            try:
                path.lstat()
            except FileNotFoundError:
                return _report("INCOMPLETE_EVIDENCE", missing)
        require(not os.path.samefile(receiver, supervisor))
        with archive._snapshot(receiver) as raw, archive._snapshot(supervisor) as independent:
            return _review(raw, independent)
    except ERRORS:
        return _report("invalid_evidence", "invalid_or_unstable_inputs")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--supervisor", type=Path, required=True)
    args = parser.parse_args()
    result = review(args.archive, args.supervisor)
    print(canonical(result))
    if result["status"] == "invalid_evidence":
        return 2
    return 0 if result["status"] == "TRACES_CONSISTENT" else 1


if __name__ == "__main__":
    raise SystemExit(main())
