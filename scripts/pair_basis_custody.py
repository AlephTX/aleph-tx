"""Offline verification of externally issued roles and independently stored UTC volumes.

No signing operation, network access, credential discovery, strategy data or verdict.
A public authority key must arrive on a separately controlled channel.
"""

from __future__ import annotations

import argparse
import os
import sys
import time
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from . import pair_basis_capture_chain as chain
    from .pair_basis_continuous import CUTOFF, MS, OPEN, REGISTRATION, capture, tooling
    from .pair_basis_evidence import HEX64, canonical, digest, natural, require
else:
    import pair_basis_capture_chain as chain
    from pair_basis_continuous import CUTOFF, MS, OPEN, REGISTRATION, capture, tooling
    from pair_basis_evidence import HEX64, canonical, digest, natural, require

DAY = 86400000
STEP = 900000
ASSIGNED_AFTER = 1798382665124


def request(tool: str) -> dict:
    require(HEX64.fullmatch(tool))
    return dict(
        schema="pair_basis_external_assignment_v1",
        registration=REGISTRATION,
        tooling=tool,
        open_ms=OPEN,
        cutoff_ms=CUTOFF,
        reviewer_role="independent_pair_basis_receipt_custodian",
        builder="codex_aleph_tx_research",
        permissions="public_market_capture_only",
        rotating_seconds=900,
        access="builder_excluded",
        release_after_ms=CUTOFF + DAY,
        live_authorized=False,
    )


def verify_signature(key: str, signature: str, data: dict) -> None:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import (  # type: ignore[import-not-found]
        Ed25519PublicKey,
    )

    require(HEX64.fullmatch(key) and len(signature) == 128 and signature == signature.lower())
    Ed25519PublicKey.from_public_bytes(bytes.fromhex(key)).verify(bytes.fromhex(signature), chain.encode(data))


def check_assignment(envelope: dict, anchor: str, now: int, tool: str) -> str:
    """Verify external authority plus two distinct acceptances. Never trust an in-band root."""
    require(set(envelope) == {"statement", "signatures"})
    data, signatures = envelope["statement"], envelope["signatures"]
    require(
        set(data)
        == {
            "request",
            "issued_ms",
            "receiver",
            "reviewer",
            "isolation_evidence",
            "clock_evidence",
            "retention_evidence",
            "source_review",
        }
    )
    require(
        canonical(data["request"]) == canonical(request(tool))
        and set(signatures) == {"authority", "receiver", "reviewer"}
    )
    require(ASSIGNED_AFTER <= natural(data["issued_ms"]) <= natural(now) and data["issued_ms"] < OPEN)
    keys = {"authority": anchor, "receiver": data["receiver"], "reviewer": data["reviewer"]}
    require(len(set(keys.values())) == 3)
    proofs = {data[n] for n in ("isolation_evidence", "clock_evidence", "retention_evidence", "source_review")}
    require(len(proofs) == 4 and all(HEX64.fullmatch(v) and int(v, 16) for v in proofs))
    for role, key in keys.items():
        verify_signature(key, signatures[role], data)
    return digest(envelope)


def volumes(path: Path, assignment: str, tool: str, days: int):
    """Receiver side. Rehash compressed bytes for each closed interval in a single pass.

    Only metadata commitments leave this routine. Decompression, clock semantics,
    availability and trade reconciliation are separate mandatory checks.
    """
    require(path.is_dir() and not path.is_symlink() and not path.stat().st_mode & 0o077)
    header = chain.load(path / "header.json")
    require(chain.validate_header(header) == STEP * MS and header["scope"] == "receiver")
    require(header["assignment"] == assignment and header["registration"] == REGISTRATION and header["tooling"] == tool)
    require(1 <= natural(days) <= (CUTOFF - OPEN) // DAY)
    prior = digest(header)
    next_start = through = part = 0
    for day in range(days):
        start = OPEN + day * DAY
        seals = []
        while next_start < start + DAY:
            part += 1
            meta = chain.load(path / f"{part:08d}.json")
            bucket = natural(meta["utc_bucket_ns"])
            period = bucket // MS
            require(bucket % (STEP * MS) == 0)
            if part == 1:
                require(OPEN - DAY <= period <= OPEN)
            else:
                require(period == next_start)
            begin, end = natural(meta["first_ns"]), natural(meta["last_ns"])
            require(bucket <= begin <= end < bucket + STEP * MS)
            require(natural(meta["through"]) > through)
            through = meta["through"]
            content = chain.sha(path / f"{part:08d}.gz")
            require(meta == chain.seal(part, prior, bucket, begin, end, through, content))
            prior = digest(meta)
            if period >= start:
                seals.append(prior)
            next_start = period + STEP
        require(len(seals) == DAY // STEP)
        yield dict(
            schema="pair_basis_custody_day_v1",
            assignment=assignment,
            registration=REGISTRATION,
            start_ms=start,
            end_ms=start + DAY,
            volumes=len(seals),
            manifest=digest({"volumes": seals}),
            through=through,
            root=prior,
            header=digest(header),
        )


def receipts(
    archive: Path,
    copy: Path,
    folder: Path,
    envelope: dict,
    anchor: str,
    now: int,
    tool: str,
    days: int,
    *,
    prepare: bool = False,
) -> dict:
    assignment = check_assignment(envelope, anchor, now, tool)
    require(OPEN + natural(days) * DAY <= now and not folder.is_symlink() and folder.is_dir())
    require(not archive.samefile(copy) and not (archive / "header.json").samefile(copy / "header.json"))
    data = envelope["statement"]
    previous = assignment
    prior_time = 0
    source = volumes(archive, assignment, tool, days)
    replica = volumes(copy, assignment, tool, days)
    for n, (day, mirror) in enumerate(zip(source, replica, strict=True)):
        require(day == mirror, "mirror_mismatch")
        receipt = folder / f"{n + 1:03d}.json"
        if prepare and n + 1 == days:
            require(not receipt.exists() and not receipt.is_symlink(), "already_issued")
            return dict(day=day, previous=previous, received_ms=now, independent_copy_sha256=day["manifest"])
        record = chain.load(receipt)
        require(set(record) == {"statement", "receiver", "reviewer"})
        msg = record["statement"]
        ts = natural(msg["received_ms"])
        require(int(day["end_ms"]) <= ts <= now and ts >= prior_time)
        prior_time = ts
        require(msg == dict(day=day, previous=previous, received_ms=ts, independent_copy_sha256=day["manifest"]))
        for role in ("receiver", "reviewer"):
            verify_signature(data[role], record[role], msg)
        previous = digest(record)
    return dict(
        verified_signatures_days=days,
        copy_bytes_checked=True,
        custody_root=previous,
        coverage_verified=None,
        independence_verified=None,
        scorable=False,
        live_authorized=False,
    )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--request", action="store_true")
    p.add_argument("--assignment", type=Path)
    p.add_argument("--anchor", type=Path, help="out-of-band authority public key, 32 raw public bytes")
    p.add_argument("--archive", type=Path)
    p.add_argument("--receipts", type=Path)
    p.add_argument("--copy", type=Path)
    p.add_argument("--days", type=int)
    p.add_argument("--prepare-day", action="store_true", help="unsigned final day statement only")
    p.add_argument("--receiver-output", type=Path, help="independent custodian only, continuous public collection")
    args = p.parse_args()
    os.umask(0o077)
    if args.request:
        require(not any(v for k, v in vars(args).items() if k != "request"))
        print(canonical(request(tooling())))
        return
    require(args.assignment and args.anchor and not args.anchor.is_symlink() and args.anchor.stat().st_size == 32)
    env, key = chain.load(args.assignment), args.anchor.read_bytes().hex()
    now = time.time_ns() // MS
    if args.receiver_output:
        require(
            not args.prepare_day
            and args.days is None
            and args.archive is None
            and args.receipts is None
            and args.copy is None
        )
        result = capture(args.receiver_output, 0, 900, (env, key))
    elif args.prepare_day or any(v is not None for v in (args.days, args.archive, args.receipts, args.copy)):
        require(args.days and args.archive and args.receipts and args.copy)
        result = receipts(
            args.archive, args.copy, args.receipts, env, key, now, tooling(), args.days, prepare=args.prepare_day
        )
    else:
        result = dict(
            assignment=check_assignment(env, key, now, tooling()),
            live_authorized=False,
            independence_verified=None,
            scorable=False,
        )
    print(canonical(result))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        raise SystemExit("invalid_or_incomplete_custody") from None
