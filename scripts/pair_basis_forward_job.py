"""Run one pre-registered manual forward check offline. No paths or commands on stdin."""

from __future__ import annotations

import fcntl
import hashlib
import json
import os
import stat
import sys
import tempfile
import time
import unicodedata
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path

if __package__:
    from .lakehouse_grid import parse_strict_window_id
    from .pair_basis_breaker import tape_digest
    from .pair_basis_evidence import HEX64, canonical, digest, natural, require, run_stdin
    from .pair_basis_forward import evaluate_forward, validate_registration
else:
    from lakehouse_grid import parse_strict_window_id
    from pair_basis_breaker import tape_digest
    from pair_basis_evidence import HEX64, canonical, digest, natural, require, run_stdin
    from pair_basis_forward import evaluate_forward, validate_registration

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
REGISTRATION_LOCK = digest({"scope": "pair_basis_forward_registrations"})
PROGRAMS = (
    "../src/strategy/rwa_calendar.rs",
    "pair_basis_forward_job.py",
    "pair_basis_forward.py",
    "pair_basis_breaker.py",
    "quant_breaker_suite.py",
    "pair_basis_comparison.py",
    "pair_basis_evidence.py",
    "pair_basis_replay.py",
    "pair_basis_replay_market.py",
    "pair_basis_markouts.py",
    "pair_basis_native.py",
    "pair_basis_attribution.py",
    "pair_basis_journal.py",
    "quant_research_runner.py",
    "quant_trial_ledger.py",
    "lakehouse_grid.py",
)


def _program_digest() -> str:
    return digest({name: hashlib.sha256((HERE / name).read_bytes()).hexdigest() for name in PROGRAMS})


def _now_ms() -> int:
    return time.time_ns() // 1_000_000


@contextmanager
def _locked(manifest: str) -> Iterator[Path]:
    require(HEX64.fullmatch(manifest))
    folder = ROOT
    for component in (".agent-state", "research", "pair_basis_forward"):
        folder /= component
        folder.mkdir(exist_ok=True, mode=0o700)
        require(stat.S_ISDIR(folder.lstat().st_mode), "unsafe_directory")
    require(folder.owner() == ROOT.owner() and folder.stat().st_mode & 0o077 == 0, "unsafe_permissions")
    lock = folder / f"{manifest}.lock"
    with os.fdopen(os.open(lock, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600), "a+") as stream:
        info = os.fstat(stream.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.geteuid())
        fcntl.flock(stream, fcntl.LOCK_EX)
        yield folder


def _read(path: Path) -> dict | None:
    try:
        mode = path.lstat()
    except FileNotFoundError:
        return None
    require(stat.S_ISREG(mode.st_mode) and mode.st_nlink == 1 and mode.st_uid == os.geteuid())
    data = json.loads(path.read_bytes())
    require(isinstance(data, dict))
    return data


def _publish(path: Path, payload: dict) -> None:
    # Each durable record becomes visible atomically under its writer lock.
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False, prefix=".pending-") as out:
        out.write(canonical(payload))
        out.flush()
        os.fsync(out.fileno())
    require(_read(path) is None, "already_published")
    os.replace(out.name, path)
    fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _claims(plan: dict) -> list[str]:
    study = " ".join(unicodedata.normalize("NFKC", plan["parent_study"]).casefold().split())
    return sorted(digest({"parent_study": study, "window": parse_strict_window_id(w)}) for w in plan["allowed_windows"])


def _check_claims(folder: Path, claims: list[str]) -> int:
    legacy = 0
    for path in folder.iterdir():
        if not path.name.endswith(".registration.json"):
            continue
        record = _read(path) or {}
        require(path.name == f"{record['manifest']}.registration.json" and HEX64.fullmatch(record["manifest"]))
        require(HEX64.fullmatch(record["program"]))
        natural(record["registered_ms"])
        if "claims" not in record:
            # Older registrations store a commitment only. Never infer a
            # window list from it or rewrite those receipts on upgrade.
            require(set(record) == {"manifest", "program", "registered_ms"})
            legacy += 1
            continue
        reserved = record["claims"]
        require(isinstance(reserved, list) and reserved and all(HEX64.fullmatch(w) for w in reserved))
        require(set(reserved).isdisjoint(claims), "study_window_reserved")
    return legacy


def register(plan: dict) -> dict:
    """Persist only a commitment and its local receipt, never the private input."""
    manifest = validate_registration(plan)
    program = _program_digest()
    claims = _claims(plan)
    with _locked(REGISTRATION_LOCK) as folder:
        path = folder / f"{manifest}.registration.json"
        existing = _read(path)
        if existing is None:
            legacy = _check_claims(folder, claims)
            now = _now_ms()
            require(plan["registered_ms"] <= now < plan["start_ms"], "late_registration")
            existing = {
                "manifest": manifest,
                "program": program,
                "registered_ms": now,
                "claims": claims,
                "legacy_unindexed": legacy,
            }
            _publish(path, existing)
        else:
            _verify_registration(existing, manifest, program, plan)
    return {
        "registration_digest": manifest,
        "program_digest": program,
        "legacy_unindexed": existing.get("legacy_unindexed"),
        "status": "REGISTERED",
        "live_authorized": False,
    }


def _verify_registration(existing: dict, manifest: str, program: str, plan: dict) -> None:
    require(existing.get("manifest") == manifest and existing.get("program") == program)
    require(existing.get("claims") == _claims(plan), "registration_scope_mismatch")
    require(plan["registered_ms"] <= natural(existing["registered_ms"]) < plan["start_ms"])


def _key(manifest: str, version: str, bundle: dict) -> str:
    evidence, plan = bundle["evidence"], bundle["registration"]
    require(bundle["registration_digest"] == manifest == evidence["registration_digest"])
    # A complete receipt binds the export. A correctly bound
    # export may itself report missing data or a safety incident.
    require(type(evidence.get("complete", False)) is bool and bundle["replica_digest"] == digest(evidence))
    receipt = bundle["receipt"]
    require(receipt["complete"] is True and receipt["evidence_digest"] == bundle["replica_digest"])
    require(receipt["tape_digest"] == evidence["tape_digest"] and HEX64.fullmatch(receipt["tape_digest"]))
    windows = receipt["verified_windows"]
    require(set(windows) == set(plan["allowed_windows"]) == set(evidence["windows"]))
    require(len(windows) == len(evidence["windows"]) and all(HEX64.fullmatch(v) for v in windows.values()))
    require(tape_digest(windows) == evidence["tape_digest"], "window_receipt_mismatch")
    require(receipt["reviewer"] == plan["reviewer"])
    return digest({"registration": manifest, "receipt": digest(receipt), "program": version})


def _begin_attempt(folder: Path, manifest: str, key: str, evidence: str, tape: str) -> Path:
    """Only a durable gap permits new evidence for the same verified source bytes."""
    index = 1
    while True:
        prefix = f"{manifest}.{index}"
        path = folder / f"{prefix}.attempt.json"
        retry = folder / f"{prefix}.incomplete.json"
        prior = _read(path)
        gap = _read(retry)
        if prior is None:
            require(gap is None, "missing_attempt")
            _publish(path, {"key": key, "recorded_ms": _now_ms(), "evidence_digest": evidence, "tape_digest": tape})
            return retry
        require(prior.get("tape_digest") == tape, "changed_window_receipt")
        if gap is None:
            require(prior["key"] == key and prior["evidence_digest"] == evidence, "unfinished_attempt")
            return retry
        require(gap["key"] == prior["key"] and gap["status"] == "INCOMPLETE_EVIDENCE", "inconsistent_attempt")
        index += 1


def run_once(bundle: dict) -> dict:
    """Check a verified in-memory export. The upstream receiver verifies source bytes."""
    plan = bundle["registration"]
    manifest = validate_registration(plan)
    program = _program_digest()
    key = _key(manifest, program, bundle)
    with _locked(manifest) as folder:
        existing = _read(folder / f"{manifest}.registration.json")
        require(existing is not None, "not_registered")
        _verify_registration(existing or {}, manifest, program, plan)
        require(plan["decision_due_ms"] <= natural(bundle["as_of_ms"]) <= _now_ms(), "not_due")
        path = folder / f"{manifest}.complete.json"
        stop = folder / f"{manifest}.stop.json"
        ready = _read(path)
        stopped = _read(stop)
        if stopped is not None:
            require(ready is None and stopped["report"]["status"] == "STOP_RISK")
            require(stopped["key"] == key, "risk_stopped")
            ready = stopped
        if ready is not None:
            require(ready["key"] == key and digest(ready["report"]) == ready["report_digest"])
            require(ready["report"]["evidence_digest"] == bundle["replica_digest"])
            require(ready["report"]["registration_digest"] == manifest and ready["report"]["live_authorized"] is False)
            return ready["report"]
        retry = _begin_attempt(folder, manifest, key, bundle["replica_digest"], bundle["receipt"]["tape_digest"])
        report = evaluate_forward(bundle)
        event = {"key": key, "recorded_ms": _now_ms()}
        status = report["status"]
        if status == "INCOMPLETE_EVIDENCE":
            require(report["scenarios"] == [])
            _publish(retry, dict(event, status=status, reasons=report["reasons"]))
        else:
            require(status in {"STOP_RISK", "REJECT", "INCONCLUSIVE", "REVIEW_READY"})
            _publish(stop if status == "STOP_RISK" else path, dict(event, report_digest=digest(report), report=report))
        return json.loads(canonical(report))


if __name__ == "__main__":
    modes = {"--register": register, "--run-once": run_once}
    if len(sys.argv) != 2 or sys.argv[1] not in modes:
        raise SystemExit("usage: pair_basis_forward_job.py --register | --run-once < verified-json")
    raise SystemExit(run_stdin(modes[sys.argv[1]]))
