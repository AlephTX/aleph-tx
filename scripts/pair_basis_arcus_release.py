"""Read-only Arcus release evidence. No order endpoints, accounts or trading operations."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

if sys.flags.isolated and not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parent))

if __package__:
    from . import pair_basis_capture_chain as chain
    from .pair_basis_evidence import _unique, canonical, natural, require
else:
    import pair_basis_capture_chain as chain
    from pair_basis_evidence import _unique, canonical, natural, require

ROOT = "https://api.arcus.xyz/"
DOCS = "https://docs.arcus.xyz/changelog"
SOURCES = {
    "begin": ROOT,
    "mainnet": DOCS + ".md",
    "upcoming": DOCS + "/upcoming.md",
    "testnet": DOCS + "/testnet.md",
    "end": ROOT,
}
VERSION = r"production-v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9]+)?"
BUILD = r"[0-9a-f]{7,40}"
TARGET = "production-v1.23.0"
BASELINE = "production-v1.22.2"
PLANNED_MS = 1798495200000


def engine_rules(section: str) -> bool:
    # Match the two stated changes together, in the same single release.
    line = " ".join(section.replace("`", "").lower().split())
    match_first = (
        "non-alo orders match before in-flight cancels apply",
        "ioc, fok and gtt orders now match before in-flight cancels apply",
    )
    return any(clause in line for clause in match_first) and all(
        text in line
        for text in (
            "ioc and fok orders are no longer cancelable",
            "acknowledged but has no effect",
        )
    )


def runtime(raw: bytes) -> str | None:
    if not raw:
        return None
    obj = json.loads(raw, object_pairs_hook=_unique)
    require(obj["status"] == "running" and re.fullmatch(f"(?:{VERSION}|{BUILD})", obj["version"]))
    return obj["version"]


def classify(bodies: dict[str, bytes]) -> dict:
    first, last = runtime(bodies["begin"]), runtime(bodies["end"])
    live, plan, test = (bodies[k].decode() for k in ("mainnet", "upcoming", "testnet"))
    current = re.search(r"Mainnet runs `(" + VERSION + r")`", live)
    documented = current[1] if current else None
    announced = re.search(r"Planned for `(" + VERSION + r")`", plan)
    upcoming = announced[1] if announced else None
    parts = re.split(r"(?m)^(" + VERSION + r")\s*$", live)
    current_section = bool(documented and len(parts) > 2 and parts[1] == documented)
    matches = bool(first and first == last == documented and current_section)
    documented_rules = current_section and engine_rules(parts[2])
    planned = bool(upcoming == TARGET and "not yet live on mainnet" in plan and engine_rules(plan))
    status = "UNRESOLVED"
    if matches and first == BASELINE and planned and not documented_rules:
        status = "PLANNED_NOT_LIVE"
    elif matches and first == TARGET and documented_rules and upcoming != TARGET:
        status = "DOCUMENTED_AS_LIVE"
    report = dict(
        status=status,
        runtime_before=first,
        runtime_after=last,
        mainnet_doc=documented,
        runtime_and_changelog_match=matches,
        upcoming=upcoming,
        upcoming_rules=planned,
        testnet_1_23_7=engine_rules(test.partition("## testnet-v1.23.7")[2].split("\n## ", 1)[0]),
        published_target_ms=PLANNED_MS if planned and "December 28, 2026" in plan and "22:00 UTC" in plan else None,
        experimentally_observed_cancel_effect=None,
        deployment_time_verified=None,
        cancellation_ack_proves_terminal=False,
        live_authorized=False,
        scorable=False,
    )
    # A build identifier cannot be joined to a release name by proximity.
    # Retain that distinction without changing older tagged reports.
    if any(value and re.fullmatch(BUILD, value) for value in (first, last)):
        report.update(
            build_to_release_verified=False,
            same_runtime_build=bool(first and first == last),
            mainnet_doc_engine_rules=documented_rules,
        )
    return report


def fetch(url):
    require(url in SOURCES.values())
    proc = subprocess.run(
        [
            "curl",
            "-q",
            "--fail",
            "--silent",
            "--proto",
            "=https",
            "--noproxy",
            "*",
            "--connect-timeout",
            "5",
            "--max-time",
            "15",
            "--max-filesize",
            "1048576",
            "-H",
            "Cache-Control: no-cache",
            url,
        ],
        capture_output=True,
        timeout=20,
        check=False,
    )
    return proc.stdout if proc.returncode == 0 else b""


def capture(folder: Path):
    folder.mkdir(mode=0o700)
    items = {}
    for label, url in SOURCES.items():
        start = time.time_ns()
        try:
            body = fetch(url)
        except (OSError, subprocess.TimeoutExpired):
            body = b""
        end = time.time_ns()
        require(start <= end)
        with open(folder / (label + ".bin"), "xb", opener=lambda p, flags: os.open(p, flags, 0o600)) as f:
            f.write(body)
            f.flush()
            os.fsync(f.fileno())
        items[label] = dict(
            url=url, sent_ns=start, received_ns=end, size=len(body), sha256=hashlib.sha256(body).hexdigest()
        )
    chain.store(folder / "sources.json", items)
    return verify(folder)


def verify(folder: Path):
    require(folder.is_dir() and not folder.is_symlink())
    items = chain.load(folder / "sources.json")
    require(set(items) == set(SOURCES))
    end = 0
    bodies = {}
    for label, url in SOURCES.items():
        record = items[label]
        path = folder / (label + ".bin")
        chain.regular(path)
        require(record["url"] == url and record["size"] == path.stat().st_size <= 1048576)
        require(end <= natural(record["sent_ns"]) <= natural(record["received_ns"]))
        end = record["received_ns"]
        raw = path.read_bytes()
        require(hashlib.sha256(raw).hexdigest() == record["sha256"])
        bodies[label] = raw
    require(end - items["begin"]["sent_ns"] <= 120_000_000_000)
    return dict(
        **classify(bodies),
        local_observation_end_ms=(end + 999999) // 1000000,
        unavailable=[k for k, v in bodies.items() if not v],
        sources_digest=chain.sha(folder / "sources.json"),
    )


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    command = parser.add_mutually_exclusive_group(required=True)
    command.add_argument("--capture", type=Path)
    command.add_argument("--verify", type=Path)
    args = parser.parse_args()
    try:
        print(canonical(capture(args.capture) if args.capture else verify(args.verify)))
    except Exception:
        raise SystemExit("arcus_release_evidence_unresolved") from None
