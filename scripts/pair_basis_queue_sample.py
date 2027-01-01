"""Read a fixed, past journal interval in place. Emit only conditional aggregate statistics."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import time
import tomllib
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from .pair_basis_e4_watch import LIMIT, MAX_BYTES, _snapshot
    from .pair_basis_evidence import _unique, canonical, natural, require
    from .pair_basis_queue_calibration import audit_slot_sensitivity
else:
    from pair_basis_e4_watch import LIMIT, MAX_BYTES, _snapshot
    from pair_basis_evidence import _unique, canonical, natural, require
    from pair_basis_queue_calibration import audit_slot_sensitivity


def sample(
    directory: Path,
    portfolio: Path,
    start_ms: int,
    split_ms: int,
    end_ms: int,
    *,
    evidence: Path | None = None,
    source_dir: Path | None = None,
    receipt: Path | None = None,
    authority: Path | None = None,
) -> dict:
    require(natural(start_ms) < natural(split_ms) < natural(end_ms) <= time.time_ns() // 1_000_000)
    require(
        (source_dir is None) == (receipt is None) == (authority is None) and (source_dir is None or evidence is None)
    )
    joined_inputs = evidence is not None or source_dir is not None
    config = _snapshot(portfolio, LIMIT)
    settings = tomllib.loads(config[1].decode())
    slots = settings["pairs"]
    names = [slot["pair_id"].strip() for slot in slots]
    require(len(set(names)) == len(names) == 38)
    snapshots = []

    def streams():
        budget, seen = MAX_BYTES, set()
        for name in names:
            require(re.fullmatch(r"[a-zA-Z0-9_-]+", name))
            key, content = _snapshot(directory / (name + ".journal.jsonl"), budget)
            require(key not in seen)
            seen.add(key)
            budget -= len(content)
            lines = content.splitlines()
            require(lines and len(lines[0]) <= LIMIT)
            first = json.loads(lines[0], object_pairs_hook=_unique)
            require(first["event"] == "session_start" and first["symbol"] == name)
            require(all(len(line) <= LIMIT for line in lines))
            snapshots.append((name, key, len(content), hashlib.sha256(content).digest()))
            yield lines

    def recheck_journals():
        require(len(snapshots) == 38)
        for name, key, size, sha in snapshots:
            after, content = _snapshot(directory / (name + ".journal.jsonl"), size)
            require(after == key and len(content) == size and hashlib.sha256(content).digest() == sha)
        require(_snapshot(portfolio, LIMIT) == config)

    if joined_inputs:
        if __package__:
            from .pair_basis_queue_join import evaluate_joined
            from .pair_basis_queue_sources import Sources
        else:
            from pair_basis_queue_join import evaluate_joined
            from pair_basis_queue_sources import Sources
        sources = data = source = None
        if evidence is not None:
            source = _snapshot(evidence, MAX_BYTES)
            data = json.loads(source[1], object_pairs_hook=_unique)
        elif source_dir is not None and receipt is not None and authority is not None:
            sources = Sources(source_dir, receipt, authority, config[1], snapshots, start_ms, split_ms, end_ms)
        joined = evaluate_joined(
            streams(), settings, data, start_ms=start_ms, split_ms=split_ms, end_ms=end_ms, sources=sources
        )
        if joined["status"] == "FROZEN_DIAGNOSTICS_ONLY":
            recheck_journals()
            if sources is not None:
                sources.recheck()
            elif evidence is not None:
                require(_snapshot(evidence, MAX_BYTES) == source)
        return joined

    report, baseline, sensitivity = audit_slot_sensitivity(
        streams(), start_ms=start_ms, split_ms=split_ms, end_ms=end_ms
    )
    recheck_journals()
    return dict(
        schema="pair_basis_queue_sample_v1",
        live_authorized=False,
        files=report["files"],
        errors=report["errors"],
        gaps=report["gaps"],
        maker_evidence=report["maker_evidence"],
        phases={k: v["post_only_exit"] for k, v in report["phases"].items()},
        baseline=baseline,
        leave_one_slot_out=sensitivity,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--journal-dir", type=Path, required=True)
    parser.add_argument("--portfolio", type=Path, required=True)
    parser.add_argument("--queue-evidence", type=Path, help="Prejoined synthetic fixture only")
    parser.add_argument("--queue-sources", type=Path, help="Private plan and four independent streams")
    parser.add_argument("--queue-receipt", type=Path, help="Separately retained receipt outside the streams directory")
    parser.add_argument("--queue-authority", type=Path, help="Separately pinned Ed25519 public verification key file")
    for flag in ("start", "split", "end"):
        parser.add_argument(f"--{flag}-ms", type=int, required=True)
    args = parser.parse_args()
    try:
        result = sample(
            args.journal_dir,
            args.portfolio,
            args.start_ms,
            args.split_ms,
            args.end_ms,
            evidence=args.queue_evidence,
            source_dir=args.queue_sources,
            receipt=args.queue_receipt,
            authority=args.queue_authority,
        )
        print(canonical(result))
    except (OSError, ValueError, LookupError, TypeError, AttributeError, ArithmeticError, RecursionError):
        print('{"status":"invalid_evidence","live_authorized":false}')
        return 2
    if args.queue_evidence is not None or args.queue_sources is not None:
        return 0 if result["status"] == "FROZEN_DIAGNOSTICS_ONLY" else 1
    return 0 if result["baseline"]["status"] == "CONDITIONAL_BASELINE_ONLY" else 1


if __name__ == "__main__":
    raise SystemExit(main())
