#!/usr/bin/env python3
"""Observe one public hourly settlement from fixed policies without using trading keys.

Supply a JSON array of {"venue": "hyperliquid"|"lighter", "policy": "file.json"}.
Run between +60 seconds and +10 minutes of the hour. Separate invocations can
retry a slot. The earliest complete proof for each contract is kept unchanged.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HOUR_MS = 3_600_000
OPEN_MS = 60_000
CLOSE_MS = 600_000
MAX_PROOF_BYTES = 2 * 1024 * 1024
COIN = re.compile(r"(?:io|xyz):[A-Z0-9]{1,32}")
MAX_POLICIES = 24


def now_ms():
    return time.time_ns() // 1_000_000


def private_directory(path):
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    if path.is_symlink() or not path.is_dir() or path.stat().st_mode & 0o077:
        raise ValueError("publication directory must be private and nonsymlinked")


def load_policies(manifest):
    rows = json.loads(manifest.read_bytes())
    if not isinstance(rows, list) or not 0 < len(rows) <= MAX_POLICIES:
        raise ValueError("publication manifest must contain 1 to 24 explicit policies")
    policies = {}
    for row in rows:
        venue = row["venue"]
        path = manifest.parent / row["policy"]
        body = path.read_bytes()
        policy = json.loads(body)
        if venue == "hyperliquid" and isinstance(policy.get("coin"), str) and COIN.fullmatch(policy["coin"]):
            market = policy["coin"].replace(":", "-")
        elif venue == "lighter" and type(policy.get("market_id")) is int and 0 < policy["market_id"] <= 65535:
            market = str(policy["market_id"])
        else:
            raise ValueError("unsupported Track 02 public policy venue or market")
        name = f"{venue}-{market}"
        if name in policies:
            raise ValueError("duplicate publication policy")
        policies[name] = (venue, hashlib.sha256(body).hexdigest(), policy)
    return policies


class AttemptFailed(Exception):
    """A failed observation with a fixed, safe-to-report reason."""


def validate_proof(body, policy, slot):
    proof = json.loads(body)
    if not isinstance(proof, dict) or proof.get("policy") != policy:
        raise ValueError("native proof used a different policy")
    publication = proof.get("publication")
    if not isinstance(publication, dict) or publication.get("slot_ms") != slot:
        raise ValueError("native proof returned a different publication slot")
    audit = proof.get("audit")
    witnesses = audit.get("witnessed_settlements") if isinstance(audit, dict) else None
    if not isinstance(witnesses, list) or len(witnesses) > 1 or (
        witnesses and (not isinstance(witnesses[0], dict) or witnesses[0].get("at_ms") != slot)
    ):
        raise ValueError("native witnesses were not from the observed slot")
    return bool(witnesses)


def require_stored_witness(path, policy, slot):
    if path.is_symlink() or not path.is_file():
        raise AttemptFailed("stored_proof_invalid")
    try:
        with path.open("rb") as proof:
            body = proof.read(MAX_PROOF_BYTES + 1)
        if len(body) > MAX_PROOF_BYTES or not validate_proof(body, policy, slot):
            raise ValueError("stored publication lacks a valid witness")
    except (ValueError, RecursionError):
        raise AttemptFailed("stored_proof_invalid") from None


def capture_one(binary, root, name, descriptor, slot):
    venue, policy_sha, policy = descriptor
    published = root / f"{name}.{policy_sha}.json"
    if published.exists() or published.is_symlink():
        require_stored_witness(published, policy, slot)
        return "previously_verified"
    with tempfile.TemporaryDirectory(dir=root, prefix=".attempt-") as tmp:
        policy_path = Path(tmp) / "policy.json"
        policy_path.write_text(json.dumps(policy))
        proof_path = Path(tmp) / "proof.json"
        with proof_path.open("xb") as out:
            os.fchmod(out.fileno(), 0o600)
            try:
                result = subprocess.run(
                    [binary, "perp-funding-observe", venue, policy_path, str(slot)],
                    stdout=out, stderr=subprocess.DEVNULL, timeout=65, check=False,
                )
            except OSError:
                raise AttemptFailed("native_start_failed") from None
        if result.returncode:
            raise AttemptFailed("native_nonzero_exit")
        if not 0 < proof_path.stat().st_size <= MAX_PROOF_BYTES:
            raise AttemptFailed("native_output_size")
        body = proof_path.read_bytes()
        try:
            witnessed = validate_proof(body, policy, slot)
        except (ValueError, RecursionError):
            raise AttemptFailed("native_proof_invalid") from None
        if not witnessed:
            digest = hashlib.sha256(body).hexdigest()
            destination = root / f"{name}.{policy_sha}.{digest}.unverified.json"
            status = "awaiting_witness"
        else:
            destination = published
            status = "newly_verified"
        try:
            os.link(proof_path, destination)
        except FileExistsError:
            if status == "newly_verified":
                require_stored_witness(destination, policy, slot)
                return "previously_verified"
            if destination.is_symlink() or not destination.is_file():
                raise AttemptFailed("stored_proof_invalid") from None
        return status


def observe_slot(binary, manifest, output, *, at_ms=None):
    at = now_ms() if at_ms is None else at_ms
    slot = at - at % HOUR_MS
    if not OPEN_MS <= at - slot < CLOSE_MS:
        raise ValueError("the live publication observation interval is closed")
    policies = load_policies(manifest)
    private_directory(output)
    root = output / str(slot)
    private_directory(root)
    results = {}
    failure_reasons = {}
    # Bound concurrent market proofs. Each native proof also bounds its public ledger requests.
    with ThreadPoolExecutor(max_workers=2) as pool:
        work = [
            (descriptor[0], pool.submit(capture_one, binary, root, name, descriptor, slot))
            for name, descriptor in policies.items()
        ]
        for venue, task in work:
            reason = None
            try:
                status = task.result()
            except AttemptFailed as error:
                reason = str(error)
            except subprocess.TimeoutExpired:
                reason = "native_timeout"
            except OSError:
                reason = "local_io"
            if reason is not None:
                status = "attempt_failed"
                venue_counts = failure_reasons.setdefault(venue, {})
                venue_counts[reason] = venue_counts.get(reason, 0) + 1
            results[status] = results.get(status, 0) + 1
    return {
        "slot_ms": slot,
        "total_policies": len(policies),
        "results": results,
        "failure_reasons": failure_reasons,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--policies", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    try:
        result = observe_slot(args.binary.resolve(strict=True), args.policies, args.output)
    except (OSError, ValueError, KeyError, TypeError):
        parser.exit(2, "public funding publication observation inputs or clock are invalid\n")
    print(json.dumps(result, sort_keys=True))
    return int(sum(result["results"].get(key, 0) for key in ("previously_verified", "newly_verified"))
               != result["total_policies"])


if __name__ == "__main__":
    raise SystemExit(main())
