"""Offline opening audit. Never calls the registration, scoring or trading entrypoints."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
if __package__:
    from . import pair_basis_capture_chain as chain
    from . import pair_basis_continuous as source
    from . import pair_basis_custody as custody
    from .pair_basis_evidence import canonical, digest, require
else:
    import pair_basis_capture_chain as chain
    import pair_basis_continuous as source
    import pair_basis_custody as custody
    from pair_basis_evidence import canonical, digest, require

ROOT = Path(__file__).resolve().parents[1]
DATA = ROOT / ".agent-state"
RESEARCH = DATA / "ryven_forward_20261227"
REGISTRY = DATA / "research/pair_basis_forward"
IDENTITY = source.REGISTRATION
FROZEN = RESEARCH / "frozen"
PROGRAM = "67d00c2039aecc620934c604b8e8ac7f1476602d983e9ad3ffee592ed5fb1706"


# Dependencies imported transitively. Pinned for this audit, outside the original 62-file index.
AUDIT_IMPORTS = {
    "dead_hypothesis_gate.py": "f2f6fbe79f7151b3da57c0b41350109a8d69986ca85c0fee6b4fabd9ced29d4e",
    "purged_cv.py": "ed79e1db8bce068593f75adb438494c02c4dfbc6c4886a78ce043adf4eb36f7b",
    "aleph_sealed_eval_gateway.py": "077c7c4ad9db29b8993be0596bad88571ae906d2c486c4d28d192b8ade513468",
    "audit_multiple_testing_overfitting.py": "8a8dfa4af0ba64b0eae9ef17349813d77ad1a0377df57ffd05dc1c33310d2b42",
    "quant_tearsheet.py": "5083927347e6ba571697b093355a2ef799766a06426eb81aa0fc12259fde7eb2",
}


def read(path: Path, expected: str | None = None):
    require(path.is_file() and not path.is_symlink() and path.resolve().is_relative_to(ROOT))
    raw = path.read_bytes()
    if expected is not None:
        require(hashlib.sha256(raw).hexdigest() == expected)
    return raw


def restore(path: Path, target: Path, expected: str | None = None):
    target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with target.open("xb") as file:
        file.write(read(path, expected))


def verify_freeze() -> dict:
    """Run the unmodified frozen verifier against only its known inputs in a temporary directory."""
    record = REGISTRY / (IDENTITY + ".registration.json")
    original = read(record)
    require(not any(REGISTRY.glob(IDENTITY + ".*.attempt.json")), "adjudication_started")
    plan = json.loads(read(FROZEN / "plan.json"))
    require(digest(plan) == IDENTITY and plan["start_ms"] == source.OPEN and plan["cutoff_ms"] == source.CUTOFF)
    index = json.loads(read(FROZEN / "source.json"))
    require(digest(index) == plan["code_digest"])
    changed = []
    with tempfile.TemporaryDirectory(dir=DATA, prefix="offline-verify-") as tmp:
        base = Path(tmp)

        def mirror(p, expected=None):
            restore(p, base / p.relative_to(ROOT), expected)

        for name, expected in AUDIT_IMPORTS.items():
            mirror(ROOT / "scripts" / name, expected)
        for name, expected in index.items():
            path = FROZEN / "source" / name
            mirror(path, expected)
            restore(path, base / name, expected)
            current = ROOT / name
            if not current.exists() or hashlib.sha256(read(current)).hexdigest() != expected:
                changed.append(name)
        for file in ("source.json", "plan.json", "calibration.json", "config.json"):
            mirror(FROZEN / file)
        for file in (
            "receipt.json",
            "calibrate.py",
            "DESIGN.md",
            "calibration.json",
            "joint01/joint.json",
            "joint02/joint.json",
            "alignment_final.json",
        ):
            mirror(RESEARCH / file)
        for file in (
            "ryven_repairs_20261226/calibration/SHA256SUMS",
            "ryven_replay_20261226/study.json",
            "ryven_replay_20261226/independent/inventory.json",
        ):
            mirror(DATA / file)
        mirror(record)
        mirror(RESEARCH / "protocol.py", plan["protocol_sha256"])
        result = subprocess.run(
            [sys.executable, "-IBS", str(base / (RESEARCH / "protocol.py").relative_to(ROOT)), "--verify"],
            cwd=base,
            capture_output=True,
            check=True,
            timeout=30,
        )
        require(result.stdout == read(RESEARCH / "registration_check.json"), "registration_mismatch")
        report = json.loads(result.stdout)
    require(
        report["status"] == "REGISTERED"
        and report["registration_digest"] == IDENTITY
        and report["program_digest"] == PROGRAM
        and report["live_authorized"] is False
        and report["date_claims"] == 280
        and not report["adjudication_started"]
    )
    require(read(record) == original and not any(REGISTRY.glob(IDENTITY + ".*.attempt.json")))
    for pattern in [
        "src/strategy/basis_replay_pair_path*.rs",
        "src/strategy/pair_basis*.rs",
        "src/strategy/basis_core*.rs",
        "scripts/pair_basis_public*.py",
    ]:
        for f in ROOT.glob(pattern):
            name = f.relative_to(ROOT).as_posix()
            if name not in index and ("test" not in f.name or "pair_path" in f.name):
                changed.append(name)
    return dict(
        registration=IDENTITY,
        registered_at=report["registered_at"],
        program=PROGRAM,
        isolated_original_verifier=True,
        audit_supplement_digest=digest(AUDIT_IMPORTS),
        frozen_files=len(index),
        windows=report["date_claims"],
        workspace_drift=sorted(set(changed)),
        adjudication_started=False,
        live_authorized=False,
    )


def kit(target: Path):
    """Export only anonymous public receivers, instructions and protocol commitments."""
    info = verify_freeze()
    target.mkdir(mode=0o700)
    version = source.tooling()
    for name in source.MODULES:
        path = ROOT / "scripts" / f"pair_basis_{name}.py"
        restore(path, target / path.name)
    restore(ROOT / "docs/PAIR_BASIS_OPENING.md", target / "README.md")
    chain.store(target / "assignment_request.json", custody.request(version))
    chain.store(target / "registration_reference.json", info)
    check = subprocess.run(
        [sys.executable, "-IBS", str((target / "pair_basis_custody.py").resolve()), "--request"],
        capture_output=True,
        check=True,
        cwd=target,
        timeout=20,
    )
    require(check.stdout == (target / "assignment_request.json").read_bytes())
    index = {f.name: chain.sha(f) for f in target.iterdir()}
    manifest = dict(
        files=index,
        registration=IDENTITY,
        tooling=version,
        request_only=True,
        assignment=None,
        authorization=None,
        live_authorized=False,
    )
    chain.store(target / "manifest.json", manifest)
    return dict(manifest=digest(manifest), files=len(index), request_only=True, exported_externally=False)


def audit():
    info = verify_freeze()
    return dict(
        **info,
        receiver_tooling=source.tooling(),
        status="INCOMPLETE_EVIDENCE",
        scorable=False,
        ready_for_opening=False,
        authority_verified=None,
        custody_isolation=None,
        continuous_receipt=None,
        actual_costs=None,
        real_fills=None,
        arm_delta=None,
        note="local rehearsal only; external role, storage, clocks, execution and cost evidence required",
    )


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--kit", type=Path)
    a = p.parse_args()
    os.umask(0o077)
    try:
        print(canonical(kit(a.kit) if a.kit is not None else audit()))
    except Exception:
        raise SystemExit("offline_opening_check_failed") from None
