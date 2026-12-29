"""Verify pre-open public storage challenges. No signing, upload, scoring or receiver start.

All candidate paths are read-only. Only 'challenge' creates files in a new,
explicit control directory. Run on the independent reviewer's host.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import stat
import sys
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_capture_chain as chain
    from . import pair_basis_custody as custody
    from .pair_basis_evidence import HEX64, canonical, digest, natural, require
else:
    import pair_basis_capture_chain as chain
    import pair_basis_custody as custody
    from pair_basis_evidence import HEX64, canonical, digest, natural, require

# Anonymous development samples in the 2026-12-27 rehearsal, (compressed bytes, elapsed ms).
WEEKEND = ((1_698_574, 180_001), (1_221_396, 130_001))
HORIZON = custody.CUTOFF - custody.OPEN
SCREEN = max((size * HORIZON + duration - 1) // duration for size, duration in WEEKEND)
CHALLENGE_BYTES = 1 << 20
PROOFS = ("isolation_evidence", "clock_evidence", "retention_evidence", "source_review")
LOCATIONS = ("original", "replica")
COMMITMENTS = ("failure_domain", "storage_pool", "administrator")
BASE = dict(
    status="INCOMPLETE_EVIDENCE",
    independent_storage_verified=None,
    ready_for_opening=False,
    live_authorized=False,
    scorable=False,
)


@contextmanager
def directory(path: Path) -> Iterator[int]:
    """Resolve one component at a time and keep the directory handle pinned."""
    full = path.absolute()
    require(".." not in full.parts and full.anchor == "/")
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open("/", flags)
    try:
        for component in full.parts[1:]:
            child = os.open(component, flags, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def space(fd: int) -> int:
    meta = os.fstatvfs(fd)
    return max(0, meta.f_bavail) * meta.f_frsize


def inspect(left: Path, right: Path) -> dict:
    with directory(left) as a, directory(right) as b:
        shared = os.fstat(a).st_dev == os.fstat(b).st_dev
        free = [space(a), space(b)]
        return dict(
            **BASE,
            same_filesystem=shared,
            available_bytes=free,
            weekend_scale_per_copy=SCREEN,
            below_weekend_scale=[x < SCREEN for x in free],
            independently_allocated_bytes=None,
            assignment_verified=None,
        )


def _hash(value: str):
    require(HEX64.fullmatch(value) and int(value, 16), "missing_commitment")
    return value


def _file(fd: int, name: str, size: int, *, control=False) -> bytes:
    require("/" not in name)
    handle = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
    try:
        before = os.fstat(handle)
        require(stat.S_ISREG(before.st_mode) and before.st_nlink == 1 and stat.S_IMODE(before.st_mode) == 0o600)
        require(before.st_dev == os.fstat(fd).st_dev, "nested_mount")
        require(0 < before.st_size <= size if control else before.st_size == size)
        with os.fdopen(handle, "rb", closefd=False) as f:
            data = f.read(size + 1)
        after = os.stat(name, dir_fd=fd, follow_symlinks=False)
        require(len(data) == before.st_size and os.path.samestat(before, after))
        require((before.st_mtime_ns, before.st_ctime_ns) == (after.st_mtime_ns, after.st_ctime_ns))
        return data
    finally:
        os.close(handle)


def challenge(dest: Path, now: int) -> dict:
    require(custody.ASSIGNED_AFTER <= natural(now) < custody.OPEN)
    dest.mkdir(mode=0o700)
    data = os.urandom(CHALLENGE_BYTES)  # Public test payload, never a key or credential.
    request = dict(
        schema="pair_basis_storage_challenge_v1",
        registration=custody.REGISTRATION,
        tooling=custody.tooling(),
        issued_ms=now,
        size=len(data),
        sha256=hashlib.sha256(data).hexdigest(),
        screening_bytes=SCREEN,
    )
    with open(dest / "probe.bin", "xb", opener=lambda p, flags: os.open(p, flags, 0o600)) as fp:
        require(fp.write(data) == len(data))
        fp.flush()
        os.fsync(fp.fileno())
    chain.store(dest / "challenge.json", request)
    return dict(**BASE, challenge_digest=digest(request), synthetic_payload=True)


def _read_request(fd: int, pin: str, now: int) -> dict:
    req = chain.decode(_file(fd, "challenge.json", chain.MAX_ROW, control=True))
    require(digest(req) == _hash(pin) and custody.ASSIGNED_AFTER <= natural(req["issued_ms"]) <= now < custody.OPEN)
    expected = dict(
        schema="pair_basis_storage_challenge_v1",
        registration=custody.REGISTRATION,
        tooling=custody.tooling(),
        issued_ms=req["issued_ms"],
        size=CHALLENGE_BYTES,
        sha256=_hash(req["sha256"]),
        screening_bytes=SCREEN,
    )
    require(canonical(req) == canonical(expected))
    require(hashlib.sha256(_file(fd, "probe.bin", CHALLENGE_BYTES)).hexdigest() == req["sha256"])
    return req


def _copies(left: Path, right: Path, request: dict) -> dict:
    """Separate devices are necessary for this local check, never sufficient proof of independence."""
    with directory(left) as a, directory(right) as b:
        shared = os.fstat(a).st_dev == os.fstat(b).st_dev
        exact = []
        free = []
        for fd in (a, b):
            require(stat.S_IMODE(os.fstat(fd).st_mode) == 0o700, "unrestricted_challenge_directory")
            free.append(space(fd))
            for name in ("probe.bin", "restored.bin"):
                raw = _file(fd, name, CHALLENGE_BYTES)
                exact.append(hashlib.sha256(raw).hexdigest() == request["sha256"])
        return dict(
            same_filesystem=shared,
            available_bytes=free,
            probe_matches=exact,
            all_bytes_match=all(exact),
            challenge_bytes_read=CHALLENGE_BYTES * len(exact),
        )


def measure(control: Path, pin: str, left: Path, right: Path, now: int) -> dict:
    with directory(control) as fd:
        req = _read_request(fd, pin, now)
        observed = _copies(left, right, req)
    return dict(**BASE, **observed, challenge_digest=pin, measured_ms=now, assignment_verified=None)


def _policies(proofs: dict, req: dict, issued: int, free: list[int]) -> None:
    # Assignment signatures bind the exact bytes of all four redacted files.
    for role, document in proofs.items():
        require(document["kind"] == role and document["challenge_digest"] == digest(req))
        require(req["issued_ms"] <= natural(document["observed_ms"]) <= issued)
    isolation = proofs["isolation_evidence"]
    require(isolation["builder_read_denied"] is True and isolation["builder_write_denied"] is True)
    require(isolation["independent_access_review"] is True)
    _hash(isolation["audit_commitment"])
    _hash(proofs["clock_evidence"]["audit_commitment"])
    _hash(proofs["source_review"]["audit_commitment"])
    retention = proofs["retention_evidence"]
    required = natural(retention["planned_bytes_per_copy"])
    require(required >= SCREEN and natural(retention["reserve_bytes_per_copy"]) > 0)
    domains = [retention[k] for k in LOCATIONS]
    for key in (*COMMITMENTS, "restore_audit"):
        require(len({_hash(item[key]) for item in domains}) == 2, "shared_domain_or_audit")
    for domain, measured in zip(domains, free, strict=True):
        require(domain["capacity_alarm"] is True and domain["versioned"] is True)
        require(natural(domain["retain_until_ms"]) >= custody.CUTOFF + custody.DAY)
        require(
            min(measured, natural(domain["reserved_bytes"])) >= required + retention["reserve_bytes_per_copy"],
            "insufficient_storage",
        )


def verify(control: Path, pin: str, left: Path, right: Path, anchor: bytes, fingerprint: str, now: int) -> dict:
    """Both the authority fingerprint and request digest must be externally pinned."""
    require(len(anchor) == 32 and hashlib.sha256(anchor).hexdigest() == _hash(fingerprint))
    with directory(control) as fd:
        req = _read_request(fd, pin, now)
        envelope = chain.decode(_file(fd, "assignment.json", chain.MAX_ROW, control=True))
        custody.check_assignment(envelope, anchor.hex(), now, custody.tooling())
        statement = envelope["statement"]
        proofs = {}
        for item in PROOFS:
            payload = _file(fd, item + ".json", chain.MAX_ROW, control=True)
            require(hashlib.sha256(payload).hexdigest() == statement[item], "unbound_evidence")
            proofs[item] = chain.decode(payload)
        observed = _copies(left, right, req)
    require(not observed["same_filesystem"] and observed["all_bytes_match"], "shared_or_corrupt")
    _policies(proofs, req, statement["issued_ms"], observed["available_bytes"])
    return dict(
        **BASE,
        assignment_signatures_checked=True,
        redacted_proofs_bound=True,
        challenge_digest=pin,
        copy_and_restore_readback=True,
        same_filesystem=False,
        sufficient_for_declared_plan=True,
        failure_domain_verified=None,
        access_isolation_verified=None,
        retention_enforcement_verified=None,
        observed_rate_sufficient_for_rth=None,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    sub.add_parser("challenge").add_argument("dest", type=Path)
    for mode in ("inspect", "measure", "verify"):
        cmd = sub.add_parser(mode)
        cmd.add_argument("original", type=Path)
        cmd.add_argument("replica", type=Path)
        if mode != "inspect":
            cmd.add_argument("--control", type=Path, required=True)
            cmd.add_argument("--pin", required=True)
        if mode == "verify":
            cmd.add_argument("--anchor", type=Path, required=True, help="external authority public key only")
            cmd.add_argument("--fingerprint", required=True, help="out-of-band SHA-256 pin for authority public key")
    args = parser.parse_args()
    now = time.time_ns() // 1_000_000
    if args.action == "challenge":
        result = challenge(args.dest, now)
    elif args.action == "inspect":
        result = inspect(args.original, args.replica)
    elif args.action == "measure":
        result = measure(args.control, args.pin, args.original, args.replica, now)
    else:
        require(not args.anchor.is_symlink() and args.anchor.is_file() and args.anchor.stat().st_size == 32)
        result = verify(
            args.control, args.pin, args.original, args.replica, args.anchor.read_bytes(), args.fingerprint, now
        )
    print(canonical(result))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        raise SystemExit("invalid_or_incomplete_storage_evidence") from None
